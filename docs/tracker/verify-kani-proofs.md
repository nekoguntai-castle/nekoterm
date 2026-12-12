# Kani proof harnesses for small pure functions (formal verification plan, phase 3, target 9)

- Session: Windows
- Branch: `verify/kani-proofs`
- State: in review
- Started: 2026-12-12
- Replaces: new
- Follows: none
- PR: none yet

Harnesses and bounds: `specs/README.md`, "Kani". CI job `kani` in `.forgejo/workflows/formal.yml`
(nightly and manual dispatch only), running `scripts/ci/kani.sh` (one harness at a time, 600 s limit).

## Measured CI time per harness (Forgejo runner, Kani 0.68.0, warm toolchain)

Wall clock per `cargo kani --harness`, including the incremental build:

| Harness | Time |
| --- | --- |
| `utf8::proofs::incomplete_tail_len_is_bounded_and_a_real_prefix` | 14 s |
| `inband::crc::proofs::crc16_table_equals_bitwise` | 10 s |
| `inband::crc::proofs::crc32_remainder_equals_bitwise` | 4 s |
| `log::proofs::format_timestamp_parts_fields_in_range` | 4 s |
| `log::proofs::format_timestamp_stack_total_and_digits` | 6 s |
| `tmux_cc::layout::proofs::split_ratios_of_zero_extents_are_equal_shares` | 52 s |
| `tmux_cc::layout::proofs::leaf_has_no_ratios` | 4 s |
| `tmux_cc::layout::proofs::parse_hex_u16_4_matches_hex_digits` | 4 s |
| `redact::proofs::is_port_means_one_to_five_digits` | 30 s |

No harness found a bug. Dropped after timing out at 600 s or running out of memory: CRC-32 chunk
step vs bitwise (4 bytes), `split_host_port` (3 to 7 bytes), `split_ratios` with non-zero extents.

## Follow-ups

- Prove the CRC-32 chunk step another way (for example split the lookups into a pure per-table lemma).
- Prove `pty/coalesce.rs` `Out::flush` itself (needs a clock seam and a `Vec`-backed buffer).
- Rewrite `split_host_port` over bytes so Kani can take it (str search is the cost).
