//! 设置窗口：左侧目录、右侧分组表单，窄窗口改用顶部导航。
//!
//! - 表单滚动时，导航与保存/取消栏保持可见。
//! - 磁盘卷列表通过后台线程异步读取，彻底避免休眠机械盘或故障读卡器卡住设置窗打开。
//! - 收藏夹的排序和删除立即生效，其余设置在点击「保存」时统一校验并原子落盘。

use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicIsize, Ordering};

use ss_core::{DriveState, DriveStatus, VolumeInfo};
use ss_ui_model::{
    compact, index_stats, parse_hotkey, parse_recent_max, parse_result_limit, scroll_from_thumb,
    scroll_thumb,
};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, DeleteObject, EndPaint, GetMonitorInfoW, InvalidateRect, MonitorFromWindow,
    SetBkColor, SetTextColor, DRAW_TEXT_FORMAT, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX,
    DT_PATH_ELLIPSIS, DT_RIGHT, DT_SINGLELINE, DT_VCENTER, HDC, HFONT, HGDIOBJ, MONITORINFO,
    MONITOR_DEFAULTTONEAREST, PAINTSTRUCT,
};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_INPROC_SERVER};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::Dialogs::{ChooseColorW, CC_FULLOPEN, CC_RGBINIT, CHOOSECOLORW};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, GetKeyState, ReleaseCapture, SetCapture, SetFocus, TrackMouseEvent, TME_LEAVE,
    TRACKMOUSEEVENT, VK_DOWN, VK_ESCAPE, VK_LEFT, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_SPACE, VK_TAB, VK_UP,
};
use windows::Win32::UI::Shell::{FileOpenDialog, IFileOpenDialog, FOS_PICKFOLDERS, SIGDN_FILESYSPATH};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::paint::{self, measure_in, text};
use crate::theme::{self, Theme};

const WM_APP_VOLUMES_READY: u32 = WM_APP + 40;
const WM_APP_SETTINGS_REFRESH: u32 = WM_APP + 41;

/// 跨线程句柄：仅用于在设置窗打开期间投递异步刷新与错误提示消息。
static SETTINGS_HWND: AtomicIsize = AtomicIsize::new(0);

/// 逻辑尺寸（96 DPI）。
const WINDOW_W: i32 = 720;
const WINDOW_H: i32 = 620;
const NAV_W: i32 = 128;
const WIDE_MIN: i32 = 580;
const TOP_H: i32 = 48;
const FOOT_H: i32 = 52;
const SIDE: i32 = 18;
const RADIUS: i32 = 4;
const INPUT_H: i32 = 30;
const ROW_H: i32 = 34;

const ES_NUMBER: u32 = 0x2000;
const ES_AUTOHSCROLL: u32 = 0x0080;
const EM_SETSEL: u32 = 0x00B1;
const WS_TABSTOP_RAW: u32 = 0x0001_0000;
const CAPTION_DLG: u32 = 0x00CC_0000;
const WS_CHILD_RAW: u32 = 0x4000_0000;
const WS_VISIBLE_RAW: u32 = 0x1000_0000;
const WS_CLIPCHILDREN_RAW: u32 = 0x0200_0000;

/// 设置目录。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Drives,
    Search,
    Popup,
}

const TABS: [(Tab, &str); 3] = [
    (Tab::Drives, "索引磁盘"),
    (Tab::Search, "搜索"),
    (Tab::Popup, "快选与收藏"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flag {
    HideSystem,
    Autostart,
    Popup,
    ShowFavorites,
    ShowRecent,
    ShowOpen,
    PopupColors,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PopupColor {
    Open,
    Favorite,
    Recent,
}

impl PopupColor {
    fn value_mut(self, colors: &mut ss_config::PopupColors) -> &mut u32 {
        match self {
            Self::Open => &mut colors.open,
            Self::Favorite => &mut colors.favorite,
            Self::Recent => &mut colors.recent,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Folders {
    Exclude,
    Preset,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hit {
    Tab(Tab),
    Edit(usize),
    Flag(Flag),
    Drive(char),
    Rebuild,
    Add(Folders),
    Remove(Folders, usize),
    FavUp(usize),
    FavDown(usize),
    FavRemove(usize),
    Color(PopupColor),
    ResetColors,
    Save,
    Cancel,
}

struct DriveRow {
    letter: char,
    title: String,
    file_system: String,
    files: String,
    status: String,
    status_color: StatusColor,
    in_catalog: Option<bool>,
    indexable: bool,
    checked: bool,
}

#[derive(Clone, Copy)]
enum StatusColor {
    Neutral,
    Ready,
    Error,
}

impl StatusColor {
    fn value(self, t: Theme) -> u32 {
        match self {
            Self::Neutral => t.path_fg,
            Self::Ready => t.ok,
            Self::Error => t.err,
        }
    }
}

/// 初始配置加上本次对话框内按盘符记录的修改。空配置表示全部固定盘。
#[derive(Default)]
struct DriveSelection {
    initial: Vec<char>,
    edits: std::collections::BTreeMap<char, bool>,
}

impl DriveSelection {
    fn checked(&self, letter: char) -> bool {
        self.edits.get(&letter).copied().unwrap_or_else(|| {
            self.initial.is_empty() || self.initial.iter().any(|l| l.eq_ignore_ascii_case(&letter))
        })
    }

    fn toggle(&mut self, letter: char) {
        let checked = !self.checked(letter);
        if checked
            == (self.initial.is_empty()
                || self.initial.iter().any(|l| l.eq_ignore_ascii_case(&letter)))
        {
            self.edits.remove(&letter);
        } else {
            self.edits.insert(letter, checked);
        }
    }

    fn for_save(
        &self,
        available: &[char],
        loading: bool,
    ) -> Result<Option<Vec<char>>, &'static str> {
        if self.edits.is_empty() {
            return Ok(Some(self.initial.clone()));
        }
        if loading {
            return Ok(None);
        }
        let mut candidates = self
            .initial
            .iter()
            .map(char::to_ascii_uppercase)
            .collect::<Vec<_>>();
        candidates.extend_from_slice(available);
        candidates.extend(self.edits.keys().copied());
        candidates.sort_unstable();
        candidates.dedup();
        candidates.retain(|l| self.checked(*l));
        if candidates.is_empty() {
            return Err("请至少选择一个索引磁盘。");
        }
        // 本次取消的盘即使在检测期间离线，也不能借“全部盘”重新启用。
        let excluded = self.edits.values().any(|checked| !checked);
        if !excluded
            && candidates.len() == available.len()
            && available.iter().all(|l| candidates.contains(l))
        {
            candidates.clear();
        }
        Ok(Some(candidates))
    }
}

#[derive(Clone, Copy)]
struct Fonts {
    body: HFONT,
    semi: HFONT,
    small: HFONT,
    mono: HFONT,
    heading: HFONT,
    icon: HFONT,
}

unsafe fn make_fonts(dpi: i32) -> Fonts {
    let sc = |v: i32| v * dpi / 96;
    Fonts {
        body: paint::ui_font(sc(13), 400),
        semi: paint::ui_font(sc(13), 600),
        small: paint::ui_font(sc(12), 400),
        mono: paint::mono_font(sc(12), 400),
        heading: paint::heading_font(sc(18), 600),
        icon: paint::icon_font(sc(11), 400),
    }
}

unsafe fn delete_fonts(f: Fonts) {
    for font in [f.body, f.semi, f.small, f.mono, f.heading, f.icon] {
        let _ = DeleteObject(HGDIOBJ(font.0));
    }
}

struct SUi {
    hwnd: HWND,
    content: HWND,
    /// 输入框：0 = 热键（Search 页）、1 = 结果上限（Search 页）、2 = 最近条数（Popup 页）。
    edits: [HWND; 3],
    tab: Tab,
    initial: ss_config::Settings,
    keyboard_focus: Option<Hit>,
    drives: Vec<DriveRow>,
    volumes_loading: bool,
    /// 后台卷列表首次返回时据此还原勾选态。
    drive_selection: DriveSelection,
    save_after_scan: bool,
    exclude: Vec<String>,
    presets: Vec<String>,
    favorites: Vec<String>,
    hide_system: bool,
    autostart: bool,
    autostart_edited: bool,
    popup: bool,
    show_favorites: bool,
    show_recent: bool,
    show_open: bool,
    popup_colors: ss_config::PopupColors,
    stats: String,
    hotkey_hint: Option<String>,
    limit_hint: Option<String>,
    recent_hint: Option<String>,
    foot_hint: Option<String>,
    foot_error: bool,
    fonts: Fonts,
    dpi: i32,
    scroll: i32,
    total_h: i32,
    hits: Vec<(RECT, Hit)>,
    chrome_hits: Vec<(RECT, Hit)>,
    hover: Option<Hit>,
    drag_grab: Option<i32>,
}

impl SUi {
    fn modified(&self) -> bool {
        let s = &self.initial;
        !self.drive_selection.edits.is_empty()
            || self.exclude != s.exclude_dirs
            || self.presets != s.preset_folders
            || self.hide_system != s.hide_system
            || (self.autostart_edited && self.autostart != s.autostart)
            || self.popup != s.popup_enabled
            || self.show_favorites != s.popup_show_favorites
            || self.show_recent != s.popup_show_recent
            || self.show_open != s.popup_show_open
            || self.popup_colors != s.popup_colors
            || get_text(self.edits[0]) != s.hotkey
            || get_text(self.edits[1]) != s.result_limit.to_string()
            || get_text(self.edits[2]) != s.recent_max.to_string()
    }

    fn flag_mut(&mut self, f: Flag) -> &mut bool {
        match f {
            Flag::HideSystem => &mut self.hide_system,
            Flag::Autostart => &mut self.autostart,
            Flag::Popup => &mut self.popup,
            Flag::ShowFavorites => &mut self.show_favorites,
            Flag::ShowRecent => &mut self.show_recent,
            Flag::ShowOpen => &mut self.show_open,
            Flag::PopupColors => &mut self.popup_colors.enabled,
        }
    }

    fn folders_mut(&mut self, which: Folders) -> &mut Vec<String> {
        match which {
            Folders::Exclude => &mut self.exclude,
            Folders::Preset => &mut self.presets,
        }
    }
}

thread_local! {
    static SUI: RefCell<Option<SUi>> = const { RefCell::new(None) };
}

/// 通知已打开的设置窗刷新索引统计与盘状态（可跨线程调用）。
pub fn post_refresh() {
    let raw = SETTINGS_HWND.load(Ordering::Relaxed);
    if raw != 0 {
        let h = HWND(raw as *mut c_void);
        let _ = unsafe { PostMessageW(Some(h), WM_APP_SETTINGS_REFRESH, WPARAM(0), LPARAM(0)) };
    }
}

/// 计划任务结果在 UI 线程更新。设置窗已关闭时由托盘显示失败原因。
pub(crate) fn show_autostart_result(error: Option<&str>) -> bool {
    let shown = SUI.with(|c| {
        let mut state = c.borrow_mut();
        let Some(u) = state.as_mut() else { return false };
        if !u.autostart_edited {
            u.autostart = crate::autostart::displayed();
            u.initial.autostart = u.autostart;
        }
        u.foot_hint = error.map(str::to_owned);
        u.foot_error = error.is_some();
        true
    });
    if shown {
        invalidate_content();
        invalidate_frame();
    }
    shown
}

fn send(hwnd: HWND, msg: u32, w: usize, l: isize) -> isize {
    unsafe { SendMessageW(hwnd, msg, Some(WPARAM(w)), Some(LPARAM(l))).0 }
}

fn get_text(hwnd: HWND) -> String {
    let len = send(hwnd, WM_GETTEXTLENGTH, 0, 0) as usize;
    if len == 0 {
        return String::new();
    }
    let mut buf = vec![0u16; len + 1];
    let n = send(hwnd, WM_GETTEXT, buf.len(), buf.as_mut_ptr() as isize) as usize;
    String::from_utf16_lossy(&buf[..n.min(buf.len())])
}

unsafe fn pick_folder(owner: HWND) -> Option<String> {
    let dlg: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
    let opts = dlg.GetOptions().ok()?;
    dlg.SetOptions(opts | FOS_PICKFOLDERS).ok()?;
    if dlg.Show(Some(owner)).is_err() {
        return None;
    }
    let item = dlg.GetResult().ok()?;
    let pw = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
    let s = pw.to_string().ok()?;
    CoTaskMemFree(Some(pw.0 as *const c_void));
    Some(s)
}

/// 打开设置窗口（若已开则前置并异步刷新磁盘信息）。
pub fn open() {
    if let Some(h) = SUI.with(|c| c.borrow().as_ref().map(|u| u.hwnd)) {
        unsafe {
            let _ = ShowWindow(h, SW_SHOW);
            let _ = SetForegroundWindow(h);
        }
        start_volume_scan(h);
        return;
    }
    let _ = unsafe { create() };
}

fn drive_status(s: &DriveStatus) -> (String, StatusColor) {
    match (&s.state, &s.last_error) {
            (DriveState::Failed { reason }, _) => (format!("失败：{reason}"), StatusColor::Error),
            (DriveState::Ready, Some(e)) => (format!("已就绪，{e}"), StatusColor::Error),
            (DriveState::Ready, None) => match crate::synced_secs_ago() {
                Some(secs) if secs < 60 => (format!("已就绪 · {secs} 秒前更新"), StatusColor::Ready),
                _ => ("已就绪".to_string(), StatusColor::Ready),
            },
            (DriveState::Building { done, estimated }, _) => {
                if let Some(percent) = done.saturating_mul(100).checked_div(*estimated) {
                    let pct = percent.min(99);
                    (format!("建立索引中 {pct}%"), StatusColor::Neutral)
                } else {
                    ("建立索引中".to_string(), StatusColor::Neutral)
                }
            }
            (DriveState::Loading, _) => ("读取缓存中".to_string(), StatusColor::Neutral),
    }
}

/// 由异步读取到的卷列表与当前 Catalog 状态合成表格行。
fn build_drive_rows(volumes: &[VolumeInfo], selection: &DriveSelection) -> Vec<DriveRow> {
    let (statuses, counts) = crate::CATALOG
        .get()
        .and_then(|cat| {
            cat.read()
                .as_ref()
                .map(|c| (c.drive_statuses(), c.drive_node_counts()))
        })
        .map_or((None, Vec::new()), |(s, n)| (Some(s), n));
    volumes
        .iter()
        .map(|v| {
            let current = statuses.as_ref().and_then(|all| all.iter().find(|s| s.letter == v.letter));
            let (status, status_color) = if !v.indexable {
                (v.reason.clone().unwrap_or_else(|| "不支持索引".into()), StatusColor::Neutral)
            } else if let Some(s) = current {
                drive_status(s)
            } else if statuses.is_none() {
                ("正在检测索引".into(), StatusColor::Neutral)
            } else {
                ("未加入索引".into(), StatusColor::Neutral)
            };
            let files = counts
                .iter()
                .find(|(l, _)| *l == v.letter)
                .map_or("—".to_string(), |(_, n)| compact(*n));
            DriveRow {
                letter: v.letter,
                title: if v.label.is_empty() {
                    format!("{}:", v.letter)
                } else {
                    format!("{}: {}", v.letter, v.label)
                },
                file_system: if v.file_system.is_empty() {
                    "—".to_string()
                } else {
                    v.file_system.clone()
                },
                files,
                status,
                status_color,
                in_catalog: statuses.as_ref().map(|_| current.is_some()),
                indexable: v.indexable,
                checked: v.indexable && selection.checked(v.letter),
            }
        })
        .collect()
}

/// 打开窗口瞬间先用内存中的 Catalog 给出占位行，无需等磁盘 IO。
fn quick_drive_rows(selection: &DriveSelection) -> Vec<DriveRow> {
    let Some((statuses, counts)) = crate::CATALOG
        .get()
        .and_then(|cat| {
            cat.read()
                .as_ref()
                .map(|c| (c.drive_statuses(), c.drive_node_counts()))
        })
    else {
        return Vec::new();
    };
    statuses
        .iter()
        .map(|s| {
            let files = counts
                .iter()
                .find(|(l, _)| *l == s.letter)
                .map_or("—".to_string(), |(_, n)| compact(*n));
            let (status, status_color) = drive_status(s);
            DriveRow {
                letter: s.letter,
                title: format!("{}:", s.letter),
                file_system: "NTFS".to_string(),
                files,
                status,
                status_color,
                in_catalog: Some(true),
                indexable: true,
                checked: selection.checked(s.letter),
            }
        })
        .collect()
}

fn start_volume_scan(hwnd: HWND) {
    let raw = hwnd.0 as isize;
    std::thread::spawn(move || {
        let volumes = ss_core::list_volumes();
        let boxed = Box::into_raw(Box::new(volumes));
        let target = HWND(raw as *mut c_void);
        let posted = unsafe {
            PostMessageW(
                Some(target),
                WM_APP_VOLUMES_READY,
                WPARAM(0),
                LPARAM(boxed as isize),
            )
        };
        if posted.is_err() {
            drop(unsafe { Box::from_raw(boxed) });
        }
    });
}

fn stats_text() -> String {
    match crate::CATALOG
        .get()
        .and_then(|cat| cat.read().as_ref().map(|c| (c.total_nodes(), c.memory_bytes())))
    {
        Some((nodes, memory)) => index_stats(nodes, memory, crate::synced_secs_ago()),
        None => "索引建立中".to_string(),
    }
}

fn on_volumes_ready(volumes: Vec<VolumeInfo>) {
    let stats = stats_text();
    let save = SUI.with(|c| {
        let mut b = c.borrow_mut();
        let Some(u) = b.as_mut() else { return false };
        u.drives = build_drive_rows(&volumes, &u.drive_selection);
        u.volumes_loading = false;
        u.stats = stats;
        std::mem::take(&mut u.save_after_scan)
    });
    if save {
        set_foot_hint(None, false);
        apply_and_close();
        return;
    }
    invalidate_content();
}

unsafe fn create() -> windows::core::Result<()> {
    let hinstance = HINSTANCE(GetModuleHandleW(None)?.0);
    let class = w!("SaveSearchSettings");
    let wc = WNDCLASSW {
        lpfnWndProc: Some(wndproc),
        hInstance: hinstance,
        lpszClassName: class,
        hCursor: LoadCursorW(None, IDC_ARROW)?,
        hIcon: crate::load_app_icon(0, 0).unwrap_or_default(),
        ..Default::default()
    };
    RegisterClassW(&wc);

    let content_class = w!("SaveSearchSettingsContent");
    let wcc = WNDCLASSW {
        lpfnWndProc: Some(content_proc),
        hInstance: hinstance,
        lpszClassName: content_class,
        hCursor: LoadCursorW(None, IDC_ARROW)?,
        ..Default::default()
    };
    RegisterClassW(&wcc);

    let hwnd = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        class,
        w!("SaveSearch 设置"),
        WINDOW_STYLE(CAPTION_DLG | WS_CLIPCHILDREN_RAW) | WS_THICKFRAME,
        0,
        0,
        WINDOW_W,
        WINDOW_H,
        None,
        None,
        Some(hinstance),
        None,
    )?;

    let dpi = GetDpiForWindow(hwnd).max(96) as i32;
    let sc = |v: i32| v * dpi / 96;

    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
    let wr = if GetMonitorInfoW(mon, &mut mi).as_bool() {
        mi.rcWork
    } else {
        RECT {
            left: 0,
            top: 0,
            right: GetSystemMetrics(SM_CXSCREEN),
            bottom: GetSystemMetrics(SM_CYSCREEN),
        }
    };
    let ww = sc(WINDOW_W).min((wr.right - wr.left - sc(16)).max(1));
    let wh = sc(WINDOW_H).min((wr.bottom - wr.top - sc(24)).max(1));
    let _ = MoveWindow(
        hwnd,
        wr.left + (wr.right - wr.left - ww) / 2,
        wr.top + (wr.bottom - wr.top - wh) / 2,
        ww,
        wh,
        false,
    );

    let content = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        content_class,
        PCWSTR::null(),
        WINDOW_STYLE(WS_CHILD_RAW | WS_VISIBLE_RAW | WS_CLIPCHILDREN_RAW),
        0,
        0,
        10,
        10,
        Some(hwnd),
        None,
        Some(hinstance),
        None,
    )?;

    let mut s = ss_config::load_settings();
    s.autostart = crate::autostart::displayed();
    let fonts = make_fonts(dpi);
    let make_edit = |value: &str, style: u32| -> HWND {
        let v = crate::wide(value);
        let h = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("EDIT"),
            PCWSTR(v.as_ptr()),
            WINDOW_STYLE(WS_CHILD_RAW | WS_TABSTOP_RAW | ES_AUTOHSCROLL | style),
            0,
            0,
            10,
            10,
            Some(content),
            None,
            Some(hinstance),
            None,
        )
        .unwrap_or(HWND(std::ptr::null_mut()));
        send(h, WM_SETFONT, fonts.body.0 as usize, 1);
        h
    };
    let edits = [
        make_edit(&s.hotkey, 0),
        make_edit(&s.result_limit.to_string(), ES_NUMBER),
        make_edit(&s.recent_max.to_string(), ES_NUMBER),
    ];
    let hotkey_hint = crate::hotkey_failed().then(|| "这个组合已被其他程序占用，请换一个。".to_string());
    // 若启动时热键冲突，默认直接打开「搜索」页方便用户马上改键
    let initial_tab = if hotkey_hint.is_some() {
        Tab::Search
    } else {
        Tab::Drives
    };
    let drive_selection = DriveSelection { initial: s.indexed_drives.clone(), ..Default::default() };
    let initial_drives = quick_drive_rows(&drive_selection);

    SETTINGS_HWND.store(hwnd.0 as isize, Ordering::Relaxed);

    SUI.with(|c| {
        *c.borrow_mut() = Some(SUi {
            hwnd,
            content,
            edits,
            tab: initial_tab,
            initial: s.clone(),
            keyboard_focus: None,
            drives: initial_drives,
            volumes_loading: true,
            drive_selection,
            save_after_scan: false,
            exclude: s.exclude_dirs,
            presets: s.preset_folders,
            favorites: ss_config::favorites(),
            hide_system: s.hide_system,
            autostart: s.autostart,
            autostart_edited: false,
            popup: s.popup_enabled,
            show_favorites: s.popup_show_favorites,
            show_recent: s.popup_show_recent,
            show_open: s.popup_show_open,
            popup_colors: s.popup_colors,
            stats: stats_text(),
            hotkey_hint,
            limit_hint: None,
            recent_hint: None,
            foot_hint: s.autostart_error,
            foot_error: true,
            fonts,
            dpi,
            scroll: 0,
            total_h: 0,
            hits: Vec::new(),
            chrome_hits: Vec::new(),
            hover: None,
            drag_grab: None,
        });
    });

    layout_content();
    theme::apply_window(hwnd);
    let _ = ShowWindow(hwnd, SW_SHOW);
    let _ = SetForegroundWindow(hwnd);
    let _ = SetFocus(Some(hwnd));
    // 后台异步枚举完整卷列表，绝不阻塞 UI 线程
    start_volume_scan(hwnd);
    Ok(())
}

unsafe fn layout_content() {
    let Some((hwnd, content, dpi)) =
        SUI.with(|c| c.borrow().as_ref().map(|u| (u.hwnd, u.content, u.dpi)))
    else {
        return;
    };
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let wide = rc.right >= WIDE_MIN * dpi / 96;
    let nav_w = if wide { NAV_W * dpi / 96 } else { 0 };
    let top_h = if wide { 0 } else { TOP_H * dpi / 96 };
    let foot_h = FOOT_H * dpi / 96;
    let _ = MoveWindow(
        content,
        nav_w,
        top_h,
        rc.right - nav_w,
        (rc.bottom - top_h - foot_h).max(40),
        true,
    );
    relayout();
}

/// 一次内容走读：同时负责布局计算与 DIBSection 卡片绘制。
struct Walk<'a> {
    u: &'a SUi,
    hdc: Option<HDC>,
    t: Theme,
    width: i32,
    hits: Vec<(RECT, Hit)>,
    /// 本页可见输入框的目标矩形（`None` 表示不在当前 Tab）。
    edit_rects: [Option<RECT>; 3],
}

impl Walk<'_> {
    fn sc(&self, v: i32) -> i32 {
        v * self.u.dpi / 96
    }

    fn rect(&self, x: i32, y: i32, w: i32, h: i32) -> RECT {
        let (left, top) = (self.sc(x), self.sc(y) - self.u.scroll);
        RECT {
            left,
            top,
            right: left + self.sc(w),
            bottom: top + self.sc(h),
        }
    }

    fn logical_width(&self) -> i32 {
        self.width * 96 / self.u.dpi
    }

    unsafe fn text(&self, s: &str, mut r: RECT, color: u32, font: HFONT, flags: DRAW_TEXT_FORMAT) {
        if let Some(hdc) = self.hdc {
            text(
                hdc,
                s,
                &mut r,
                color,
                font,
                flags | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
            );
        }
    }

    unsafe fn divider(&self, y: i32) {
        if let Some(hdc) = self.hdc {
            let w = self.logical_width() - SIDE * 2 - 8;
            let r = self.rect(SIDE, y, w, 1);
            paint::fill_rect(
                hdc,
                RECT {
                    bottom: r.top + 1,
                    ..r
                },
                self.t.border,
            );
        }
    }

    unsafe fn section_title(&self, title: &str, y: i32) {
        let w = self.logical_width() - SIDE * 2 - 8;
        self.text(
            title,
            self.rect(SIDE + 2, y, w, 20),
            self.t.fg,
            self.u.fonts.heading,
            DT_LEFT | DT_END_ELLIPSIS,
        );
    }

    unsafe fn toggle_row(
        &mut self,
        title: &str,
        sub: &str,
        y: i32,
        on: bool,
        enabled: bool,
        hit: Hit,
    ) -> i32 {
        let card_w = self.logical_width() - SIDE * 2 - 8;
        let row_h = if sub.is_empty() { 44 } else { 52 };
        let toggle_w = 38;
        let toggle_h = 20;
        let tx = SIDE + card_w - 14 - toggle_w;
        let ty = y + (row_h - toggle_h) / 2;
        let tr = self.rect(tx, ty, toggle_w, toggle_h);
        if let Some(hdc) = self.hdc {
            paint::toggle_switch(hdc, tr, on, self.u.hover == Some(hit), enabled);
        }
        let fg = if enabled { self.t.fg } else { self.t.path_fg };
        let text_w = tx - (SIDE + 14) - 12;
        if sub.is_empty() {
            self.text(
                title,
                self.rect(SIDE + 14, y, text_w, row_h),
                fg,
                self.u.fonts.semi,
                DT_LEFT | DT_END_ELLIPSIS,
            );
        } else {
            self.text(
                title,
                self.rect(SIDE + 14, y + 7, text_w, 20),
                fg,
                self.u.fonts.semi,
                DT_LEFT | DT_END_ELLIPSIS,
            );
            self.text(
                sub,
                self.rect(SIDE + 14, y + 27, text_w, 18),
                self.t.path_fg,
                self.u.fonts.small,
                DT_LEFT | DT_END_ELLIPSIS,
            );
        }
        if enabled {
            self.hits.push((self.rect(SIDE + 10, y + 2, card_w - 20, row_h - 4), hit));
        }
        y + row_h
    }

    unsafe fn button(&mut self, s: &str, x: i32, y: i32, hit: Hit) -> i32 {
        let w = if let Some(hdc) = self.hdc {
            measure_in(hdc, self.u.fonts.small, s) * 96 / self.u.dpi + 26
        } else {
            paint::measure(self.u.fonts.small, s) * 96 / self.u.dpi + 26
        };
        let r = self.rect(x, y, w, 28);
        if let Some(hdc) = self.hdc {
            let fill = if self.u.hover == Some(hit) {
                self.t.sel_bg
            } else {
                self.t.shell_bg
            };
            let edge = if self.u.hover == Some(hit) {
                self.t.accent
            } else {
                self.t.border
            };
            paint::round_rect(hdc, r, self.sc(RADIUS), fill, Some(edge), self.t.bg);
        }
        self.text(s, r, self.t.fg, self.u.fonts.small, DT_CENTER);
        self.hits.push((r, hit));
        w
    }

    unsafe fn input_row(
        &mut self,
        label: &str,
        sub: &str,
        edit_idx: usize,
        y: i32,
        input_w: i32,
        hint: Option<&str>,
    ) -> i32 {
        let card_w = self.logical_width() - SIDE * 2 - 8;
        let input_w = input_w.min((card_w * 2 / 5).max(58));
        let ix = SIDE + card_w - 14 - input_w;
        let r = self.rect(ix, y + 10, input_w, INPUT_H);
        if let Some(hdc) = self.hdc {
            let edge = if hint.is_some() {
                self.t.err
            } else {
                self.t.border_strong
            };
            paint::round_rect(hdc, r, self.sc(RADIUS), self.t.bg, Some(edge), self.t.bg);
        }
        let inner_h = self.sc(19);
        let top = r.top + (r.bottom - r.top - inner_h) / 2;
        self.edit_rects[edit_idx] = Some(RECT {
            left: r.left + self.sc(9),
            top,
            right: r.right - self.sc(8),
            bottom: top + inner_h,
        });
        self.hits.push((r, Hit::Edit(edit_idx)));
        let text_w = ix - (SIDE + 14) - 12;
        self.text(
            label,
            self.rect(SIDE + 14, y + 7, text_w, 20),
            self.t.fg,
            self.u.fonts.semi,
            DT_LEFT | DT_END_ELLIPSIS,
        );
        self.text(
            sub,
            self.rect(SIDE + 14, y + 27, text_w, 18),
            self.t.path_fg,
            self.u.fonts.small,
            DT_LEFT | DT_END_ELLIPSIS,
        );
        let mut next_y = y + 50;
        if let Some(h) = hint {
            self.text(
                h,
                self.rect(SIDE + 14, next_y - 2, card_w - 28, 18),
                self.t.err,
                self.u.fonts.small,
                DT_LEFT | DT_END_ELLIPSIS,
            );
            next_y += 20;
        }
        next_y
    }

    unsafe fn path_row(&mut self, s: &str, x: i32, y: i32, w: i32, icons: &[(&str, Hit)]) {
        let r = self.rect(x, y, w, ROW_H - 4);
        if let Some(hdc) = self.hdc {
            paint::round_rect(hdc, r, self.sc(RADIUS), self.t.shell_bg, Some(self.t.border), self.t.bg);
        }
        let icon_w = 24;
        let reserve = 8 + icons.len() as i32 * icon_w;
        self.text(
            s,
            self.rect(x + 10, y, w - 10 - reserve, ROW_H - 4),
            self.t.fg,
            self.u.fonts.mono,
            DT_LEFT | DT_PATH_ELLIPSIS,
        );
        let mut ix = x + w - 4 - icons.len() as i32 * icon_w;
        for (glyph, hit) in icons {
            let b = self.rect(ix, y + 3, icon_w - 2, ROW_H - 10);
            let hovered = self.u.hover == Some(*hit);
            if let (Some(hdc), true) = (self.hdc, hovered) {
                paint::round_rect(hdc, b, self.sc(4), self.t.sel_bg, None, self.t.shell_bg);
            }
            self.text(
                glyph,
                b,
                if hovered { self.t.accent } else { self.t.path_fg },
                self.u.fonts.icon,
                DT_CENTER,
            );
            self.hits.push((b, *hit));
            ix += icon_w;
        }
    }

    unsafe fn run_drives(&mut self) -> i32 {
        let card_w = self.logical_width() - SIDE * 2 - 8;
        let mut y = 14;
        self.section_title("本机磁盘", y);
        y += 24;

        let stacked = card_w < 370;
        let row_h = if stacked { 76 } else { 52 };
        self.divider(y);

        let mut cy = y;
        if self.u.drives.is_empty() {
            self.text(
                if self.u.volumes_loading {
                    "正在后台检测磁盘卷列表…"
                } else {
                    "没有检测到可显示的磁盘卷。"
                },
                self.rect(SIDE + 14, cy, card_w - 28, row_h),
                self.t.path_fg,
                self.u.fonts.small,
                DT_LEFT,
            );
            cy += row_h;
        } else {
            for (i, d) in self.u.drives.iter().enumerate() {
                if i > 0 {
                    self.divider(cy);
                }
                // 盘符标识、卷名与文件数在左；当前状态和选择开关在右。
                if let Some(hdc) = self.hdc {
                    let badge = self.rect(SIDE + 3, cy + 14, 26, 23);
                    paint::round_rect(hdc, badge, self.sc(2), self.t.sel_bg, Some(self.t.border), self.t.bg);
                    self.text(&d.letter.to_string(), badge, self.t.accent, self.u.fonts.mono, DT_CENTER);
                }
                // 右侧 Toggle 开关（勾选是否参与索引）
                let toggle_w = 38;
                let tx = SIDE + card_w - 4 - toggle_w;
                let tr = self.rect(tx, cy + 16, toggle_w, 20);
                if let Some(hdc) = self.hdc {
                    paint::toggle_switch(
                        hdc,
                        tr,
                        d.checked,
                        self.u.hover == Some(Hit::Drive(d.letter)),
                        d.indexable,
                    );
                }
                if d.indexable {
                    self.hits.push((self.rect(SIDE, cy, card_w, row_h), Hit::Drive(d.letter)));
                }
                let name_x = SIDE + 37;
                let name_w = if stacked { tx - name_x - 6 } else { (tx - name_x - 12) * 5 / 11 };
                self.text(
                    &d.title,
                    self.rect(name_x, cy + 8, name_w, 20),
                    self.t.fg,
                    self.u.fonts.semi,
                    DT_LEFT | DT_END_ELLIPSIS,
                );
                let volume_info = if d.files == "—" { d.file_system.clone() }
                    else { format!("{} · {} 个文件", d.file_system, d.files) };
                self.text(
                    &volume_info,
                    self.rect(name_x, cy + 27, name_w, 18),
                    self.t.path_fg,
                    self.u.fonts.small,
                    DT_LEFT | DT_END_ELLIPSIS,
                );
                let modified = self.u.drive_selection.edits.contains_key(&d.letter);
                let pending = d.indexable && d.in_catalog.is_some_and(|indexed| indexed != d.checked);
                let next = if modified || pending {
                    match (d.checked, modified, pending) {
                        (true, true, true) => "待保存 · 下次启动加入",
                        (false, true, true) => "待保存 · 下次启动移出",
                        (true, false, true) => "下次启动加入",
                        (false, false, true) => "下次启动移出",
                        _ => "待保存",
                    }
                } else { "" };
                if stacked {
                    let flags = DT_LEFT | DT_END_ELLIPSIS;
                    let status_y = if next.is_empty() { cy + 46 } else { cy + 41 };
                    self.text(&d.status, self.rect(name_x, status_y, card_w - 40, 17),
                        d.status_color.value(self.t), self.u.fonts.small, flags);
                    self.text(next, self.rect(name_x, cy + 58, card_w - 40, 16),
                        self.t.accent, self.u.fonts.small, flags);
                } else {
                    let state_x = name_x + name_w + 5;
                    let state_width = tx - state_x - 7;
                    let state_y = if next.is_empty() { cy + 14 } else { cy + 4 };
                    self.text(&d.status, self.rect(state_x, state_y, state_width, 23),
                        d.status_color.value(self.t), self.u.fonts.small, DT_RIGHT | DT_END_ELLIPSIS);
                    self.text(next, self.rect(state_x, cy + 26, state_width, 19),
                        self.t.accent, self.u.fonts.small, DT_RIGHT | DT_END_ELLIPSIS);
                }
                cy += row_h;
            }
            if self.u.volumes_loading {
                self.divider(cy);
                self.text(
                    "正在检测其他磁盘卷…",
                    self.rect(SIDE + 14, cy, card_w - 28, 26),
                    self.t.path_fg,
                    self.u.fonts.small,
                    DT_LEFT,
                );
                cy += 26;
            }
        }
        y = cy + 16;

        self.section_title("索引维护", y);
        y += 24;
        self.divider(y);
        self.text(
            &self.u.stats,
            self.rect(SIDE + 14, y + 10, card_w - 120, 20),
            self.t.fg,
            self.u.fonts.semi,
            DT_LEFT | DT_END_ELLIPSIS,
        );
        self.text(
            "重建期间仍可搜索现有索引。",
            self.rect(SIDE + 14, y + 31, card_w - 120, 18),
            self.t.path_fg,
            self.u.fonts.small,
            DT_LEFT | DT_END_ELLIPSIS,
        );
        self.button("重建索引", SIDE + card_w - 94, y + 15, Hit::Rebuild);
        y + 58 + 16
    }

    unsafe fn run_search(&mut self) -> i32 {
        let card_w = self.logical_width() - SIDE * 2 - 8;
        let mut y = 14;
        self.section_title("常规与快捷键", y);
        y += 24;

        self.divider(y);
        let mut cy = y;
        cy = self.input_row(
            "全局呼出热键",
            "例如 Alt+Space、Ctrl+Shift+K 或 F12",
            0,
            cy,
            180,
            self.u.hotkey_hint.as_deref(),
        );
        self.divider(cy);
        cy = self.input_row(
            "搜索结果上限",
            "限制单次展示条数（20 到 5000）",
            1,
            cy,
            120,
            self.u.limit_hint.as_deref(),
        );
        self.divider(cy);
        cy = self.toggle_row(
            "隐藏系统与隐藏文件",
            "屏蔽带隐藏/系统属性的文件及其子目录（如 $Recycle.Bin、AppData）",
            cy,
            self.u.hide_system,
            true,
            Hit::Flag(Flag::HideSystem),
        );
        self.divider(cy);
        cy = self.toggle_row(
            "开机自启（免 UAC 计划任务）",
            "登录 Windows 后静默常驻系统托盘",
            cy,
            self.u.autostart,
            true,
            Hit::Flag(Flag::Autostart),
        );
        y = cy + 16;

        // 排除目录卡片
        y = self.folder_card(
            "排除目录（不参与搜索）",
            "还没有配置排除目录。",
            Folders::Exclude,
            &self.u.exclude.clone(),
            y,
            card_w,
        );
        // 预设文件夹卡片
        y = self.folder_card(
            "预设文件夹（出现在搜索范围下拉中）",
            "还没有添加预设文件夹。",
            Folders::Preset,
            &self.u.presets.clone(),
            y,
            card_w,
        );
        y
    }

    unsafe fn folder_card(
        &mut self,
        title: &str,
        empty_tip: &str,
        which: Folders,
        items: &[String],
        mut y: i32,
        card_w: i32,
    ) -> i32 {
        self.section_title(title, y);
        y += 24;
        let list_h = if items.is_empty() {
            28
        } else {
            items.len() as i32 * ROW_H
        };
        let card_h = 12 + list_h + 36;
        self.divider(y);
        let mut cy = y + 10;
        if items.is_empty() {
            self.text(
                empty_tip,
                self.rect(SIDE + 14, cy, card_w - 28, 24),
                self.t.path_fg,
                self.u.fonts.small,
                DT_LEFT,
            );
            cy += 28;
        } else {
            for (i, path) in items.iter().enumerate() {
                self.path_row(
                    path,
                    SIDE + 14,
                    cy,
                    card_w - 28,
                    &[("\u{E711}", Hit::Remove(which, i))],
                );
                cy += ROW_H;
            }
        }
        self.button("添加文件夹…", SIDE + 14, cy + 2, Hit::Add(which));
        y + card_h + 16
    }

    unsafe fn run_popup(&mut self) -> i32 {
        let card_w = self.logical_width() - SIDE * 2 - 8;
        let mut y = 14;
        self.section_title("保存 / 打开对话框快选浮窗", y);
        y += 24;

        self.divider(y);
        let mut cy = y;
        cy = self.toggle_row(
            "启用快选浮窗",
            "系统弹出保存、打开或上传对话框时自动出现在下方",
            cy,
            self.u.popup,
            true,
            Hit::Flag(Flag::Popup),
        );
        self.divider(cy);
        cy = self.toggle_row(
            "显示「已打开」的资源管理器文件夹",
            "",
            cy,
            self.u.show_open,
            self.u.popup,
            Hit::Flag(Flag::ShowOpen),
        );
        self.divider(cy);
        cy = self.toggle_row(
            "显示「收藏」文件夹",
            "",
            cy,
            self.u.show_favorites,
            self.u.popup,
            Hit::Flag(Flag::ShowFavorites),
        );
        self.divider(cy);
        cy = self.toggle_row(
            "显示「最近打开」位置",
            "",
            cy,
            self.u.show_recent,
            self.u.popup,
            Hit::Flag(Flag::ShowRecent),
        );
        self.divider(cy);
        cy = self.input_row(
            "最近位置保留条数",
            "最多记录的历史目录数（0 到 50）",
            2,
            cy,
            100,
            self.u.recent_hint.as_deref(),
        );
        self.divider(cy);
        cy = self.toggle_row(
            "按来源显示底色",
            "分别设置已打开、收藏和最近位置的颜色",
            cy,
            self.u.popup_colors.enabled,
            self.u.popup,
            Hit::Flag(Flag::PopupColors),
        );

        // 色样和名称分别绘制，深色自定义底色不会影响名称的对比度。
        let colors_on = self.u.popup && self.u.popup_colors.enabled;
        let narrow = card_w < 425;
        let gap = 6;
        let inner_w = card_w - 28;
        let reset_w = 78;
        let colors_w = if narrow { inner_w } else { inner_w - reset_w - gap };
        let sw_w = (colors_w - gap * 2) / 3;
        let specs = [
            ("已打开", self.u.popup_colors.open, PopupColor::Open),
            ("收藏", self.u.popup_colors.favorite, PopupColor::Favorite),
            ("最近", self.u.popup_colors.recent, PopupColor::Recent),
        ];
        for (i, (label, color, which)) in specs.into_iter().enumerate() {
            let sx = SIDE + 14 + i as i32 * (sw_w + gap);
            let sr = self.rect(sx, cy + 8, sw_w, 30);
            let hit = Hit::Color(which);
            if let Some(hdc) = self.hdc {
                let hover = colors_on && self.u.hover == Some(hit);
                let surface = if hover { self.t.hover_bg } else { self.t.bg };
                paint::round_rect(hdc, sr, self.sc(3), surface, Some(self.t.border), self.t.bg);
                paint::round_rect(hdc, self.rect(sx + 5, cy + 16, 13, 13), self.sc(2),
                    if colors_on { color } else { self.t.alt_bg }, Some(self.t.border_strong), surface);
                self.text(label, self.rect(sx + 22, cy + 8, sw_w - 24, 30),
                    if colors_on { self.t.fg } else { self.t.path_fg }, self.u.fonts.small, DT_LEFT | DT_END_ELLIPSIS);
            }
            if colors_on { self.hits.push((sr, hit)); }
        }
        if self.u.popup {
            self.button("恢复默认", if narrow { SIDE + 14 } else { SIDE + card_w - 14 - reset_w },
                cy + if narrow { 43 } else { 9 }, Hit::ResetColors);
        }
        y = cy + if narrow { 86 } else { 58 };

        // 收藏夹管理卡片
        self.section_title("收藏夹管理（排序与删除立即生效）", y);
        y += 24;
        let favs = self.u.favorites.clone();
        let fav_h = if favs.is_empty() {
            36
        } else {
            16 + favs.len() as i32 * ROW_H
        };
        self.divider(y);
        if favs.is_empty() {
            self.text(
                "还没有收藏。在快选浮窗里右键任意文件夹即可添加到收藏。",
                self.rect(SIDE + 14, y, card_w - 28, 36),
                self.t.path_fg,
                self.u.fonts.small,
                DT_LEFT,
            );
        } else {
            let mut fy = y + 10;
            for (i, path) in favs.iter().enumerate() {
                self.path_row(
                    path,
                    SIDE + 14,
                    fy,
                    card_w - 28,
                    &[
                        ("\u{E74A}", Hit::FavUp(i)),
                        ("\u{E74B}", Hit::FavDown(i)),
                        ("\u{E711}", Hit::FavRemove(i)),
                    ],
                );
                fy += ROW_H;
            }
        }
        y + fav_h + 16
    }

    unsafe fn run(&mut self) -> i32 {
        match self.u.tab {
            Tab::Drives => self.run_drives(),
            Tab::Search => self.run_search(),
            Tab::Popup => self.run_popup(),
        }
    }
}

fn relayout() {
    let Some(content) = SUI.with(|c| c.borrow().as_ref().map(|u| u.content)) else {
        return;
    };
    let mut rc = RECT::default();
    let _ = unsafe { GetClientRect(content, &mut rc) };
    let total = SUI.with(|c| {
        let b = c.borrow();
        let u = b.as_ref()?;
        let mut walk = Walk {
            u,
            hdc: None,
            t: theme::current(),
            width: rc.right,
            hits: Vec::new(),
            edit_rects: [None, None, None],
        };
        Some(unsafe { walk.run() } * u.dpi / 96)
    });
    let Some(total_h) = total else {
        return;
    };
    SUI.with(|c| {
        if let Some(u) = c.borrow_mut().as_mut() {
            u.total_h = total_h;
            u.scroll = u.scroll.clamp(0, (total_h - rc.bottom).max(0));
        }
    });
    let placed = SUI.with(|c| {
        let b = c.borrow();
        let u = b.as_ref()?;
        let mut walk = Walk {
            u,
            hdc: None,
            t: theme::current(),
            width: rc.right,
            hits: Vec::new(),
            edit_rects: [None, None, None],
        };
        unsafe { walk.run() };
        Some((walk.hits, walk.edit_rects, u.edits))
    });
    let Some((hits, rects, edits)) = placed else {
        return;
    };
    SUI.with(|c| {
        if let Some(u) = c.borrow_mut().as_mut() {
            u.hits = hits;
        }
    });
    for (edit, maybe_r) in edits.iter().zip(rects) {
        unsafe {
            match maybe_r {
                Some(r) => {
                    let _ = MoveWindow(*edit, r.left, r.top, r.right - r.left, r.bottom - r.top, true);
                    let _ = ShowWindow(*edit, SW_SHOW);
                }
                None => {
                    let _ = ShowWindow(*edit, SW_HIDE);
                }
            }
        }
    }
}

fn invalidate_content() {
    relayout();
    if let Some(content) = SUI.with(|c| c.borrow().as_ref().map(|u| u.content)) {
        let _ = unsafe { InvalidateRect(Some(content), None, false) };
    }
    invalidate_frame();
}

fn invalidate_frame() {
    if let Some(hwnd) = SUI.with(|c| c.borrow().as_ref().map(|u| u.hwnd)) {
        let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
    }
}

fn switch_tab(tab: Tab) {
    let changed = SUI.with(|c| {
        c.borrow_mut().as_mut().is_some_and(|u| {
            if u.tab == tab {
                return false;
            }
            u.tab = tab;
            u.scroll = 0;
            u.hover = None;
            true
        })
    });
    if changed {
        invalidate_content();
        invalidate_frame();
    }
}

fn scroll_by(delta: i32) {
    SUI.with(|c| {
        if let Some(u) = c.borrow_mut().as_mut() {
            u.scroll += delta;
        }
    });
    invalidate_content();
}

unsafe fn paint_content(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let hdc = BeginPaint(hwnd, &mut ps);
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let t = theme::current();
    paint::buffered(hdc, rc, |mem, lrc| unsafe {
        paint::fill_rect(mem, lrc, t.bg);
        SUI.with(|c| {
            let b = c.borrow();
            let Some(u) = b.as_ref() else {
                return;
            };
            let mut walk = Walk {
                u,
                hdc: Some(mem),
                t,
                width: lrc.right,
                hits: Vec::new(),
                edit_rects: [None, None, None],
            };
            walk.run();
            if let Some((r, _)) = walk.hits.iter().find(|(_, hit)| Some(*hit) == u.keyboard_focus) {
                focus_frame(mem, *r, t.accent);
            }
            let sc = |v: i32| v * u.dpi / 96;
            if let Some((top, h)) = scroll_thumb(u.total_h, lrc.bottom, u.scroll as f32, sc(28)) {
                let w = sc(5);
                let x = lrc.right - w - sc(3);
                let thumb = RECT {
                    left: x,
                    top: top + sc(2),
                    right: x + w,
                    bottom: top + h - sc(2),
                };
                paint::round_rect(mem, thumb, w, t.thumb, None, t.shell_bg);
            }
        });
    });
    let _ = EndPaint(hwnd, &ps);
}

unsafe fn focus_frame(hdc: HDC, r: RECT, color: u32) {
    for line in [
        RECT { bottom: r.top + 1, ..r }, RECT { top: r.bottom - 1, ..r },
        RECT { right: r.left + 1, ..r }, RECT { left: r.right - 1, ..r },
    ] { paint::fill_rect(hdc, line, color); }
}

/// 宽窗显示左侧目录，窄窗将三个入口移到顶栏。
unsafe fn paint_chrome(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let hdc = BeginPaint(hwnd, &mut ps);
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let t = theme::current();
    let state = SUI.with(|c| {
        c.borrow()
            .as_ref()
            .map(|u| (u.dpi, u.fonts, u.tab, u.foot_hint.clone(), u.foot_error,
                u.hover, u.keyboard_focus, u.modified()))
    });
    if let Some((dpi, fonts, active_tab, hint, error, hover, focus, modified)) = state {
        let sc = |v: i32| v * dpi / 96;
        let top_h = sc(TOP_H);
        let foot_h = sc(FOOT_H);
        let mut hits: Vec<(RECT, Hit)> = Vec::new();

        let wide = rc.right >= sc(WIDE_MIN);
        let nav_area = if wide {
            RECT { left: 0, top: 0, right: sc(NAV_W), bottom: rc.bottom - foot_h }
        } else {
            RECT { left: 0, top: 0, right: rc.right, bottom: top_h }
        };
        paint::buffered(hdc, nav_area, |mem, lrc| unsafe {
            paint::fill_rect(mem, lrc, t.shell_bg);
            let border = if wide { RECT { left: lrc.right - 1, ..lrc } }
                else { RECT { top: lrc.bottom - 1, ..lrc } };
            paint::fill_rect(mem, border, t.border);
            for (i, (tab, label)) in TABS.iter().enumerate() {
                let item = if wide {
                    let y = sc(16 + 40 * i as i32);
                    RECT { left: sc(9), top: y, right: lrc.right - sc(9), bottom: y + sc(34) }
                } else {
                    let w = (lrc.right - sc(16)) / TABS.len() as i32;
                    let x = sc(8) + i as i32 * w;
                    RECT { left: x, top: sc(8), right: x + w - sc(3), bottom: lrc.bottom - sc(8) }
                };
                let hit = Hit::Tab(*tab);
                let active = *tab == active_tab;
                if active || hover == Some(hit) {
                    paint::round_rect(mem, item, sc(3), if active { t.sel_bg } else { t.hover_bg }, None, t.shell_bg);
                }
                let mut tr = if wide { RECT { left: item.left + sc(10), ..item } } else { item };
                text(mem, label, &mut tr, if active { t.accent } else { t.path_fg }, fonts.semi,
                    DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | if wide { DT_LEFT } else { DT_CENTER });
                if focus == Some(hit) { focus_frame(mem, item, t.accent); }
                hits.push((item, hit));
            }
        });
        // 2. 底部保存/取消动作栏
        let foot_area = RECT {
            left: 0,
            top: rc.bottom - foot_h,
            right: rc.right,
            bottom: rc.bottom,
        };
        paint::buffered(hdc, foot_area, |mem, lrc| unsafe {
            paint::fill_rect(mem, lrc, t.shell_bg);
            paint::fill_rect(
                mem,
                RECT {
                    left: 0,
                    top: 0,
                    right: lrc.right,
                    bottom: 1,
                },
                t.border,
            );
            let flags = DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX;
            let (bw, bh) = (sc(64), sc(30));
            let by = (foot_h - bh) / 2;
            let save = RECT {
                left: lrc.right - sc(SIDE) - bw,
                top: by,
                right: lrc.right - sc(SIDE),
                bottom: by + bh,
            };
            let cancel = RECT {
                left: save.left - sc(8) - bw,
                right: save.left - sc(8),
                ..save
            };
            let cancel_fill = if hover == Some(Hit::Cancel) {
                t.alt_bg
            } else {
                t.bg
            };
            paint::round_rect(mem, cancel, sc(4), cancel_fill, Some(t.border_strong), t.shell_bg);
            let mut r = cancel;
            text(mem, "取消", &mut r, t.fg, fonts.semi, flags | DT_CENTER);

            let save_fill = if hover == Some(Hit::Save) {
                t.accent_hover
            } else {
                t.accent
            };
            paint::round_rect(mem, save, sc(4), save_fill, None, t.shell_bg);
            let mut r = save;
            text(mem, "保存", &mut r, t.accent_fg, fonts.semi, flags | DT_CENTER);

            let mut r = RECT {
                left: sc(SIDE),
                top: 0,
                right: cancel.left - sc(12),
                bottom: foot_h,
            };
            match &hint {
                Some(h) => text(mem, h, &mut r, if error { t.err } else { t.path_fg }, fonts.small, flags | DT_LEFT | DT_END_ELLIPSIS),
                None if modified => text(mem, "有更改待保存", &mut r, t.accent, fonts.small, flags | DT_LEFT),
                None => text(
                    mem,
                    concat!("SaveSearch v", env!("CARGO_PKG_VERSION")),
                    &mut r,
                    t.path_fg,
                    fonts.small,
                    flags | DT_LEFT,
                ),
            }
            for (rect, target) in [(save, Hit::Save), (cancel, Hit::Cancel)] {
                if focus == Some(target) {
                    focus_frame(mem, RECT { left: rect.left - 2, right: rect.right + 2, top: rect.top - 2, bottom: rect.bottom + 2 }, t.accent);
                }
            }
            let to_window = |r: RECT| RECT {
                top: r.top + foot_area.top,
                bottom: r.bottom + foot_area.top,
                ..r
            };
            hits.push((to_window(save), Hit::Save));
            hits.push((to_window(cancel), Hit::Cancel));
        });

        SUI.with(|c| {
            if let Some(u) = c.borrow_mut().as_mut() {
                u.chrome_hits = hits;
            }
        });
    }
    let _ = EndPaint(hwnd, &ps);
}

fn set_foot_hint(s: Option<String>, error: bool) {
    SUI.with(|c| {
        if let Some(u) = c.borrow_mut().as_mut() {
            u.foot_hint = s;
            u.foot_error = error;
        }
    });
    invalidate_frame();
}

/// 校验并保存；若某页存在非法输入，自动切到该页并标红提示。
fn apply_and_close() {
    let drive_result = SUI.with(|c| {
        let mut state = c.borrow_mut();
        let u = state.as_mut()?;
        let available: Vec<_> = u.drives.iter().filter(|d| d.indexable).map(|d| d.letter).collect();
        let result = u.drive_selection.for_save(&available, u.volumes_loading);
        u.save_after_scan = matches!(result, Ok(None));
        Some(result)
    });
    let drives = match drive_result {
        Some(Ok(Some(drives))) => drives,
        Some(Ok(None)) => {
            set_foot_hint(Some("正在检测磁盘，完成后保存。".into()), false);
            return;
        }
        Some(Err(message)) => {
            switch_tab(Tab::Drives);
            set_foot_hint(Some(message.into()), true);
            return;
        }
        None => return,
    };
    let Some((hwnd, edits, s, autostart_edited)) = SUI.with(|c| {
        let b = c.borrow();
        let u = b.as_ref()?;
        let s = ss_config::Settings {
            indexed_drives: drives,
            preset_folders: u.presets.clone(),
            exclude_dirs: u.exclude.clone(),
            hide_system: u.hide_system,
            autostart: u.autostart,
            popup_enabled: u.popup,
            popup_show_favorites: u.show_favorites,
            popup_show_recent: u.show_recent,
            popup_show_open: u.show_open,
            popup_colors: u.popup_colors,
            ..ss_config::load_settings()
        };
        Some((u.hwnd, u.edits, s, u.autostart_edited))
    }) else {
        return;
    };

    let hotkey_text = get_text(edits[0]).trim().to_string();
    let limit = parse_result_limit(&get_text(edits[1]));
    let recent = parse_recent_max(&get_text(edits[2]));
    let hotkey = parse_hotkey(&hotkey_text);
    let mut hotkey_hint = hotkey
        .is_none()
        .then(|| "格式不对，例如 Alt+Space、Ctrl+Shift+K 或 F12。".to_string());
    if let (Some(h), Ok(_), Ok(_)) = (hotkey, &limit, &recent) {
        if !crate::apply_hotkey(h) {
            hotkey_hint = Some("这个组合已被其他程序占用，请换一个。".to_string());
        }
    }
    let search_invalid = hotkey_hint.is_some() || limit.is_err();
    let popup_invalid = recent.is_err();
    SUI.with(|c| {
        if let Some(u) = c.borrow_mut().as_mut() {
            u.hotkey_hint = hotkey_hint;
            u.limit_hint = limit.as_ref().err().cloned();
            u.recent_hint = recent.as_ref().err().cloned();
            if search_invalid {
                u.tab = Tab::Search;
                u.scroll = 0;
            } else if popup_invalid {
                u.tab = Tab::Popup;
                u.scroll = 0;
            }
        }
    });
    if search_invalid || popup_invalid {
        invalidate_content();
        invalidate_frame();
        let target = SUI.with(|c| c.borrow().as_ref().map(|u| {
            if u.hotkey_hint.is_some() { 0 } else if u.limit_hint.is_some() { 1 } else { 2 }
        }));
        if let Some(i) = target { unsafe { focus_item(Hit::Edit(i)); } }
        return;
    }

    let (Ok(result_limit), Ok(recent_max)) = (limit, recent) else {
        return;
    };
    let s = ss_config::Settings {
        result_limit,
        recent_max,
        hotkey: hotkey_text,
        ..s
    };
    let requested = s.autostart;
    let saved = ss_config::update_settings(|current| {
        // 计划任务由后台线程确认。保存表单时也保留期间更新的搜索记忆。
        *current = ss_config::Settings {
            autostart: current.autostart,
            autostart_error: current.autostart_error.clone(),
            last_query: current.last_query.clone(),
            last_scope: current.last_scope.clone(),
            last_category: current.last_category.clone(),
            ..s
        };
    });
    crate::searchwin::refresh_scopes();
    if autostart_edited && requested != crate::autostart::displayed() {
        crate::autostart::request(requested);
    }
    if let Err(e) = saved {
        set_foot_hint(Some(format!("设置已生效，但写入文件失败：{e}")), true);
        return;
    }
    let _ = unsafe { DestroyWindow(hwnd) };
}

fn after_favorite_change(result: std::io::Result<bool>) {
    if let Err(e) = result {
        set_foot_hint(Some(format!("收藏夹写入文件失败：{e}")), true);
    }
    let now = ss_config::favorites();
    SUI.with(|c| {
        if let Some(u) = c.borrow_mut().as_mut() {
            u.favorites = now;
        }
    });
    invalidate_content();
}

fn favorite_at(i: usize) -> Option<String> {
    SUI.with(|c| c.borrow().as_ref().and_then(|u| u.favorites.get(i).cloned()))
}

unsafe fn run_hit(hit: Hit) {
    match hit {
        Hit::Tab(tab) => switch_tab(tab),
        Hit::Edit(i) => {
            if let Some(edit) = SUI.with(|c| c.borrow().as_ref().map(|u| u.edits[i])) {
                let _ = SetFocus(Some(edit));
            }
        }
        Hit::Flag(f) => {
            SUI.with(|c| {
                if let Some(u) = c.borrow_mut().as_mut() {
                    if f == Flag::Autostart { u.autostart_edited = true; }
                    let v = u.flag_mut(f);
                    *v = !*v;
                }
            });
            invalidate_content();
        }
        Hit::Color(which) => {
            let Some((hwnd, mut colors)) =
                SUI.with(|c| c.borrow().as_ref().map(|u| (u.hwnd, u.popup_colors)))
            else {
                return;
            };
            let mut custom = [COLORREF(0x00FF_FFFF); 16];
            custom[..3].copy_from_slice(&[
                COLORREF(colors.open),
                COLORREF(colors.favorite),
                COLORREF(colors.recent),
            ]);
            let mut dialog = CHOOSECOLORW {
                lStructSize: std::mem::size_of::<CHOOSECOLORW>() as u32,
                hwndOwner: hwnd,
                rgbResult: COLORREF(*which.value_mut(&mut colors)),
                lpCustColors: custom.as_mut_ptr(),
                Flags: CC_RGBINIT | CC_FULLOPEN,
                ..Default::default()
            };
            if ChooseColorW(&mut dialog).as_bool() {
                SUI.with(|c| {
                    if let Some(u) = c.borrow_mut().as_mut() {
                        *which.value_mut(&mut u.popup_colors) = dialog.rgbResult.0;
                    }
                });
                invalidate_content();
            }
        }
        Hit::ResetColors => {
            SUI.with(|c| {
                if let Some(u) = c.borrow_mut().as_mut() {
                    u.popup_colors = ss_config::PopupColors::default();
                }
            });
            invalidate_content();
        }
        Hit::Drive(letter) => {
            SUI.with(|c| {
                if let Some(u) = c.borrow_mut().as_mut() {
                    if let Some(d) = u.drives.iter_mut().find(|d| d.letter == letter) {
                        u.drive_selection.toggle(d.letter);
                        d.checked = u.drive_selection.checked(d.letter);
                    }
                }
            });
            invalidate_content();
        }
        Hit::Rebuild => {
            let letters = crate::CATALOG
                .get()
                .and_then(|cat| cat.read().as_ref().map(|c| c.drive_letters()))
                .unwrap_or_default();
            let msg = if letters.is_empty() {
                "索引还没有建立完成。"
            } else if crate::rebuild_drives(letters) {
                "已开始在后台重建索引，当前搜索不受影响。"
            } else {
                "正在重建索引，请稍候。"
            };
            set_foot_hint(Some(msg.to_string()), false);
        }
        Hit::Add(which) => {
            let Some(hwnd) = SUI.with(|c| c.borrow().as_ref().map(|u| u.hwnd)) else {
                return;
            };
            if let Some(path) = pick_folder(hwnd) {
                SUI.with(|c| {
                    if let Some(u) = c.borrow_mut().as_mut() {
                        let list = u.folders_mut(which);
                        if !list.iter().any(|p| p.eq_ignore_ascii_case(&path)) {
                            list.push(path);
                        }
                    }
                });
                invalidate_content();
            }
        }
        Hit::Remove(which, i) => {
            SUI.with(|c| {
                if let Some(u) = c.borrow_mut().as_mut() {
                    let list = u.folders_mut(which);
                    if i < list.len() {
                        list.remove(i);
                    }
                }
            });
            invalidate_content();
        }
        Hit::FavUp(i) => {
            if let Some(p) = favorite_at(i) {
                after_favorite_change(ss_config::move_favorite(&p, -1));
            }
        }
        Hit::FavDown(i) => {
            if let Some(p) = favorite_at(i) {
                after_favorite_change(ss_config::move_favorite(&p, 1));
            }
        }
        Hit::FavRemove(i) => {
            if let Some(p) = favorite_at(i) {
                ss_config::remove_favorite(&p);
                after_favorite_change(Ok(true));
            }
        }
        Hit::Save => apply_and_close(),
        Hit::Cancel => {
            if let Some(h) = SUI.with(|c| c.borrow().as_ref().map(|u| u.hwnd)) {
                let _ = DestroyWindow(h);
            }
        }
    }
}

fn hit_at(hits: &[(RECT, Hit)], x: i32, y: i32) -> Option<Hit> {
    hits.iter()
        .find(|(r, _)| x >= r.left && x < r.right && y >= r.top && y < r.bottom)
        .map(|(_, h)| *h)
}

fn xy(lp: LPARAM) -> (i32, i32) {
    ((lp.0 & 0xFFFF) as i16 as i32, ((lp.0 >> 16) & 0xFFFF) as i16 as i32)
}

unsafe fn update_hover(hwnd: HWND, hit: Option<Hit>) {
    let changed = SUI.with(|c| {
        c.borrow_mut().as_mut().is_some_and(|u| {
            let changed = u.hover != hit;
            u.hover = hit;
            changed
        })
    });
    if changed {
        let mut tme = TRACKMOUSEEVENT {
            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
            dwFlags: TME_LEAVE,
            hwndTrack: hwnd,
            dwHoverTime: 0,
        };
        let _ = TrackMouseEvent(&mut tme);
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

unsafe fn on_dpi_changed(hwnd: HWND, wp: WPARAM, lp: LPARAM) {
    let new_dpi = ((wp.0 & 0xFFFF) as i32).max(96);
    let fonts = make_fonts(new_dpi);
    let old = SUI.with(|c| {
        c.borrow_mut().as_mut().map(|u| {
            let old = u.fonts;
            u.scroll = u.scroll * new_dpi / u.dpi.max(1);
            u.fonts = fonts;
            u.dpi = new_dpi;
            (old, u.edits)
        })
    });
    let Some((old, edits)) = old else {
        return;
    };
    for e in edits {
        send(e, WM_SETFONT, fonts.body.0 as usize, 1);
    }
    delete_fonts(old);
    let r = &*(lp.0 as *const RECT);
    let _ = MoveWindow(hwnd, r.left, r.top, r.right - r.left, r.bottom - r.top, true);
    layout_content();
    invalidate_content();
    invalidate_frame();
}

unsafe fn drag_to(y: i32, grab: i32) {
    SUI.with(|c| {
        if let Some(u) = c.borrow_mut().as_mut() {
            let mut rc = RECT::default();
            let _ = GetClientRect(u.content, &mut rc);
            let min_h = 28 * u.dpi / 96;
            if let Some((_, h)) = scroll_thumb(u.total_h, rc.bottom, 0.0, min_h) {
                u.scroll = scroll_from_thumb(u.total_h, rc.bottom, h, y - grab) as i32;
            }
        }
    });
    invalidate_content();
}

unsafe extern "system" fn content_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            paint_content(hwnd);
            LRESULT(0)
        }
        WM_CTLCOLOREDIT => {
            let t = theme::current();
            let hdc = HDC(wp.0 as *mut c_void);
            SetTextColor(hdc, COLORREF(t.fg));
            SetBkColor(hdc, COLORREF(t.bg));
            LRESULT(theme::solid_brush(t.bg).0 as isize)
        }
        WM_COMMAND if (wp.0 >> 16) as u32 == EN_CHANGE => {
            invalidate_frame();
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wp.0 >> 16) & 0xFFFF) as i16 as i32;
            let dpi = SUI.with(|c| c.borrow().as_ref().map_or(96, |u| u.dpi));
            scroll_by(-delta * 72 * dpi / 96 / 120);
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let (x, y) = xy(lp);
            let _ = SetFocus(Some(hwnd));
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let thumb = SUI.with(|c| {
                c.borrow().as_ref().and_then(|u| {
                    let in_bar = x >= rc.right - 12 * u.dpi / 96;
                    in_bar
                        .then(|| {
                            scroll_thumb(u.total_h, rc.bottom, u.scroll as f32, 28 * u.dpi / 96)
                        })
                        .flatten()
                })
            });
            if let Some((top, h)) = thumb {
                let grab = if y >= top && y < top + h {
                    y - top
                } else {
                    h / 2
                };
                SUI.with(|c| {
                    if let Some(u) = c.borrow_mut().as_mut() {
                        u.drag_grab = Some(grab);
                    }
                });
                SetCapture(hwnd);
                drag_to(y, grab);
                return LRESULT(0);
            }
            let hit = SUI.with(|c| c.borrow().as_ref().and_then(|u| hit_at(&u.hits, x, y)));
            SUI.with(|c| { if let Some(u) = c.borrow_mut().as_mut() { u.keyboard_focus = None; } });
            if let Some(hit) = hit {
                run_hit(hit);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let dragging = SUI.with(|c| {
                c.borrow_mut()
                    .as_mut()
                    .is_some_and(|u| u.drag_grab.take().is_some())
            });
            if dragging {
                let _ = ReleaseCapture();
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let (x, y) = xy(lp);
            if let Some(grab) = SUI.with(|c| c.borrow().as_ref().and_then(|u| u.drag_grab)) {
                drag_to(y, grab);
                return LRESULT(0);
            }
            let hit = SUI.with(|c| c.borrow().as_ref().and_then(|u| hit_at(&u.hits, x, y)));
            update_hover(hwnd, hit);
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            update_hover(hwnd, None);
            LRESULT(0)
        }
        WM_SIZE => {
            relayout();
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            paint_chrome(hwnd);
            LRESULT(0)
        }
        WM_SIZE => {
            layout_content();
            invalidate_frame();
            LRESULT(0)
        }
        WM_GETMINMAXINFO => {
            let info = &mut *(lp.0 as *mut MINMAXINFO);
            let dpi = GetDpiForWindow(hwnd).max(96) as i32;
            info.ptMinTrackSize.x = 330 * dpi / 96;
            info.ptMinTrackSize.y = 270 * dpi / 96;
            LRESULT(0)
        }
        WM_APP_VOLUMES_READY => {
            let volumes = Box::from_raw(lp.0 as *mut Vec<VolumeInfo>);
            on_volumes_ready(*volumes);
            LRESULT(0)
        }
        WM_APP_SETTINGS_REFRESH => {
            start_volume_scan(hwnd);
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            if let Some(content) = SUI.with(|c| c.borrow().as_ref().map(|u| u.content)) {
                send(content, msg, wp.0, lp.0);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (x, y) = xy(lp);
            if let Some(hit) =
                SUI.with(|c| c.borrow().as_ref().and_then(|u| hit_at(&u.chrome_hits, x, y)))
            {
                let _ = SetFocus(Some(hwnd));
                SUI.with(|c| { if let Some(u) = c.borrow_mut().as_mut() { u.keyboard_focus = None; } });
                run_hit(hit);
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let (x, y) = xy(lp);
            let hit = SUI.with(|c| c.borrow().as_ref().and_then(|u| hit_at(&u.chrome_hits, x, y)));
            update_hover(hwnd, hit);
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            update_hover(hwnd, None);
            LRESULT(0)
        }
        WM_DPICHANGED => {
            on_dpi_changed(hwnd, wp, lp);
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            SETTINGS_HWND.store(0, Ordering::Relaxed);
            if let Some(u) = SUI.with(|c| c.borrow_mut().take()) {
                delete_fonts(u.fonts);
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// 将自绘项或原生编辑框带入可视范围，再交给对应 HWND 接收输入。
unsafe fn focus_item(hit: Hit) {
    let target = SUI.with(|c| {
        let mut state = c.borrow_mut();
        let u = state.as_mut()?;
        u.keyboard_focus = Some(hit);
        let target = match hit {
            Hit::Edit(i) => u.edits[i],
            Hit::Tab(_) | Hit::Save | Hit::Cancel => u.hwnd,
            _ => u.content,
        };
        if let Some((r, _)) = u.hits.iter().find(|(_, h)| *h == hit) {
            let mut rc = RECT::default();
            let _ = GetClientRect(u.content, &mut rc);
            let pad = 4 * u.dpi / 96;
            if r.top < pad {
                u.scroll += r.top - pad;
            } else if r.bottom > rc.bottom - pad {
                u.scroll += r.bottom - rc.bottom + pad;
            }
        }
        Some(target)
    });
    let Some(target) = target else { return; };
    invalidate_content();
    let _ = SetFocus(Some(target));
    if matches!(hit, Hit::Edit(_)) { send(target, EM_SETSEL, 0, -1); }
}

pub fn pretranslate(msg: &MSG) -> bool {
    let Some((hwnd, content, edits, tab, current)) = SUI.with(|c| {
        c.borrow().as_ref().map(|u| (u.hwnd, u.content, u.edits, u.tab, u.keyboard_focus))
    }) else { return false; };
    unsafe {
        if msg.message == WM_MOUSEWHEEL {
            let under = WindowFromPoint(msg.pt);
            if under == content || edits.contains(&under) {
                send(content, WM_MOUSEWHEEL, msg.wParam.0, msg.lParam.0);
                return true;
            }
            return false;
        }
        if msg.message != WM_KEYDOWN { return false; }
        let focus = GetFocus();
        let edit = edits.iter().position(|e| *e == focus);
        if focus != content && edit.is_none() && focus != hwnd { return false; }
        let vk = msg.wParam.0 as u16;
        let current = edit.map(Hit::Edit).or(current);
        if vk == VK_ESCAPE.0 {
            let _ = DestroyWindow(hwnd);
            return true;
        }
        if vk == VK_TAB.0 {
            let order = SUI.with(|c| {
                let state = c.borrow();
                let u = state.as_ref().unwrap();
                std::iter::once(Hit::Tab(tab)).chain(u.hits.iter().map(|(_, h)| *h))
                    .chain([Hit::Cancel, Hit::Save]).collect::<Vec<_>>()
            });
            let position = current.and_then(|active| order.iter().position(|h| *h == active));
            let back = GetKeyState(VK_SHIFT.0 as i32) < 0;
            let next = match (position, back) {
                (Some(i), true) => (i + order.len() - 1) % order.len(),
                (Some(i), false) => (i + 1) % order.len(),
                (None, true) => order.len() - 1,
                (None, false) => 0,
            };
            focus_item(order[next]);
            return true;
        }
        if matches!(current, Some(Hit::Tab(_))) || (focus == hwnd && current.is_none()) {
            let offset = if vk == VK_UP.0 || vk == VK_LEFT.0 { -1 }
                else if vk == VK_DOWN.0 || vk == VK_RIGHT.0 { 1 } else { 0 };
            if offset != 0 {
                let i = TABS.iter().position(|(t, _)| *t == tab).unwrap_or(0) as i32;
                let next = TABS[(i + offset).rem_euclid(TABS.len() as i32) as usize].0;
                switch_tab(next);
                focus_item(Hit::Tab(next));
                return true;
            }
        }
        if vk == VK_RETURN.0 || (vk == VK_SPACE.0 && edit.is_none()) {
            if msg.lParam.0 & (1 << 30) != 0 { return true; }
            match current {
                Some(Hit::Edit(_)) | None if vk == VK_RETURN.0 => apply_and_close(),
                Some(hit) => {
                    // 刷新、删除或关闭父开关后，旧的自绘项可能已不再可用。
                    let available = SUI.with(|c| c.borrow().as_ref().is_some_and(|u|
                        matches!(hit, Hit::Save | Hit::Cancel | Hit::Tab(_)) ||
                        u.hits.iter().any(|(_, h)| *h == hit)));
                    if available { run_hit(hit); }
                }
                None => return false,
            }
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn drive_edits_survive_discovery_and_an_early_save() {
        let mut selection = DriveSelection::default();
        selection.toggle('C');
        assert_eq!(selection.for_save(&['C'], true), Ok(None));
        assert!(!selection.checked('C'));
        assert!(selection.checked('D'));
        assert_eq!(selection.for_save(&['C', 'D'], false), Ok(Some(vec!['D'])));
        assert_eq!(selection.for_save(&['D'], false), Ok(Some(vec!['D'])));
        selection.toggle('D');
        assert!(selection.for_save(&['C', 'D'], false).is_err());
        let selection = DriveSelection {
            initial: vec!['E'],
            ..Default::default()
        };
        assert_eq!(selection.for_save(&['C'], true), Ok(Some(vec!['E'])));
    }
}
