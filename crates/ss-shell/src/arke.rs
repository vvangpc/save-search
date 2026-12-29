//! 通过 Arke 官方 Integration API（`WM_COPYDATA` / `--api`）适配：
//! 1. 实时读取所有已打开的 Arke 主窗口、标签页与双栏分栏目录（按 3 档注意力优先级排序）；
//! 2. 搜索主窗「打开文件夹 / 定位文件」双通道直达 Arke（有窗口走 `WM_COPYDATA` 智能复用/新建标签页并授权置顶；
//!    全关退驻托盘或未启动且设为默认管理器时经 Explorer 降权调用 `arke.exe --api` 唤醒）。
//!
//! 协议说明（Arke `docs/integration.md`，v1）：
//! - 主窗口类名固定为 `ArkeWindow`（浮窗为 `ArkeWindow.Popup`，不会被精确匹配误命中）。
//! - 请求：`WM_COPYDATA`，`dwData = 0x454B5241`（`"ARKE"`），负载 UTF-8 JSON。
//! - 回复：Arke 在处理请求期间同步向 `wParam` 传入的接收窗口回发 `WM_COPYDATA`。
//! - UIPI 兼容：本程序以管理员权限运行，Arke 通常以普通权限运行，接收窗口必须调用
//!   `ChangeWindowMessageFilterEx(hwnd, WM_COPYDATA, MSGFLT_ALLOW, None)` 放行回包。

use std::ffi::c_void;
use std::path::Path;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    GetLastError, ERROR_CLASS_ALREADY_EXISTS, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM,
};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, ChangeWindowMessageFilterEx, CreateWindowExW, DefWindowProcW,
    DestroyWindow, FindWindowW, GetAncestor, GetClassNameW, GetTopWindow, GetWindow,
    GetWindowLongPtrW, GetWindowThreadProcessId, IsWindow, IsWindowVisible, RegisterClassW,
    SendMessageTimeoutW, SetWindowLongPtrW, ASFW_ANY, GA_ROOT, GWLP_USERDATA, GW_HWNDNEXT,
    HWND_MESSAGE, MSGFLT_ALLOW, SMTO_ABORTIFHUNG, WINDOW_EX_STYLE, WINDOW_STYLE, WM_COPYDATA,
    WNDCLASSW,
};

use crate::actions::ActionError;
use crate::explorer::OpenFolder;

/// ASCII `"ARKE"` 小端序常量。
const ARKE_COPYDATA_TAG: usize = 0x454B_5241;
/// 显式关闭 `selection`，避免大目录全选时回包膨胀。
const STATE_REQUEST_JSON: &[u8] = br#"{"v":1,"cmd":"state","selection":false}"#;
/// 跨进程等待超时（毫秒），防止目标卡死阻塞后台线程。
const SEND_TIMEOUT_MS: u32 = 250;
/// 回包安全上限（1 MB），防止异常消息耗尽内存。
const MAX_REPLY_BYTES: usize = 1024 * 1024;
const RECV_CLASS_NAME: PCWSTR = w!("SaveSearchArkeIpcRecv");
/// Windows 原生资源管理器的标准 `DelegateExecute` COM CLSID。
const NATIVE_EXPLORER_DELEGATE_CLSID: &str = "{11dbb47c-a525-400b-9e80-a54615a090c0}";

// ---- JSON 协议模型（所有可选字段 #[serde(default)]，宽容忽略未来扩展字段） ----

#[derive(Debug, Deserialize)]
struct ArkeStateReply {
    #[serde(default)]
    windows: Vec<ArkeWindowState>,
}

#[derive(Debug, Deserialize)]
struct ArkeWindowState {
    #[serde(default)]
    hwnd: String,
    #[serde(default)]
    active: bool,
    #[serde(default)]
    tabs: Vec<ArkeTabState>,
}

#[derive(Debug, Deserialize)]
struct ArkeTabState {
    #[serde(default)]
    active: bool,
    #[serde(default)]
    beside: bool,
    #[serde(default)]
    panes: Vec<ArkePaneState>,
}

#[derive(Debug, Deserialize)]
struct ArkePaneState {
    #[serde(default)]
    active: bool,
    #[serde(default)]
    location: Option<ArkeLocation>,
}

#[derive(Debug, Deserialize)]
struct ArkeLocation {
    #[serde(default)]
    kind: String,
    #[serde(default)]
    path: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ArkeAckReply {
    #[serde(default)]
    ok: bool,
}

#[derive(Debug, Serialize)]
struct ArkeOpenRequest<'a> {
    v: u8,
    cmd: &'static str,
    path: &'a str,
    new_tab: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    select: Option<&'a [&'a str]>,
}

// ---- 路径规范化与纯函数提取 ----

/// 规范化文件夹路径：
/// - 裸盘符 `"D:"` 或盘符根 `"D:/"` 统一为 `"D:\\"`（避免 Windows 视 `"D:"` 为盘符当前目录）；
/// - 普通目录与网络共享去掉末尾多余的 `\` / `/`，与 `IShellWindows` 输出风格保持一致。
fn normalize_folder_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let without_trailing = trimmed.trim_end_matches(['\\', '/']);
    let bytes = without_trailing.as_bytes();
    if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Some(format!("{without_trailing}\\"));
    }
    if without_trailing.is_empty() {
        Some(trimmed.to_string())
    } else {
        Some(without_trailing.to_string())
    }
}

fn same_folder_path(a: &str, b: &str) -> bool {
    a.trim_end_matches('\\')
        .eq_ignore_ascii_case(b.trim_end_matches('\\'))
}

/// 解析十六进制句柄字符串（如 `"0x820BA8"`），失败时回退到 `fallback_hwnd`。
fn parse_hwnd_hex(raw: &str, fallback_hwnd: isize) -> isize {
    let trimmed = raw.trim();
    let hex = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    usize::from_str_radix(hex, 16)
        .ok()
        .filter(|&v| v != 0)
        .map(|v| v as isize)
        .unwrap_or(fallback_hwnd)
}

/// 从 `ArkeLocation` 提取可用于系统文件对话框跳转的文件夹路径。
/// 仅采集 `folder` 与带非空根路径的 `search`，跳过 `archive` / `remote` / `home` / `recycle_bin` / `other` 及未知类型。
fn extract_location_path(loc: &ArkeLocation) -> Option<String> {
    match loc.kind.as_str() {
        "folder" | "search" => loc.path.as_deref().and_then(normalize_folder_path),
        _ => None,
    }
}

/// 按单个标签页内「激活分栏优先，其余分栏次之」的顺序推入路径。
fn push_tab_panes(
    out: &mut Vec<OpenFolder>,
    hwnd: isize,
    tab: &ArkeTabState,
    only_active: Option<bool>,
) {
    let mut emit = |want_active: bool| {
        for pane in &tab.panes {
            if pane.active != want_active {
                continue;
            }
            if let Some(path) = pane.location.as_ref().and_then(extract_location_path) {
                out.push(OpenFolder { hwnd, path });
            }
        }
    };
    match only_active {
        Some(flag) => emit(flag),
        None => {
            emit(true);
            emit(false);
        }
    }
}

/// 纯函数：将 Arke `state` JSON 字节解析为有序的 `Vec<OpenFolder>`。
/// 单窗口内按 3 档注意力优先级输出：
/// 1) 激活标签页的激活分栏；
/// 2) 激活标签页的副分栏 + 顶部并排模式对侧标签（`beside`）；
/// 3) 其余后台标签页（保持标签栏原序，每页先激活分栏后其余分栏）。
pub(crate) fn extract_folders_from_json(
    json_bytes: &[u8],
    fallback_hwnd: isize,
) -> Vec<OpenFolder> {
    let Ok(reply) = serde_json::from_slice::<ArkeStateReply>(json_bytes) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for win in &reply.windows {
        let hwnd = parse_hwnd_hex(&win.hwnd, fallback_hwnd);
        // 第 1 档：当前激活标签页的激活分栏
        for tab in win.tabs.iter().filter(|t| t.active) {
            push_tab_panes(&mut out, hwnd, tab, Some(true));
        }
        // 第 2 档：当前激活标签页的非激活副分栏 + 顶部并排模式对侧标签（beside）
        for tab in win.tabs.iter().filter(|t| t.active) {
            push_tab_panes(&mut out, hwnd, tab, Some(false));
        }
        for tab in win.tabs.iter().filter(|t| !t.active && t.beside) {
            push_tab_panes(&mut out, hwnd, tab, None);
        }
        // 第 3 档：其余后台标签页（保持标签栏顺序）
        for tab in win.tabs.iter().filter(|t| !t.active && !t.beside) {
            push_tab_panes(&mut out, hwnd, tab, None);
        }
    }
    out
}

/// 根据当前 Arke `state` 决定目标主窗口句柄以及是否需要新建标签页。
/// 仅当最近使用主窗口的当前激活分栏已是目标目录或空白主页（`home`）时原地复用（`new_tab = false`），
/// 其余一律新建标签页（`new_tab = true`）避免冲掉用户正在浏览的工作目录。
fn decide_open_target(
    reply: &ArkeStateReply,
    fallback_hwnd: isize,
    target_dir: &str,
) -> (isize, bool) {
    let Some(win) = reply
        .windows
        .iter()
        .find(|w| w.active)
        .or_else(|| reply.windows.first())
    else {
        return (fallback_hwnd, true);
    };
    let hwnd = parse_hwnd_hex(&win.hwnd, fallback_hwnd);
    let reuse = win
        .tabs
        .iter()
        .find(|t| t.active)
        .and_then(|t| t.panes.iter().find(|p| p.active))
        .and_then(|p| p.location.as_ref())
        .is_some_and(|loc| {
            loc.kind == "home"
                || (loc.kind == "folder"
                    && loc
                        .path
                        .as_deref()
                        .and_then(normalize_folder_path)
                        .is_some_and(|p| same_folder_path(&p, target_dir)))
        });
    (hwnd, !reuse)
}

// ---- 已打开文件夹采集 ----

/// 采集当前所有已打开的 Arke 窗口目录（按窗口 Z 序 + 同窗口 3 档注意力优先级排序）。
/// 未运行、仅托盘驻留、超时或解析失败均安全返回空列表。
pub(crate) fn collect_arke_folders() -> Vec<OpenFolder> {
    let arke_hwnd = match unsafe { FindWindowW(w!("ArkeWindow"), PCWSTR::null()) } {
        Ok(h) if !h.0.is_null() => h,
        _ => return Vec::new(),
    };
    let Some(reply_bytes) = request_via_copydata(arke_hwnd, STATE_REQUEST_JSON) else {
        return Vec::new();
    };
    let mut folders = extract_folders_from_json(&reply_bytes, arke_hwnd.0 as isize);
    // 将句柄统一归一化为顶层窗口句柄（GA_ROOT），确保与 explorer::top_level_z_order 100% 匹配
    for folder in &mut folders {
        if folder.hwnd != 0 {
            let h = HWND(folder.hwnd as *mut c_void);
            if unsafe { IsWindow(Some(h)) }.as_bool() {
                let root = unsafe { GetAncestor(h, GA_ROOT) };
                if !root.0.is_null() {
                    folder.hwnd = root.0 as isize;
                }
            }
        }
    }
    folders
}

// ---- 搜索主窗打开文件夹 / 定位文件双通道适配 ----

/// 尝试在 Arke 中打开文件夹；若当前未运行 Arke 且系统默认文件夹管理器不是 Arke，返回 `None` 交回原生 Explorer。
pub(crate) fn try_open_folder_in_arke(dir_path: &str) -> Option<Result<(), ActionError>> {
    let target_dir = normalize_folder_path(dir_path)?;
    try_open_in_arke(&target_dir, None)
}

/// 尝试在 Arke 中打开文件所在目录并选中该文件；若未启用 Arke 通道，返回 `None` 交回原生 `SHOpenFolderAndSelectItems`。
pub(crate) fn try_reveal_file_in_arke(file_path: &str) -> Option<Result<(), ActionError>> {
    let path = Path::new(file_path);
    let parent = path.parent()?.to_str()?;
    let target_dir = normalize_folder_path(parent)?;
    let file_name = path.file_name()?.to_str()?;
    if file_name.is_empty() {
        return None;
    }
    try_open_in_arke(&target_dir, Some(file_name))
}

/// 检查顶层可见窗口 Z 序：原生资源管理器（`CabinetWClass`）是否位于 `ArkeWindow` 之前。
fn is_native_explorer_above_arke() -> bool {
    let mut cls_buf = [0u16; 64];
    unsafe {
        let mut cur = GetTopWindow(None).ok();
        for _ in 0..65_536 {
            let Some(hwnd) = cur else {
                break;
            };
            if IsWindowVisible(hwnd).as_bool() {
                let n = GetClassNameW(hwnd, &mut cls_buf);
                if n > 0 {
                    let cls = String::from_utf16_lossy(&cls_buf[..n as usize]);
                    if cls == "CabinetWClass" {
                        return true;
                    }
                    if cls == "ArkeWindow" {
                        return false;
                    }
                }
            }
            cur = GetWindow(hwnd, GW_HWNDNEXT).ok();
        }
    }
    false
}

fn try_open_in_arke(
    target_dir: &str,
    select_name: Option<&str>,
) -> Option<Result<(), ActionError>> {
    let select_arr = select_name.map(|n| [n]);
    let select_slice = select_arr.as_ref().map(|a| a.as_slice());
    let open_arke_hwnd = unsafe { FindWindowW(w!("ArkeWindow"), PCWSTR::null()) }
        .ok()
        .filter(|h| !h.0.is_null());
    let default_arke_exe = registered_default_arke_exe();

    // 通道 1：当前已有打开的 ArkeWindow（兼顾安装版与便携版），走 WM_COPYDATA < 0.2 ms 直达
    if let Some(arke_hwnd) = open_arke_hwnd {
        // 当系统默认管理器不是 Arke，且屏幕上原生 Explorer 窗口位于 Arke 之前时，
        // 尊重用户当前正在使用的原生 Explorer，不劫持给后台未设默认的 Arke 窗口。
        if default_arke_exe.is_none() && is_native_explorer_above_arke() {
            return None;
        }
        let (win_raw, new_tab) = request_via_copydata(arke_hwnd, STATE_REQUEST_JSON)
            .and_then(|bytes| serde_json::from_slice::<ArkeStateReply>(&bytes).ok())
            .map(|reply| decide_open_target(&reply, arke_hwnd.0 as isize, target_dir))
            .unwrap_or((arke_hwnd.0 as isize, true));
        let candidate = HWND(win_raw as *mut c_void);
        let target_hwnd =
            if !candidate.0.is_null() && unsafe { IsWindow(Some(candidate)) }.as_bool() {
                candidate
            } else {
                arke_hwnd
            };

        // 当前 SaveSearch 处于前台，显式将前台激活权限授予 Arke 进程，防止窗口仅在任务栏闪烁
        unsafe {
            let mut pid: u32 = 0;
            GetWindowThreadProcessId(target_hwnd, Some(&mut pid));
            if pid != 0 {
                let _ = AllowSetForegroundWindow(pid);
            } else {
                let _ = AllowSetForegroundWindow(ASFW_ANY);
            }
        }

        let req = ArkeOpenRequest {
            v: 1,
            cmd: "open",
            path: target_dir,
            new_tab,
            select: select_slice,
        };
        if let Ok(req_bytes) = serde_json::to_vec(&req) {
            if let Some(reply_bytes) = request_via_copydata(target_hwnd, &req_bytes) {
                if serde_json::from_slice::<ArkeAckReply>(&reply_bytes).is_ok_and(|r| r.ok) {
                    return Some(Ok(()));
                }
            }
        }
    }

    // 通道 2：无 ArkeWindow（托盘驻留或未启动）或通道 1 未响应 -> 若注册表默认管理器为 Arke，
    // 通过 Explorer 桌面降权执行 `arke.exe --api ...` 唤醒（不继承管理员权限，WINDOWS_GUI 子系统无黑框）
    let arke_exe = default_arke_exe?;
    let req = ArkeOpenRequest {
        v: 1,
        cmd: "open",
        path: target_dir,
        new_tab: false,
        select: select_slice,
    };
    let json_str = serde_json::to_string(&req).ok()?;
    let args = format!("--api {}", quote_windows_arg(&json_str));
    match crate::actions::shell_execute_deelevated(&arke_exe, &args, target_dir, "open") {
        Ok(()) => Some(Ok(())),
        // 降权唤醒失败时返回 None，允许上层无缝回退到原生 Explorer，避免阻塞用户操作
        Err(_) => None,
    }
}

// ---- 注册表默认文件夹处理器探测与命令行参数转义 ----

fn read_hkcu_sz(subkey: &str, value_name: Option<&str>) -> Option<String> {
    let wkey = ss_platform::wide(subkey);
    let wval = value_name.map(ss_platform::wide);
    let lpvalue = wval
        .as_ref()
        .map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr()));
    let mut cb_bytes: u32 = 0;
    let err = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(wkey.as_ptr()),
            lpvalue,
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut cb_bytes),
        )
    };
    if err.0 != 0 || cb_bytes < 2 {
        return None;
    }
    let mut buf = vec![0u16; (cb_bytes as usize).div_ceil(2)];
    let mut read_bytes = (buf.len() * std::mem::size_of::<u16>()) as u32;
    let err = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(wkey.as_ptr()),
            lpvalue,
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut c_void),
            Some(&mut read_bytes),
        )
    };
    if err.0 != 0 {
        return None;
    }
    let valid_u16 = (read_bytes as usize) / 2;
    let slice = &buf[..valid_u16.min(buf.len())];
    let len = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    let text = String::from_utf16_lossy(&slice[..len]);
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// 从注册表命令行字符串（如 `"C:\...\Arke\arke.exe" "%1"`）中解析 `arke.exe` 可执行路径。
fn parse_arke_exe_from_command(cmd: &str) -> Option<String> {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return None;
    }
    let exe = if let Some(rest) = trimmed.strip_prefix('"') {
        let end = rest.find('"')?;
        &rest[..end]
    } else {
        trimmed.split_whitespace().next()?
    };
    let exe = exe.trim();
    let is_arke = Path::new(exe)
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("arke.exe"));
    is_arke.then(|| exe.to_string())
}

/// 判定某条 `HKCU\...\command` 注册表键的归属：
/// - `None`：该键在 HKCU 中未配置，可继续检查下一个回退键；
/// - `Some(Some(exe))`：明确指向 Arke；
/// - `Some(None)`：明确指向原生 Explorer（如 `DelegateExecute` 切回原生 CLSID）或其他管理器，禁止向后穿透。
fn classify_shell_command_key(
    default_cmd: Option<&str>,
    delegate_execute: Option<&str>,
) -> Option<Option<String>> {
    if default_cmd.is_none() && delegate_execute.is_none() {
        return None;
    }
    if delegate_execute
        .map(str::trim)
        .is_some_and(|clsid| clsid.eq_ignore_ascii_case(NATIVE_EXPLORER_DELEGATE_CLSID))
    {
        return Some(None);
    }
    Some(default_cmd.and_then(parse_arke_exe_from_command))
}

fn inspect_command_key(subkey: &str) -> Option<Option<String>> {
    let cmd = read_hkcu_sz(subkey, None);
    let delegate = read_hkcu_sz(subkey, Some("DelegateExecute"));
    classify_shell_command_key(cmd.as_deref(), delegate.as_deref())
}

/// 查询当前用户注册表默认文件夹打开命令是否指向存在的 `arke.exe`。
/// 严格尊重显式默认动词与 `DelegateExecute`，切回原生 Explorer 后绝不误读残留项。
fn registered_default_arke_exe() -> Option<String> {
    if let Some(verb) = read_hkcu_sz(r"Software\Classes\Folder\shell", None) {
        let verb = verb.trim();
        if !verb.is_empty() && !verb.contains('\\') {
            let explicit_key = format!(r"Software\Classes\Folder\shell\{verb}\command");
            if let Some(decision) = inspect_command_key(&explicit_key) {
                return decision.filter(|exe| Path::new(exe).is_file());
            }
        }
    }

    for key in [
        r"Software\Classes\Folder\shell\open\command",
        r"Software\Classes\Directory\shell\open\command",
    ] {
        if let Some(decision) = inspect_command_key(key) {
            return decision.filter(|exe| Path::new(exe).is_file());
        }
    }
    None
}

/// 按 Windows `CommandLineToArgvW` / MSVCRT 规则将单个参数安全包裹在双引号内。
fn quote_windows_arg(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 4);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..backslashes * 2 + 1 {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            _ => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(ch);
            }
        }
    }
    for _ in 0..backslashes * 2 {
        out.push('\\');
    }
    out.push('"');
    out
}

// ---- Win32 HWND_MESSAGE 接收器与 WM_COPYDATA 收发 ----

struct ReplySlot {
    data: Option<Vec<u8>>,
}

struct DestroyGuard(HWND);
impl Drop for DestroyGuard {
    fn drop(&mut self) {
        unsafe {
            SetWindowLongPtrW(self.0, GWLP_USERDATA, 0);
            let _ = DestroyWindow(self.0);
        }
    }
}

fn ensure_recv_class() -> bool {
    static REGISTERED: OnceLock<bool> = OnceLock::new();
    *REGISTERED.get_or_init(|| unsafe {
        let Ok(module) = GetModuleHandleW(None) else {
            return false;
        };
        let wc = WNDCLASSW {
            lpfnWndProc: Some(recv_wndproc),
            hInstance: HINSTANCE(module.0),
            lpszClassName: RECV_CLASS_NAME,
            ..Default::default()
        };
        RegisterClassW(&wc) != 0 || GetLastError() == ERROR_CLASS_ALREADY_EXISTS
    })
}

unsafe extern "system" fn recv_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_COPYDATA {
        let cds_ptr = lparam.0 as *const COPYDATASTRUCT;
        let slot_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut ReplySlot;
        if !cds_ptr.is_null() && !slot_ptr.is_null() {
            let cds = &*cds_ptr;
            let len = cds.cbData as usize;
            if cds.dwData == ARKE_COPYDATA_TAG
                && !cds.lpData.is_null()
                && len > 0
                && len <= MAX_REPLY_BYTES
            {
                let slice = std::slice::from_raw_parts(cds.lpData as *const u8, len);
                (*slot_ptr).data = Some(slice.to_vec());
                return LRESULT(1);
            }
        }
        return LRESULT(0);
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

fn request_via_copydata(target_hwnd: HWND, payload: &[u8]) -> Option<Vec<u8>> {
    if !ensure_recv_class() {
        return None;
    }
    unsafe {
        let module = GetModuleHandleW(None).ok()?;
        let recv_hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            RECV_CLASS_NAME,
            PCWSTR::null(),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(HINSTANCE(module.0)),
            None,
        )
        .ok()?;
        let _guard = DestroyGuard(recv_hwnd);

        // 放行普通权限 Arke 发往管理员权限 SaveSearch 的 WM_COPYDATA 回包
        let _ = ChangeWindowMessageFilterEx(recv_hwnd, WM_COPYDATA, MSGFLT_ALLOW, None);

        let mut slot = ReplySlot { data: None };
        SetWindowLongPtrW(
            recv_hwnd,
            GWLP_USERDATA,
            (&mut slot as *mut ReplySlot) as isize,
        );

        let cds = COPYDATASTRUCT {
            dwData: ARKE_COPYDATA_TAG,
            cbData: payload.len() as u32,
            lpData: payload.as_ptr() as *mut c_void,
        };
        let mut send_result: usize = 0;
        let ok = SendMessageTimeoutW(
            target_hwnd,
            WM_COPYDATA,
            WPARAM(recv_hwnd.0 as usize),
            LPARAM((&cds as *const COPYDATASTRUCT) as isize),
            SMTO_ABORTIFHUNG,
            SEND_TIMEOUT_MS,
            Some(&mut send_result),
        );
        if ok.0 == 0 || send_result == 0 {
            return None;
        }
        slot.data
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(folders: &[OpenFolder]) -> Vec<&str> {
        folders.iter().map(|f| f.path.as_str()).collect()
    }

    #[test]
    fn extracts_three_tier_attention_priority() {
        let json = br#"{
            "v": 1,
            "windows": [
                {
                    "hwnd": "0x820BA8",
                    "active": true,
                    "tabs": [
                        {
                            "active": false,
                            "panes": [
                                { "active": false, "location": { "kind": "folder", "path": "E:\\bg1-secondary" } },
                                { "active": true,  "location": { "kind": "folder", "path": "E:\\bg1-primary" } }
                            ]
                        },
                        {
                            "active": false,
                            "beside": true,
                            "panes": [
                                { "active": false, "location": { "kind": "folder", "path": "E:\\beside-secondary" } },
                                { "active": true,  "location": { "kind": "folder", "path": "E:\\beside-primary" } }
                            ]
                        },
                        {
                            "active": true,
                            "panes": [
                                { "active": false, "location": { "kind": "folder", "path": "E:\\active-secondary" } },
                                { "active": true,  "location": { "kind": "folder", "path": "E:\\active-primary" } }
                            ]
                        },
                        {
                            "active": false,
                            "panes": [
                                { "active": true, "location": { "kind": "folder", "path": "E:\\bg2" } }
                            ]
                        }
                    ]
                },
                {
                    "hwnd": "0x100",
                    "active": false,
                    "tabs": [
                        {
                            "active": true,
                            "panes": [
                                { "active": true, "location": { "kind": "folder", "path": "D:\\win2" } }
                            ]
                        }
                    ]
                }
            ]
        }"#;

        let got = extract_folders_from_json(json, 999);
        assert_eq!(
            paths(&got),
            [
                "E:\\active-primary",
                "E:\\active-secondary",
                "E:\\beside-primary",
                "E:\\beside-secondary",
                "E:\\bg1-primary",
                "E:\\bg1-secondary",
                "E:\\bg2",
                "D:\\win2",
            ]
        );
        assert!(got[..7].iter().all(|f| f.hwnd == 0x820BA8));
        assert_eq!(got[7].hwnd, 0x100);
    }

    #[test]
    fn filters_location_kinds_and_normalizes_drive_roots() {
        let json = br#"{
            "v": 1,
            "windows": [
                {
                    "hwnd": "0x20",
                    "tabs": [
                        { "active": true,  "panes": [{ "active": true, "location": { "kind": "folder", "path": "D:" } }] },
                        { "active": false, "panes": [{ "active": true, "location": { "kind": "folder", "path": "E:\\Work\\Proj\\" } }] },
                        { "active": false, "panes": [{ "active": true, "location": { "kind": "search", "query": "pdf", "path": "C:\\Docs\\" } }] },
                        { "active": false, "panes": [{ "active": true, "location": { "kind": "search", "query": "all" } }] },
                        { "active": false, "panes": [{ "active": true, "location": { "kind": "archive", "path": "D:\\pack.zip", "inside": "a" } }] },
                        { "active": false, "panes": [{ "active": true, "location": { "kind": "remote", "url": "sftp://host/dir" } }] },
                        { "active": false, "panes": [{ "active": true, "location": { "kind": "home" } }] },
                        { "active": false, "panes": [{ "active": true, "location": { "kind": "recycle_bin" } }] },
                        { "active": false, "panes": [{ "active": true, "location": { "kind": "other" } }] },
                        { "active": false, "panes": [{ "active": true, "location": { "kind": "cloud_virtual", "path": "X:\\ignored" } }] }
                    ]
                }
            ]
        }"#;

        let got = extract_folders_from_json(json, 1);
        assert_eq!(paths(&got), ["D:\\", "E:\\Work\\Proj", "C:\\Docs"]);
    }

    #[test]
    fn parses_hex_hwnd_and_handles_invalid_json() {
        assert_eq!(parse_hwnd_hex("0x820BA8", 77), 0x820BA8);
        assert_eq!(parse_hwnd_hex("  0X1a2b  ", 77), 0x1A2B);
        assert_eq!(parse_hwnd_hex("", 77), 77);
        assert_eq!(parse_hwnd_hex("0x0", 77), 77);
        assert_eq!(parse_hwnd_hex("not-hex", 77), 77);

        assert!(extract_folders_from_json(b"", 1).is_empty());
        assert!(extract_folders_from_json(b"{broken", 1).is_empty());
        assert!(extract_folders_from_json(br#"{"v":1,"windows":[]}"#, 1).is_empty());
        assert!(extract_folders_from_json(
            br#"{"v":1,"error":{"code":"unavailable","message":"busy"}}"#,
            1
        )
        .is_empty());
    }

    #[test]
    fn smart_tab_reuse_only_reuses_home_or_matching_folder() {
        let make_reply = |loc_json: &str| -> ArkeStateReply {
            let s = format!(
                r#"{{"v":1,"windows":[{{"hwnd":"0x42","active":true,"tabs":[{{"active":true,"panes":[{{"active":true,"location":{loc_json}}}]}}]}}]}}"#
            );
            serde_json::from_str(&s).unwrap()
        };

        // 空白主页 -> 原地复用
        assert_eq!(
            decide_open_target(&make_reply(r#"{"kind":"home"}"#), 1, r"E:\AI-AI\save-search"),
            (0x42, false)
        );
        // 当前激活分栏正好是目标目录（忽略大小写及末尾反斜杠）-> 原地复用
        assert_eq!(
            decide_open_target(
                &make_reply(r#"{"kind":"folder","path":"e:\\ai-ai\\save-search\\"}"#),
                1,
                r"E:\AI-AI\save-search"
            ),
            (0x42, false)
        );
        // 盘符根匹配 -> 原地复用
        assert_eq!(
            decide_open_target(&make_reply(r#"{"kind":"folder","path":"d:"}"#), 1, r"D:\"),
            (0x42, false)
        );
        // 其他目录 -> 新建标签页
        assert_eq!(
            decide_open_target(
                &make_reply(r#"{"kind":"folder","path":"E:\\Other"}"#),
                1,
                r"E:\AI-AI\save-search"
            ),
            (0x42, true)
        );
        // 搜索页或压缩包页 -> 新建标签页
        assert_eq!(
            decide_open_target(
                &make_reply(r#"{"kind":"search","path":"E:\\AI-AI\\save-search"}"#),
                1,
                r"E:\AI-AI\save-search"
            ),
            (0x42, true)
        );
        assert_eq!(
            decide_open_target(
                &make_reply(r#"{"kind":"archive","path":"E:\\pack.zip"}"#),
                1,
                r"E:\AI-AI\save-search"
            ),
            (0x42, true)
        );
    }

    #[test]
    fn parses_arke_exe_from_registry_command_strings() {
        assert_eq!(
            parse_arke_exe_from_command(
                r#""C:\Users\Administrator\AppData\Local\Programs\Arke\arke.exe" "%1""#
            )
            .as_deref(),
            Some(r"C:\Users\Administrator\AppData\Local\Programs\Arke\arke.exe")
        );
        assert_eq!(
            parse_arke_exe_from_command(r#"D:\Tools\Arke\ARKE.EXE --new-window "%1""#).as_deref(),
            Some(r"D:\Tools\Arke\ARKE.EXE")
        );
        assert_eq!(
            parse_arke_exe_from_command(r#""C:\Windows\explorer.exe" "%1""#),
            None
        );
        assert_eq!(
            parse_arke_exe_from_command(
                r#""C:\Program Files\Tencent\WeType\3.0.4.27\wetype_update.exe" -filetransfer "%1""#
            ),
            None
        );
        assert_eq!(parse_arke_exe_from_command(""), None);
    }

    #[test]
    fn shell_command_classification_prevents_stale_fallback_when_switched_to_explorer() {
        // 键完全未配置 -> 返回 None，允许继续查下一个回退键
        assert_eq!(classify_shell_command_key(None, None), None);
        // DelegateExecute 已切回原生 Explorer CLSID，即使 (Default) 残留 arke.exe 也必须判定为非 Arke
        assert_eq!(
            classify_shell_command_key(
                Some(r#""C:\Users\Administrator\AppData\Local\Programs\Arke\arke.exe" "%1""#),
                Some("{11DBB47C-A525-400B-9E80-A54615A090C0}")
            ),
            Some(None)
        );
        // 显式指向原生 explorer.exe -> 返回 Some(None) 阻止穿透
        assert_eq!(
            classify_shell_command_key(Some(r#""C:\Windows\explorer.exe" "%1""#), None),
            Some(None)
        );
        // 正常 Arke 配置（带 Arke 自有 DelegateExecute）-> 命中 Arke
        assert_eq!(
            classify_shell_command_key(
                Some(r#""C:\Users\Administrator\AppData\Local\Programs\Arke\arke.exe" "%1""#),
                Some("{8F3B6C21-4E7A-4D2B-9C5E-A1D04F7E3340}")
            ),
            Some(Some(
                r"C:\Users\Administrator\AppData\Local\Programs\Arke\arke.exe".to_string()
            ))
        );
    }

    #[test]
    fn windows_arg_quoting_roundtrips_through_command_line_to_argv() {
        use windows::Win32::Foundation::{LocalFree, HLOCAL};
        use windows::Win32::UI::Shell::CommandLineToArgvW;

        let samples = [
            ArkeOpenRequest {
                v: 1,
                cmd: "open",
                path: r"D:\",
                new_tab: false,
                select: Some(&[r#"报告 "终稿" v1.docx"#]),
            },
            ArkeOpenRequest {
                v: 1,
                cmd: "open",
                path: r"E:\我的坚果云\专利\行之\00.审查意见",
                new_tab: true,
                select: None,
            },
        ];

        for req in samples {
            let json = serde_json::to_string(&req).unwrap();
            let cmdline = format!("arke.exe --api {}", quote_windows_arg(&json));
            let wide = ss_platform::wide(&cmdline);
            let mut argc: i32 = 0;
            unsafe {
                let argv = CommandLineToArgvW(PCWSTR(wide.as_ptr()), &mut argc);
                assert!(!argv.is_null());
                assert_eq!(argc, 3);
                let arg1 = PCWSTR((*argv.add(1)).0).to_string().unwrap();
                let arg2 = PCWSTR((*argv.add(2)).0).to_string().unwrap();
                let _ = LocalFree(Some(HLOCAL(argv as *mut c_void)));
                assert_eq!(arg1, "--api");
                assert_eq!(arg2, json);
            }
        }
    }
}
