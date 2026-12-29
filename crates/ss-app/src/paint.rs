//! 高性能自绘双缓冲 + 32-bit DIBSection 内存像素抗锯齿渲染引擎。
//!
//! 相比逐像素调用 `SetPixelV`，直接写入 32-bit Top-Down DIBSection 内存像素缓冲：
//! - 支持基于真实底色像素的 Alpha 抗锯齿圆角矩形、平滑描边、状态圆点与现代滑动 Toggle 开关；
//! - 高 DPI（150%/200%）下不再触发数千次 GDI 像素调用，滚动与重绘流畅无闪烁；
//! - 零外部依赖、极小 exe 增量，Win10 / Win11 100% 稳定兼容。

use std::cell::Cell;
use std::ffi::c_void;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{COLORREF, RECT, SIZE};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject, DrawTextW,
    FillRect, GdiFlush, GetDC, GetTextExtentPoint32W, ReleaseDC, SelectObject, SetBkMode,
    SetTextColor, ANTIALIASED_QUALITY, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CLEARTYPE_QUALITY,
    CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DIB_RGB_COLORS, DRAW_TEXT_FORMAT, HBITMAP, HDC, HFONT,
    HGDIOBJ, OUT_DEFAULT_PRECIS, SRCCOPY, TRANSPARENT,
};

use crate::theme;

/// 当前活跃 DIBSection 像素缓冲信息（供内层图形原语直接读写像素）。
#[derive(Clone, Copy)]
struct DibCanvas {
    hdc: isize,
    bits: *mut u32,
    w: i32,
    clip: RECT,
}

impl DibCanvas {
    const EMPTY: Self = Self {
        hdc: 0,
        bits: std::ptr::null_mut(),
        w: 0,
        clip: RECT { left: 0, top: 0, right: 0, bottom: 0 },
    };
}

thread_local! {
    /// 复用缓存：(内存 DC, DIB 位图, 像素指针, 宽, 高)。
    static CACHE: Cell<(isize, isize, *mut u32, i32, i32)> =
        const { Cell::new((0, 0, std::ptr::null_mut(), 0, 0)) };
    /// 缓存正被外层 `buffered` 占用（嵌套调用时内层退回临时 DIB）。
    static BUSY: Cell<bool> = const { Cell::new(false) };
    /// 当前正在绘制的活跃 DIB 上下文。
    static ACTIVE: Cell<DibCanvas> = const { Cell::new(DibCanvas::EMPTY) };
}

unsafe fn create_dib(hdc: HDC, w: i32, h: i32) -> Option<(HDC, HBITMAP, *mut u32)> {
    let mem = CreateCompatibleDC(Some(hdc));
    if mem.is_invalid() {
        return None;
    }
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            // 负高度表示 Top-Down 位图，像素第 0 行对应 y = 0，便于直接按 (x, y) 索引。
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut ptr: *mut c_void = std::ptr::null_mut();
    let Ok(bmp) = CreateDIBSection(Some(hdc), &bmi, DIB_RGB_COLORS, &mut ptr, None, 0) else {
        let _ = DeleteDC(mem);
        return None;
    };
    if bmp.is_invalid() || ptr.is_null() {
        if !bmp.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(bmp.0));
        }
        let _ = DeleteDC(mem);
        return None;
    }
    SelectObject(mem, HGDIOBJ(bmp.0));
    Some((mem, bmp, ptr as *mut u32))
}

unsafe fn free_cache() {
    let (dc, bmp, _, _, _) = CACHE.with(|c| c.replace((0, 0, std::ptr::null_mut(), 0, 0)));
    if bmp != 0 {
        let _ = DeleteObject(HGDIOBJ(bmp as *mut _));
    }
    if dc != 0 {
        let _ = DeleteDC(HDC(dc as *mut _));
    }
}

/// 释放缓存的后备位图（窗口隐藏时调用，不让整窗大小的位图常驻）。
pub fn release() {
    if BUSY.with(|b| b.get()) {
        return;
    }
    unsafe { free_cache() }
}

unsafe fn acquire(hdc: HDC, w: i32, h: i32) -> Option<DibCanvas> {
    let (dc, bmp, bits, cw, ch) = CACHE.with(|c| c.get());
    if dc != 0 && bmp != 0 && !bits.is_null() && cw >= w && ch >= h {
        return Some(DibCanvas {
            hdc: dc,
            bits,
            w: cw,
            clip: RECT { left: 0, top: 0, right: w, bottom: h },
        });
    }
    free_cache();
    let (mem, bitmap, ptr) = create_dib(hdc, w, h)?;
    CACHE.with(|c| c.set((mem.0 as isize, bitmap.0 as isize, ptr, w, h)));
    Some(DibCanvas {
        hdc: mem.0 as isize,
        bits: ptr,
        w,
        clip: RECT { left: 0, top: 0, right: w, bottom: h },
    })
}

/// 在 `rc`（控件 DC 坐标）区域内双缓冲绘制。
/// 回调收到内存 DC 与以 `(0, 0)` 为原点的本地 RECT，所有图形原语自动命中内存 DIB 加速。
pub unsafe fn buffered<F: FnOnce(HDC, RECT)>(hdc: HDC, rc: RECT, f: F) {
    let w = rc.right - rc.left;
    let h = rc.bottom - rc.top;
    if w <= 0 || h <= 0 {
        return;
    }
    let local = RECT {
        left: 0,
        top: 0,
        right: w,
        bottom: h,
    };
    if !BUSY.with(|b| b.replace(true)) {
        if let Some(canvas) = acquire(hdc, w, h) {
            let prev = ACTIVE.with(|a| a.replace(canvas));
            let mem = HDC(canvas.hdc as *mut _);
            f(mem, local);
            let _ = GdiFlush();
            let _ = BitBlt(hdc, rc.left, rc.top, w, h, Some(mem), 0, 0, SRCCOPY);
            ACTIVE.with(|a| a.set(prev));
            BUSY.with(|b| b.set(false));
            return;
        }
        BUSY.with(|b| b.set(false));
    }
    // 嵌套调用或缓存创建失败：退回一次性 DIB
    if let Some((mem, bmp, bits)) = create_dib(hdc, w, h) {
        let canvas = DibCanvas {
            hdc: mem.0 as isize,
            bits,
            w,
            clip: local,
        };
        let prev = ACTIVE.with(|a| a.replace(canvas));
        f(mem, local);
        let _ = GdiFlush();
        let _ = BitBlt(hdc, rc.left, rc.top, w, h, Some(mem), 0, 0, SRCCOPY);
        ACTIVE.with(|a| a.set(prev));
        let _ = DeleteObject(HGDIOBJ(bmp.0));
        let _ = DeleteDC(mem);
    }
}

/// 同时裁剪 GDI 文字和直接写 DIB 的形状。保留窗口坐标与位图行距。
pub unsafe fn clipped(hdc: HDC, rect: RECT, draw: impl FnOnce()) {
    use windows::Win32::Graphics::Gdi::{IntersectClipRect, RestoreDC, SaveDC, RGN_ERROR};
    let saved = SaveDC(hdc);
    if saved == 0 {
        return;
    }
    if IntersectClipRect(hdc, rect.left, rect.top, rect.right, rect.bottom) != RGN_ERROR {
        let previous = ACTIVE.with(|a| a.get());
        if previous.hdc == hdc.0 as isize {
            let clip = RECT {
                left: previous.clip.left.max(rect.left),
                top: previous.clip.top.max(rect.top),
                right: previous.clip.right.min(rect.right),
                bottom: previous.clip.bottom.min(rect.bottom),
            };
            ACTIVE.with(|a| a.set(DibCanvas { clip, ..previous }));
        }
        draw();
        ACTIVE.with(|a| a.set(previous));
    }
    let _ = RestoreDC(hdc, saved);
}

/// COLORREF (`0x00BBGGRR`) 转 DIB 32-bit 像素 (`0x00RRGGBB`)。
#[inline]
const fn colorref_to_bgra(c: u32) -> u32 {
    let r = c & 0xFF;
    let g = (c >> 8) & 0xFF;
    let b = (c >> 16) & 0xFF;
    (r << 16) | (g << 8) | b
}

/// 把源颜色 `fg_bgra` 按覆盖率 `alpha`（0.0..=1.0）混合到目标像素 `dst_bgra` 上。
#[inline]
fn blend_bgra(dst_bgra: u32, fg_bgra: u32, alpha: f32) -> u32 {
    if alpha <= 0.001 {
        return dst_bgra;
    }
    if alpha >= 0.999 {
        return fg_bgra;
    }
    let a = (alpha * 255.0 + 0.5) as u32;
    let inv = 255 - a;
    let dr = (dst_bgra >> 16) & 0xFF;
    let dg = (dst_bgra >> 8) & 0xFF;
    let db = dst_bgra & 0xFF;
    let fr = (fg_bgra >> 16) & 0xFF;
    let fg = (fg_bgra >> 8) & 0xFF;
    let fb = fg_bgra & 0xFF;
    let r = (dr * inv + fr * a + 127) / 255;
    let g = (dg * inv + fg * a + 127) / 255;
    let b = (db * inv + fb * a + 127) / 255;
    (r << 16) | (g << 8) | b
}

/// 若当前 `hdc` 正是活跃的 DIB 画布，返回画布句柄并先 `GdiFlush` 保证 GDI 操作已落到像素内存。
#[inline]
unsafe fn active_dib(hdc: HDC) -> Option<DibCanvas> {
    let c = ACTIVE.with(|a| a.get());
    if c.hdc == hdc.0 as isize && !c.bits.is_null() {
        let _ = GdiFlush();
        Some(c)
    } else {
        None
    }
}

/// 直接在 DIB 内存里用实心色填充矩形（裁剪到画布边界）。
#[inline]
unsafe fn dib_fill(c: DibCanvas, left: i32, top: i32, right: i32, bottom: i32, bgra: u32) {
    let x0 = left.max(c.clip.left);
    let y0 = top.max(c.clip.top);
    let x1 = right.min(c.clip.right);
    let y1 = bottom.min(c.clip.bottom);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let stride = c.w as usize;
    for y in y0..y1 {
        let row = c.bits.add(y as usize * stride + x0 as usize);
        let len = (x1 - x0) as usize;
        for i in 0..len {
            *row.add(i) = bgra;
        }
    }
}

#[inline]
unsafe fn dib_blend_pixel(c: DibCanvas, x: i32, y: i32, fg_bgra: u32, alpha: f32) {
    if x < c.clip.left || y < c.clip.top || x >= c.clip.right || y >= c.clip.bottom || alpha <= 0.001 {
        return;
    }
    let slot = c.bits.add(y as usize * c.w as usize + x as usize);
    *slot = blend_bgra(*slot, fg_bgra, alpha);
}

/// 填充实心矩形。
pub unsafe fn fill_rect(hdc: HDC, r: RECT, color: u32) {
    if let Some(c) = active_dib(hdc) {
        dib_fill(c, r.left, r.top, r.right, r.bottom, colorref_to_bgra(color));
    } else {
        FillRect(hdc, &r, theme::solid_brush(color));
    }
}

/// 画抗锯齿圆角矩形（内存 DIB 像素级直写，基于真实底色像素混合，高 DPI 零卡顿）。
/// `_bg` 仅为兼容参数，DIB 模式下直接读取实际背景像素混合。
pub unsafe fn round_rect(hdc: HDC, r: RECT, radius: i32, fill: u32, border: Option<u32>, _bg: u32) {
    let (w, h) = (r.right - r.left, r.bottom - r.top);
    if w <= 0 || h <= 0 {
        return;
    }
    let rad = radius.min(w / 2).min(h / 2).max(0);
    let Some(c) = active_dib(hdc) else {
        FillRect(hdc, &r, theme::solid_brush(fill));
        return;
    };

    let fill_px = colorref_to_bgra(fill);
    let border_px = border.map(colorref_to_bgra);

    if rad == 0 {
        dib_fill(c, r.left, r.top, r.right, r.bottom, fill_px);
        if let Some(bp) = border_px {
            dib_fill(c, r.left, r.top, r.right, r.top + 1, bp);
            dib_fill(c, r.left, r.bottom - 1, r.right, r.bottom, bp);
            dib_fill(c, r.left, r.top, r.left + 1, r.bottom, bp);
            dib_fill(c, r.right - 1, r.top, r.right, r.bottom, bp);
        }
        return;
    }

    // 中间主体实心填充（避开四个 rad×rad 角）
    dib_fill(c, r.left + rad, r.top, r.right - rad, r.bottom, fill_px);
    dib_fill(c, r.left, r.top + rad, r.left + rad, r.bottom - rad, fill_px);
    dib_fill(c, r.right - rad, r.top + rad, r.right, r.bottom - rad, fill_px);

    // 四条直边描边（1px）
    if let Some(bp) = border_px {
        dib_fill(c, r.left + rad, r.top, r.right - rad, r.top + 1, bp);
        dib_fill(c, r.left + rad, r.bottom - 1, r.right - rad, r.bottom, bp);
        dib_fill(c, r.left, r.top + rad, r.left + 1, r.bottom - rad, bp);
        dib_fill(c, r.right - 1, r.top + rad, r.right, r.bottom - rad, bp);
    }

    // 四个圆角抗锯齿混合（利用四象限对称，只算一次距离）
    let rf = rad as f32;
    let edge_px = border_px.unwrap_or(fill_px);
    for dy in 0..rad {
        let fy = rf - dy as f32 - 0.5;
        let fy2 = fy * fy;
        for dx in 0..rad {
            let fx = rf - dx as f32 - 0.5;
            let d = (fx * fx + fy2).sqrt();
            let outer = (rf - d + 0.5).clamp(0.0, 1.0);
            if outer <= 0.001 {
                continue;
            }
            let inner = if border_px.is_some() {
                (rf - 1.0 - d + 0.5).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let coords = [
                (r.left + dx, r.top + dy),
                (r.right - 1 - dx, r.top + dy),
                (r.left + dx, r.bottom - 1 - dy),
                (r.right - 1 - dx, r.bottom - 1 - dy),
            ];
            for (px, py) in coords {
                if px < c.clip.left || py < c.clip.top || px >= c.clip.right || py >= c.clip.bottom {
                    continue;
                }
                let slot = c.bits.add(py as usize * c.w as usize + px as usize);
                let mut color = blend_bgra(*slot, edge_px, outer);
                if border_px.is_some() && inner > 0.001 {
                    color = blend_bgra(color, fill_px, inner);
                }
                *slot = color;
            }
        }
    }
}

/// 画抗锯齿实心圆（用于状态绿/红圆点、Toggle 开关滑块等）。
pub unsafe fn circle(hdc: HDC, cx: f32, cy: f32, radius: f32, fill: u32, border: Option<u32>) {
    if radius <= 0.0 {
        return;
    }
    let Some(c) = active_dib(hdc) else {
        return;
    };
    let fill_px = colorref_to_bgra(fill);
    let border_px = border.map(colorref_to_bgra);
    let edge_px = border_px.unwrap_or(fill_px);
    let x0 = ((cx - radius - 1.0).floor() as i32).max(c.clip.left);
    let y0 = ((cy - radius - 1.0).floor() as i32).max(c.clip.top);
    let x1 = ((cx + radius + 1.0).ceil() as i32).min(c.clip.right - 1);
    let y1 = ((cy + radius + 1.0).ceil() as i32).min(c.clip.bottom - 1);
    for y in y0..=y1 {
        let dy = y as f32 + 0.5 - cy;
        let dy2 = dy * dy;
        for x in x0..=x1 {
            let dx = x as f32 + 0.5 - cx;
            let d = (dx * dx + dy2).sqrt();
            let outer = (radius - d + 0.5).clamp(0.0, 1.0);
            if outer <= 0.001 {
                continue;
            }
            let slot = c.bits.add(y as usize * c.w as usize + x as usize);
            let mut color = blend_bgra(*slot, edge_px, outer);
            if border_px.is_some() {
                let inner = (radius - 1.0 - d + 0.5).clamp(0.0, 1.0);
                if inner > 0.001 {
                    color = blend_bgra(color, fill_px, inner);
                }
            }
            *slot = color;
        }
    }
}

/// 画 FlClash 标志性多瓣平滑花瓣形（Scalloped Flower），用于仪表盘核心重建动作按钮。
#[allow(clippy::too_many_arguments)]
pub unsafe fn scalloped_flower(
    hdc: HDC,
    cx: f32,
    cy: f32,
    outer_r: f32,
    inner_r: f32,
    lobes: u32,
    phase: f32,
    fill: u32,
) {
    if outer_r <= 0.0 || lobes == 0 {
        return;
    }
    let Some(c) = active_dib(hdc) else {
        return;
    };
    let fill_px = colorref_to_bgra(fill);
    let mid_r = 0.5 * (outer_r + inner_r);
    let amp_r = 0.5 * (outer_r - inner_r);
    let lobes_f = lobes as f32;
    let x0 = ((cx - outer_r - 1.5).floor() as i32).max(c.clip.left);
    let y0 = ((cy - outer_r - 1.5).floor() as i32).max(c.clip.top);
    let x1 = ((cx + outer_r + 1.5).ceil() as i32).min(c.clip.right - 1);
    let y1 = ((cy + outer_r + 1.5).ceil() as i32).min(c.clip.bottom - 1);
    for y in y0..=y1 {
        let dy = y as f32 + 0.5 - cy;
        for x in x0..=x1 {
            let dx = x as f32 + 0.5 - cx;
            let d = dx.hypot(dy);
            if d > outer_r + 1.0 {
                continue;
            }
            let r = if d < inner_r - 1.0 {
                outer_r
            } else {
                let theta = dy.atan2(dx);
                mid_r + amp_r * (lobes_f * theta + phase).cos()
            };
            let cov = (r - d + 0.5).clamp(0.0, 1.0);
            if cov > 0.001 {
                dib_blend_pixel(c, x, y, fill_px, cov);
            }
        }
    }
}

/// 画 FlClash 标志性正弦波浪进度条：底槽为全胶囊灰槽，进度区为抗锯齿平滑正弦波纹。
pub unsafe fn wavy_progress(
    hdc: HDC,
    track: RECT,
    permille: u16,
    phase_px: f32,
    track_fill: u32,
    wave_color: u32,
) {
    let w = track.right - track.left;
    let h = track.bottom - track.top;
    if w <= 2 || h <= 2 {
        return;
    }
    round_rect(hdc, track, h / 2, track_fill, None, track_fill);
    let Some(c) = active_dib(hdc) else {
        return;
    };
    let fill_w = (w as i64 * i64::from(permille.clamp(30, 1000)) / 1000) as i32;
    let fill_right = (track.left + fill_w).min(track.right);
    let x0 = track.left.max(c.clip.left);
    let x1 = fill_right.min(c.clip.right);
    let y0 = track.top.max(c.clip.top);
    let y1 = track.bottom.min(c.clip.bottom);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let wave_px = colorref_to_bgra(wave_color);
    let cy = 0.5 * (track.top + track.bottom) as f32;
    let hf = h as f32;
    let amp = (hf * 0.24).max(1.2);
    let lambda = (hf * 2.4).max(14.0);
    let k = std::f32::consts::TAU / lambda;
    let half_th = (hf * 0.14).max(1.0);
    for x in x0..x1 {
        let xf = x as f32 + 0.5;
        let arg = (xf + phase_px) * k;
        let wy = cy + amp * arg.sin();
        let slope = amp * k * arg.cos();
        let norm = (1.0 + slope * slope).sqrt();
        for y in y0..y1 {
            let dist = (y as f32 + 0.5 - wy).abs() / norm;
            let cov = (half_th - dist + 0.5).clamp(0.0, 1.0);
            if cov > 0.001 {
                dib_blend_pixel(c, x, y, wave_px, cov);
            }
        }
    }
}

/// 画现代无描边胶囊滑动开关（FlClash 单色高对比）：开启态纯黑、关闭态柔和浅灰。
pub unsafe fn toggle_switch(hdc: HDC, r: RECT, on: bool, hover: bool, enabled: bool) {
    let t = theme::current();
    let h = (r.bottom - r.top).max(4);
    let rad = h / 2;
    let track_fill = if !enabled {
        t.border
    } else if on {
        if hover {
            t.accent_hover
        } else {
            t.accent
        }
    } else if hover {
        theme::rgb(0xC4, 0xC4, 0xCE)
    } else {
        t.switch_off
    };
    round_rect(hdc, r, rad, track_fill, None, t.bg);

    let pad = (h as f32 * 0.16).max(2.0);
    let knob_r = (h as f32 * 0.5 - pad).max(2.0);
    let cy = r.top as f32 + h as f32 * 0.5;
    let cx = if on {
        r.right as f32 - pad - knob_r
    } else {
        r.left as f32 + pad + knob_r
    };
    // 轻微下偏移投影增强立体感
    if let Some(c) = active_dib(hdc) {
        let shadow_y = cy + 0.8;
        let sx0 = ((cx - knob_r - 1.0).floor() as i32).max(c.clip.left);
        let sy0 = ((shadow_y - knob_r - 1.0).floor() as i32).max(c.clip.top);
        let sx1 = ((cx + knob_r + 1.0).ceil() as i32).min(c.clip.right - 1);
        let sy1 = ((shadow_y + knob_r + 1.0).ceil() as i32).min(c.clip.bottom - 1);
        for y in sy0..=sy1 {
            let dy = y as f32 + 0.5 - shadow_y;
            for x in sx0..=sx1 {
                let dx = x as f32 + 0.5 - cx;
                let d = (dx * dx + dy * dy).sqrt();
                let cov = (knob_r + 0.6 - d).clamp(0.0, 1.0);
                if cov > 0.01 {
                    dib_blend_pixel(c, x, y, 0x000F_172A, cov * 0.14);
                }
            }
        }
    }
    let knob_color = if enabled { t.bg } else { t.shell_bg };
    circle(hdc, cx, cy, knob_r, knob_color, None);
}

/// 画文字。文字为空时什么也不做。
pub unsafe fn text(
    hdc: HDC,
    s: &str,
    rect: &mut RECT,
    color: u32,
    font: HFONT,
    flags: DRAW_TEXT_FORMAT,
) {
    if s.is_empty() {
        return;
    }
    SelectObject(hdc, HGDIOBJ(font.0));
    SetTextColor(hdc, COLORREF(color));
    SetBkMode(hdc, TRANSPARENT);
    let mut buf: Vec<u16> = s.encode_utf16().collect();
    DrawTextW(hdc, &mut buf, rect, flags);
}

/// 在已有 DC 中测量文字像素宽度（绘制热路径零 GetDC/ReleaseDC 开销）。
pub unsafe fn measure_in(hdc: HDC, font: HFONT, s: &str) -> i32 {
    if s.is_empty() {
        return 0;
    }
    let old = SelectObject(hdc, HGDIOBJ(font.0));
    let w: Vec<u16> = s.encode_utf16().collect();
    let mut size = SIZE::default();
    let _ = GetTextExtentPoint32W(hdc, &w, &mut size);
    SelectObject(hdc, old);
    size.cx
}

/// 用指定字体测量文字的像素宽度（无现成 HDC 时使用）。
pub fn measure(font: HFONT, s: &str) -> i32 {
    if s.is_empty() {
        return 0;
    }
    unsafe {
        let hdc = GetDC(None);
        let cx = measure_in(hdc, font, s);
        ReleaseDC(None, hdc);
        cx
    }
}

/// 界面文字字体：使用 Microsoft YaHei UI，确保中文与英文、数字混排基线对齐且清晰锐利。
pub unsafe fn ui_font(px: i32, weight: i32) -> HFONT {
    text_font(px, weight, w!("Microsoft YaHei UI"))
}

/// 现代无衬线标题字体：统一使用 Microsoft YaHei UI，与 FlClash 现代几何风格一致。
pub unsafe fn heading_font(px: i32, weight: i32) -> HFONT {
    text_font(px, weight, w!("Microsoft YaHei UI"))
}

/// 等宽字体（用于快捷键胶囊、代码语法提示与数值对齐）。
pub unsafe fn mono_font(px: i32, weight: i32) -> HFONT {
    text_font(px, weight, w!("Consolas"))
}

unsafe fn text_font(px: i32, weight: i32, face: PCWSTR) -> HFONT {
    CreateFontW(
        -px,
        0,
        0,
        0,
        weight,
        0,
        0,
        0,
        DEFAULT_CHARSET,
        OUT_DEFAULT_PRECIS,
        CLIP_DEFAULT_PRECIS,
        CLEARTYPE_QUALITY,
        0,
        face,
    )
}

/// 图标字体。用灰度抗锯齿，小图标不会出现 ClearType 的彩色毛边。
pub unsafe fn icon_font(px: i32, weight: i32) -> HFONT {
    CreateFontW(
        -px,
        0,
        0,
        0,
        weight,
        0,
        0,
        0,
        DEFAULT_CHARSET,
        OUT_DEFAULT_PRECIS,
        CLIP_DEFAULT_PRECIS,
        ANTIALIASED_QUALITY,
        0,
        w!("Segoe MDL2 Assets"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_popup_rows_leave_header_notice_and_margins_untouched() {
        use windows::Win32::Graphics::Gdi::PatBlt;
        use windows::Win32::Graphics::Gdi::BLACKNESS;
        unsafe {
            let screen = GetDC(None);
            let (dc, bmp, bits) = create_dib(screen, 48, 48).unwrap();
            ReleaseDC(None, screen);
            let full = RECT {
                left: 0,
                top: 0,
                right: 48,
                bottom: 48,
            };
            let list = RECT {
                left: 4,
                top: 16,
                right: 44,
                bottom: 36,
            };
            buffered(dc, full, |mem, rc| {
                fill_rect(mem, rc, 0xFFFFFF);
                clipped(mem, list, || {
                    // GDI 与直接写 DIB 的路径都越过绘制区上下边界。
                    let _ = PatBlt(mem, 0, 0, 48, 48, BLACKNESS);
                    round_rect(mem, rc, 8, 0x0000FF, None, 0);
                });
            });
            let _ = GdiFlush();
            for y in 0..48 {
                for x in 0..48 {
                    let rgb = *bits.add(y * 48 + x) & 0xffffff;
                    let inside = (4..44).contains(&x) && (16..36).contains(&y);
                    assert_eq!(rgb, if inside { 0xff0000 } else { 0xffffff }, "{x},{y}");
                }
            }
            let _ = DeleteDC(dc);
            let _ = DeleteObject(HGDIOBJ(bmp.0));
            release();
        }
    }

    #[test]
    fn scalloped_flower_and_wavy_progress_render_within_clip() {
        unsafe {
            let screen = GetDC(None);
            let (dc, bmp, bits) = create_dib(screen, 80, 64).unwrap();
            ReleaseDC(None, screen);
            let full = RECT { left: 0, top: 0, right: 80, bottom: 64 };
            let clip = RECT { left: 8, top: 8, right: 72, bottom: 56 };
            buffered(dc, full, |mem, rc| {
                fill_rect(mem, rc, 0xFFFFFF);
                clipped(mem, clip, || {
                    scalloped_flower(mem, 24.0, 24.0, 22.0, 18.0, 12, 0.25, theme::rgb(0x11, 0x11, 0x11));
                    wavy_progress(
                        mem,
                        RECT { left: 10, top: 44, right: 70, bottom: 54 },
                        650,
                        3.0,
                        theme::rgb(0xE4, 0xE4, 0xEA),
                        theme::rgb(0x11, 0x11, 0x11),
                    );
                });
            });
            let _ = GdiFlush();
            let mut inside_painted = 0usize;
            for y in 0..64 {
                for x in 0..80 {
                    let rgb = *bits.add(y * 80 + x) & 0xFFFFFF;
                    let inside = (8..72).contains(&x) && (8..56).contains(&y);
                    if !inside {
                        assert_eq!(rgb, 0xFFFFFF, "leaked outside clip at {x},{y}");
                    } else if rgb != 0xFFFFFF {
                        inside_painted += 1;
                    }
                }
            }
            assert!(inside_painted > 200);
            let _ = DeleteDC(dc);
            let _ = DeleteObject(HGDIOBJ(bmp.0));
            release();
        }
    }
}
