# Helpers for the bookmark editor's SSH form (source it; needs XI, WX, WY, OUT and shot).
#
# Rows of the form move when a row is added or fonts differ (the Profile row under Group added one), so the
# Password field is found in a screenshot: its section heading "Saved passwords" is blue text, wider than
# the other headings, and the field is 32 px below the heading's middle. Falls back to the old fixed row.
editor_password_y() {
  shot editor-probe
  python3 -W ignore - "$OUT/editor-probe.png" <<'PY' 2>/dev/null
import sys
from PIL import Image
im = Image.open(sys.argv[1]).convert("RGB")
rows = []
for y in range(80, 545):
    xs = [x for x in range(175, 290)
          if (lambda p: p[2] > 150 and p[2] - p[0] > 90 and p[2] - p[1] > 30)(im.getpixel((x, y)))]
    rows.append((y, len(xs), (max(xs) - min(xs)) if xs else 0))
runs, cur = [], []
for y, n, w in rows:
    if n >= 8:
        cur.append((y, w))
    elif cur:
        runs.append(cur); cur = []
if cur: runs.append(cur)
# the "Saved passwords" heading spans about 100 px; "Authentication", "Jump hosts" and the others are narrower
wide = [r for r in runs if max(w for _, w in r) >= 95]
if wide:
    r = wide[0]
    print((r[0][0] + r[-1][0]) // 2 + 32)
PY
}
# Click into the Password field (scrolled into view) and type the argument.
editor_type_password() {
  local y n; y=$(editor_password_y)
  # The form grows (a hint line, a row) and the caller's scroll may stop short: the field is then at
  # the bottom edge of the scroll area, where a click hits the dialog's border and misses it. Scroll on
  # (the pointer is over the form) until the field is well inside the area (it ends at about y 530).
  for n in 1 2 3 4; do
    { [ -z "$y" ] || [ "$y" -gt 500 ]; } || break
    $XI wheel down 3; sleep 0.5; y=$(editor_password_y)
  done
  if [ -n "$y" ]; then echo "info: password field at $y (probe)"; else y=427; echo "info: password field at $y (fixed)"; fi
  $XI click $((WX+595)) $((WY+y)); sleep 0.3; $XI type "$1"; sleep 0.3
}
