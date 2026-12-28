#!/usr/bin/env python3
"""Generate canonical macOS AppIcon.icns matching crates/xp-client-ui/src/icon.rs."""

from __future__ import annotations

import math
from pathlib import Path
import struct
import subprocess
import sys
import tempfile
import zlib

BASE_SIZE = 1024
ICONSET_ENTRIES = (
    ("icon_16x16.png", 16),
    ("icon_16x16@2x.png", 32),
    ("icon_32x32.png", 32),
    ("icon_32x32@2x.png", 64),
    ("icon_128x128.png", 128),
    ("icon_128x128@2x.png", 256),
    ("icon_256x256.png", 256),
    ("icon_256x256@2x.png", 512),
    ("icon_512x512.png", 512),
    ("icon_512x512@2x.png", 1024),
)

# Full-bleed mist-teal gradient palette matching the XP tray badge (#176b75) and mark (#f5fbfb).
BG_BOTTOM_LEFT = (0x0E, 0x4E, 0x57)
BG_TOP_RIGHT = (0x22, 0x85, 0x90)
GLOW_COLOR = (0x34, 0xA2, 0xAA)
MARK_COLOR = (0xF5, 0xFB, 0xFB)

NODE_A = (0.35, 0.65)
NODE_B = (0.65, 0.35)
NODE_RADIUS = 0.098
LINK_HALF_WIDTH = 0.044


def png_chunk(kind: bytes, payload: bytes) -> bytes:
    crc = zlib.crc32(kind + payload) & 0xFFFFFFFF
    return struct.pack(">I", len(payload)) + kind + payload + struct.pack(">I", crc)


def encode_rgba_png(size: int, pixels: bytearray) -> bytes:
    raw = bytearray()
    stride = size * 4
    for y in range(size):
        raw.append(0)
        start = y * stride
        raw.extend(pixels[start : start + stride])
    ihdr = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
    idat = zlib.compress(bytes(raw), level=6)
    return b"\x89PNG\r\n\x1a\n" + png_chunk(b"IHDR", ihdr) + png_chunk(b"IDAT", idat) + png_chunk(
        b"IEND", b""
    )


def clamp01(value: float) -> float:
    if value <= 0.0:
        return 0.0
    if value >= 1.0:
        return 1.0
    return value


def smoothstep(edge0: float, edge1: float, x: float) -> float:
    t = clamp01((x - edge0) / (edge1 - edge0))
    return t * t * (3.0 - 2.0 * t)


def segment_distance(px: float, py: float, ax: float, ay: float, bx: float, by: float) -> float:
    vx = bx - ax
    vy = by - ay
    t = clamp01(((px - ax) * vx + (py - ay) * vy) / (vx * vx + vy * vy))
    dx = px - (ax + t * vx)
    dy = py - (ay + t * vy)
    return math.hypot(dx, dy)


def render_base_icon(size: int) -> bytearray:
    buf = bytearray(size * size * 4)
    ax, ay = NODE_A
    bx, by = NODE_B
    inv = 1.0 / (size - 1)
    aa = 1.6 / size
    idx = 0

    for y in range(size):
        ny = y * inv
        for x in range(size):
            nx = x * inv
            grad = clamp01(0.55 * nx + 0.45 * (1.0 - ny))
            r = BG_BOTTOM_LEFT[0] + (BG_TOP_RIGHT[0] - BG_BOTTOM_LEFT[0]) * grad
            g = BG_BOTTOM_LEFT[1] + (BG_TOP_RIGHT[1] - BG_BOTTOM_LEFT[1]) * grad
            b = BG_BOTTOM_LEFT[2] + (BG_TOP_RIGHT[2] - BG_BOTTOM_LEFT[2]) * grad

            glow_d = math.hypot(nx - bx, ny - by)
            glow = (1.0 - smoothstep(0.05, 0.72, glow_d)) * 0.24
            r += (GLOW_COLOR[0] - r) * glow
            g += (GLOW_COLOR[1] - g) * glow
            b += (GLOW_COLOR[2] - b) * glow

            d_node_a = math.hypot(nx - ax, ny - ay) - NODE_RADIUS
            d_node_b = math.hypot(nx - bx, ny - by) - NODE_RADIUS
            d_link = segment_distance(nx, ny, ax, ay, bx, by) - LINK_HALF_WIDTH
            sdf = min(d_node_a, d_node_b, d_link)
            mark = 1.0 - smoothstep(-aa, aa, sdf)

            buf[idx] = int(round(r + (MARK_COLOR[0] - r) * mark))
            buf[idx + 1] = int(round(g + (MARK_COLOR[1] - g) * mark))
            buf[idx + 2] = int(round(b + (MARK_COLOR[2] - b) * mark))
            buf[idx + 3] = 255
            idx += 4

    return buf


def downsample_half(size: int, pixels: bytearray) -> tuple[int, bytearray]:
    next_size = size // 2
    out = bytearray(next_size * next_size * 4)
    for y in range(next_size):
        sy = y * 2
        row0 = sy * size * 4
        row1 = (sy + 1) * size * 4
        out_row = y * next_size * 4
        for x in range(next_size):
            sx = x * 8
            dst = out_row + x * 4
            for ch in range(4):
                total = (
                    pixels[row0 + sx + ch]
                    + pixels[row0 + sx + 4 + ch]
                    + pixels[row1 + sx + ch]
                    + pixels[row1 + sx + 4 + ch]
                )
                out[dst + ch] = (total + 2) // 4
    return next_size, out


def generate_icns(output_path: Path) -> None:
    levels: dict[int, bytearray] = {BASE_SIZE: render_base_icon(BASE_SIZE)}
    size = BASE_SIZE
    while size > 16:
        next_size, next_buf = downsample_half(size, levels[size])
        levels[next_size] = next_buf
        size = next_size

    encoded: dict[int, bytes] = {
        sz: encode_rgba_png(sz, buf) for sz, buf in levels.items()
    }
    output_path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="xp-iconset-") as tmp:
        iconset_dir = Path(tmp) / "AppIcon.iconset"
        iconset_dir.mkdir(parents=True, exist_ok=True)
        for filename, sz in ICONSET_ENTRIES:
            (iconset_dir / filename).write_bytes(encoded[sz])
        subprocess.run(
            ["/usr/bin/iconutil", "-c", "icns", "-o", str(output_path), str(iconset_dir)],
            check=True,
        )


def main(argv: list[str]) -> int:
    if len(argv) != 2:
        print(f"usage: {argv[0]} <output.icns>", file=sys.stderr)
        return 2
    generate_icns(Path(argv[1]))
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
