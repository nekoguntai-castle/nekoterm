# Fix release-candidate update check `TooLarge` on release list

- Session: Windows
- Branch: `fix/update-release-list-size`
- State: in review
- Started: 2026-12-22
- Replaces: new
- Follows: none
- PR: none yet

Separate the release-list size bound (`MAX_API_LIST_BYTES`, 4 MiB) from the single-release bound
(`MAX_API_BYTES`, 1 MiB) and reduce `RELEASES_PER_PAGE` from 30 to 10 so the release-candidate
channel lookup does not hit `UpdateError::TooLarge` on GitHub's release list response (recent
releases carry ~56–60 assets each, ~90–103 KiB JSON per release). Updated
`tests/update_support/mod.rs`, `tests/update_flow.rs`, `scripts/update_server.py`,
`scripts/e2e-update.sh`, `crates/nekoterm-core/README.md`, and `docs/features/updates.md`.

Verified locally on Windows ARM64:
- `cargo fmt --all --check`
- `cargo clippy -p nekoterm-core --no-default-features -- -D warnings`
- `cargo clippy -p nekoterm-core --all-targets -- -D warnings`
- `cargo clippy -p nekoterm-core --all-features --all-targets -- -D warnings`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo test -p nekoterm-core --features update-test-hooks --test update_flow` (48 passed)
- `cargo test -p nekoterm-core --lib --features update` update module tests (45 passed)
- `cargo test -p nekoterm --lib -- update::` (99 passed)

Independent read-only review found no High/Medium issues and three Low findings (all addressed):
strengthened `update_flow.rs` to test undeclared/streamed >1 MiB list acceptance with distinct
entries (winning release last), exact `MAX_API_LIST_BYTES` / `+ 1` boundaries, and a 1–4 MiB
`Content-Length` check on Stable; added a coupling comment on `RELEASES_PER_PAGE`; tightened the
`per_page=10` window description in `docs/features/updates.md`.

Not covered locally: Linux `scripts/e2e-update.sh` (runs in CI) and sandbox-restricted Windows
registry/junction tests.

## Follow-ups

- none yet
