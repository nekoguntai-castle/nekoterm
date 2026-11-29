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
# Click into the Password field (scrolled into view) and type the argument. The form's length changes
# (the Environment label row came after this was written), so the form is scrolled until the heading
# is found with the field fully on screen (at most 8 more wheel steps), not by a fixed number of steps.
editor_type_password() {
  local y="" i
  for i in 0 1 2 3 4 5 6 7 8; do
    y=$(editor_password_y)
    # the field must lie above the footer (the form's visible area ends near y=532)
    [ -n "$y" ] && [ "$y" -le 515 ] && break
    y=""
    $XI move $((WX+500)) $((WY+300)); $XI wheel down 3; sleep 0.5
  done
  if [ -n "$y" ]; then echo "info: password field at $y (probe)"; else y=427; echo "info: password field at $y (fixed)"; fi
  $XI click $((WX+595)) $((WY+y)); sleep 0.3; $XI type "$1"; sleep 0.3
}

# Tab from the Title field to Host: the four kind segments, the colour swatches and field, the
# Environment label segments (None, Production, Staging, Development: a fresh data directory has no
# custom labels; each one more is one more stop) and the rows between. Needs the script's tab().
EDITOR_TABS_TO_HOST=25
editor_tab_to_host() { tab "$EDITOR_TABS_TO_HOST"; }
