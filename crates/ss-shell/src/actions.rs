//! 对搜索结果的操作：打开、定位、复制路径、属性、系统右键菜单。
//!
//! 除 [`copy_path`] 和 [`copy_text`] 外都要求调用线程已初始化 COM（STA）。
//!
//! 本程序以管理员权限运行，子进程默认继承这个权限。所以打开文件必须走
//! [`open_deelevated`]：让 Explorer 进程去启动目标，目标得到的是 Explorer 的普通权限。

use std::ffi::c_void;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use ss_platform::wide;
use windows::core::{
    IUnknown, IUnknown_Vtbl, Interface, BOOL, BSTR, GUID, HRESULT, PCSTR, PCWSTR, PSTR, PWSTR,
};
use windows::Win32::Foundation::{
    CloseHandle, GlobalFree, E_NOINTERFACE, E_POINTER, HANDLE, HGLOBAL, HINSTANCE, HWND, LPARAM,
    LRESULT, POINT, S_OK, WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::Security::{
    DuplicateTokenEx, GetTokenInformation, SecurityImpersonation, TokenElevation, TokenPrimary,
    TOKEN_ADJUST_DEFAULT, TOKEN_ADJUST_SESSIONID, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE,
    TOKEN_ELEVATION, TOKEN_QUERY,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoTaskMemFree, IDispatch, IServiceProvider, CLSCTX_ALL,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};
use windows::Win32::System::Ole::{
    OleFlushClipboard, OleInitialize, OleUninitialize, CF_HDROP, CF_UNICODETEXT,
};
use windows::Win32::System::Threading::{
    CreateEventW, CreateProcessW, CreateProcessWithTokenW, DeleteProcThreadAttributeList,
    GetCurrentProcess, GetCurrentProcessId, InitializeProcThreadAttributeList, OpenEventW,
    OpenProcess, OpenProcessToken, SetEvent, UpdateProcThreadAttribute, CREATE_NO_WINDOW,
    CREATE_PROCESS_LOGON_FLAGS, CREATE_UNICODE_ENVIRONMENT, EVENT_MODIFY_STATE,
    EXTENDED_STARTUPINFO_PRESENT, LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_CREATE_PROCESS,
    PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROC_THREAD_ATTRIBUTE_PARENT_PROCESS,
    STARTUPINFOEXW, STARTUPINFOW,
};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    DefSubclassProc, DragQueryFileW, IContextMenu, IContextMenu2, IContextMenu3, IShellBrowser,
    IShellDispatch2, IShellFolder, IShellFolderViewDual, IShellWindows, RemoveWindowSubclass,
    SHBindToParent, SHObjectProperties, SHOpenFolderAndSelectItems, SHParseDisplayName,
    SHSetInstanceExplorer, SetWindowSubclass, ShellWindows, CMF_NORMAL, CMINVOKECOMMANDINFO,
    CMINVOKECOMMANDINFOEX, CSIDL_DESKTOP, GCS_VERBA, GCS_VERBW, HDROP, SHOP_FILEPATH,
    SID_STopLevelBrowser, SVGIO_BACKGROUND, SWC_DESKTOP, SWFO_NEEDDISPATCH,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu,
    DestroyWindow, DispatchMessageW, EnumWindows, GetForegroundWindow, GetShellWindow,
    GetWindowThreadProcessId, IsWindowVisible, MsgWaitForMultipleObjects, PeekMessageW,
    PostMessageW, PostQuitMessage, RegisterClassW, SetForegroundWindow, TrackPopupMenuEx,
    TranslateMessage, ASFW_ANY, MSG, PM_REMOVE, QS_PAINT, QS_TIMER, SW_SHOWNORMAL, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, WM_DRAWITEM, WM_INITMENUPOPUP, WM_MEASUREITEM, WM_MENUCHAR, WM_NULL,
    WM_PAINT, WM_QUIT, WM_TIMER, WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP,
};

/// 结果操作失败的原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionError {
    /// 路径已不存在。
    NotFound(String),
    /// 拿不到 Explorer 的桌面窗口（Explorer 没有运行或正在重启）。
    /// 这时不会退回到直接启动，否则目标会继承管理员权限。
    ExplorerUnavailable(String),
    /// 剪贴板被其他程序占用，或写入失败。
    Clipboard(String),
    /// 其他系统调用失败。
    System {
        action: &'static str,
        message: String,
    },
}

impl fmt::Display for ActionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ActionError::NotFound(path) => write!(f, "路径不存在：{path}"),
            ActionError::ExplorerUnavailable(m) => write!(f, "资源管理器不可用：{m}"),
            ActionError::Clipboard(m) => write!(f, "无法写入剪贴板：{m}"),
            ActionError::System { action, message } => write!(f, "{action}失败：{message}"),
        }
    }
}

impl std::error::Error for ActionError {}

/// 右键菜单的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuOutcome {
    /// 用户取消了菜单，且未切换到其他外部窗口（如按 Esc 收起）。
    Dismissed,
    /// 用户取消菜单且焦点已切往外部窗口。
    DismissedToExternal,
    /// 执行了复制/剪切等静默命令，未拉起新窗口。
    Invoked,
    /// 执行的命令已拉起外部窗口或异步 Shell 对话框（如打开应用、属性页、打开方式）。
    InvokedWindow,
}

fn system_error(action: &'static str) -> impl Fn(windows::core::Error) -> ActionError {
    move |e| ActionError::System {
        action,
        message: e.to_string(),
    }
}

fn ensure_exists(path: &str) -> Result<(), ActionError> {
    match Path::new(path).try_exists() {
        Ok(true) => Ok(()),
        Ok(false) => Err(ActionError::NotFound(path.to_string())),
        Err(e) => Err(ActionError::System {
            action: "检查路径",
            message: e.to_string(),
        }),
    }
}

/// 拥有一个 PIDL，离开作用域时释放。
struct Pidl(*mut ITEMIDLIST);

impl Pidl {
    fn parse(path: &str, action: &'static str) -> Result<Pidl, ActionError> {
        let wpath = wide(path);
        let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();
        unsafe { SHParseDisplayName(PCWSTR(wpath.as_ptr()), None, &mut pidl, 0, None) }
            .map_err(system_error(action))?;
        Ok(Pidl(pidl))
    }
}

impl Drop for Pidl {
    fn drop(&mut self) {
        unsafe { CoTaskMemFree(Some(self.0 as *const c_void)) };
    }
}

/// 文件：打开所在文件夹并选中；文件夹：直接打开该文件夹。
pub fn reveal(path: &str) -> Result<(), ActionError> {
    ensure_exists(path)?;
    if Path::new(path).is_dir() {
        return open_deelevated(path);
    }
    if let Some(res) = crate::arke::try_reveal_file_in_arke(path) {
        return res;
    }
    let pidl = Pidl::parse(path, "定位文件")?;
    unsafe { SHOpenFolderAndSelectItems(pidl.0, None, 0) }.map_err(system_error("定位文件"))
}

/// 把路径写入剪贴板。`owner` 是本进程的窗口，见 [`copy_text`]。
pub fn copy_path(owner: HWND, path: &str) -> Result<(), ActionError> {
    ensure_exists(path)?;
    copy_text(owner, path)
}

/// 把文本写入剪贴板。必须提供窗口：不提供所有者时 `SetClipboardData` 可能失败。
/// 其他程序短暂占用剪贴板很常见，所以会重试几次。
pub fn copy_text(owner: HWND, text: &str) -> Result<(), ActionError> {
    const ATTEMPTS: u64 = 5;
    let clipboard_error = |e: windows::core::Error| ActionError::Clipboard(e.to_string());
    let mut opened = Ok(());
    for i in 0..ATTEMPTS {
        opened = unsafe { OpenClipboard(Some(owner)) };
        if opened.is_ok() {
            break;
        }
        if i + 1 < ATTEMPTS {
            std::thread::sleep(std::time::Duration::from_millis(10 * (i + 1)));
        }
    }
    opened.map_err(clipboard_error)?;

    let result = (|| unsafe {
        EmptyClipboard()?;
        let utf16 = wide(text);
        let bytes = utf16.len() * std::mem::size_of::<u16>();
        let mem = GlobalAlloc(GMEM_MOVEABLE, bytes)?;
        let dst = GlobalLock(mem) as *mut u16;
        if dst.is_null() {
            let _ = GlobalFree(Some(mem));
            return Err(windows::core::Error::from_thread());
        }
        std::ptr::copy_nonoverlapping(utf16.as_ptr(), dst, utf16.len());
        let _ = GlobalUnlock(mem);
        // 成功后内存归剪贴板所有，失败时才由我们释放
        if let Err(e) = SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(mem.0))) {
            let _ = GlobalFree(Some(mem));
            return Err(e);
        }
        Ok(())
    })();
    let _ = unsafe { CloseClipboard() };
    result.map_err(clipboard_error)
}

/// 非阻塞读取系统剪贴板中的单条路径（优先 `CF_UNICODETEXT`，次选单文件/文件夹 `CF_HDROP`）。
/// 剪贴板正被其他程序占用、内容过长或非文本/单文件时直接返回 `None`，绝不休眠等待。
pub fn read_clipboard_raw_path() -> Option<String> {
    unsafe {
        let has_text = IsClipboardFormatAvailable(CF_UNICODETEXT.0 as u32).is_ok();
        let has_drop = !has_text && IsClipboardFormatAvailable(CF_HDROP.0 as u32).is_ok();
        if !has_text && !has_drop {
            return None;
        }
        if OpenClipboard(None).is_err() {
            return None;
        }
        let out = if has_text {
            GetClipboardData(CF_UNICODETEXT.0 as u32).ok().and_then(|h| {
                let hg = HGLOBAL(h.0);
                let byte_len = GlobalSize(hg);
                let max_u16 = (byte_len / 2).min(1024);
                if max_u16 == 0 {
                    return None;
                }
                let ptr = GlobalLock(hg) as *const u16;
                if ptr.is_null() {
                    return None;
                }
                let slice = std::slice::from_raw_parts(ptr, max_u16);
                let len = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
                let text = String::from_utf16_lossy(&slice[..len]);
                let _ = GlobalUnlock(hg);
                Some(text)
            })
        } else {
            GetClipboardData(CF_HDROP.0 as u32).ok().and_then(|h| {
                let hdrop = HDROP(h.0);
                if DragQueryFileW(hdrop, u32::MAX, None) != 1 {
                    return None;
                }
                let needed = DragQueryFileW(hdrop, 0, None) as usize;
                if needed == 0 || needed > 1024 {
                    return None;
                }
                let mut buf = vec![0u16; needed + 1];
                let got = DragQueryFileW(hdrop, 0, Some(&mut buf)) as usize;
                (got > 0).then(|| String::from_utf16_lossy(&buf[..got.min(buf.len())]))
            })
        };
        let _ = CloseClipboard();
        out
    }
}

/// 打开系统属性对话框。对话框在系统自己的线程上运行，本函数立即返回。
pub fn show_properties(owner: HWND, path: &str) -> Result<(), ActionError> {
    ensure_exists(path)?;
    let wpath = wide(path);
    let ok = unsafe {
        SHObjectProperties(Some(owner), SHOP_FILEPATH, PCWSTR(wpath.as_ptr()), PCWSTR::null())
    };
    if ok.as_bool() {
        Ok(())
    } else {
        Err(system_error("打开属性")(windows::core::Error::from_thread()))
    }
}

/// 通过 Explorer 进程打开 `path`：文件用默认程序打开，文件夹直接打开。
/// 目标进程得到的是 Explorer 的普通权限，不继承本程序的管理员权限。
pub fn open_deelevated(path: &str) -> Result<(), ActionError> {
    open_deelevated_with_verb(path, "open")
}

/// 经由 Explorer 桌面进程以普通用户权限执行命令，并在执行前授予前台激活权限。
pub(crate) fn shell_execute_deelevated(
    file: &str,
    args: &str,
    working_dir: &str,
    verb: &str,
) -> Result<(), ActionError> {
    let shell = desktop_shell_dispatch()
        .map_err(|e| ActionError::ExplorerUnavailable(e.to_string()))?;
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let v_args = if args.is_empty() {
            VARIANT::default()
        } else {
            VARIANT::from(BSTR::from(args))
        };
        shell.ShellExecute(
            &BSTR::from(file),
            &v_args,
            &VARIANT::from(BSTR::from(working_dir)),
            &VARIANT::from(BSTR::from(verb)),
            &VARIANT::from(SW_SHOWNORMAL.0),
        )
    }
    .map_err(system_error("打开文件"))
}

fn open_deelevated_with_verb(path: &str, verb: &str) -> Result<(), ActionError> {
    ensure_exists(path)?;
    if verb.eq_ignore_ascii_case("open") && Path::new(path).is_dir() {
        if let Some(res) = crate::arke::try_open_folder_in_arke(path) {
            return res;
        }
    }
    let working_dir = Path::new(path)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    shell_execute_deelevated(path, "", &working_dir, verb)
}

/// 取得运行在 Explorer 进程里的 `Shell.Application` 对象：
/// 桌面窗口 → 活动视图 → 背景对象 → `Application`。
fn desktop_shell_dispatch() -> windows::core::Result<IShellDispatch2> {
    unsafe {
        let windows: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_ALL)?;
        let location = VARIANT::from(CSIDL_DESKTOP as i32);
        let empty = VARIANT::default();
        let mut hwnd = 0i32;
        let desktop: IDispatch =
            windows.FindWindowSW(&location, &empty, SWC_DESKTOP, &mut hwnd, SWFO_NEEDDISPATCH)?;
        let provider: IServiceProvider = desktop.cast()?;
        let browser: IShellBrowser = provider.QueryService(&SID_STopLevelBrowser)?;
        let view = browser.QueryActiveShellView()?;
        // 背景对象只接受按 IDispatch 请求，之后才能转换成 IShellFolderViewDual
        let background: IDispatch = view.GetItemObject(SVGIO_BACKGROUND)?;
        let folder_view: IShellFolderViewDual = background.cast()?;
        folder_view.Application()?.cast()
    }
}

/// 这些内置 Shell 动词不适合直接走 `ShellExecute`，需要在右键菜单进程内执行。
const INTERNAL_SHELL_VERBS: &[&str] = &[
    "cut",
    "copy",
    "paste",
    "pastelink",
    "delete",
    "rename",
    "link",
    "properties",
    "runas",
];

/// 主程序启动后调用 [`enable_deelevated_menu_worker`] 置位，允许提权进程通过降权子进程托管右键菜单。
/// 单元测试与示例程序默认关闭，不会误拉起测试二进制。
static MENU_WORKER_ENABLED: AtomicBool = AtomicBool::new(false);

/// 允许当前进程在处于管理员权限时，以 Explorer 同级普通权限子进程弹出右键菜单。
pub fn enable_deelevated_menu_worker() {
    MENU_WORKER_ENABLED.store(true, Ordering::Relaxed);
}

/// 当前进程令牌是否处于管理员提权状态。
pub fn is_process_elevated() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elev = TOKEN_ELEVATION::default();
        let mut returned = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elev as *mut TOKEN_ELEVATION as *mut c_void),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elev.TokenIsElevated != 0
    }
}

/// `CMINVOKECOMMANDINFOEX.fMask`：`lpVerbW` 有效。
const CMIC_MASK_UNICODE: u32 = 0x0000_4000;
/// `CMINVOKECOMMANDINFOEX.fMask`：`ptInvoke` 有效。
const CMIC_MASK_PTINVOKE: u32 = 0x2000_0000;

const FIRST_COMMAND_ID: u32 = 1;
const LAST_COMMAND_ID: u32 = 0x7FFF;
const SUBCLASS_ID: usize = 0x5353;

/// 右键菜单的子菜单（“打开方式”“发送到”）和图标靠这两个接口处理窗口消息。
struct MenuHandlers {
    menu2: Option<IContextMenu2>,
    menu3: Option<IContextMenu3>,
}

unsafe extern "system" fn menu_subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    data: usize,
) -> LRESULT {
    let from_menu = match msg {
        WM_INITMENUPOPUP | WM_MENUCHAR => true,
        // wParam 为 0 表示消息来自菜单，不是窗口自己的自绘控件
        WM_DRAWITEM | WM_MEASUREITEM => wparam.0 == 0,
        _ => false,
    };
    if from_menu {
        let handlers = &*(data as *const MenuHandlers);
        let mut result = LRESULT(0);
        if let Some(menu3) = &handlers.menu3 {
            if menu3.HandleMenuMsg2(msg, wparam, lparam, Some(&mut result)).is_ok() {
                return result;
            }
        } else if let Some(menu2) = &handlers.menu2 {
            if menu2.HandleMenuMsg(msg, wparam, lparam).is_ok() {
                return LRESULT(0);
            }
        }
    }
    DefSubclassProc(hwnd, msg, wparam, lparam)
}

/// 读取命令的标准动词名（如 `open`）。优先宽字符 `GCS_VERBW`，失败时回退 ANSI `GCS_VERBA`。
fn command_verb(menu: &IContextMenu, offset: usize) -> Option<String> {
    let mut buf = [0u16; 64];
    if unsafe {
        menu.GetCommandString(
            offset,
            GCS_VERBW,
            None,
            PSTR(buf.as_mut_ptr() as *mut u8),
            buf.len() as u32,
        )
    }
    .is_ok()
    {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        if len > 0 {
            return Some(String::from_utf16_lossy(&buf[..len]));
        }
    }
    let mut abuf = [0u8; 64];
    unsafe {
        menu.GetCommandString(
            offset,
            GCS_VERBA,
            None,
            PSTR(abuf.as_mut_ptr()),
            abuf.len() as u32,
        )
    }
    .ok()?;
    let len = abuf.iter().position(|&c| c == 0).unwrap_or(abuf.len());
    (len > 0).then(|| String::from_utf8_lossy(&abuf[..len]).into_owned())
}

/// 在屏幕坐标 `(x, y)` 弹出系统右键菜单并执行用户选择的命令。
/// 当主程序处于管理员提权状态且已启用降权子进程托管时，自动经由桌面 Explorer 同级普通权限子进程
/// 弹出并执行菜单，确保所有第三方软件、打开方式、发送到与压缩软件子菜单均不继承管理员权限。
pub fn show_context_menu(
    owner: HWND,
    path: &str,
    x: i32,
    y: i32,
) -> Result<MenuOutcome, ActionError> {
    ensure_exists(path)?;
    if MENU_WORKER_ENABLED.load(Ordering::Relaxed) && is_process_elevated() {
        if let Ok(worker_result) = spawn_deelevated_menu_worker(path, x, y) {
            return worker_result;
        }
    }
    show_context_menu_in_process(owner, path, x, y)
}

/// 在当前进程内弹出系统右键菜单并执行所选命令。
pub fn show_context_menu_in_process(
    owner: HWND,
    path: &str,
    x: i32,
    y: i32,
) -> Result<MenuOutcome, ActionError> {
    const ACTION: &str = "弹出右键菜单";
    ensure_exists(path)?;
    let pidl = Pidl::parse(path, ACTION)?;
    unsafe {
        let mut last: *mut ITEMIDLIST = std::ptr::null_mut();
        let parent: IShellFolder =
            SHBindToParent(pidl.0, Some(&mut last)).map_err(system_error(ACTION))?;
        let menu: IContextMenu = parent
            .GetUIObjectOf(owner, &[last as *const ITEMIDLIST], None)
            .map_err(system_error(ACTION))?;

        let popup = CreatePopupMenu().map_err(system_error(ACTION))?;
        let queried = menu
            .QueryContextMenu(popup, 0, FIRST_COMMAND_ID, LAST_COMMAND_ID, CMF_NORMAL)
            .ok();
        if let Err(e) = queried {
            let _ = DestroyMenu(popup);
            return Err(system_error(ACTION)(e));
        }

        let handlers = MenuHandlers {
            menu2: menu.cast().ok(),
            menu3: menu.cast().ok(),
        };
        let subclassed = SetWindowSubclass(
            owner,
            Some(menu_subclass_proc),
            SUBCLASS_ID,
            &handlers as *const MenuHandlers as usize,
        )
        .as_bool();

        // 菜单所有者必须在前台，否则点击菜单外部时菜单不会关闭
        let _ = SetForegroundWindow(owner);
        let chosen = TrackPopupMenuEx(popup, (TPM_RETURNCMD | TPM_RIGHTBUTTON).0, x, y, owner, None);
        let _ = PostMessageW(Some(owner), WM_NULL, WPARAM(0), LPARAM(0));

        if subclassed {
            let _ = RemoveWindowSubclass(owner, Some(menu_subclass_proc), SUBCLASS_ID);
        }

        let chosen = chosen.0 as u32;
        let finish_invoked = || {
            let fg = GetForegroundWindow();
            if !fg.0.is_null() && fg != owner {
                MenuOutcome::InvokedWindow
            } else {
                MenuOutcome::Invoked
            }
        };
        let outcome = if chosen < FIRST_COMMAND_ID {
            let fg = GetForegroundWindow();
            if !fg.0.is_null() && fg != owner {
                Ok(MenuOutcome::DismissedToExternal)
            } else {
                Ok(MenuOutcome::Dismissed)
            }
        } else {
            let offset = (chosen - FIRST_COMMAND_ID) as usize;
            let verb = command_verb(&menu, offset);
            let is_dir_open = verb
                .as_deref()
                .is_some_and(|v| v.eq_ignore_ascii_case("open"))
                && Path::new(path).is_dir();
            if is_dir_open {
                if let Some(res) = crate::arke::try_open_folder_in_arke(path) {
                    let _ = DestroyMenu(popup);
                    return res.map(|()| MenuOutcome::InvokedWindow);
                }
            }
            if !is_process_elevated() {
                // 已在普通权限进程中，所有静态动词、COM 扩展子菜单与打开方式天然降权执行
                invoke_command(&menu, owner, offset, x, y).map(|()| finish_invoked())
            } else {
                // 极端回退（仍处提权进程）：非内置动词优先尝试转交 Explorer 降权执行，失败则回退进程内执行
                let external_verb = verb.filter(|v| {
                    !INTERNAL_SHELL_VERBS.iter().any(|iv| iv.eq_ignore_ascii_case(v))
                });
                match external_verb {
                    Some(v) => open_deelevated_with_verb(path, &v)
                        .map(|()| MenuOutcome::InvokedWindow)
                        .or_else(|_| {
                            invoke_command(&menu, owner, offset, x, y).map(|()| finish_invoked())
                        }),
                    None => invoke_command(&menu, owner, offset, x, y).map(|()| finish_invoked()),
                }
            }
        };
        let _ = DestroyMenu(popup);
        outcome
    }
}

/// 构造供 `CreateProcessW` / `CreateProcessWithTokenW` 使用的 UTF-16 环境块，
/// 附加 `__COMPAT_LAYER=RunAsInvoker` 使带 `requireAdministrator` 清单的可执行文件
/// 能以 Explorer 同级普通权限启动。
fn build_env_block_with_run_as_invoker() -> Vec<u16> {
    let mut vars: Vec<(String, String)> = std::env::vars()
        .filter(|(k, _)| !k.eq_ignore_ascii_case("__COMPAT_LAYER"))
        .collect();
    vars.push(("__COMPAT_LAYER".to_string(), "RunAsInvoker".to_string()));
    vars.sort_by_key(|a| a.0.to_ascii_lowercase());
    let mut block = Vec::with_capacity(4096);
    for (k, v) in vars {
        block.extend(k.encode_utf16());
        block.push(b'=' as u16);
        block.extend(v.encode_utf16());
        block.push(0);
    }
    block.push(0);
    block
}

/// 按 Windows `CommandLineToArgvW` 规则转义单个命令行参数。
fn quote_win_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.chars().any(|c| matches!(c, ' ' | '\t' | '"')) {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut slashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => slashes += 1,
            '"' => {
                for _ in 0..slashes * 2 + 1 {
                    out.push('\\');
                }
                slashes = 0;
                out.push('"');
            }
            _ => {
                for _ in 0..slashes {
                    out.push('\\');
                }
                slashes = 0;
                out.push(ch);
            }
        }
    }
    for _ in 0..slashes * 2 {
        out.push('\\');
    }
    out.push('"');
    out
}

/// RAII 清理临时结果文件。
struct TempResultFile(PathBuf);
impl Drop for TempResultFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// 获取桌面 `explorer.exe` 进程 ID。
fn explorer_shell_pid() -> Result<u32, ActionError> {
    let shell_hwnd = unsafe { GetShellWindow() };
    if shell_hwnd.0.is_null() {
        return Err(ActionError::ExplorerUnavailable("未找到桌面窗口".into()));
    }
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(shell_hwnd, Some(&mut pid)) };
    if pid == 0 || pid == std::process::id() {
        return Err(ActionError::ExplorerUnavailable("无法获取桌面进程".into()));
    }
    Ok(pid)
}

/// 首选：通过 `PROC_THREAD_ATTRIBUTE_PARENT_PROCESS` 让内核以 `explorer.exe` 为父进程创建降权子进程。
/// 纯内核路径，不依赖 Secondary Logon (`seclogon`) 服务。
unsafe fn launch_via_parent_process(
    explorer_pid: u32,
    exe_w: &[u16],
    cmd_w: &mut [u16],
    env_block: &[u16],
) -> windows::core::Result<PROCESS_INFORMATION> {
    let parent = OpenProcess(PROCESS_CREATE_PROCESS, false, explorer_pid)?;
    let mut attr_size = 0usize;
    let _ = InitializeProcThreadAttributeList(None, 1, None, &mut attr_size);
    if attr_size == 0 {
        let _ = CloseHandle(parent);
        return Err(windows::core::Error::from_thread());
    }
    let mut attr_buf = vec![0u8; attr_size];
    let attr_list = LPPROC_THREAD_ATTRIBUTE_LIST(attr_buf.as_mut_ptr() as *mut c_void);
    if let Err(e) = InitializeProcThreadAttributeList(Some(attr_list), 1, None, &mut attr_size) {
        let _ = CloseHandle(parent);
        return Err(e);
    }
    let mut parent_val = parent;
    let updated = UpdateProcThreadAttribute(
        attr_list,
        0,
        PROC_THREAD_ATTRIBUTE_PARENT_PROCESS as usize,
        Some(&mut parent_val as *mut HANDLE as *const c_void),
        std::mem::size_of::<HANDLE>(),
        None,
        None,
    );
    if let Err(e) = updated {
        DeleteProcThreadAttributeList(attr_list);
        let _ = CloseHandle(parent);
        return Err(e);
    }
    let mut si = STARTUPINFOEXW::default();
    si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
    si.lpAttributeList = attr_list;
    let mut pi = PROCESS_INFORMATION::default();
    let res = CreateProcessW(
        PCWSTR(exe_w.as_ptr()),
        Some(PWSTR(cmd_w.as_mut_ptr())),
        None,
        None,
        false,
        EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW,
        Some(env_block.as_ptr() as *const c_void),
        PCWSTR::null(),
        &si.StartupInfo,
        &mut pi,
    );
    DeleteProcThreadAttributeList(attr_list);
    let _ = CloseHandle(parent);
    res.map(|()| pi)
}

/// 备选：复制 `explorer.exe` 主令牌并用 `CreateProcessWithTokenW` 启动降权子进程。
unsafe fn launch_via_explorer_token(
    explorer_pid: u32,
    exe_w: &[u16],
    cmd_w: &mut [u16],
    env_block: &[u16],
) -> windows::core::Result<PROCESS_INFORMATION> {
    let proc_h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, explorer_pid)?;
    let mut tok = HANDLE::default();
    let opened = OpenProcessToken(proc_h, TOKEN_DUPLICATE | TOKEN_QUERY, &mut tok);
    let _ = CloseHandle(proc_h);
    opened?;
    let mut primary = HANDLE::default();
    let dup = DuplicateTokenEx(
        tok,
        TOKEN_QUERY
            | TOKEN_DUPLICATE
            | TOKEN_ASSIGN_PRIMARY
            | TOKEN_ADJUST_DEFAULT
            | TOKEN_ADJUST_SESSIONID,
        None,
        SecurityImpersonation,
        TokenPrimary,
        &mut primary,
    );
    let _ = CloseHandle(tok);
    dup?;
    let si = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut pi = PROCESS_INFORMATION::default();
    let res = CreateProcessWithTokenW(
        primary,
        CREATE_PROCESS_LOGON_FLAGS(0),
        PCWSTR(exe_w.as_ptr()),
        Some(PWSTR(cmd_w.as_mut_ptr())),
        CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW,
        Some(env_block.as_ptr() as *const c_void),
        PCWSTR::null(),
        &si,
        &mut pi,
    );
    let _ = CloseHandle(primary);
    res.map(|()| pi)
}

/// 提权主进程拉起自身普通权限子进程托管右键菜单，并在等待菜单关闭期间保持界面重绘。
/// 外层 `Err` 仅代表子进程启动/通信基础设施失败（可回退进程内弹出）；
/// 内层 `Result` 代表子进程已实际完成菜单交互的结果（含命令报错），绝不触发二次弹窗。
fn spawn_deelevated_menu_worker(
    path: &str,
    x: i32,
    y: i32,
) -> Result<Result<MenuOutcome, ActionError>, ActionError> {
    static SEQ: AtomicU32 = AtomicU32::new(1);
    let explorer_pid = explorer_shell_pid()?;
    let exe = std::env::current_exe().map_err(|e| ActionError::System {
        action: "定位主程序",
        message: e.to_string(),
    })?;
    let exe_str = exe.to_string_lossy();
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let event_name = format!("Local\\SaveSearchMenu_{pid}_{seq}");
    let result_path = std::env::temp_dir().join(format!("ss-menu-{pid}-{seq}.txt"));
    let _guard = TempResultFile(result_path.clone());
    let result_str = result_path.to_string_lossy();

    let cmd = format!(
        "{} --context-menu {} {} {} {} {}",
        quote_win_arg(&exe_str),
        x,
        y,
        quote_win_arg(path),
        quote_win_arg(&event_name),
        quote_win_arg(&result_str),
    );
    let exe_w = wide(&*exe_str);
    let mut cmd_w = wide(&cmd);
    let env_block = build_env_block_with_run_as_invoker();
    let event_w = wide(&event_name);

    unsafe {
        let done_event = CreateEventW(None, true, false, PCWSTR(event_w.as_ptr()))
            .map_err(system_error("创建菜单同步事件"))?;
        let _ = AllowSetForegroundWindow(ASFW_ANY);

        let pi = launch_via_parent_process(explorer_pid, &exe_w, &mut cmd_w, &env_block)
            .or_else(|_| {
                let mut cmd_w2 = wide(&cmd);
                launch_via_explorer_token(explorer_pid, &exe_w, &mut cmd_w2, &env_block)
            })
            .map_err(|e| {
                let _ = CloseHandle(done_event);
                system_error("启动降权菜单进程")(e)
            })?;
        let _ = CloseHandle(pi.hThread);

        // 等待菜单结束信号或子进程退出，期间仅泵送重绘与定时器，避免搜索窗假死白屏
        let handles = [done_event, pi.hProcess];
        let deadline = Instant::now() + Duration::from_secs(600);
        loop {
            let wait = MsgWaitForMultipleObjects(Some(&handles), false, 50, QS_PAINT | QS_TIMER);
            if wait == WAIT_OBJECT_0 || wait.0 == WAIT_OBJECT_0.0 + 1 {
                break;
            }
            let mut msg = MSG::default();
            let mut quit = false;
            while PeekMessageW(&mut msg, None, WM_PAINT, WM_PAINT, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    PostQuitMessage(msg.wParam.0 as i32);
                    quit = true;
                    break;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if quit {
                break;
            }
            while PeekMessageW(&mut msg, None, WM_TIMER, WM_TIMER, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    PostQuitMessage(msg.wParam.0 as i32);
                    quit = true;
                    break;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if quit || Instant::now() >= deadline {
                break;
            }
        }
        let _ = CloseHandle(pi.hProcess);
        let _ = CloseHandle(done_event);
    }

    match std::fs::read_to_string(&result_path) {
        Ok(raw) if !raw.trim().is_empty() => Ok(parse_worker_result(raw.trim())),
        Ok(_) => Err(ActionError::System {
            action: "读取菜单子进程结果",
            message: "子进程未返回有效结果".into(),
        }),
        Err(e) => Err(ActionError::System {
            action: "读取菜单子进程结果",
            message: e.to_string(),
        }),
    }
}

fn parse_worker_result(raw: &str) -> Result<MenuOutcome, ActionError> {
    match raw {
        "INVOKED" => Ok(MenuOutcome::Invoked),
        "INVOKED_WINDOW" => Ok(MenuOutcome::InvokedWindow),
        "DISMISSED" | "" => Ok(MenuOutcome::Dismissed),
        "DISMISSED_EXT" => Ok(MenuOutcome::DismissedToExternal),
        _ => {
            if let Some(msg) = raw.strip_prefix("ERR:") {
                Err(ActionError::System {
                    action: "执行菜单命令",
                    message: msg.to_string(),
                })
            } else {
                Ok(MenuOutcome::Dismissed)
            }
        }
    }
}

/// 供 `SHSetInstanceExplorer` 持有的极简 `IUnknown` 引用计数对象：
/// 右键「属性」等异步 Shell 线程会 `AddRef`，任务结束后 `Release`，用于决定子进程何时退出。
#[repr(C)]
struct HostRef {
    vtbl: *const IUnknown_Vtbl,
    refs: AtomicU32,
}

static HOST_REF_VTBL: IUnknown_Vtbl = IUnknown_Vtbl {
    QueryInterface: host_ref_qi,
    AddRef: host_ref_add_ref,
    Release: host_ref_release,
};

unsafe extern "system" fn host_ref_qi(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    if !iid.is_null() && *iid == IUnknown::IID {
        host_ref_add_ref(this);
        *out = this;
        S_OK
    } else {
        *out = std::ptr::null_mut();
        E_NOINTERFACE
    }
}

unsafe extern "system" fn host_ref_add_ref(this: *mut c_void) -> u32 {
    let me = &*(this as *const HostRef);
    me.refs.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn host_ref_release(this: *mut c_void) -> u32 {
    let me = &*(this as *const HostRef);
    let prev = me.refs.fetch_sub(1, Ordering::Release);
    prev.saturating_sub(1)
}

impl HostRef {
    fn new() -> Box<Self> {
        Box::new(Self {
            vtbl: &HOST_REF_VTBL,
            refs: AtomicU32::new(1),
        })
    }

    fn count(&self) -> u32 {
        self.refs.load(Ordering::Acquire)
    }
}

/// 检查当前子进程是否仍有可见顶层窗口（如异步弹出的「属性」页、确认删除框等）。
unsafe fn has_visible_process_window() -> bool {
    struct Ctx {
        pid: u32,
        found: bool,
    }
    unsafe extern "system" fn cb(hwnd: HWND, lp: LPARAM) -> BOOL {
        let ctx = &mut *(lp.0 as *mut Ctx);
        if IsWindowVisible(hwnd).as_bool() {
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == ctx.pid {
                ctx.found = true;
                return BOOL(0);
            }
        }
        BOOL(1)
    }
    let mut ctx = Ctx {
        pid: GetCurrentProcessId(),
        found: false,
    };
    let _ = EnumWindows(Some(cb), LPARAM(&mut ctx as *mut Ctx as isize));
    ctx.found
}

unsafe fn pump_worker_messages() {
    let mut msg = MSG::default();
    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
        let _ = TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
}

/// 降权子进程入口：承载单次右键菜单、刷新剪贴板对象，并在后台 Shell 窗口（如属性页）关闭后退出。
pub fn run_context_menu_worker(
    x: i32,
    y: i32,
    path: &str,
    event_name: &str,
    result_file: &str,
) {
    // 立即移除临时兼容层变量，防止通过右键菜单启动的子程序或「以管理员身份运行」受影响
    unsafe { std::env::remove_var("__COMPAT_LAYER") };
    unsafe {
        let _ = OleInitialize(None);
        let host_box = HostRef::new();
        let host_ptr = &*host_box as *const HostRef as *mut c_void;
        let host_unk = IUnknown::from_raw_borrowed(&host_ptr).expect("HostRef 指针非空");
        SHSetInstanceExplorer(Some(host_unk));
        // 记录注册后的基线引用数，兼容不同 Windows 版本是否内部 AddRef
        let baseline_refs = host_box.count();

        let owner_res = create_worker_owner_window(x, y);
        let (owner, outcome) = match owner_res {
            Ok(owner) => (Some(owner), show_context_menu_in_process(owner, path, x, y)),
            Err(e) => (None, Err(e)),
        };
        // 刷新 OLE 延迟渲染剪贴板（右键复制/剪切文件后退出进程数据不丢失）
        let _ = OleFlushClipboard();

        let status_line = match (&outcome, owner) {
            (Ok(MenuOutcome::Invoked | MenuOutcome::InvokedWindow), Some(owner_hwnd)) => {
                // 短暂泵送 50ms，让「属性」或快速拉起的外部应用完成 AddRef 或前台切换
                for _ in 0..2 {
                    pump_worker_messages();
                    std::thread::sleep(Duration::from_millis(25));
                }
                pump_worker_messages();
                let fg_now = GetForegroundWindow();
                let external_fg = !fg_now.0.is_null() && fg_now != owner_hwnd;
                let has_async_ui =
                    host_box.count() > baseline_refs || has_visible_process_window();
                if external_fg || has_async_ui {
                    "INVOKED_WINDOW".to_string()
                } else {
                    "INVOKED".to_string()
                }
            }
            (Ok(MenuOutcome::InvokedWindow), None) => "INVOKED_WINDOW".to_string(),
            (Ok(MenuOutcome::Invoked), None) => "INVOKED".to_string(),
            (Ok(MenuOutcome::Dismissed | MenuOutcome::DismissedToExternal), Some(owner_hwnd)) => {
                pump_worker_messages();
                let fg_now = GetForegroundWindow();
                if !fg_now.0.is_null() && fg_now != owner_hwnd {
                    "DISMISSED_EXT".to_string()
                } else {
                    "DISMISSED".to_string()
                }
            }
            (Ok(MenuOutcome::DismissedToExternal), None) => "DISMISSED_EXT".to_string(),
            (Ok(MenuOutcome::Dismissed), None) => "DISMISSED".to_string(),
            (Err(e), _) => format!("ERR:{e}"),
        };
        let _ = std::fs::write(result_file, status_line);

        // 显式归还 Win32 前台激活锁，保证主进程按 Esc/复制后 SetForegroundWindow(search) 可生效
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let event_w = wide(event_name);
        if let Ok(ev) = OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(event_w.as_ptr())) {
            let _ = SetEvent(ev);
            let _ = CloseHandle(ev);
        }

        // 若有异步 Shell 线程持引用（如「属性」对话框、复制进度窗），保持宿主 HWND 与进程存活直到关闭
        if matches!(
            outcome,
            Ok(MenuOutcome::Invoked | MenuOutcome::InvokedWindow)
        ) {
            let grace = Instant::now() + Duration::from_millis(250);
            let mut invisible_since: Option<Instant> = None;
            loop {
                pump_worker_messages();
                let visible = has_visible_process_window();
                if visible {
                    invisible_since = None;
                } else {
                    let since = *invisible_since.get_or_insert_with(Instant::now);
                    let refs_held = host_box.count() > baseline_refs;
                    let timed_out = since.elapsed() >= Duration::from_secs(30);
                    if (!refs_held || timed_out) && Instant::now() >= grace {
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(40));
            }
        }

        if let Some(owner_hwnd) = owner {
            let _ = DestroyWindow(owner_hwnd);
        }
        SHSetInstanceExplorer(None);
        // 保险起见：仅在外部引用归零时释放 HostRef，避免野指针
        if host_box.count() > baseline_refs {
            std::mem::forget(host_box);
        }
        OleUninitialize();
    }
}

unsafe extern "system" fn worker_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

unsafe fn create_worker_owner_window(x: i32, y: i32) -> Result<HWND, ActionError> {
    let hinstance = GetModuleHandleW(None)
        .map(|m| HINSTANCE(m.0))
        .unwrap_or_default();
    let cls = wide("SaveSearchMenuWorkerWnd");
    let wc = WNDCLASSW {
        lpfnWndProc: Some(worker_wnd_proc),
        hInstance: hinstance,
        lpszClassName: PCWSTR(cls.as_ptr()),
        ..Default::default()
    };
    let _ = RegisterClassW(&wc);
    CreateWindowExW(
        WS_EX_TOOLWINDOW,
        PCWSTR(cls.as_ptr()),
        PCWSTR::null(),
        WS_POPUP,
        x,
        y,
        0,
        0,
        None,
        None,
        Some(hinstance),
        None,
    )
    .map_err(system_error("创建菜单宿主窗口"))
}

/// 在本进程内执行菜单命令。动词位置放的是命令序号，这是接口规定的用法。
unsafe fn invoke_command(
    menu: &IContextMenu,
    owner: HWND,
    offset: usize,
    x: i32,
    y: i32,
) -> Result<(), ActionError> {
    let info = CMINVOKECOMMANDINFOEX {
        cbSize: std::mem::size_of::<CMINVOKECOMMANDINFOEX>() as u32,
        fMask: CMIC_MASK_UNICODE | CMIC_MASK_PTINVOKE,
        hwnd: owner,
        lpVerb: PCSTR(offset as *const u8),
        lpVerbW: PCWSTR(offset as *const u16),
        nShow: SW_SHOWNORMAL.0,
        ptInvoke: POINT { x, y },
        ..Default::default()
    };
    menu.InvokeCommand(&info as *const CMINVOKECOMMANDINFOEX as *const CMINVOKECOMMANDINFO)
        .map_err(system_error("执行菜单命令"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MISSING: &str = "Z:\\ss-shell-test\\does-not-exist\\file.txt";

    #[test]
    fn missing_path_reports_not_found_for_every_action() {
        let not_found = Err(ActionError::NotFound(MISSING.to_string()));
        let no_window = HWND(std::ptr::null_mut());
        assert_eq!(reveal(MISSING), not_found);
        assert_eq!(copy_path(no_window, MISSING), not_found);
        assert_eq!(show_properties(no_window, MISSING), not_found);
        assert_eq!(open_deelevated(MISSING), not_found);
        assert_eq!(
            show_context_menu(no_window, MISSING, 0, 0),
            Err(ActionError::NotFound(MISSING.to_string()))
        );
    }

    #[test]
    fn errors_explain_the_reason() {
        assert_eq!(
            ActionError::NotFound("C:\\a".into()).to_string(),
            "路径不存在：C:\\a"
        );
        let e = ActionError::System {
            action: "打开文件",
            message: "拒绝访问".into(),
        };
        assert_eq!(e.to_string(), "打开文件失败：拒绝访问");
    }

    #[test]
    fn env_block_injects_run_as_invoker_and_is_double_nul_terminated() {
        let block = build_env_block_with_run_as_invoker();
        assert!(block.len() >= 2);
        assert_eq!(block[block.len() - 1], 0);
        assert_eq!(block[block.len() - 2], 0);
        let entries: Vec<String> = block[..block.len() - 1]
            .split(|&u| u == 0)
            .filter(|s| !s.is_empty())
            .map(String::from_utf16_lossy)
            .collect();
        let compat: Vec<&String> = entries
            .iter()
            .filter(|e| e.to_ascii_uppercase().starts_with("__COMPAT_LAYER="))
            .collect();
        assert_eq!(compat, vec!["__COMPAT_LAYER=RunAsInvoker"]);
    }

    #[test]
    fn host_ref_tracks_com_refcount_and_worker_result_parses() {
        let host = HostRef::new();
        assert_eq!(host.count(), 1);
        let ptr = &*host as *const HostRef as *mut c_void;
        unsafe {
            assert_eq!(host_ref_add_ref(ptr), 2);
            assert_eq!(host.count(), 2);
            let mut out = std::ptr::null_mut();
            assert_eq!(host_ref_qi(ptr, &IUnknown::IID, &mut out), S_OK);
            assert_eq!(out, ptr);
            assert_eq!(host.count(), 3);
            assert_eq!(host_ref_release(ptr), 2);
            assert_eq!(host_ref_release(ptr), 1);
        }
        assert_eq!(parse_worker_result("INVOKED"), Ok(MenuOutcome::Invoked));
        assert_eq!(
            parse_worker_result("INVOKED_WINDOW"),
            Ok(MenuOutcome::InvokedWindow)
        );
        assert_eq!(parse_worker_result("DISMISSED"), Ok(MenuOutcome::Dismissed));
        assert_eq!(
            parse_worker_result("DISMISSED_EXT"),
            Ok(MenuOutcome::DismissedToExternal)
        );
        assert!(parse_worker_result("ERR:拒绝访问").is_err());
        assert_eq!(quote_win_arg(r"C:\My Docs\a.txt"), r#""C:\My Docs\a.txt""#);
    }

    #[test]
    fn instance_explorer_host_ref_returns_to_baseline() {
        unsafe {
            let _ = OleInitialize(None);
            let host = HostRef::new();
            let ptr = &*host as *const HostRef as *mut c_void;
            let unk = IUnknown::from_raw_borrowed(&ptr).expect("HostRef 非空");
            SHSetInstanceExplorer(Some(unk));
            let baseline = host.count();
            assert!(baseline >= 1);
            SHSetInstanceExplorer(None);
            assert_eq!(host.count(), 1);
            OleUninitialize();
        }
    }
}
