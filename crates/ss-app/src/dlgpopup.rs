//! 保存/打开对话框下方的目录簿。按来源分节，名称与路径分两行显示。
//!
//! - 自绘双缓冲列表，支持分组底色、滚动和完整路径提示。
//! - 无边框置顶、`WS_EX_NOACTIVATE`（点击不抢对话框焦点）。
//! - 对话框跳转迁至专有 STA 后台线程执行并复用 UIA 对象，彻底避免目标程序卡顿时冻结主线程。

use std::cell::RefCell;
use std::ffi::c_void;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use ss_shell::NavError;
use ss_ui_model::{
    initial_entries, leaf_of, mark_dead, merge_open, popup_group_heads, popup_parent_hints,
    scroll_from_thumb, scroll_thumb,
    without_loading, EntrySource, ListGeometry, PopupEntry,
};
use windows::core::{w, PCWSTR, PWSTR};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateRoundRectRgn, DeleteObject, EndPaint, GetMonitorInfoW, InvalidateRect,
    MonitorFromWindow, ScreenToClient, SetBkMode, SetWindowRgn, DT_END_ELLIPSIS, DT_LEFT,
    DT_NOPREFIX, DT_PATH_ELLIPSIS, DT_SINGLELINE, DT_VCENTER, HFONT, HGDIOBJ, MONITORINFO,
    MONITOR_DEFAULTTONEAREST, PAINTSTRUCT, TRANSPARENT,
};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{
    InitCommonControlsEx, INITCOMMONCONTROLSEX, ICC_WIN95_CLASSES, TOOLTIPS_CLASSW, TTF_SUBCLASS,
    TTM_ADDTOOLW, TTM_DELTOOLW, TTM_NEWTOOLRECTW, TTM_POP, TTM_SETMAXTIPWIDTH, TTTOOLINFOW,
    TTS_ALWAYSTIP, TTS_NOPREFIX, WM_MOUSELEAVE,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::paint::{self, measure_in, text as draw_text};
use crate::queue::WorkQueue;
use crate::theme;

const WM_APP_OPEN_FOLDERS: u32 = WM_APP + 20;
const WM_APP_DEAD_PATHS: u32 = WM_APP + 21;
const WM_APP_NAV_DONE: u32 = WM_APP + 22;

const LOADING_TIMER: usize = 1;
/// 读取已打开文件夹超过这个时间就不再显示“正在读取”。
const LOADING_TIMEOUT_MS: u32 = 3000;
/// 同一时间只运行一个资源管理器/路径检测线程。
static READER_RUNNING: AtomicBool = AtomicBool::new(false);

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

/// 逻辑尺寸（96 DPI）。
const ITEM_H: i32 = 42;
const GROUP_H: i32 = 22;
const INSET: i32 = 8;
const HEAD_H: i32 = 26;
const NOTICE_H: i32 = 30;
const MAX_WIDTH: i32 = 580;
const MAX_VISIBLE_ROWS: i32 = 6;
const IDM_FAV: u32 = 1;

mod st {
    pub const WS_POPUP: u32 = 0x8000_0000;
    pub const WS_CLIPCHILDREN: u32 = 0x0200_0000;
    pub const WS_EX_TOPMOST: u32 = 0x0000_0008;
    pub const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
    pub const WS_EX_NOACTIVATE: u32 = 0x0800_0000;
}

struct Popup {
    hwnd: HWND,
    dialog: HWND,
    entries: Vec<PopupEntry>,
    pending_entries: Option<Vec<PopupEntry>>,
    group_heads: [i32; 3],
    parent_hints: Vec<String>,
    /// 上次读到的已打开文件夹，下次显示时先用它，避免列表跳动。
    open_cache: Vec<String>,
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
            paint::ui_font(s(14), 600),
            paint::ui_font(s(12), 400),
            paint::ui_font(s(11), 600),
            paint::heading_font(s(16), 600),
        )
    }
}

pub fn init() -> windows::core::Result<()> {
    ensure_nav_worker();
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

        let dpi = GetDpiForWindow(hwnd).max(96) as i32;
        let (font_name, font_path, font_group, font_title) = make_fonts(dpi);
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
                entries: Vec::new(),
                pending_entries: None,
                group_heads: [-1; 3],
                parent_hints: Vec::new(),
                open_cache: Vec::new(),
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

/// 计算列表区（扣除顶栏与错误提示后的客户区矩形）。
fn list_area(hwnd: HWND) -> RECT {
    let mut rc = RECT::default();
    let _ = unsafe { GetClientRect(hwnd, &mut rc) };
    let inset = sc(INSET);
    let head = sc(HEAD_H);
    let notice = POPUP.with(|c| {
        c.borrow()
            .as_ref()
            .map_or(0, |p| if p.notice.is_some() { sc(NOTICE_H + 4) } else { 0 })
    });
    RECT {
        left: inset,
        top: inset + head + notice,
        right: (rc.right - inset).max(inset),
        bottom: (rc.bottom - inset).max(inset + head + notice),
    }
}

fn list_geometry(hwnd: HWND) -> ListGeometry<3> {
    let area = list_area(hwnd);
    POPUP.with(|c| {
        c.borrow()
            .as_ref()
            .map(|p| {
                ListGeometry {
                    heads: p.group_heads,
                    header_h: GROUP_H * p.dpi / 96,
                    ..ListGeometry::plain(p.entries.len() as i32, p.item_h, area.bottom - area.top)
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

/// 每行注册独立提示区域，悬停可查看完整名称与路径。
fn rebuild_tooltips() {
    let Some((tooltip, hwnd, old_count, entries)) = POPUP.with(|c| {
        c.borrow()
            .as_ref()
            .map(|p| (p.tooltip, p.hwnd, p.tooltip_text.len(), p.entries.clone()))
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
        p.tooltip_text = entries
            .iter()
            .map(|e| crate::wide(&format!("{}\n{}", leaf_of(&e.path), e.path)))
            .collect();
        p.tooltip_text
            .iter_mut()
            .enumerate()
            .filter(|(i, _)| !entries[*i].path.is_empty())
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
    let (same_dialog, open_cache, old_entries) = POPUP.with(|c| {
        c.borrow()
            .as_ref()
            .map_or((false, Vec::new(), Vec::new()), |p| {
                (p.dialog == dialog, p.open_cache.clone(), p.latest_entries().to_vec())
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
    let dead: Vec<String> = old_entries
        .iter()
        .filter(|e| e.dead)
        .map(|e| e.path.clone())
        .collect();
    mark_dead(&mut entries, &dead);
    if entries.is_empty() {
        hide();
        return;
    }
    POPUP.with(|c| {
        if let Some(p) = c.borrow_mut().as_mut() {
            p.dialog = dialog;
            p.colors = s.popup_colors;
            if !same_dialog {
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
    set_entries(entries);
    reposition(dialog, hwnd);
    unsafe {
        if loading {
            SetTimer(Some(hwnd), LOADING_TIMER, LOADING_TIMEOUT_MS, None);
        }
        let _ = ShowWindow(hwnd, SW_SHOWNA);
    }
}

fn post_paths(hwnd: isize, msg: u32, paths: Vec<String>) {
    let raw = Box::into_raw(Box::new(paths));
    let target = HWND(hwnd as *mut c_void);
    let posted = unsafe { PostMessageW(Some(target), msg, WPARAM(0), LPARAM(raw as isize)) };
    if posted.is_err() {
        drop(unsafe { Box::from_raw(raw) });
    }
}

fn start_reader(hwnd: HWND, read_open: bool, favorites: &[String], recent: &[String]) -> bool {
    if READER_RUNNING.swap(true, Ordering::AcqRel) {
        return false;
    }
    let hwnd_raw = hwnd.0 as isize;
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
            merge_open(p.latest_entries(), visible_open, &favorites, &recent)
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
        let (has_notice, by_system) = POPUP.with(|c| {
            c.borrow()
                .as_ref()
                .map(|p| (p.notice.is_some(), p.rounded_by_system))
                .unwrap_or_default()
        });
        let mut w = (r.right - r.left).clamp(sc(300), sc(MAX_WIDTH));
        let notice_h = if has_notice { sc(NOTICE_H + 4) } else { 0 };
        let inset = sc(INSET);
        let head_h = sc(HEAD_H);
        let geom = list_geometry(hwnd);
        let rows = geom.count.clamp(1, MAX_VISIBLE_ROWS);
        let chrome_h = inset * 2 + head_h + notice_h;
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

        let _ = MoveWindow(hwnd, x, y, w, h, true);
        clamp_scroll(hwnd);
        update_tooltip_rects();
        if !by_system {
            let d = sc(14);
            let rgn = CreateRoundRectRgn(0, 0, w + 1, h + 1, d, d);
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
        } else if fg != hwnd {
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
    if let Some(hwnd) = popup_hwnd() {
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
    let Some(entry) = usize::try_from(idx).ok().and_then(entry_at) else {
        return;
    };
    if entry.source == EntrySource::Loading {
        return;
    }
    let path = entry.path;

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
        if let Some(dialog) = current_dialog() {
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

    POPUP.with(|cell| {
        let state = cell.borrow();
        let Some(p) = state.as_ref() else { return };
        paint::buffered(hdc, rc, |mem, lrc| unsafe {
            paint::fill_rect(mem, lrc, t.bg);
            SetBkMode(mem, TRANSPARENT);
            if !p.rounded_by_system {
                paint::round_rect(mem, lrc, sc(6), t.bg, Some(t.border_strong), t.bg);
            }
            let inset = sc(INSET);
            let mut heading = RECT {
                left: inset + sc(4), top: inset,
                right: lrc.right - inset - sc(4), bottom: inset + sc(HEAD_H),
            };
            draw_text(mem, "目录簿", &mut heading, t.fg, p.font_title, text_flags);
            let count = p.entries.iter().filter(|e| e.source != EntrySource::Loading).count();
            draw_text(mem, &format!("{count} 个位置"), &mut heading, t.path_fg, p.font_path,
                windows::Win32::Graphics::Gdi::DT_RIGHT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX);
            if let Some(text) = &p.notice {
                let band = RECT {
                    left: inset, top: inset + sc(HEAD_H),
                    right: lrc.right - inset, bottom: inset + sc(HEAD_H + NOTICE_H),
                };
                paint::round_rect(mem, band, sc(4), t.err_bg, Some(t.err), t.bg);
                let mut msg = RECT { left: band.left + sc(8), right: band.right - sc(8), ..band };
                draw_text(mem, text, &mut msg, t.err, p.font_path, text_flags | DT_END_ELLIPSIS);
            }

            let thumb = scroll_thumb(g.total(), g.view_h, p.scroll_y, sc(26));
            let right = area.right - if thumb.is_some() { sc(12) } else { 0 };
            let origin = area.top - p.scroll_y as i32;
            paint::clipped(mem, area, || {
                for (index, label) in g.heads.iter().zip(["已打开", "收藏", "最近打开"]) {
                    if *index < 0 { continue; }
                    let bottom = origin + g.row_top(*index);
                    let top = bottom - g.header_h;
                    if bottom <= area.top || top >= area.bottom { continue; }
                    paint::fill_rect(mem, RECT {left: area.left, top, right, bottom: top + sc(1).max(1)}, t.border);
                    let mut hr = RECT { left: area.left + sc(4), top: top + sc(2), right, bottom };
                    draw_text(mem, label, &mut hr, t.path_fg, p.font_group, text_flags);
                }
                let Some((first, last)) = g.visible(p.scroll_y) else { return };
                for i in first..=last {
                    let entry = &p.entries[i as usize];
                    let top = origin + g.row_top(i);
                    let row = RECT { left: area.left, top, right, bottom: top + g.item_h - sc(1) };
                    let pad = sc(8);
                    let mut text_row = RECT { left: row.left + pad, right: row.right - pad, ..row };
                    if entry.source == EntrySource::Loading {
                        draw_text(mem, "正在读取已打开的文件夹…", &mut text_row, t.path_fg,
                            p.font_path, text_flags | DT_END_ELLIPSIS);
                        continue;
                    }
                    let base = if entry.dead {
                        t.alt_bg
                    } else if p.colors.enabled {
                        match entry.source {
                            EntrySource::Open => p.colors.open,
                            EntrySource::Favorite => p.colors.favorite,
                            EntrySource::Recent => p.colors.recent,
                            EntrySource::Loading => t.bg,
                        }
                    } else { t.bg };
                    let active = p.active == i && !entry.dead;
                    let bg = if active { tinted(base, t.accent) }
                        else if p.hover == i && !entry.dead { tinted(base, t.sel_bg) }
                        else { base };
                    if bg != t.bg || active {
                        paint::round_rect(mem, row, sc(3), bg, active.then_some(t.accent), t.bg);
                    }
                    let mut name_rc = RECT { top: top + sc(2), bottom: top + sc(22), ..text_row };
                    if entry.dead {
                        let label = "已失效";
                        let width = measure_in(mem, p.font_group, label);
                        let mut msg = RECT {left: name_rc.right - width, ..name_rc};
                        draw_text(mem, label, &mut msg, readable_on(bg, t.path_fg), p.font_group, text_flags);
                        name_rc.right = msg.left - sc(5);
                    }
                    let hint = &p.parent_hints[i as usize];
                    if !hint.is_empty() {
                        let hint_room = (name_rc.right - name_rc.left) / 2;
                        let mut prefix = RECT {
                            right: name_rc.left + measure_in(mem, p.font_name, hint).min(hint_room), ..name_rc
                        };
                        draw_text(mem, hint, &mut prefix, readable_on(bg, t.accent),
                            p.font_name, text_flags | DT_END_ELLIPSIS);
                        name_rc.left = prefix.right + sc(5);
                        let mut slash = RECT { right: name_rc.left + sc(8), ..name_rc };
                        draw_text(mem, "/", &mut slash, readable_on(bg, t.path_fg), p.font_path, text_flags);
                        name_rc.left = slash.right + sc(4);
                    }
                    draw_text(mem, leaf_of(&entry.path), &mut name_rc,
                        readable_on(bg, if entry.dead { t.path_fg } else { t.fg }), p.font_name,
                        text_flags | DT_END_ELLIPSIS);
                    let mut path_rc = RECT { top: top + sc(22), ..text_row };
                    draw_text(mem, &entry.path, &mut path_rc, readable_on(bg, t.path_fg),
                        p.font_path, text_flags | DT_PATH_ELLIPSIS);
                }
            });

            if let Some((top, h)) = thumb {
                let sw = sc(5);
                let left = area.right - sw - sc(1);
                let bar = RECT { left, top: area.top + top, right: left + sw, bottom: area.top + top + h };
                paint::round_rect(mem, bar, sw, t.thumb, None, t.bg);
            }
        });
    });
    let _ = EndPaint(hwnd, &ps);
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
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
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
            if start_thumb_drag(hwnd, x, y) {
                return LRESULT(0);
            }
            let idx = index_at_point(hwnd, x, y);
            if let Some(entry) = usize::try_from(idx).ok().and_then(entry_at) {
                if !entry.path.is_empty() {
                    POPUP.with(|c| {
                        if let Some(p) = c.borrow_mut().as_mut() { p.pressed_path = Some(entry.path); }
                    });
                    SetCapture(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (dragging, pressed) = POPUP.with(|c| {
                c.borrow_mut().as_mut().map(|p| (p.drag_grab.take().is_some(), p.pressed_path.take()))
                    .unwrap_or_default()
            });
            if dragging || pressed.is_some() {
                let (x, y) = xy(lp);
                let idx = index_at_point(hwnd, x, y);
                if let Some(path) = pressed {
                    if usize::try_from(idx).ok().and_then(entry_at)
                        .is_some_and(|e| e.path.eq_ignore_ascii_case(&path)) {
                        click_entry(idx);
                    }
                }
                let _ = ReleaseCapture();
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
                    let ch = p.hover != idx;
                    p.hover = idx;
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
                    let ch = p.hover != -1;
                    p.hover = -1;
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
            let dpi = ((wp.0 & 0xFFFF) as i32).max(96);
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
            if let Some(tip) = POPUP.with(|c| c.borrow().as_ref().map(|p| p.tooltip)) {
                send(tip, TTM_SETMAXTIPWIDTH, 0, (dpi * MAX_WIDTH / 96) as isize);
            }
            relayout();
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
