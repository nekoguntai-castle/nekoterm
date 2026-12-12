#!/usr/bin/env bash
# Run every Kani harness one at a time (specs/README.md, "Kani"): a per-harness time limit and a
# per-harness wall-clock time in the log, and one stuck harness does not hide the others.
# Needs cargo-kani on PATH. KANI_HARNESS_TIMEOUT is in seconds (default 600).
set -uo pipefail
cd "$(dirname "$0")/../.."
limit=${KANI_HARNESS_TIMEOUT:-600}
failed=0
run() {
  local pkg=$1 feat=$2 harness=$3 start end rc
  start=$(date +%s)
  timeout "$limit" cargo kani -p "$pkg" ${feat:+--features "$feat"} --harness "$harness" 2>&1 | tail -n 25
  rc=${PIPESTATUS[0]}
  end=$(date +%s)
  if [ "$rc" -eq 0 ]; then
    echo "KANI-RESULT ok $pkg $harness $((end - start))s"
  else
    echo "KANI-RESULT FAIL(rc=$rc) $pkg $harness $((end - start))s"
    failed=1
  fi
}
run nekoterm-core "" utf8::proofs::incomplete_tail_len_is_bounded_and_a_real_prefix
run nekoterm-core inband inband::crc::proofs::crc16_table_equals_bitwise
run nekoterm-core inband inband::crc::proofs::crc32_remainder_equals_bitwise
run nekoterm-core "" log::proofs::format_timestamp_parts_fields_in_range
run nekoterm-core "" log::proofs::format_timestamp_stack_total_and_digits
run nekoterm-core "" tmux_cc::layout::proofs::split_ratios_of_zero_extents_are_equal_shares
run nekoterm-core "" tmux_cc::layout::proofs::leaf_has_no_ratios
run nekoterm-core "" tmux_cc::layout::proofs::parse_hex_u16_4_matches_hex_digits
run nekoterm-report "" redact::proofs::is_port_means_one_to_five_digits
exit "$failed"
