#!/usr/bin/env python3
"""Generate the 秒启工具箱 lightning case from geometry at all Windows icon sizes.

Run from the repository root with python scripts/make-icon.py.
"""

from __future__ import annotations

import math
import sys
from pathlib import Path

from PIL import Image, ImageDraw

ROOT = Path(__file__).resolve().parent.parent
RESOURCES = ROOT / "resources"
SUPERSAMPLE = 4
BASE = 256
ACCENT = (74, 52, 237)  # #4a34ed
ACCENT_2 = (0, 181, 240)  # #00b5f0


def gradient(size: int) -> Image.Image:
    image = Image.new("RGB", (size, size), ACCENT)
    draw = ImageDraw.Draw(image)
    for offset in range(2 * size):
        factor = math.pow(offset / (2 * size - 1), 1.3)
        r = round(ACCENT[0] + (ACCENT_2[0] - ACCENT[0]) * factor)
        g = round(ACCENT[1] + (ACCENT_2[1] - ACCENT[1]) * factor)
        b = round(ACCENT[2] + (ACCENT_2[2] - ACCENT[2]) * factor)
        draw.line([(offset, 0), (0, offset)], fill=(r, g, b), width=2)
    return image


def rounded_mask(size: int) -> Image.Image:
    mask = Image.new("L", (size, size), 0)
    draw = ImageDraw.Draw(mask)
    draw.rounded_rectangle((0, 0, size - 1, size - 1), radius=round(size * 0.22), fill=255)
    return mask


def glyph(size: int) -> Image.Image:
    """White case with a hollow handle and a lightning-shaped cutout."""
    layer = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    draw = ImageDraw.Draw(layer)
    scale = size / BASE
    white = (255, 255, 255, 255)
    clear = (0, 0, 0, 0)

    def box(rect: tuple[int, int, int, int], radius: int, *, hollow: bool = False) -> None:
        x, y, right, bottom = rect
        draw.rounded_rectangle(
            (x * scale, y * scale, right * scale - 1, bottom * scale - 1),
            radius=radius * scale,
            fill=clear if hollow else white,
        )

    box((75, 44, 181, 119), 27)
    box((94, 63, 162, 108), 8, hollow=True)
    box((43, 102, 213, 211), 20)
    box((34, 88, 222, 127), 20)
    box((34, 108, 222, 127), 4)

    # 负形直接透出底色。圆角保留尖端的方向感，避免小图标尖角断裂。
    corners = [(147, 103), (134, 141), (162, 141), (109, 197), (121, 158), (94, 158)]
    points = [(x * scale, y * scale) for x, y in corners]
    draw.polygon(points, fill=clear)
    draw.line([*points, points[0]], fill=clear, width=round(4 * scale), joint="curve")
    for x, y in points:
        r = 2 * scale
        draw.ellipse((x - r, y - r, x + r, y + r), fill=clear)
    return layer


def render(size: int) -> Image.Image:
    work = BASE * SUPERSAMPLE
    image = Image.new("RGBA", (work, work), (0, 0, 0, 0))
    image.paste(gradient(work), (0, 0), rounded_mask(work))
    image.alpha_composite(glyph(work))
    return image.resize((size, size), Image.Resampling.LANCZOS)


def wizard_art(icon: Image.Image) -> None:
    """Inno Setup 6 uses opaque bitmaps for the header and side panel."""
    for name, width, height, edge in [
        ("wizard-small.bmp", 116, 116, 96),
        ("wizard-side.bmp", 328, 628, 216),
    ]:
        panel = Image.new("RGB", (width, height), "white")
        if height > width:
            draw = ImageDraw.Draw(panel)
            for y in range(height):
                t = y / (height - 1)
                draw.line((0, y, width, y), fill=(235 - round(18 * t), 234 + round(9 * t), 255))
        logo = icon.resize((edge, edge), Image.Resampling.LANCZOS)
        panel.paste(logo, ((width - edge) // 2, (height - edge) // 2), logo)
        panel.save(ROOT / "installer" / name)


def main() -> int:
    RESOURCES.mkdir(exist_ok=True)
    sizes = [256, 128, 96, 64, 48, 40, 32, 24, 20, 16]
    icon = render(BASE)
    wizard_art(icon)
    png_path = RESOURCES / "app-icon.png"
    icon.save(png_path)
    ico_path = RESOURCES / "app.ico"
    # 小尺寸采用面积采样，避免 Lanczos 在透明圆角外产生一圈微弱的非零 alpha。
    frames = [icon.resize((n, n), Image.Resampling.BOX) for n in sizes[1:]]
    icon.save(ico_path, format="ICO", sizes=[(n, n) for n in sizes], append_images=frames)
    print(f"wrote {png_path} ({png_path.stat().st_size} bytes)")
    print(f"wrote {ico_path} ({ico_path.stat().st_size} bytes, sizes {sizes})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
