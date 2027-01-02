//! 保存/打开对话框下方的目录簿。按来源分节，名称与路径分两行显示。
//!
//! - 自绘双缓冲列表，支持分组底色、滚动和完整路径提示。
//! - 无边框置顶、`WS_EX_NOACTIVATE`（点击不抢对话框焦点）。
//! - 对话框跳转迁至专有 STA 后台线程执行并复用 UIA 对象，彻底避免目标程序卡顿时冻结主线程。

use std::cell::RefCell;
use std::ffi::c_void;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use ss_core::{Category, Scope, SearchRequest, SearchResult};
use ss_shell::NavError;
use ss_ui_model::{
    apply_clipboard_entry, extract_clipboard_local_path, highlight_segments, initial_entries,
    leaf_of, mark_dead, merge_open, moved, popup_group_heads, popup_parent_hints,
    scroll_from_thumb, scroll_thumb, without_loading, EntrySource, ListGeometry, PopupEntry,
    SelMove,
};
use windows::core::{w, PCWSTR, PWSTR};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateRoundRectRgn, DeleteObject, EndPaint, GetMonitorInfoW, InvalidateRect,
    MonitorFromWindow, ScreenToClient, SetBkColor, SetBkMode, SetTextColor, SetWindowRgn,
    DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_PATH_ELLIPSIS, DT_SINGLELINE, DT_VCENTER, HDC,
    HFONT, HGDIOBJ, MONITORINFO, MONITOR_DEFAULTTONEAREST, PAINTSTRUCT, TRANSPARENT,
};
use windows::Win32::Storage::FileSystem::GetDriveTypeW;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{
    InitCommonControlsEx, INITCOMMONCONTROLSEX, ICC_WIN95_CLASSES, TOOLTIPS_CLASSW, TTF_SUBCLASS,
    TTM_ADDTOOLW, TTM_DELTOOLW, TTM_NEWTOOLRECTW, TTM_POP, TTM_SETMAXTIPWIDTH, TTTOOLINFOW,
    TTS_ALWAYSTIP, TTS_NOPREFIX, WM_MOUSELEAVE,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, ReleaseCapture, SetCapture, SetFocus, TrackMouseEvent, UnregisterHotKey,
    MOD_ALT, MOD_NOREPEAT, TME_LEAVE, TRACKMOUSEEVENT, VK_DOWN, VK_ESCAPE, VK_NEXT, VK_PRIOR,
    VK_RETURN, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::paint::{self, measure_in, text as draw_text};
use crate::queue::WorkQueue;
use crate::theme;

const WM_APP_OPEN_FOLDERS: u32 = WM_APP + 20;
const WM_APP_DEAD_PATHS: u32 = WM_APP + 21;
const WM_APP_NAV_DONE: u32 = WM_APP + 22;
const WM_APP_CLIPBOARD_PATH: u32 = WM_APP + 23;
const WM_APP_POPUP_SEARCH_DONE: u32 = WM_APP + 24;
const DRIVE_REMOTE: u32 = 4;
const POPUP_SEARCH_HOTKEY_ID: i32 = 2;
const SEARCH_EDIT_ID: u32 = 201;
const EN_CHANGE: u32 = 0x0300;
const EM_SETCUEBANNER: u32 = 0x1501;
const ES_AUTOHSCROLL: u32 = 0x0080;

/// 原地迷你搜索后台请求：只保留最新一条，新击键立即取消上一次扫描。
struct MiniSearchJob {
    seq: u64,
    popup_hwnd: isize,
    query: String,
    exclude_dirs: Vec<String>,
    hide_system: bool,
}

struct MiniSearchDone {
    seq: u64,
    query: String,
    items: Vec<SearchResult>,
    total_hits: usize,
}

struct MiniSearchState {
    pending: Option<MiniSearchJob>,
    cancel: Arc<AtomicBool>,
}

struct MiniSearchWorker {
    state: Mutex<MiniSearchState>,
    wake: Condvar,
}

static MINI_SEARCH: OnceLock<MiniSearchWorker> = OnceLock::new();

fn query_dirs_for_popup(
    cat: &ss_core::Catalog,
    raw_query: &str,
    exclude_dirs: &[String],
    hide_system: bool,
    cancel: Option<&AtomicBool>,
) -> (Vec<SearchResult>, usize) {
    let dir_query = format!("dir: {}", raw_query.trim());
    let resp = cat.query(&SearchRequest {
        query: &dir_query,
        scope: Scope::All,
        category: Category::Folder,
        limit: 30,
        cancel,
        exclude_dirs,
        hide_system,
    });
    (resp.items, resp.total_hits)
}

fn ensure_mini_search_worker() {
    let worker = MINI_SEARCH.get_or_init(|| MiniSearchWorker {
        state: Mutex::new(MiniSearchState {
            pending: None,
            cancel: Arc::new(AtomicBool::new(false)),
        }),
        wake: Condvar::new(),
    });
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        std::thread::spawn(move || loop {
            let (job, cancel) = {
                let mut st = worker.state.lock().unwrap_or_else(|p| p.into_inner());
                loop {
                    if let Some(job) = st.pending.take() {
                        st.cancel = Arc::new(AtomicBool::new(false));
                        break (job, st.cancel.clone());
                    }
                    st = worker.wake.wait(st).unwrap_or_else(|p| p.into_inner());
                }
            };
            let result = crate::CATALOG.get().and_then(|shared| {
                shared.read().as_ref().map(|cat| {
                    query_dirs_for_popup(
                        cat,
                        &job.query,
                        &job.exclude_dirs,
                        job.hide_system,
                        Some(&cancel),
                    )
                })
            });
            let Some((items, total_hits)) = result else {
                continue;
            };
            if cancel.load(Ordering::Relaxed) {
                continue;
            }
            let payload = Box::into_raw(Box::new(MiniSearchDone {
                seq: job.seq,
                query: job.query,
                items,
                total_hits,
            }));
            let target = HWND(job.popup_hwnd as *mut c_void);
            let posted = unsafe {
                PostMessageW(
                    Some(target),
                    WM_APP_POPUP_SEARCH_DONE,
                    WPARAM(0),
                    LPARAM(payload as isize),
                )
            };
            if posted.is_err() {
                drop(unsafe { Box::from_raw(payload) });
            }
        });
    });
}

fn submit_mini_search(job: Option<MiniSearchJob>) {
    ensure_mini_search_worker();
    let Some(worker) = MINI_SEARCH.get() else {
        return;
    };
    let mut st = worker.state.lock().unwrap_or_else(|p| p.into_inner());
    st.cancel.store(true, Ordering::Relaxed);
    st.pending = job;
    worker.wake.notify_one();
}

const LOADING_TIMER: usize = 1;
/// 读取已打开文件夹超过这个时间就不再显示“正在读取”。
const LOADING_TIMEOUT_MS: u32 = 3000;
/// 同一时间只运行一个资源管理器/路径检测线程。
static READER_RUNNING: AtomicBool = AtomicBool::new(false);
/// 剪贴板感应独立轻量通道：即使慢速网络路径存在性检查尚未结束，也绝不阻塞剪贴板置顶。
static CLIP_RUNNING: AtomicBool = AtomicBool::new(false);

/// 专有 STA 后台导航队列：避免跨进程 UIA 导航卡住主消息循环。
struct NavTask {
    popup_hwnd: isize,
    dialog_hwnd: isize,
    path: String,
}

struct NavOutcome {
    dialog_hwnd: isize,
    path: String,
    result: Result<(), NavError>,
}

static NAV_QUEUE: WorkQueue<NavTask> = WorkQueue::new();
static NAV_STARTED: OnceLock<()> = OnceLock::new();

fn ensure_nav_worker() {
    NAV_STARTED.get_or_init(|| {
        std::thread::spawn(|| {
            let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            loop {
                let task = NAV_QUEUE.pop();
                let dlg = HWND(task.dialog_hwnd as *mut c_void);
                let result = ss_shell::navigate_dialog_checked(dlg, &task.path);
                let payload = Box::into_raw(Box::new(NavOutcome {
                    dialog_hwnd: task.dialog_hwnd,
                    path: task.path,
                    result,
                }));
                let target = HWND(task.popup_hwnd as *mut c_void);
                let posted = unsafe {
                    PostMessageW(
                        Some(target),
                        WM_APP_NAV_DONE,
                        WPARAM(0),
                        LPARAM(payload as isize),
                    )
                };
                if posted.is_err() {
                    drop(unsafe { Box::from_raw(payload) });
                }
            }
        });
    });
}

/// 逻辑尺寸（96 DPI，紧凑型 FlClash 单色分组白卡）。
const ITEM_H: i32 = 39;
const GROUP_H: i32 = 24;
const INSET: i32 = 8;
const HEAD_H: i32 = 24;
const SEARCH_BAR_H: i32 = 30;
const NOTICE_H: i32 = 26;
const MAX_WIDTH: i32 = 520;
const MAX_VISIBLE_ROWS: i32 = 6;
const IDM_FAV: u32 = 1;

mod st {
    pub const WS_POPUP: u32 = 0x8000_0000;
    pub const WS_CHILD: u32 = 0x4000_0000;
    pub const WS_CLIPCHILDREN: u32 = 0x0200_0000;
    pub const WS_EX_TOPMOST: u32 = 0x0000_0008;
    pub const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
    pub const WS_EX_NOACTIVATE: u32 = 0x0800_0000;
}

struct Popup {
    hwnd: HWND,
    dialog: HWND,
    search_edit: HWND,
    search_open: bool,
    search_btn_rc: RECT,
    search_btn_hover: bool,
    search_query: String,
    search_results: Vec<SearchResult>,
    search_total_hits: usize,
    search_sel: i32,
    search_seq: u64,
    hotkey_registered: bool,
    entries: Vec<PopupEntry>,
    pending_entries: Option<Vec<PopupEntry>>,
    group_heads: [i32; 4],
    parent_hints: Vec<String>,
    /// 上次读到的已打开文件夹，下次显示时先用它，避免列表跳动。
    open_cache: Vec<String>,
    /// 当前对话期感应到的剪贴板本机目录路径。
    clipboard_cache: Option<String>,
    colors: ss_config::PopupColors,
    tooltip: HWND,
    /// 系统提示框引用这些 UTF-16 缓冲；删除工具后才能释放。
    tooltip_text: Vec<Vec<u16>>,
    /// 跳转失败提示，显示在列表上方。
    notice: Option<String>,
    font_name: HFONT,
    font_path: HFONT,
    font_group: HFONT,
    font_title: HFONT,
    item_h: i32,
    dpi: i32,
    rounded_by_system: bool,
    scroll_y: f32,
    hover: i32,
    active: i32,
    pressed_path: Option<String>,
    drag_grab: Option<i32>,
}

impl Popup {
    /// 后台状态更新基于最近一次快照，避免覆盖为了鼠标交互而延迟显示的目录。
    fn latest_entries(&self) -> &[PopupEntry] {
        self.pending_entries.as_deref().unwrap_or(&self.entries)
    }

    /// 当前列表区是否正在展示原地迷你搜索结果。
    fn showing_search(&self) -> bool {
        self.search_open && !self.search_query.trim().is_empty()
    }
}

thread_local! {
    static POPUP: RefCell<Option<Popup>> = const { RefCell::new(None) };
}

fn send(hwnd: HWND, msg: u32, w: usize, l: isize) -> isize {
    unsafe { SendMessageW(hwnd, msg, Some(WPARAM(w)), Some(LPARAM(l))).0 }
}

fn sc(v: i32) -> i32 {
    let dpi = POPUP.with(|c| c.borrow().as_ref().map(|p| p.dpi).unwrap_or(96));
    v * dpi / 96
}

fn make_fonts(dpi: i32) -> (HFONT, HFONT, HFONT, HFONT) {
    let s = |v: i32| v * dpi / 96;
    unsafe {
        (
            paint::ui_font(s(13), 600),
            paint::ui_font(s(11), 400),
            paint::ui_font(s(11), 600),
            paint::heading_font(s(13), 700),
        )
    }
}

pub fn init() -> windows::core::Result<()> {
    ensure_nav_worker();
    ensure_mini_search_worker();
    unsafe {
        let hinstance = HINSTANCE(GetModuleHandleW(None)?.0);
        let class = w!("SaveSearchDlgPopup");
        let wc = WNDCLASSW {
            style: CS_DROPSHADOW,
            lpfnWndProc: Some(wndproc),
            hInstance: hinstance,
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        };
        RegisterClassW(&wc);

        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(st::WS_EX_TOPMOST | st::WS_EX_TOOLWINDOW | st::WS_EX_NOACTIVATE),
            class,
            w!(""),
            WINDOW_STYLE(st::WS_POPUP | st::WS_CLIPCHILDREN),
            0,
            0,
            340,
            180,
            None,
            None,
            Some(hinstance),
            None,
        )?;

        let raw_dpi = GetDpiForWindow(hwnd).max(96) as i32;
        let dpi = theme::scaled_dpi(raw_dpi, ss_config::load_settings().ui_density);
        let (font_name, font_path, font_group, font_title) = make_fonts(dpi);
        let search_edit = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("EDIT"),
            w!(""),
            WINDOW_STYLE(st::WS_CHILD | ES_AUTOHSCROLL),
            0,
            0,
            0,
            0,
            Some(hwnd),
            Some(HMENU(SEARCH_EDIT_ID as usize as *mut c_void)),
            Some(hinstance),
            None,
        )?;
        send(search_edit, WM_SETFONT, font_name.0 as usize, 1);
        let cue = crate::wide("搜索目录名、案卷号或拼音首字母（回车跳转）…");
        send(search_edit, EM_SETCUEBANNER, 1, cue.as_ptr() as isize);

        let _ = InitCommonControlsEx(&INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_WIN95_CLASSES,
        });
        let tooltip = CreateWindowExW(
            WINDOW_EX_STYLE(st::WS_EX_TOPMOST | st::WS_EX_NOACTIVATE),
            TOOLTIPS_CLASSW,
            PCWSTR::null(),
            WINDOW_STYLE(st::WS_POPUP | TTS_ALWAYSTIP | TTS_NOPREFIX),
            0,
            0,
            0,
            0,
            Some(hwnd),
            None,
            Some(hinstance),
            None,
        )?;
        send(tooltip, TTM_SETMAXTIPWIDTH, 0, (dpi * MAX_WIDTH / 96) as isize);

        let rounded_by_system = theme::round_corners(hwnd);
        POPUP.with(|c| {
            *c.borrow_mut() = Some(Popup {
                hwnd,
                dialog: HWND(std::ptr::null_mut()),
                search_edit,
                search_open: false,
                search_btn_rc: RECT::default(),
                search_btn_hover: false,
                search_query: String::new(),
                search_results: Vec::new(),
                search_total_hits: 0,
                search_sel: 0,
                search_seq: 0,
                hotkey_registered: false,
                entries: Vec::new(),
                pending_entries: None,
                group_heads: [-1; 4],
                parent_hints: Vec::new(),
                open_cache: Vec::new(),
                clipboard_cache: None,
                colors: ss_config::PopupColors::default(),
                tooltip,
                tooltip_text: Vec::new(),
                notice: None,
                font_name,
                font_path,
                font_group,
                font_title,
                item_h: dpi * ITEM_H / 96,
                dpi,
                rounded_by_system,
                scroll_y: 0.0,
                hover: -1,
                active: -1,
                pressed_path: None,
                drag_grab: None,
            });
        });
        Ok(())
    }
}

fn popup_hwnd() -> Option<HWND> {
    POPUP.with(|c| c.borrow().as_ref().map(|p| p.hwnd))
}

/// 计算列表区（扣除顶栏、可选迷你搜索框与错误提示后的客户区矩形）。
fn list_area(hwnd: HWND) -> RECT {
    let mut rc = RECT::default();
    let _ = unsafe { GetClientRect(hwnd, &mut rc) };
    let inset = sc(INSET);
    let head = sc(HEAD_H);
    let (search_h, notice) = POPUP.with(|c| {
        c.borrow().as_ref().map_or((0, 0), |p| {
            (
                if p.search_open { sc(SEARCH_BAR_H + 6) } else { 0 },
                if p.notice.is_some() { sc(NOTICE_H + 4) } else { 0 },
            )
        })
    });
    RECT {
        left: inset,
        top: inset + head + search_h + notice,
        right: (rc.right - inset).max(inset),
        bottom: (rc.bottom - inset).max(inset + head + search_h + notice),
    }
}

fn search_box_rect(hwnd: HWND) -> RECT {
    let mut rc = RECT::default();
    let _ = unsafe { GetClientRect(hwnd, &mut rc) };
    let inset = sc(INSET);
    let top = inset + sc(HEAD_H + 3);
    RECT {
        left: inset,
        top,
        right: (rc.right - inset).max(inset),
        bottom: top + sc(SEARCH_BAR_H),
    }
}

fn layout_search_edit(hwnd: HWND) {
    let Some((edit, open)) = POPUP.with(|c| c.borrow().as_ref().map(|p| (p.search_edit, p.search_open)))
    else {
        return;
    };
    unsafe {
        if !open {
            let _ = ShowWindow(edit, SW_HIDE);
            return;
        }
        let box_rc = search_box_rect(hwnd);
        let pad_x = sc(10);
        let edit_h = sc(18);
        let top = box_rc.top + ((box_rc.bottom - box_rc.top - edit_h) / 2).max(2);
        let w = (box_rc.right - box_rc.left - pad_x * 2).max(20);
        let _ = MoveWindow(edit, box_rc.left + pad_x, top, w, edit_h, true);
        let _ = ShowWindow(edit, SW_SHOW);
    }
}

fn set_activatable(hwnd: HWND, activatable: bool) {
    unsafe {
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        let next = if activatable {
            ex & !st::WS_EX_NOACTIVATE
        } else {
            ex | st::WS_EX_NOACTIVATE
        };
        if next != ex {
            let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next as isize);
        }
    }
}

fn get_edit_text(edit: HWND) -> String {
    let len = send(edit, WM_GETTEXTLENGTH, 0, 0) as usize;
    if len == 0 {
        return String::new();
    }
    let mut buf = vec![0u16; len + 1];
    let n = send(edit, WM_GETTEXT, buf.len(), buf.as_mut_ptr() as isize) as usize;
    String::from_utf16_lossy(&buf[..n.min(buf.len())])
}

fn open_mini_search() {
    let Some((hwnd, edit)) = POPUP.with(|c| {
        let mut b = c.borrow_mut();
        let p = b.as_mut()?;
        if p.dialog.0.is_null() {
            return None;
        }
        p.search_open = true;
        p.search_query.clear();
        p.search_results.clear();
        p.search_total_hits = 0;
        p.search_sel = 0;
        p.scroll_y = 0.0;
        p.hover = -1;
        Some((p.hwnd, p.search_edit))
    }) else {
        return;
    };
    set_activatable(hwnd, true);
    let empty = crate::wide("");
    send(edit, WM_SETTEXT, 0, empty.as_ptr() as isize);
    relayout();
    layout_search_edit(hwnd);
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(Some(edit));
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

fn sync_popup_hotkey(hwnd: HWND, want: bool) {
    let already = POPUP.with(|c| c.borrow().as_ref().is_some_and(|p| p.hotkey_registered));
    if want == already {
        return;
    }
    let next = if want {
        unsafe {
            RegisterHotKey(
                Some(hwnd),
                POPUP_SEARCH_HOTKEY_ID,
                MOD_ALT | MOD_NOREPEAT,
                u32::from(b'Q'),
            )
            .is_ok()
        }
    } else {
        unsafe {
            let _ = UnregisterHotKey(Some(hwnd), POPUP_SEARCH_HOTKEY_ID);
        }
        false
    };
    POPUP.with(|c| {
        if let Some(p) = c.borrow_mut().as_mut() {
            p.hotkey_registered = next;
        }
    });
}

fn close_mini_search(restore_dialog_focus: bool) {
    submit_mini_search(None);
    let Some((hwnd, edit, dialog, was_open)) = POPUP.with(|c| {
        let mut b = c.borrow_mut();
        let p = b.as_mut()?;
        let was_open = p.search_open;
        p.search_open = false;
        p.search_query.clear();
        p.search_results.clear();
        p.search_total_hits = 0;
        p.search_sel = 0;
        p.scroll_y = 0.0;
        p.hover = -1;
        Some((p.hwnd, p.search_edit, p.dialog, was_open))
    }) else {
        return;
    };
    if !was_open {
        return;
    }
    let empty = crate::wide("");
    send(edit, WM_SETTEXT, 0, empty.as_ptr() as isize);
    unsafe {
        let _ = ShowWindow(edit, SW_HIDE);
    }
    set_activatable(hwnd, false);
    flush_idle_entries();
    rebuild_tooltips();
    relayout();
    if restore_dialog_focus && !dialog.0.is_null() {
        unsafe {
            let _ = SetForegroundWindow(dialog);
        }
    }
    let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
}

/// 响应浮窗专属快捷键（`Alt+Q` 展开/收起原地迷你搜索）。
pub fn on_hotkey(id: i32) {
    if id != POPUP_SEARCH_HOTKEY_ID {
        return;
    }
    let Some((hwnd, dlg, is_open)) = POPUP.with(|c| {
        c.borrow()
            .as_ref()
            .map(|p| (p.hwnd, p.dialog, p.search_open))
    }) else {
        return;
    };
    let visible = unsafe { IsWindowVisible(hwnd).as_bool() };
    let valid_dlg = !dlg.0.is_null() && unsafe { IsWindow(Some(dlg)).as_bool() };
    if !visible || !valid_dlg {
        sync_popup_hotkey(hwnd, false);
        return;
    }
    if is_open {
        close_mini_search(true);
    } else {
        open_mini_search();
    }
}

fn on_search_edit_changed() {
    let Some((hwnd, edit)) =
        POPUP.with(|c| c.borrow().as_ref().map(|p| (p.hwnd, p.search_edit)))
    else {
        return;
    };
    let raw = get_edit_text(edit);
    let trimmed = raw.trim().to_string();
    let seq = POPUP.with(|c| {
        let mut b = c.borrow_mut();
        let Some(p) = b.as_mut() else { return 0 };
        p.search_query = raw.clone();
        p.search_seq = p.search_seq.wrapping_add(1);
        p.scroll_y = 0.0;
        p.search_sel = 0;
        if trimmed.is_empty() {
            p.search_results.clear();
            p.search_total_hits = 0;
        }
        p.search_seq
    });
    if trimmed.is_empty() {
        submit_mini_search(None);
        rebuild_tooltips();
        relayout();
        let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
        return;
    }
    let s = ss_config::load_settings();
    submit_mini_search(Some(MiniSearchJob {
        seq,
        popup_hwnd: hwnd.0 as isize,
        query: trimmed,
        exclude_dirs: s.exclude_dirs,
        hide_system: s.hide_system,
    }));
}

fn on_mini_search_done(done: MiniSearchDone) {
    let Some(hwnd) = popup_hwnd() else {
        return;
    };
    let accepted = POPUP.with(|c| {
        let mut b = c.borrow_mut();
        let Some(p) = b.as_mut() else { return false };
        if !p.search_open || done.seq != p.search_seq || p.search_query.trim() != done.query {
            return false;
        }
        p.search_results = done.items;
        p.search_total_hits = done.total_hits;
        p.search_sel = 0;
        p.scroll_y = 0.0;
        p.hover = -1;
        true
    });
    if accepted {
        rebuild_tooltips();
        relayout();
        let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
    }
}

fn jump_to_path_and_close_search(path: String) {
    let Some((hwnd, dialog)) =
        POPUP.with(|c| c.borrow().as_ref().map(|p| (p.hwnd, p.dialog)))
    else {
        return;
    };
    if dialog.0.is_null() || path.is_empty() {
        return;
    }
    close_mini_search(true);
    NAV_QUEUE.push(NavTask {
        popup_hwnd: hwnd.0 as isize,
        dialog_hwnd: dialog.0 as isize,
        path,
    });
}

/// 在主消息循环中拦截迷你搜索输入框的方向键、回车直跳与 Esc 收起。
pub fn pretranslate(msg: &MSG) -> bool {
    let Some((hwnd, edit, open, showing_search)) = POPUP.with(|c| {
        c.borrow()
            .as_ref()
            .map(|p| (p.hwnd, p.search_edit, p.search_open, p.showing_search()))
    }) else {
        return false;
    };
    if !open {
        return false;
    }
    if msg.message == WM_MOUSEWHEEL {
        let under = unsafe { WindowFromPoint(msg.pt) };
        if under == hwnd || under == edit {
            unsafe {
                let _ = SendMessageW(hwnd, WM_MOUSEWHEEL, Some(msg.wParam), Some(msg.lParam));
            }
            return true;
        }
        return false;
    }
    if msg.message != WM_KEYDOWN || msg.hwnd != edit {
        return false;
    }
    let vk = (msg.wParam.0 as u32) as u16;
    if vk == VK_ESCAPE.0 {
        close_mini_search(true);
        return true;
    }
    if vk == VK_RETURN.0 {
        let target = POPUP.with(|c| {
            let b = c.borrow();
            let p = b.as_ref()?;
            if p.showing_search() {
                usize::try_from(p.search_sel)
                    .ok()
                    .and_then(|i| p.search_results.get(i))
                    .map(|r| r.path.clone())
            } else {
                p.entries
                    .iter()
                    .find(|e| e.source != EntrySource::Loading && !e.dead && !e.path.is_empty())
                    .map(|e| e.path.clone())
            }
        });
        if let Some(path) = target {
            jump_to_path_and_close_search(path);
        }
        return true;
    }
    if !showing_search {
        return false;
    }
    let how = if vk == VK_DOWN.0 {
        SelMove::Down
    } else if vk == VK_UP.0 {
        SelMove::Up
    } else if vk == VK_NEXT.0 {
        SelMove::PageDown
    } else if vk == VK_PRIOR.0 {
        SelMove::PageUp
    } else {
        return false;
    };
    let g = list_geometry(hwnd);
    let changed = POPUP.with(|c| {
        let mut b = c.borrow_mut();
        let Some(p) = b.as_mut() else { return false };
        let count = p.search_results.len() as i32;
        let Some(next) = moved(p.search_sel, how, count, g.page()) else {
            return false;
        };
        if next == p.search_sel {
            return false;
        }
        p.search_sel = next;
        p.scroll_y = g.ensure_visible(next, p.scroll_y);
        true
    });
    if changed {
        let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
    }
    true
}

fn list_geometry(hwnd: HWND) -> ListGeometry<4> {
    let area = list_area(hwnd);
    POPUP.with(|c| {
        c.borrow()
            .as_ref()
            .map(|p| {
                if p.showing_search() {
                    let count = (p.search_results.len() as i32).max(1);
                    ListGeometry {
                        heads: [0, -1, -1, -1],
                        header_h: GROUP_H * p.dpi / 96,
                        ..ListGeometry::plain(count, p.item_h, area.bottom - area.top)
                    }
                } else {
                    ListGeometry {
                        heads: p.group_heads,
                        header_h: GROUP_H * p.dpi / 96,
                        ..ListGeometry::plain(
                            p.entries.len() as i32,
                            p.item_h,
                            area.bottom - area.top,
                        )
                    }
                }
            })
            .unwrap_or(ListGeometry::plain(0, ITEM_H, 0))
    })
}

fn index_at_point(hwnd: HWND, x: i32, y: i32) -> i32 {
    let area = list_area(hwnd);
    let geom = list_geometry(hwnd);
    let right = if geom.max_scroll() > 0.0 { area.right - sc(12) } else { area.right };
    if x < area.left || x >= right || y < area.top || y >= area.bottom {
        return -1;
    }
    let scroll_y = POPUP.with(|c| c.borrow().as_ref().map_or(0.0, |p| p.scroll_y));
    geom.index_at(y - area.top, scroll_y).unwrap_or(-1)
}

/// 每行注册独立提示区域，悬停可查看完整名称与路径（同步适配常规目录簿与原地迷你搜索模式）。
fn rebuild_tooltips() {
    let Some((tooltip, hwnd, old_count, items)) = POPUP.with(|c| {
        c.borrow().as_ref().map(|p| {
            let items: Vec<(String, String)> = if p.showing_search() {
                p.search_results
                    .iter()
                    .map(|r| (r.name.clone(), r.path.clone()))
                    .collect()
            } else {
                p.entries
                    .iter()
                    .map(|e| (leaf_of(&e.path).to_string(), e.path.clone()))
                    .collect()
            };
            (p.tooltip, p.hwnd, p.tooltip_text.len(), items)
        })
    }) else {
        return;
    };
    send(tooltip, TTM_POP, 0, 0);
    for i in 0..old_count {
        let tool = TTTOOLINFOW {
            cbSize: std::mem::size_of::<TTTOOLINFOW>() as u32,
            hwnd,
            uId: i + 1,
            ..Default::default()
        };
        send(tooltip, TTM_DELTOOLW, 0, &tool as *const _ as isize);
    }
    let tools = POPUP.with(|c| {
        let mut b = c.borrow_mut();
        let Some(p) = b.as_mut() else {
            return Vec::new();
        };
        p.tooltip_text = items
            .iter()
            .map(|(name, path)| crate::wide(&format!("{name}\n{path}")))
            .collect();
        p.tooltip_text
            .iter_mut()
            .enumerate()
            .filter(|(i, _)| !items[*i].1.is_empty())
            .map(|(i, text)| TTTOOLINFOW {
                cbSize: std::mem::size_of::<TTTOOLINFOW>() as u32,
                uFlags: TTF_SUBCLASS,
                hwnd,
                uId: i + 1,
                lpszText: PWSTR(text.as_mut_ptr()),
                ..Default::default()
            })
            .collect::<Vec<_>>()
    });
    for tool in tools {
        send(tooltip, TTM_ADDTOOLW, 0, &tool as *const _ as isize);
    }
    update_tooltip_rects();
}

fn update_tooltip_rects() {
    let Some((tooltip, hwnd, count, scroll_y)) = POPUP.with(|c| {
        c.borrow()
            .as_ref()
            .map(|p| (p.tooltip, p.hwnd, p.tooltip_text.len(), p.scroll_y))
    }) else {
        return;
    };
    let area = list_area(hwnd);
    let geom = list_geometry(hwnd);
    let right = if geom.max_scroll() > 0.0 { area.right - sc(12) } else { area.right };
    let sy = scroll_y as i32;
    for i in 0..count {
        let top = area.top + geom.row_top(i as i32) - sy;
        let bottom = top + geom.item_h;
        let rect = if bottom <= area.top || top >= area.bottom {
            RECT::default()
        } else {
            RECT {
                left: area.left,
                top: top.max(area.top),
                right,
                bottom: bottom.min(area.bottom),
            }
        };
        let tool = TTTOOLINFOW {
            cbSize: std::mem::size_of::<TTTOOLINFOW>() as u32,
            hwnd,
            uId: i + 1,
            rect,
            ..Default::default()
        };
        send(tooltip, TTM_NEWTOOLRECTW, 0, &tool as *const _ as isize);
    }
}

fn set_entries(entries: Vec<PopupEntry>) {
    let Some(hwnd) = popup_hwnd() else {
        return;
    };
    let changed = POPUP.with(|c| {
        let mut b = c.borrow_mut();
        let Some(p) = b.as_mut() else {
            return false;
        };
        let reordered = p.entries.len() != entries.len() || p.entries.iter().zip(&entries)
            .any(|(a, b)| a.source != b.source || a.path != b.path);
        if reordered && (p.hover >= 0 || p.pressed_path.is_some() || p.drag_grab.is_some()) {
            // 后台读出的新分组会推移鼠标下方的目录，交互结束后再切换布局。
            for e in &mut p.entries {
                if let Some(updated) = entries.iter().find(|new| new.path == e.path) {
                    e.dead = updated.dead;
                }
            }
            p.pending_entries = Some(entries);
            unsafe { let _ = InvalidateRect(Some(hwnd), None, false); }
            return false;
        }
        p.pending_entries = None;
        if p.entries == entries {
            return false;
        }
        if reordered {
            p.active = usize::try_from(p.active).ok().and_then(|i| p.entries.get(i))
                .and_then(|old| entries.iter().position(|new| old.path.eq_ignore_ascii_case(&new.path)))
                .map_or(-1, |i| i as i32);
            p.group_heads = popup_group_heads(&entries);
            p.parent_hints = popup_parent_hints(&entries);
        }
        p.entries = entries;
        true
    });
    if !changed {
        return;
    }
    clamp_scroll(hwnd);
    rebuild_tooltips();
    let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
}

fn flush_idle_entries() {
    let pending = POPUP.with(|c| c.borrow_mut().as_mut().and_then(|p| {
        if p.hover < 0 && p.pressed_path.is_none() && p.drag_grab.is_none() {
            p.pending_entries.take()
        } else { None }
    }));
    if let Some(entries) = pending {
        set_entries(entries);
        relayout();
    }
}

fn clamp_scroll(hwnd: HWND) {
    let max_s = list_geometry(hwnd).max_scroll();
    POPUP.with(|c| {
        if let Some(p) = c.borrow_mut().as_mut() {
            p.scroll_y = p.scroll_y.clamp(0.0, max_s);
        }
    });
}

/// 在 `dialog` 下方显示浮窗。收藏和最近位置立即显示，已打开文件夹和存在性在后台读取。
pub fn show_for(dialog: HWND) {
    let Some(hwnd) = popup_hwnd() else {
        return;
    };
    let s = ss_config::load_settings();
    apply_density(s.ui_density);
    let (same_dialog, open_cache, clipboard_cache, old_entries) = POPUP.with(|c| {
        c.borrow()
            .as_ref()
            .map_or((false, Vec::new(), None, Vec::new()), |p| {
                (
                    p.dialog == dialog,
                    p.open_cache.clone(),
                    p.clipboard_cache.clone(),
                    p.latest_entries().to_vec(),
                )
            })
    });
    let favorites = if s.popup_show_favorites {
        ss_config::favorites()
    } else {
        Vec::new()
    };
    let recent = if s.popup_show_recent {
        ss_config::recent()
    } else {
        Vec::new()
    };
    let open = if s.popup_show_open {
        open_cache
    } else {
        Vec::new()
    };
    let started = start_reader(hwnd, s.popup_show_open, &favorites, &recent);
    let loading = started && s.popup_show_open && !same_dialog;
    let mut entries = initial_entries(&favorites, &recent, &open, loading);
    if same_dialog {
        entries = apply_clipboard_entry(&entries, clipboard_cache.as_deref());
    }
    let dead: Vec<String> = old_entries
        .iter()
        .filter(|e| e.dead)
        .map(|e| e.path.clone())
        .collect();
    mark_dead(&mut entries, &dead);
    if entries.is_empty() && !started {
        hide();
        return;
    }
    // 若用户从迷你搜索点回文件对话框本身，收起迷你搜索并恢复无焦点浮窗
    if POPUP.with(|c| c.borrow().as_ref().is_some_and(|p| p.search_open)) {
        close_mini_search(false);
    }
    POPUP.with(|c| {
        if let Some(p) = c.borrow_mut().as_mut() {
            p.dialog = dialog;
            p.colors = s.popup_colors;
            if !same_dialog {
                p.clipboard_cache = None;
                p.notice = None;
                p.scroll_y = 0.0;
                p.hover = -1;
                p.active = -1;
                p.pressed_path = None;
                p.drag_grab = None;
                p.pending_entries = None;
            }
        }
    });
    if entries.is_empty() {
        return;
    }
    set_entries(entries);
    reposition(dialog, hwnd);
    unsafe {
        if loading {
            SetTimer(Some(hwnd), LOADING_TIMER, LOADING_TIMEOUT_MS, None);
        }
        let _ = ShowWindow(hwnd, SW_SHOWNA);
    }
    sync_popup_hotkey(hwnd, true);
}

fn post_paths(hwnd: isize, msg: u32, paths: Vec<String>) {
    let raw = Box::into_raw(Box::new(paths));
    let target = HWND(hwnd as *mut c_void);
    let posted = unsafe { PostMessageW(Some(target), msg, WPARAM(0), LPARAM(raw as isize)) };
    if posted.is_err() {
        drop(unsafe { Box::from_raw(raw) });
    }
}

fn post_clipboard_path(hwnd: isize, path: Option<String>) {
    let raw = Box::into_raw(Box::new(path));
    let target = HWND(hwnd as *mut c_void);
    let posted =
        unsafe { PostMessageW(Some(target), WM_APP_CLIPBOARD_PATH, WPARAM(0), LPARAM(raw as isize)) };
    if posted.is_err() {
        drop(unsafe { Box::from_raw(raw) });
    }
}

/// 在后台线程解析剪贴板中的本机目录路径（若为已存在文件则取其父目录；跳过网络映射盘防卡顿）。
fn resolve_clipboard_local_dir() -> Option<String> {
    let raw = ss_shell::read_clipboard_raw_path()?;
    resolve_local_dir_from_raw(&raw)
}

fn resolve_local_dir_from_raw(raw: &str) -> Option<String> {
    let cand = extract_clipboard_local_path(raw)?;
    let root = format!("{}:\\", cand.as_bytes()[0] as char);
    let root_w = crate::wide(&root);
    let dtype = unsafe { GetDriveTypeW(PCWSTR(root_w.as_ptr())) };
    if dtype == DRIVE_REMOTE {
        return None;
    }
    let meta = std::fs::metadata(&cand).ok()?;
    if meta.is_dir() {
        Some(cand)
    } else if meta.is_file() {
        Path::new(&cand)
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .filter(|p| !p.is_empty())
    } else {
        None
    }
}

fn spawn_clipboard_reader(hwnd_raw: isize) {
    if CLIP_RUNNING.swap(true, Ordering::AcqRel) {
        return;
    }
    std::thread::spawn(move || {
        let clip_dir = resolve_clipboard_local_dir();
        post_clipboard_path(hwnd_raw, clip_dir);
        CLIP_RUNNING.store(false, Ordering::Release);
    });
}

fn start_reader(hwnd: HWND, read_open: bool, favorites: &[String], recent: &[String]) -> bool {
    let hwnd_raw = hwnd.0 as isize;
    // 独立极速剪贴板通道：即使上次死链检测仍在阻塞 SMB，也秒级响应新复制的本机路径
    spawn_clipboard_reader(hwnd_raw);
    if READER_RUNNING.swap(true, Ordering::AcqRel) {
        return false;
    }
    let mut check: Vec<String> = favorites.iter().chain(recent).cloned().collect();
    std::thread::spawn(move || {
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if read_open {
            let open: Vec<String> = ss_shell::enumerate_open_folders_by_z_order()
                .into_iter()
                .map(|f| f.path)
                .collect();
            check.extend(open.iter().cloned());
            post_paths(hwnd_raw, WM_APP_OPEN_FOLDERS, open);
        }
        // 网络路径可能很慢，放在最后，不影响已打开文件夹的显示
        let dead: Vec<String> = check
            .into_iter()
            .filter(|p| !Path::new(p).exists())
            .collect();
        post_paths(hwnd_raw, WM_APP_DEAD_PATHS, dead);
        READER_RUNNING.store(false, Ordering::Release);
    });
    true
}

fn on_clipboard_path(clip: Option<String>) {
    let s = ss_config::load_settings();
    let favorites = if s.popup_show_favorites {
        ss_config::favorites()
    } else {
        Vec::new()
    };
    let recent = if s.popup_show_recent {
        ss_config::recent()
    } else {
        Vec::new()
    };
    let updated = POPUP.with(|c| {
        c.borrow_mut().as_mut().map(|p| {
            p.clipboard_cache = clip.clone();
            let has_loading = p
                .latest_entries()
                .iter()
                .any(|e| e.source == EntrySource::Loading);
            let visible_open = if s.popup_show_open {
                p.open_cache.as_slice()
            } else {
                &[]
            };
            let mut base = initial_entries(&favorites, &recent, visible_open, has_loading);
            let dead: Vec<String> = p
                .latest_entries()
                .iter()
                .filter(|e| e.dead)
                .map(|e| e.path.clone())
                .collect();
            mark_dead(&mut base, &dead);
            apply_clipboard_entry(&base, clip.as_deref())
        })
    });
    let Some(updated) = updated else {
        return;
    };
    if updated.is_empty() {
        hide();
        return;
    }
    set_entries(updated);
    relayout();
    if let Some(hwnd) = popup_hwnd() {
        if current_dialog().is_some() {
            unsafe {
                let _ = ShowWindow(hwnd, SW_SHOWNA);
            }
            sync_popup_hotkey(hwnd, true);
        }
    }
}

fn on_open_folders(open: Vec<String>) {
    let s = ss_config::load_settings();
    let favorites = if s.popup_show_favorites {
        ss_config::favorites()
    } else {
        Vec::new()
    };
    let recent = if s.popup_show_recent {
        ss_config::recent()
    } else {
        Vec::new()
    };
    let merged = POPUP.with(|c| {
        c.borrow_mut().as_mut().map(|p| {
            p.open_cache = open.clone();
            let visible_open = if s.popup_show_open {
                open.as_slice()
            } else {
                &[]
            };
            let base = merge_open(p.latest_entries(), visible_open, &favorites, &recent);
            apply_clipboard_entry(&base, p.clipboard_cache.as_deref())
        })
    });
    let Some(merged) = merged else {
        return;
    };
    if merged.is_empty() {
        hide();
        return;
    }
    set_entries(merged);
    relayout();
    if let Some(hwnd) = popup_hwnd() {
        if current_dialog().is_some() {
            unsafe {
                let _ = ShowWindow(hwnd, SW_SHOWNA);
            }
            sync_popup_hotkey(hwnd, true);
        }
    }
}

fn on_dead_paths(dead: Vec<String>) {
    let updated = POPUP.with(|c| {
        c.borrow().as_ref().map(|p| {
            let mut e = p.latest_entries().to_vec();
            mark_dead(&mut e, &dead);
            e
        })
    });
    if let Some(updated) = updated {
        set_entries(updated);
    }
}

fn on_nav_done(outcome: NavOutcome) {
    let same_dlg = POPUP.with(|c| {
        c.borrow()
            .as_ref()
            .is_some_and(|p| p.dialog.0 as isize == outcome.dialog_hwnd)
    });
    if !same_dlg {
        return;
    }
    match outcome.result {
        Ok(()) => {
            set_notice(None);
            ss_config::record_recent(&outcome.path);
            crate::searchwin::refresh_home_if_empty();
        }
        Err(e) => {
            if matches!(e, NavError::DirectoryNotFound) {
                let updated = POPUP.with(|c| {
                    c.borrow().as_ref().map(|p| {
                        let mut list = p.latest_entries().to_vec();
                        for item in &mut list {
                            if item.path.eq_ignore_ascii_case(&outcome.path) {
                                item.dead = true;
                            }
                        }
                        list
                    })
                });
                if let Some(updated) = updated {
                    set_entries(updated);
                }
            }
            set_notice(Some(nav_error_text(&e)));
        }
    }
}

unsafe fn apply_effective_dpi(dpi: i32) {
    let same = POPUP.with(|c| c.borrow().as_ref().is_some_and(|p| p.dpi == dpi));
    if same {
        return;
    }
    let (font_name, font_path, font_group, font_title) = make_fonts(dpi);
    let item_h = dpi * ITEM_H / 96;
    let old = POPUP.with(|c| {
        c.borrow_mut().as_mut().map(|p| {
            let old = [p.font_name, p.font_path, p.font_group, p.font_title];
            let old_dpi = p.dpi.max(1);
            p.font_name = font_name;
            p.font_path = font_path;
            p.font_group = font_group;
            p.font_title = font_title;
            p.item_h = item_h;
            p.scroll_y = p.scroll_y * dpi as f32 / old_dpi as f32;
            p.dpi = dpi;
            old
        })
    });
    for f in old.into_iter().flatten() {
        let _ = DeleteObject(HGDIOBJ(f.0));
    }
    if let Some((tip, edit, fn_name)) =
        POPUP.with(|c| c.borrow().as_ref().map(|p| (p.tooltip, p.search_edit, p.font_name)))
    {
        send(tip, TTM_SETMAXTIPWIDTH, 0, (dpi * MAX_WIDTH / 96) as isize);
        send(edit, WM_SETFONT, fn_name.0 as usize, 1);
    }
    relayout();
}

/// 切换界面风格（常规 / 紧凑）时实时同步浮窗字号、行高与尺寸。
pub fn apply_density(density: ss_config::UiDensity) {
    let Some(hwnd) = popup_hwnd() else {
        return;
    };
    unsafe {
        let raw_dpi = GetDpiForWindow(hwnd).max(96) as i32;
        apply_effective_dpi(theme::scaled_dpi(raw_dpi, density));
    }
}

fn relayout() {
    let Some(dialog) = current_dialog() else {
        return;
    };
    if let Some(hwnd) = popup_hwnd() {
        reposition(dialog, hwnd);
    }
}

fn reposition(dialog: HWND, hwnd: HWND) {
    unsafe {
        let mut r = RECT::default();
        if GetWindowRect(dialog, &mut r).is_err() {
            return;
        }
        let (has_notice, search_open, by_system) = POPUP.with(|c| {
            c.borrow()
                .as_ref()
                .map(|p| (p.notice.is_some(), p.search_open, p.rounded_by_system))
                .unwrap_or_default()
        });
        let mut w = (r.right - r.left).clamp(sc(300), sc(MAX_WIDTH));
        let search_h = if search_open { sc(SEARCH_BAR_H + 6) } else { 0 };
        let notice_h = if has_notice { sc(NOTICE_H + 4) } else { 0 };
        let inset = sc(INSET);
        let head_h = sc(HEAD_H);
        let geom = list_geometry(hwnd);
        let rows = geom.count.clamp(1, MAX_VISIBLE_ROWS);
        let chrome_h = inset * 2 + head_h + search_h + notice_h;
        let through_row = |n| chrome_h + geom.row_top(n - 1) + geom.item_h;
        let mut h = through_row(rows);

        let mut x = r.left + (r.right - r.left - w) / 2;
        let mut y = r.bottom + sc(4);

        let hmon = MonitorFromWindow(dialog, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hmon, &mut mi).as_bool() {
            let wr = mi.rcWork;
            w = w.min((wr.right - wr.left).max(1));
            x = r.left + (r.right - r.left - w) / 2;
            let work_h = (wr.bottom - wr.top).max(1);
            let gap = sc(4);
            let below = (wr.bottom - r.bottom - gap).clamp(0, work_h);
            let above = (r.top - gap - wr.top).clamp(0, work_h);
            if below >= h {
                y = r.bottom + gap;
            } else if above >= h {
                y = r.top - gap - h;
            } else {
                let fitting = |room| (1..=rows).rev().find(|&n| through_row(n) <= room).unwrap_or(0);
                let below_rows = fitting(below);
                let above_rows = fitting(above);
                let visible_rows = below_rows.max(above_rows);
                if visible_rows > 0 {
                    h = through_row(visible_rows);
                    y = if below_rows >= above_rows {
                        r.bottom + gap
                    } else {
                        r.top - gap - h
                    };
                } else {
                    h = through_row(1).min(work_h);
                }
            }
            y = y.clamp(wr.top, (wr.bottom - h).max(wr.top));
            x = x.clamp(wr.left, (wr.right - w).max(wr.left));
        }

        let dpi_before = POPUP.with(|c| c.borrow().as_ref().map_or(96, |p| p.dpi));
        let _ = MoveWindow(hwnd, x, y, w, h, true);
        // 跨不同缩放比例显示器移动时，MoveWindow 会同步触发 WM_DPICHANGED 并由内层 relayout
        // 用新 DPI 重设窗口尺寸与圆角区域；此时外层必须立即返回，避免用旧 w/h 裁切窗口（修复 BUG 4）。
        let dpi_after = POPUP.with(|c| c.borrow().as_ref().map_or(96, |p| p.dpi));
        if dpi_after != dpi_before {
            return;
        }
        clamp_scroll(hwnd);
        layout_search_edit(hwnd);
        update_tooltip_rects();
        if !by_system {
            let mut client = RECT::default();
            let (rw, rh) = if GetClientRect(hwnd, &mut client).is_ok() {
                (client.right - client.left, client.bottom - client.top)
            } else {
                (w, h)
            };
            let d = sc(16);
            let rgn = CreateRoundRectRgn(0, 0, rw + 1, rh + 1, d, d);
            SetWindowRgn(hwnd, Some(rgn), true);
        }
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

pub fn on_dialog_moved(dialog: HWND) {
    let cur = POPUP.with(|c| c.borrow().as_ref().map(|p| p.dialog));
    if cur == Some(dialog) {
        if let Some(hwnd) = popup_hwnd() {
            reposition(dialog, hwnd);
        }
    }
}

pub fn on_foreground(fg: HWND) {
    let Some((hwnd, dlg)) = POPUP.with(|c| c.borrow().as_ref().map(|p| (p.hwnd, p.dialog))) else {
        return;
    };
    if dlg.0.is_null() {
        return;
    }
    unsafe {
        if fg == dlg {
            reposition(dlg, hwnd);
            let _ = ShowWindow(hwnd, SW_SHOWNA);
            sync_popup_hotkey(hwnd, true);
        } else if fg != hwnd {
            // 切往其他应用时必须立即收起迷你搜索并释放 Alt+Q，防止劫持其他软件热键
            close_mini_search(false);
            sync_popup_hotkey(hwnd, false);
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
}

pub fn current_dialog() -> Option<HWND> {
    POPUP.with(|c| {
        c.borrow()
            .as_ref()
            .and_then(|p| (!p.dialog.0.is_null()).then_some(p.dialog))
    })
}

pub fn hide() {
    close_mini_search(false);
    if let Some(hwnd) = popup_hwnd() {
        sync_popup_hotkey(hwnd, false);
        if let Some(tip) = POPUP.with(|c| c.borrow().as_ref().map(|p| p.tooltip)) {
            send(tip, TTM_POP, 0, 0);
        }
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        POPUP.with(|c| {
            if let Some(p) = c.borrow_mut().as_mut() {
                p.dialog = HWND(std::ptr::null_mut());
                p.hover = -1;
                p.search_btn_hover = false;
                p.drag_grab = None;
                p.pressed_path = None;
                p.pending_entries = None;
            }
        });
    }
}

fn entry_at(idx: usize) -> Option<PopupEntry> {
    POPUP.with(|c| c.borrow().as_ref().and_then(|p| p.entries.get(idx).cloned()))
}

fn click_entry(idx: i32) {
    let showing_search = POPUP.with(|c| c.borrow().as_ref().is_some_and(Popup::showing_search));
    if showing_search {
        let target = POPUP.with(|c| {
            c.borrow().as_ref().and_then(|p| {
                usize::try_from(idx)
                    .ok()
                    .and_then(|i| p.search_results.get(i))
                    .map(|r| r.path.clone())
            })
        });
        if let Some(path) = target {
            jump_to_path_and_close_search(path);
        }
        return;
    }
    let Some((hwnd, dialog)) = POPUP.with(|c| c.borrow().as_ref().map(|p| (p.hwnd, p.dialog))) else {
        return;
    };
    let Some(entry) = usize::try_from(idx).ok().and_then(entry_at) else {
        return;
    };
    if dialog.0.is_null() || entry.source == EntrySource::Loading {
        return;
    }
    if entry.dead {
        set_notice(Some("这个位置已不存在。".to_string()));
        return;
    }
    if POPUP.with(|c| c.borrow().as_ref().is_some_and(|p| p.search_open)) {
        jump_to_path_and_close_search(entry.path);
        return;
    }
    POPUP.with(|c| {
        if let Some(p) = c.borrow_mut().as_mut() {
            p.active = idx;
        }
    });
    let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
    // 异步投递给专有 STA 导航线程，主线程立即返回不卡顿
    NAV_QUEUE.push(NavTask {
        popup_hwnd: hwnd.0 as isize,
        dialog_hwnd: dialog.0 as isize,
        path: entry.path,
    });
}

fn nav_error_text(e: &NavError) -> String {
    match e {
        NavError::DirectoryNotFound => "无法跳转：这个文件夹已不存在或已被移动。".to_string(),
        NavError::TargetNotResponding => {
            "无法跳转：目标程序没有响应。文件名未被改动，可稍后重试。".to_string()
        }
        NavError::FilenameBoxNotFound => "无法跳转：当前对话框中找不到文件名输入框。".to_string(),
        NavError::Automation(m) => format!("无法跳转：{m}"),
    }
}

fn set_notice(notice: Option<String>) {
    let changed = POPUP.with(|c| {
        c.borrow_mut().as_mut().is_some_and(|p| {
            let changed = p.notice != notice;
            p.notice = notice;
            changed
        })
    });
    if changed {
        relayout();
        if let Some(hwnd) = popup_hwnd() {
            let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
        }
    }
}

unsafe fn show_context_menu(popup_hwnd: HWND, x: i32, y: i32) {
    let mut pt = POINT { x, y };
    let _ = ScreenToClient(popup_hwnd, &mut pt);
    let idx = index_at_point(popup_hwnd, pt.x, pt.y);
    let (showing_search, target_path) = POPUP.with(|c| {
        let b = c.borrow();
        let Some(p) = b.as_ref() else {
            return (false, None);
        };
        if p.showing_search() {
            let path = usize::try_from(idx)
                .ok()
                .and_then(|i| p.search_results.get(i))
                .map(|r| r.path.clone());
            (true, path)
        } else {
            let path = usize::try_from(idx)
                .ok()
                .and_then(|i| p.entries.get(i))
                .filter(|e| e.source != EntrySource::Loading && !e.path.is_empty())
                .map(|e| e.path.clone());
            (false, path)
        }
    });
    let Some(path) = target_path else {
        return;
    };

    let Ok(menu) = CreatePopupMenu() else {
        return;
    };
    let fav = ss_config::is_favorite(&path);
    let text = crate::wide(if fav { "移出收藏" } else { "添加到收藏" });
    let _ = AppendMenuW(menu, MF_STRING, IDM_FAV as usize, PCWSTR(text.as_ptr()));
    let _ = SetForegroundWindow(popup_hwnd);
    let cmd = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_RIGHTBUTTON,
        x,
        y,
        Some(0),
        popup_hwnd,
        None,
    );
    let _ = PostMessageW(Some(popup_hwnd), WM_NULL, WPARAM(0), LPARAM(0));
    let _ = DestroyMenu(menu);
    if cmd.0 == IDM_FAV as i32 {
        ss_config::toggle_favorite(&path);
        crate::searchwin::refresh_home_if_empty();
        if showing_search {
            // 迷你搜索打开期间仅刷新底层条目，不中断用户当前搜索视图
            let s = ss_config::load_settings();
            let favorites = if s.popup_show_favorites {
                ss_config::favorites()
            } else {
                Vec::new()
            };
            let recent = if s.popup_show_recent {
                ss_config::recent()
            } else {
                Vec::new()
            };
            let refreshed = POPUP.with(|c| {
                c.borrow().as_ref().map(|p| {
                    let open = if s.popup_show_open {
                        p.open_cache.as_slice()
                    } else {
                        &[]
                    };
                    let base = merge_open(p.latest_entries(), open, &favorites, &recent);
                    apply_clipboard_entry(&base, p.clipboard_cache.as_deref())
                })
            });
            if let Some(entries) = refreshed {
                set_entries(entries);
            }
        } else if let Some(dialog) = current_dialog() {
            show_for(dialog);
        }
    }
}

// ---- 自绘 ----

fn readable_on(bg: u32, preferred: u32) -> u32 {
    let luminance = |color: u32| {
        let channel = |shift: u32| {
            let v = ((color >> shift) & 0xff) as f64 / 255.0;
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        channel(0) * 0.2126 + channel(8) * 0.7152 + channel(16) * 0.0722
    };
    let bg_l = luminance(bg);
    let fg_l = luminance(preferred);
    if (bg_l.max(fg_l) + 0.05) / (bg_l.min(fg_l) + 0.05) >= 4.5 {
        preferred
    } else if bg_l > 0.179 {
        0x0000_0000
    } else {
        0x00FF_FFFF
    }
}

/// 保留用户底色，叠入四分之一的悬停或选中颜色。
fn tinted(base: u32, tint: u32) -> u32 {
    let channel = |shift: u32| {
        ((3 * ((base >> shift) & 0xff) + ((tint >> shift) & 0xff)) / 4) << shift
    };
    channel(0) | channel(8) | channel(16)
}

unsafe fn paint_popup(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let hdc = BeginPaint(hwnd, &mut ps);
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let t = theme::current();
    let area = list_area(hwnd);
    let g = list_geometry(hwnd);
    let text_flags = DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX;

    let mut drawn_btn_rc = RECT::default();

    POPUP.with(|cell| {
        let state = cell.borrow();
        let Some(p) = state.as_ref() else { return };
        paint::buffered(hdc, rc, |mem, lrc| unsafe {
            paint::fill_rect(mem, lrc, t.shell_bg);
            SetBkMode(mem, TRANSPARENT);
            if !p.rounded_by_system {
                paint::round_rect(mem, lrc, sc(12), t.shell_bg, Some(t.border_strong), t.shell_bg);
            }
            let inset = sc(INSET);
            let title_str = "目录簿";
            let title_w = measure_in(mem, p.font_title, title_str);
            let mut heading = RECT {
                left: inset + sc(3),
                top: inset,
                right: inset + sc(3) + title_w + sc(4),
                bottom: inset + sc(HEAD_H),
            };
            draw_text(mem, title_str, &mut heading, t.fg, p.font_title, text_flags);

            // 数量纯白小胶囊
            let count = p.entries.iter().filter(|e| e.source != EntrySource::Loading).count();
            let cnt_str = format!("{count} 个位置");
            let cnt_w = measure_in(mem, p.font_path, &cnt_str) + sc(12);
            let pill_h = sc(18);
            let pill_y = inset + (sc(HEAD_H) - pill_h) / 2;
            let pill_rc = RECT {
                left: heading.right + sc(4),
                top: pill_y,
                right: heading.right + sc(4) + cnt_w,
                bottom: pill_y + pill_h,
            };
            paint::round_rect(mem, pill_rc, pill_h / 2, t.bg, None, t.shell_bg);
            let mut pr = pill_rc;
            draw_text(
                mem,
                &cnt_str,
                &mut pr,
                t.path_fg,
                p.font_path,
                windows::Win32::Graphics::Gdi::DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
            );

            // 右上角原地迷你搜索按钮胶囊
            let btn_str = if p.search_open { "收起 Esc" } else { "搜目录 Alt+Q" };
            let btn_w = measure_in(mem, p.font_path, btn_str) + sc(14);
            let btn_h = sc(20);
            let btn_y = inset + (sc(HEAD_H) - btn_h) / 2;
            let btn_rc = RECT {
                left: (lrc.right - inset - btn_w).max(pill_rc.right + sc(6)),
                top: btn_y,
                right: lrc.right - inset,
                bottom: btn_y + btn_h,
            };
            let btn_bg = if p.search_open {
                t.accent
            } else if p.search_btn_hover {
                t.border
            } else {
                t.bg
            };
            let btn_fg = if p.search_open { t.accent_fg } else { t.fg };
            if btn_rc.right > btn_rc.left + sc(24) {
                drawn_btn_rc = btn_rc;
                paint::round_rect(mem, btn_rc, btn_h / 2, btn_bg, Some(t.border_strong), t.shell_bg);
                let mut br = btn_rc;
                draw_text(
                    mem,
                    btn_str,
                    &mut br,
                    btn_fg,
                    p.font_path,
                    windows::Win32::Graphics::Gdi::DT_CENTER
                        | DT_SINGLELINE
                        | DT_VCENTER
                        | DT_NOPREFIX,
                );
            }

            if p.search_open {
                let sbox = RECT {
                    left: inset,
                    top: inset + sc(HEAD_H + 3),
                    right: lrc.right - inset,
                    bottom: inset + sc(HEAD_H + 3 + SEARCH_BAR_H),
                };
                paint::round_rect(mem, sbox, sc(8), t.bg, Some(t.accent), t.shell_bg);
            }

            if let Some(text) = &p.notice {
                let notice_top = inset + sc(HEAD_H) + if p.search_open { sc(SEARCH_BAR_H + 6) } else { 0 };
                let band = RECT {
                    left: inset,
                    top: notice_top,
                    right: lrc.right - inset,
                    bottom: notice_top + sc(NOTICE_H),
                };
                paint::round_rect(mem, band, sc(9), t.err_bg, None, t.shell_bg);
                let mut msg = RECT { left: band.left + sc(10), right: band.right - sc(10), ..band };
                draw_text(mem, text, &mut msg, t.err, p.font_path, text_flags | DT_END_ELLIPSIS);
            }

            let thumb = scroll_thumb(g.total(), g.view_h, p.scroll_y, sc(24));
            let right = area.right - if thumb.is_some() { sc(10) } else { 0 };
            let origin = area.top - p.scroll_y as i32;
            paint::clipped(mem, area, || {
                if p.showing_search() {
                    let count = (p.search_results.len() as i32).max(1);
                    let card_top = origin + g.row_top(0) - g.header_h + sc(1);
                    let card_bottom = origin + g.row_top(count - 1) + g.item_h;
                    let card_rc = RECT {
                        left: area.left,
                        top: card_top,
                        right,
                        bottom: card_bottom,
                    };
                    paint::round_rect(mem, card_rc, sc(12), t.bg, None, t.shell_bg);
                    let head_bottom = origin + g.row_top(0);
                    let mut hr = RECT {
                        left: area.left + sc(10),
                        top: card_top + sc(2),
                        right: right - sc(10),
                        bottom: head_bottom,
                    };
                    draw_text(mem, "目录搜索结果", &mut hr, t.path_fg, p.font_group, text_flags);
                    let cnt_txt = if p.search_total_hits > p.search_results.len() {
                        format!("{}/{}", p.search_results.len(), p.search_total_hits)
                    } else {
                        p.search_results.len().to_string()
                    };
                    draw_text(
                        mem,
                        &cnt_txt,
                        &mut hr,
                        t.muted_fg,
                        p.font_path,
                        windows::Win32::Graphics::Gdi::DT_RIGHT
                            | DT_SINGLELINE
                            | DT_VCENTER
                            | DT_NOPREFIX,
                    );
                    if p.search_results.is_empty() {
                        let top = origin + g.row_top(0);
                        let mut empty_rc = RECT {
                            left: area.left + sc(13),
                            top,
                            right: right - sc(13),
                            bottom: top + g.item_h,
                        };
                        draw_text(
                            mem,
                            "未找到匹配的文件夹",
                            &mut empty_rc,
                            t.path_fg,
                            p.font_path,
                            text_flags | DT_END_ELLIPSIS,
                        );
                        return;
                    }
                    let Some((first, last)) = g.visible(p.scroll_y) else { return };
                    for i in first..=last {
                        let Some(item) = p.search_results.get(i as usize) else {
                            continue;
                        };
                        let top = origin + g.row_top(i);
                        let row = RECT {
                            left: area.left + sc(5),
                            top: top + sc(1),
                            right: right - sc(5),
                            bottom: top + g.item_h - sc(3),
                        };
                        let selected = p.search_sel == i;
                        let hovered = p.hover == i;
                        let bg = if selected {
                            t.sel_bg
                        } else if hovered {
                            t.hover_bg
                        } else {
                            t.bg
                        };
                        if bg != t.bg {
                            paint::round_rect(mem, row, sc(8), bg, None, t.bg);
                        }
                        if selected {
                            let ind_h = sc(16);
                            let ind_y = row.top + (row.bottom - row.top - ind_h) / 2;
                            let ind = RECT {
                                left: row.left + sc(3),
                                top: ind_y,
                                right: row.left + sc(6),
                                bottom: ind_y + ind_h,
                            };
                            paint::round_rect(mem, ind, sc(2), t.accent, None, bg);
                        }
                        let pad = sc(10);
                        let text_row = RECT { left: row.left + pad, right: row.right - sc(8), ..row };
                        let mid = row.top + (row.bottom - row.top) / 2;
                        let mut name_rc = RECT {
                            top: row.top + sc(2),
                            bottom: mid + sc(1),
                            ..text_row
                        };
                        if selected {
                            let label = "回车跳转";
                            let bw = measure_in(mem, p.font_group, label) + sc(10);
                            let bh = sc(16);
                            let by = name_rc.top + (name_rc.bottom - name_rc.top - bh) / 2;
                            let badge = RECT {
                                left: name_rc.right - bw,
                                top: by,
                                right: name_rc.right,
                                bottom: by + bh,
                            };
                            paint::round_rect(mem, badge, bh / 2, t.accent, None, bg);
                            let mut br = badge;
                            draw_text(
                                mem,
                                label,
                                &mut br,
                                t.accent_fg,
                                p.font_group,
                                windows::Win32::Graphics::Gdi::DT_CENTER
                                    | DT_SINGLELINE
                                    | DT_VCENTER
                                    | DT_NOPREFIX,
                            );
                            name_rc.right = badge.left - sc(6);
                        }
                        let mut cur_x = name_rc.left;
                        for (seg, is_hit) in highlight_segments(&item.name, &item.match_ranges) {
                            if seg.is_empty() {
                                continue;
                            }
                            if cur_x >= name_rc.right {
                                break;
                            }
                            let seg_w = measure_in(mem, p.font_name, seg);
                            let mut sr = RECT {
                                left: cur_x,
                                right: (cur_x + seg_w).min(name_rc.right),
                                ..name_rc
                            };
                            if is_hit {
                                let mh = sc(16);
                                let mt = name_rc.top + (name_rc.bottom - name_rc.top - mh) / 2;
                                let mark_rc = RECT {
                                    left: (sr.left - 1).max(name_rc.left),
                                    top: mt,
                                    right: (sr.right + 1).min(name_rc.right),
                                    bottom: mt + mh,
                                };
                                paint::round_rect(mem, mark_rc, sc(4), t.mark, None, bg);
                            }
                            draw_text(
                                mem,
                                seg,
                                &mut sr,
                                t.fg,
                                p.font_name,
                                text_flags | DT_END_ELLIPSIS,
                            );
                            cur_x += seg_w;
                        }
                        let mut path_rc = RECT {
                            top: mid,
                            bottom: row.bottom - sc(2),
                            ..text_row
                        };
                        draw_text(
                            mem,
                            &item.path,
                            &mut path_rc,
                            t.path_fg,
                            p.font_path,
                            text_flags | DT_PATH_ELLIPSIS,
                        );
                    }
                    return;
                }
                // 收集非空分组范围，先为每组绘制独立无描边纯白圆角卡片
                let labels = ["📋 剪贴板位置", "已打开", "收藏", "最近打开"];
                let active_groups: Vec<(usize, i32)> = g
                    .heads
                    .iter()
                    .enumerate()
                    .filter_map(|(gi, &head)| (head >= 0).then_some((gi, head)))
                    .collect();
                for (pos, &(gi, start_row)) in active_groups.iter().enumerate() {
                    let end_row = active_groups
                        .get(pos + 1)
                        .map_or(g.count - 1, |&(_, next_head)| next_head - 1);
                    if end_row < start_row {
                        continue;
                    }
                    let top_gap = sc(if pos == 0 { 1 } else { 5 });
                    let card_top = origin + g.row_top(start_row) - g.header_h + top_gap;
                    let card_bottom = origin + g.row_top(end_row) + g.item_h;
                    if card_bottom <= area.top || card_top >= area.bottom {
                        continue;
                    }
                    let card_rc = RECT {
                        left: area.left,
                        top: card_top,
                        right,
                        bottom: card_bottom,
                    };
                    paint::round_rect(mem, card_rc, sc(12), t.bg, None, t.shell_bg);

                    let head_bottom = origin + g.row_top(start_row);
                    let mut hr = RECT {
                        left: area.left + sc(10),
                        top: card_top + sc(2),
                        right: right - sc(10),
                        bottom: head_bottom,
                    };
                    draw_text(mem, labels[gi], &mut hr, t.path_fg, p.font_group, text_flags);
                    let grp_cnt = (end_row - start_row + 1) as usize;
                    let cnt_txt = grp_cnt.to_string();
                    draw_text(
                        mem,
                        &cnt_txt,
                        &mut hr,
                        t.muted_fg,
                        p.font_path,
                        windows::Win32::Graphics::Gdi::DT_RIGHT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
                    );
                }

                let Some((first, last)) = g.visible(p.scroll_y) else { return };
                for i in first..=last {
                    let entry = &p.entries[i as usize];
                    let top = origin + g.row_top(i);
                    let row = RECT {
                        left: area.left + sc(5),
                        top: top + sc(1),
                        right: right - sc(5),
                        bottom: top + g.item_h - sc(3),
                    };
                    let pad = sc(8);
                    let mut text_row = RECT { left: row.left + pad, right: row.right - pad, ..row };
                    if entry.source == EntrySource::Loading {
                        draw_text(
                            mem,
                            "正在读取已打开的文件夹…",
                            &mut text_row,
                            t.path_fg,
                            p.font_path,
                            text_flags | DT_END_ELLIPSIS,
                        );
                        continue;
                    }
                    let active = p.active == i && !entry.dead;
                    let hovered = p.hover == i && !entry.dead;
                    let (bg, custom_bg) = if entry.dead {
                        (t.alt_bg, false)
                    } else if active {
                        (t.accent, false)
                    } else if p.colors.enabled {
                        let base = match entry.source {
                            EntrySource::Clipboard | EntrySource::Open => p.colors.open,
                            EntrySource::Favorite => p.colors.favorite,
                            EntrySource::Recent => p.colors.recent,
                            EntrySource::Loading => t.bg,
                        };
                        (if hovered { tinted(base, t.sel_bg) } else { base }, true)
                    } else if hovered {
                        (t.alt_bg, false)
                    } else {
                        (t.bg, false)
                    };
                    if bg != t.bg {
                        paint::round_rect(mem, row, sc(8), bg, None, t.bg);
                    }

                    let mid = row.top + (row.bottom - row.top) / 2;
                    let mut name_rc = RECT {
                        top: row.top + sc(2),
                        bottom: mid + sc(1),
                        ..text_row
                    };
                    let name_fg = if entry.dead {
                        t.muted_fg
                    } else if active {
                        t.accent_fg
                    } else if custom_bg {
                        readable_on(bg, t.fg)
                    } else {
                        t.fg
                    };
                    let path_fg = if entry.dead {
                        t.muted_fg
                    } else if active {
                        t.accent_muted
                    } else if custom_bg {
                        readable_on(bg, t.path_fg)
                    } else {
                        t.path_fg
                    };
                    let hint_fg = if active {
                        t.accent_muted
                    } else if custom_bg {
                        readable_on(bg, t.fg)
                    } else {
                        theme::rgb(0x52, 0x52, 0x5B)
                    };

                    if entry.dead {
                        let label = "已失效";
                        let bw = measure_in(mem, p.font_group, label) + sc(10);
                        let bh = sc(16);
                        let by = name_rc.top + (name_rc.bottom - name_rc.top - bh) / 2;
                        let badge = RECT {
                            left: name_rc.right - bw,
                            top: by,
                            right: name_rc.right,
                            bottom: by + bh,
                        };
                        paint::round_rect(mem, badge, bh / 2, t.border, None, bg);
                        let mut br = badge;
                        draw_text(
                            mem,
                            label,
                            &mut br,
                            t.path_fg,
                            p.font_group,
                            windows::Win32::Graphics::Gdi::DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
                        );
                        name_rc.right = badge.left - sc(6);
                    } else if active {
                        let label = "已跳转";
                        let bw = measure_in(mem, p.font_group, label) + sc(10);
                        let bh = sc(16);
                        let by = name_rc.top + (name_rc.bottom - name_rc.top - bh) / 2;
                        let badge = RECT {
                            left: name_rc.right - bw,
                            top: by,
                            right: name_rc.right,
                            bottom: by + bh,
                        };
                        paint::round_rect(mem, badge, bh / 2, t.accent_hover, None, bg);
                        let mut br = badge;
                        draw_text(
                            mem,
                            label,
                            &mut br,
                            t.accent_fg,
                            p.font_group,
                            windows::Win32::Graphics::Gdi::DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
                        );
                        name_rc.right = badge.left - sc(6);
                    }

                    let hint = &p.parent_hints[i as usize];
                    if !hint.is_empty() {
                        let hint_room = (name_rc.right - name_rc.left) / 2;
                        let mut prefix = RECT {
                            right: name_rc.left + measure_in(mem, p.font_name, hint).min(hint_room),
                            ..name_rc
                        };
                        draw_text(mem, hint, &mut prefix, hint_fg, p.font_name, text_flags | DT_END_ELLIPSIS);
                        name_rc.left = prefix.right + sc(4);
                        let mut slash = RECT { right: name_rc.left + sc(7), ..name_rc };
                        draw_text(mem, "/", &mut slash, path_fg, p.font_path, text_flags);
                        name_rc.left = slash.right + sc(3);
                    }
                    draw_text(
                        mem,
                        leaf_of(&entry.path),
                        &mut name_rc,
                        name_fg,
                        p.font_name,
                        text_flags | DT_END_ELLIPSIS,
                    );
                    let mut path_rc = RECT {
                        top: mid,
                        bottom: row.bottom - sc(2),
                        ..text_row
                    };
                    draw_text(
                        mem,
                        &entry.path,
                        &mut path_rc,
                        path_fg,
                        p.font_path,
                        text_flags | DT_PATH_ELLIPSIS,
                    );
                }
            });

            if let Some((top, h)) = thumb {
                let sw = sc(4);
                let left = area.right - sw - sc(1);
                let bar = RECT { left, top: area.top + top, right: left + sw, bottom: area.top + top + h };
                paint::round_rect(mem, bar, sw, t.thumb, None, t.shell_bg);
            }
        });
    });
    // 缓存本次实际绘制出的右上角搜索按钮位置，确保视觉与点击命中区像素级一致
    POPUP.with(|cell| {
        if let Some(p) = cell.borrow_mut().as_mut() {
            p.search_btn_rc = drawn_btn_rc;
        }
    });
    let _ = EndPaint(hwnd, &ps);
}

fn pt_in_rect(rc: RECT, x: i32, y: i32) -> bool {
    x >= rc.left && x < rc.right && y >= rc.top && y < rc.bottom
}

fn xy(lp: LPARAM) -> (i32, i32) {
    ((lp.0 & 0xFFFF) as i16 as i32, ((lp.0 >> 16) & 0xFFFF) as i16 as i32)
}

unsafe fn start_thumb_drag(hwnd: HWND, x: i32, y: i32) -> bool {
    let area = list_area(hwnd);
    if x < area.right - sc(12) || y < area.top || y >= area.bottom {
        return false;
    }
    let g = list_geometry(hwnd);
    let scroll = POPUP.with(|c| c.borrow().as_ref().map_or(0.0, |p| p.scroll_y));
    let Some((top, h)) = scroll_thumb(g.total(), g.view_h, scroll, sc(26)) else {
        return false;
    };
    let rel_y = y - area.top;
    let grab = if rel_y >= top && rel_y < top + h {
        rel_y - top
    } else {
        h / 2
    };
    POPUP.with(|c| {
        if let Some(p) = c.borrow_mut().as_mut() {
            p.drag_grab = Some(grab);
        }
    });
    SetCapture(hwnd);
    drag_thumb_to(hwnd, y, grab, h);
    true
}

unsafe fn drag_thumb_to(hwnd: HWND, y: i32, grab: i32, thumb_h: i32) {
    let area = list_area(hwnd);
    let g = list_geometry(hwnd);
    let pos = scroll_from_thumb(g.total(), g.view_h, thumb_h, y - area.top - grab);
    POPUP.with(|c| {
        if let Some(p) = c.borrow_mut().as_mut() {
            p.scroll_y = pos;
        }
    });
    update_tooltip_rects();
    let _ = InvalidateRect(Some(hwnd), None, false);
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            paint_popup(hwnd);
            LRESULT(0)
        }
        WM_MOUSEACTIVATE => {
            let (search_open, btn_rc) = POPUP.with(|c| {
                c.borrow()
                    .as_ref()
                    .map_or((false, RECT::default()), |p| (p.search_open, p.search_btn_rc))
            });
            if search_open {
                return LRESULT(MA_ACTIVATE as isize);
            }
            let pos = GetMessagePos();
            let mut pt = POINT {
                x: (pos & 0xFFFF) as i16 as i32,
                y: ((pos >> 16) & 0xFFFF) as i16 as i32,
            };
            let _ = ScreenToClient(hwnd, &mut pt);
            if pt_in_rect(btn_rc, pt.x, pt.y) {
                set_activatable(hwnd, true);
                LRESULT(MA_ACTIVATE as isize)
            } else {
                LRESULT(MA_NOACTIVATE as isize)
            }
        }
        WM_HOTKEY => {
            on_hotkey(wp.0 as i32);
            LRESULT(0)
        }
        WM_COMMAND => {
            let id = (wp.0 & 0xFFFF) as u32;
            let code = ((wp.0 >> 16) & 0xFFFF) as u32;
            if id == SEARCH_EDIT_ID && code == EN_CHANGE {
                on_search_edit_changed();
            }
            LRESULT(0)
        }
        WM_CTLCOLOREDIT => {
            let t = theme::current();
            let hdc = HDC(wp.0 as *mut c_void);
            SetTextColor(hdc, COLORREF(t.fg));
            SetBkColor(hdc, COLORREF(t.bg));
            LRESULT(theme::solid_brush(t.bg).0 as isize)
        }
        WM_APP_POPUP_SEARCH_DONE => {
            let done = Box::from_raw(lp.0 as *mut MiniSearchDone);
            on_mini_search_done(*done);
            LRESULT(0)
        }
        WM_APP_CLIPBOARD_PATH => {
            let clip = Box::from_raw(lp.0 as *mut Option<String>);
            on_clipboard_path(*clip);
            LRESULT(0)
        }
        WM_APP_OPEN_FOLDERS => {
            let open = Box::from_raw(lp.0 as *mut Vec<String>);
            let _ = KillTimer(Some(hwnd), LOADING_TIMER);
            on_open_folders(*open);
            LRESULT(0)
        }
        WM_APP_DEAD_PATHS => {
            let dead = Box::from_raw(lp.0 as *mut Vec<String>);
            on_dead_paths(*dead);
            LRESULT(0)
        }
        WM_APP_NAV_DONE => {
            let outcome = Box::from_raw(lp.0 as *mut NavOutcome);
            on_nav_done(*outcome);
            LRESULT(0)
        }
        WM_TIMER if wp.0 == LOADING_TIMER => {
            let _ = KillTimer(Some(hwnd), LOADING_TIMER);
            let rest = POPUP.with(|c| c.borrow().as_ref().map(|p|
                without_loading(p.latest_entries())));
            if let Some(rest) = rest {
                if rest.is_empty() {
                    hide();
                } else {
                    set_entries(rest);
                    relayout();
                }
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wp.0 >> 16) & 0xFFFF) as i16 as i32;
            let g = list_geometry(hwnd);
            let step = g.item_h as f32;
            let max_s = g.max_scroll();
            POPUP.with(|c| {
                if let Some(p) = c.borrow_mut().as_mut() {
                    p.scroll_y = (p.scroll_y - (delta as f32 / 120.0) * step).clamp(0.0, max_s);
                    send(p.tooltip, TTM_POP, 0, 0);
                }
            });
            update_tooltip_rects();
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let (x, y) = xy(lp);
            let hit_btn = POPUP
                .with(|c| c.borrow().as_ref().is_some_and(|p| pt_in_rect(p.search_btn_rc, x, y)));
            if hit_btn {
                let open = POPUP.with(|c| c.borrow().as_ref().is_some_and(|p| p.search_open));
                if open {
                    close_mini_search(true);
                } else {
                    open_mini_search();
                }
                return LRESULT(0);
            }
            if start_thumb_drag(hwnd, x, y) {
                return LRESULT(0);
            }
            let idx = index_at_point(hwnd, x, y);
            let pressed_path = POPUP.with(|c| {
                let b = c.borrow();
                let p = b.as_ref()?;
                if p.showing_search() {
                    usize::try_from(idx)
                        .ok()
                        .and_then(|i| p.search_results.get(i))
                        .map(|r| r.path.clone())
                } else {
                    usize::try_from(idx)
                        .ok()
                        .and_then(|i| p.entries.get(i))
                        .filter(|e| !e.path.is_empty())
                        .map(|e| e.path.clone())
                }
            });
            if let Some(path) = pressed_path {
                POPUP.with(|c| {
                    if let Some(p) = c.borrow_mut().as_mut() {
                        p.pressed_path = Some(path);
                    }
                });
                SetCapture(hwnd);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (dragging, pressed) = POPUP.with(|c| {
                c.borrow_mut().as_mut().map(|p| (p.drag_grab.take().is_some(), p.pressed_path.take()))
                    .unwrap_or_default()
            });
            if dragging || pressed.is_some() {
                // 先释放鼠标捕获再触发点击跳转，避免捕获锁影响 SetForegroundWindow(dialog)
                let _ = ReleaseCapture();
                let (x, y) = xy(lp);
                let idx = index_at_point(hwnd, x, y);
                if let Some(path) = pressed {
                    let matches = POPUP.with(|c| {
                        let b = c.borrow();
                        let Some(p) = b.as_ref() else { return false };
                        if p.showing_search() {
                            usize::try_from(idx)
                                .ok()
                                .and_then(|i| p.search_results.get(i))
                                .is_some_and(|r| r.path.eq_ignore_ascii_case(&path))
                        } else {
                            usize::try_from(idx)
                                .ok()
                                .and_then(|i| p.entries.get(i))
                                .is_some_and(|e| e.path.eq_ignore_ascii_case(&path))
                        }
                    });
                    if matches {
                        click_entry(idx);
                    }
                }
            }
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            POPUP.with(|c| {
                if let Some(p) = c.borrow_mut().as_mut() {
                    p.drag_grab = None;
                    p.pressed_path = None;
                }
            });
            flush_idle_entries();
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let (x, y) = xy(lp);
            if let Some(grab) = POPUP.with(|c| c.borrow().as_ref().and_then(|p| p.drag_grab)) {
                let g = list_geometry(hwnd);
                if let Some((_, h)) = scroll_thumb(g.total(), g.view_h, 0.0, sc(26)) {
                    drag_thumb_to(hwnd, y, grab, h);
                }
                return LRESULT(0);
            }
            let idx = index_at_point(hwnd, x, y);
            let changed = POPUP.with(|c| {
                c.borrow_mut().as_mut().is_some_and(|p| {
                    let btn_hover = pt_in_rect(p.search_btn_rc, x, y);
                    let ch = p.hover != idx || p.search_btn_hover != btn_hover;
                    p.hover = idx;
                    p.search_btn_hover = btn_hover;
                    ch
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
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            let changed = POPUP.with(|c| {
                c.borrow_mut().as_mut().is_some_and(|p| {
                    let ch = p.hover != -1 || p.search_btn_hover;
                    p.hover = -1;
                    p.search_btn_hover = false;
                    ch
                })
            });
            if changed {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            flush_idle_entries();
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let raw_dpi = ((wp.0 & 0xFFFF) as i32).max(96);
            let dpi = theme::scaled_dpi(raw_dpi, ss_config::load_settings().ui_density);
            apply_effective_dpi(dpi);
            LRESULT(0)
        }
        WM_CONTEXTMENU => {
            let x = (lp.0 & 0xFFFF) as i16 as i32;
            let y = ((lp.0 >> 16) & 0xFFFF) as i16 as i32;
            let (mx, my) = if x == -1 && y == -1 {
                let mut r = RECT::default();
                let _ = GetWindowRect(hwnd, &mut r);
                (r.left + 20, r.top + 36)
            } else {
                (x, y)
            };
            show_context_menu(hwnd, mx, my);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ss_core::{Catalog, IndexBuilder};

    #[test]
    fn resolve_local_dir_extracts_directory_and_file_parent() {
        let base = std::env::temp_dir().join(format!("ss-popup-clip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let file = base.join("交底书.docx");
        std::fs::write(&file, b"demo").unwrap();

        let dir_str = base.to_string_lossy().into_owned();
        let quoted_dir = format!("\"{dir_str}\\\"");
        let resolved_dir = resolve_local_dir_from_raw(&quoted_dir).unwrap();
        assert!(resolved_dir.eq_ignore_ascii_case(&dir_str));

        let file_str = file.to_string_lossy().into_owned();
        let resolved_parent = resolve_local_dir_from_raw(&file_str).unwrap();
        assert!(resolved_parent.eq_ignore_ascii_case(&dir_str));

        assert_eq!(resolve_local_dir_from_raw(r"\\192.168.1.9\share\doc"), None);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn popup_mini_search_matches_only_directories_including_pinyin() {
        let mut b = IndexBuilder::new(b'D');
        b.push(100, 5, 0x10, "FE261007-交底案卷");
        b.push(101, 100, 0, "FE261007-交底书.docx");
        b.push(102, 5, 0x10, "历史归档");
        let mut cat = Catalog::default();
        cat.replace_index(b.finish());

        let (hits, total) = query_dirs_for_popup(&cat, "1007", &[], false, None);
        assert_eq!(total, 1);
        assert_eq!(hits.len(), 1);
        assert!(hits[0].is_dir);
        assert_eq!(hits[0].path, r"D:\FE261007-交底案卷");

        // 拼音首字母在迷你搜索中同样生效且只命中文件夹
        let (py_hits, py_total) = query_dirs_for_popup(&cat, "jdaj", &[], false, None);
        assert_eq!(py_total, 1);
        assert_eq!(py_hits[0].name, "FE261007-交底案卷");
    }

    #[test]
    fn set_activatable_toggles_ws_ex_noactivate_on_hidden_popup() {
        init().unwrap();
        let hwnd = popup_hwnd().unwrap();
        let ex_initial = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 };
        assert_ne!(ex_initial & st::WS_EX_NOACTIVATE, 0);

        set_activatable(hwnd, true);
        let ex_active = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 };
        assert_eq!(ex_active & st::WS_EX_NOACTIVATE, 0);

        set_activatable(hwnd, false);
        let ex_restored = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 };
        assert_ne!(ex_restored & st::WS_EX_NOACTIVATE, 0);

        // 模拟绑定对话框、开启迷你搜索并注册 Alt+Q，随后切往其他外部窗口，验证彻底收起与热键释放
        let fake_dlg = HWND(0x1234 as *mut c_void);
        let fake_other = HWND(0x5678 as *mut c_void);
        POPUP.with(|c| {
            if let Some(p) = c.borrow_mut().as_mut() {
                p.dialog = fake_dlg;
                p.search_open = true;
            }
        });
        set_activatable(hwnd, true);
        sync_popup_hotkey(hwnd, true);
        let hk_supported = POPUP.with(|c| c.borrow().as_ref().is_some_and(|p| p.hotkey_registered));
        on_foreground(fake_other);

        let (still_open, still_hk) = POPUP.with(|c| {
            c.borrow()
                .as_ref()
                .map_or((false, false), |p| (p.search_open, p.hotkey_registered))
        });
        assert!(!still_open);
        assert!(!still_hk);
        let ex_after_blur = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 };
        assert_ne!(ex_after_blur & st::WS_EX_NOACTIVATE, 0);
        // 在支持全局热键的交互桌面中，验证 Alt+Q 已真正从系统释放
        if hk_supported {
            unsafe {
                assert!(RegisterHotKey(None, 99, MOD_ALT | MOD_NOREPEAT, u32::from(b'Q')).is_ok());
                let _ = UnregisterHotKey(None, 99);
            }
        }
        hide();
    }
}
