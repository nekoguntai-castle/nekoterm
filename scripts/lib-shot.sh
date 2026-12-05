# Shared screenshot helpers for end-to-end scripts (source it, do not run it).
# Expects ROOT, OUT, and W (X11 window id) to be set before shot / shot_png are called.
#
#   shot_png <name>   Always capture $OUT/<name>.xwd and encode $OUT/<name>.png immediately.
#                     Use for any screenshot whose pixels the script inspects.
#   shot <name>       Visual-review screenshot. When NEKOTERM_E2E_DEFER_PNG=1 (CI default via
#                     scripts/ci/e2e-run.sh), save only $OUT/<name>.xwd; e2e-run.sh converts
#                     all deferred .xwd files to .png in one batch on failure, and deletes
#                     them on pass. Locally (NEKOTERM_E2E_DEFER_PNG unset/0), calls shot_png.
shot_png() {
  xwd -id "$W" -out "$OUT/$1.xwd" 2>/dev/null \
    && python3 "$ROOT/scripts/xwd2png.py" "$OUT/$1.xwd" "$OUT/$1.png" \
    && rm -f "$OUT/$1.xwd"
}

shot() {
  if [ "${NEKOTERM_E2E_DEFER_PNG:-0}" = 1 ]; then
    xwd -id "$W" -out "$OUT/$1.xwd" 2>/dev/null
  else
    shot_png "$1"
  fi
}
