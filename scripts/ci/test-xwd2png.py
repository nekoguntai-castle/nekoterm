#!/usr/bin/env python3
"""Unit tests for scripts/xwd2png.py."""
import os
import struct
import sys
import tempfile

from PIL import Image

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
import xwd2png  # noqa: E402


def make_pixels(width, height):
    return [
        ((x * 37 + y * 13) & 0xFF, (x * 53 + y * 29 + 7) & 0xFF, (x * 71 + y * 43 + 19) & 0xFF)
        for y in range(height)
        for x in range(width)
    ]


def make_xwd(width, height, bpp, byte_order, rmask, gmask, bmask, pixels,
             bytes_per_line=None, ncolors=0, header_size=100):
    bpx = bpp // 8
    if bytes_per_line is None:
        bytes_per_line = width * bpx
    endian = "little" if byte_order == 0 else "big"
    rshift = (rmask & -rmask).bit_length() - 1
    gshift = (gmask & -gmask).bit_length() - 1
    bshift = (bmask & -bmask).bit_length() - 1
    unused_mask = ((1 << bpp) - 1) ^ (rmask | gmask | bmask)

    hdr = struct.pack(
        ">25I",
        header_size, 7, 2, bpp, width, height, 0, byte_order,
        32, byte_order, 32, bpp, bytes_per_line, 4,
        rmask, gmask, bmask, 8, 256, ncolors,
        width, height, 0, 0, 0,
    )
    extra_hdr = bytes((i * 11) & 0xFF for i in range(header_size - 100))
    cmap = bytes((i * 23) & 0xFF for i in range(ncolors * 12))

    rows = bytearray()
    for y in range(height):
        row = bytearray()
        for x in range(width):
            r, g, b = pixels[y * width + x]
            v = ((r << rshift) & rmask) | ((g << gshift) & gmask) | ((b << bshift) & bmask)
            # Fill unused bits (e.g. X channel in 32-bpp) with non-zero noise.
            v |= (0xA5A5A5A5 & unused_mask)
            row.extend(v.to_bytes(bpx, endian))
        pad_len = bytes_per_line - width * bpx
        if pad_len > 0:
            row.extend(bytes([0x5A] * pad_len))
        rows.extend(row)

    return hdr + extra_hdr + cmap + bytes(rows)


def ref_decode(data):
    (header_size, _version, fmt, _depth, width, height, _xoff, byte_order,
     _bu, _bbo, _bp, bpp, bytes_per_line, _vc, rmask, gmask, bmask,
     _bits_rgb, _cmap_entries, ncolors, *_rest) = struct.unpack(">25I", data[:100])
    assert fmt == 2 and bpp in (24, 32)
    pix = data[header_size + ncolors * 12:]
    mode_order = "little" if byte_order == 0 else "big"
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
    return bytes(out)


def check_case(name, width, height, bpp, byte_order, rmask, gmask, bmask,
               expected_raw_mode, bytes_per_line=None, ncolors=0, header_size=100):
    pixels = make_pixels(width, height)
    expected_rgb = bytes(c for px in pixels for c in px)
    buf = make_xwd(
        width, height, bpp, byte_order, rmask, gmask, bmask, pixels,
        bytes_per_line=bytes_per_line, ncolors=ncolors, header_size=header_size,
    )
    got_mode = xwd2png.raw_mode_for(bpp, byte_order, rmask, gmask, bmask)
    assert got_mode == expected_raw_mode, f"{name}: expected raw_mode={expected_raw_mode!r}, got {got_mode!r}"

    ref = ref_decode(buf)
    assert ref == expected_rgb, f"{name}: reference decoder mismatch"

    img = xwd2png.decode_xwd(buf)
    assert img.mode == "RGB", f"{name}: expected RGB mode, got {img.mode}"
    assert img.size == (width, height), f"{name}: expected size {(width, height)}, got {img.size}"
    got = img.tobytes()
    assert got == ref, f"{name}: pixel mismatch against reference decoder"
    print(f"ok: {name}")


def expect_exit(name, fn):
    try:
        fn()
    except SystemExit:
        print(f"ok: {name}")
        return
    raise AssertionError(f"{name}: expected SystemExit")


def main():
    # Fast-path layouts.
    check_case("32-bpp LE BGRX (Xvfb)", 13, 9, 32, 0, 0xFF0000, 0x00FF00, 0x0000FF, "BGRX")
    check_case("32-bpp LE RGBX", 11, 7, 32, 0, 0x0000FF, 0x00FF00, 0xFF0000, "RGBX")
    check_case("32-bpp LE XBGR", 10, 7, 32, 0, 0xFF000000, 0x00FF0000, 0x0000FF00, "XBGR")
    check_case("32-bpp BE XRGB", 10, 8, 32, 1, 0xFF0000, 0x00FF00, 0x0000FF, "XRGB")
    check_case("32-bpp BE BGRX", 9, 6, 32, 1, 0x0000FF00, 0x00FF0000, 0xFF000000, "BGRX")
    check_case("24-bpp LE BGR", 15, 5, 24, 0, 0xFF0000, 0x00FF00, 0x0000FF, "BGR")
    check_case("24-bpp BE RGB", 12, 4, 24, 1, 0xFF0000, 0x00FF00, 0x0000FF, "RGB")

    # Padded stride and non-zero colormap/header extensions.
    check_case("24-bpp LE BGR padded bytes_per_line", 7, 5, 24, 0, 0xFF0000, 0x00FF00, 0x0000FF, "BGR",
               bytes_per_line=28)
    check_case("32-bpp LE BGRX padded bytes_per_line + ncolors", 6, 5, 32, 0, 0xFF0000, 0x00FF00, 0x0000FF, "BGRX",
               bytes_per_line=32, ncolors=16, header_size=120)

    # Exotic non-byte-aligned masks and unsupported raw-mode permutations (fallback path).
    check_case("32-bpp LE non-byte-aligned masks (fallback)", 8, 6, 32, 0, 0x0FF00000, 0x000FF000, 0x00000FF0, None)
    check_case("32-bpp LE unsupported XGRB permutation (fallback)", 8, 6, 32, 0, 0x00FF0000, 0x0000FF00, 0xFF000000, None)

    # End-to-end PNG save/reload check.
    pixels = make_pixels(17, 11)
    buf = make_xwd(17, 11, 32, 0, 0xFF0000, 0x00FF00, 0x0000FF, pixels, bytes_per_line=72, ncolors=4)
    with tempfile.TemporaryDirectory() as tmp:
        src = os.path.join(tmp, "in.xwd")
        dst = os.path.join(tmp, "out.png")
        with open(src, "wb") as f:
            f.write(buf)
        xwd2png.main(src, dst)
        with Image.open(dst) as png:
            assert png.mode == "RGB"
            assert png.size == (17, 11)
            assert png.tobytes() == ref_decode(buf)
    print("ok: PNG file roundtrip")

    # Truncation & invalid input guards.
    expect_exit("truncated header", lambda: xwd2png.decode_xwd(b"\x00" * 99))
    expect_exit("truncated pixels", lambda: xwd2png.decode_xwd(buf[:-1]))
    bad_bpp = make_xwd(2, 2, 24, 0, 0xFF0000, 0x00FF00, 0x0000FF, make_pixels(2, 2))
    bad_bpp = bad_bpp[:44] + struct.pack(">I", 16) + bad_bpp[48:]
    expect_exit("unsupported bpp", lambda: xwd2png.decode_xwd(bad_bpp))


if __name__ == "__main__":
    main()
