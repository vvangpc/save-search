//! 设置与 Bento 仪表盘窗口：FlClash 浅色单色高对比风格，全即时生效无底栏。
//!
//! - 宽窗采用左侧胶囊导航栏 + 右侧 Bento 多卡片网格；窄窗自动切换为顶部三段式胶囊导航。
//! - 所有开关、磁盘勾选、目录增删、收藏排序与底色配置点击即刻落盘生效；
//!   热键与数字输入框在回车或失焦校验通过时自动保存（非法或冲突时就地红底提示）。
//! - 磁盘卷列表通过后台线程异步读取，绝不阻塞 UI 线程。

use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicIsize, Ordering};

use ss_core::{DriveState, DriveStatus, VolumeInfo};
use ss_ui_model::{
    compact, grouped, parse_hotkey, parse_recent_max, parse_result_limit, scroll_from_thumb,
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
    TRACKMOUSEEVENT, VK_DOWN, VK_ESCAPE, VK_LEFT, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_SPACE, VK_TAB,
    VK_UP,
};
use windows::Win32::UI::Shell::{FileOpenDialog, IFileOpenDialog, FOS_PICKFOLDERS, SIGDN_FILESYSPATH};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::paint::{self, measure_in, text};
use crate::theme::{self, Theme};

const WM_APP_VOLUMES_READY: u32 = WM_APP + 40;
const WM_APP_SETTINGS_REFRESH: u32 = WM_APP + 41;

const TOAST_TIMER: usize = 1;
const ANIM_TIMER: usize = 2;
const TOAST_MS: u32 = 1800;

/// 跨线程句柄：仅用于在设置窗打开期间投递异步刷新与错误提示消息。
static SETTINGS_HWND: AtomicIsize = AtomicIsize::new(0);

/// 逻辑尺寸（96 DPI，FlClash Bento 仪表盘基准网格）。
const WINDOW_W: i32 = 740;
const WINDOW_H: i32 = 560;
const NAV_W: i32 = 156;
const WIDE_MIN: i32 = 560;
const HEADER_H: i32 = 38;
const TOP_H: i32 = 66;
const SIDE: i32 = 10;
const GAP: i32 = 8;
const CARD_PAD: i32 = 11;
const CARD_R: i32 = 15;
const TILE_R: i32 = 10;
const INPUT_H: i32 = 28;
const ROW_H: i32 = 30;

const ES_NUMBER: u32 = 0x2000;
const ES_AUTOHSCROLL: u32 = 0x0080;
const EM_SETSEL: u32 = 0x00B1;
const EN_KILLFOCUS: u32 = 0x0200;
const WS_TABSTOP_RAW: u32 = 0x0001_0000;
const CAPTION_DLG: u32 = 0x00CC_0000;
const WS_CHILD_RAW: u32 = 0x4000_0000;
const WS_VISIBLE_RAW: u32 = 0x1000_0000;
const WS_CLIPCHILDREN_RAW: u32 = 0x0200_0000;

/// 导航目录。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Drives,
    Search,
    Popup,
}

const TABS: [(Tab, &str, &str); 3] = [
    (Tab::Drives, "仪表盘", "\u{F0E2}"),
    (Tab::Search, "搜索规则", "\u{E721}"),
    (Tab::Popup, "快选与收藏", "\u{E8A4}"),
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
    Density(ss_config::UiDensity),
    Drive(char),
    Rebuild,
    Add(Folders),
    Remove(Folders, usize),
    FavUp(usize),
    FavDown(usize),
    FavRemove(usize),
    Color(PopupColor),
    ResetColors,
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

    fn commit(&mut self, saved: Vec<char>) {
        self.initial = saved;
        self.edits.clear();
    }
}

/// 仪表盘顶部实时指标快照。
#[derive(Default, Clone)]
struct DashboardMetrics {
    total_nodes: usize,
    memory_bytes: usize,
    drive_counts: Vec<(char, usize)>,
    ready_letters: Vec<char>,
    building_permille: Option<u16>,
    rebuilding: bool,
    synced_label: String,
}

fn read_metrics() -> DashboardMetrics {
    let rebuilding = crate::is_rebuilding();
    let synced_label = match crate::synced_secs_ago() {
        Some(0..=59) => format!("{} 秒前更新", crate::synced_secs_ago().unwrap_or(0)),
        Some(secs) if secs < 3600 => format!("{} 分钟前更新", secs / 60),
        Some(secs) => format!("{} 小时前更新", secs / 3600),
        None => "等待首次同步".to_string(),
    };
    let Some((total_nodes, memory_bytes, drive_counts, statuses)) = crate::CATALOG
        .get()
        .and_then(|cat| {
            cat.read().as_ref().map(|c| {
                (
                    c.total_nodes(),
                    c.memory_bytes(),
                    c.drive_node_counts(),
                    c.drive_statuses(),
                )
            })
        })
    else {
        return DashboardMetrics {
            rebuilding,
            synced_label,
            ..Default::default()
        };
    };
    let ready_letters: Vec<char> = statuses
        .iter()
        .filter(|s| matches!(s.state, DriveState::Ready))
        .map(|s| s.letter)
        .collect();
    let (mut done_sum, mut est_sum, mut any_building) = (0usize, 0usize, false);
    for s in &statuses {
        if let DriveState::Building { done, estimated } = s.state {
            any_building = true;
            done_sum += done;
            est_sum += estimated;
        }
    }
    let building_permille = if any_building {
        Some(
            done_sum
                .saturating_mul(1000)
                .checked_div(est_sum)
                .map_or(350, |p| p.min(990) as u16),
        )
    } else if rebuilding {
        Some(640)
    } else {
        None
    };
    DashboardMetrics {
        total_nodes,
        memory_bytes,
        drive_counts,
        ready_letters,
        building_permille,
        rebuilding: rebuilding || any_building,
        synced_label,
    }
}

#[derive(Clone, Copy)]
struct Fonts {
    body: HFONT,
    semi: HFONT,
    small: HFONT,
    mono: HFONT,
    heading: HFONT,
    kpi: HFONT,
    icon: HFONT,
    icon_lg: HFONT,
}

unsafe fn make_fonts(dpi: i32) -> Fonts {
    let sc = |v: i32| v * dpi / 96;
    Fonts {
        body: paint::ui_font(sc(12), 400),
        semi: paint::ui_font(sc(12), 600),
        small: paint::ui_font(sc(11), 400),
        mono: paint::mono_font(sc(11), 400),
        heading: paint::heading_font(sc(15), 700),
        kpi: paint::mono_font(sc(21), 700),
        icon: paint::icon_font(sc(12), 400),
        icon_lg: paint::icon_font(sc(17), 400),
    }
}

unsafe fn delete_fonts(f: Fonts) {
    for font in [f.body, f.semi, f.small, f.mono, f.heading, f.kpi, f.icon, f.icon_lg] {
        let _ = DeleteObject(HGDIOBJ(font.0));
    }
}

struct SUi {
    hwnd: HWND,
    content: HWND,
    /// 输入框：0 = 热键（Search 页）、1 = 结果上限（Search 页）、2 = 最近条数（Popup 页）。
    edits: [HWND; 3],
    tab: Tab,
    keyboard_focus: Option<Hit>,
    drives: Vec<DriveRow>,
    volumes_loading: bool,
    drive_selection: DriveSelection,
    save_after_scan: bool,
    exclude: Vec<String>,
    presets: Vec<String>,
    favorites: Vec<String>,
    hide_system: bool,
    autostart: bool,
    popup: bool,
    show_favorites: bool,
    show_recent: bool,
    show_open: bool,
    popup_colors: ss_config::PopupColors,
    density: ss_config::UiDensity,
    saved_hotkey: String,
    saved_limit: usize,
    saved_recent_max: usize,
    metrics: DashboardMetrics,
    anim_phase: f32,
    animating: bool,
    hotkey_hint: Option<String>,
    limit_hint: Option<String>,
    recent_hint: Option<String>,
    /// 顶栏自动保存轻提示或错误提示。
    toast: Option<String>,
    toast_error: bool,
    fonts: Fonts,
    dpi: i32,
    scroll: i32,
    total_h: i32,
    hits: Vec<(RECT, Hit)>,
    chrome_hits: Vec<(RECT, Hit)>,
    pressed_chrome: Option<Hit>,
    hover: Option<Hit>,
    drag_grab: Option<i32>,
}

impl SUi {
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
        u.autostart = crate::autostart::displayed();
        true
    });
    if shown {
        match error {
            Some(err) => flash_toast(err.to_string(), true),
            None => flash_toast("开机自启已更新".to_string(), false),
        }
        invalidate_content();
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
        refresh_metrics_and_anim();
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
            Some(secs) if secs < 60 => (format!("已就绪 · {secs} 秒前"), StatusColor::Ready),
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
            let current = statuses
                .as_ref()
                .and_then(|all| all.iter().find(|s| s.letter == v.letter));
            let (status, status_color) = if !v.indexable {
                if current.is_some() {
                    ("临时索引 · 拔出即释放".into(), StatusColor::Ready)
                } else {
                    (
                        v.reason.clone().unwrap_or_else(|| "不支持索引".into()),
                        StatusColor::Neutral,
                    )
                }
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

fn quick_drive_rows(selection: &DriveSelection) -> Vec<DriveRow> {
    let Some(rows) = crate::CATALOG.get().and_then(|cat| {
        cat.read().as_ref().map(|c| {
            let counts = c.drive_node_counts();
            c.drive_statuses()
                .into_iter()
                .map(|s| {
                    let ephemeral = c.is_drive_ephemeral(s.letter);
                    let files = counts
                        .iter()
                        .find(|(l, _)| *l == s.letter)
                        .map_or("—".to_string(), |(_, n)| compact(*n));
                    let (status, status_color) = if ephemeral {
                        ("临时索引 · 拔出即释放".to_string(), StatusColor::Ready)
                    } else {
                        drive_status(&s)
                    };
                    DriveRow {
                        letter: s.letter,
                        title: format!("{}:", s.letter),
                        file_system: if ephemeral {
                            "移动盘".to_string()
                        } else {
                            "NTFS".to_string()
                        },
                        files,
                        status,
                        status_color,
                        in_catalog: Some(true),
                        indexable: !ephemeral,
                        checked: !ephemeral && selection.checked(s.letter),
                    }
                })
                .collect::<Vec<_>>()
        })
    }) else {
        return Vec::new();
    };
    rows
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

fn flash_toast(msg: String, error: bool) {
    let hwnd = SUI.with(|c| {
        c.borrow_mut().as_mut().map(|u| {
            u.toast = Some(msg);
            u.toast_error = error;
            u.hwnd
        })
    });
    if let Some(hwnd) = hwnd {
        unsafe {
            let _ = KillTimer(Some(hwnd), TOAST_TIMER);
            if !error {
                SetTimer(Some(hwnd), TOAST_TIMER, TOAST_MS, None);
            }
        }
        invalidate_frame();
    }
}

fn refresh_metrics_and_anim() {
    let metrics = read_metrics();
    let action = SUI.with(|c| {
        c.borrow_mut().as_mut().map(|u| {
            let want = metrics.rebuilding;
            u.metrics = metrics;
            let changed = want != u.animating;
            u.animating = want;
            (u.hwnd, want, changed)
        })
    });
    if let Some((hwnd, want, changed)) = action {
        if changed {
            unsafe {
                if want {
                    SetTimer(Some(hwnd), ANIM_TIMER, 45, None);
                } else {
                    let _ = KillTimer(Some(hwnd), ANIM_TIMER);
                }
            }
        }
    }
}

fn persist_drives_if_ready() {
    let result = SUI.with(|c| {
        let mut b = c.borrow_mut();
        let u = b.as_mut()?;
        let available: Vec<_> = u
            .drives
            .iter()
            .filter(|d| d.indexable)
            .map(|d| d.letter)
            .collect();
        let res = u.drive_selection.for_save(&available, u.volumes_loading);
        u.save_after_scan = matches!(res, Ok(None));
        Some(res)
    });
    match result {
        Some(Ok(Some(drives))) => {
            if let Err(e) = ss_config::update_settings(|s| s.indexed_drives = drives.clone()) {
                flash_toast(format!("磁盘配置写入失败：{e}"), true);
            } else {
                SUI.with(|c| {
                    if let Some(u) = c.borrow_mut().as_mut() {
                        u.drive_selection.commit(drives);
                    }
                });
                flash_toast("磁盘配置已保存（下次启动生效）".into(), false);
            }
        }
        Some(Ok(None)) => {
            flash_toast("检测磁盘完成后自动保存…".into(), false);
        }
        Some(Err(msg)) => {
            flash_toast(msg.into(), true);
        }
        None => {}
    }
}

fn on_volumes_ready(volumes: Vec<VolumeInfo>) {
    let save = SUI.with(|c| {
        let mut b = c.borrow_mut();
        let Some(u) = b.as_mut() else { return false };
        u.drives = build_drive_rows(&volumes, &u.drive_selection);
        u.volumes_loading = false;
        std::mem::take(&mut u.save_after_scan)
    });
    refresh_metrics_and_anim();
    if save {
        persist_drives_if_ready();
    }
    invalidate_content();
}

/// 对第 `idx` 个输入框执行失焦/回车即时校验并落盘。
fn commit_edit(idx: usize, silent_on_unchanged: bool) {
    let Some(edit) = SUI.with(|c| c.borrow().as_ref().map(|u| u.edits[idx])) else {
        return;
    };
    let raw = get_text(edit).trim().to_string();
    match idx {
        0 => {
            let unchanged = SUI.with(|c| {
                c.borrow()
                    .as_ref()
                    .is_some_and(|u| u.saved_hotkey.eq_ignore_ascii_case(&raw) && u.hotkey_hint.is_none())
            });
            if unchanged && silent_on_unchanged {
                return;
            }
            let Some(hk) = parse_hotkey(&raw) else {
                SUI.with(|c| {
                    if let Some(u) = c.borrow_mut().as_mut() {
                        u.hotkey_hint = Some("格式不对，例如 Alt+Space、Ctrl+Shift+K 或 F12。".into());
                    }
                });
                invalidate_content();
                return;
            };
            if !crate::apply_hotkey(hk) {
                SUI.with(|c| {
                    if let Some(u) = c.borrow_mut().as_mut() {
                        u.hotkey_hint = Some("这个组合已被其他程序占用，请换一个。".into());
                    }
                });
                invalidate_content();
                return;
            }
            SUI.with(|c| {
                if let Some(u) = c.borrow_mut().as_mut() {
                    u.hotkey_hint = None;
                    u.saved_hotkey = raw.clone();
                }
            });
            match ss_config::update_settings(|s| s.hotkey = raw.clone()) {
                Ok(()) => flash_toast(format!("热键已更新为 {raw}"), false),
                Err(e) => flash_toast(format!("热键已生效但写入失败：{e}"), true),
            }
            invalidate_content();
        }
        1 => match parse_result_limit(&raw) {
            Ok(limit) => {
                let unchanged = SUI.with(|c| {
                    c.borrow()
                        .as_ref()
                        .is_some_and(|u| u.saved_limit == limit && u.limit_hint.is_none())
                });
                if unchanged && silent_on_unchanged {
                    return;
                }
                SUI.with(|c| {
                    if let Some(u) = c.borrow_mut().as_mut() {
                        u.limit_hint = None;
                        u.saved_limit = limit;
                    }
                });
                match ss_config::update_settings(|s| s.result_limit = limit) {
                    Ok(()) => {
                        crate::searchwin::refresh_scopes();
                        flash_toast(format!("结果上限已保存为 {limit}"), false);
                    }
                    Err(e) => flash_toast(format!("写入失败：{e}"), true),
                }
                invalidate_content();
            }
            Err(err) => {
                SUI.with(|c| {
                    if let Some(u) = c.borrow_mut().as_mut() {
                        u.limit_hint = Some(err);
                    }
                });
                invalidate_content();
            }
        },
        2 => match parse_recent_max(&raw) {
            Ok(max) => {
                let unchanged = SUI.with(|c| {
                    c.borrow()
                        .as_ref()
                        .is_some_and(|u| u.saved_recent_max == max && u.recent_hint.is_none())
                });
                if unchanged && silent_on_unchanged {
                    return;
                }
                SUI.with(|c| {
                    if let Some(u) = c.borrow_mut().as_mut() {
                        u.recent_hint = None;
                        u.saved_recent_max = max;
                    }
                });
                match ss_config::update_settings(|s| s.recent_max = max) {
                    Ok(()) => {
                        ss_config::trim_recent(max);
                        crate::searchwin::refresh_home_if_empty();
                        flash_toast(format!("最近条数已保存为 {max}"), false);
                    }
                    Err(e) => flash_toast(format!("写入失败：{e}"), true),
                }
                invalidate_content();
            }
            Err(err) => {
                SUI.with(|c| {
                    if let Some(u) = c.borrow_mut().as_mut() {
                        u.recent_hint = Some(err);
                    }
                });
                invalidate_content();
            }
        },
        _ => {}
    }
}

fn commit_all_edits_before_close() {
    for i in 0..3 {
        commit_edit(i, true);
    }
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
        w!("SaveSearch"),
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

    let mut s = ss_config::load_settings();
    s.autostart = crate::autostart::displayed();
    let raw_dpi = GetDpiForWindow(hwnd).max(96) as i32;
    let dpi = theme::scaled_dpi(raw_dpi, s.ui_density);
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

    let fonts = make_fonts(dpi);
    let make_edit = |value: &str, style: u32, font: HFONT| -> HWND {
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
        send(h, WM_SETFONT, font.0 as usize, 1);
        h
    };
    let edits = [
        make_edit(&s.hotkey, 0, fonts.mono),
        make_edit(&s.result_limit.to_string(), ES_NUMBER, fonts.mono),
        make_edit(&s.recent_max.to_string(), ES_NUMBER, fonts.mono),
    ];
    let hotkey_hint =
        crate::hotkey_failed().then(|| "这个组合已被其他程序占用，请换一个。".to_string());
    let initial_tab = if hotkey_hint.is_some() {
        Tab::Search
    } else {
        Tab::Drives
    };
    let drive_selection = DriveSelection {
        initial: s.indexed_drives.clone(),
        ..Default::default()
    };
    let initial_drives = quick_drive_rows(&drive_selection);
    let metrics = read_metrics();
    let animating = metrics.rebuilding;

    SETTINGS_HWND.store(hwnd.0 as isize, Ordering::Relaxed);

    SUI.with(|c| {
        *c.borrow_mut() = Some(SUi {
            hwnd,
            content,
            edits,
            tab: initial_tab,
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
            popup: s.popup_enabled,
            show_favorites: s.popup_show_favorites,
            show_recent: s.popup_show_recent,
            show_open: s.popup_show_open,
            popup_colors: s.popup_colors,
            density: s.ui_density,
            saved_hotkey: s.hotkey,
            saved_limit: s.result_limit,
            saved_recent_max: s.recent_max,
            metrics,
            anim_phase: 0.0,
            animating,
            hotkey_hint,
            limit_hint: None,
            recent_hint: None,
            toast: s.autostart_error,
            toast_error: true,
            fonts,
            dpi,
            scroll: 0,
            total_h: 0,
            hits: Vec::new(),
            chrome_hits: Vec::new(),
            pressed_chrome: None,
            hover: None,
            drag_grab: None,
        });
    });

    if animating {
        SetTimer(Some(hwnd), ANIM_TIMER, 45, None);
    }
    layout_content();
    theme::apply_window(hwnd);
    let _ = ShowWindow(hwnd, SW_SHOW);
    let _ = SetForegroundWindow(hwnd);
    let _ = SetFocus(Some(hwnd));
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
    let top_h = if wide {
        HEADER_H * dpi / 96
    } else {
        TOP_H * dpi / 96
    };
    let _ = MoveWindow(
        content,
        nav_w,
        top_h,
        (rc.right - nav_w).max(40),
        (rc.bottom - top_h).max(40),
        true,
    );
    relayout();
}

/// 一次内容走读：同时负责布局计算与 DIBSection 无描边 Bento 卡片绘制。
struct Walk<'a> {
    u: &'a SUi,
    hdc: Option<HDC>,
    t: Theme,
    width: i32,
    hits: Vec<(RECT, Hit)>,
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

    unsafe fn card(&self, x: i32, y: i32, w: i32, h: i32, radius: i32) {
        if let Some(hdc) = self.hdc {
            paint::round_rect(
                hdc,
                self.rect(x, y, w, h),
                self.sc(radius),
                self.t.bg,
                None,
                self.t.shell_bg,
            );
        }
    }

    unsafe fn tile(&self, x: i32, y: i32, w: i32, h: i32, radius: i32, fill: u32) {
        if let Some(hdc) = self.hdc {
            paint::round_rect(
                hdc,
                self.rect(x, y, w, h),
                self.sc(radius),
                fill,
                None,
                self.t.bg,
            );
        }
    }

    unsafe fn pill_button(&mut self, s: &str, x: i32, y: i32, h: i32, hit: Hit) -> i32 {
        let w = if let Some(hdc) = self.hdc {
            measure_in(hdc, self.u.fonts.small, s) * 96 / self.u.dpi + 20
        } else {
            paint::measure(self.u.fonts.small, s) * 96 / self.u.dpi + 20
        };
        let r = self.rect(x, y, w, h);
        let hovered = self.u.hover == Some(hit);
        if let Some(hdc) = self.hdc {
            let fill = if hovered { self.t.accent } else { self.t.alt_bg };
            paint::round_rect(hdc, r, (r.bottom - r.top) / 2, fill, None, self.t.bg);
        }
        self.text(
            s,
            r,
            if hovered { self.t.accent_fg } else { self.t.fg },
            self.u.fonts.small,
            DT_CENTER,
        );
        self.hits.push((r, hit));
        w
    }

    unsafe fn path_tile(&mut self, s: &str, x: i32, y: i32, w: i32, icons: &[(&str, Hit)]) {
        self.tile(x, y, w, ROW_H, TILE_R, self.t.alt_bg);
        let icon_w = 22;
        let reserve = 6 + icons.len() as i32 * icon_w;
        self.text(
            s,
            self.rect(x + 9, y, (w - 9 - reserve).max(20), ROW_H),
            self.t.fg,
            self.u.fonts.mono,
            DT_LEFT | DT_PATH_ELLIPSIS,
        );
        let mut ix = x + w - 4 - icons.len() as i32 * icon_w;
        for (glyph, hit) in icons {
            let b = self.rect(ix, y + 4, icon_w - 2, ROW_H - 8);
            let hovered = self.u.hover == Some(*hit);
            if let (Some(hdc), true) = (self.hdc, hovered) {
                let bg = if matches!(hit, Hit::Remove(_, _) | Hit::FavRemove(_)) {
                    self.t.err_bg
                } else {
                    self.t.bg
                };
                paint::round_rect(hdc, b, (b.bottom - b.top) / 2, bg, None, self.t.alt_bg);
            }
            let fg = if hovered && matches!(hit, Hit::Remove(_, _) | Hit::FavRemove(_)) {
                self.t.err
            } else if hovered {
                self.t.accent
            } else {
                self.t.path_fg
            };
            self.text(glyph, b, fg, self.u.fonts.icon, DT_CENTER);
            self.hits.push((b, *hit));
            ix += icon_w;
        }
    }

    /// 第 1 页：FlClash Bento 仪表盘（状态主卡 + 花瓣重建钮 + 内存分段卡 + 3 列快捷开关 + 磁盘列表）。
    unsafe fn run_drives(&mut self) -> i32 {
        let content_w = (self.logical_width() - SIDE * 2 - 6).max(260);
        let mut y = 4;
        let multi_col = content_w >= 430;

        // ---- Row 1: Bento 状态主卡（2:1 宽比）+ 内存占用卡 ----
        let hero_h = 132;
        if multi_col {
            let mem_w = (content_w - GAP) / 3;
            let hero_w = content_w - GAP - mem_w;
            self.draw_hero_card(SIDE, y, hero_w, hero_h);
            self.draw_memory_card(SIDE + hero_w + GAP, y, mem_w, hero_h);
            y += hero_h + GAP;
        } else {
            self.draw_hero_card(SIDE, y, content_w, hero_h);
            y += hero_h + GAP;
            self.draw_memory_card(SIDE, y, content_w, 108);
            y += 108 + GAP;
        }

        // ---- Row 2: 2×2 四宫格快捷卡片（与后两页及界面风格双向联动） ----
        let quick_items = [
            (
                "快选浮窗",
                if self.u.popup { "已启用" } else { "已关闭" },
                "\u{E8A1}",
                self.u.popup,
                Flag::Popup,
            ),
            (
                "隐藏系统文件",
                if self.u.hide_system { "已屏蔽" } else { "显示全部" },
                "\u{ED1A}",
                self.u.hide_system,
                Flag::HideSystem,
            ),
            (
                "开机自启",
                if self.u.autostart { "免 UAC" } else { "未启用" },
                "\u{E945}",
                self.u.autostart,
                Flag::Autostart,
            ),
        ];
        let q_h = 50;
        if multi_col {
            let qw = (content_w - GAP) / 2;
            let right_w = content_w - GAP - qw;
            let (t0, s0, g0, on0, f0) = quick_items[0];
            let (t1, s1, g1, on1, f1) = quick_items[1];
            let (t2, s2, g2, on2, f2) = quick_items[2];
            self.draw_quick_toggle_card(SIDE, y, qw, q_h, t0, s0, g0, on0, f0);
            self.draw_quick_toggle_card(SIDE + qw + GAP, y, right_w, q_h, t1, s1, g1, on1, f1);
            let row2_y = y + q_h + GAP;
            self.draw_quick_toggle_card(SIDE, row2_y, qw, q_h, t2, s2, g2, on2, f2);
            self.draw_density_card(SIDE + qw + GAP, row2_y, right_w, q_h);
            y += q_h * 2 + GAP * 2;
        } else {
            for (title, sub, glyph, on, flag) in quick_items {
                self.draw_quick_toggle_card(SIDE, y, content_w, q_h, title, sub, glyph, on, flag);
                y += q_h + 6;
            }
            self.draw_density_card(SIDE, y, content_w, q_h);
            y += q_h + GAP;
        }

        // ---- Row 3: 本机磁盘卷纯白大卡 ----
        let stacked = content_w < 360;
        let row_h = if stacked { 56 } else { 44 };
        let row_gap = 4;
        let rows_count = self.u.drives.len().max(1) as i32;
        let loading_extra = if !self.u.drives.is_empty() && self.u.volumes_loading {
            24
        } else {
            0
        };
        let card_h = CARD_PAD + 22 + rows_count * row_h + (rows_count - 1) * row_gap + loading_extra + CARD_PAD;
        self.card(SIDE, y, content_w, card_h, CARD_R);

        self.text(
            "本机磁盘卷",
            self.rect(SIDE + CARD_PAD, y + 8, content_w / 2, 18),
            self.t.fg,
            self.u.fonts.semi,
            DT_LEFT,
        );
        self.text(
            "勾选即保存 · 下次启动生效",
            self.rect(SIDE + content_w / 2, y + 8, content_w / 2 - CARD_PAD, 18),
            self.t.path_fg,
            self.u.fonts.small,
            DT_RIGHT | DT_END_ELLIPSIS,
        );

        let mut cy = y + CARD_PAD + 22;
        let tile_w = content_w - CARD_PAD * 2;
        if self.u.drives.is_empty() {
            self.tile(SIDE + CARD_PAD, cy, tile_w, row_h, TILE_R, self.t.alt_bg);
            self.text(
                if self.u.volumes_loading {
                    "正在后台检测磁盘卷列表…"
                } else {
                    "没有检测到可显示的磁盘卷。"
                },
                self.rect(SIDE + CARD_PAD + 10, cy, tile_w - 20, row_h),
                self.t.path_fg,
                self.u.fonts.small,
                DT_LEFT,
            );
        } else {
            for d in &self.u.drives {
                self.tile(SIDE + CARD_PAD, cy, tile_w, row_h, TILE_R, self.t.alt_bg);
                let badge_rc = self.rect(SIDE + CARD_PAD + 8, cy + (row_h - 26) / 2, 26, 26);
                if let Some(hdc) = self.hdc {
                    let bfill = if d.checked { self.t.accent } else { self.t.bg };
                    paint::round_rect(hdc, badge_rc, self.sc(7), bfill, None, self.t.alt_bg);
                }
                self.text(
                    &format!("{}:", d.letter),
                    badge_rc,
                    if d.checked { self.t.accent_fg } else { self.t.path_fg },
                    self.u.fonts.mono,
                    DT_CENTER,
                );

                let tw = 38;
                let tx = SIDE + CARD_PAD + tile_w - 10 - tw;
                let tr = self.rect(tx, cy + (row_h - 20) / 2, tw, 20);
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
                    self.hits.push((
                        self.rect(SIDE + CARD_PAD, cy, tile_w, row_h),
                        Hit::Drive(d.letter),
                    ));
                }

                let name_x = SIDE + CARD_PAD + 42;
                let name_w = if stacked {
                    tx - name_x - 8
                } else {
                    (tx - name_x - 10) * 5 / 11
                };
                self.text(
                    &d.title,
                    self.rect(name_x, cy + 5, name_w, 17),
                    self.t.fg,
                    self.u.fonts.semi,
                    DT_LEFT | DT_END_ELLIPSIS,
                );
                let vol_info = if d.files == "—" {
                    d.file_system.clone()
                } else {
                    format!("{} · {} 个文件", d.file_system, d.files)
                };
                self.text(
                    &vol_info,
                    self.rect(name_x, cy + 22, name_w, 16),
                    self.t.path_fg,
                    self.u.fonts.small,
                    DT_LEFT | DT_END_ELLIPSIS,
                );

                let pending =
                    d.indexable && d.in_catalog.is_some_and(|indexed| indexed != d.checked);
                let next_tip = if pending {
                    if d.checked {
                        "下次启动加入"
                    } else {
                        "下次启动移出"
                    }
                } else {
                    ""
                };
                if stacked {
                    let msg = if next_tip.is_empty() {
                        d.status.as_str()
                    } else {
                        next_tip
                    };
                    self.text(
                        msg,
                        self.rect(name_x, cy + 38, tx - name_x - 8, 14),
                        if next_tip.is_empty() {
                            d.status_color.value(self.t)
                        } else {
                            self.t.accent
                        },
                        self.u.fonts.small,
                        DT_LEFT | DT_END_ELLIPSIS,
                    );
                } else {
                    let sx = name_x + name_w + 6;
                    let sw = (tx - sx - 8).max(20);
                    let sy = if next_tip.is_empty() { cy + 13 } else { cy + 5 };
                    self.text(
                        &d.status,
                        self.rect(sx, sy, sw, 17),
                        d.status_color.value(self.t),
                        self.u.fonts.small,
                        DT_RIGHT | DT_END_ELLIPSIS,
                    );
                    if !next_tip.is_empty() {
                        self.text(
                            next_tip,
                            self.rect(sx, cy + 22, sw, 16),
                            self.t.accent,
                            self.u.fonts.semi,
                            DT_RIGHT | DT_END_ELLIPSIS,
                        );
                    }
                }
                cy += row_h + row_gap;
            }
            if self.u.volumes_loading {
                self.text(
                    "正在检测其他磁盘卷…",
                    self.rect(SIDE + CARD_PAD + 4, cy, tile_w - 8, 20),
                    self.t.path_fg,
                    self.u.fonts.small,
                    DT_LEFT,
                );
            }
        }
        y + card_h + 12
    }

    unsafe fn draw_hero_card(&mut self, x: i32, y: i32, w: i32, h: i32) {
        self.card(x, y, w, h, CARD_R);
        let m = &self.u.metrics;

        // 顶部标签 + 状态胶囊
        let lbl = "索引引擎";
        let lbl_w = if let Some(hdc) = self.hdc {
            measure_in(hdc, self.u.fonts.small, lbl) * 96 / self.u.dpi + 4
        } else {
            52
        };
        self.text(
            lbl,
            self.rect(x + CARD_PAD, y + 10, lbl_w, 18),
            self.t.path_fg,
            self.u.fonts.small,
            DT_LEFT,
        );

        let (pill_txt, pill_bg, pill_fg, dot_color) = if m.rebuilding {
            (
                "重建索引中",
                self.t.accent,
                self.t.accent_fg,
                theme::rgb(0xFA, 0xCC, 0x15),
            )
        } else if !m.ready_letters.is_empty() {
            ("实时监听中", self.t.ok_bg, self.t.ok, self.t.ok_dot)
        } else {
            ("索引加载中", self.t.track_bg, self.t.path_fg, self.t.muted_fg)
        };
        let pill_x = x + CARD_PAD + lbl_w + 4;
        let pill_w = 78;
        let pill_rc = self.rect(pill_x, y + 10, pill_w, 18);
        if let Some(hdc) = self.hdc {
            paint::round_rect(hdc, pill_rc, (pill_rc.bottom - pill_rc.top) / 2, pill_bg, None, self.t.bg);
            paint::circle(
                hdc,
                (pill_rc.left + self.sc(9)) as f32,
                0.5 * (pill_rc.top + pill_rc.bottom) as f32,
                self.sc(3).max(2) as f32,
                dot_color,
                None,
            );
        }
        self.text(
            pill_txt,
            self.rect(pill_x + 15, y + 10, pill_w - 17, 18),
            pill_fg,
            self.u.fonts.small,
            DT_LEFT,
        );

        // 右侧 FlClash 标志性 12 瓣花瓣纯黑重建按钮（直径 50）
        let fab_d = 50;
        let fab_x = x + w - CARD_PAD - fab_d;
        let fab_y = y + 12;
        let fab_rc = self.rect(fab_x, fab_y, fab_d, fab_d);
        let fab_hover = self.u.hover == Some(Hit::Rebuild);
        if let Some(hdc) = self.hdc {
            let cx = 0.5 * (fab_rc.left + fab_rc.right) as f32;
            let cy = 0.5 * (fab_rc.top + fab_rc.bottom) as f32;
            let outer_r = (fab_rc.right - fab_rc.left) as f32 * 0.49;
            let inner_r = outer_r * 0.87;
            let fill = if fab_hover {
                self.t.accent_hover
            } else {
                self.t.accent
            };
            paint::scalloped_flower(hdc, cx, cy, outer_r, inner_r, 12, self.u.anim_phase, fill);
        }
        self.text(
            "\u{E72C}",
            fab_rc,
            self.t.accent_fg,
            self.u.fonts.icon_lg,
            DT_CENTER,
        );
        self.hits.push((fab_rc, Hit::Rebuild));

        // 中部大号文件总数 KPI
        let total_str = if m.total_nodes > 0 {
            grouped(m.total_nodes)
        } else {
            "—".to_string()
        };
        let kpi_w = (fab_x - (x + CARD_PAD) - 10).max(80);
        self.text(
            &total_str,
            self.rect(x + CARD_PAD, y + 32, kpi_w, 28),
            self.t.fg,
            self.u.fonts.kpi,
            DT_LEFT | DT_END_ELLIPSIS,
        );

        // 技术标签 + 同步时间
        let tag_y = y + 63;
        let tag1 = self.rect(x + CARD_PAD, tag_y, 66, 18);
        if let Some(hdc) = self.hdc {
            paint::round_rect(hdc, tag1, (tag1.bottom - tag1.top) / 2, self.t.alt_bg, None, self.t.bg);
        }
        self.text("NTFS MFT", tag1, self.t.fg, self.u.fonts.small, DT_CENTER);

        let tag2 = self.rect(x + CARD_PAD + 70, tag_y, 50, 18);
        if let Some(hdc) = self.hdc {
            paint::round_rect(hdc, tag2, (tag2.bottom - tag2.top) / 2, self.t.alt_bg, None, self.t.bg);
        }
        self.text("USN 2s", tag2, self.t.fg, self.u.fonts.small, DT_CENTER);

        let sync_x = x + CARD_PAD + 126;
        let sync_w = (fab_x - sync_x - 6).max(20);
        self.text(
            &format!("· {}", m.synced_label),
            self.rect(sync_x, tag_y, sync_w, 18),
            self.t.path_fg,
            self.u.fonts.small,
            DT_LEFT | DT_END_ELLIPSIS,
        );

        // 底部区域：重建中显示动态波浪进度条，平时显示就绪卷内嵌条
        let bar_y = y + h - CARD_PAD - 26;
        let bar_w = w - CARD_PAD * 2;
        if let Some(permille) = m.building_permille {
            if let Some(hdc) = self.hdc {
                let track = self.rect(x + CARD_PAD, bar_y + 2, bar_w, 10);
                paint::wavy_progress(
                    hdc,
                    track,
                    permille,
                    self.u.anim_phase * 28.0,
                    self.t.border,
                    self.t.accent,
                );
            }
            self.text(
                "后台重建期间，当前旧索引仍可正常毫秒级搜索…",
                self.rect(x + CARD_PAD, bar_y + 14, bar_w, 14),
                self.t.path_fg,
                self.u.fonts.small,
                DT_LEFT | DT_END_ELLIPSIS,
            );
        } else {
            self.tile(x + CARD_PAD, bar_y, bar_w, 26, 9, self.t.alt_bg);
            self.text(
                "已就绪卷",
                self.rect(x + CARD_PAD + 9, bar_y, 64, 26),
                self.t.path_fg,
                self.u.fonts.small,
                DT_LEFT,
            );
            let vols = if m.ready_letters.is_empty() {
                "正在读取…".to_string()
            } else {
                let list: Vec<String> = m.ready_letters.iter().map(|c| format!("{c}:")).collect();
                format!("{}（缓存 v6）", list.join(" · "))
            };
            self.text(
                &vols,
                self.rect(x + CARD_PAD + 74, bar_y, bar_w - 83, 26),
                self.t.fg,
                self.u.fonts.mono,
                DT_RIGHT | DT_END_ELLIPSIS,
            );
        }
    }

    unsafe fn draw_memory_card(&self, x: i32, y: i32, w: i32, h: i32) {
        self.card(x, y, w, h, CARD_R);
        let m = &self.u.metrics;
        self.text(
            "内存占用",
            self.rect(x + CARD_PAD, y + 10, w - CARD_PAD * 2, 16),
            self.t.path_fg,
            self.u.fonts.small,
            DT_LEFT,
        );
        let mb_tenths = (m.memory_bytes as u64 * 10 + 500_000) / 1_000_000;
        let mem_str = format!("{}.{} MB", mb_tenths / 10, mb_tenths % 10);
        self.text(
            &mem_str,
            self.rect(x + CARD_PAD, y + 29, w - CARD_PAD * 2, 26),
            self.t.fg,
            self.u.fonts.kpi,
            DT_LEFT | DT_END_ELLIPSIS,
        );

        // 横向各盘节点分段比例条
        let bar_y = y + h - CARD_PAD - 44;
        let bar_w = (w - CARD_PAD * 2).max(20);
        let bar_rc = self.rect(x + CARD_PAD, bar_y, bar_w, 8);
        let seg_colors = [
            self.t.accent,
            theme::rgb(0x9C, 0xA3, 0xAF),
            theme::rgb(0xD4, 0xD4, 0xDC),
        ];
        if let Some(hdc) = self.hdc {
            paint::round_rect(hdc, bar_rc, self.sc(4), self.t.shell_bg, None, self.t.bg);
            let sum: usize = m.drive_counts.iter().map(|(_, n)| *n).sum();
            if sum > 0 {
                let total_px = bar_rc.right - bar_rc.left;
                let mut cur_x = bar_rc.left;
                for (idx, (_, cnt)) in m.drive_counts.iter().enumerate() {
                    let color = seg_colors[idx.min(seg_colors.len() - 1)];
                    let seg_w = if idx + 1 == m.drive_counts.len() {
                        (bar_rc.right - cur_x).max(0)
                    } else {
                        ((total_px as i64 * *cnt as i64) / sum as i64) as i32
                    };
                    if seg_w > 0 {
                        let gap = if idx > 0 { self.sc(2) } else { 0 };
                        let seg_rc = RECT {
                            left: (cur_x + gap).min(bar_rc.right),
                            top: bar_rc.top,
                            right: (cur_x + seg_w).min(bar_rc.right),
                            bottom: bar_rc.bottom,
                        };
                        if seg_rc.right > seg_rc.left {
                            paint::round_rect(hdc, seg_rc, self.sc(3), color, None, self.t.bg);
                        }
                        cur_x += seg_w;
                    }
                }
            }
        }

        // 前 2 个盘图例
        let mut ly = bar_y + 13;
        for (idx, (letter, cnt)) in m.drive_counts.iter().take(2).enumerate() {
            let color = seg_colors[idx.min(seg_colors.len() - 1)];
            if let Some(hdc) = self.hdc {
                let dr = self.rect(x + CARD_PAD, ly + 4, 7, 7);
                paint::circle(
                    hdc,
                    0.5 * (dr.left + dr.right) as f32,
                    0.5 * (dr.top + dr.bottom) as f32,
                    self.sc(3).max(2) as f32,
                    color,
                    None,
                );
            }
            self.text(
                &format!("{letter} 盘"),
                self.rect(x + CARD_PAD + 11, ly, 42, 15),
                self.t.path_fg,
                self.u.fonts.small,
                DT_LEFT,
            );
            self.text(
                &compact(*cnt),
                self.rect(x + CARD_PAD + 54, ly, (bar_w - 54).max(20), 15),
                self.t.fg,
                self.u.fonts.mono,
                DT_RIGHT | DT_END_ELLIPSIS,
            );
            ly += 16;
        }
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn draw_quick_toggle_card(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        title: &str,
        sub: &str,
        glyph: &str,
        on: bool,
        flag: Flag,
    ) {
        self.card(x, y, w, h, 14);
        let hit = Hit::Flag(flag);
        let icon_rc = self.rect(x + 9, y + (h - 28) / 2, 28, 28);
        if let Some(hdc) = self.hdc {
            let fill = if on { self.t.accent } else { self.t.alt_bg };
            paint::round_rect(hdc, icon_rc, self.sc(9), fill, None, self.t.bg);
        }
        self.text(
            glyph,
            icon_rc,
            if on { self.t.accent_fg } else { self.t.fg },
            self.u.fonts.icon,
            DT_CENTER,
        );

        let tw = 36;
        let tx = x + w - 9 - tw;
        let tr = self.rect(tx, y + (h - 19) / 2, tw, 19);
        if let Some(hdc) = self.hdc {
            paint::toggle_switch(hdc, tr, on, self.u.hover == Some(hit), true);
        }
        let text_x = x + 44;
        let text_w = (tx - text_x - 6).max(20);
        self.text(
            title,
            self.rect(text_x, y + 8, text_w, 17),
            self.t.fg,
            self.u.fonts.semi,
            DT_LEFT | DT_END_ELLIPSIS,
        );
        self.text(
            sub,
            self.rect(text_x, y + 26, text_w, 15),
            self.t.path_fg,
            self.u.fonts.small,
            DT_LEFT | DT_END_ELLIPSIS,
        );
        self.hits.push((self.rect(x, y, w, h), hit));
    }

    unsafe fn draw_density_card(&mut self, x: i32, y: i32, w: i32, h: i32) {
        self.card(x, y, w, h, 14);
        let icon_rc = self.rect(x + 9, y + (h - 28) / 2, 28, 28);
        if let Some(hdc) = self.hdc {
            paint::round_rect(hdc, icon_rc, self.sc(9), self.t.accent, None, self.t.bg);
        }
        self.text(
            "\u{E740}",
            icon_rc,
            self.t.accent_fg,
            self.u.fonts.icon,
            DT_CENTER,
        );

        let track_w = 96;
        let track_h = 28;
        let track_x = x + w - 9 - track_w;
        let track_y = y + (h - track_h) / 2;
        let track_rc = self.rect(track_x, track_y, track_w, track_h);
        if let Some(hdc) = self.hdc {
            paint::round_rect(
                hdc,
                track_rc,
                (track_rc.bottom - track_rc.top) / 2,
                self.t.track_bg,
                None,
                self.t.bg,
            );
        }

        let pad = 2;
        let seg_w = (track_w - pad * 2) / 2;
        let seg_h = track_h - pad * 2;
        let opts = [
            ("常规", ss_config::UiDensity::Regular),
            ("紧凑", ss_config::UiDensity::Compact),
        ];
        for (idx, (label, mode)) in opts.into_iter().enumerate() {
            let sx = track_x + pad + idx as i32 * seg_w;
            let sw = if idx == 0 {
                seg_w
            } else {
                track_w - pad * 2 - seg_w
            };
            let seg_rc = self.rect(sx, track_y + pad, sw, seg_h);
            let hit = Hit::Density(mode);
            let active = self.u.density == mode;
            let hovered = self.u.hover == Some(hit);
            if let Some(hdc) = self.hdc {
                if active {
                    paint::round_rect(
                        hdc,
                        seg_rc,
                        (seg_rc.bottom - seg_rc.top) / 2,
                        self.t.accent,
                        None,
                        self.t.track_bg,
                    );
                } else if hovered {
                    paint::round_rect(
                        hdc,
                        seg_rc,
                        (seg_rc.bottom - seg_rc.top) / 2,
                        self.t.hover_bg,
                        None,
                        self.t.track_bg,
                    );
                }
            }
            let fg = if active {
                self.t.accent_fg
            } else if hovered {
                self.t.fg
            } else {
                self.t.path_fg
            };
            self.text(label, seg_rc, fg, self.u.fonts.semi, DT_CENTER);
            self.hits.push((seg_rc, hit));
        }

        let text_x = x + 44;
        let text_w = (track_x - text_x - 6).max(20);
        let sub = match self.u.density {
            ss_config::UiDensity::Regular => "常规模式",
            ss_config::UiDensity::Compact => "紧凑模式",
        };
        self.text(
            "界面风格",
            self.rect(text_x, y + 8, text_w, 17),
            self.t.fg,
            self.u.fonts.semi,
            DT_LEFT | DT_END_ELLIPSIS,
        );
        self.text(
            sub,
            self.rect(text_x, y + 26, text_w, 15),
            self.t.path_fg,
            self.u.fonts.small,
            DT_LEFT | DT_END_ELLIPSIS,
        );
    }

    /// 第 2 页：搜索规则（Bento 双列热键/上限白卡 + 开关白卡 + 排除/预设双卡）。
    unsafe fn run_search(&mut self) -> i32 {
        let content_w = (self.logical_width() - SIDE * 2 - 6).max(260);
        let multi_col = content_w >= 430;
        let mut y = 4;

        // Row 1: 热键与结果上限双列卡片
        let hk_hint = self.u.hotkey_hint.clone();
        let lim_hint = self.u.limit_hint.clone();
        if multi_col {
            let cw = (content_w - GAP) / 2;
            let h1 = self.input_card_height(hk_hint.is_some());
            let h2 = self.input_card_height(lim_hint.is_some());
            let h = h1.max(h2);
            self.draw_input_card(
                SIDE,
                y,
                cw,
                h,
                "全局呼出热键",
                "回车或失焦即时校验（如 Alt+Space、F12）",
                0,
                hk_hint.as_deref(),
            );
            self.draw_input_card(
                SIDE + cw + GAP,
                y,
                content_w - GAP - cw,
                h,
                "搜索结果上限",
                "限制单次展示条数（20～5000）",
                1,
                lim_hint.as_deref(),
            );
            y += h + GAP;
        } else {
            let h1 = self.input_card_height(hk_hint.is_some());
            self.draw_input_card(
                SIDE,
                y,
                content_w,
                h1,
                "全局呼出热键",
                "回车或失焦即时校验（如 Alt+Space、F12）",
                0,
                hk_hint.as_deref(),
            );
            y += h1 + GAP;
            let h2 = self.input_card_height(lim_hint.is_some());
            self.draw_input_card(
                SIDE,
                y,
                content_w,
                h2,
                "搜索结果上限",
                "限制单次展示条数（20～5000）",
                1,
                lim_hint.as_deref(),
            );
            y += h2 + GAP;
        }

        // Row 2: 常规开关纯白卡（内嵌 2 条圆角块）
        let sw_card_h = CARD_PAD * 2 + 44 * 2 + 6;
        self.card(SIDE, y, content_w, sw_card_h, CARD_R);
        let tw = content_w - CARD_PAD * 2;
        self.draw_toggle_tile(
            SIDE + CARD_PAD,
            y + CARD_PAD,
            tw,
            "隐藏系统与隐藏文件",
            "屏蔽带隐藏/系统属性的文件及子目录（如 AppData）",
            self.u.hide_system,
            true,
            Hit::Flag(Flag::HideSystem),
        );
        self.draw_toggle_tile(
            SIDE + CARD_PAD,
            y + CARD_PAD + 50,
            tw,
            "开机自启（免 UAC 计划任务）",
            "登录 Windows 后静默常驻系统托盘",
            self.u.autostart,
            true,
            Hit::Flag(Flag::Autostart),
        );
        y += sw_card_h + GAP;

        // Row 3: 排除目录与预设范围双卡
        let excl = self.u.exclude.clone();
        let pres = self.u.presets.clone();
        if multi_col {
            let cw = (content_w - GAP) / 2;
            let h1 = self.folder_card_height(excl.len());
            let h2 = self.folder_card_height(pres.len());
            let h = h1.max(h2);
            self.draw_folder_card(SIDE, y, cw, h, "排除目录", "暂未配置排除目录", Folders::Exclude, &excl);
            self.draw_folder_card(
                SIDE + cw + GAP,
                y,
                content_w - GAP - cw,
                h,
                "预设搜索范围",
                "添加后出现在搜索范围下拉",
                Folders::Preset,
                &pres,
            );
            y += h + 12;
        } else {
            let h1 = self.folder_card_height(excl.len());
            self.draw_folder_card(SIDE, y, content_w, h1, "排除目录", "暂未配置排除目录", Folders::Exclude, &excl);
            y += h1 + GAP;
            let h2 = self.folder_card_height(pres.len());
            self.draw_folder_card(
                SIDE,
                y,
                content_w,
                h2,
                "预设搜索范围",
                "添加后出现在搜索范围下拉",
                Folders::Preset,
                &pres,
            );
            y += h2 + 12;
        }
        y
    }

    fn input_card_height(&self, has_hint: bool) -> i32 {
        CARD_PAD * 2 + 18 + 16 + 6 + INPUT_H + if has_hint { 18 } else { 0 }
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn draw_input_card(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        title: &str,
        sub: &str,
        edit_idx: usize,
        hint: Option<&str>,
    ) {
        self.card(x, y, w, h, CARD_R);
        let inner_w = w - CARD_PAD * 2;
        self.text(
            title,
            self.rect(x + CARD_PAD, y + CARD_PAD, inner_w, 18),
            self.t.fg,
            self.u.fonts.semi,
            DT_LEFT | DT_END_ELLIPSIS,
        );
        self.text(
            sub,
            self.rect(x + CARD_PAD, y + CARD_PAD + 18, inner_w, 16),
            self.t.path_fg,
            self.u.fonts.small,
            DT_LEFT | DT_END_ELLIPSIS,
        );
        let box_y = y + CARD_PAD + 40;
        let box_rc = self.rect(x + CARD_PAD, box_y, inner_w, INPUT_H);
        let fill = if hint.is_some() {
            self.t.err_bg
        } else {
            self.t.alt_bg
        };
        if let Some(hdc) = self.hdc {
            paint::round_rect(hdc, box_rc, self.sc(TILE_R), fill, None, self.t.bg);
        }
        let eh = self.sc(17);
        let etop = box_rc.top + (box_rc.bottom - box_rc.top - eh) / 2;
        self.edit_rects[edit_idx] = Some(RECT {
            left: box_rc.left + self.sc(9),
            top: etop,
            right: box_rc.right - self.sc(9),
            bottom: etop + eh,
        });
        self.hits.push((box_rc, Hit::Edit(edit_idx)));
        if let Some(msg) = hint {
            self.text(
                msg,
                self.rect(x + CARD_PAD, box_y + INPUT_H + 3, inner_w, 15),
                self.t.err,
                self.u.fonts.small,
                DT_LEFT | DT_END_ELLIPSIS,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn draw_toggle_tile(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        title: &str,
        sub: &str,
        on: bool,
        enabled: bool,
        hit: Hit,
    ) {
        let h = 44;
        self.tile(x, y, w, h, TILE_R, self.t.alt_bg);
        let tw = 38;
        let tx = x + w - 10 - tw;
        let tr = self.rect(tx, y + (h - 20) / 2, tw, 20);
        if let Some(hdc) = self.hdc {
            paint::toggle_switch(hdc, tr, on, self.u.hover == Some(hit), enabled);
        }
        let text_w = (tx - (x + 10) - 8).max(20);
        let fg = if enabled { self.t.fg } else { self.t.muted_fg };
        self.text(
            title,
            self.rect(x + 10, y + 5, text_w, 17),
            fg,
            self.u.fonts.semi,
            DT_LEFT | DT_END_ELLIPSIS,
        );
        self.text(
            sub,
            self.rect(x + 10, y + 23, text_w, 16),
            self.t.path_fg,
            self.u.fonts.small,
            DT_LEFT | DT_END_ELLIPSIS,
        );
        if enabled {
            self.hits.push((self.rect(x, y, w, h), hit));
        }
    }

    fn folder_card_height(&self, len: usize) -> i32 {
        let body = if len == 0 {
            28
        } else {
            len as i32 * ROW_H + (len as i32 - 1) * 4
        };
        CARD_PAD * 2 + 26 + body
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn draw_folder_card(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        title: &str,
        empty_tip: &str,
        which: Folders,
        items: &[String],
    ) {
        self.card(x, y, w, h, CARD_R);
        let btn_w = 56;
        self.text(
            title,
            self.rect(x + CARD_PAD, y + CARD_PAD, w - CARD_PAD * 2 - btn_w - 6, 20),
            self.t.fg,
            self.u.fonts.semi,
            DT_LEFT | DT_END_ELLIPSIS,
        );
        self.pill_button("+ 添加", x + w - CARD_PAD - btn_w, y + CARD_PAD - 1, 22, Hit::Add(which));

        let mut cy = y + CARD_PAD + 26;
        let tw = w - CARD_PAD * 2;
        if items.is_empty() {
            self.text(
                empty_tip,
                self.rect(x + CARD_PAD + 2, cy, tw - 4, 24),
                self.t.path_fg,
                self.u.fonts.small,
                DT_LEFT | DT_END_ELLIPSIS,
            );
        } else {
            for (i, path) in items.iter().enumerate() {
                self.path_tile(path, x + CARD_PAD, cy, tw, &[("\u{E711}", Hit::Remove(which, i))]);
                cy += ROW_H + 4;
            }
        }
    }

    /// 第 3 页：快选与收藏（总控白卡 + 可选三色底色白卡 + 收藏管理白卡）。
    unsafe fn run_popup(&mut self) -> i32 {
        let content_w = (self.logical_width() - SIDE * 2 - 6).max(260);
        let multi_col = content_w >= 400;
        let mut y = 4;

        // Card 1: 快选浮窗总控 + 3 列来源胶囊 + 最近保留条数
        let recent_hint = self.u.recent_hint.clone();
        let src_h = if multi_col { 32 } else { 32 * 3 + 8 };
        let rec_row_h = 42 + if recent_hint.is_some() { 16 } else { 0 };
        let c1_h = CARD_PAD * 2 + 38 + 8 + src_h + 8 + rec_row_h;
        self.card(SIDE, y, content_w, c1_h, CARD_R);

        let tw = content_w - CARD_PAD * 2;
        // 顶部总开关
        let toggle_w = 38;
        let tx = SIDE + CARD_PAD + tw - toggle_w;
        let tr = self.rect(tx, y + CARD_PAD + 8, toggle_w, 20);
        if let Some(hdc) = self.hdc {
            paint::toggle_switch(
                hdc,
                tr,
                self.u.popup,
                self.u.hover == Some(Hit::Flag(Flag::Popup)),
                true,
            );
        }
        self.text(
            "保存 / 打开对话框快选浮窗",
            self.rect(SIDE + CARD_PAD, y + CARD_PAD, tw - toggle_w - 10, 18),
            self.t.fg,
            self.u.fonts.semi,
            DT_LEFT | DT_END_ELLIPSIS,
        );
        self.text(
            "弹出系统文件对话框时自动贴附在下方",
            self.rect(SIDE + CARD_PAD, y + CARD_PAD + 19, tw - toggle_w - 10, 16),
            self.t.path_fg,
            self.u.fonts.small,
            DT_LEFT | DT_END_ELLIPSIS,
        );
        self.hits.push((
            self.rect(SIDE + CARD_PAD, y + CARD_PAD, tw, 36),
            Hit::Flag(Flag::Popup),
        ));

        // 3 列来源胶囊复选块
        let src_y = y + CARD_PAD + 44;
        let sources = [
            ("已打开文件夹", self.u.show_open, Flag::ShowOpen),
            ("收藏夹", self.u.show_favorites, Flag::ShowFavorites),
            ("最近打开", self.u.show_recent, Flag::ShowRecent),
        ];
        let enabled = self.u.popup;
        for (i, (label, on, flag)) in sources.into_iter().enumerate() {
            let (sx, sy, sw) = if multi_col {
                let sw = (tw - 12) / 3;
                (SIDE + CARD_PAD + i as i32 * (sw + 6), src_y, sw)
            } else {
                (SIDE + CARD_PAD, src_y + i as i32 * 36, tw)
            };
            let hit = Hit::Flag(flag);
            let r = self.rect(sx, sy, sw, 30);
            if let Some(hdc) = self.hdc {
                let fill = if !enabled {
                    self.t.alt_bg
                } else if on {
                    if self.u.hover == Some(hit) {
                        self.t.accent_hover
                    } else {
                        self.t.accent
                    }
                } else if self.u.hover == Some(hit) {
                    self.t.hover_bg
                } else {
                    self.t.alt_bg
                };
                paint::round_rect(hdc, r, self.sc(TILE_R), fill, None, self.t.bg);
            }
            let fg = if !enabled {
                self.t.muted_fg
            } else if on {
                self.t.accent_fg
            } else {
                self.t.path_fg
            };
            self.text(
                label,
                self.rect(sx + 10, sy, sw - 28, 30),
                fg,
                self.u.fonts.semi,
                DT_LEFT | DT_END_ELLIPSIS,
            );
            if on && enabled {
                self.text(
                    "\u{E73E}",
                    self.rect(sx + sw - 22, sy, 16, 30),
                    self.t.accent_fg,
                    self.u.fonts.icon,
                    DT_CENTER,
                );
            }
            if enabled {
                self.hits.push((r, hit));
            }
        }

        // 最近位置保留条数内嵌行
        let rec_y = src_y + src_h + 8;
        self.tile(SIDE + CARD_PAD, rec_y, tw, rec_row_h, TILE_R, self.t.alt_bg);
        let box_w = 64;
        let bx = SIDE + CARD_PAD + tw - 8 - box_w;
        let box_rc = self.rect(bx, rec_y + 7, box_w, INPUT_H);
        if let Some(hdc) = self.hdc {
            let fill = if recent_hint.is_some() {
                self.t.err_bg
            } else {
                self.t.bg
            };
            paint::round_rect(hdc, box_rc, self.sc(8), fill, None, self.t.alt_bg);
        }
        let eh = self.sc(17);
        let etop = box_rc.top + (box_rc.bottom - box_rc.top - eh) / 2;
        self.edit_rects[2] = Some(RECT {
            left: box_rc.left + self.sc(8),
            top: etop,
            right: box_rc.right - self.sc(8),
            bottom: etop + eh,
        });
        self.hits.push((box_rc, Hit::Edit(2)));
        self.text(
            "最近位置保留条数",
            self.rect(SIDE + CARD_PAD + 10, rec_y + 5, bx - (SIDE + CARD_PAD + 18), 17),
            self.t.fg,
            self.u.fonts.semi,
            DT_LEFT | DT_END_ELLIPSIS,
        );
        self.text(
            "最多记录的历史目录数（0～50）",
            self.rect(SIDE + CARD_PAD + 10, rec_y + 22, bx - (SIDE + CARD_PAD + 18), 15),
            self.t.path_fg,
            self.u.fonts.small,
            DT_LEFT | DT_END_ELLIPSIS,
        );
        if let Some(err) = recent_hint.as_deref() {
            self.text(
                err,
                self.rect(SIDE + CARD_PAD + 10, rec_y + 40, tw - 20, 14),
                self.t.err,
                self.u.fonts.small,
                DT_LEFT | DT_END_ELLIPSIS,
            );
        }
        y += c1_h + GAP;

        // Card 2: 按来源显示自定义底色（默认关闭，开启后展开选色胶囊）
        let show_swatches = self.u.popup && self.u.popup_colors.enabled;
        let narrow_sw = tw < 380;
        let sw_extra = if show_swatches {
            if narrow_sw { 68 } else { 36 }
        } else {
            0
        };
        let c2_h = CARD_PAD * 2 + 36 + sw_extra;
        self.card(SIDE, y, content_w, c2_h, CARD_R);
        let c2_tr = self.rect(tx, y + CARD_PAD + 8, toggle_w, 20);
        if let Some(hdc) = self.hdc {
            paint::toggle_switch(
                hdc,
                c2_tr,
                self.u.popup_colors.enabled,
                self.u.hover == Some(Hit::Flag(Flag::PopupColors)),
                self.u.popup,
            );
        }
        self.text(
            "按来源显示自定义底色（可选）",
            self.rect(SIDE + CARD_PAD, y + CARD_PAD, tw - toggle_w - 10, 18),
            if self.u.popup { self.t.fg } else { self.t.muted_fg },
            self.u.fonts.semi,
            DT_LEFT | DT_END_ELLIPSIS,
        );
        self.text(
            "默认关闭呈 FlClash 纯净单色；开启后可自定义三类条目底色",
            self.rect(SIDE + CARD_PAD, y + CARD_PAD + 18, tw - toggle_w - 10, 16),
            self.t.path_fg,
            self.u.fonts.small,
            DT_LEFT | DT_END_ELLIPSIS,
        );
        if self.u.popup {
            self.hits.push((
                self.rect(SIDE + CARD_PAD, y + CARD_PAD, tw, 36),
                Hit::Flag(Flag::PopupColors),
            ));
        }

        if show_swatches {
            let sw_y = y + CARD_PAD + 42;
            let reset_w = 78;
            let gap = 6;
            let sw_total = if narrow_sw { tw } else { tw - reset_w - gap };
            let sw_w = (sw_total - gap * 2) / 3;
            let specs = [
                ("已打开", self.u.popup_colors.open, PopupColor::Open),
                ("收藏", self.u.popup_colors.favorite, PopupColor::Favorite),
                ("最近打开", self.u.popup_colors.recent, PopupColor::Recent),
            ];
            for (i, (label, color, which)) in specs.into_iter().enumerate() {
                let sx = SIDE + CARD_PAD + i as i32 * (sw_w + gap);
                let hit = Hit::Color(which);
                let sr = self.rect(sx, sw_y, sw_w, 28);
                if let Some(hdc) = self.hdc {
                    let fill = if self.u.hover == Some(hit) {
                        self.t.hover_bg
                    } else {
                        self.t.alt_bg
                    };
                    paint::round_rect(hdc, sr, self.sc(TILE_R), fill, None, self.t.bg);
                    paint::round_rect(
                        hdc,
                        self.rect(sx + 7, sw_y + 7, 14, 14),
                        self.sc(4),
                        color,
                        Some(self.t.border_strong),
                        fill,
                    );
                }
                self.text(
                    label,
                    self.rect(sx + 25, sw_y, sw_w - 28, 28),
                    self.t.fg,
                    self.u.fonts.small,
                    DT_LEFT | DT_END_ELLIPSIS,
                );
                self.hits.push((sr, hit));
            }
            let (rx, ry) = if narrow_sw {
                (SIDE + CARD_PAD, sw_y + 34)
            } else {
                (SIDE + CARD_PAD + tw - reset_w, sw_y)
            };
            self.pill_button("恢复默认色", rx, ry + 2, 24, Hit::ResetColors);
        }
        y += c2_h + GAP;

        // Card 3: 收藏夹管理纯白卡
        let favs = self.u.favorites.clone();
        let fav_body = if favs.is_empty() {
            28
        } else {
            favs.len() as i32 * ROW_H + (favs.len() as i32 - 1) * 4
        };
        let c3_h = CARD_PAD * 2 + 24 + fav_body;
        self.card(SIDE, y, content_w, c3_h, CARD_R);
        self.text(
            "收藏夹管理",
            self.rect(SIDE + CARD_PAD, y + CARD_PAD, tw / 2, 18),
            self.t.fg,
            self.u.fonts.semi,
            DT_LEFT,
        );
        self.text(
            "排序与删除即时同步至搜索首页与浮窗",
            self.rect(SIDE + CARD_PAD + tw / 2 - 40, y + CARD_PAD, tw / 2 + 40, 18),
            self.t.path_fg,
            self.u.fonts.small,
            DT_RIGHT | DT_END_ELLIPSIS,
        );
        let mut fy = y + CARD_PAD + 24;
        if favs.is_empty() {
            self.text(
                "还没有收藏。在快选浮窗里右键任意文件夹即可添加到收藏。",
                self.rect(SIDE + CARD_PAD + 2, fy, tw - 4, 24),
                self.t.path_fg,
                self.u.fonts.small,
                DT_LEFT | DT_END_ELLIPSIS,
            );
        } else {
            for (i, path) in favs.iter().enumerate() {
                self.path_tile(
                    path,
                    SIDE + CARD_PAD,
                    fy,
                    tw,
                    &[
                        ("\u{E74A}", Hit::FavUp(i)),
                        ("\u{E74B}", Hit::FavDown(i)),
                        ("\u{E711}", Hit::FavRemove(i)),
                    ],
                );
                fy += ROW_H + 4;
            }
        }
        y + c3_h + 12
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
    // 切换页面前，先提交当前页可能已编辑但尚未失焦的输入框
    let leaving = SUI.with(|c| c.borrow().as_ref().map(|u| u.tab));
    match leaving {
        Some(Tab::Search) if tab != Tab::Search => {
            commit_edit(0, true);
            commit_edit(1, true);
        }
        Some(Tab::Popup) if tab != Tab::Popup => {
            commit_edit(2, true);
        }
        _ => {}
    }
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
        if tab == Tab::Drives {
            refresh_metrics_and_anim();
        }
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
        paint::fill_rect(mem, lrc, t.shell_bg);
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
            if let Some((top, h)) = scroll_thumb(u.total_h, lrc.bottom, u.scroll as f32, sc(26)) {
                let w = sc(4);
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
        RECT { bottom: r.top + 1, ..r },
        RECT { top: r.bottom - 1, ..r },
        RECT { right: r.left + 1, ..r },
        RECT { left: r.right - 1, ..r },
    ] {
        paint::fill_rect(hdc, line, color);
    }
}

/// 绘制宽窗左侧胶囊侧边栏 + 右侧页眉，或窄窗顶部双行胶囊导航（无底部动作栏）。
unsafe fn paint_chrome(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let hdc = BeginPaint(hwnd, &mut ps);
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let t = theme::current();
    let state = SUI.with(|c| {
        c.borrow().as_ref().map(|u| {
            (
                u.dpi,
                u.fonts,
                u.tab,
                u.toast.clone(),
                u.toast_error,
                u.hover,
                u.keyboard_focus,
            )
        })
    });
    if let Some((dpi, fonts, active_tab, toast, toast_err, hover, focus)) = state {
        let sc = |v: i32| v * dpi / 96;
        let wide = rc.right >= sc(WIDE_MIN);
        let mut hits: Vec<(RECT, Hit)> = Vec::new();
        let flags = DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX;

        if wide {
            let nav_w = sc(NAV_W);
            let nav_area = RECT {
                left: 0,
                top: 0,
                right: nav_w,
                bottom: rc.bottom,
            };
            paint::buffered(hdc, nav_area, |mem, lrc| unsafe {
                paint::fill_rect(mem, lrc, t.shell_bg);
                // 顶部品牌标识（纯黑圆角 S 徽章）
                let logo = RECT {
                    left: sc(14),
                    top: sc(12),
                    right: sc(38),
                    bottom: sc(36),
                };
                paint::round_rect(mem, logo, sc(7), t.accent, None, t.shell_bg);
                let mut lr = logo;
                text(mem, "S", &mut lr, t.accent_fg, fonts.semi, flags | DT_CENTER);
                let mut br = RECT {
                    left: sc(45),
                    top: sc(10),
                    right: lrc.right - sc(8),
                    bottom: sc(25),
                };
                text(mem, "SaveSearch", &mut br, t.fg, fonts.semi, flags | DT_LEFT);
                let mut sr = RECT {
                    left: sc(45),
                    top: sc(24),
                    right: lrc.right - sc(8),
                    bottom: sc(37),
                };
                text(mem, "NTFS 极速检索", &mut sr, t.path_fg, fonts.small, flags | DT_LEFT);

                // 3 个胶囊导航项
                for (i, (tab, label, glyph)) in TABS.iter().enumerate() {
                    let y = sc(52 + 38 * i as i32);
                    let item = RECT {
                        left: sc(10),
                        top: y,
                        right: lrc.right - sc(10),
                        bottom: y + sc(32),
                    };
                    let hit = Hit::Tab(*tab);
                    let active = *tab == active_tab;
                    let hovered = hover == Some(hit);
                    if active || hovered {
                        let fill = if active { t.accent } else { t.track_bg };
                        paint::round_rect(mem, item, (item.bottom - item.top) / 2, fill, None, t.shell_bg);
                    }
                    let fg = if active {
                        t.accent_fg
                    } else if hovered {
                        t.fg
                    } else {
                        t.path_fg
                    };
                    let mut gr = RECT {
                        left: item.left + sc(10),
                        right: item.left + sc(28),
                        ..item
                    };
                    text(mem, glyph, &mut gr, fg, fonts.icon, flags | DT_CENTER);
                    let mut tr = RECT {
                        left: item.left + sc(32),
                        right: item.right - sc(8),
                        ..item
                    };
                    text(mem, label, &mut tr, fg, fonts.semi, flags | DT_LEFT);
                    if focus == Some(hit) {
                        focus_frame(mem, item, t.accent);
                    }
                    hits.push((item, hit));
                }

                // 左下角版本小胶囊块
                let ver_rc = RECT {
                    left: sc(10),
                    top: lrc.bottom - sc(38),
                    right: lrc.right - sc(10),
                    bottom: lrc.bottom - sc(12),
                };
                if ver_rc.top > sc(180) {
                    paint::round_rect(mem, ver_rc, sc(10), t.track_bg, None, t.shell_bg);
                    let mut vl = RECT {
                        left: ver_rc.left + sc(10),
                        right: ver_rc.right - sc(10),
                        ..ver_rc
                    };
                    text(mem, "SaveSearch", &mut vl, t.path_fg, fonts.small, flags | DT_LEFT);
                    text(
                        mem,
                        concat!("v", env!("CARGO_PKG_VERSION")),
                        &mut vl,
                        t.path_fg,
                        fonts.mono,
                        flags | DT_RIGHT,
                    );
                }
            });

            // 右侧顶部页眉（大标题 + 自动保存胶囊提示）
            let head_area = RECT {
                left: nav_w,
                top: 0,
                right: rc.right,
                bottom: sc(HEADER_H),
            };
            paint::buffered(hdc, head_area, |mem, lrc| unsafe {
                paint::fill_rect(mem, lrc, t.shell_bg);
                let title = TABS
                    .iter()
                    .find(|(tab, _, _)| *tab == active_tab)
                    .map_or("", |(_, l, _)| *l);
                let mut tr = RECT {
                    left: sc(SIDE + 2),
                    top: sc(6),
                    right: lrc.right / 2,
                    bottom: lrc.bottom,
                };
                text(mem, title, &mut tr, t.fg, fonts.heading, flags | DT_LEFT);

                paint_toast_pill(
                    mem,
                    RECT {
                        left: lrc.right / 3,
                        top: sc(6),
                        right: lrc.right - sc(SIDE + 6),
                        bottom: lrc.bottom,
                    },
                    toast.as_deref(),
                    toast_err,
                    t,
                    fonts.small,
                    dpi,
                );
            });
        } else {
            let top_area = RECT {
                left: 0,
                top: 0,
                right: rc.right,
                bottom: sc(TOP_H),
            };
            paint::buffered(hdc, top_area, |mem, lrc| unsafe {
                paint::fill_rect(mem, lrc, t.shell_bg);
                // 第 1 行：品牌 + 自动保存胶囊
                let logo = RECT {
                    left: sc(SIDE),
                    top: sc(7),
                    right: sc(SIDE + 20),
                    bottom: sc(27),
                };
                paint::round_rect(mem, logo, sc(6), t.accent, None, t.shell_bg);
                let mut lr = logo;
                text(mem, "S", &mut lr, t.accent_fg, fonts.semi, flags | DT_CENTER);
                let mut br = RECT {
                    left: sc(SIDE + 26),
                    top: sc(6),
                    right: sc(SIDE + 120),
                    bottom: sc(28),
                };
                text(mem, "SaveSearch", &mut br, t.fg, fonts.semi, flags | DT_LEFT);

                paint_toast_pill(
                    mem,
                    RECT {
                        left: sc(SIDE + 120),
                        top: sc(6),
                        right: lrc.right - sc(SIDE),
                        bottom: sc(28),
                    },
                    toast.as_deref(),
                    toast_err,
                    t,
                    fonts.small,
                    dpi,
                );

                // 第 2 行：三段式胶囊轨道
                let track = RECT {
                    left: sc(SIDE),
                    top: sc(34),
                    right: lrc.right - sc(SIDE),
                    bottom: sc(62),
                };
                paint::round_rect(mem, track, (track.bottom - track.top) / 2, t.track_bg, None, t.shell_bg);
                let pad = sc(2);
                let seg_w = (track.right - track.left - pad * 2) / TABS.len() as i32;
                for (i, (tab, label, _)) in TABS.iter().enumerate() {
                    let x = track.left + pad + i as i32 * seg_w;
                    let item = RECT {
                        left: x,
                        top: track.top + pad,
                        right: if i + 1 == TABS.len() {
                            track.right - pad
                        } else {
                            x + seg_w
                        },
                        bottom: track.bottom - pad,
                    };
                    let hit = Hit::Tab(*tab);
                    let active = *tab == active_tab;
                    if active {
                        paint::round_rect(mem, item, (item.bottom - item.top) / 2, t.accent, None, t.track_bg);
                    }
                    let mut tr = item;
                    text(
                        mem,
                        label,
                        &mut tr,
                        if active { t.accent_fg } else { t.path_fg },
                        fonts.semi,
                        flags | DT_CENTER,
                    );
                    if focus == Some(hit) {
                        focus_frame(mem, item, t.accent);
                    }
                    hits.push((item, hit));
                }
            });
        }

        SUI.with(|c| {
            if let Some(u) = c.borrow_mut().as_mut() {
                u.chrome_hits = hits;
            }
        });
    }
    let _ = EndPaint(hwnd, &ps);
}

unsafe fn paint_toast_pill(
    hdc: HDC,
    area: RECT,
    toast: Option<&str>,
    is_error: bool,
    t: Theme,
    font: HFONT,
    dpi: i32,
) {
    let sc = |v: i32| v * dpi / 96;
    let flags = DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX;
    match toast {
        Some(msg) => {
            let text_str = if is_error {
                msg.to_string()
            } else {
                format!("✓ {msg}")
            };
            let max_w = (area.right - area.left).max(40);
            let pw = (measure_in(hdc, font, &text_str) + sc(18)).min(max_w);
            let ph = sc(20);
            let py = area.top + (area.bottom - area.top - ph) / 2;
            let pill = RECT {
                left: area.right - pw,
                top: py,
                right: area.right,
                bottom: py + ph,
            };
            let (bg, fg) = if is_error {
                (t.err_bg, t.err)
            } else {
                (t.ok_bg, t.ok)
            };
            paint::round_rect(hdc, pill, ph / 2, bg, None, t.shell_bg);
            let mut tr = RECT {
                left: pill.left + sc(8),
                right: pill.right - sc(8),
                ..pill
            };
            text(hdc, &text_str, &mut tr, fg, font, flags | DT_CENTER | DT_END_ELLIPSIS);
        }
        None => {
            let mut tr = area;
            text(
                hdc,
                "所有更改即时生效",
                &mut tr,
                t.path_fg,
                font,
                flags | DT_RIGHT | DT_END_ELLIPSIS,
            );
        }
    }
}

fn after_favorite_change(result: std::io::Result<bool>) {
    if let Err(e) = result {
        flash_toast(format!("收藏夹写入失败：{e}"), true);
    } else {
        flash_toast("收藏夹已同步".into(), false);
    }
    let now = ss_config::favorites();
    SUI.with(|c| {
        if let Some(u) = c.borrow_mut().as_mut() {
            u.favorites = now;
        }
    });
    crate::searchwin::refresh_home_if_empty();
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
            if f == Flag::Autostart {
                let next = SUI.with(|c| {
                    c.borrow_mut().as_mut().map(|u| {
                        u.autostart = !u.autostart;
                        u.autostart
                    })
                });
                if let Some(enabled) = next {
                    crate::autostart::request(enabled);
                    flash_toast("正在更新开机自启…".into(), false);
                }
                invalidate_content();
                return;
            }
            let updated = SUI.with(|c| {
                c.borrow_mut().as_mut().map(|u| {
                    let v = u.flag_mut(f);
                    *v = !*v;
                    (
                        u.hide_system,
                        u.popup,
                        u.show_favorites,
                        u.show_recent,
                        u.show_open,
                        u.popup_colors,
                    )
                })
            });
            if let Some((hide_sys, popup, fav, rec, open, colors)) = updated {
                let res = ss_config::update_settings(|s| {
                    s.hide_system = hide_sys;
                    s.popup_enabled = popup;
                    s.popup_show_favorites = fav;
                    s.popup_show_recent = rec;
                    s.popup_show_open = open;
                    s.popup_colors = colors;
                });
                match res {
                    Ok(()) => {
                        if f == Flag::HideSystem {
                            crate::searchwin::refresh_scopes();
                        }
                        flash_toast("已自动保存".into(), false);
                    }
                    Err(e) => flash_toast(format!("保存失败：{e}"), true),
                }
            }
            invalidate_content();
        }
        Hit::Density(next_density) => {
            let unchanged = SUI.with(|c| {
                c.borrow()
                    .as_ref()
                    .is_some_and(|u| u.density == next_density)
            });
            if unchanged {
                return;
            }
            let save_res = ss_config::update_settings(|s| s.ui_density = next_density);
            apply_settings_density(next_density);
            crate::searchwin::apply_density(next_density);
            crate::dlgpopup::apply_density(next_density);
            match save_res {
                Ok(()) => {
                    let msg = match next_density {
                        ss_config::UiDensity::Regular => "已切换为常规模式",
                        ss_config::UiDensity::Compact => "已切换为紧凑模式",
                    };
                    flash_toast(msg.into(), false);
                }
                Err(e) => flash_toast(format!("保存失败：{e}"), true),
            }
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
                let next_colors = SUI.with(|c| {
                    c.borrow_mut().as_mut().map(|u| {
                        *which.value_mut(&mut u.popup_colors) = dialog.rgbResult.0;
                        u.popup_colors
                    })
                });
                if let Some(colors) = next_colors {
                    match ss_config::update_settings(|s| s.popup_colors = colors) {
                        Ok(()) => flash_toast("底色已自动保存".into(), false),
                        Err(e) => flash_toast(format!("保存失败：{e}"), true),
                    }
                }
                invalidate_content();
            }
        }
        Hit::ResetColors => {
            let defaults = ss_config::PopupColors::default();
            let next_colors = SUI.with(|c| {
                c.borrow_mut().as_mut().map(|u| {
                    u.popup_colors.open = defaults.open;
                    u.popup_colors.favorite = defaults.favorite;
                    u.popup_colors.recent = defaults.recent;
                    u.popup_colors
                })
            });
            if let Some(colors) = next_colors {
                match ss_config::update_settings(|s| s.popup_colors = colors) {
                    Ok(()) => flash_toast("已恢复默认三色".into(), false),
                    Err(e) => flash_toast(format!("保存失败：{e}"), true),
                }
            }
            invalidate_content();
        }
        Hit::Drive(letter) => {
            let rejected = SUI.with(|c| {
                let mut b = c.borrow_mut();
                let Some(u) = b.as_mut() else { return false };
                let Some(idx) = u.drives.iter().position(|d| d.letter == letter) else {
                    return false;
                };
                if !u.drives[idx].indexable {
                    return false;
                }
                let checked_count = u
                    .drives
                    .iter()
                    .filter(|d| d.indexable && d.checked)
                    .count();
                if u.drives[idx].checked && checked_count <= 1 && !u.volumes_loading {
                    return true;
                }
                u.drive_selection.toggle(letter);
                u.drives[idx].checked = u.drive_selection.checked(letter);
                false
            });
            if rejected {
                flash_toast("请至少保留一个索引磁盘。".into(), true);
                return;
            }
            persist_drives_if_ready();
            invalidate_content();
        }
        Hit::Rebuild => {
            let letters = crate::CATALOG
                .get()
                .and_then(|cat| cat.read().as_ref().map(|c| c.drive_letters()))
                .unwrap_or_default();
            if letters.is_empty() {
                flash_toast("索引还没有建立完成。".into(), false);
            } else if crate::rebuild_drives(letters) {
                refresh_metrics_and_anim();
                flash_toast("已在后台开始重建索引".into(), false);
                invalidate_content();
            } else {
                flash_toast("正在重建索引，请稍候。".into(), false);
            }
        }
        Hit::Add(which) => {
            let Some(hwnd) = SUI.with(|c| c.borrow().as_ref().map(|u| u.hwnd)) else {
                return;
            };
            if let Some(path) = pick_folder(hwnd) {
                let next_lists = SUI.with(|c| {
                    c.borrow_mut().as_mut().map(|u| {
                        let list = u.folders_mut(which);
                        if !list.iter().any(|p| p.eq_ignore_ascii_case(&path)) {
                            list.push(path);
                        }
                        (u.exclude.clone(), u.presets.clone())
                    })
                });
                if let Some((exclude, presets)) = next_lists {
                    match ss_config::update_settings(|s| {
                        s.exclude_dirs = exclude;
                        s.preset_folders = presets;
                    }) {
                        Ok(()) => {
                            crate::searchwin::refresh_scopes();
                            flash_toast("目录规则已保存".into(), false);
                        }
                        Err(e) => flash_toast(format!("保存失败：{e}"), true),
                    }
                }
                invalidate_content();
            }
        }
        Hit::Remove(which, i) => {
            let next_lists = SUI.with(|c| {
                c.borrow_mut().as_mut().map(|u| {
                    let list = u.folders_mut(which);
                    if i < list.len() {
                        list.remove(i);
                    }
                    (u.exclude.clone(), u.presets.clone())
                })
            });
            if let Some((exclude, presets)) = next_lists {
                match ss_config::update_settings(|s| {
                    s.exclude_dirs = exclude;
                    s.preset_folders = presets;
                }) {
                    Ok(()) => {
                        crate::searchwin::refresh_scopes();
                        flash_toast("目录已移除".into(), false);
                    }
                    Err(e) => flash_toast(format!("保存失败：{e}"), true),
                }
            }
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

unsafe fn apply_settings_density(next_density: ss_config::UiDensity) {
    let Some((hwnd, old_dpi)) =
        SUI.with(|c| c.borrow().as_ref().map(|u| (u.hwnd, u.dpi.max(1))))
    else {
        return;
    };
    let raw_dpi = GetDpiForWindow(hwnd).max(96) as i32;
    let new_dpi = theme::scaled_dpi(raw_dpi, next_density);
    let fonts = make_fonts(new_dpi);
    let old = SUI.with(|c| {
        c.borrow_mut().as_mut().map(|u| {
            let old = u.fonts;
            u.density = next_density;
            u.scroll = u.scroll * new_dpi / old_dpi;
            u.fonts = fonts;
            u.dpi = new_dpi;
            u.hover = None;
            (old, u.edits)
        })
    });
    let Some((old, edits)) = old else {
        return;
    };
    for e in edits {
        send(e, WM_SETFONT, fonts.mono.0 as usize, 1);
    }
    delete_fonts(old);
    if !IsZoomed(hwnd).as_bool() {
        let mut cur = RECT::default();
        if GetWindowRect(hwnd, &mut cur).is_ok() {
            let cur_w = cur.right - cur.left;
            let cur_h = cur.bottom - cur.top;
            let cx = (cur.left + cur.right) / 2;
            let cy = (cur.top + cur.bottom) / 2;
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
            let min_w = 340 * new_dpi / 96;
            let min_h = 300 * new_dpi / 96;
            let max_w = (wr.right - wr.left - 16 * new_dpi / 96).max(min_w);
            let max_h = (wr.bottom - wr.top - 24 * new_dpi / 96).max(min_h);
            let new_w = ((cur_w * new_dpi + old_dpi / 2) / old_dpi).clamp(min_w, max_w);
            let new_h = ((cur_h * new_dpi + old_dpi / 2) / old_dpi).clamp(min_h, max_h);
            let new_x = (cx - new_w / 2).clamp(wr.left, (wr.right - new_w).max(wr.left));
            let new_y = (cy - new_h / 2).clamp(wr.top, (wr.bottom - new_h).max(wr.top));
            let _ = MoveWindow(hwnd, new_x, new_y, new_w, new_h, true);
        }
    }
    layout_content();
    invalidate_content();
    invalidate_frame();
}

unsafe fn on_dpi_changed(hwnd: HWND, wp: WPARAM, lp: LPARAM) {
    let raw_dpi = ((wp.0 & 0xFFFF) as i32).max(96);
    let density = SUI.with(|c| {
        c.borrow()
            .as_ref()
            .map_or(ss_config::UiDensity::Regular, |u| u.density)
    });
    let new_dpi = theme::scaled_dpi(raw_dpi, density);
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
        send(e, WM_SETFONT, fonts.mono.0 as usize, 1);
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
            let min_h = 26 * u.dpi / 96;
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
            let edit_hwnd = HWND(lp.0 as *mut c_void);
            let (bg, fg) = SUI
                .with(|c| {
                    c.borrow().as_ref().map(|u| {
                        if edit_hwnd == u.edits[0] {
                            if u.hotkey_hint.is_some() {
                                (t.err_bg, t.err)
                            } else {
                                (t.alt_bg, t.fg)
                            }
                        } else if edit_hwnd == u.edits[1] {
                            if u.limit_hint.is_some() {
                                (t.err_bg, t.err)
                            } else {
                                (t.alt_bg, t.fg)
                            }
                        } else if u.recent_hint.is_some() {
                            (t.err_bg, t.err)
                        } else {
                            (t.bg, t.fg)
                        }
                    })
                })
                .unwrap_or((t.alt_bg, t.fg));
            SetTextColor(hdc, COLORREF(fg));
            SetBkColor(hdc, COLORREF(bg));
            LRESULT(theme::solid_brush(bg).0 as isize)
        }
        WM_COMMAND if ((wp.0 >> 16) as u32) == EN_KILLFOCUS => {
            let edit_hwnd = HWND(lp.0 as *mut c_void);
            let idx = SUI.with(|c| {
                c.borrow()
                    .as_ref()
                    .and_then(|u| u.edits.iter().position(|&e| e == edit_hwnd))
            });
            if let Some(i) = idx {
                commit_edit(i, true);
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wp.0 >> 16) & 0xFFFF) as i16 as i32;
            let dpi = SUI.with(|c| c.borrow().as_ref().map_or(96, |u| u.dpi));
            scroll_by(-delta * 68 * dpi / 96 / 120);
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
                            scroll_thumb(u.total_h, rc.bottom, u.scroll as f32, 26 * u.dpi / 96)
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
            SUI.with(|c| {
                if let Some(u) = c.borrow_mut().as_mut() {
                    u.keyboard_focus = None;
                }
            });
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
            let raw_dpi = GetDpiForWindow(hwnd).max(96) as i32;
            let density = SUI.with(|c| {
                c.borrow()
                    .as_ref()
                    .map_or_else(|| ss_config::load_settings().ui_density, |u| u.density)
            });
            let dpi = theme::scaled_dpi(raw_dpi, density);
            info.ptMinTrackSize.x = 340 * dpi / 96;
            info.ptMinTrackSize.y = 300 * dpi / 96;
            LRESULT(0)
        }
        WM_TIMER if wp.0 == TOAST_TIMER => {
            let _ = KillTimer(Some(hwnd), TOAST_TIMER);
            SUI.with(|c| {
                if let Some(u) = c.borrow_mut().as_mut() {
                    if !u.toast_error {
                        u.toast = None;
                    }
                }
            });
            invalidate_frame();
            LRESULT(0)
        }
        WM_TIMER if wp.0 == ANIM_TIMER => {
            SUI.with(|c| {
                if let Some(u) = c.borrow_mut().as_mut() {
                    u.anim_phase = (u.anim_phase + 0.14) % std::f32::consts::TAU;
                }
            });
            refresh_metrics_and_anim();
            if let Some(content) = SUI.with(|c| c.borrow().as_ref().map(|u| u.content)) {
                let _ = InvalidateRect(Some(content), None, false);
            }
            LRESULT(0)
        }
        WM_APP_VOLUMES_READY => {
            let volumes = Box::from_raw(lp.0 as *mut Vec<VolumeInfo>);
            on_volumes_ready(*volumes);
            LRESULT(0)
        }
        WM_APP_SETTINGS_REFRESH => {
            refresh_metrics_and_anim();
            start_volume_scan(hwnd);
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            if let Some(content) = SUI.with(|c| c.borrow().as_ref().map(|u| u.content)) {
                send(content, msg, wp.0, lp.0);
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let (x, y) = xy(lp);
            let hit = SUI.with(|c| c.borrow().as_ref().and_then(|u| hit_at(&u.chrome_hits, x, y)));
            SUI.with(|c| {
                if let Some(u) = c.borrow_mut().as_mut() {
                    u.pressed_chrome = hit;
                }
            });
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (x, y) = xy(lp);
            let pressed = SUI.with(|c| c.borrow_mut().as_mut().and_then(|u| u.pressed_chrome.take()));
            let hit = SUI.with(|c| c.borrow().as_ref().and_then(|u| hit_at(&u.chrome_hits, x, y)));
            if let Some(hit) = hit.filter(|h| Some(*h) == pressed) {
                let _ = SetFocus(Some(hwnd));
                SUI.with(|c| {
                    if let Some(u) = c.borrow_mut().as_mut() {
                        u.keyboard_focus = None;
                    }
                });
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
            commit_all_edits_before_close();
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            let _ = KillTimer(Some(hwnd), TOAST_TIMER);
            let _ = KillTimer(Some(hwnd), ANIM_TIMER);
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
            Hit::Tab(_) => u.hwnd,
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
    let Some(target) = target else { return };
    invalidate_content();
    let _ = SetFocus(Some(target));
    if matches!(hit, Hit::Edit(_)) {
        send(target, EM_SETSEL, 0, -1);
    }
}

pub fn pretranslate(msg: &MSG) -> bool {
    let Some((hwnd, content, edits, tab, current)) = SUI.with(|c| {
        c.borrow()
            .as_ref()
            .map(|u| (u.hwnd, u.content, u.edits, u.tab, u.keyboard_focus))
    }) else {
        return false;
    };
    unsafe {
        if msg.message == WM_MOUSEWHEEL {
            let under = WindowFromPoint(msg.pt);
            if under == content || edits.contains(&under) {
                send(content, WM_MOUSEWHEEL, msg.wParam.0, msg.lParam.0);
                return true;
            }
            return false;
        }
        if msg.message != WM_KEYDOWN {
            return false;
        }
        let focus = GetFocus();
        let edit = edits.iter().position(|e| *e == focus);
        if focus != content && edit.is_none() && focus != hwnd {
            return false;
        }
        let vk = msg.wParam.0 as u16;
        let current = edit.map(Hit::Edit).or(current);
        if vk == VK_ESCAPE.0 {
            commit_all_edits_before_close();
            let _ = DestroyWindow(hwnd);
            return true;
        }
        if vk == VK_TAB.0 {
            let order = SUI.with(|c| {
                let state = c.borrow();
                let u = state.as_ref().unwrap();
                std::iter::once(Hit::Tab(tab))
                    .chain(u.hits.iter().map(|(_, h)| *h))
                    .collect::<Vec<_>>()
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
            let offset = if vk == VK_UP.0 || vk == VK_LEFT.0 {
                -1
            } else if vk == VK_DOWN.0 || vk == VK_RIGHT.0 {
                1
            } else {
                0
            };
            if offset != 0 {
                let i = TABS.iter().position(|(t, _, _)| *t == tab).unwrap_or(0) as i32;
                let next = TABS[(i + offset).rem_euclid(TABS.len() as i32) as usize].0;
                switch_tab(next);
                focus_item(Hit::Tab(next));
                return true;
            }
        }
        if vk == VK_RETURN.0 || (vk == VK_SPACE.0 && edit.is_none()) {
            if msg.lParam.0 & (1 << 30) != 0 {
                return true;
            }
            match current {
                Some(Hit::Edit(i)) if vk == VK_RETURN.0 => {
                    commit_edit(i, false);
                    let _ = SetFocus(Some(content));
                }
                Some(hit) => {
                    let available = SUI.with(|c| {
                        c.borrow().as_ref().is_some_and(|u| {
                            matches!(hit, Hit::Tab(_)) || u.hits.iter().any(|(_, h)| *h == hit)
                        })
                    });
                    if available {
                        run_hit(hit);
                    }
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
