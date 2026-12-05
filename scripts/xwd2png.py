#!/usr/bin/env python3
"""Convert `xwd` dumps (ZPixmap, 24/32 bpp) to PNG using Pillow.

Usage:
  xwd2png.py in.xwd out.png
  xwd2png.py --batch <dir>
"""
import os
import struct
import sys

from PIL import Image

RAW_MODES = {"RGB", "BGR", "RGBX", "BGRX", "XRGB", "XBGR"}


def raw_mode_for(bpp, byte_order, rmask, gmask, bmask):
    if bpp not in (24, 32) or byte_order not in (0, 1):
        return None
    bpx = bpp // 8
    chars = ["X"] * bpx
    seen = set()
    for ch, mask in (("R", rmask), ("G", gmask), ("B", bmask)):
        matched = None
        for k in range(bpx):
            if mask == (0xFF << (8 * k)):
                matched = k
                break
        if matched is None or matched in seen:
            return None
        seen.add(matched)
        idx = matched if byte_order == 0 else (bpx - 1 - matched)
        chars[idx] = ch
    mode = "".join(chars)
    return mode if mode in RAW_MODES else None


def decode_xwd(data):
    if len(data) < 100:
        sys.exit(f"truncated xwd header: {len(data)} bytes")
    (header_size, version, fmt, depth, width, height, xoff, byte_order, bitmap_unit, bitmap_bit_order,
     bitmap_pad, bpp, bytes_per_line, visual_class, rmask, gmask, bmask, bits_rgb, cmap_entries,
     ncolors, win_w, win_h, win_x, win_y, border) = struct.unpack(">25I", data[:100])
    if bpp not in (24, 32) or fmt != 2:
        sys.exit(f"unsupported xwd format: bpp={bpp} format={fmt}")
    if width == 0 or height == 0:
        sys.exit(f"invalid xwd dimensions: {width}x{height}")
    pix_off = header_size + ncolors * 12
    if header_size < 100 or pix_off > len(data):
        sys.exit(f"truncated xwd data: len={len(data)} header={header_size} ncolors={ncolors}")
    pix = data[pix_off:]
    bpx = bpp // 8
    if bytes_per_line < width * bpx or len(pix) < height * bytes_per_line:
        sys.exit(
            f"truncated xwd pixels: got {len(pix)} bytes, need {height * bytes_per_line} "
            f"(width={width} height={height} bpl={bytes_per_line})"
        )

    raw_mode = raw_mode_for(bpp, byte_order, rmask, gmask, bmask)
    if raw_mode is not None:
        return Image.frombytes("RGB", (width, height), pix, "raw", raw_mode, bytes_per_line, 1)

    mode_order = "little" if byte_order == 0 else "big"
    out = bytearray(width * height * 3)
    shifts = [((m & -m).bit_length() - 1) if m else 0 for m in (rmask, gmask, bmask)]
    for y in range(height):
        row = pix[y * bytes_per_line:(y + 1) * bytes_per_line]
        for x in range(width):
            v = int.from_bytes(row[x * bpx:(x + 1) * bpx], mode_order)
            o = (y * width + x) * 3
            out[o] = (v & rmask) >> shifts[0]
            out[o + 1] = (v & gmask) >> shifts[1]
            out[o + 2] = (v & bmask) >> shifts[2]
    return Image.frombytes("RGB", (width, height), bytes(out))


def convert_file(src, dst):
    with open(src, "rb") as f:
        data = f.read()
    img = decode_xwd(data)
    img.save(dst, compress_level=1)


def main(src, dst):
    convert_file(src, dst)


def batch_convert(directory):
    if not os.path.isdir(directory):
        sys.exit(f"not a directory: {directory}")
    converted = 0
    failed = 0
    for dirpath, dirnames, filenames in os.walk(directory):
        dirnames.sort()
        filenames.sort()
        for name in filenames:
            if not name.endswith(".xwd"):
                continue
            src = os.path.join(dirpath, name)
            if os.path.islink(src):
                continue
            dst = src[:-4] + ".png"
            try:
                convert_file(src, dst)
                os.remove(src)
                converted += 1
            except (SystemExit, Exception) as exc:
                failed += 1
                print(f"xwd2png: failed to convert {src}: {exc}", file=sys.stderr)
    return converted, failed


if __name__ == "__main__":
    if len(sys.argv) == 3 and sys.argv[1] == "--batch":
        _, failed = batch_convert(sys.argv[2])
        if failed:
            sys.exit(1)
    elif len(sys.argv) == 3:
        main(sys.argv[1], sys.argv[2])
    else:
        sys.exit(__doc__)
