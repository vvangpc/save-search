//! 保存/打开对话框下方的快选浮窗（方案 B 极净浅色 · 纯自绘平滑列表）。
//!
//! - 淘汰原生 LISTBOX，使用纯自绘双缓冲列表：支持悬停高亮、现代细圆角滚动条、
//!   右上柔和来源胶囊与克制极浅微底色（兼容设置里的自定义三色与开关）。
//! - 无边框置顶、`WS_EX_NOACTIVATE`（点击不抢对话框焦点）。
//! - 对话框跳转迁至专有 STA 后台线程执行并复用 UIA 对象，彻底避免目标程序卡顿时冻结主线程。

use std::cell::RefCell;
use std::ffi::c_void;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use ss_shell::NavError;
use ss_ui_model::{
    initial_entries, leaf_of, mark_dead, merge_open, scroll_from_thumb, scroll_thumb,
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
const ITEM_H: i32 = 58;
const INSET: i32 = 8;
const HEAD_H: i32 = 22;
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
    font_pill: HFONT,
    item_h: i32,
    dpi: i32,
    rounded_by_system: bool,
    scroll_y: f32,
    hover: i32,
    active: i32,
    drag_grab: Option<i32>,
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

fn make_fonts(dpi: i32) -> (HFONT, HFONT, HFONT) {
    let s = |v: i32| v * dpi / 96;
    unsafe {
        (
            paint::ui_font(s(14), 600),
            paint::ui_font(s(12), 400),
            paint::ui_font(s(11), 600),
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
        let (font_name, font_path, font_pill) = make_fonts(dpi);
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
                open_cache: Vec::new(),
                colors: ss_config::PopupColors::default(),
                tooltip,
                tooltip_text: Vec::new(),
                notice: None,
                font_name,
                font_path,
                font_pill,
                item_h: dpi * ITEM_H / 96,
                dpi,
                rounded_by_system,
                scroll_y: 0.0,
                hover: -1,
                active: -1,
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

fn list_geometry(hwnd: HWND) -> ListGeometry {
    let area = list_area(hwnd);
    POPUP.with(|c| {
        c.borrow()
            .as_ref()
            .map(|p| {
                ListGeometry::plain(
                    p.entries.len() as i32,
                    p.item_h,
                    (area.bottom - area.top).max(0),
                )
            })
            .unwrap_or(ListGeometry::plain(0, ITEM_H, 0))
    })
}

fn index_at_point(hwnd: HWND, x: i32, y: i32) -> i32 {
    let area = list_area(hwnd);
    if x < area.left || x >= area.right || y < area.top || y >= area.bottom {
        return -1;
    }
    let scroll_y = POPUP.with(|c| c.borrow().as_ref().map_or(0.0, |p| p.scroll_y));
    list_geometry(hwnd)
        .index_at(y - area.top, scroll_y)
        .unwrap_or(-1)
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
    let Some((tooltip, hwnd, count, item_h, scroll_y)) = POPUP.with(|c| {
        c.borrow()
            .as_ref()
            .map(|p| (p.tooltip, p.hwnd, p.tooltip_text.len(), p.item_h, p.scroll_y))
    }) else {
        return;
    };
    let area = list_area(hwnd);
    let sy = scroll_y as i32;
    for i in 0..count {
        let top = area.top + i as i32 * item_h - sy;
        let bottom = top + item_h;
        let rect = if bottom <= area.top || top >= area.bottom {
            RECT::default()
        } else {
            RECT {
                left: area.left,
                top: top.max(area.top),
                right: area.right,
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
        if p.entries == entries {
            return false;
        }
        p.entries = entries;
        if p.active >= p.entries.len() as i32 {
            p.active = -1;
        }
        true
    });
    if !changed {
        return;
    }
    clamp_scroll(hwnd);
    rebuild_tooltips();
    let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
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
                (p.dialog == dialog, p.open_cache.clone(), p.entries.clone())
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
            merge_open(&p.entries, visible_open, &favorites, &recent)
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
            let mut e = p.entries.clone();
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
                        let mut list = p.entries.clone();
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
        let (count, item_h, has_notice, by_system) = POPUP.with(|c| {
            c.borrow()
                .as_ref()
                .map(|p| (p.entries.len().max(1) as i32, p.item_h, p.notice.is_some(), p.rounded_by_system))
                .unwrap_or((1, ITEM_H, false, false))
        });
        let w = (r.right - r.left).clamp(sc(340), sc(MAX_WIDTH));
        let notice_h = if has_notice { sc(NOTICE_H + 4) } else { 0 };
        let inset = sc(INSET);
        let head_h = sc(HEAD_H);
        let rows = count.min(MAX_VISIBLE_ROWS);
        let chrome_h = inset * 2 + head_h + notice_h;
        let mut h = rows * item_h + chrome_h;

        let mut x = r.left + (r.right - r.left - w) / 2;
        let mut y = r.bottom + sc(4);

        let hmon = MonitorFromWindow(dialog, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hmon, &mut mi).as_bool() {
            let wr = mi.rcWork;
            let work_h = (wr.bottom - wr.top).max(1);
            let gap = sc(4);
            let below = (wr.bottom - r.bottom - gap).clamp(0, work_h);
            let above = (r.top - gap - wr.top).clamp(0, work_h);
            if below >= h {
                y = r.bottom + gap;
            } else if above >= h {
                y = r.top - gap - h;
            } else {
                let below_rows = ((below - chrome_h).max(0) / item_h).min(rows);
                let above_rows = ((above - chrome_h).max(0) / item_h).min(rows);
                let visible_rows = below_rows.max(above_rows);
                if visible_rows > 0 {
                    h = visible_rows * item_h + chrome_h;
                    y = if below_rows >= above_rows {
                        r.bottom + gap
                    } else {
                        r.top - gap - h
                    };
                } else {
                    h = (item_h + chrome_h).min(work_h);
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
        0x002A_170F
    } else {
        0x00FF_FFFF
    }
}

/// 生成路径内嵌浅色带：把卡片底色向纯白提亮柔和过渡。
fn path_band_color(row: u32, surface: u32) -> u32 {
    let ch = |shift: u32| {
        ((((row >> shift) & 0xff) + 3 * ((surface >> shift) & 0xff)) / 4) << shift
    };
    ch(0) | ch(8) | ch(16)
}

unsafe fn paint_popup(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let hdc = BeginPaint(hwnd, &mut ps);
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let t = theme::current();
    let area = list_area(hwnd);
    let g = list_geometry(hwnd);

    let snapshot = POPUP.with(|c| {
        c.borrow().as_ref().map(|p| {
            (
                p.entries.clone(),
                p.colors,
                p.notice.clone(),
                p.font_name,
                p.font_path,
                p.font_pill,
                p.scroll_y,
                p.hover,
                p.active,
                p.rounded_by_system,
            )
        })
    });

    paint::buffered(hdc, rc, |mem, lrc| unsafe {
        paint::fill_rect(mem, lrc, t.shell_bg);
        SetBkMode(mem, TRANSPARENT);
        let Some((entries, colors, notice, fn_name, fn_path, fn_pill, scroll_y, hover, active, by_sys)) = snapshot else {
            return;
        };

        // Win10 下绘制 1px 柔和圆角外框（Win11 由 DWM 接管）
        if !by_sys {
            paint::round_rect(mem, lrc, sc(10), t.shell_bg, Some(t.border_strong), t.shell_bg);
        }

        let inset = sc(INSET);
        // 顶部精简标题提示行
        let head_rc = RECT {
            left: inset + sc(4),
            top: inset,
            right: lrc.right - inset - sc(4),
            bottom: inset + sc(HEAD_H),
        };
        let mut hl = head_rc;
        draw_text(
            mem,
            "快捷跳转位置 · 单击切换目录",
            &mut hl,
            t.path_fg,
            fn_pill,
            DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );
        let mut hr = head_rc;
        draw_text(
            mem,
            "右键管理收藏",
            &mut hr,
            t.path_fg,
            fn_pill,
            windows::Win32::Graphics::Gdi::DT_RIGHT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );

        // 错误提示横幅（如果有）
        if let Some(ref text) = notice {
            let band = RECT {
                left: inset,
                top: inset + sc(HEAD_H),
                right: lrc.right - inset,
                bottom: inset + sc(HEAD_H + NOTICE_H),
            };
            paint::round_rect(mem, band, sc(7), t.err_bg, Some(t.err), t.shell_bg);
            let mut tr = RECT {
                left: band.left + sc(10),
                right: band.right - sc(10),
                ..band
            };
            draw_text(
                mem,
                text,
                &mut tr,
                t.err,
                fn_path,
                DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS,
            );
        }

        // 是否需要给细滚动条留出右侧呼吸空间
        let thumb = scroll_thumb(g.total(), g.view_h, scroll_y, sc(26));
        let card_right = if thumb.is_some() {
            area.right - sc(10)
        } else {
            area.right
        };

        let sy = scroll_y as i32;
        paint::clipped(mem, area, || {
            if let Some((first, last)) = g.visible(scroll_y) {
                for i in first..=last {
                    let Some(entry) = entries.get(i as usize) else {
                        continue;
                    };
                    let y = area.top + g.row_top(i) - sy;
                    // 只绘制至少部分位于 list_area 内的行
                    if y + g.item_h <= area.top || y >= area.bottom {
                        continue;
                    }
                    let card = RECT {
                        left: area.left,
                        top: y + sc(2),
                        right: card_right,
                        bottom: y + g.item_h - sc(3),
                    };
                    if entry.source == EntrySource::Loading {
                        paint::round_rect(mem, card, sc(8), t.bg, Some(t.border), t.shell_bg);
                        let mut lr = RECT {
                            left: card.left + sc(12),
                            right: card.right - sc(12),
                            ..card
                        };
                        draw_text(
                            mem,
                            "正在读取已打开的资源管理器文件夹…",
                            &mut lr,
                            t.path_fg,
                            fn_path,
                            DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS,
                        );
                        continue;
                    }

                    let is_hover = i == hover && !entry.dead;
                    let is_active = i == active && !entry.dead;
                    let base_bg = if entry.dead {
                        t.alt_bg
                    } else if !colors.enabled {
                        t.bg
                    } else {
                        match entry.source {
                            EntrySource::Open => colors.open,
                            EntrySource::Favorite => colors.favorite,
                            EntrySource::Recent => colors.recent,
                            EntrySource::Loading => t.bg,
                        }
                    };
                    let row_bg = if is_hover {
                        // 悬停时柔和混合一点选中微蓝，保持自定义色相同时给足交互反馈
                        if !colors.enabled { t.hover_bg } else { path_band_color(t.sel_bg, base_bg) }
                    } else {
                        base_bg
                    };
                    let border_col = if is_hover || is_active {
                        Some(t.accent)
                    } else {
                        Some(t.border)
                    };
                    paint::round_rect(mem, card, sc(8), row_bg, border_col, t.shell_bg);

                    let pad = sc(10);
                    let (source, pill_bg, pill_fg) = match (entry.source, entry.dead) {
                        (EntrySource::Favorite, true) => ("收藏 · 已失效", t.pill_dead_bg, t.pill_dead_fg),
                        (_, true) => ("已失效", t.pill_dead_bg, t.pill_dead_fg),
                        (EntrySource::Open, false) => ("已打开", t.pill_open_bg, t.pill_open_fg),
                        (EntrySource::Favorite, false) => ("收藏", t.pill_fav_bg, t.pill_fav_fg),
                        (EntrySource::Recent, false) => ("最近打开", t.pill_recent_bg, t.pill_recent_fg),
                        (EntrySource::Loading, false) => ("", t.alt_bg, t.path_fg),
                    };

                    // 右上柔和来源胶囊
                    let pill_text_w = measure_in(mem, fn_pill, source);
                    let pill_w = pill_text_w + sc(14);
                    let pill_h = sc(18);
                    let pill_rc = RECT {
                        left: card.right - pad - pill_w,
                        top: card.top + sc(5),
                        right: card.right - pad,
                        bottom: card.top + sc(5) + pill_h,
                    };
                    paint::round_rect(mem, pill_rc, pill_h / 2, pill_bg, None, row_bg);
                    let mut pr = pill_rc;
                    draw_text(
                        mem,
                        source,
                        &mut pr,
                        pill_fg,
                        fn_pill,
                        windows::Win32::Graphics::Gdi::DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
                    );

                    // 左上文件夹名称（粗体高对比）
                    let name_fg = readable_on(row_bg, if entry.dead { t.path_fg } else { t.fg });
                    let mut r1 = RECT {
                        left: card.left + pad,
                        top: card.top + sc(4),
                        right: pill_rc.left - sc(8),
                        bottom: card.top + sc(25),
                    };
                    draw_text(
                        mem,
                        leaf_of(&entry.path),
                        &mut r1,
                        name_fg,
                        fn_name,
                        DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS,
                    );

                    // 下方浅色路径带，长路径从中间省略。
                    let band = RECT {
                        left: card.left + pad,
                        top: card.top + sc(28),
                        right: card.right - pad,
                        bottom: card.bottom - sc(5),
                    };
                    let band_bg = path_band_color(row_bg, t.bg);
                    paint::round_rect(mem, band, sc(4), band_bg, None, row_bg);
                    let mut r2 = RECT {
                        left: band.left + sc(6),
                        right: band.right - sc(6),
                        ..band
                    };
                    draw_text(
                        mem,
                        &entry.path,
                        &mut r2,
                        readable_on(band_bg, t.path_fg),
                        fn_path,
                        DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_PATH_ELLIPSIS,
                    );
                }
            }
        });

        // 现代细圆角滚动条
        if let Some((top, h)) = thumb {
            let sw = sc(5);
            let sx = area.right - sw - sc(1);
            let tr = RECT {
                left: sx,
                top: area.top + top + sc(2),
                right: sx + sw,
                bottom: area.top + top + h - sc(2),
            };
            paint::round_rect(mem, tr, sw, t.thumb, None, t.shell_bg);
        }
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
            let rest = POPUP.with(|c| c.borrow().as_ref().map(|p| without_loading(&p.entries)));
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
            if idx >= 0 {
                click_entry(idx);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let dragging = POPUP.with(|c| {
                c.borrow_mut()
                    .as_mut()
                    .is_some_and(|p| p.drag_grab.take().is_some())
            });
            if dragging {
                let _ = ReleaseCapture();
            }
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
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let dpi = ((wp.0 & 0xFFFF) as i32).max(96);
            let (font_name, font_path, font_pill) = make_fonts(dpi);
            let item_h = dpi * ITEM_H / 96;
            let old = POPUP.with(|c| {
                c.borrow_mut().as_mut().map(|p| {
                    let old = [p.font_name, p.font_path, p.font_pill];
                    let old_dpi = p.dpi.max(1);
                    p.font_name = font_name;
                    p.font_path = font_path;
                    p.font_pill = font_pill;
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
