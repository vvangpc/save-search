//! 界面配色（方案 B：Spotlight / Raycast 极净浅色）+ GDI 画刷缓存 + DWM 窗口圆角外观。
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

/// 方案 B 极净浅色语义色板。
#[derive(Debug, Clone, Copy)]
pub struct Theme {
    /// 主内容卡片 / 输入区纯白底色 (#FFFFFF)
    pub bg: u32,
    /// 窗口外壳 / 底栏 / 顶栏极浅冷灰底 (#F8FAFC)
    pub shell_bg: u32,
    /// 次级表面 / 胶囊底 / 分段轨道 (#F1F5F9)
    pub alt_bg: u32,
    /// 主文字深石板色 (#0F172A)
    pub fg: u32,
    /// 次级文字 / 路径 / 元数据 (#64748B)
    pub path_fg: u32,
    /// 品牌主色：现代靛蓝 (#4F46E5)
    pub accent: u32,
    /// 主色悬停态 (#4338CA)
    pub accent_hover: u32,
    /// 主色上的纯白文字 (#FFFFFF)
    pub accent_fg: u32,
    /// 选中行柔和靛蓝底 (#EEF2FF)
    pub sel_bg: u32,
    /// 鼠标悬停行极浅灰蓝底 (#F4F6FB)
    pub hover_bg: u32,
    /// 细分隔线与卡片描边 (#E2E8F0)
    pub border: u32,
    /// 较强边框（输入框 / 悬浮窗外框 / 按钮边框）(#CBD5E1)
    pub border_strong: u32,
    /// 警告文字与浅底
    pub warn: u32,
    pub warn_bg: u32,
    /// 错误文字与浅底
    pub err: u32,
    pub err_bg: u32,
    /// 搜索命中高亮底色 (#FEF08A)
    pub mark: u32,
    /// 现代细滚动条滑块 (#CBD5E1)
    pub thumb: u32,
    /// 正常/就绪状态翡翠绿 (#059669)
    pub ok: u32,
    /// 快选浮窗右上柔和来源胶囊配色
    pub pill_open_bg: u32,
    pub pill_open_fg: u32,
    pub pill_fav_bg: u32,
    pub pill_fav_fg: u32,
    pub pill_recent_bg: u32,
    pub pill_recent_fg: u32,
    pub pill_dead_bg: u32,
    pub pill_dead_fg: u32,
}

const LIGHT: Theme = Theme {
    bg: rgb(0xFF, 0xFF, 0xFF),
    shell_bg: rgb(0xF8, 0xFA, 0xFC),
    alt_bg: rgb(0xF1, 0xF5, 0xF9),
    fg: rgb(0x0F, 0x17, 0x2A),
    path_fg: rgb(0x64, 0x74, 0x8B),
    accent: rgb(0x4F, 0x46, 0xE5),
    accent_hover: rgb(0x43, 0x38, 0xCA),
    accent_fg: rgb(0xFF, 0xFF, 0xFF),
    sel_bg: rgb(0xEE, 0xF2, 0xFF),
    hover_bg: rgb(0xF4, 0xF6, 0xFB),
    border: rgb(0xE2, 0xE8, 0xF0),
    border_strong: rgb(0xCB, 0xD5, 0xE1),
    warn: rgb(0x92, 0x40, 0x0E),
    warn_bg: rgb(0xFE, 0xF3, 0xC7),
    err: rgb(0xDC, 0x26, 0x26),
    err_bg: rgb(0xFE, 0xF2, 0xF2),
    mark: rgb(0xFE, 0xF0, 0x8A),
    thumb: rgb(0xCB, 0xD5, 0xE1),
    ok: rgb(0x05, 0x96, 0x69),
    pill_open_bg: rgb(0xE0, 0xE7, 0xFF),
    pill_open_fg: rgb(0x37, 0x30, 0xA3),
    pill_fav_bg: rgb(0xFE, 0xF3, 0xC7),
    pill_fav_fg: rgb(0x92, 0x40, 0x0E),
    pill_recent_bg: rgb(0xDC, 0xFC, 0xE7),
    pill_recent_fg: rgb(0x16, 0x65, 0x34),
    pill_dead_bg: rgb(0xE2, 0xE8, 0xF0),
    pill_dead_fg: rgb(0x64, 0x74, 0x8B),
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
