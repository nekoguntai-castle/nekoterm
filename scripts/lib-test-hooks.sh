# Sourced by the end-to-end scripts after BIN is set. The overrides they rely on (NEKOTERM_NO_SHELL_HINT,
# NEKOTERM_NO_WELCOME, NEKOTERM_FILES_RATE_LIMIT, NEKOTERM_OFFER_SECONDS, NEKOTERM_AUTOLOCK_SECONDS) exist only in a build with the cargo feature
# test-hooks; a normal build ignores them and the run would fail in odd ways, so refuse it up front.
# (scripts/e2e-update.sh runs the update-test-hooks build, whose --version also says "test hooks".)
if [ ! -f "$BIN" ] || [ ! -x "$BIN" ]; then
  echo "FAIL: $BIN is missing or not executable (build it: cargo build --release -p nekoterm --features test-hooks)" >&2
  exit 1
fi
case "$("$BIN" --version 2>&1)" in
  *"test hooks"*) ;;
  *) echo "FAIL: $BIN was built without the cargo feature test-hooks (cargo build --release -p nekoterm --features test-hooks)" >&2; exit 1 ;;
esac
export NEKOTERM_NO_WELCOME="${NEKOTERM_NO_WELCOME:-1}"
