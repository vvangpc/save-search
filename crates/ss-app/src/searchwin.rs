//! 搜索窗口：FlClash 浅色单色高对比紧凑命令面板（悬浮父目录白卡 + 纯黑胶囊分类轨道）。
//!
//! - 无系统标题栏圆角悬浮窗：点击外部失焦自动隐藏（弹出菜单期间保持），顶部空白区可拖动，
//!   右上角提供范围胶囊与圆形设置按钮；Win11 使用系统 DWM 圆角与投影，Win10 自动裁剪圆角。
//! - 搜索结果使用 DIBSection 双缓冲平滑虚拟列表：每个父目录为独立无描边纯白圆角卡片，
//!   长文件名首尾统一命中高亮，支持空输入 Bento 首页即时联动刷新与目录标题露头键盘导航。

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::rc::Rc;
use std::sync::Arc;

use parking_lot::{Mutex, RwLock};
use ss_core::{Catalog, Category, CategoryCounts, DriveState, Scope, ScopeStatus, SearchResult};
use ss_ui_model::{
    all_drives_label, banner, body, compact, ease_toward, highlight_segments,
    is_partial_selection, leaf_of, moved, parent_of, reselect, scope_index, scope_key,
    scroll_from_thumb, scroll_thumb, split_middle_ellipsis, status_line, Banner, Body,
    BuildProgress, DriveFailure, ListGeometry, MiddleEllipsis, RequestSeq, ScopeProblem, SelMove,
    ViewInput,
};
use windows::core::{w, PCWSTR, PWSTR};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, ClientToScreen, CreateRoundRectRgn, DeleteObject, EndPaint, GetMonitorInfoW,
    InvalidateRect, MonitorFromPoint, SetBkColor, SetBkMode, SetTextColor, SetWindowRgn,
    DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_PATH_ELLIPSIS, DT_RIGHT, DT_SINGLELINE,
    DT_VCENTER, HDC, HFONT, HGDIOBJ, MONITORINFO, MONITOR_DEFAULTTONEAREST, PAINTSTRUCT,
    TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{
    InitCommonControlsEx, DRAWITEMSTRUCT, ICC_WIN95_CLASSES, INITCOMMONCONTROLSEX, ODS_SELECTED,
    TOOLTIPS_CLASSW, TTF_SUBCLASS, TTM_ADDTOOLW, TTM_DELTOOLW, TTM_POP, TTM_SETMAXTIPWIDTH,
    TTTOOLINFOW, TTS_ALWAYSTIP, TTS_NOPREFIX, WM_MOUSELEAVE,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, SetFocus, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
    VK_C, VK_CONTROL, VK_DOWN, VK_END, VK_ESCAPE, VK_HOME, VK_NEXT, VK_PRIOR, VK_RETURN, VK_SHIFT,
    VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::meta::{self, RowMeta};
use crate::paint::{self, measure as measure_text, measure_in, text as draw_text};
use crate::search_worker::{self, Done, Job};
use crate::theme::Theme;
use crate::{icons, theme};

pub type SharedCatalog = Arc<RwLock<Option<Catalog>>>;

pub const WM_APP_INDEX_READY: u32 = WM_APP + 2;
pub const WM_APP_INDEX_PROGRESS: u32 = WM_APP + 3;
pub const WM_APP_SEARCH_DONE: u32 = WM_APP + 4;
/// USN 线程每轮轮询后发送：刷新状态栏，索引有变化时重新搜索。
pub const WM_APP_INDEX_TICK: u32 = WM_APP + 5;
pub const WM_APP_ICONS_READY: u32 = WM_APP + 6;
pub const WM_APP_META_READY: u32 = WM_APP + 7;

const EDIT_ID: u32 = 101;
const COMBO_ID: u32 = 103;
const SCOPE_ID: u32 = 104;
const SETTINGS_ID: u32 = 105;
const CAT_BASE: u32 = 300;

/// 逻辑尺寸（96 DPI，紧凑型 FlClash 单色高对比密度）。
const WIN_W: i32 = 740;
const WIN_H: i32 = 504;
const OUTER_PAD: i32 = 10;
const INPUT_CARD_H: i32 = 44;
const GAP_Y: i32 = 6;
const TRACK_H: i32 = 30;
const TOP_CHROME_H: i32 = OUTER_PAD + INPUT_CARD_H + GAP_Y + TRACK_H + GAP_Y;
const FOOT_H: i32 = 30;
const BANNER_H: i32 = 40;
const ITEM_H: i32 = 42;
const GROUP_ROW_H: i32 = 32;

const ANIM_TIMER: usize = 1;
const TOAST_TIMER: usize = 2;
const TOAST_MS: u32 = 2400;
const META_CACHE_MAX: usize = 600;

const EM_GETSEL: u32 = 0x00B0;
const EM_SETSEL: u32 = 0x00B1;
const EN_CHANGE: u32 = 0x0300;
const CB_ADDSTRING: u32 = 0x0143;
const CB_RESETCONTENT: u32 = 0x014B;
const CB_GETCURSEL: u32 = 0x0147;
const CB_SETCURSEL: u32 = 0x014E;
const CB_GETCOUNT: u32 = 0x0146;
const CB_GETLBTEXT: u32 = 0x0148;
const CB_GETLBTEXTLEN: u32 = 0x0149;

// (分类, 标签, 保存到设置里的键)。顺序对应 Alt+1…8。
const CATS: [(Category, &str, &str); 8] = [
    (Category::All, "全部", ""),
    (Category::Folder, "文件夹", "folder"),
    (Category::Document, "文档", "document"),
    (Category::Image, "图片", "image"),
    (Category::Media, "音视频", "media"),
    (Category::Archive, "压缩包", "archive"),
    (Category::App, "程序", "app"),
    (Category::Other, "其他", "other"),
];

mod st {
    pub const WS_POPUP: u32 = 0x8000_0000;
    pub const WS_CHILD: u32 = 0x4000_0000;
    pub const WS_VISIBLE: u32 = 0x1000_0000;
    pub const WS_TABSTOP: u32 = 0x0001_0000;
    pub const WS_CLIPCHILDREN: u32 = 0x0200_0000;
    pub const ES_AUTOHSCROLL: u32 = 0x0080;
    pub const CBS_DROPDOWNLIST: u32 = 0x0003;
    pub const BS_OWNERDRAW: u32 = 0x0000_000B;
    pub const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
}

/// 可点击文字、按钮或语法芯片的动作。
#[derive(Debug, Clone, PartialEq, Eq)]
enum Act {
    SearchAllScopes,
    ClearCategory,
    RemovePreset,
    RetryFailedDrives,
    /// 打开或定位选中项，参数表示是否直接打开文件。
    Activate(bool),
    CopyPath,
    /// 点击空输入页的语法芯片，一键填入搜索框。
    FillSyntax(&'static str),
}

/// 空输入页的可点击语法芯片。
const HINTS: [(&str, &str); 6] = [
    ("report 2026", "空格分词取交集"),
    ("*.pdf", "以 .pdf 结尾匹配"),
    ("ext:pdf,docx", "按多扩展名筛选"),
    ("dir:", "仅搜索文件夹"),
    ("工作\\ 报告", "路径含“工作”且名含“报告”"),
    ("jds 2026", "中文拼音首字母免切输入法"),
];

#[derive(Default)]
struct Summary {
    total_hits: usize,
    elapsed_ms: u32,
    scope_problem: Option<ScopeProblem>,
}

/// 可见行包含目录标题，选中项始终使用文件索引。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SearchLine {
    Directory(usize),
    File(usize),
}

#[derive(Default)]
struct DirectoryRows {
    lines: Vec<SearchLine>,
    file_lines: Vec<i32>,
    /// 每个父目录卡片覆盖的可见行闭区间 `(dir_line, last_file_line)`。
    groups: Vec<(i32, i32)>,
}

impl DirectoryRows {
    fn group(items: Vec<SearchResult>) -> (Vec<SearchResult>, Self) {
        let count = items.len();
        let mut by_path = HashMap::new();
        let mut groups: Vec<Vec<SearchResult>> = Vec::new();
        for file in items {
            let path = parent_of(&file.path);
            let index = if let Some(&index) = by_path.get(path) {
                index
            } else {
                let index = groups.len();
                by_path.insert(path.to_owned(), index);
                groups.push(Vec::new());
                index
            };
            groups[index].push(file);
        }
        let mut files = Vec::with_capacity(count);
        let mut rows = Self {
            lines: Vec::with_capacity(count + groups.len()),
            file_lines: Vec::with_capacity(count),
            groups: Vec::with_capacity(groups.len()),
        };
        for group in groups {
            let head_line = rows.lines.len() as i32;
            rows.lines.push(SearchLine::Directory(files.len()));
            for file in group {
                rows.file_lines.push(rows.lines.len() as i32);
                rows.lines.push(SearchLine::File(files.len()));
                files.push(file);
            }
            let last_line = rows.lines.len() as i32 - 1;
            rows.groups.push((head_line, last_line));
        }
        (files, rows)
    }

    fn line(&self, index: i32) -> Option<SearchLine> {
        let i = usize::try_from(index).ok()?;
        if self.lines.is_empty() {
            // 首页仍由 ListGeometry 处理最近和收藏的标题，返回的是文件索引。
            Some(SearchLine::File(i))
        } else {
            self.lines.get(i).copied()
        }
    }

    fn file_line(&self, file: i32) -> i32 {
        self.file_lines.get(file as usize).copied().unwrap_or(file)
    }

    /// 键盘滚动定位锚点：若文件是所属父目录组的首项，向上滚动时把目录标题行一并带入视口。
    fn visible_anchor_lines(&self, file: i32) -> (i32, i32) {
        let line = self.file_line(file);
        if line > 0 && matches!(self.line(line - 1), Some(SearchLine::Directory(_))) {
            (line - 1, line)
        } else {
            (line, line)
        }
    }

    fn group_item_count(&self, dir_line: i32) -> usize {
        self.groups
            .iter()
            .find(|&&(head, _)| head == dir_line)
            .map_or(0, |&(head, last)| (last - head).max(0) as usize)
    }
}

/// 正在建立索引的盘。索引线程写入，界面线程读取。
static BUILDING: Mutex<Vec<BuildProgress>> = Mutex::new(Vec::new());
static LAST_PROGRESS_POST: Mutex<Option<std::time::Instant>> = Mutex::new(None);

/// 记录索引线程报告的状态，返回是否值得通知界面。进度事件很多，所以限制频率。
pub fn record_index_state(letter: char, state: DriveState) -> bool {
    let mut building = BUILDING.lock();
    let is_progress = if let DriveState::Building { done, estimated } = state {
        match building.iter_mut().find(|p| p.letter == letter) {
            Some(p) => {
                p.done = done;
                p.estimated = estimated;
            }
            None => building.push(BuildProgress {
                letter,
                done,
                estimated,
            }),
        }
        true
    } else {
        building.retain(|p| p.letter != letter);
        false
    };
    drop(building);
    let mut last = LAST_PROGRESS_POST.lock();
    if is_progress && last.is_some_and(|t| t.elapsed().as_millis() < 200) {
        return false;
    }
    *last = Some(std::time::Instant::now());
    true
}

struct Ui {
    search_hwnd: HWND,
    edit: HWND,
    list: HWND,
    combo: HWND,
    banner_wnd: HWND,
    foot_wnd: HWND,
    cats: Vec<HWND>,
    heads: [i32; 2],
    scope_btn: HWND,
    settings_btn: HWND,
    tab_widths: Vec<i32>,
    drag_grab: Option<i32>,
    foot_hits: Vec<(RECT, Act)>,
    font_query: HFONT,
    font_name: HFONT,
    font_ui: HFONT,
    font_path: HFONT,
    font_mono: HFONT,
    font_title: HFONT,
    font_icon: HFONT,
    font_chevron: HFONT,
    counts: CategoryCounts,
    /// O(1) 哈希表缓存可见行元数据。
    metas: HashMap<String, Rc<RowMeta>>,
    toast: Option<String>,
    seq: RequestSeq,
    shown_generation: u64,
    reset_position_pending: bool,
    extra_h: i32,
    query_text: String,
    summary: Summary,
    /// 至少有一个盘已就绪（或全部初始化流程已结束）即可开放搜索。
    index_ready: bool,
    wanted_scope: String,
    failed: Vec<DriveFailure>,
    total_files: usize,
    view_body: Body,
    view_banner: Option<Banner>,
    status: String,
    list_hits: Vec<(RECT, Act)>,
    banner_hits: Vec<(RECT, Act)>,
    results: Rc<Vec<SearchResult>>,
    directory_rows: Rc<DirectoryRows>,
    path_tip: HWND,
    tip_frame: Option<(i32, i32, i32, bool)>,
    tip_texts: Vec<Vec<u16>>,
    drives: Vec<char>,
    presets: Vec<String>,
    category: Category,
    catalog: SharedCatalog,
    item_h: i32,
    dpi: i32,
    combo_w: i32,
    animate: bool,
    rounded_by_system: bool,
    /// 弹出系统右键菜单或范围下拉菜单期间屏蔽失焦自动隐藏。
    in_menu: bool,
    scroll_y: f32,
    target_y: f32,
    sel: i32,
    hover: i32,
    animating: bool,
}

thread_local! {
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
}

/// 搜索窗当前是否可见（供后台 USN 轮询判断是否需要唤醒 UI 线程）。
pub fn is_visible() -> bool {
    let raw = crate::SEARCH_HWND.load(std::sync::atomic::Ordering::Relaxed);
    if raw == 0 {
        return false;
    }
    unsafe { IsWindowVisible(HWND(raw as *mut c_void)) }.as_bool()
}

fn send(hwnd: HWND, msg: u32, w: usize, l: isize) -> isize {
    unsafe { SendMessageW(hwnd, msg, Some(WPARAM(w)), Some(LPARAM(l))).0 }
}

fn add_combo(combo: HWND, text: &str) {
    let w = crate::wide(text);
    send(combo, CB_ADDSTRING, 0, w.as_ptr() as isize);
}

fn set_font(hwnd: HWND, f: HFONT) {
    send(hwnd, WM_SETFONT, f.0 as usize, 1);
}

struct Fonts {
    query: HFONT,
    name: HFONT,
    ui: HFONT,
    path: HFONT,
    mono: HFONT,
    title: HFONT,
    icon: HFONT,
    chevron: HFONT,
}

unsafe fn make_fonts(dpi: i32) -> Fonts {
    let sc = |v: i32| v * dpi / 96;
    Fonts {
        query: paint::ui_font(sc(15), 500),
        name: paint::ui_font(sc(13), 600),
        ui: paint::ui_font(sc(12), 500),
        path: paint::ui_font(sc(11), 400),
        mono: paint::mono_font(sc(11), 400),
        title: paint::ui_font(sc(15), 600),
        icon: paint::icon_font(sc(14), 400),
        chevron: paint::icon_font(sc(9), 400),
    }
}

fn handles() -> Option<(HWND, HWND, HWND)> {
    UI.with(|c| c.borrow().as_ref().map(|ui| (ui.search_hwnd, ui.edit, ui.list)))
}

fn sc_dpi(v: i32) -> i32 {
    let dpi = UI.with(|c| c.borrow().as_ref().map(|u| u.dpi).unwrap_or(96));
    v * dpi / 96
}

fn update_combo_width() {
    let (search, combo, font) =
        match UI.with(|c| c.borrow().as_ref().map(|u| (u.search_hwnd, u.combo, u.font_ui))) {
            Some(t) => t,
            None => return,
        };
    let text = combo_text(combo, send(combo, CB_GETCURSEL, 0, 0));
    let tw = measure_text(font, &text);
    let mut client = RECT::default();
    let _ = unsafe { GetClientRect(search, &mut client) };
    let cw_total = client.right - client.left;
    let min_w = sc_dpi(84);
    let max_w = (cw_total / 3).max(min_w);
    let w = (tw + sc_dpi(34)).clamp(min_w, max_w);
    UI.with(|c| {
        if let Some(u) = c.borrow_mut().as_mut() {
            u.combo_w = w;
        }
    });
    unsafe {
        layout(search);
    }
}

pub fn init(catalog: SharedCatalog) -> windows::core::Result<HWND> {
    unsafe {
        let hinstance = HINSTANCE(GetModuleHandleW(None)?.0);
        let class = w!("SaveSearchSearchWnd");
        let wc = WNDCLASSW {
            style: CS_DROPSHADOW,
            lpfnWndProc: Some(wndproc),
            hInstance: hinstance,
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hIcon: crate::load_app_icon(0, 0).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);

        let strip_class = w!("SaveSearchStrip");
        let wcs = WNDCLASSW {
            lpfnWndProc: Some(strip_proc),
            hInstance: hinstance,
            lpszClassName: strip_class,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        };
        RegisterClassW(&wcs);

        let list_class = w!("SaveSearchResults");
        let wcl = WNDCLASSW {
            style: CS_DBLCLKS,
            lpfnWndProc: Some(results_proc),
            hInstance: hinstance,
            lpszClassName: list_class,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        };
        RegisterClassW(&wcl);

        // 无系统标题栏圆角悬浮命令面板
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(st::WS_EX_TOOLWINDOW),
            class,
            w!("SaveSearch"),
            WINDOW_STYLE(st::WS_POPUP | st::WS_CLIPCHILDREN),
            0,
            0,
            WIN_W,
            WIN_H,
            None,
            None,
            Some(hinstance),
            None,
        )?;

        let raw_dpi = GetDpiForWindow(hwnd).max(96) as i32;
        let dpi = theme::scaled_dpi(raw_dpi, ss_config::load_settings().ui_density);
        let sc = |v: i32| v * dpi / 96;
        let _ = MoveWindow(hwnd, 0, 0, sc(WIN_W), sc(WIN_H), false);

        let edit = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("EDIT"),
            PCWSTR::null(),
            WINDOW_STYLE(st::WS_CHILD | st::WS_VISIBLE | st::WS_TABSTOP | st::ES_AUTOHSCROLL),
            0,
            0,
            10,
            10,
            Some(hwnd),
            Some(HMENU(EDIT_ID as usize as *mut c_void)),
            Some(hinstance),
            None,
        )?;
        let combo = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("COMBOBOX"),
            PCWSTR::null(),
            WINDOW_STYLE(st::WS_CHILD | st::CBS_DROPDOWNLIST),
            0,
            0,
            10,
            260,
            Some(hwnd),
            Some(HMENU(COMBO_ID as usize as *mut c_void)),
            Some(hinstance),
            None,
        )?;
        let scope_btn = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("BUTTON"),
            PCWSTR::null(),
            WINDOW_STYLE(st::WS_CHILD | st::WS_VISIBLE | st::BS_OWNERDRAW),
            0,
            0,
            10,
            10,
            Some(hwnd),
            Some(HMENU(SCOPE_ID as usize as *mut c_void)),
            Some(hinstance),
            None,
        )?;
        let settings_btn = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("BUTTON"),
            PCWSTR::null(),
            WINDOW_STYLE(st::WS_CHILD | st::WS_VISIBLE | st::BS_OWNERDRAW),
            0,
            0,
            10,
            10,
            Some(hwnd),
            Some(HMENU(SETTINGS_ID as usize as *mut c_void)),
            Some(hinstance),
            None,
        )?;
        let list = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            list_class,
            PCWSTR::null(),
            WINDOW_STYLE(st::WS_CHILD | st::WS_VISIBLE),
            0,
            0,
            10,
            10,
            Some(hwnd),
            None,
            Some(hinstance),
            None,
        )?;
        let _ = InitCommonControlsEx(&INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_WIN95_CLASSES,
        });
        let path_tip = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_NOACTIVATE, TOOLTIPS_CLASSW, PCWSTR::null(),
            WINDOW_STYLE(st::WS_POPUP | TTS_ALWAYSTIP | TTS_NOPREFIX),
            0, 0, 0, 0, Some(list), None, Some(hinstance), None,
        )?;
        let banner_wnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            strip_class,
            PCWSTR::null(),
            WINDOW_STYLE(st::WS_CHILD),
            0,
            0,
            10,
            10,
            Some(hwnd),
            None,
            Some(hinstance),
            None,
        )?;
        let foot_wnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            strip_class,
            PCWSTR::null(),
            WINDOW_STYLE(st::WS_CHILD | st::WS_VISIBLE),
            0,
            0,
            10,
            10,
            Some(hwnd),
            None,
            Some(hinstance),
            None,
        )?;

        let mut cats = Vec::new();
        for (i, (_, label, _)) in CATS.iter().enumerate() {
            let wl = crate::wide(label);
            let b = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("BUTTON"),
                PCWSTR(wl.as_ptr()),
                WINDOW_STYLE(st::WS_CHILD | st::WS_VISIBLE | st::BS_OWNERDRAW),
                0,
                0,
                10,
                10,
                Some(hwnd),
                Some(HMENU((CAT_BASE + i as u32) as usize as *mut c_void)),
                Some(hinstance),
                None,
            )?;
            cats.push(b);
        }

        let fonts = make_fonts(dpi);
        set_font(edit, fonts.query);
        for b in &cats {
            set_font(*b, fonts.ui);
        }

        add_combo(combo, "全部盘");
        send(combo, CB_SETCURSEL, 0, 0);

        let rounded_by_system = theme::round_corners(hwnd);

        UI.with(|c| {
            *c.borrow_mut() = Some(Ui {
                search_hwnd: hwnd,
                edit,
                list,
                combo,
                banner_wnd,
                foot_wnd,
                cats,
                heads: [-1, -1],
                scope_btn,
                settings_btn,
                tab_widths: Vec::new(),
                drag_grab: None,
                foot_hits: Vec::new(),
                font_query: fonts.query,
                font_name: fonts.name,
                font_ui: fonts.ui,
                font_path: fonts.path,
                font_mono: fonts.mono,
                font_title: fonts.title,
                font_icon: fonts.icon,
                font_chevron: fonts.chevron,
                counts: CategoryCounts::default(),
                metas: HashMap::with_capacity(64),
                toast: None,
                seq: RequestSeq::default(),
                shown_generation: 0,
                reset_position_pending: false,
                extra_h: 0,
                query_text: String::new(),
                summary: Summary::default(),
                index_ready: false,
                wanted_scope: ss_config::load_settings().last_scope,
                failed: Vec::new(),
                total_files: 0,
                view_body: Body::Home,
                view_banner: None,
                status: String::new(),
                list_hits: Vec::new(),
                banner_hits: Vec::new(),
                results: Rc::new(Vec::new()),
                directory_rows: Rc::new(DirectoryRows::default()),
                path_tip,
                tip_texts: Vec::new(),
                tip_frame: None,
                drives: Vec::new(),
                presets: Vec::new(),
                category: {
                    let key = ss_config::load_settings().last_category;
                    CATS.iter().find(|c| c.2 == key).map_or(Category::All, |c| c.0)
                },
                catalog: catalog.clone(),
                item_h: sc(ITEM_H),
                dpi,
                combo_w: sc(88),
                animate: animations_enabled(),
                rounded_by_system,
                in_menu: false,
                scroll_y: 0.0,
                target_y: 0.0,
                sel: -1,
                hover: -1,
                animating: false,
            });
        });

        search_worker::start(catalog, hwnd.0 as isize);
        layout(hwnd);
        let last = ss_config::last_query();
        if !last.is_empty() {
            set_text(edit, &last);
        }
        do_search();
        Ok(hwnd)
    }
}

unsafe fn layout(hwnd: HWND) {
    let mut rc = RECT::default();
    if GetClientRect(hwnd, &mut rc).is_err() {
        return;
    }
    let w = rc.right - rc.left;
    let h = rc.bottom - rc.top;
    let Some((edit, scope_btn, settings_btn, list, banner_wnd, foot_wnd, has_banner, cw, by_sys)) =
        UI.with(|c| {
            c.borrow().as_ref().map(|u| {
                (
                    u.edit,
                    u.scope_btn,
                    u.settings_btn,
                    u.list,
                    u.banner_wnd,
                    u.foot_wnd,
                    u.view_banner.is_some(),
                    u.combo_w,
                    u.rounded_by_system,
                )
            })
        })
    else {
        return;
    };

    // Win10 下留出 1px 边框安全区，避免子控件覆盖自绘圆角描边
    let edge = if by_sys { 0 } else { 1 };
    let pad = sc_dpi(OUTER_PAD);
    let input_card_h = sc_dpi(INPUT_CARD_H);
    let gap_y = sc_dpi(GAP_Y);
    let track_h = sc_dpi(TRACK_H);
    let foot_h = sc_dpi(FOOT_H);
    let banner_h = sc_dpi(BANNER_H);

    // 顶部独立纯白输入大卡内部布局
    let card_left = edge + pad;
    let card_top = edge + pad;
    let card_right = w - edge - pad;
    let btn_s = sc_dpi(28);
    let set_x = card_right - sc_dpi(8) - btn_s;
    let set_y = card_top + (input_card_h - btn_s) / 2;
    let _ = MoveWindow(settings_btn, set_x, set_y, btn_s, btn_s, true);

    let scope_h = sc_dpi(28);
    let scope_x = set_x - sc_dpi(6) - cw;
    let scope_y = card_top + (input_card_h - scope_h) / 2;
    let _ = MoveWindow(scope_btn, scope_x, scope_y, cw, scope_h, true);

    let edit_h = sc_dpi(22);
    let edit_x = card_left + sc_dpi(34);
    let edit_w = (scope_x - edit_x - sc_dpi(8)).max(sc_dpi(80));
    let _ = MoveWindow(edit, edit_x, card_top + (input_card_h - edit_h) / 2, edit_w, edit_h, true);

    // 分类分段胶囊轨道内部布局
    let track_top = card_top + input_card_h + gap_y;
    let tab_inset = sc_dpi(2);
    let tab_h = track_h - tab_inset * 2;
    let tab_y = track_top + tab_inset;
    layout_tabs(
        (card_right - card_left - tab_inset * 2).max(sc_dpi(120)),
        card_left + tab_inset,
        tab_y,
        tab_h,
        true,
    );

    let mut list_y = edge + sc_dpi(TOP_CHROME_H);
    let inner_w = (w - edge * 2).max(10);
    if has_banner {
        let _ = MoveWindow(banner_wnd, edge, list_y, inner_w, banner_h, true);
        let _ = ShowWindow(banner_wnd, SW_SHOWNA);
        list_y += banner_h + sc_dpi(4);
    } else {
        let _ = ShowWindow(banner_wnd, SW_HIDE);
    }
    let list_h = (h - edge - list_y - foot_h).max(sc_dpi(40));
    let _ = MoveWindow(list, edge, list_y, inner_w, list_h, true);
    let _ = MoveWindow(foot_wnd, edge, h - edge - foot_h, inner_w, foot_h, true);

    if !by_sys {
        let d = sc_dpi(18);
        let rgn = CreateRoundRectRgn(0, 0, w + 1, h + 1, d, d);
        SetWindowRgn(hwnd, Some(rgn), true);
    }
}

unsafe fn layout_tabs(avail: i32, left: i32, y: i32, h: i32, force: bool) {
    let Some(cats) = UI.with(|c| c.borrow().as_ref().map(|u| u.cats.clone())) else {
        return;
    };
    let gap = sc_dpi(4);
    let mut widths: Vec<i32> = CATS.iter().map(|c| tab_width(c.0, c.1)).collect();
    let total: i32 = widths.iter().sum::<i32>() + gap * (widths.len() as i32 - 1);
    if total > avail {
        let each = ((avail - gap * (widths.len() as i32 - 1)) / widths.len() as i32).max(sc_dpi(34));
        widths.iter_mut().for_each(|w| *w = each);
    }
    let same = UI.with(|c| c.borrow().as_ref().is_some_and(|u| u.tab_widths == widths));
    if same && !force {
        return;
    }
    let mut x = left;
    for (b, w) in cats.iter().zip(&widths) {
        let _ = MoveWindow(*b, x, y, *w, h, true);
        x += w + gap;
    }
    UI.with(|c| {
        if let Some(u) = c.borrow_mut().as_mut() {
            u.tab_widths = widths;
        }
    });
}

fn animations_enabled() -> bool {
    let mut on = windows::core::BOOL(1);
    let _ = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some(&mut on as *mut _ as *mut c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    on.as_bool()
}

fn home_extra_h(dpi: i32) -> i32 {
    let sc = |v: i32| v * dpi / 96;
    let hint_rows = HINTS.len().div_ceil(2) as i32;
    sc(34) + sc(30) * hint_rows + sc(16)
}

unsafe fn apply_effective_dpi(dpi: i32) -> bool {
    let same = UI.with(|c| c.borrow().as_ref().is_some_and(|u| u.dpi == dpi));
    if same {
        return false;
    }
    let fonts = make_fonts(dpi);
    let Some((old, edit, cats)) = UI.with(|c| {
        c.borrow_mut().as_mut().map(|u| {
            let old = [
                u.font_query,
                u.font_name,
                u.font_ui,
                u.font_path,
                u.font_mono,
                u.font_title,
                u.font_icon,
                u.font_chevron,
            ];
            let old_dpi = u.dpi.max(1);
            u.font_query = fonts.query;
            u.font_name = fonts.name;
            u.font_ui = fonts.ui;
            u.font_path = fonts.path;
            u.font_mono = fonts.mono;
            u.font_title = fonts.title;
            u.font_icon = fonts.icon;
            u.font_chevron = fonts.chevron;
            u.item_h = if u.query_text.is_empty() { ITEM_H } else { GROUP_ROW_H } * dpi / 96;
            u.extra_h = if u.query_text.is_empty() { home_extra_h(dpi) } else { 0 };
            u.combo_w = (u.combo_w * dpi + old_dpi / 2) / old_dpi;
            u.scroll_y = u.scroll_y * dpi as f32 / old_dpi as f32;
            u.target_y = u.scroll_y;
            u.tip_frame = None;
            u.tab_widths.clear();
            u.dpi = dpi;
            (old, u.edit, u.cats.clone())
        })
    }) else {
        return false;
    };
    set_font(edit, fonts.query);
    for b in &cats {
        set_font(*b, fonts.ui);
    }
    for f in old {
        let _ = DeleteObject(HGDIOBJ(f.0));
    }
    true
}

/// 切换界面风格（常规 / 紧凑）时实时同步搜索窗字号、行高与窗口尺寸。
pub fn apply_density(density: ss_config::UiDensity) {
    let Some((hwnd, _, _)) = handles() else {
        return;
    };
    unsafe {
        let raw_dpi = GetDpiForWindow(hwnd).max(96) as i32;
        let new_dpi = theme::scaled_dpi(raw_dpi, density);
        let old_dpi = UI.with(|c| c.borrow().as_ref().map_or(new_dpi, |u| u.dpi)).max(1);
        if !apply_effective_dpi(new_dpi) {
            return;
        }
        if IsWindowVisible(hwnd).as_bool() {
            center(hwnd);
        } else {
            let mut r = RECT::default();
            if GetWindowRect(hwnd, &mut r).is_ok() {
                let nw = ((r.right - r.left) * new_dpi + old_dpi / 2) / old_dpi;
                let nh = ((r.bottom - r.top) * new_dpi + old_dpi / 2) / old_dpi;
                let _ = MoveWindow(hwnd, r.left, r.top, nw, nh, false);
            }
            update_combo_width();
        }
        let _ = InvalidateRect(Some(hwnd), None, true);
    }
}

unsafe fn on_dpi_changed(hwnd: HWND, wp: WPARAM, lp: LPARAM) {
    let raw_dpi = ((wp.0 & 0xFFFF) as i32).max(96);
    let dpi = theme::scaled_dpi(raw_dpi, ss_config::load_settings().ui_density);
    apply_effective_dpi(dpi);
    let r = &*(lp.0 as *const RECT);
    let _ = MoveWindow(hwnd, r.left, r.top, r.right - r.left, r.bottom - r.top, true);
    update_combo_width();
    let _ = InvalidateRect(Some(hwnd), None, true);
}

unsafe fn center(hwnd: HWND) {
    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
    let (mut dpi_x, mut dpi_y) = (96u32, 96u32);
    let _ = GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y);
    let raw_dpi = (dpi_x as i32).max(96);
    let dpi = theme::scaled_dpi(raw_dpi, ss_config::load_settings().ui_density);
    apply_effective_dpi(dpi);
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if GetMonitorInfoW(hmon, &mut mi).as_bool() {
        let wr = mi.rcWork;
        let w = (WIN_W * dpi / 96).min((wr.right - wr.left - 16 * dpi / 96).max(1));
        let h = (WIN_H * dpi / 96).min((wr.bottom - wr.top - 24 * dpi / 96).max(1));
        let x = wr.left + (wr.right - wr.left - w) / 2;
        let y = (wr.top + (wr.bottom - wr.top - h) / 4).max(wr.top);
        let _ = MoveWindow(hwnd, x, y, w, h, true);
    } else {
        let w = WIN_W * dpi / 96;
        let h = WIN_H * dpi / 96;
        let sw = GetSystemMetrics(SM_CXSCREEN);
        let sh = GetSystemMetrics(SM_CYSCREEN);
        let _ = MoveWindow(hwnd, (sw - w) / 2, (sh - h) / 4, w, h, true);
    }
    update_combo_width();
}

fn get_text(edit: HWND) -> String {
    let len = send(edit, WM_GETTEXTLENGTH, 0, 0) as usize;
    if len == 0 {
        return String::new();
    }
    let mut buf = vec![0u16; len + 1];
    let n = send(edit, WM_GETTEXT, buf.len(), buf.as_mut_ptr() as isize) as usize;
    String::from_utf16_lossy(&buf[..n.min(buf.len())])
}

fn set_text(hwnd: HWND, s: &str) {
    let w = crate::wide(s);
    unsafe {
        let _ = SetWindowTextW(hwnd, PCWSTR(w.as_ptr()));
    }
}

/// 重建搜索范围下拉框：全部盘 + 已就绪各盘 + 预设文件夹。
/// 支持「已就绪盘先可搜」：只要已有至少一块就绪盘（或无待建盘）即开放搜索。
pub fn refresh_scopes() {
    let (combo, cat_arc) =
        match UI.with(|c| c.borrow().as_ref().map(|u| (u.combo, u.catalog.clone()))) {
            Some(t) => t,
            None => return,
        };
    let (letters, failed, total_files, has_pending) = {
        let g = cat_arc.read();
        match g.as_ref() {
            Some(cat) => {
                let failed: Vec<DriveFailure> = cat
                    .drive_statuses()
                    .into_iter()
                    .filter_map(|s| match s.state {
                        DriveState::Failed { reason } => Some(DriveFailure {
                            letter: s.letter,
                            reason,
                        }),
                        _ => None,
                    })
                    .collect();
                (
                    cat.drive_letters(),
                    failed,
                    cat.total_nodes(),
                    cat.has_pending_drives(),
                )
            }
            None => return,
        }
    };
    let ready_now = !letters.is_empty() || !has_pending;
    let settings = ss_config::load_settings();
    let old = selected_scope(combo);
    let previous = scope_key(old.0, old.1.as_deref());
    let presets = settings.preset_folders;
    send(combo, CB_RESETCONTENT, 0, 0);
    add_combo(combo, "全部盘");
    for d in &letters {
        add_combo(combo, &format!("{d}:"));
    }
    for f in &presets {
        add_combo(combo, &format!("文件夹 {f}"));
    }
    let (idx, keep_position) = UI.with(|c| {
        let mut ui = c.borrow_mut();
        let ui = ui.as_mut().expect("search window initialized");
        refresh_scope_choice(&mut ui.wanted_scope, &previous, &letters, &presets, has_pending)
    });
    send(combo, CB_SETCURSEL, idx, 0);
    UI.with(|c| {
        if let Some(ui) = c.borrow_mut().as_mut() {
            ui.drives = letters;
            ui.presets = presets;
            ui.index_ready = ready_now;
            ui.failed = failed;
            ui.total_files = total_files;
        }
    });
    update_combo_width();
    start_search(keep_position);
}

fn refresh_scope_choice(
    wanted: &mut String,
    previous: &str,
    drives: &[char],
    presets: &[String],
    pending: bool,
) -> (usize, bool) {
    let index = scope_index(wanted, drives, presets);
    if index == 0 && !pending {
        wanted.clear();
    }
    let visible = if index == 0 { "" } else { wanted.as_str() };
    (index, visible == previous)
}

fn choose_scope(combo: HWND, index: usize) {
    send(combo, CB_SETCURSEL, index, 0);
    let (drive, folder) = selected_scope(combo);
    UI.with(|c| {
        if let Some(ui) = c.borrow_mut().as_mut() {
            ui.wanted_scope = scope_key(drive, folder.as_deref());
        }
    });
    update_combo_width();
    do_search();
}

fn selected_scope(combo: HWND) -> (Option<char>, Option<String>) {
    let sel = send(combo, CB_GETCURSEL, 0, 0);
    if sel <= 0 {
        return (None, None);
    }
    UI.with(|c| {
        let b = c.borrow();
        let Some(ui) = b.as_ref() else {
            return (None, None);
        };
        let i = sel as usize;
        if i <= ui.drives.len() {
            (ui.drives.get(i - 1).copied(), None)
        } else {
            let pi = i - 1 - ui.drives.len();
            (None, ui.presets.get(pi).cloned())
        }
    })
}

/// 空输入页的行：先最近位置后收藏，统一裁剪末尾反斜杠去重。
fn home_rows() -> (Vec<SearchResult>, [i32; 2]) {
    let to_row = |path: String| SearchResult {
        name: leaf_of(&path).to_string(),
        is_dir: true,
        match_ranges: Vec::new(),
        path,
    };
    let favorites = ss_config::favorites();
    let mut rows: Vec<SearchResult> = ss_config::recent()
        .into_iter()
        .filter(|p| {
            let pn = p.trim_end_matches('\\');
            !favorites
                .iter()
                .any(|f| f.trim_end_matches('\\').eq_ignore_ascii_case(pn))
        })
        .map(to_row)
        .collect();
    let recent = rows.len() as i32;
    let has_favorites = !favorites.is_empty();
    rows.extend(favorites.into_iter().map(to_row));
    let heads = [
        if recent > 0 { 0 } else { -1 },
        if has_favorites { recent } else { -1 },
    ];
    (rows, heads)
}

fn to_scope(drive: Option<char>, folder: Option<String>) -> Scope {
    match (folder, drive) {
        (Some(f), _) => Scope::Folder(f),
        (None, Some(d)) => Scope::Drive(d),
        (None, None) => Scope::All,
    }
}

fn do_search() {
    start_search(false);
}

fn start_search(keep_position: bool) {
    let Some((edit, combo, category, ready)) = UI.with(|c| {
        c.borrow()
            .as_ref()
            .map(|u| (u.edit, u.combo, u.category, u.index_ready))
    }) else {
        return;
    };
    let query = get_text(edit);
    let q = query.trim().to_string();
    let (seq, keep_position) = UI.with(|c| {
        let mut state = c.borrow_mut();
        let ui = state.as_mut().expect("search window initialized");
        // 逐盘通知可能替换还在排队的手动查询，沿用那次查询的重置意图。
        ui.reset_position_pending |= !keep_position;
        (ui.seq.begin(), !ui.reset_position_pending)
    });
    if q.is_empty() || !ready {
        search_worker::submit(None);
        let (rows, heads) = if q.is_empty() {
            home_rows()
        } else {
            (Vec::new(), [-1, -1])
        };
        show_results(q, rows, heads, Summary::default(), keep_position);
        return;
    }
    let (drive, folder) = selected_scope(combo);
    let settings = ss_config::load_settings();
    search_worker::submit(Some(Job {
        seq,
        query: q,
        scope: to_scope(drive, folder),
        category,
        limit: settings.result_limit,
        exclude_dirs: settings.exclude_dirs,
        hide_system: settings.hide_system,
        keep_position,
    }));
}

fn on_search_done(done: Done) {
    let current = UI.with(|c| c.borrow().as_ref().is_some_and(|u| u.seq.is_current(done.seq)));
    if !current {
        return;
    }
    let resp = done.response;
    let summary = Summary {
        total_hits: resp.total_hits,
        elapsed_ms: resp.elapsed_ms,
        scope_problem: match resp.scope_status {
            ScopeStatus::Ok => None,
            ScopeStatus::FolderMissing => Some(ScopeProblem::FolderMissing),
            ScopeStatus::DriveNotIndexed => Some(ScopeProblem::DriveNotIndexed),
        },
    };
    UI.with(|c| {
        if let Some(u) = c.borrow_mut().as_mut() {
            if u.shown_generation != resp.generation {
                u.metas.clear();
            }
            u.shown_generation = resp.generation;
            u.counts = resp.category_counts;
        }
    });
    show_results(done.query, resp.items, [-1, -1], summary, done.keep_position);
}

/// 外部修改收藏或最近位置后，若搜索窗当前处于空输入首页则立即刷新（修复首页陈旧 BUG）。
pub fn refresh_home_if_empty() {
    let empty_now = UI.with(|c| {
        c.borrow()
            .as_ref()
            .is_some_and(|u| get_text(u.edit).trim().is_empty())
    });
    if !empty_now {
        return;
    }
    let (rows, heads) = home_rows();
    let unchanged = UI.with(|c| {
        c.borrow().as_ref().is_some_and(|u| {
            u.query_text.is_empty()
                && u.heads == heads
                && u.results.len() == rows.len()
                && u.results
                    .iter()
                    .zip(&rows)
                    .all(|(a, b)| a.path == b.path)
        })
    });
    if !unchanged {
        show_results(String::new(), rows, heads, Summary::default(), true);
    }
}

fn refresh_if_stale() {
    let Some((search, catalog, shown, query_empty, ready)) = UI.with(|c| {
        c.borrow().as_ref().map(|u| {
            (
                u.search_hwnd,
                u.catalog.clone(),
                u.shown_generation,
                u.query_text.is_empty(),
                u.index_ready,
            )
        })
    }) else {
        return;
    };
    if !unsafe { IsWindowVisible(search) }.as_bool() {
        return;
    }
    if query_empty {
        refresh_home_if_empty();
    } else if ready {
        let generation = catalog
            .try_read()
            .and_then(|g| g.as_ref().map(|cat| cat.generation()));
        if generation.is_some_and(|g| g != shown) {
            start_search(true);
        }
    }
    refresh_view();
}

fn show_results(
    query: String,
    items: Vec<SearchResult>,
    heads: [i32; 2],
    summary: Summary,
    keep_position: bool,
) {
    let Some(list) = UI.with(|c| c.borrow().as_ref().map(|u| u.list)) else {
        return;
    };
    // 2 列可点击语法芯片卡片的高度（紧凑 Bento 白卡）
    let dpi = UI.with(|c| c.borrow().as_ref().map_or(96, |u| u.dpi));
    let extra_h = if query.is_empty() {
        home_extra_h(dpi)
    } else {
        0
    };
    let (items, directory_rows) = if query.is_empty() {
        (items, DirectoryRows::default())
    } else {
        DirectoryRows::group(items)
    };
    UI.with(|c| {
        if let Some(ui) = c.borrow_mut().as_mut() {
            let old_path = usize::try_from(ui.sel)
                .ok()
                .and_then(|i| ui.results.get(i))
                .map(|r| r.path.clone());
            let old_sel = ui.sel;
            ui.reset_position_pending = false;
            let keep_position = keep_position && ui.query_text == query;
            ui.results = Rc::new(items);
            ui.directory_rows = Rc::new(directory_rows);
            ui.tip_frame = None;
            ui.item_h = if query.is_empty() { ITEM_H } else { GROUP_ROW_H } * ui.dpi / 96;
            ui.hover = -1;
            ui.heads = heads;
            ui.query_text = query;
            ui.summary = summary;
            ui.extra_h = extra_h;
            if keep_position {
                ui.sel = if ui.query_text.is_empty() && old_sel < 0 {
                    -1
                } else {
                    reselect(old_path.as_deref(), old_sel, ui.results.iter().map(|r| r.path.as_str()))
                };
            } else {
                ui.scroll_y = 0.0;
                ui.target_y = 0.0;
                ui.sel = if ui.results.is_empty() || ui.query_text.is_empty() {
                    -1
                } else {
                    0
                };
            }
        }
    });
    let max_scroll = geometry(list).max_scroll();
    UI.with(|c| {
        if let Some(ui) = c.borrow_mut().as_mut() {
            ui.scroll_y = ui.scroll_y.min(max_scroll);
            ui.target_y = ui.target_y.min(max_scroll);
        }
    });
    refresh_view();
    update_tab_layout();
    invalidate_tabs();
    unsafe {
        update_scrollbar(list);
    }
}

fn refresh_view() {
    let Some((search, combo, list, banner_wnd, foot_wnd)) = UI.with(|c| {
        c.borrow()
            .as_ref()
            .map(|u| (u.search_hwnd, u.combo, u.list, u.banner_wnd, u.foot_wnd))
    }) else {
        return;
    };
    let (drive, folder) = selected_scope(combo);
    let label = match (&folder, drive) {
        (Some(f), _) => f.clone(),
        (None, Some(d)) => format!("{d} 盘"),
        (None, None) => UI.with(|c| {
            c.borrow()
                .as_ref()
                .map(|u| all_drives_label(&u.drives))
                .unwrap_or_default()
        }),
    };
    let scope_is_all = folder.is_none() && drive.is_none();
    let building = BUILDING.lock().clone();
    let banner_changed = UI.with(|c| {
        let mut b = c.borrow_mut();
        let Some(ui) = b.as_mut() else {
            return false;
        };
        let input = ViewInput {
            query_empty: ui.query_text.is_empty(),
            index_ready: ui.index_ready,
            scope_problem: ui.summary.scope_problem,
            shown: ui.results.len(),
            total_hits: ui.summary.total_hits,
            scope_is_all,
            category_is_all: ui.category == Category::All,
            failed: &ui.failed,
            building: &building,
            scope_label: &label,
            elapsed_ms: ui.summary.elapsed_ms,
            total_files: ui.total_files,
            synced_secs_ago: crate::synced_secs_ago(),
        };
        let new_body = body(&input);
        let new_banner = banner(&input);
        let status = status_line(&input);
        let changed = new_banner.is_some() != ui.view_banner.is_some();
        ui.view_body = new_body;
        ui.view_banner = new_banner;
        ui.status = status;
        changed
    });
    unsafe {
        if banner_changed {
            layout(search);
        }
        let _ = InvalidateRect(Some(list), None, false);
        let _ = InvalidateRect(Some(banner_wnd), None, false);
        let _ = InvalidateRect(Some(foot_wnd), None, false);
    }
}

fn set_category(category: Category) {
    UI.with(|c| {
        if let Some(ui) = c.borrow_mut().as_mut() {
            ui.category = category;
        }
    });
    invalidate_tabs();
    do_search();
}

fn update_tab_layout() {
    if let Some((search, by_sys)) = UI.with(|c| {
        c.borrow()
            .as_ref()
            .map(|u| (u.search_hwnd, u.rounded_by_system))
    }) {
        unsafe {
            let mut rc = RECT::default();
            let _ = GetClientRect(search, &mut rc);
            let edge = if by_sys { 0 } else { 1 };
            let pad = sc_dpi(OUTER_PAD);
            let tab_inset = sc_dpi(2);
            let track_top = edge + pad + sc_dpi(INPUT_CARD_H) + sc_dpi(GAP_Y);
            let tab_h = sc_dpi(TRACK_H) - tab_inset * 2;
            layout_tabs(
                rc.right - edge * 2 - pad * 2 - tab_inset * 2,
                edge + pad + tab_inset,
                track_top + tab_inset,
                tab_h,
                false,
            );
        }
    }
}

fn invalidate_tabs() {
    if let Some(cats) = UI.with(|c| c.borrow().as_ref().map(|u| u.cats.clone())) {
        for b in cats {
            let _ = unsafe { InvalidateRect(Some(b), None, false) };
        }
    }
}

fn run_act(act: Act) {
    let Some((edit, combo, failed)) = UI.with(|c| {
        c.borrow().as_ref().map(|u| {
            (
                u.edit,
                u.combo,
                u.failed.iter().map(|f| f.letter).collect::<Vec<char>>(),
            )
        })
    }) else {
        return;
    };
    match act {
        Act::SearchAllScopes => {
            choose_scope(combo, 0);
        }
        Act::ClearCategory => set_category(Category::All),
        Act::RemovePreset => {
            if let (_, Some(folder)) = selected_scope(combo) {
                let _ = ss_config::update_settings(|s| s.preset_folders.retain(|f| f != &folder));
            }
            refresh_scopes();
        }
        Act::RetryFailedDrives => {
            crate::rebuild_drives(failed);
        }
        Act::Activate(open_directly) => activate_selected(open_directly),
        Act::CopyPath => {
            copy_selected(false);
        }
        Act::FillSyntax(snippet) => {
            set_text(edit, snippet);
            let len = snippet.encode_utf16().count();
            send(edit, EM_SETSEL, len, len as isize);
            unsafe {
                let _ = SetFocus(Some(edit));
            }
            do_search();
        }
    }
}

/// 窗口隐藏时保存搜索词、范围和分类。
/// 删空搜索框后隐藏即清除 `last_query`，下次呼出直接进入空输入页。
fn persist_last_query() {
    let Some((edit, category, scope)) = UI.with(|c| {
        c.borrow().as_ref().map(|u| (u.edit, u.category, u.wanted_scope.clone()))
    }) else {
        return;
    };
    let q = get_text(edit).trim().to_string();
    let key = CATS.iter().find(|c| c.0 == category).map_or("", |c| c.2);
    let _ = ss_config::update_settings(|s| {
        s.last_query = q;
        s.last_scope = scope;
        s.last_category = key.to_string();
    });
}

fn selected_item() -> Option<(String, String)> {
    UI.with(|c| {
        let b = c.borrow();
        let ui = b.as_ref()?;
        // 输入或范围已换，尚未返回的这轮查询不能激活上一轮留下的文件。
        if ui.reset_position_pending {
            return None;
        }
        let r = ui.results.get(usize::try_from(ui.sel).ok()?)?;
        Some((r.path.clone(), r.name.clone()))
    })
}

fn show_toast(text: String) {
    let Some(foot) = UI.with(|c| {
        c.borrow_mut().as_mut().map(|u| {
            u.toast = Some(text);
            u.foot_wnd
        })
    }) else {
        return;
    };
    unsafe {
        SetTimer(Some(foot), TOAST_TIMER, TOAST_MS, None);
        let _ = InvalidateRect(Some(foot), None, false);
    }
}

fn report_action_error(path: &str, e: ss_shell::ActionError) {
    if matches!(e, ss_shell::ActionError::NotFound(_)) {
        let list = UI.with(|c| {
            c.borrow_mut().as_mut().map(|u| {
                u.metas.insert(path.to_string(), Rc::new(RowMeta::Gone));
                u.list
            })
        });
        if let Some(list) = list {
            let _ = unsafe { InvalidateRect(Some(list), None, false) };
        }
        show_toast("这个文件已不存在".to_string());
    } else {
        show_toast(e.to_string());
    }
}

fn activate_selected(open_directly: bool) {
    let Some((search, list)) = UI.with(|c| c.borrow().as_ref().map(|u| (u.search_hwnd, u.list))) else {
        return;
    };
    let Some((path, _)) = selected_item() else {
        return;
    };
    let result = if open_directly {
        ss_shell::open_deelevated(&path)
    } else {
        ss_shell::reveal(&path)
    };
    match result {
        Ok(()) => unsafe { hide_window(search, list) },
        Err(e) => report_action_error(&path, e),
    }
}

fn copy_selected(name_only: bool) -> bool {
    let Some(search) = UI.with(|c| c.borrow().as_ref().map(|u| u.search_hwnd)) else {
        return false;
    };
    let Some((path, name)) = selected_item() else {
        return false;
    };
    let result = if name_only {
        ss_shell::copy_text(search, &name)
    } else {
        ss_shell::copy_path(search, &path)
    };
    match result {
        Ok(()) if name_only => show_toast(format!("已复制文件名：{name}")),
        Ok(()) => show_toast(format!("已复制路径：{path}")),
        Err(e) => report_action_error(&path, e),
    }
    true
}

fn set_in_menu(v: bool) {
    UI.with(|c| {
        if let Some(u) = c.borrow_mut().as_mut() {
            u.in_menu = v;
        }
    });
}

fn context_menu_at(x: i32, y: i32) {
    let Some((search, edit, list)) =
        UI.with(|c| c.borrow().as_ref().map(|u| (u.search_hwnd, u.edit, u.list)))
    else {
        return;
    };
    let Some((path, _)) = selected_item() else {
        return;
    };
    set_in_menu(true);
    let res = ss_shell::show_context_menu(search, &path, x, y);
    set_in_menu(false);
    if let Err(e) = &res {
        report_action_error(&path, e.clone());
    }
    unsafe {
        if !IsWindowVisible(search).as_bool() {
            return;
        }
        match res {
            Ok(ss_shell::MenuOutcome::InvokedWindow | ss_shell::MenuOutcome::DismissedToExternal) => {
                // 右键命令已拉起外部应用/属性对话框，或焦点已切往其他窗口：顺势收起搜索窗不抢焦点
                hide_window(search, list);
            }
            _ => {
                // Esc 收起菜单或执行复制/剪切等后台静默命令：恢复搜索窗前台与输入框焦点
                let _ = SetForegroundWindow(search);
                if GetForegroundWindow() == search {
                    let _ = SetFocus(Some(edit));
                } else {
                    // 防御性兜底：若系统拒绝恢复前台，绝不留无焦点僵尸窗在桌面
                    hide_window(search, list);
                }
            }
        }
    }
}

fn key_down(vk: u16) -> bool {
    unsafe { GetKeyState(vk as i32) < 0 }
}

fn absorb_meta() {
    let results = meta::take_results();
    let list = UI.with(|c| {
        c.borrow_mut().as_mut().map(|u| {
            if u.metas.len() > META_CACHE_MAX {
                u.metas.clear();
            }
            for (path, m) in results {
                u.metas.insert(path, Rc::new(m));
            }
            u.tip_frame = None;
            u.list
        })
    });
    if let Some(list) = list {
        let _ = unsafe { InvalidateRect(Some(list), None, false) };
    }
}

unsafe fn hide_window(search: HWND, list: HWND) {
    if !IsWindowVisible(search).as_bool() {
        return;
    }
    persist_last_query();
    stop_anim(list);
    let _ = ShowWindow(search, SW_HIDE);
    paint::release();
}

pub fn toggle() {
    let (search, edit, list) =
        match UI.with(|c| c.borrow().as_ref().map(|u| (u.search_hwnd, u.edit, u.list))) {
            Some(t) => t,
            None => return,
        };
    unsafe {
        if IsWindowVisible(search).as_bool() {
            hide_window(search, list);
        } else {
            center(search);
            UI.with(|c| {
                if let Some(u) = c.borrow_mut().as_mut() {
                    u.animate = animations_enabled();
                }
            });
            let _ = ShowWindow(search, SW_SHOW);
            let _ = SetForegroundWindow(search);
            let _ = SetFocus(Some(edit));
            send(edit, EM_SETSEL, 0, -1);
            let _ = InvalidateRect(Some(search), None, true);
            refresh_if_stale();
        }
    }
}

pub fn pretranslate(msg: &MSG) -> bool {
    let Some((search, edit, list)) = handles() else {
        return false;
    };
    if msg.message == WM_MOUSEWHEEL {
        let under = unsafe { WindowFromPoint(msg.pt) };
        if under == list {
            unsafe {
                let _ = SendMessageW(list, WM_MOUSEWHEEL, Some(msg.wParam), Some(msg.lParam));
            }
            return true;
        }
        return false;
    }
    if msg.message != WM_KEYDOWN && msg.message != WM_SYSKEYDOWN {
        return false;
    }
    if msg.hwnd != edit && msg.hwnd != list {
        return false;
    }
    if msg.message == WM_SYSKEYDOWN {
        let digit = (msg.wParam.0 as u32).wrapping_sub(u32::from(b'1')) as usize;
        if let Some(cat) = CATS.get(digit) {
            set_category(cat.0);
            return true;
        }
        return false;
    }
    let vk = (msg.wParam.0 as u32) as u16;
    if vk == VK_ESCAPE.0 {
        unsafe {
            hide_window(search, list);
        }
        return true;
    }
    if vk == VK_RETURN.0 {
        activate_selected(false);
        return true;
    }
    if vk == VK_C.0 && key_down(VK_CONTROL.0) {
        let mut start = 0u32;
        let mut end = 0u32;
        send(
            edit,
            EM_GETSEL,
            &mut start as *mut u32 as usize,
            &mut end as *mut u32 as isize,
        );
        let len = send(edit, WM_GETTEXTLENGTH, 0, 0) as u32;
        if is_partial_selection(start, end, len) {
            return false;
        }
        return copy_selected(key_down(VK_SHIFT.0));
    }
    let how = if vk == VK_DOWN.0 {
        SelMove::Down
    } else if vk == VK_UP.0 {
        SelMove::Up
    } else if vk == VK_NEXT.0 {
        SelMove::PageDown
    } else if vk == VK_PRIOR.0 {
        SelMove::PageUp
    } else if vk == VK_HOME.0 {
        SelMove::Home
    } else if vk == VK_END.0 {
        SelMove::End
    } else {
        return false;
    };
    let g = geometry(list);
    let new = UI.with(|c| {
        let state = c.borrow();
        let u = state.as_ref()?;
        let rows = &u.directory_rows;
        if u.sel >= 0 && !rows.lines.is_empty() && matches!(how, SelMove::PageDown | SelMove::PageUp) {
            let from = rows.file_line(u.sel);
            let dest = moved(from, how, g.count, g.page())?;
            match rows.line(dest)? {
                SearchLine::File(i) => Some(i as i32),
                SearchLine::Directory(i) if how == SelMove::PageUp => Some((i as i32 - 1).max(0)),
                SearchLine::Directory(i) => Some(i as i32),
            }
        } else {
            moved(u.sel, how, u.results.len() as i32, g.page())
        }
    });
    let Some(new) = new else {
        return false;
    };
    set_sel(list, new);
    true
}

// ---- 分类标签 / 范围按钮 / 设置按钮 ----

fn tab_width(cat: Category, label: &str) -> i32 {
    let (font_ui, font_small, count) = UI
        .with(|c| {
            c.borrow().as_ref().map(|u| {
                let count =
                    (!u.query_text.is_empty() && u.index_ready).then(|| compact(u.counts.get(cat)));
                (u.font_ui, u.font_path, count)
            })
        })
        .unwrap_or((HFONT(std::ptr::null_mut()), HFONT(std::ptr::null_mut()), None));
    let n = count
        .as_deref()
        .map_or(0, |n| sc_dpi(4) + measure_text(font_small, n));
    measure_text(font_ui, label) + n + sc_dpi(18)
}

unsafe fn draw_cat_button(dis: &DRAWITEMSTRUCT) {
    let t = theme::current();
    let idx = (dis.CtlID - CAT_BASE) as usize;
    let cat = CATS.get(idx).map(|c| c.0).unwrap_or(Category::All);
    let label = CATS.get(idx).map(|c| c.1).unwrap_or("");
    let pressed = dis.itemState.0 & ODS_SELECTED.0 != 0;
    let null_font = HFONT(std::ptr::null_mut());
    let (active, font_ui, font_small, count) = UI
        .with(|c| {
            c.borrow().as_ref().map(|u| {
                let count =
                    (!u.query_text.is_empty() && u.index_ready).then(|| compact(u.counts.get(cat)));
                (u.category == cat, u.font_ui, u.font_path, count)
            })
        })
        .unwrap_or((false, null_font, null_font, None));
    let gap = sc_dpi(4);
    paint::buffered(dis.hDC, dis.rcItem, |hdc, rc| unsafe {
        let radius = (rc.bottom - rc.top) / 2;
        paint::fill_rect(hdc, rc, t.track_bg);
        if active {
            paint::round_rect(hdc, rc, radius, t.accent, None, t.track_bg);
        } else if pressed {
            paint::round_rect(hdc, rc, radius, t.bg, None, t.track_bg);
        }
        let fg = if active { t.accent_fg } else { t.path_fg };
        let lw = measure_in(hdc, font_ui, label);
        let avail = rc.right - rc.left;
        let flags = DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX;
        let count = count
            .as_deref()
            .filter(|n| lw + gap + measure_in(hdc, font_small, n) <= avail - gap);
        let cw = count.map_or(0, |n| gap + measure_in(hdc, font_small, n));
        let start = rc.left + (avail - lw - cw) / 2;
        let mut lr = RECT {
            left: start,
            top: rc.top,
            right: rc.right,
            bottom: rc.bottom,
        };
        draw_text(hdc, label, &mut lr, fg, font_ui, flags);
        if let Some(n) = count {
            let mut nr = RECT {
                left: start + lw + gap,
                top: rc.top,
                right: rc.right,
                bottom: rc.bottom,
            };
            let nfg = if active { t.accent_muted } else { t.path_fg };
            draw_text(hdc, n, &mut nr, nfg, font_small, flags);
        }
    });
}

fn combo_text(combo: HWND, index: isize) -> String {
    if index < 0 {
        return String::new();
    }
    let len = send(combo, CB_GETLBTEXTLEN, index as usize, 0);
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; len as usize + 1];
    let n = send(combo, CB_GETLBTEXT, index as usize, buf.as_mut_ptr() as isize);
    String::from_utf16_lossy(&buf[..(n.max(0) as usize).min(buf.len())])
}

unsafe fn draw_scope_button(dis: &DRAWITEMSTRUCT) {
    let t = theme::current();
    let null_font = HFONT(std::ptr::null_mut());
    let (combo, font_ui, font_chevron) = UI
        .with(|c| {
            c.borrow()
                .as_ref()
                .map(|u| (Some(u.combo), u.font_ui, u.font_chevron))
        })
        .unwrap_or((None, null_font, null_font));
    let label = combo.map_or(String::new(), |h| {
        combo_text(h, send(h, CB_GETCURSEL, 0, 0))
    });
    let pressed = dis.itemState.0 & ODS_SELECTED.0 != 0;
    let (pad, chev_w) = (sc_dpi(10), sc_dpi(11));
    paint::buffered(dis.hDC, dis.rcItem, |hdc, rc| unsafe {
        paint::fill_rect(hdc, rc, t.bg);
        let fill = if pressed { t.hover_bg } else { t.alt_bg };
        paint::round_rect(hdc, rc, (rc.bottom - rc.top) / 2, fill, None, t.bg);
        let mut tr = RECT {
            left: rc.left + pad,
            top: rc.top,
            right: rc.right - pad - chev_w,
            bottom: rc.bottom,
        };
        draw_text(
            hdc,
            &label,
            &mut tr,
            t.fg,
            font_ui,
            DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_PATH_ELLIPSIS,
        );
        let mut cr = RECT {
            left: rc.right - pad - chev_w,
            top: rc.top,
            right: rc.right - pad,
            bottom: rc.bottom,
        };
        draw_text(
            hdc,
            "\u{E70D}",
            &mut cr,
            t.path_fg,
            font_chevron,
            DT_RIGHT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );
    });
}

unsafe fn draw_settings_button(dis: &DRAWITEMSTRUCT) {
    let t = theme::current();
    let pressed = dis.itemState.0 & ODS_SELECTED.0 != 0;
    let icon = UI
        .with(|c| c.borrow().as_ref().map(|u| u.font_icon))
        .unwrap_or(HFONT(std::ptr::null_mut()));
    paint::buffered(dis.hDC, dis.rcItem, |hdc, rc| unsafe {
        paint::fill_rect(hdc, rc, t.bg);
        let fill = if pressed { t.accent } else { t.alt_bg };
        paint::round_rect(hdc, rc, (rc.bottom - rc.top) / 2, fill, None, t.bg);
        let mut r = rc;
        draw_text(
            hdc,
            "\u{E713}",
            &mut r,
            if pressed { t.accent_fg } else { t.fg },
            icon,
            DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );
    });
}

unsafe fn open_scope_menu(owner: HWND) {
    let Some((combo, button, edit)) =
        UI.with(|c| c.borrow().as_ref().map(|u| (u.combo, u.scope_btn, u.edit)))
    else {
        return;
    };
    let Ok(menu) = CreatePopupMenu() else {
        return;
    };
    let current = send(combo, CB_GETCURSEL, 0, 0);
    for i in 0..send(combo, CB_GETCOUNT, 0, 0) {
        let text = crate::wide(&combo_text(combo, i));
        let flags = if i == current {
            MF_STRING | MF_CHECKED
        } else {
            MF_STRING
        };
        let _ = AppendMenuW(menu, flags, (i + 1) as usize, PCWSTR(text.as_ptr()));
    }
    let mut r = RECT::default();
    let _ = GetWindowRect(button, &mut r);
    set_in_menu(true);
    let cmd = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_RIGHTALIGN,
        r.right,
        r.bottom + sc_dpi(4),
        Some(0),
        owner,
        None,
    );
    set_in_menu(false);
    let _ = DestroyMenu(menu);
    if cmd.0 > 0 {
        choose_scope(combo, (cmd.0 - 1) as usize);
    }
    if IsWindowVisible(owner).as_bool() {
        let _ = SetFocus(Some(edit));
    }
}

// ---- 结果列表（自绘 + 平滑滚动）----

fn geometry(list: HWND) -> ListGeometry {
    let mut rc = RECT::default();
    let _ = unsafe { GetClientRect(list, &mut rc) };
    let view_h = rc.bottom - rc.top;
    UI.with(|c| {
        c.borrow()
            .as_ref()
            .map(|u| ListGeometry {
                count: if u.query_text.is_empty() { u.results.len() } else { u.directory_rows.lines.len() } as i32,
                item_h: u.item_h,
                view_h,
                extra_h: u.extra_h,
                header_h: if u.query_text.is_empty() {
                    u.dpi * 28 / 96
                } else {
                    0
                },
                heads: u.heads,
            })
            .unwrap_or(ListGeometry::plain(0, ITEM_H, view_h))
    })
}

unsafe fn update_scrollbar(list: HWND) {
    let _ = InvalidateRect(Some(list), None, false);
}

fn start_anim(list: HWND) {
    let need = UI.with(|c| {
        c.borrow_mut().as_mut().map(|u| {
            if !u.animating {
                u.animating = true;
                true
            } else {
                false
            }
        })
    });
    if need == Some(true) {
        unsafe {
            SetTimer(Some(list), ANIM_TIMER, 15, None);
        }
    }
}

fn set_target(list: HWND, y: f32) {
    let max_scroll = geometry(list).max_scroll();
    if max_scroll <= 0.0 {
        UI.with(|c| {
            if let Some(u) = c.borrow_mut().as_mut() {
                u.target_y = 0.0;
                u.scroll_y = 0.0;
            }
        });
        return;
    }
    let animate = UI.with(|c| {
        c.borrow_mut().as_mut().is_some_and(|u| {
            u.target_y = y.clamp(0.0, max_scroll);
            if !u.animate {
                u.scroll_y = u.target_y;
            }
            u.animate
        })
    });
    if animate {
        start_anim(list);
    } else {
        unsafe {
            update_scrollbar(list);
        }
    }
}

fn stop_anim(list: HWND) {
    let was = UI.with(|c| {
        c.borrow_mut()
            .as_mut()
            .map(|u| {
                let w = u.animating;
                u.animating = false;
                w
            })
            .unwrap_or(false)
    });
    if was {
        unsafe {
            KillTimer(Some(list), ANIM_TIMER).ok();
        }
    }
}

fn set_sel(list: HWND, idx: i32) {
    let count = UI.with(|c| c.borrow().as_ref().map_or(0, |u| u.results.len() as i32));
    if count == 0 {
        return;
    }
    let idx = idx.clamp(0, count - 1);
    UI.with(|c| {
        if let Some(u) = c.borrow_mut().as_mut() {
            u.sel = idx;
        }
    });
    ensure_visible(list, idx);
    unsafe {
        let _ = InvalidateRect(Some(list), None, false);
    }
}

fn ensure_visible(list: HWND, idx: i32) {
    let (target, top_line, bottom_line) = UI.with(|c| {
        c.borrow().as_ref().map_or((0.0, idx, idx), |u| {
            let (top, bottom) = u.directory_rows.visible_anchor_lines(idx);
            (u.target_y, top, bottom)
        })
    });
    let g = geometry(list);
    // 先把文件本身滚入底部视野，再确保组首项上方的父目录标题行同样可见（修复 BUG 3）。
    let after_bottom = g.ensure_visible(bottom_line, target);
    let new_t = g.ensure_visible(top_line, after_bottom);
    if (new_t - target).abs() > 0.5 {
        set_target(list, new_t);
    }
}

/// 在给定起始 `x` 处依次绘制带命中高亮底块的文字分段，返回绘制结束后的 `x`。
#[allow(clippy::too_many_arguments)]
unsafe fn draw_segments(
    hdc: HDC,
    segments: &[(&str, bool)],
    mut x: i32,
    rect: RECT,
    fg: u32,
    font: HFONT,
    mark: u32,
    row_bg: u32,
) -> i32 {
    let flags = DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS;
    for (text, hit) in segments {
        if text.is_empty() {
            continue;
        }
        if x >= rect.right {
            break;
        }
        let w = measure_in(hdc, font, text);
        let mut sr = RECT {
            left: x,
            top: rect.top,
            right: (x + w).min(rect.right),
            bottom: rect.bottom,
        };
        if *hit {
            let h = sc_dpi(17);
            let top = rect.top + (rect.bottom - rect.top - h) / 2;
            let bg = RECT {
                left: (sr.left - 1).max(rect.left),
                top,
                right: (sr.right + 1).min(rect.right),
                bottom: top + h,
            };
            paint::round_rect(hdc, bg, sc_dpi(4), mark, None, row_bg);
        }
        draw_text(hdc, text, &mut sr, fg, font, flags);
        x += w;
    }
    x
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_name(
    hdc: HDC,
    r: &SearchResult,
    suffix: &str,
    rect: RECT,
    fg: u32,
    font: HFONT,
    mark: u32,
    row_bg: u32,
) {
    let mut segments = highlight_segments(&r.name, &r.match_ranges);
    if !suffix.is_empty() {
        segments.push((suffix, false));
    }
    draw_segments(hdc, &segments, rect.left, rect, fg, font, mark, row_bg);
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_one(
    hdc: HDC,
    rect: RECT,
    r: &SearchResult,
    row_meta: Option<&RowMeta>,
    selected: bool,
    hover: bool,
    is_fav: bool,
    t: &Theme,
    fname: HFONT,
    fpath: HFONT,
    fmono: HFONT,
    ficon: HFONT,
) {
    let pad = sc_dpi(OUTER_PAD + 6);
    let band = RECT {
        left: rect.left + pad,
        top: rect.top + sc_dpi(2),
        right: rect.right - pad,
        bottom: rect.bottom - sc_dpi(2),
    };
    let row_bg = if selected {
        t.sel_bg
    } else if hover {
        t.hover_bg
    } else {
        t.alt_bg
    };
    paint::round_rect(hdc, band, sc_dpi(9), row_bg, None, t.bg);

    if selected {
        let ind_h = sc_dpi(16);
        let ind_y = band.top + (band.bottom - band.top - ind_h) / 2;
        let ind = RECT {
            left: band.left + sc_dpi(4),
            top: ind_y,
            right: band.left + sc_dpi(7),
            bottom: ind_y + ind_h,
        };
        paint::round_rect(hdc, ind, sc_dpi(2), t.accent, None, row_bg);
    }

    // 紧凑 24×24 圆角图标托盘（收藏项使用纯黑底白书签）
    let tray_s = sc_dpi(24);
    let tray_x = band.left + sc_dpi(10);
    let tray_y = band.top + (band.bottom - band.top - tray_s) / 2;
    let tray_rc = RECT {
        left: tray_x,
        top: tray_y,
        right: tray_x + tray_s,
        bottom: tray_y + tray_s,
    };
    let tray_bg = if is_fav { t.accent } else { t.bg };
    paint::round_rect(hdc, tray_rc, sc_dpi(7), tray_bg, None, row_bg);

    if is_fav {
        let mut ir = tray_rc;
        draw_text(
            hdc,
            "\u{E8A4}",
            &mut ir,
            t.accent_fg,
            ficon,
            DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );
    } else {
        let icon = sc_dpi(14);
        let icx = tray_x + (tray_s - icon) / 2;
        let icy = tray_y + (tray_s - icon) / 2;
        if let Some(hicon) = icons::icon_for(&r.name, r.is_dir) {
            let _ = DrawIconEx(hdc, icx, icy, hicon, icon, icon, 0, None, DI_NORMAL);
        }
    }

    let tx = tray_rc.right + sc_dpi(8);
    let gone = matches!(row_meta, Some(RowMeta::Gone));
    let mut right = band.right - sc_dpi(10);
    let mid = band.top + (band.bottom - band.top) / 2;

    if selected && !gone && right - tx > sc_dpi(200) {
        let badge_txt = "↵ 定位";
        let bw = measure_in(hdc, fmono, badge_txt) + sc_dpi(12);
        let bh = sc_dpi(18);
        let by = band.top + (band.bottom - band.top - bh) / 2;
        let brc = RECT {
            left: right - bw,
            top: by,
            right,
            bottom: by + bh,
        };
        paint::round_rect(hdc, brc, bh / 2, t.accent, None, row_bg);
        let mut br = brc;
        draw_text(
            hdc,
            badge_txt,
            &mut br,
            t.accent_fg,
            fmono,
            DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );
        right = brc.left - sc_dpi(8);
    }

    let name_rect = RECT {
        left: tx,
        top: band.top + sc_dpi(2),
        right,
        bottom: mid + sc_dpi(1),
    };
    let name_fg = if gone { t.path_fg } else { t.fg };
    draw_name(
        hdc,
        r,
        if gone { "（已不存在）" } else { "" },
        name_rect,
        name_fg,
        fname,
        t.mark,
        row_bg,
    );
    let mut path_rect = RECT {
        left: tx,
        top: mid - sc_dpi(1),
        right,
        bottom: band.bottom - sc_dpi(2),
    };
    draw_text(
        hdc,
        parent_of(&r.path),
        &mut path_rect,
        t.path_fg,
        fpath,
        DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_PATH_ELLIPSIS,
    );
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_file_line(
    hdc: HDC,
    rect: RECT,
    file: &SearchResult,
    meta: Option<&RowMeta>,
    selected: bool,
    hovered: bool,
    t: &Theme,
    name_font: HFONT,
    small_font: HFONT,
    mono_font: HFONT,
) {
    let band = RECT {
        left: rect.left + sc_dpi(OUTER_PAD + 6),
        right: rect.right - sc_dpi(OUTER_PAD + 6),
        top: rect.top + sc_dpi(1),
        bottom: rect.bottom - sc_dpi(1),
    };
    let fill = if selected {
        t.sel_bg
    } else if hovered {
        t.alt_bg
    } else {
        t.bg
    };
    if selected || hovered {
        paint::round_rect(hdc, band, sc_dpi(8), fill, None, t.bg);
    }
    if selected {
        let ind_h = sc_dpi(14);
        let ind_y = band.top + (band.bottom - band.top - ind_h) / 2;
        let ind = RECT {
            left: band.left + sc_dpi(5),
            top: ind_y,
            right: band.left + sc_dpi(8),
            bottom: ind_y + ind_h,
        };
        paint::round_rect(hdc, ind, sc_dpi(2), t.accent, None, fill);
    }
    // 紧凑 20×20 圆角图标托盘
    let tray_s = sc_dpi(20);
    let tray_x = band.left + sc_dpi(12);
    let tray_y = band.top + (band.bottom - band.top - tray_s) / 2;
    let tray_rc = RECT {
        left: tray_x,
        top: tray_y,
        right: tray_x + tray_s,
        bottom: tray_y + tray_s,
    };
    let tray_bg = if selected { t.bg } else { t.alt_bg };
    paint::round_rect(hdc, tray_rc, sc_dpi(6), tray_bg, None, fill);
    let icon = sc_dpi(14);
    if let Some(hicon) = icons::icon_for(&file.name, file.is_dir) {
        let _ = DrawIconEx(
            hdc,
            tray_x + (tray_s - icon) / 2,
            tray_y + (tray_s - icon) / 2,
            hicon,
            icon,
            icon,
            0,
            None,
            DI_NORMAL,
        );
    }

    let mut info = RECT {
        left: band.right - sc_dpi(78),
        right: band.right - sc_dpi(8),
        ..band
    };
    let gone = matches!(meta, Some(RowMeta::Gone));
    let (label, name_fg) = match meta {
        Some(RowMeta::Gone) => ("已不存在", t.muted_fg),
        Some(RowMeta::Info { size, modified }) => {
            (if size.is_empty() { modified.as_str() } else { size.as_str() }, t.fg)
        }
        None => ("", t.fg),
    };
    draw_text(
        hdc,
        label,
        &mut info,
        t.path_fg,
        mono_font,
        DT_RIGHT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
    );

    let mut name_right = info.left - sc_dpi(8);
    if selected && !gone && name_right - (tray_rc.right + sc_dpi(8)) > sc_dpi(200) {
        let badge = "↵ 定位";
        let bw = measure_in(hdc, mono_font, badge) + sc_dpi(10);
        let bh = sc_dpi(18);
        let by = band.top + (band.bottom - band.top - bh) / 2;
        let brc = RECT {
            left: name_right - bw,
            top: by,
            right: name_right,
            bottom: by + bh,
        };
        paint::round_rect(hdc, brc, bh / 2, t.accent, None, fill);
        let mut br = brc;
        draw_text(
            hdc,
            badge,
            &mut br,
            t.accent_fg,
            mono_font,
            DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );
        name_right = brc.left - sc_dpi(8);
    }

    let name = RECT {
        left: tray_rc.right + sc_dpi(8),
        right: name_right,
        ..band
    };
    let avail_w = name.right - name.left;
    if avail_w <= 0 {
        return;
    }
    let ellipsis = "…";
    let ellipsis_w = measure_in(hdc, name_font, ellipsis) + sc_dpi(2);
    // 首尾统一命中高亮 + 单一省略号，彻底修复尾部无高亮与边界重字/漏省略号（BUG 2）。
    match split_middle_ellipsis(
        &file.name,
        &file.match_ranges,
        12,
        avail_w,
        ellipsis_w,
        |s| measure_in(hdc, name_font, s),
    ) {
        MiddleEllipsis::Full(segs) => {
            draw_segments(hdc, &segs, name.left, name, name_fg, name_font, t.mark, fill);
        }
        MiddleEllipsis::Split { head, tail } => {
            let x = draw_segments(hdc, &head, name.left, name, name_fg, name_font, t.mark, fill);
            let mut er = RECT {
                left: x + sc_dpi(1),
                right: (x + ellipsis_w).min(name.right),
                ..name
            };
            draw_text(
                hdc,
                ellipsis,
                &mut er,
                t.muted_fg,
                name_font,
                DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
            );
            draw_segments(
                hdc,
                &tail,
                x + ellipsis_w,
                name,
                name_fg,
                name_font,
                t.mark,
                fill,
            );
        }
    }
    let _ = small_font;
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_directory_line(
    hdc: HDC,
    rect: RECT,
    parent: &str,
    count: usize,
    is_first_card: bool,
    t: &Theme,
    label_font: HFONT,
    path_font: HFONT,
) {
    let top_pad = sc_dpi(if is_first_card { 3 } else { 6 });
    let header_rc = RECT {
        top: rect.top + top_pad,
        bottom: rect.bottom,
        ..rect
    };
    let tray_s = sc_dpi(19);
    let tray_x = rect.left + sc_dpi(OUTER_PAD + 8);
    let tray_y = header_rc.top + (header_rc.bottom - header_rc.top - tray_s) / 2;
    let tray_rc = RECT {
        left: tray_x,
        top: tray_y,
        right: tray_x + tray_s,
        bottom: tray_y + tray_s,
    };
    paint::round_rect(hdc, tray_rc, sc_dpi(6), t.alt_bg, None, t.bg);
    let icon = sc_dpi(13);
    if let Some(hicon) = icons::icon_for("", true) {
        let _ = DrawIconEx(
            hdc,
            tray_x + (tray_s - icon) / 2,
            tray_y + (tray_s - icon) / 2,
            hicon,
            icon,
            icon,
            0,
            None,
            DI_NORMAL,
        );
    }
    let mut right = rect.right - sc_dpi(OUTER_PAD + 10);
    if count > 0 {
        let cnt_txt = format!("{count} 项");
        let cw = measure_in(hdc, path_font, &cnt_txt) + sc_dpi(4);
        let mut cr = RECT {
            left: right - cw,
            right,
            ..header_rc
        };
        draw_text(
            hdc,
            &cnt_txt,
            &mut cr,
            t.muted_fg,
            path_font,
            DT_RIGHT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );
        right = cr.left - sc_dpi(8);
    }
    let left = tray_rc.right + sc_dpi(7);
    let leaf = leaf_of(parent);
    let width = measure_in(hdc, label_font, leaf).min((right - left).max(0) / 2);
    let mut label = RECT {
        left,
        right: left + width,
        ..header_rc
    };
    let flags = DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX;
    draw_text(hdc, leaf, &mut label, t.fg, label_font, flags | DT_END_ELLIPSIS);
    let ancestor = parent_of(parent);
    if ancestor != parent {
        let mut path = RECT {
            left: left + width + sc_dpi(8),
            right,
            ..header_rc
        };
        draw_text(
            hdc,
            ancestor,
            &mut path,
            t.path_fg,
            path_font,
            flags | DT_PATH_ELLIPSIS,
        );
    }
}

/// 仅为当前可见行注册完整路径提示，先注销旧区域，再释放对应的 UTF-16 缓冲。
unsafe fn update_path_tips(list: HWND, g: &ListGeometry, rc: RECT, scroll: i32, body: Body) {
    let Some((tip, old_texts, tools)) = UI.with(|c| {
        let mut state = c.borrow_mut();
        let u = state.as_mut()?;
        let show = body == Body::Results && !u.animating && u.drag_grab.is_none();
        let frame = (if show { scroll } else { 0 }, rc.right, rc.bottom, show);
        if u.tip_frame == Some(frame) { return None; }
        u.tip_frame = Some(frame);
        let old = std::mem::take(&mut u.tip_texts);
        let mut tools = Vec::new();
        if let Some((first, last)) = g.visible(scroll as f32).filter(|_| show) {
            for slot in first..=last {
                let Some(line) = u.directory_rows.line(slot) else { continue; };
                let text = match line {
                    SearchLine::Directory(i) => crate::wide(parent_of(&u.results[i].path)),
                    SearchLine::File(i) => {
                        let path = &u.results[i].path;
                        match u.metas.get(path).map(Rc::as_ref) {
                            Some(RowMeta::Info { size, modified }) => {
                                let mut text = path.clone();
                                if !size.is_empty() {
                                    text.push_str(&format!("\r\n大小 {size}"));
                                }
                                if !modified.is_empty() {
                                    text.push_str(&format!("\r\n修改于 {modified}"));
                                }
                                crate::wide(&text)
                            }
                            _ => crate::wide(path),
                        }
                    }
                };
                u.tip_texts.push(text);
                let top = g.row_top(slot) - scroll;
                let idx = u.tip_texts.len() - 1;
                tools.push(TTTOOLINFOW {
                    cbSize: std::mem::size_of::<TTTOOLINFOW>() as u32,
                    hwnd: list, uId: idx + 1, uFlags: TTF_SUBCLASS,
                    rect: RECT { top: top.max(0), bottom: (top + g.item_h).min(rc.bottom), ..rc },
                    lpszText: PWSTR(u.tip_texts[idx].as_mut_ptr()),
                    ..Default::default()
                });
            }
        }
        Some((u.path_tip, old, tools))
    }) else { return; };
    send(tip, TTM_POP, 0, 0);
    for i in 0..old_texts.len() {
        let tool = TTTOOLINFOW {
            cbSize: std::mem::size_of::<TTTOOLINFOW>() as u32, hwnd: list, uId: i+1,
            ..Default::default()
        };
        send(tip, TTM_DELTOOLW, 0, &tool as *const _ as isize);
    }
    send(tip, TTM_SETMAXTIPWIDTH, 0, rc.right.max(100) as isize);
    for tool in tools {
        send(tip, TTM_ADDTOOLW, 0, &tool as *const _ as isize);
    }
}

unsafe fn paint_list(list: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let hdc = BeginPaint(list, &mut ps);
    let mut rc = RECT::default();
    let _ = GetClientRect(list, &mut rc);
    let t = theme::current();
    let g = geometry(list);
    let null_font = HFONT(std::ptr::null_mut());
    let (scroll_y, sel, hover, fname, fpath, fmono, ftitle, ficon, view_body) = UI.with(|c| {
        c.borrow()
            .as_ref()
            .map(|u| {
                (
                    u.scroll_y,
                    u.sel,
                    u.hover,
                    u.font_name,
                    u.font_path,
                    u.font_mono,
                    u.font_title,
                    u.font_icon,
                    u.view_body,
                )
            })
            .unwrap_or((
                0.0,
                -1,
                -1,
                null_font,
                null_font,
                null_font,
                null_font,
                null_font,
                Body::Home,
            ))
    });
    paint::buffered(hdc, rc, |mem, lrc| unsafe {
        paint::fill_rect(mem, lrc, t.shell_bg);
        SetBkMode(mem, TRANSPARENT);
        if let Some(hits) = paint_message(mem, lrc, view_body, &t, ftitle, fpath) {
            UI.with(|c| {
                if let Some(u) = c.borrow_mut().as_mut() {
                    u.list_hits = hits;
                }
            });
            return;
        }
        let mut list_hits: Vec<(RECT, Act)> = Vec::new();
        let Some((results, rows)) = UI.with(|c| {
            c.borrow()
                .as_ref()
                .map(|u| (u.results.clone(), u.directory_rows.clone()))
        }) else {
            return;
        };
        let sy = scroll_y as i32;
        let pad = sc_dpi(OUTER_PAD);
        let has_thumb = scroll_thumb(g.total(), g.view_h, scroll_y, sc_dpi(28));
        let card_right = lrc.right - pad - if has_thumb.is_some() { sc_dpi(6) } else { 0 };
        let content_rc = RECT {
            right: if has_thumb.is_some() { lrc.right - sc_dpi(6) } else { lrc.right },
            ..lrc
        };

        // 先为各分组绘制无描边悬浮纯白圆角卡片
        if view_body == Body::Results {
            if let Some((first, last)) = g.visible(scroll_y) {
                for &(head_line, last_line) in &rows.groups {
                    if last_line < first || head_line > last {
                        continue;
                    }
                    let top_gap = sc_dpi(if head_line == 0 { 1 } else { 5 });
                    let card_rc = RECT {
                        left: pad,
                        top: g.row_top(head_line) - sy + top_gap,
                        right: card_right,
                        bottom: g.row_top(last_line) + g.item_h - sy + sc_dpi(2),
                    };
                    paint::round_rect(mem, card_rc, sc_dpi(13), t.bg, None, t.shell_bg);
                }
            }
        } else if view_body == Body::Home {
            // 为「最近位置」和「收藏」各自铺设独立纯白圆角卡片
            let groups = [
                (g.heads[0], if g.heads[1] >= 0 { g.heads[1] - 1 } else { g.count - 1 }),
                (g.heads[1], g.count - 1),
            ];
            for (start, end) in groups {
                if start < 0 || end < start {
                    continue;
                }
                let card_rc = RECT {
                    left: pad,
                    top: g.row_top(start) - g.header_h - sy + sc_dpi(3),
                    right: card_right,
                    bottom: g.row_top(end) + g.item_h - sy + sc_dpi(4),
                };
                if card_rc.bottom > lrc.top && card_rc.top < lrc.bottom {
                    paint::round_rect(mem, card_rc, sc_dpi(14), t.bg, None, t.shell_bg);
                }
            }
        }

        let mut missing: Vec<String> = Vec::new();
        if let Some((first, last)) = g.visible(scroll_y) {
            for i in first..=last {
                let y = g.row_top(i) - sy;
                let item_rect = RECT {
                    left: 0,
                    top: y,
                    right: content_rc.right,
                    bottom: y + g.item_h,
                };
                let index = match rows.line(i) {
                    Some(SearchLine::File(index)) => index,
                    Some(SearchLine::Directory(index)) => {
                        let path = parent_of(&results[index].path);
                        let cnt = rows.group_item_count(i);
                        draw_directory_line(mem, item_rect, path, cnt, i == 0, &t, fname, fpath);
                        continue;
                    }
                    None => continue,
                };
                let file = &results[index];
                let row_meta = UI.with(|c| {
                    c.borrow()
                        .as_ref()
                        .and_then(|u| u.metas.get(&file.path).cloned())
                });
                if row_meta.is_none() {
                    missing.push(file.path.clone());
                }
                let selected = index as i32 == sel;
                let hovered = index as i32 == hover;
                if view_body == Body::Home {
                    let is_fav = g.heads[1] >= 0 && (index as i32) >= g.heads[1];
                    draw_one(
                        mem,
                        item_rect,
                        file,
                        row_meta.as_deref(),
                        selected,
                        hovered,
                        is_fav,
                        &t,
                        fname,
                        fpath,
                        fmono,
                        ficon,
                    );
                } else {
                    draw_file_line(
                        mem,
                        item_rect,
                        file,
                        row_meta.as_deref(),
                        selected,
                        hovered,
                        &t,
                        fname,
                        fpath,
                        fmono,
                    );
                }
            }
        }
        if view_body == Body::Home {
            for (head, title) in g.heads.iter().zip(["最近位置", "收藏夹"]) {
                if *head >= 0 {
                    let top = g.row_top(*head) - g.header_h - sy;
                    paint_group_title(mem, content_rc, top, g.header_h, title, &t, fname);
                }
            }
            paint_hints(
                mem,
                content_rc,
                g.row_top(g.count) - sy + sc_dpi(6),
                &t,
                fname,
                fpath,
                fmono,
                &mut list_hits,
            );
        }
        UI.with(|c| {
            if let Some(u) = c.borrow_mut().as_mut() {
                u.list_hits = list_hits;
            }
        });
        if let Some((top, h)) = has_thumb {
            let w = sc_dpi(4);
            let x = lrc.right - w - sc_dpi(3);
            let thumb = RECT {
                left: x,
                top: top + sc_dpi(2),
                right: x + w,
                bottom: top + h - sc_dpi(2),
            };
            paint::round_rect(mem, thumb, w, t.thumb, None, t.shell_bg);
        }
        meta::request(missing);
    });
    let _ = EndPaint(list, &ps);
    update_path_tips(list, &g, rc, scroll_y as i32, view_body);
}

unsafe fn paint_message(
    hdc: HDC,
    rc: RECT,
    view: Body,
    t: &Theme,
    ftitle: HFONT,
    fsub: HFONT,
) -> Option<Vec<(RECT, Act)>> {
    let query = UI.with(|c| c.borrow().as_ref().map(|u| u.query_text.clone()).unwrap_or_default());
    let (title, sub, actions): (String, &str, Vec<(&str, Act)>) = match view {
        Body::Home | Body::Results => return None,
        Body::Indexing => (
            "索引建立中".to_string(),
            "已就绪的盘会自动开放搜索，请稍候。",
            Vec::new(),
        ),
        Body::ScopeInvalid => (
            "无法搜索这个文件夹".to_string(),
            "它可能已被删除或改名。",
            Vec::new(),
        ),
        Body::NoResults {
            offer_all_scopes,
            offer_clear_category,
        } => {
            let mut acts = Vec::new();
            if offer_all_scopes {
                acts.push(("搜索全部盘", Act::SearchAllScopes));
            }
            if offer_clear_category {
                acts.push(("清除分类", Act::ClearCategory));
            }
            (
                format!("没有找到“{query}”"),
                "试试缩短关键字，或扩大搜索范围。",
                acts,
            )
        }
    };
    let pad = sc_dpi(OUTER_PAD);
    let card = RECT {
        left: rc.left + pad,
        top: rc.top + sc_dpi(2),
        right: rc.right - pad,
        bottom: (rc.top + sc_dpi(196)).min(rc.bottom - pad),
    };
    paint::round_rect(hdc, card, sc_dpi(16), t.bg, None, t.shell_bg);

    let flags = DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS;
    let top = card.top + sc_dpi(42);
    let side = sc_dpi(24);
    let mut r = RECT {
        left: card.left + side,
        top,
        right: card.right - side,
        bottom: top + sc_dpi(24),
    };
    draw_text(hdc, &title, &mut r, t.fg, ftitle, flags);
    let mut r = RECT {
        left: card.left + side,
        top: top + sc_dpi(28),
        right: card.right - side,
        bottom: top + sc_dpi(48),
    };
    draw_text(hdc, sub, &mut r, t.path_fg, fsub, flags);

    let gap = sc_dpi(8);
    let bpad = sc_dpi(16);
    let widths: Vec<i32> = actions
        .iter()
        .map(|(l, _)| measure_in(hdc, fsub, l) + bpad * 2)
        .collect();
    let total: i32 = widths.iter().sum::<i32>() + gap * (widths.len() as i32 - 1).max(0);
    let mut x = (card.left + card.right - total) / 2;
    let y = top + sc_dpi(62);
    let mut hits = Vec::new();
    for (i, ((label, act), w)) in actions.into_iter().zip(&widths).enumerate() {
        let bh = sc_dpi(28);
        let b = RECT {
            left: x,
            top: y,
            right: x + w,
            bottom: y + bh,
        };
        let primary = i == 0;
        let fill = if primary { t.accent } else { t.alt_bg };
        paint::round_rect(hdc, b, bh / 2, fill, None, t.bg);
        let mut lr = b;
        draw_text(
            hdc,
            label,
            &mut lr,
            if primary { t.accent_fg } else { t.fg },
            fsub,
            DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );
        hits.push((b, act));
        x += w + gap;
    }
    Some(hits)
}

unsafe fn paint_group_title(
    hdc: HDC,
    rc: RECT,
    top: i32,
    h: i32,
    title: &str,
    t: &Theme,
    font: HFONT,
) {
    let mut r = RECT {
        left: rc.left + sc_dpi(OUTER_PAD + 10),
        top: top + sc_dpi(6),
        right: rc.right - sc_dpi(OUTER_PAD + 10),
        bottom: top + h,
    };
    draw_text(
        hdc,
        title,
        &mut r,
        t.fg,
        font,
        DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
    );
}

/// 空输入页底部可点击的 2 列语法芯片纯白卡片。
#[allow(clippy::too_many_arguments)]
unsafe fn paint_hints(
    hdc: HDC,
    rc: RECT,
    top: i32,
    t: &Theme,
    fhead: HFONT,
    font: HFONT,
    fmono: HFONT,
    hits: &mut Vec<(RECT, Act)>,
) {
    let pad = sc_dpi(OUTER_PAD);
    let inner_pad = sc_dpi(8);
    let title_h = sc_dpi(26);
    let gap = sc_dpi(6);
    let chip_h = sc_dpi(26);
    let row_step = sc_dpi(30);
    let rows = HINTS.len().div_ceil(2) as i32;
    let card = RECT {
        left: rc.left + pad,
        top,
        right: rc.right - pad,
        bottom: top + title_h + rows * row_step + sc_dpi(6),
    };
    paint::round_rect(hdc, card, sc_dpi(14), t.bg, None, t.shell_bg);

    let mut hr = RECT {
        left: card.left + sc_dpi(10),
        top: card.top + sc_dpi(4),
        right: card.right - sc_dpi(10),
        bottom: card.top + title_h,
    };
    draw_text(
        hdc,
        "搜索语法速查",
        &mut hr,
        t.fg,
        fhead,
        DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
    );
    draw_text(
        hdc,
        "点击一键填入",
        &mut hr,
        t.path_fg,
        font,
        DT_RIGHT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
    );

    let col_w = ((card.right - card.left - inner_pad * 2 - gap) / 2).max(sc_dpi(130));
    let flags = DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS;

    for (idx, &(code, desc)) in HINTS.iter().enumerate() {
        let row = (idx / 2) as i32;
        let col = (idx % 2) as i32;
        let x = card.left + inner_pad + col * (col_w + gap);
        let y = card.top + title_h + row * row_step;
        let chip = RECT {
            left: x,
            top: y,
            right: x + col_w,
            bottom: y + chip_h,
        };
        paint::round_rect(hdc, chip, sc_dpi(9), t.alt_bg, None, t.bg);
        let cw = (measure_in(hdc, fmono, code) + sc_dpi(8)).min(col_w / 2);
        let mut cr = RECT {
            left: chip.left + sc_dpi(8),
            top: chip.top,
            right: chip.left + sc_dpi(8) + cw,
            bottom: chip.bottom,
        };
        draw_text(hdc, code, &mut cr, t.accent, fmono, flags);
        let mut dr = RECT {
            left: cr.right + sc_dpi(4),
            top: chip.top,
            right: chip.right - sc_dpi(8),
            bottom: chip.bottom,
        };
        draw_text(hdc, desc, &mut dr, t.path_fg, font, flags);
        hits.push((chip, Act::FillSyntax(code)));
    }
}

unsafe fn paint_strip(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let hdc = BeginPaint(hwnd, &mut ps);
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let t = theme::current();
    let state = UI.with(|c| {
        c.borrow().as_ref().map(|u| {
            let status = u.toast.clone().unwrap_or_else(|| u.status.clone());
            (
                u.foot_wnd,
                u.view_banner.clone(),
                status,
                u.toast.is_some(),
                u.index_ready,
                u.font_path,
                u.font_mono,
            )
        })
    });
    if let Some((foot_wnd, view_banner, status, is_toast, index_ready, font, fmono)) = state {
        paint::buffered(hdc, rc, |mem, lrc| unsafe {
            SetBkMode(mem, TRANSPARENT);
            if hwnd == foot_wnd {
                let hits = paint_foot(mem, lrc, &status, is_toast, index_ready, &t, font, fmono);
                UI.with(|c| {
                    if let Some(u) = c.borrow_mut().as_mut() {
                        u.foot_hits = hits;
                    }
                });
            } else if let Some(b) = &view_banner {
                let hits = paint_banner(mem, lrc, b, &t, font);
                UI.with(|c| {
                    if let Some(u) = c.borrow_mut().as_mut() {
                        u.banner_hits = hits;
                    }
                });
            }
        });
    }
    let _ = EndPaint(hwnd, &ps);
}

#[allow(clippy::too_many_arguments)]
unsafe fn paint_foot(
    hdc: HDC,
    rc: RECT,
    status: &str,
    is_toast: bool,
    index_ready: bool,
    t: &Theme,
    font: HFONT,
    fmono: HFONT,
) -> Vec<(RECT, Act)> {
    paint::fill_rect(hdc, rc, t.shell_bg);
    let keys = [
        ("定位", "Enter", Act::Activate(false)),
        ("打开", "Ctrl+双击", Act::Activate(true)),
        ("复制", "Ctrl+C", Act::CopyPath),
    ];
    let flags = DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX;
    let pad = sc_dpi(5);
    let chip_h = sc_dpi(18);
    let chip_top = rc.top + (rc.bottom - rc.top - chip_h) / 2;
    let mut right = rc.right - sc_dpi(OUTER_PAD);
    let mut hits = Vec::new();
    for (label, key, act) in keys.iter().rev() {
        let kw = measure_in(hdc, fmono, key) + pad * 2;
        let chip = RECT {
            left: right - kw,
            top: chip_top,
            right,
            bottom: chip_top + chip_h,
        };
        paint::round_rect(hdc, chip, sc_dpi(5), t.bg, None, t.shell_bg);
        let mut kr = chip;
        draw_text(
            hdc,
            key,
            &mut kr,
            t.fg,
            fmono,
            DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );
        let lw = measure_in(hdc, font, label);
        let label_left = chip.left - sc_dpi(4) - lw;
        let mut lr = RECT {
            left: label_left,
            top: rc.top,
            right: chip.left,
            bottom: rc.bottom,
        };
        draw_text(hdc, label, &mut lr, t.path_fg, font, flags);
        hits.push((
            RECT {
                left: label_left,
                top: rc.top,
                right,
                bottom: rc.bottom,
            },
            act.clone(),
        ));
        right = label_left - sc_dpi(10);
    }

    // 左侧绿底状态胶囊（实时同步 / 索引中）
    let (pill_label, pill_bg, pill_fg, dot_color) = if index_ready {
        ("实时同步", t.ok_bg, t.ok, t.ok_dot)
    } else {
        ("索引中", t.track_bg, t.path_fg, t.muted_fg)
    };
    let pill_w = measure_in(hdc, font, pill_label) + sc_dpi(20);
    let pill_h = sc_dpi(18);
    let pill_top = rc.top + (rc.bottom - rc.top - pill_h) / 2;
    let pill = RECT {
        left: rc.left + sc_dpi(OUTER_PAD),
        top: pill_top,
        right: rc.left + sc_dpi(OUTER_PAD) + pill_w,
        bottom: pill_top + pill_h,
    };
    let text_left = if pill.right + sc_dpi(8) < right {
        paint::round_rect(hdc, pill, pill_h / 2, pill_bg, None, t.shell_bg);
        paint::circle(
            hdc,
            (pill.left + sc_dpi(8)) as f32,
            0.5 * (pill.top + pill.bottom) as f32,
            sc_dpi(3).max(2) as f32,
            dot_color,
            None,
        );
        let mut pr = RECT {
            left: pill.left + sc_dpi(14),
            ..pill
        };
        draw_text(hdc, pill_label, &mut pr, pill_fg, font, flags);
        pill.right + sc_dpi(8)
    } else {
        rc.left + sc_dpi(OUTER_PAD)
    };

    let color = if is_toast { t.accent } else { t.path_fg };
    let mut r = RECT {
        left: text_left,
        top: rc.top,
        right,
        bottom: rc.bottom,
    };
    draw_text(hdc, status, &mut r, color, font, flags | DT_END_ELLIPSIS);
    hits
}

unsafe fn paint_banner(
    hdc: HDC,
    rc: RECT,
    b: &Banner,
    t: &Theme,
    font: HFONT,
) -> Vec<(RECT, Act)> {
    paint::fill_rect(hdc, rc, t.shell_bg);
    let pad = sc_dpi(OUTER_PAD);
    let card = RECT {
        left: rc.left + pad,
        top: rc.top,
        right: rc.right - pad,
        bottom: rc.bottom,
    };
    let (text, bg, fg, permille, actions) = match b {
        Banner::Indexing { text, permille } => (text, t.bg, t.fg, *permille, Vec::new()),
        Banner::Truncated { text } => (text, t.warn_bg, t.warn, None, Vec::new()),
        Banner::DriveFailed { text } => (
            text,
            t.err_bg,
            t.err,
            None,
            vec![("重试", Act::RetryFailedDrives)],
        ),
        Banner::ScopeInvalid { text } => (
            text,
            t.err_bg,
            t.err,
            None,
            vec![
                ("改搜全部盘", Act::SearchAllScopes),
                ("从预设中移除", Act::RemovePreset),
            ],
        ),
    };
    paint::round_rect(hdc, card, sc_dpi(12), bg, None, t.shell_bg);

    let inner = sc_dpi(10);
    let gap = sc_dpi(6);
    let mut right = card.right - inner;
    let mut hits = Vec::new();
    for (label, act) in actions.into_iter().rev() {
        let bh = sc_dpi(22);
        let bw = measure_in(hdc, font, label) + sc_dpi(16);
        let by = card.top + (card.bottom - card.top - bh) / 2;
        let r = RECT {
            left: right - bw,
            top: by,
            right,
            bottom: by + bh,
        };
        paint::round_rect(hdc, r, bh / 2, t.accent, None, bg);
        let mut lr = r;
        draw_text(
            hdc,
            label,
            &mut lr,
            t.accent_fg,
            font,
            DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );
        hits.push((r, act));
        right -= bw + gap;
    }
    let bar_h = permille.map(|_| sc_dpi(8));
    let mut tr = RECT {
        left: card.left + inner,
        top: card.top + sc_dpi(2),
        right,
        bottom: card.bottom - bar_h.map_or(sc_dpi(2), |h| h + sc_dpi(4)),
    };
    draw_text(
        hdc,
        text,
        &mut tr,
        fg,
        font,
        DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS,
    );
    if let (Some(p), Some(h)) = (permille, bar_h) {
        let track = RECT {
            left: card.left + inner,
            top: card.bottom - h - sc_dpi(4),
            right: card.right - inner,
            bottom: card.bottom - sc_dpi(4),
        };
        paint::wavy_progress(hdc, track, p, 0.0, t.border, t.accent);
    }
    hits
}

fn act_at(hits: &[(RECT, Act)], x: i32, y: i32) -> Option<Act> {
    hits.iter()
        .find(|(r, _)| x >= r.left && x < r.right && y >= r.top && y < r.bottom)
        .map(|(_, a)| a.clone())
}

unsafe extern "system" fn strip_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            paint_strip(hwnd);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let x = (lp.0 & 0xFFFF) as i16 as i32;
            let y = ((lp.0 >> 16) & 0xFFFF) as i16 as i32;
            let act = UI.with(|c| {
                c.borrow().as_ref().and_then(|u| {
                    if hwnd == u.banner_wnd {
                        act_at(&u.banner_hits, x, y)
                    } else {
                        act_at(&u.foot_hits, x, y)
                    }
                })
            });
            if let Some(act) = act {
                run_act(act);
            }
            LRESULT(0)
        }
        WM_TIMER if wp.0 == TOAST_TIMER => {
            let _ = KillTimer(Some(hwnd), TOAST_TIMER);
            UI.with(|c| {
                if let Some(u) = c.borrow_mut().as_mut() {
                    u.toast = None;
                }
            });
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

fn line_at(list: HWND, y: i32) -> Option<SearchLine> {
    let g = geometry(list);
    UI.with(|c| {
        let state = c.borrow();
        let u = state.as_ref()?;
        if u.reset_position_pending || !matches!(u.view_body, Body::Home | Body::Results) {
            return None;
        }
        u.directory_rows.line(g.index_at(y, u.scroll_y)?)
    })
}

fn y_to_index(list: HWND, y: i32) -> i32 {
    match line_at(list, y) {
        Some(SearchLine::File(i)) => i as i32,
        _ => -1,
    }
}

fn double_click_action(line: Option<SearchLine>, control: bool) -> Option<(i32, Act)> {
    match line? {
        SearchLine::Directory(_) => None,
        SearchLine::File(i) => Some((i as i32, Act::Activate(control))),
    }
}

unsafe fn start_thumb_drag(list: HWND, x: i32, y: i32) -> bool {
    let mut rc = RECT::default();
    let _ = GetClientRect(list, &mut rc);
    if x < rc.right - sc_dpi(12) {
        return false;
    }
    let g = geometry(list);
    let scroll = UI.with(|c| c.borrow().as_ref().map(|u| u.scroll_y).unwrap_or(0.0));
    let Some((top, h)) = scroll_thumb(g.total(), g.view_h, scroll, sc_dpi(28)) else {
        return false;
    };
    let grab = if y >= top && y < top + h {
        y - top
    } else {
        h / 2
    };
    UI.with(|c| {
        if let Some(u) = c.borrow_mut().as_mut() {
            u.drag_grab = Some(grab);
        }
    });
    SetCapture(list);
    drag_thumb_to(list, y, grab, h);
    true
}

unsafe fn drag_thumb_to(list: HWND, y: i32, grab: i32, thumb_h: i32) {
    let g = geometry(list);
    let pos = scroll_from_thumb(g.total(), g.view_h, thumb_h, y - grab);
    UI.with(|c| {
        if let Some(u) = c.borrow_mut().as_mut() {
            u.scroll_y = pos;
            u.target_y = pos;
        }
    });
    let _ = InvalidateRect(Some(list), None, false);
}

unsafe extern "system" fn results_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            paint_list(hwnd);
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wp.0 >> 16) & 0xFFFF) as i16 as i32;
            let step = geometry(hwnd).item_h as f32 * 1.5;
            let target = UI.with(|c| c.borrow().as_ref().map(|u| u.target_y).unwrap_or(0.0));
            set_target(hwnd, target - (delta as f32 / 120.0) * step);
            LRESULT(0)
        }
        WM_TIMER => {
            let max_scroll = geometry(hwnd).max_scroll();
            let done = UI.with(|c| {
                c.borrow_mut().as_mut().map(|u| {
                    u.target_y = u.target_y.clamp(0.0, max_scroll);
                    let (pos, arrived) = ease_toward(u.scroll_y, u.target_y);
                    u.scroll_y = pos;
                    if arrived {
                        u.animating = false;
                    }
                    arrived
                })
            });
            if done == Some(true) {
                KillTimer(Some(hwnd), ANIM_TIMER).ok();
            }
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let x = (lp.0 & 0xFFFF) as i16 as i32;
            let y = ((lp.0 >> 16) & 0xFFFF) as i16 as i32;
            let idx = y_to_index(hwnd, y);
            if let Some(edit) = UI.with(|c| c.borrow().as_ref().map(|u| u.edit)) {
                let _ = SetFocus(Some(edit));
            }
            if start_thumb_drag(hwnd, x, y) {
                return LRESULT(0);
            }
            if let Some(act) = UI.with(|c| c.borrow().as_ref().and_then(|u| act_at(&u.list_hits, x, y))) {
                run_act(act);
                return LRESULT(0);
            }
            if idx >= 0 {
                UI.with(|c| {
                    if let Some(u) = c.borrow_mut().as_mut() {
                        u.sel = idx;
                    }
                });
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let dragging = UI.with(|c| {
                c.borrow_mut()
                    .as_mut()
                    .is_some_and(|u| u.drag_grab.take().is_some())
            });
            if dragging {
                let _ = ReleaseCapture();
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_LBUTTONDBLCLK => {
            let y = ((lp.0 >> 16) & 0xFFFF) as i16 as i32;
            if let Some((idx, action)) = double_click_action(line_at(hwnd, y), key_down(VK_CONTROL.0)) {
                UI.with(|c| {
                    if let Some(u) = c.borrow_mut().as_mut() {
                        u.sel = idx;
                    }
                });
                run_act(action);
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            let x = (lp.0 & 0xFFFF) as i16 as i32;
            let y = ((lp.0 >> 16) & 0xFFFF) as i16 as i32;
            let idx = y_to_index(hwnd, y);
            if idx >= 0 {
                UI.with(|c| {
                    if let Some(u) = c.borrow_mut().as_mut() {
                        u.sel = idx;
                    }
                });
                let _ = InvalidateRect(Some(hwnd), None, false);
                let mut pt = POINT { x, y };
                let _ = ClientToScreen(hwnd, &mut pt);
                context_menu_at(pt.x, pt.y);
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let y = ((lp.0 >> 16) & 0xFFFF) as i16 as i32;
            if let Some(grab) = UI.with(|c| c.borrow().as_ref().and_then(|u| u.drag_grab)) {
                let g = geometry(hwnd);
                if let Some((_, h)) = scroll_thumb(g.total(), g.view_h, 0.0, sc_dpi(28)) {
                    drag_thumb_to(hwnd, y, grab, h);
                }
                return LRESULT(0);
            }
            let idx = y_to_index(hwnd, y);
            let changed = UI.with(|c| {
                c.borrow_mut().as_mut().map(|u| {
                    if u.hover != idx {
                        u.hover = idx;
                        true
                    } else {
                        false
                    }
                })
            });
            if changed == Some(true) {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut tme);
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            UI.with(|c| {
                if let Some(u) = c.borrow_mut().as_mut() {
                    u.hover = -1;
                }
            });
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        WM_SIZE => {
            let max_scroll = geometry(hwnd).max_scroll();
            UI.with(|c| {
                if let Some(u) = c.borrow_mut().as_mut() {
                    u.scroll_y = u.scroll_y.min(max_scroll);
                    u.target_y = u.target_y.min(max_scroll);
                }
            });
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// 绘制顶部纯白搜索输入大卡、分类胶囊轨道与无边框浅灰画布外框。
unsafe fn paint_frame(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let hdc = BeginPaint(hwnd, &mut ps);
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let t = theme::current();
    let (icon_font, by_sys) = UI
        .with(|c| {
            c.borrow()
                .as_ref()
                .map(|u| (u.font_icon, u.rounded_by_system))
        })
        .unwrap_or((HFONT(std::ptr::null_mut()), true));

    paint::buffered(hdc, rc, |mem, lrc| unsafe {
        if !by_sys {
            paint::round_rect(mem, lrc, sc_dpi(12), t.shell_bg, Some(t.border_strong), t.shell_bg);
        } else {
            paint::fill_rect(mem, lrc, t.shell_bg);
        }
        let edge = if by_sys { 0 } else { 1 };
        let pad = sc_dpi(OUTER_PAD);
        let input_h = sc_dpi(INPUT_CARD_H);
        let gap_y = sc_dpi(GAP_Y);
        let track_h = sc_dpi(TRACK_H);

        // 顶部独立纯白圆角输入卡（无描边，靠三级明度悬浮）
        let card = RECT {
            left: edge + pad,
            top: edge + pad,
            right: lrc.right - edge - pad,
            bottom: edge + pad + input_h,
        };
        paint::round_rect(mem, card, sc_dpi(14), t.bg, None, t.shell_bg);

        // 分类分段胶囊轨道槽
        let track = RECT {
            left: card.left,
            top: card.bottom + gap_y,
            right: card.right,
            bottom: card.bottom + gap_y + track_h,
        };
        paint::round_rect(mem, track, track_h / 2, t.track_bg, None, t.shell_bg);

        // 搜索放大镜图标（高对比纯黑）
        let mut ir = RECT {
            left: card.left + sc_dpi(12),
            top: card.top,
            right: card.left + sc_dpi(32),
            bottom: card.bottom,
        };
        draw_text(
            mem,
            "\u{E721}",
            &mut ir,
            t.accent,
            icon_font,
            DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );
    });
    let _ = EndPaint(hwnd, &ps);
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_APP_INDEX_READY => {
            refresh_scopes();
            LRESULT(0)
        }
        WM_APP_INDEX_PROGRESS => {
            refresh_view();
            LRESULT(0)
        }
        WM_APP_SEARCH_DONE => {
            let done = Box::from_raw(lp.0 as *mut Done);
            on_search_done(*done);
            LRESULT(0)
        }
        WM_APP_INDEX_TICK => {
            refresh_if_stale();
            LRESULT(0)
        }
        WM_APP_META_READY => {
            absorb_meta();
            LRESULT(0)
        }
        WM_APP_ICONS_READY => {
            if let Some(list) = UI.with(|c| c.borrow().as_ref().map(|u| u.list)) {
                let _ = InvalidateRect(Some(list), None, false);
            }
            LRESULT(0)
        }
        // 点击外部失焦自动隐藏（弹出菜单期间屏蔽）
        WM_ACTIVATE => {
            let active_state = (wp.0 & 0xFFFF) as u32;
            if active_state == WA_INACTIVE {
                let should_hide = UI.with(|c| {
                    c.borrow()
                        .as_ref()
                        .is_some_and(|u| !u.in_menu)
                });
                if should_hide {
                    if let Some(list) = UI.with(|c| c.borrow().as_ref().map(|u| u.list)) {
                        hide_window(hwnd, list);
                    }
                }
            }
            LRESULT(0)
        }
        // 按住顶部搜索栏空白区可自由拖动命令面板
        WM_LBUTTONDOWN => {
            let y = ((lp.0 >> 16) & 0xFFFF) as i16 as i32;
            if y < sc_dpi(TOP_CHROME_H) {
                let _ = ReleaseCapture();
                let _ = SendMessageW(
                    hwnd,
                    WM_NCLBUTTONDOWN,
                    Some(WPARAM(HTCAPTION as usize)),
                    Some(LPARAM(0)),
                );
                if let Some(edit) = UI.with(|c| c.borrow().as_ref().map(|u| u.edit)) {
                    let _ = SetFocus(Some(edit));
                }
            }
            LRESULT(0)
        }
        WM_DRAWITEM => {
            let dis = &*(lp.0 as *const DRAWITEMSTRUCT);
            if dis.CtlID == SCOPE_ID {
                draw_scope_button(dis);
            } else if dis.CtlID == SETTINGS_ID {
                draw_settings_button(dis);
            } else if dis.CtlID >= CAT_BASE && (dis.CtlID as usize) < CAT_BASE as usize + CATS.len()
            {
                draw_cat_button(dis);
            }
            LRESULT(1)
        }
        WM_CTLCOLOREDIT => {
            let t = theme::current();
            let hdc = HDC(wp.0 as *mut c_void);
            SetTextColor(hdc, COLORREF(t.fg));
            SetBkColor(hdc, COLORREF(t.bg));
            LRESULT(theme::solid_brush(t.bg).0 as isize)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            paint_frame(hwnd);
            LRESULT(0)
        }
        WM_COMMAND => {
            let id = (wp.0 as u32) & 0xFFFF;
            let code = ((wp.0 as u32) >> 16) & 0xFFFF;
            if id == EDIT_ID && code == EN_CHANGE {
                do_search();
            } else if id == SCOPE_ID {
                open_scope_menu(hwnd);
            } else if id == SETTINGS_ID {
                if let Some(list) = UI.with(|c| c.borrow().as_ref().map(|u| u.list)) {
                    hide_window(hwnd, list);
                }
                crate::settings_win::open();
            } else if id >= CAT_BASE && (id as usize) < CAT_BASE as usize + CATS.len() {
                set_category(CATS[(id - CAT_BASE) as usize].0);
            }
            LRESULT(0)
        }
        WM_SIZE => {
            layout(hwnd);
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        WM_DPICHANGED => {
            on_dpi_changed(hwnd, wp, lp);
            LRESULT(0)
        }
        WM_CLOSE => {
            if let Some(list) = UI.with(|c| c.borrow().as_ref().map(|u| u.list)) {
                hide_window(hwnd, list);
            } else {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grouped_file_hits_keep_rank_and_double_click_reveals_the_hit() {
        let file = |path: &str, is_dir| SearchResult {
            path: path.to_owned(), name: leaf_of(path).to_owned(), is_dir, match_ranges: Vec::new(),
        };
        let (items, rows) = DirectoryRows::group(vec![
            file(r"E:\甲\报告_v04.pdf", false),
            file(r"D:\乙\报告_v04.pdf", false),
            file(r"E:\甲\报告_v03.pdf", false),
            file(r"D:\乙\成果", true),
        ]);
        assert_eq!(rows.file_lines, [1, 2, 4, 5]);
        assert_eq!(items[1].path, r"E:\甲\报告_v03.pdf");
        assert_eq!(items[2].path, r"D:\乙\报告_v04.pdf");
        let geom: ListGeometry = ListGeometry::plain(rows.lines.len() as i32, GROUP_ROW_H, 100);
        let hit = |y| geom.index_at(y, 2.0 * GROUP_ROW_H as f32).and_then(|i| rows.line(i));
        // 滚动后屏幕第 2 行是乙组标题，第 3 行是乙目录下的同名文件。
        assert_eq!(double_click_action(hit(35), false), None);
        assert_eq!(double_click_action(hit(69), false), Some((2, Act::Activate(false))));
        assert_eq!(double_click_action(hit(69), true), Some((2, Act::Activate(true))));
        assert_eq!(double_click_action(hit(2), false), Some((1, Act::Activate(false))));
        assert!(items[3].is_dir);
        assert_eq!(double_click_action(rows.line(rows.file_line(3)), false), Some((3, Act::Activate(false))));
    }

    #[test]
    fn drive_ready_message_keeps_selected_file_and_scroll() {
        use std::process::Command;
        use std::time::{Duration, Instant};

        // 搜索线程与配置缓存都是进程单例；子进程使用空配置，不读取用户的最近记录。
        const CHILD: &str = "SAVE_SEARCH_TEST_DRIVE_READY";
        if std::env::var_os(CHILD).is_none() {
            let dir = std::env::temp_dir().join(format!("ss-search-window-{}", std::process::id()));
            std::fs::create_dir(&dir).unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "searchwin::tests::drive_ready_message_keeps_selected_file_and_scroll",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("APPDATA", &dir)
                .output()
                .unwrap();
            std::fs::remove_dir_all(dir).unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        fn wait_for_results(count: usize) {
            let until = Instant::now() + Duration::from_secs(5);
            loop {
                unsafe {
                    let mut msg = MSG::default();
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        DispatchMessageW(&msg);
                    }
                }
                if UI.with(|c| c.borrow().as_ref().unwrap().results.len() == count) {
                    return;
                }
                assert!(
                    Instant::now() < until,
                    "timed out waiting for {count} results"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
        }

        let mut c_drive = ss_core::IndexBuilder::new(b'C');
        for i in 0..40 {
            c_drive.push(60 + i, 5, 0, &format!("hit_{i:02}.txt"));
        }
        let mut catalog = Catalog::default();
        catalog.insert_loaded_drive(c_drive.finish(), None);
        catalog.mark_drive_failed('D', String::new());
        catalog.set_drive_progress('D', DriveState::Loading);
        ss_config::update_settings(|s| s.last_scope = "D".into()).unwrap();
        let shared = Arc::new(RwLock::new(Some(catalog)));
        let hwnd = init(shared.clone()).unwrap();
        send(hwnd, WM_APP_INDEX_READY, 0, 0);
        let (edit, combo) = UI.with(|c| {
            let state = c.borrow();
            let u = state.as_ref().unwrap();
            (u.edit, u.combo)
        });
        persist_last_query();
        assert_eq!(ss_config::load_settings().last_scope, "D");
        choose_scope(combo, 0);
        persist_last_query();
        assert!(ss_config::load_settings().last_scope.is_empty());
        set_text(edit, "hit");
        wait_for_results(40);
        let path = UI.with(|c| {
            let mut state = c.borrow_mut();
            let u = state.as_mut().unwrap();
            u.sel = 10;
            u.scroll_y = 120.0;
            u.target_y = 150.0;
            u.results[u.sel as usize].path.clone()
        });

        let mut d_drive = ss_core::IndexBuilder::new(b'D');
        d_drive.push(60, 5, 0, "hit");
        shared
            .write()
            .as_mut()
            .unwrap()
            .insert_loaded_drive(d_drive.finish(), None);
        send(hwnd, WM_APP_INDEX_READY, 0, 0);
        wait_for_results(41);
        UI.with(|c| {
            let state = c.borrow();
            let u = state.as_ref().unwrap();
            assert_eq!(u.results[u.sel as usize].path, path);
            assert_eq!((u.scroll_y, u.target_y), (120.0, 150.0));
        });

        // 先手动切换范围，又收到后台通知。最终结果仍应回到手动查询的首行。
        choose_scope(combo, 1);
        send(hwnd, WM_APP_INDEX_READY, 0, 0);
        wait_for_results(40);
        UI.with(|c| {
            let state = c.borrow();
            let u = state.as_ref().unwrap();
            assert_eq!((u.sel, u.scroll_y, u.target_y), (0, 0.0, 0.0));
        });
        unsafe {
            DestroyWindow(hwnd).unwrap();
        }
    }

    #[test]
    fn pending_drive_preference_survives_hide_and_yields_to_user_choice() {
        let mut wanted = "D".to_owned();
        assert_eq!(
            refresh_scope_choice(&mut wanted, "", &['C'], &[], true),
            (0, true)
        );
        assert_eq!(wanted, "D");
        assert_eq!(
            refresh_scope_choice(&mut wanted, "", &['C', 'D'], &[], false),
            (2, false)
        );
        for explicit in ["C", ""] {
            let mut choice = explicit.to_owned();
            assert!(refresh_scope_choice(&mut choice, explicit, &['C', 'D'], &[], false).1);
            assert_eq!(choice, explicit);
        }
        assert_eq!(
            refresh_scope_choice(&mut wanted, "", &['C'], &[], false),
            (0, true)
        );
        assert!(wanted.is_empty());
    }

    #[test]
    fn directory_group_first_item_anchors_to_header_line() {
        let file = |path: &str| SearchResult {
            path: path.to_owned(),
            name: leaf_of(path).to_owned(),
            is_dir: false,
            match_ranges: Vec::new(),
        };
        let (_, rows) = DirectoryRows::group(vec![
            file(r"E:\甲\a.pdf"),
            file(r"E:\甲\b.pdf"),
            file(r"D:\乙\c.pdf"),
        ]);
        // 第 0 个文件（甲组首项）必须连同其上方第 0 行目录标题一起露头
        assert_eq!(rows.visible_anchor_lines(0), (0, 1));
        // 同组第 2 个文件不需要强拉目录头
        assert_eq!(rows.visible_anchor_lines(1), (2, 2));
        // 乙组首项同样连同其上方第 3 行目录标题一起露头
        assert_eq!(rows.visible_anchor_lines(2), (3, 4));
        assert_eq!(rows.group_item_count(0), 2);
        assert_eq!(rows.group_item_count(3), 1);
    }
}
