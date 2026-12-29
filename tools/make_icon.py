#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""生成 FlClash 单色高对比 GUI 风格的程序图标：crates/ss-app/app.ico 与 assets/app-icon.png。

设计语言对齐 crates/ss-app/src/theme.rs：
- 外底座：曜石黑垂直微渐变（#242429 → #111114）圆角方块，配银灰微高光内环边，
  确保在 Windows 深色任务栏/托盘与浅色白底页面上轮廓同样锐利分明。
- 32 像素及以上（桌面 / 任务栏 / 窗口 / README）：
  冷银灰后层目录叠卡 + 纯白悬浮圆角文件夹卡片 + 曜石黑几何放大镜 + 柠檬黄（#FEF08A）搜索命中光芯。
- 24 像素及以下（16 / 20 / 24 px 系统托盘光学精简版）：
  曜石黑银边底座 + 大号高对比纯白放大镜 + 柠檬黄中心光芯，小尺寸依然锐利不糊。

依赖：Pillow（pip install pillow）。用法：python tools/make_icon.py
"""
import io
import math
import struct
from pathlib import Path

from PIL import Image, ImageDraw

ROOT = Path(__file__).resolve().parent.parent
ICO = ROOT / "crates" / "ss-app" / "app.ico"
PNG = ROOT / "assets" / "app-icon.png"
SIZES = [16, 20, 24, 32, 40, 48, 64, 128, 256]
SMALL_MAX = 24

# 对齐 theme.rs（FlClash 单色高对比色板）
TILE_TOP = (0x24, 0x24, 0x29)
TILE_BOTTOM = (0x11, 0x11, 0x14)
RIM_TOP = (0x54, 0x54, 0x5E)
RIM_BOTTOM = (0x34, 0x34, 0x3C)
BACK_CARD = (0x8E, 0x8E, 0x98, 255)
CARD_WHITE = (0xFF, 0xFF, 0xFF, 255)
CARD_SHADOW = (0x05, 0x05, 0x08, 92)
INK_BLACK = (0x11, 0x11, 0x14, 255)
MARK_YELLOW = (0xFE, 0xF0, 0x8A, 255)
MARK_YELLOW_DEEP = (0xFD, 0xE0, 0x47, 255)
SPECULAR_WHITE = (0xFF, 0xFF, 0xFF, 210)
CAPSULE_MUTED = (0xDC, 0xDC, 0xE4, 255)

RADIUS = 0.235
SS = 8  # 8× 超采样抗锯齿


def lerp_rgb(c0, c1, t):
    return tuple(round(c0[i] + (c1[i] - c0[i]) * t) for i in range(3))


def vertical_gradient(size, top_rgb, bottom_rgb):
    grad = Image.new("RGB", (1, size))
    for y in range(size):
        t = y / max(size - 1, 1)
        grad.putpixel((0, y), lerp_rgb(top_rgb, bottom_rgb, t))
    return grad.resize((size, size)).convert("RGBA")


def draw_tile(big, size):
    """曜石黑渐变圆角底座 + 抗锯齿银灰微高光内描边。"""
    rad = RADIUS * big
    # 外层银灰渐变环边
    rim = vertical_gradient(big, RIM_TOP, RIM_BOTTOM)
    outer_mask = Image.new("L", (big, big), 0)
    ImageDraw.Draw(outer_mask).rounded_rectangle(
        [0, 0, big - 1, big - 1], radius=rad, fill=255
    )
    rim.putalpha(outer_mask)

    # 内层曜石黑主体：小尺寸托盘保留清晰 1.05px 银边防深色任务栏隐身
    border_px = max(round(1.05 * SS), round(0.022 * big)) if size <= SMALL_MAX else round(0.022 * big)
    inner = vertical_gradient(big, TILE_TOP, TILE_BOTTOM)
    inner_mask = Image.new("L", (big, big), 0)
    inner_rad = max(0.0, rad - border_px * 0.85)
    ImageDraw.Draw(inner_mask).rounded_rectangle(
        [border_px, border_px, big - 1 - border_px, big - 1 - border_px],
        radius=inner_rad,
        fill=255,
    )
    inner.putalpha(inner_mask)
    return Image.alpha_composite(rim, inner)


def draw_folder_stack(im, big, size):
    """绘制 FlClash 层叠目录卡：后层银灰叠片 + 前景悬浮纯白文件夹卡。"""
    px = lambda v: v * big  # noqa: E731

    # 1. 后层目录叠片（冷银灰，营造多标签/目录分组层次）
    back_layer = Image.new("RGBA", (big, big), (0, 0, 0, 0))
    bd = ImageDraw.Draw(back_layer)
    bd.rounded_rectangle(
        [px(0.24), px(0.185), px(0.81), px(0.45)],
        radius=px(0.065),
        fill=BACK_CARD,
    )
    im = Image.alpha_composite(im, back_layer)

    # 2. 前景白卡柔和底部微投影
    shadow = Image.new("RGBA", (big, big), (0, 0, 0, 0))
    sd = ImageDraw.Draw(shadow)
    sd.rounded_rectangle(
        [px(0.16), px(0.32), px(0.84), px(0.815)],
        radius=px(0.075),
        fill=CARD_SHADOW,
    )
    im = Image.alpha_composite(im, shadow)

    # 3. 前景悬浮纯白圆角文件夹卡片
    d = ImageDraw.Draw(im)
    tab_r = px(0.055)
    body_r = px(0.075)
    # 左上文件夹耳标（高度略深确保与主体无缝衔接）
    d.rounded_rectangle(
        [px(0.16), px(0.225), px(0.455), px(0.39)],
        radius=tab_r,
        fill=CARD_WHITE,
    )
    # 文件夹主体纯白卡面
    d.rounded_rectangle(
        [px(0.16), px(0.295), px(0.84), px(0.79)],
        radius=body_r,
        fill=CARD_WHITE,
    )
    # 填平耳标与主体左侧交界外折角，保持平滑直边
    d.rectangle([px(0.16), px(0.285), px(0.24), px(0.38)], fill=CARD_WHITE)

    # 48px 及以上在耳标右侧点缀极简浅灰胶囊条（呼应界面分组标签槽），32/40px 保持极简
    if size >= 48:
        d.rounded_rectangle(
            [px(0.22), px(0.355), px(0.37), px(0.395)],
            radius=px(0.02),
            fill=CAPSULE_MUTED,
        )

    return im


def draw_magnifier(im, big, cx, cy, r, stroke, ring_color, lens_fill, add_specular=True):
    """绘制高对比几何放大镜：柠檬黄光芯圆盘 + 粗圆环 + 圆头斜柄。"""
    px = lambda v: v * big  # noqa: E731
    d = ImageDraw.Draw(im)

    # 1. 镜片内部柠檬黄搜索命中光芯（#FEF08A）
    inner_r = max(0.01, r - stroke * 0.45)
    d.ellipse(
        [px(cx - inner_r), px(cy - inner_r), px(cx + inner_r), px(cy + inner_r)],
        fill=lens_fill,
    )
    if add_specular:
        # 右下微暖黄底晕 + 左上微弱白光点，增强镜片通透质感
        sp_cx = cx - inner_r * 0.34
        sp_cy = cy - inner_r * 0.34
        sp_r = inner_r * 0.20
        d.ellipse(
            [px(sp_cx - sp_r), px(sp_cy - sp_r), px(sp_cx + sp_r), px(sp_cy + sp_r)],
            fill=SPECULAR_WHITE,
        )

    # 2. 放大镜外环
    w_px = max(1, round(px(stroke)))
    d.ellipse(
        [px(cx - r), px(cy - r), px(cx + r), px(cy + r)],
        outline=ring_color,
        width=w_px,
    )

    # 3. 45° 圆头手柄（与外环自然衔接）
    a = math.sqrt(0.5)
    x0 = cx + (r - stroke * 0.35) * a
    y0 = cy + (r - stroke * 0.35) * a
    x1 = cx + (r * 1.92) * a
    y1 = cy + (r * 1.92) * a
    handle_w = max(1, round(px(stroke * 1.08)))
    d.line([px(x0), px(y0), px(x1), px(y1)], fill=ring_color, width=handle_w)
    cap_r = handle_w * 0.5
    d.ellipse(
        [px(x1) - cap_r, px(y1) - cap_r, px(x1) + cap_r, px(y1) + cap_r],
        fill=ring_color,
    )
    return im


def render(size):
    big = size * SS
    im = draw_tile(big, size)
    if size <= SMALL_MAX:
        # 16 / 20 / 24 px 托盘专用光学精简版：曜石黑银边底 + 纯白粗放大镜 + 柠檬黄光芯
        im = draw_magnifier(
            im,
            big,
            cx=0.43,
            cy=0.43,
            r=0.22,
            stroke=0.105,
            ring_color=CARD_WHITE,
            lens_fill=MARK_YELLOW,
            add_specular=False,
        )
    else:
        # 32 ～ 256 px 完整版：曜石黑银边底 + 层叠纯白文件夹卡 + 曜石黑放大镜 + 柠檬黄光芯
        im = draw_folder_stack(im, big, size)
        im = draw_magnifier(
            im,
            big,
            cx=0.475,
            cy=0.545,
            r=0.138,
            stroke=0.056,
            ring_color=INK_BLACK,
            lens_fill=MARK_YELLOW if size < 64 else MARK_YELLOW_DEEP,
            add_specular=(size >= 48),
        )
        # 大尺寸镜片叠加柔和中心亮黄层，保留 #FEF08A 标志色调
        if size >= 64:
            d = ImageDraw.Draw(im)
            ir = 0.088
            d.ellipse(
                [(0.475 - ir) * big, (0.545 - ir) * big, (0.475 + ir) * big, (0.545 + ir) * big],
                fill=MARK_YELLOW,
            )
            sp_cx, sp_cy, sp_r = 0.442, 0.512, 0.022
            d.ellipse(
                [(sp_cx - sp_r) * big, (sp_cy - sp_r) * big, (sp_cx + sp_r) * big, (sp_cy + sp_r) * big],
                fill=SPECULAR_WHITE,
            )
    return im.resize((size, size), Image.LANCZOS)


def encode_dib_frame(im):
    """编码为 Windows 标准 32-bit BGRA DIB + AND 掩码帧，确保小中尺寸 100% 兼容所有 Win32 API。"""
    rgba = im.convert("RGBA")
    w, h = rgba.size
    pixels = rgba.load()

    xor_rows = bytearray()
    and_stride = ((w + 31) // 32) * 4
    and_rows = bytearray()

    for y in range(h - 1, -1, -1):
        and_row = bytearray(and_stride)
        for x in range(w):
            r, g, b, a = pixels[x, y]
            xor_rows.extend((b, g, r, a))
            if a == 0:
                and_row[x >> 3] |= 0x80 >> (x & 7)
        and_rows.extend(and_row)

    header = struct.pack(
        "<IiiHHIIiiII",
        40,
        w,
        h * 2,
        1,
        32,
        0,
        len(xor_rows) + len(and_rows),
        0,
        0,
        0,
        0,
    )
    return header + bytes(xor_rows) + bytes(and_rows)


def encode_png_frame(im):
    buf = io.BytesIO()
    im.save(buf, format="PNG", optimize=True)
    return buf.getvalue()


def save_ico(path, frames_by_size):
    """手工封装多帧标准 ICO，确保每档尺寸严格保留独立渲染的光学精简/完整帧。"""
    entries = []
    for size in SIZES:
        im = frames_by_size[size]
        blob = encode_png_frame(im) if size >= 256 else encode_dib_frame(im)
        entries.append((size, blob))

    header = struct.pack("<HHH", 0, 1, len(entries))
    offset = 6 + 16 * len(entries)
    dir_bytes = bytearray()
    data_bytes = bytearray()
    for size, blob in entries:
        dim = 0 if size >= 256 else size
        dir_bytes.extend(struct.pack("<BBBBHHII", dim, dim, 0, 0, 1, 32, len(blob), offset))
        data_bytes.extend(blob)
        offset += len(blob)

    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(header + bytes(dir_bytes) + bytes(data_bytes))


def main():
    frames = {s: render(s) for s in SIZES}
    save_ico(ICO, frames)
    PNG.parent.mkdir(parents=True, exist_ok=True)
    frames[256].save(PNG, format="PNG", optimize=True)
    print(f"wrote {ICO} ({ICO.stat().st_size} bytes, {len(SIZES)} frames) and {PNG}")


if __name__ == "__main__":
    main()
