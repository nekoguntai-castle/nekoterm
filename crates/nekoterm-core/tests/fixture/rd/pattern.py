#!/usr/bin/env python3
"""Generate deterministic 800x600 reference test pattern and motion frames for VNC tests.

The exact integer formula here is mirrored in crates/nekoterm-core/tests/vnc_real.rs so tests
can compare decoded pixels directly against ground truth:
  - Top-left (0..400, 0..300): 4 solid color quadrants (Tight Fill / ZRLE Solid)
  - Top-right (400..800, 0..300): smooth linear gradient (Tight Gradient / JPEG)
  - Bottom-left (0..400, 300..600): 2-color checkerboard + 6-color stripes (Tight/ZRLE Palette)
  - Bottom-right (400..800, 300..600): smooth multi-frequency triangle waves (Tight JPEG)
"""
from PIL import Image

W, H = 800, 600

PALETTE6 = [
    (220, 40, 40),
    (40, 200, 60),
    (30, 80, 220),
    (240, 220, 40),
    (200, 40, 200),
    (40, 210, 210),
]


def tri(v: int) -> int:
    m = v % 512
    return m if m < 256 else 511 - m


def pixel_rgb(x: int, y: int, phase: int = 0) -> tuple[int, int, int]:
    if x < 400 and y < 300:
        if phase == 0:
            if x < 200 and y < 150:
                return (220, 40, 40)
            if x >= 200 and y < 150:
                return (40, 200, 60)
            if x < 200:
                return (30, 80, 220)
            return (240, 220, 40)
        return PALETTE6[(phase + (1 if x >= 200 else 0) + (2 if y >= 150 else 0)) % 6]

    if x >= 400 and y < 300:
        lx = (x - 400 + phase * 37) % 400
        ly = y
        r = (lx * 255) // 399
        g = (ly * 255) // 299
        b = ((lx + ly) * 255) // 698
        return (r, g, b)

    if x < 400:
        if y < 450:
            if (((x + phase * 3) // 4) + (y // 4)) % 2 == 0:
                return (16, 16, 16)
            return (240, 240, 240)
        idx = ((x // 8) + (y // 8) + phase) % 6
        return PALETTE6[idx]

    lx = x - 400 + phase * 19
    ly = y - 300 + phase * 13
    r = tri(lx * 2 + ly + (lx * ly) // 128)
    g = tri(lx + ly * 3 + (lx * lx) // 256)
    b = tri(lx * 3 + ly * 2 + (ly * ly) // 192)
    return (r, g, b)


def build_image(path: str, phase: int) -> None:
    buf = bytearray(W * H * 3)
    off = 0
    for y in range(H):
        for x in range(W):
            r, g, b = pixel_rgb(x, y, phase)
            buf[off] = r
            buf[off + 1] = g
            buf[off + 2] = b
            off += 3
    img = Image.frombytes("RGB", (W, H), bytes(buf))
    img.save(path, format="PNG")


def main() -> None:
    build_image("/opt/rd/pattern.png", 0)
    for phase in range(1, 5):
        build_image(f"/opt/rd/motion-{phase}.png", phase)


if __name__ == "__main__":
    main()
