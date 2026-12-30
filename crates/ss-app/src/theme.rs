//! FlClash 风格（prism_ui）浅色单色高对比色板、GDI 画刷缓存与 DWM 窗口外观。
//!
//! 层次纯粹通过三级灰白明度建立（画布 #EFEFF2 → 悬浮白卡 #FFFFFF → 内嵌槽 #F4F4F6），
//! 激活胶囊、开启态开关与主动作统一采用高对比纯黑 #111111。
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

/// 搜索、位置快选和设置窗口共用的 FlClash 单色高对比语义色板。
#[derive(Debug, Clone, Copy)]
pub struct Theme {
    /// 二级悬浮纯白卡片面 (#FFFFFF)。
    pub bg: u32,
    /// 一级窗口浅灰画布底色 (#EFEFF2)。
    pub shell_bg: u32,
    /// 分段胶囊轨道底 / 侧边栏徽章底 (#E5E5EB)。
    pub track_bg: u32,
    /// 三级卡片内嵌圆角块 / 胶囊槽 (#F4F4F6)。
    pub alt_bg: u32,
    /// 主文字 (#18181B)。
    pub fg: u32,
    /// 次级路径与说明文字 (#71717A)。
    pub path_fg: u32,
    /// 弱辅助计数、省略号与禁用文字 (#A1A1AA)。
    pub muted_fg: u32,
    /// 高对比纯黑激活胶囊、开启态开关与主动作 (#111111)。
    pub accent: u32,
    /// 主色悬停态 (#27272A)。
    pub accent_hover: u32,
    /// 纯黑胶囊上的纯白文字 (#FFFFFF)。
    pub accent_fg: u32,
    /// 纯黑胶囊上的次级文字/数字 (#D4D4D8)。
    pub accent_muted: u32,
    /// 列表选中行高对比灰底 (#ECECF2)。
    pub sel_bg: u32,
    /// 鼠标悬停内嵌块底色 (#EAEAEF)。
    pub hover_bg: u32,
    /// 关闭态开关轨道柔和灰 (#D4D4DC)。
    pub switch_off: u32,
    /// 极弱分隔或轨道辅色 (#E4E4EA)。
    pub border: u32,
    /// DWM 窗口外边缘细线 (#D4D4DC)。
    pub border_strong: u32,
    /// 警告文字与浅底。
    pub warn: u32,
    pub warn_bg: u32,
    /// 错误文字与浅底。
    pub err: u32,
    pub err_bg: u32,
    /// 搜索命中柠檬黄圆角高亮底色 (#FEF08A)。
    pub mark: u32,
    /// 细胶囊滚动条滑块 (#C8C8D2)。
    pub thumb: u32,
    /// 正常或就绪状态深绿文字 (#15803D)。
    pub ok: u32,
    /// 正常或就绪状态浅绿胶囊底 (#DCFCE7)。
    pub ok_bg: u32,
    /// 状态绿圆点 (#16A34A)。
    pub ok_dot: u32,
}

const LIGHT: Theme = Theme {
    bg: rgb(0xFF, 0xFF, 0xFF),
    shell_bg: rgb(0xEF, 0xEF, 0xF2),
    track_bg: rgb(0xE5, 0xE5, 0xEB),
    alt_bg: rgb(0xF4, 0xF4, 0xF6),
    fg: rgb(0x18, 0x18, 0x1B),
    path_fg: rgb(0x71, 0x71, 0x7A),
    muted_fg: rgb(0xA1, 0xA1, 0xAA),
    accent: rgb(0x11, 0x11, 0x11),
    accent_hover: rgb(0x27, 0x27, 0x2A),
    accent_fg: rgb(0xFF, 0xFF, 0xFF),
    accent_muted: rgb(0xD4, 0xD4, 0xD8),
    sel_bg: rgb(0xEC, 0xEC, 0xF2),
    hover_bg: rgb(0xEA, 0xEA, 0xEF),
    switch_off: rgb(0xD4, 0xD4, 0xDC),
    border: rgb(0xE4, 0xE4, 0xEA),
    border_strong: rgb(0xD4, 0xD4, 0xDC),
    warn: rgb(0x92, 0x40, 0x0E),
    warn_bg: rgb(0xFE, 0xF3, 0xC7),
    err: rgb(0x99, 0x1B, 0x1B),
    err_bg: rgb(0xFE, 0xE2, 0xE2),
    mark: rgb(0xFE, 0xF0, 0x8A),
    thumb: rgb(0xC8, 0xC8, 0xD2),
    ok: rgb(0x15, 0x80, 0x3D),
    ok_bg: rgb(0xDC, 0xFC, 0xE7),
    ok_dot: rgb(0x16, 0xA3, 0x4A),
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

/// 按界面风格换算等效渲染 DPI：
/// - 紧凑模式保持系统原始 DPI（100% 对应 96）；
/// - 常规模式按 29/24（116/96，约 +20.8%）等比放大，在各标准系统缩放档位下均无取整误差。
pub fn scaled_dpi(raw_dpi: i32, density: ss_config::UiDensity) -> i32 {
    let base = raw_dpi.max(96);
    match density {
        ss_config::UiDensity::Compact => base,
        ss_config::UiDensity::Regular => (base * 29 + 12) / 24,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ss_config::UiDensity;

    #[test]
    fn scaled_dpi_matches_exact_windows_steps() {
        for raw in [96, 120, 144, 168, 192] {
            assert_eq!(scaled_dpi(raw, UiDensity::Compact), raw);
        }
        assert_eq!(scaled_dpi(96, UiDensity::Regular), 116);
        assert_eq!(scaled_dpi(120, UiDensity::Regular), 145);
        assert_eq!(scaled_dpi(144, UiDensity::Regular), 174);
        assert_eq!(scaled_dpi(168, UiDensity::Regular), 203);
        assert_eq!(scaled_dpi(192, UiDensity::Regular), 232);
        assert_eq!(scaled_dpi(72, UiDensity::Compact), 96);
        assert_eq!(scaled_dpi(72, UiDensity::Regular), 116);
    }
}
