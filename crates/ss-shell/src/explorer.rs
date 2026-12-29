//! 枚举当前所有已打开的资源管理器窗口及其当前文件夹路径。
//!
//! COM 调用链：IShellWindows → (每个窗口的 IDispatch) → IServiceProvider →
//! QueryService(SID_STopLevelBrowser, IShellBrowser) → QueryActiveShellView →
//! IFolderView → GetFolder(IPersistFolder2) → GetCurFolder → PIDL → 路径。
//!
//! 调用前需在本线程初始化 COM（STA）。

use std::ffi::c_void;

use windows::core::Interface;
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, IServiceProvider, CLSCTX_ALL};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Shell::{
    IFolderView, IPersistFolder2, IShellBrowser, IShellWindows, SHGetPathFromIDListEx, ShellWindows,
    GPFIDL_DEFAULT, SID_STopLevelBrowser,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetAncestor, GetTopWindow, GetWindow, IsWindowVisible, GA_ROOT, GW_HWNDNEXT,
};

/// 路径缓冲区大小：NTFS 路径上限，足够容纳超过 `MAX_PATH` 的路径。
const PATH_BUF_LEN: usize = 32_768;

/// 一个已打开的资源管理器窗口。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenFolder {
    /// 顶层窗口句柄（`HWND` 不能跨线程传递，这里保存为整数；用 `HWND(hwnd as _)` 还原）。
    pub hwnd: isize,
    pub path: String,
}

/// 返回已打开的资源管理器与 Arke 文件夹，最上层的窗口在前，相同路径只保留最上层的。失败返回空。
pub fn enumerate_open_folders_by_z_order() -> Vec<OpenFolder> {
    // 先收集 Arke 官方 API 结果（保留窗口内 3 档激活标签优先级），再追加 IShellWindows 结果；
    // 同路径去重时自动剔除 Arke 为云盘目录注册在 IShellWindows 中的伪装重复项。
    let mut folders = crate::arke::collect_arke_folders();
    folders.extend(collect_open_folders());
    // Win11 多标签资源管理器与 Arke 多标签均共享同一个顶层 HWND；
    // 先对 wanted 去重，避免 top_level_z_order 中 order.len() 永远达不到 wanted.len()。
    let mut wanted: Vec<isize> = folders.iter().map(|f| f.hwnd).collect();
    wanted.sort_unstable();
    wanted.dedup();
    sort_and_dedup_by_z_order(folders, &top_level_z_order(&wanted))
}

/// 按 Z 序排序（不在 `z_order` 里的放最后）并按路径去重。
fn sort_and_dedup_by_z_order(mut folders: Vec<OpenFolder>, z_order: &[isize]) -> Vec<OpenFolder> {
    let rank = |hwnd: isize| z_order.iter().position(|&h| h == hwnd).unwrap_or(usize::MAX);
    folders.sort_by_key(|f| rank(f.hwnd));
    let mut out: Vec<OpenFolder> = Vec::with_capacity(folders.len());
    for folder in folders {
        let norm = folder.path.trim_end_matches('\\');
        if !out
            .iter()
            .any(|f| f.path.trim_end_matches('\\').eq_ignore_ascii_case(norm))
        {
            out.push(folder);
        }
    }
    out
}

/// 从最上层往下遍历顶层窗口，找齐 `wanted` 后停止。
fn top_level_z_order(wanted: &[isize]) -> Vec<isize> {
    let mut order = Vec::with_capacity(wanted.len());
    unsafe {
        let mut cur = GetTopWindow(None).ok();
        // 遍历期间窗口可能变化，加上限防止死循环
        for _ in 0..65_536 {
            let Some(hwnd) = cur else {
                break;
            };
            let raw = hwnd.0 as isize;
            if wanted.contains(&raw) && !order.contains(&raw) {
                order.push(raw);
                if order.len() == wanted.len() {
                    break;
                }
            }
            cur = GetWindow(hwnd, GW_HWNDNEXT).ok();
        }
    }
    order
}

/// 将可见的激活标签页（`active == true`）排在后台隐藏标签页之前（稳定排序）。
/// 随后经过 `sort_and_dedup_by_z_order` 按顶层 `hwnd` 稳定排序后，
/// 每个 Win11 多标签原生资源管理器窗口内部都会保持「当前激活标签排第 1，后台标签按原序排在后」。
fn prioritize_active_tabs(mut items: Vec<(OpenFolder, bool)>) -> Vec<OpenFolder> {
    items.sort_by_key(|&(_, active)| !active);
    items.into_iter().map(|(folder, _)| folder).collect()
}

/// 枚举所有资源管理器窗口，同窗口内激活可见标签优先，不按窗口 Z 序排序、不去重。
fn collect_open_folders() -> Vec<OpenFolder> {
    let mut raw_items: Vec<(OpenFolder, bool)> = Vec::new();
    unsafe {
        let shell_windows: IShellWindows =
            match CoCreateInstance(&ShellWindows, None, CLSCTX_ALL) {
                Ok(s) => s,
                Err(_) => return Vec::new(),
            };
        let mut buf = vec![0u16; PATH_BUF_LEN];
        let count = shell_windows.Count().unwrap_or(0);
        for i in 0..count {
            let var = VARIANT::from(i);
            let Ok(disp) = shell_windows.Item(&var) else {
                continue;
            };
            let Ok(sp) = disp.cast::<IServiceProvider>() else {
                continue;
            };
            let browser: IShellBrowser =
                match sp.QueryService(&SID_STopLevelBrowser) {
                    Ok(b) => b,
                    Err(_) => continue,
                };
            let Ok(view) = browser.QueryActiveShellView() else {
                continue;
            };
            let Ok(fv) = view.cast::<IFolderView>() else {
                continue;
            };
            let pf2: IPersistFolder2 = match fv.GetFolder() {
                Ok(p) => p,
                Err(_) => continue,
            };
            let Ok(pidl) = pf2.GetCurFolder() else {
                continue;
            };

            let ok = SHGetPathFromIDListEx(pidl, &mut buf, GPFIDL_DEFAULT).as_bool();
            CoTaskMemFree(Some(pidl as *const c_void));
            if !ok {
                continue;
            }
            let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            let path = String::from_utf16_lossy(&buf[..len]);
            if path.is_empty() {
                continue;
            }
            let (hwnd, active_tab) = match browser.GetWindow() {
                Ok(tab_hwnd) if !tab_hwnd.0.is_null() => {
                    let root = GetAncestor(tab_hwnd, GA_ROOT);
                    let top = if root.0.is_null() { tab_hwnd } else { root };
                    let visible = IsWindowVisible(tab_hwnd).as_bool();
                    (top.0 as isize, visible)
                }
                _ => (0, false),
            };
            raw_items.push((OpenFolder { hwnd, path }, active_tab));
        }
    }
    prioritize_active_tabs(raw_items)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(hwnd: isize, path: &str) -> OpenFolder {
        OpenFolder {
            hwnd,
            path: path.to_string(),
        }
    }

    #[test]
    fn sorts_top_window_first_and_keeps_topmost_duplicate() {
        let folders = vec![
            folder(1, "C:\\a"),
            folder(2, "C:\\b"),
            folder(3, "c:\\A"),
            folder(4, "C:\\unknown"),
        ];
        let sorted = sort_and_dedup_by_z_order(folders, &[3, 2, 1]);
        assert_eq!(
            sorted,
            [folder(3, "c:\\A"), folder(2, "C:\\b"), folder(4, "C:\\unknown")]
        );
    }

    #[test]
    fn duplicate_hwnd_tabs_keep_relative_order_and_dedup_trailing_slash() {
        let folders = vec![
            folder(10, "D:\\Proj\\"),
            folder(10, "D:\\Docs"),
            folder(20, "d:\\proj"),
        ];
        let sorted = sort_and_dedup_by_z_order(folders, &[10, 20]);
        assert_eq!(sorted, [folder(10, "D:\\Proj\\"), folder(10, "D:\\Docs")]);
    }

    #[test]
    fn arke_tabs_preserve_active_first_and_dedup_nutstore_shell_windows() {
        let arke_hwnd = 0x820BA8;
        let explorer_hwnd = 0x102030;
        let folders = vec![
            // Arke API 结果在前：当前激活标签排第 1，其余 4 个标签紧随其后
            folder(arke_hwnd, r"E:\我的坚果云\专利\行之\00.审查意见"),
            folder(arke_hwnd, r"E:\AI-AI\save-search"),
            folder(arke_hwnd, r"C:\Users\Administrator\Desktop\审查意见模板"),
            folder(arke_hwnd, r"C:\Users\Administrator\Desktop\各种检索模版"),
            folder(arke_hwnd, r"E:\我的坚果云\专利\行之"),
            // IShellWindows 结果在后：含 Arke 为坚果云伪装注册的 2 个重复项 + 1 个原生 Explorer
            folder(arke_hwnd, r"E:\我的坚果云\专利\行之"),
            folder(arke_hwnd, r"E:\我的坚果云\专利\行之\00.审查意见"),
            folder(explorer_hwnd, r"D:\NativeExplorer"),
        ];

        // 原生 Explorer 在 Z 序最前时：Explorer 排第 1，Arke 5 个标签保持激活项排首位
        let sorted = sort_and_dedup_by_z_order(folders.clone(), &[explorer_hwnd, arke_hwnd]);
        assert_eq!(sorted.len(), 6);
        assert_eq!(sorted[0], folder(explorer_hwnd, r"D:\NativeExplorer"));
        assert_eq!(
            sorted[1],
            folder(arke_hwnd, r"E:\我的坚果云\专利\行之\00.审查意见")
        );

        // Arke 在 Z 序最前时：激活标签排总第 1，原生 Explorer 排在 5 个 Arke 标签之后
        let sorted = sort_and_dedup_by_z_order(folders, &[arke_hwnd, explorer_hwnd]);
        assert_eq!(sorted.len(), 6);
        assert_eq!(
            sorted[0],
            folder(arke_hwnd, r"E:\我的坚果云\专利\行之\00.审查意见")
        );
        assert_eq!(sorted[5], folder(explorer_hwnd, r"D:\NativeExplorer"));
    }

    #[test]
    fn win11_native_explorer_active_tabs_rank_first_per_window() {
        let win1 = 0x1111;
        let win2 = 0x2222;
        let prioritized = prioritize_active_tabs(vec![
            (folder(win1, r"C:\w1-tab1"), false),
            (folder(win1, r"C:\w1-tab2-active"), true),
            (folder(win1, r"C:\w1-tab3"), false),
            (folder(win2, r"D:\w2-tab1"), false),
            (folder(win2, r"D:\w2-tab2"), false),
            (folder(win2, r"D:\w2-tab3-active"), true),
        ]);
        let sorted = sort_and_dedup_by_z_order(prioritized, &[win2, win1]);
        assert_eq!(
            sorted,
            [
                folder(win2, r"D:\w2-tab3-active"),
                folder(win2, r"D:\w2-tab1"),
                folder(win2, r"D:\w2-tab2"),
                folder(win1, r"C:\w1-tab2-active"),
                folder(win1, r"C:\w1-tab1"),
                folder(win1, r"C:\w1-tab3"),
            ]
        );
    }
}
