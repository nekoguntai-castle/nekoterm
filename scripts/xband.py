#!/usr/bin/env python3
"""Colours that form a vertical band at least MIN pixels tall in one pixel column of a PNG.

    xband.py shot.png X [MIN]      (default MIN 18)

Prints one `#rrggbb` per line, sorted. End-to-end tests use it to see that a highlighted row is on
screen: the set of bands before and after a key press must contain the highlight's colour.
"""
import sys

from PIL import Image


def main(path, x, minimum):
    img = Image.open(path).convert("RGB")
    x = max(0, min(x, img.width - 1))
    found = set()
    run_colour, run_len = None, 0
    for y in range(img.height + 1):
        c = img.getpixel((x, y)) if y < img.height else None
        if c == run_colour:
            run_len += 1
            continue
        if run_colour is not None and run_len >= minimum:
            found.add("#%02x%02x%02x" % run_colour)
        run_colour, run_len = c, 1
    for c in sorted(found):
        print(c)


if __name__ == "__main__":
    if len(sys.argv) < 3:
        sys.exit(__doc__)
    main(sys.argv[1], int(sys.argv[2]), int(sys.argv[3]) if len(sys.argv) > 3 else 18)
