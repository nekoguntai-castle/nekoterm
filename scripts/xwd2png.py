#!/usr/bin/env python3
"""Convert an `xwd` dump (ZPixmap, 24/32 bpp) to PNG using Pillow. Usage: xwd2png.py in.xwd out.png"""
import struct
import sys

from PIL import Image


def main(src, dst):
    data = open(src, "rb").read()
    (header_size, version, fmt, depth, width, height, xoff, byte_order, bitmap_unit, bitmap_bit_order,
     bitmap_pad, bpp, bytes_per_line, visual_class, rmask, gmask, bmask, bits_rgb, cmap_entries,
     ncolors, win_w, win_h, win_x, win_y, border) = struct.unpack(">25I", data[:100])
    if bpp not in (24, 32) or fmt != 2:
        sys.exit(f"unsupported xwd format: bpp={bpp} format={fmt}")
    pix = data[header_size + ncolors * 12:]
    mode_order = "little" if byte_order == 0 else "big"
    img = Image.new("RGB", (width, height))
    out = bytearray(width * height * 3)
    bpx = bpp // 8
    shifts = [(m & -m).bit_length() - 1 for m in (rmask, gmask, bmask)]
    for y in range(height):
        row = pix[y * bytes_per_line:(y + 1) * bytes_per_line]
        for x in range(width):
            v = int.from_bytes(row[x * bpx:(x + 1) * bpx], mode_order)
            o = (y * width + x) * 3
            out[o] = (v & rmask) >> shifts[0]
            out[o + 1] = (v & gmask) >> shifts[1]
            out[o + 2] = (v & bmask) >> shifts[2]
    img.frombytes(bytes(out))
    img.save(dst)


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    main(sys.argv[1], sys.argv[2])
