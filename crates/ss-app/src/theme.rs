//! 目录分组界面的暖纸色板、GDI 画刷缓存与 DWM 窗口外观。
//!
//! 所有颜色均采用 Windows COLORREF 格式（0x00BBGGRR）。

use std::cell::RefCell;
use std::ffi::c_void;

use windows::Win32::Foundation::{COLORREF, HWND};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR,
    DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
};
use windows::Win32::Graphics::Gdi::{CreateSolidBrush, DeleteObject, HBRUSH, HGDIOBJ};

/// 由 r/g/b 组成 COLORREF（0x00BBGGRR）。
pub const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

/// 搜索、位置快选和设置窗口共用的语义色板。
#[derive(Debug, Clone, Copy)]
pub struct Theme {
    /// 主内容与输入区底色。
    pub bg: u32,
    /// 窗口外壳、页脚与导航底色。
    pub shell_bg: u32,
    /// 次级表面与分组标题底色。
    pub alt_bg: u32,
    /// 主文字。
    pub fg: u32,
    /// 路径与元数据文字。
    pub path_fg: u32,
    /// 目录标题与主要动作的强调色。
    pub accent: u32,
    /// 主色悬停态。
    pub accent_hover: u32,
    /// 主色上的纯白文字 (#FFFFFF)
    pub accent_fg: u32,
    /// 选中行底色。
    pub sel_bg: u32,
    /// 鼠标悬停行底色。
    pub hover_bg: u32,
    /// 细分隔线与卡片描边。
    pub border: u32,
    /// 输入框、浮窗与按钮边框。
    pub border_strong: u32,
    /// 警告文字与浅底
    pub warn: u32,
    pub warn_bg: u32,
    /// 错误文字与浅底
    pub err: u32,
    pub err_bg: u32,
    /// 搜索命中高亮底色。
    pub mark: u32,
    /// 滚动条滑块。
    pub thumb: u32,
    /// 正常或就绪状态。
    pub ok: u32,
}

const LIGHT: Theme = Theme {
    bg: rgb(0xFF, 0xFD, 0xF7),
    shell_bg: rgb(0xF7, 0xF1, 0xE6),
    alt_bg: rgb(0xF1, 0xE8, 0xD9),
    fg: rgb(0x35, 0x2B, 0x24),
    path_fg: rgb(0x6B, 0x5A, 0x49),
    accent: rgb(0x89, 0x59, 0x2C),
    accent_hover: rgb(0x71, 0x46, 0x24),
    accent_fg: rgb(0xFF, 0xFF, 0xFF),
    sel_bg: rgb(0xF3, 0xE6, 0xD0),
    hover_bg: rgb(0xF8, 0xF2, 0xE8),
    border: rgb(0xDF, 0xD2, 0xBF),
    border_strong: rgb(0xC7, 0xB6, 0x9F),
    warn: rgb(0x92, 0x40, 0x0E),
    warn_bg: rgb(0xFE, 0xF3, 0xC7),
    err: rgb(0xDC, 0x26, 0x26),
    err_bg: rgb(0xFE, 0xF2, 0xF2),
    mark: rgb(0xF7, 0xDC, 0x9D),
    thumb: rgb(0xB1, 0x9F, 0x88),
    ok: rgb(0x29, 0x68, 0x4D),
};

const MAX_CACHED_BRUSHES: usize = 64;

thread_local! {
    static BRUSHES: RefCell<Vec<(u32, isize)>> = const { RefCell::new(Vec::new()) };
}

pub fn current() -> Theme {
    LIGHT
}

/// 取（缓存的）实心画刷。超出上限时淘汰最旧条目并释放 GDI 句柄。
pub fn solid_brush(color: u32) -> HBRUSH {
    BRUSHES.with(|c| {
        let mut m = c.borrow_mut();
        if let Some((_, h)) = m.iter().find(|(c, _)| *c == color) {
            return HBRUSH(*h as *mut c_void);
        }
        if m.len() >= MAX_CACHED_BRUSHES {
            let (_, old) = m.remove(0);
            unsafe {
                let _ = DeleteObject(HGDIOBJ(old as *mut c_void));
            }
        }
        let h = unsafe { CreateSolidBrush(COLORREF(color)) };
        m.push((color, h.0 as isize));
        h
    })
}

/// 把无边框窗口设为系统抗锯齿圆角与细边框。
/// Windows 11 下由 DWM 原生接管圆角与柔和阴影，返回 `true`；更早系统返回 `false`。
pub fn round_corners(hwnd: HWND) -> bool {
    const DWMWCP_ROUND: i32 = 2;
    let t = current();
    unsafe {
        let ok = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &DWMWCP_ROUND as *const _ as *const c_void,
            4,
        )
        .is_ok();
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            &t.border_strong as *const _ as *const c_void,
            4,
        );
        ok
    }
}

/// 应用标准标题栏窗口外观（供设置窗口使用）：浅色标题栏，与壳体色一致。
pub fn apply_window(hwnd: HWND) {
    let t = current();
    unsafe {
        let dark: i32 = 0;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark as *const _ as *const c_void,
            4,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_CAPTION_COLOR,
            &t.shell_bg as *const _ as *const c_void,
            4,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_TEXT_COLOR,
            &t.fg as *const _ as *const c_void,
            4,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            &t.border_strong as *const _ as *const c_void,
            4,
        );
    }
}
