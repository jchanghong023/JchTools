#!/usr/bin/env python3
"""由同一组几何图形生成秒启工具箱的窗口、托盘和安装器品牌资源.

在仓库根目录运行 python scripts/make-icon.py 重新生成资产与摘要清单。
加 --check 则仅重新渲染并比较像素，不写入任何文件。
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import sys
from io import BytesIO
from pathlib import Path
from typing import TYPE_CHECKING, cast

from PIL import Image, ImageDraw
from PIL.IcoImagePlugin import IcoImageFile

if TYPE_CHECKING:
    from collections.abc import Iterator
    from typing import Protocol

    class _PixelBytes(Protocol):
        def tobytes(self) -> bytes: ...

    class _IcoFrames(Protocol):
        def sizes(self) -> set[tuple[int, int]]: ...
        def getimage(self, size: tuple[int, int], /) -> Image.Image: ...

    class _IcoWithFrames(Protocol):
        ico: _IcoFrames


ROOT = Path(__file__).resolve().parent.parent
RESOURCES = ROOT / "resources"
MANIFEST = RESOURCES / "brand-assets.json"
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
    """带镂空把手和闪电的白色工具箱."""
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


def wizard_art(icon: Image.Image) -> Iterator[tuple[str, bytes]]:
    """Inno Setup 6 的向导页眉和侧栏使用不透明位图."""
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
        with BytesIO() as output:
            panel.save(output, format="BMP")
            yield f"installer/{name}", output.getvalue()


def render_assets() -> Iterator[tuple[str, bytes]]:
    icon = render(BASE)
    with BytesIO() as output:
        icon.save(output, format="PNG")
        yield "resources/app-icon.png", output.getvalue()
    sizes = [BASE, 128, 96, 64, 48, 40, 32, 24, 20, 16]
    # 小尺寸采用面积采样，避免 Lanczos 在透明圆角外产生一圈微弱的非零 alpha。
    frames = [icon.resize((n, n), Image.Resampling.BOX) for n in sizes[1:]]
    with BytesIO() as output:
        icon.save(output, format="ICO", sizes=[(n, n) for n in sizes], append_images=frames)
        yield "resources/app.ico", output.getvalue()
    yield from wizard_art(icon)


def same_pixels(expected: Image.Image, existing: Image.Image) -> bool:
    return (
        expected.size == existing.size
        and expected.mode == existing.mode
        and cast("_PixelBytes", expected).tobytes() == cast("_PixelBytes", existing).tobytes()
    )


def matches_render(expected: bytes, existing: bytes, /) -> bool:
    if expected == existing:
        return True
    # 像素相同就保留原件，不因 Pillow 或压缩器的编码差异改写资产。
    try:
        with Image.open(BytesIO(expected)) as reference, Image.open(BytesIO(existing)) as current:
            if reference.format != current.format:
                return False
            if isinstance(reference, IcoImageFile):
                if not isinstance(current, IcoImageFile):
                    return False
                reference_frames = cast("_IcoWithFrames", cast("object", reference)).ico
                current_frames = cast("_IcoWithFrames", cast("object", current)).ico
                sizes = reference_frames.sizes()
                return current_frames.sizes() == sizes and all(
                    same_pixels(reference_frames.getimage(size), current_frames.getimage(size)) for size in sizes
                )
            return same_pixels(reference, current)
    except OSError:
        return False


def read_existing(path: Path) -> bytes | None:
    try:
        return path.read_bytes()
    except FileNotFoundError:
        return None


class Arguments(argparse.Namespace):
    check: bool = False


def main() -> int:
    parser = argparse.ArgumentParser(description="生成秒启工具箱的统一品牌资源")
    _ = parser.add_argument("--check", action="store_true", help="逐像素核对当前资产，不写入文件")
    check = parser.parse_args(namespace=Arguments()).check
    if not check:
        RESOURCES.mkdir(exist_ok=True)

    digests: dict[str, str] = {}
    matches = True
    for rel, generated in render_assets():
        path = ROOT / rel
        existing = read_existing(path)
        if existing is not None and matches_render(generated, existing):
            data = existing
        elif check:
            print(f"品牌资源缺失或与重新渲染的像素不一致：{rel}", file=sys.stderr)
            matches = False
            continue
        else:
            data = generated
            _ = path.write_bytes(data)
            print(f"已生成 {rel}（{len(data)} 字节）")
        if not check:
            digests[rel] = hashlib.sha256(data).hexdigest()

    if check:
        return 0 if matches else 1

    # 统一源码换行；二进制摘要精确绑定实际保留或写入的字节。
    source = Path(__file__).resolve()
    normalized_source = source.read_bytes().replace(b"\r\n", b"\n")
    digests[source.relative_to(ROOT).as_posix()] = hashlib.sha256(normalized_source).hexdigest()
    manifest = (json.dumps(digests, indent=2, sort_keys=True) + "\n").encode("utf-8")
    if read_existing(MANIFEST) != manifest:
        _ = MANIFEST.write_bytes(manifest)
        print("已写入 resources/brand-assets.json")
    return 0


if __name__ == "__main__":
    sys.exit(main())
