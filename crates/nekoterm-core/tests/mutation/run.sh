#!/bin/bash
# Run the SFTP mutation set against the randomised test (and, with UNIT=1, the unit and
# regression tests too). Not part of CI. See README.md.
#
#   tests/mutation/run.sh [NAME ...]            # default: every mutation
#   SEEDS=150 BASE=1 UNIT=1 tests/mutation/run.sh m6_skip_overwrites
#
# For each mutation: apply it, build the test binaries, restore the source (also on error and
# Ctrl-C), then run the binaries. Prints "NAME: failures of seeds" for the randomised test and,
# with UNIT=1, how many of the lib unit tests and regression tests failed.
set -u
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CRATE="$(cd "$HERE/../.." && pwd)"
SEEDS="${SEEDS:-150}"
BASE="${BASE:-1}"
UNIT="${UNIT:-0}"
OUT="${OUT:-$(mktemp -d)}"
export PATH="$HOME/.cargo/bin:$PATH"
cd "$CRATE" || exit 1
trap 'python3 "$HERE/mutate.py" restore >/dev/null 2>&1' EXIT INT TERM
python3 "$HERE/mutate.py" restore >/dev/null 2>&1   # a mutation left over from a killed run
names=("$@")
if [ ${#names[@]} -eq 0 ]; then mapfile -t names < <(python3 "$HERE/mutate.py" list | awk '{print $1}'); fi
bin_of() { # the newest test binary of that name
  ls -t "${CARGO_TARGET_DIR:-$CRATE/../../target}"/release/deps/"$1"-* 2>/dev/null | grep -v '\.d$' | head -1
}
echo "mutation: caught by the randomised test ($SEEDS seeds from $BASE)"
for n in "${names[@]}"; do
  python3 "$HERE/mutate.py" apply "$n" >/dev/null || { echo "$n: cannot apply"; continue; }
  if ! cargo test --release --features ssh --test sftp_random --no-run >"$OUT/$n.build" 2>&1; then
    python3 "$HERE/mutate.py" restore >/dev/null
    echo "$n: does not compile (see $OUT/$n.build)"
    continue
  fi
  cp "$(bin_of sftp_random)" "$OUT/$n.bin"
  if [ "$UNIT" = 1 ]; then
    cargo test --release --features ssh --no-fail-fast --lib sftp:: >"$OUT/$n.unit" 2>&1
    cargo test --release --features ssh --no-fail-fast --test sftp_simple --test sftp_review3 --test sftp_review2 --test sftp_review --test sftp_hostile --test sftp_review5 --test sftp_review5_fixes --test sftp_review6 --test sftp_review7 --test sftp_review8 >"$OUT/$n.reg" 2>&1
  fi
  python3 "$HERE/mutate.py" restore >/dev/null
  NEKOTERM_RANDOM_SEEDS="$SEEDS" NEKOTERM_RANDOM_BASE="$BASE" "$OUT/$n.bin" >"$OUT/$n.log" 2>&1
  f=$(grep -oE '[0-9]+ of [0-9]+ seeds failed' "$OUT/$n.log" | head -1)
  line="$n: ${f:-0 of $SEEDS seeds failed}"
  if [ "$UNIT" = 1 ]; then
    line="$line; unit tests failed: $(grep -cE '^test .* FAILED' "$OUT/$n.unit"), regression tests failed: $(grep -cE '^test .* FAILED' "$OUT/$n.reg")"
  fi
  echo "$line"
  if [ "$UNIT" = 1 ]; then
    cat "$OUT/$n.unit" "$OUT/$n.reg" | grep -E '^test .* FAILED' | sed -E 's/^test (.*) \.\.\. FAILED/    caught by: \1/' | head -4
  fi
  grep -E '^seed [0-9]+: ' "$OUT/$n.log" | grep -v ': ok$' | cut -c1-220 | head -3
done
python3 "$HERE/mutate.py" restore >/dev/null 2>&1
echo "logs in $OUT"
