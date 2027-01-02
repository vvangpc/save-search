//! SaveSearch 主程序：常驻后台托盘应用。
//!
//! 在这里编排托盘、索引线程、热键、Shell 钩子、搜索窗与浮窗。

mod autostart;
mod dlgpopup;
mod icons;
mod meta;
mod paint;
mod queue;
mod search_worker;
mod searchwin;
mod settings_win;
mod theme;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use parking_lot::{Mutex, RwLock};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    GetLastError, ERROR_ALREADY_EXISTS, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows::Win32::Storage::FileSystem::GetLogicalDrives;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Accessibility::{SetWinEventHook, HWINEVENTHOOK};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_NOREPEAT,
};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_WARNING, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::*;

/// 托盘图标回调消息（WM_APP 区间，避免与系统消息冲突）。
const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
const WM_AUTOSTART_RESULT: u32 = WM_APP + 42;
static TRAY_HWND: AtomicIsize = AtomicIsize::new(0);
/// 托盘图标固定 ID。
const TRAY_UID: u32 = 1;
/// 菜单项：打开搜索。
const IDM_OPEN: u32 = 40002;
/// 菜单项：设置。
const IDM_SETTINGS: u32 = 40003;
/// 菜单项：退出。
const IDM_EXIT: u32 = 40001;

/// "TaskbarCreated" 注册消息 id（资源管理器重启后需重建托盘图标）。
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

/// 全局目录/缓存目录句柄：供 wndproc 在关机/注销（WM_QUERYENDSESSION）时抢救性保存索引。
static CATALOG: OnceLock<searchwin::SharedCatalog> = OnceLock::new();
static CACHE_DIR: OnceLock<PathBuf> = OnceLock::new();
/// 搜索窗句柄（整数形式，供后台线程发消息）。
static SEARCH_HWND: AtomicIsize = AtomicIsize::new(0);
/// 上次成功读取文件变更的时间（Unix 秒），0 表示还没有。
static LAST_SYNC: AtomicU64 = AtomicU64::new(0);
static CACHE_PUBLISH: Mutex<()> = Mutex::new(());
static REBUILDING: AtomicBool = AtomicBool::new(false);
/// 正在进行轻量遍历的非 NTFS 移动盘取消令牌表（防重扫且拔出时可立即中止）。
static ACTIVE_WALK_SCANS: Mutex<BTreeMap<char, Arc<AtomicBool>>> = Mutex::new(BTreeMap::new());
/// 上一次观测到的逻辑盘符位掩码，用于在通用设备事件下精准捕获插拔盘符。
static LAST_DRIVE_MASK: AtomicU32 = AtomicU32::new(0);

/// 当前是否正在后台重建索引（供仪表盘展示动画与状态胶囊）。
pub(crate) fn is_rebuilding() -> bool {
    REBUILDING.load(Ordering::Relaxed)
}
/// 当前注册成功的全局热键。
static CURRENT_HOTKEY: Mutex<Option<ss_ui_model::Hotkey>> = Mutex::new(None);
const HOTKEY_ID: i32 = 1;

unsafe fn register_hotkey(h: ss_ui_model::Hotkey) -> bool {
    // MOD_NOREPEAT：长按不重复触发
    let mods = HOT_KEY_MODIFIERS(h.modifiers) | MOD_NOREPEAT;
    RegisterHotKey(None, HOTKEY_ID, mods, h.key).is_ok()
}

/// 启动时的热键没有注册成功（被其他程序占用）。
pub(crate) fn hotkey_failed() -> bool {
    CURRENT_HOTKEY.lock().is_none()
}

/// 改用新的全局热键。新组合被占用时恢复旧的，并返回 false。必须在主线程调用。
pub(crate) fn apply_hotkey(new: ss_ui_model::Hotkey) -> bool {
    let mut current = CURRENT_HOTKEY.lock();
    if *current == Some(new) {
        return true;
    }
    unsafe {
        if current.is_some() {
            let _ = UnregisterHotKey(None, HOTKEY_ID);
        }
        if register_hotkey(new) {
            *current = Some(new);
            true
        } else {
            if let Some(old) = *current {
                register_hotkey(old);
            }
            false
        }
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 距离上次读取文件变更的秒数。
pub(crate) fn synced_secs_ago() -> Option<u64> {
    match LAST_SYNC.load(Ordering::Relaxed) {
        0 => None,
        t => Some(unix_now().saturating_sub(t)),
    }
}

pub(crate) fn post_to_search(msg: u32) {
    let raw = SEARCH_HWND.load(Ordering::Relaxed);
    if raw != 0 {
        let h = HWND(raw as *mut core::ffi::c_void);
        let _ = unsafe { PostMessageW(Some(h), msg, WPARAM(0), LPARAM(0)) };
    }
}

/// 旧索引继续服务，序列化与 fsync 均在 catalog 锁外完成。
fn install_rebuilt(
    catalog: &searchwin::SharedCatalog,
    idx: ss_core::Index,
    position: Option<(u64, i64)>,
    prepare: impl FnOnce(&ss_core::Index) -> std::io::Result<ss_core::PreparedIndex>,
) {
    let staged = prepare(&idx);
    // 与退出时的保存排序，避免较旧的快照最后覆盖磁盘。
    let _publish = CACHE_PUBLISH.lock();
    {
        let mut lock = catalog.write();
        let Some(cat) = lock.as_mut() else { return };
        match position {
            Some((jid, from)) => {
                if !cat.replace_index_if_current(idx, jid, from) {
                    return;
                }
            }
            None => cat.replace_index(idx),
        }
    }
    if let Err(e) = staged.and_then(|s| s.commit()) {
        eprintln!("保存重建索引缓存失败：{e}");
    }
}

fn start_index_loading(
    catalog: searchwin::SharedCatalog,
    cache_dir: PathBuf,
    discover: impl FnOnce() -> (ss_core::Catalog, Vec<char>) + Send + 'static,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let (pending_cat, letters) = discover();
        *catalog.write() = Some(pending_cat);
        if letters.is_empty() {
            post_to_search(searchwin::WM_APP_INDEX_READY);
        } else {
            for letter in letters {
                let catalog2 = catalog.clone();
                let cache2 = cache_dir.clone();
                std::thread::spawn(move || {
                    let outcome =
                        ss_core::Catalog::load_or_build_drive(&cache2, letter, &|l, state| {
                            if let Some(c) = catalog2.write().as_mut() {
                                c.set_drive_progress(l, state.clone());
                            }
                            if searchwin::record_index_state(l, state) {
                                post_to_search(searchwin::WM_APP_INDEX_PROGRESS);
                            }
                        });
                    match outcome {
                        Ok((idx, warning)) => {
                            if let Some(c) = catalog2.write().as_mut() {
                                c.insert_loaded_drive(idx, warning);
                            }
                            searchwin::record_index_state(letter, ss_core::DriveState::Ready);
                            LAST_SYNC.store(unix_now(), Ordering::Relaxed);
                        }
                        Err(reason) => {
                            if let Some(c) = catalog2.write().as_mut() {
                                c.mark_drive_failed(letter, reason.clone());
                            }
                            searchwin::record_index_state(
                                letter,
                                ss_core::DriveState::Failed { reason },
                            );
                        }
                    }
                    post_to_search(searchwin::WM_APP_INDEX_READY);
                    settings_win::post_refresh();
                });
            }
        }
    })
}

/// 将卷广播位掩码拆解为大写盘符列表（跳过软驱 A/B）。
fn letters_from_mask(mask: u32) -> Vec<char> {
    (2..26u32)
        .filter(|i| mask & (1 << i) != 0)
        .map(|i| (b'A' + i as u8) as char)
        .collect()
}

fn drive_present(letter: char) -> bool {
    let up = letter.to_ascii_uppercase();
    up.is_ascii_uppercase()
        && (unsafe { GetLogicalDrives() } & (1u32 << (up as u32 - b'A' as u32))) != 0
}

/// 后台对单个可移动/非 NTFS 盘做轻量目录遍历并热插进 `Catalog`（零句柄驻留，不落盘）。
fn spawn_walk_drive(catalog: searchwin::SharedCatalog, letter: char, retry_mount: bool) {
    let letter = letter.to_ascii_uppercase();
    if !letter.is_ascii_uppercase() {
        return;
    }
    let cancel = {
        let mut scans = ACTIVE_WALK_SCANS.lock();
        if scans.contains_key(&letter) {
            return;
        }
        let flag = Arc::new(AtomicBool::new(false));
        scans.insert(letter, flag.clone());
        flag
    };
    std::thread::spawn(move || {
        // 刚插入瞬间卷文件系统可能尚未就绪，最多短等待重试 2 次
        let mut ready = false;
        let attempts = if retry_mount { 3 } else { 1 };
        for i in 0..attempts {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            if ss_core::removable_walk_drives().contains(&letter) {
                ready = true;
                break;
            }
            if i + 1 < attempts {
                std::thread::sleep(Duration::from_millis(250));
            }
        }
        if ready && !cancel.load(Ordering::Relaxed) {
            if let Ok(idx) = ss_core::build_walk_index_for_drive(letter, Some(&cancel)) {
                if drive_present(letter) && !cancel.load(Ordering::Relaxed) {
                    if let Some(c) = catalog.write().as_mut() {
                        c.insert_loaded_drive(idx, None);
                    }
                    post_to_search(searchwin::WM_APP_INDEX_READY);
                    settings_win::post_refresh();
                }
            }
        }
        // 仅移除本次扫描自身的令牌，避免快速拔插时误删新一轮扫描的取消令牌
        let mut scans = ACTIVE_WALK_SCANS.lock();
        if scans.get(&letter).is_some_and(|cur| Arc::ptr_eq(cur, &cancel)) {
            scans.remove(&letter);
        }
    });
}

/// U 盘拔出或消失时立即取消扫描并从 `Catalog` 移除临时索引释放内存（不误动固定 NTFS 盘）。
fn eject_ephemeral_drive(letter: char) {
    let letter = letter.to_ascii_uppercase();
    if let Some(cancel) = ACTIVE_WALK_SCANS.lock().remove(&letter) {
        cancel.store(true, Ordering::Relaxed);
    }
    let Some(cat) = CATALOG.get() else {
        return;
    };
    let removed = cat.write().as_mut().is_some_and(|c| {
        if c.is_drive_ephemeral(letter) {
            c.remove_drive(letter)
        } else {
            false
        }
    });
    if removed {
        post_to_search(searchwin::WM_APP_INDEX_READY);
        settings_win::post_refresh();
    }
}

/// 处理 `WM_DEVICECHANGE` 热插拔事件：插入自动轻量懒索引，拔出立即释放内存。
unsafe fn on_device_change(wparam: WPARAM, lparam: LPARAM) {
    let event = wparam.0 as u32;
    let cur_mask = GetLogicalDrives();
    let prev_mask = LAST_DRIVE_MASK.swap(cur_mask, Ordering::AcqRel);
    let mut arrived = letters_from_mask(cur_mask & !prev_mask);
    let mut removed = letters_from_mask(prev_mask & !cur_mask);

    if (event == DBT_DEVICEARRIVAL || event == DBT_DEVICEREMOVECOMPLETE) && lparam.0 != 0 {
        let hdr = &*(lparam.0 as *const DEV_BROADCAST_HDR);
        if hdr.dbch_devicetype == DBT_DEVTYP_VOLUME {
            let vol = &*(lparam.0 as *const DEV_BROADCAST_VOLUME);
            let mask_letters = letters_from_mask(vol.dbcv_unitmask);
            if event == DBT_DEVICEARRIVAL {
                for l in mask_letters {
                    if !arrived.contains(&l) {
                        arrived.push(l);
                    }
                }
            } else {
                for l in mask_letters {
                    if !removed.contains(&l) {
                        removed.push(l);
                    }
                }
            }
        }
    }

    for l in removed {
        eject_ephemeral_drive(l);
    }
    if let Some(cat) = CATALOG.get() {
        for l in arrived {
            spawn_walk_drive(cat.clone(), l, true);
        }
    }
}

/// 在后台重建这些盘的索引，旧索引继续服务搜索。已有重建在进行时返回 false。
/// 重建失败时会记录到该盘的 `DriveStatus`，成功后立即持久化磁盘缓存（临时移动盘仅刷新内存）。
pub(crate) fn rebuild_drives(letters: Vec<char>) -> bool {
    if REBUILDING.swap(true, Ordering::AcqRel) {
        return false;
    }
    std::thread::spawn(move || {
        for letter in letters {
            let is_ephemeral = CATALOG
                .get()
                .and_then(|cat| cat.read().as_ref().map(|c| c.is_drive_ephemeral(letter)))
                .unwrap_or(false);
            if is_ephemeral {
                if !drive_present(letter) {
                    if let Some(cat) = CATALOG.get() {
                        if let Some(c) = cat.write().as_mut() {
                            c.remove_drive(letter);
                        }
                    }
                } else if let Ok(idx) = ss_core::build_walk_index_for_drive(letter, None) {
                    if let Some(cat) = CATALOG.get() {
                        if let Some(c) = cat.write().as_mut() {
                            c.replace_index(idx);
                        }
                    }
                }
                continue;
            }
            match ss_core::build_index_for_drive(letter) {
                Ok(idx) => {
                    if let (Some(cat), Some(dir)) = (CATALOG.get(), CACHE_DIR.get()) {
                        install_rebuilt(cat, idx, None, |idx| ss_core::Catalog::prepare_drive(dir, idx));
                    }
                }
                Err(e) => {
                    if let Some(cat) = CATALOG.get() {
                        if let Some(c) = cat.write().as_mut() {
                            c.mark_drive_failed(letter, format!("重建索引失败：{e}"));
                        }
                    }
                }
            }
        }
        REBUILDING.store(false, Ordering::Release);
        post_to_search(searchwin::WM_APP_INDEX_READY);
        settings_win::post_refresh();
    });
    true
}

/// 保存索引缓存（正常退出与会话结束共用）。
fn save_catalog_cache() {
    let _publish = CACHE_PUBLISH.lock();
    if let (Some(cat), Some(dir)) = (CATALOG.get(), CACHE_DIR.get()) {
        if let Some(c) = cat.read().as_ref() {
            c.save_all(dir);
        }
    }
}

fn lo_word(x: u32) -> u32 {
    x & 0xFFFF
}

/// 把 &str 写入定长 u16 缓冲并保证 NUL 结尾。
fn fill_u16(dst: &mut [u16], s: &str) {
    let src: Vec<u16> = s.encode_utf16().collect();
    let n = src.len().min(dst.len().saturating_sub(1));
    dst[..n].copy_from_slice(&src[..n]);
    dst[n] = 0;
}

/// 以 NUL 结尾的 UTF-16（菜单项 / 控件文本用）。
pub(crate) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 从 exe 资源（app.rc 的 `1 ICON "app.ico"`）加载应用图标。
/// `cx==0 && cy==0` 取默认大图标尺寸；否则按指定像素尺寸。
/// `LR_SHARED` → 句柄由系统管理，免 `DestroyIcon`，重复加载不泄漏。
pub(crate) fn load_app_icon(cx: i32, cy: i32) -> Option<HICON> {
    unsafe {
        let hmod = GetModuleHandleW(None).ok()?;
        let flags = if cx == 0 && cy == 0 {
            LR_DEFAULTSIZE | LR_SHARED
        } else {
            LR_SHARED
        };
        // MAKEINTRESOURCEW(1)：地址数值就是 app.rc 中的资源编号，不是可解引用的指针。
        // 不能用 dangling::<u16>() 代替：它的地址是对齐值 2，会误查不存在的资源 2。
        let h = LoadImageW(
            Some(HINSTANCE(hmod.0)),
            PCWSTR(std::ptr::without_provenance::<u16>(1)),
            IMAGE_ICON,
            cx,
            cy,
            flags,
        )
        .ok()?; // LoadImageW 返回 HANDLE
        Some(HICON(h.0)) // HANDLE → HICON（同构，取裸指针）
    }
}

unsafe fn add_tray(hwnd: HWND) {
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_UID,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_TRAY_CALLBACK,
        ..Default::default()
    };
    // 托盘按系统小图标尺寸加载自有图标（替代系统默认灰齿轮）。
    if let Some(icon) = load_app_icon(GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON)) {
        nid.hIcon = icon;
    }
    fill_u16(&mut nid.szTip, "SaveSearch");
    let _ = Shell_NotifyIconW(NIM_ADD, &nid);
}

fn post_autostart_result() {
    let raw = TRAY_HWND.load(Ordering::Relaxed);
    if raw != 0 {
        let hwnd = HWND(raw as *mut _);
        let _ = unsafe { PostMessageW(Some(hwnd), WM_AUTOSTART_RESULT, WPARAM(0), LPARAM(0)) };
    }
}

unsafe fn remove_tray(hwnd: HWND) {
    let nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_UID,
        ..Default::default()
    };
    let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
}

unsafe fn show_context_menu(hwnd: HWND) {
    let Ok(menu) = CreatePopupMenu() else {
        return;
    };
    let hk = ss_config::load_settings().hotkey;
    let open_text = wide(&format!("打开搜索\t{hk}"));
    let set_text = wide("设置…");
    let exit_text = wide("退出 SaveSearch");
    let _ = AppendMenuW(menu, MF_STRING, IDM_OPEN as usize, PCWSTR(open_text.as_ptr()));
    let _ = AppendMenuW(menu, MF_STRING, IDM_SETTINGS as usize, PCWSTR(set_text.as_ptr()));
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(menu, MF_STRING, IDM_EXIT as usize, PCWSTR(exit_text.as_ptr()));
    let _ = SetMenuDefaultItem(menu, IDM_OPEN, 0);

    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    // 让菜单点击外部时能正确关闭
    let _ = SetForegroundWindow(hwnd);
    let _ = TrackPopupMenu(
        menu,
        TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
        pt.x,
        pt.y,
        Some(0),
        hwnd,
        None,
    );
    // KB135788：隐藏窗口上的弹出菜单需要事后 Post 一条消息，否则下次点击外部不收起
    let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
    let _ = DestroyMenu(menu);
}

unsafe extern "system" fn wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_AUTOSTART_RESULT => {
            let error = ss_config::load_settings().autostart_error;
            if !settings_win::show_autostart_result(error.as_deref()) {
                if let Some(error) = error {
                    let mut notice = NOTIFYICONDATAW {
                        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                        hWnd: hwnd,
                        uID: TRAY_UID,
                        uFlags: NIF_INFO,
                        dwInfoFlags: NIIF_WARNING,
                        ..Default::default()
                    };
                    fill_u16(&mut notice.szInfoTitle, "SaveSearch 开机自启");
                    fill_u16(&mut notice.szInfo, &error);
                    let _ = Shell_NotifyIconW(NIM_MODIFY, &notice);
                }
            }
            LRESULT(0)
        }
        WM_TRAY_CALLBACK => {
            let event = lo_word(lparam.0 as u32);
            match event {
                WM_LBUTTONUP => searchwin::toggle(),
                WM_RBUTTONUP | WM_CONTEXTMENU => show_context_menu(hwnd),
                _ => {}
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            match lo_word(wparam.0 as u32) {
                IDM_OPEN => searchwin::toggle(),
                IDM_SETTINGS => settings_win::open(),
                IDM_EXIT => {
                    let _ = DestroyWindow(hwnd);
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_DEVICECHANGE => {
            on_device_change(wparam, lparam);
            LRESULT(1)
        }
        WM_QUERYENDSESSION => {
            // 关机/注销不会走消息循环的正常退出路径，这里抢救性保存索引缓存
            save_catalog_cache();
            LRESULT(1) // 允许会话结束
        }
        WM_DESTROY => {
            TRAY_HWND.store(0, Ordering::Relaxed);
            remove_tray(hwnd);
            PostQuitMessage(0);
            LRESULT(0)
        }
        other => {
            let tc = TASKBAR_CREATED.load(Ordering::Relaxed);
            if tc != 0 && other == tc {
                add_tray(hwnd);
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
    }
}

/// 初始化 Win32 托盘应用并运行消息循环。
pub fn run() -> windows::core::Result<()> {
    // 降权右键菜单子进程模式：在获取单实例互斥锁前直接处理并退出。
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--context-menu") && args.len() >= 7 {
        if let (Ok(x), Ok(y)) = (args[2].parse::<i32>(), args[3].parse::<i32>()) {
            unsafe {
                let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            }
            ss_shell::run_context_menu_worker(x, y, &args[4], &args[5], &args[6]);
            return Ok(());
        }
    }

    unsafe {
        // 防多开：同一会话只允许一个实例。已有实例则唤起其搜索框后退出。
        // 句柄绑定到 main 作用域，存活整个进程期间 → Mutex 持续存在作为锁。
        let _instance_mutex = CreateMutexW(None, false, w!("SaveSearch.SingleInstance.Mutex")).ok();
        // GetLastError 必须紧跟 CreateMutexW，中间不能插入其他 Win32 调用（.ok() 是纯 Rust）。
        if GetLastError() == ERROR_ALREADY_EXISTS {
            // 找到已有实例那个隐藏托盘窗口（类名 SaveSearchTrayWnd），让它打开搜索框。
            if let Ok(existing) = FindWindowW(w!("SaveSearchTrayWnd"), PCWSTR::null()) {
                let _ = PostMessageW(
                    Some(existing),
                    WM_COMMAND,
                    WPARAM(IDM_OPEN as usize),
                    LPARAM(0),
                );
            }
            return Ok(());
        }

        ss_shell::enable_deelevated_menu_worker();

        // PerMonitorV2 DPI（清单里也声明了，这里兜底）
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);

        // COM STA（IShellWindows 枚举 / UI Automation 导航需要）
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);

        let settings = ss_config::load_settings();

        let hmodule = GetModuleHandleW(None)?;
        let hinstance = HINSTANCE(hmodule.0);
        let class_name = w!("SaveSearchTrayWnd");

        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinstance,
            lpszClassName: class_name,
            ..Default::default()
        };
        if RegisterClassW(&wc) == 0 {
            return Err(windows::core::Error::from_thread());
        }

        // 注册资源管理器重启广播消息
        TASKBAR_CREATED.store(RegisterWindowMessageW(w!("TaskbarCreated")), Ordering::Relaxed);

        // 隐藏窗口（不调用 ShowWindow），仅用于接收托盘回调与广播消息
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class_name,
            w!("SaveSearch"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinstance),
            None,
        )?;

        TRAY_HWND.store(hwnd.0 as isize, Ordering::Relaxed);
        add_tray(hwnd);

        // 索引缓存目录：%LOCALAPPDATA%\SaveSearch\cache
        let cache_dir = cache_dir();

        // 先创建搜索窗（隐藏），再后台「读缓存/全量构建」；建完 PostMessage 回填盘符下拉
        let catalog: searchwin::SharedCatalog = Arc::new(RwLock::new(None));
        let _ = CATALOG.set(catalog.clone());
        let _ = CACHE_DIR.set(cache_dir.clone());
        let search_hwnd = searchwin::init(catalog.clone())?;
        SEARCH_HWND.store(search_hwnd.0 as isize, Ordering::Relaxed);
        icons::start(|| post_to_search(searchwin::WM_APP_ICONS_READY));
        meta::start(|| post_to_search(searchwin::WM_APP_META_READY));
        LAST_DRIVE_MASK.store(GetLogicalDrives(), Ordering::Relaxed);
        let drives = settings.indexed_drives;
        start_index_loading(catalog.clone(), cache_dir.clone(), move || {
            ss_core::Catalog::new_pending(&drives)
        });
        // 启动时若已有 exFAT / FAT32 / 可移动 U 盘在位，后台顺带轻量懒索引
        {
            let cat_walk = catalog.clone();
            std::thread::spawn(move || {
                // 等待 pending Catalog 槽位就绪后再热插移动盘
                for _ in 0..40 {
                    if cat_walk.read().is_some() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                for letter in ss_core::removable_walk_drives() {
                    spawn_walk_drive(cat_walk.clone(), letter, false);
                }
            });
        }

        // 后台定时增量（每 2 秒读 USN 日志，文件增删改几秒内反映）。
        // 读日志的磁盘 I/O 在锁外做，只在应用变更的瞬间短暂持写锁——
        // 否则 I/O 慢时写锁长占，UI 线程每个按键的搜索（读锁）会被卡住。
        {
            let catalog3 = catalog.clone();
            let cache3 = cache_dir.clone();
            std::thread::spawn(move || {
                use std::time::Instant;
                // 防重建风暴：单盘重建（无论成败）后至少间隔 6 小时再评估
                let mut last_rebuild: Vec<(char, Instant)> = Vec::new();
                let mut last_recovery: Vec<(char, Instant)> = Vec::new();
                loop {
                    std::thread::sleep(Duration::from_secs(2));
                    let (positions, gen_before) = match catalog3.read().as_ref() {
                        Some(c) => (c.usn_positions(), c.generation()),
                        None => continue,
                    };
                    if positions.is_empty() {
                        continue;
                    }
                    let mut any_ok = false;
                    for (letter, jid, from) in positions {
                        let result = ss_core::read_changes(letter, jid, from);
                        let recover = result.as_ref().err().is_some_and(ss_core::usn_requires_rebuild);
                        let read_ok = result.is_ok();
                        let applied = catalog3.write().as_mut().is_some_and(|c| {
                            c.apply_drive_update(
                                letter,
                                jid,
                                from,
                                result.map_err(|e| format!("读取文件变更失败：{e}")),
                            )
                        });
                        if !applied {
                            continue;
                        }
                        if read_ok {
                            any_ok = true;
                        }
                        if recover
                            && !last_recovery.iter().any(|(l, t)| {
                                *l == letter && t.elapsed() < Duration::from_secs(30)
                            })
                            && REBUILDING
                                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                                .is_ok()
                        {
                            last_recovery.retain(|(l, _)| *l != letter);
                            last_recovery.push((letter, Instant::now()));
                            // 放到独立线程做锁外恢复重建，避免拖住其余正常盘的 2 秒增量追赶。
                            let cat_rec = catalog3.clone();
                            let cache_rec = cache3.clone();
                            std::thread::spawn(move || {
                                match ss_core::build_index_for_drive(letter) {
                                    Ok(idx) => {
                                        install_rebuilt(&cat_rec, idx, Some((jid, from)), |idx| {
                                            ss_core::Catalog::prepare_drive(&cache_rec, idx)
                                        });
                                    }
                                    Err(e) => {
                                        if let Some(c) = cat_rec.write().as_mut() {
                                            c.apply_drive_update(
                                                letter,
                                                jid,
                                                from,
                                                Err(format!("重建索引失败：{e}")),
                                            );
                                        }
                                    }
                                }
                                REBUILDING.store(false, Ordering::Release);
                                post_to_search(searchwin::WM_APP_INDEX_TICK);
                                settings_win::post_refresh();
                            });
                        }
                    }
                    // 只要至少有一块正常盘完成增量读取即刷新同步时间；报错盘的状态独立展示。
                    if any_ok {
                        LAST_SYNC.store(unix_now(), Ordering::Relaxed);
                    }
                    let gen_after = catalog3
                        .read()
                        .as_ref()
                        .map_or(gen_before, |c| c.generation());
                    // 仅在搜索窗可见或索引确实变化时唤醒 UI 线程，隐藏空闲时零打扰。
                    if searchwin::is_visible() || gen_after != gen_before {
                        post_to_search(searchwin::WM_APP_INDEX_TICK);
                    }

                    // 墓碑回收：与手动重建/日志恢复共享 REBUILDING 互斥锁，避免并发双扫 MFT。
                    let need: Vec<char> = match catalog3.read().as_ref() {
                        Some(c) => c.drives_needing_rebuild(),
                        None => continue,
                    };
                    for letter in need {
                        if last_rebuild.iter().any(|(l, t)| {
                            *l == letter && t.elapsed() < Duration::from_secs(6 * 3600)
                        }) {
                            continue;
                        }
                        if REBUILDING
                            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                            .is_err()
                        {
                            break;
                        }
                        last_rebuild.retain(|(l, _)| *l != letter);
                        last_rebuild.push((letter, Instant::now()));
                        let rebuilt = ss_core::build_index_for_drive(letter);
                        if let Ok(idx) = rebuilt {
                            install_rebuilt(&catalog3, idx, None, |idx| {
                                ss_core::Catalog::prepare_drive(&cache3, idx)
                            });
                            post_to_search(searchwin::WM_APP_INDEX_TICK);
                        }
                        REBUILDING.store(false, Ordering::Release);
                    }
                }
            });
        }

        // 注册全局热键。配置文件里的值无法解析时用默认值。
        let hotkey = ss_ui_model::parse_hotkey(&settings.hotkey)
            .or_else(|| ss_ui_model::parse_hotkey("Alt+Space"));
        if let Some(h) = hotkey {
            apply_hotkey(h);
        }

        // 功能2：保存/打开对话框浮窗 + WinEvent 钩子（监听对话框出现/移动/关闭）。
        // 钩子范围收窄成两段：0x8001(DESTROY)-0x8003(HIDE) 含 SHOW=0x8002，
        // 加单独的 0x800B(LOCATIONCHANGE)——避开中间 0x8004-0x800A 的
        // FOCUS/SELECTION/STATECHANGE 全系统高频事件反复唤醒主线程。
        let _ = dlgpopup::init();
        let _ = SetWinEventHook(
            EVENT_OBJECT_DESTROY,
            EVENT_OBJECT_HIDE,
            None,
            Some(win_event_proc),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        );
        let _ = SetWinEventHook(
            EVENT_OBJECT_LOCATIONCHANGE,
            EVENT_OBJECT_LOCATIONCHANGE,
            None,
            Some(win_event_proc),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        );
        // 前台变化：对话框失焦时隐藏浮窗
        let _ = SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(win_event_proc),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        );

        let mut msg = MSG::default();
        loop {
            let r = GetMessageW(&mut msg, None, 0, 0);
            if r.0 <= 0 {
                break; // 0 = WM_QUIT, -1 = 错误
            }
            if msg.message == WM_HOTKEY {
                if msg.wParam.0 as i32 == HOTKEY_ID {
                    searchwin::toggle();
                } else {
                    dlgpopup::on_hotkey(msg.wParam.0 as i32);
                }
                continue;
            }
            if searchwin::pretranslate(&msg)
                || settings_win::pretranslate(&msg)
                || dlgpopup::pretranslate(&msg)
            {
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        // 退出前保存索引缓存（下次秒开）
        save_catalog_cache();
    }
    Ok(())
}

/// WinEvent 回调（进程外，运行于主线程消息循环）：检测文件对话框出现/移动/关闭。
unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _tid: u32,
    _time: u32,
) {
    // 只关心顶层窗口对象本身（OBJID_WINDOW = 0, 非子对象）
    if id_object != 0 || id_child != 0 || hwnd.0.is_null() {
        return;
    }
    match event {
        EVENT_OBJECT_SHOW => {
            if ss_shell::is_file_dialog(hwnd) && ss_config::load_settings().popup_enabled {
                dlgpopup::show_for(hwnd);
            }
        }
        EVENT_OBJECT_LOCATIONCHANGE => {
            dlgpopup::on_dialog_moved(hwnd);
        }
        EVENT_SYSTEM_FOREGROUND => {
            // 对话框重新回到前台：重新读取条目——用户可能在切走期间
            // 新开/关闭了资源管理器文件夹。
            // 自进程窗口（浮窗）的 FOREGROUND 已被 WINEVENT_SKIPOWNPROCESS 过滤，
            // 右键菜单 SetForegroundWindow(popup) 不会进到这里。
            if dlgpopup::current_dialog() == Some(hwnd) {
                // 复核仍是文件对话框：HWND 可能已被系统回收复用给无关窗口
                if ss_shell::is_file_dialog(hwnd) {
                    dlgpopup::show_for(hwnd);
                } else {
                    dlgpopup::hide();
                }
            } else {
                dlgpopup::on_foreground(hwnd);
            }
        }
        EVENT_OBJECT_HIDE | EVENT_OBJECT_DESTROY
            if dlgpopup::current_dialog() == Some(hwnd) => {
                dlgpopup::hide();
            }
        _ => {}
    }
}

/// 索引缓存目录：`%LOCALAPPDATA%\SaveSearch\cache`。
fn cache_dir() -> PathBuf {
    let base = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| ".".into());
    PathBuf::from(base).join("SaveSearch").join("cache")
}

#[cfg(test)]
mod tests {
    use super::*;
    use ss_core::{Catalog, IndexBuilder};
    use std::sync::mpsc;

    #[test]
    fn slow_volume_discovery_leaves_caller_and_catalog_available() {
        let catalog = Arc::new(RwLock::new(None));
        let (entered, started) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let caller = std::thread::current().id();
        let worker = start_index_loading(catalog.clone(), PathBuf::new(), move || {
            assert_ne!(std::thread::current().id(), caller);
            entered.send(()).unwrap();
            blocked.recv_timeout(Duration::from_secs(5)).unwrap();
            (Catalog::default(), Vec::new())
        });
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(catalog.try_read().unwrap().is_none());
        release.send(()).unwrap();
        worker.join().unwrap();
        assert!(catalog.read().is_some());
    }

    #[test]
    fn rebuilt_cache_io_leaves_old_index_searchable_and_rejects_stale_publication() {
        let mut cat = Catalog::default();
        let mut old = IndexBuilder::new(b'C');
        old.push(60, 5, 0, "old.txt");
        cat.replace_index(old.finish());
        let shared = Arc::new(RwLock::new(Some(cat)));
        let dir = std::env::temp_dir().join(format!("ss-rebuild-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let next = || {
            let mut b = IndexBuilder::new(b'C');
            b.push(61, 5, 0, "new.txt");
            b.finish()
        };
        for (position, expected) in [(Some((99, 0)), "old.txt"), (Some((0, 0)), "new.txt")] {
            install_rebuilt(&shared, next(), position, |idx| {
                let lock = shared.try_read().expect("disk I/O must allow searches");
                let hits =
                    lock.as_ref()
                        .unwrap()
                        .search("old", None, None, ss_core::Category::All, 1);
                assert_eq!(hits[0].name, "old.txt");
                drop(lock);
                Catalog::prepare_drive(&dir, idx)
            });
            let lock = shared.read();
            let hits = lock
                .as_ref()
                .unwrap()
                .search("txt", None, None, ss_core::Category::All, 2);
            assert_eq!(hits[0].name, expected);
            assert_eq!(dir.join("index_C.ssidx").exists(), expected == "new.txt");
        }
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_file(dir.join("index_C.ssidx")).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
}
