# Bug scrub 1: dependency advisories, `cargo audit` in CI, bug-scrub method doc

- Session: Windows
- Branch: `chore/scrub-deps-audit`
- State: in review
- Started: 2026-12-10
- Replaces: new
- Follows: none
- PR: not opened yet

`Cargo.lock` only: p521 0.14.0 to 0.14.1 (RUSTSEC-2026-0662, also yanked), serde_json 1.0.154 to
1.0.157 (RUSTSEC-2026-0649, -0650, -0659), and the yanked ecdsa 0.17.0 to 0.17.1 and serde,
serde_core, serde_derive 1.0.229 to 1.0.230. No `Cargo.toml` requirement changed. A new `audit` job in
`.forgejo/workflows/ci.yml` runs `cargo audit` on every run and fails on vulnerabilities (not on
unmaintained, unsound or yanked warnings). `docs/bug-scrub.md` describes the rerunnable scrub pass and
is linked from `docs/testing.md`.

Verified with `cargo audit` before and after (counts in the PR description). Not covered: the CI job
itself cannot run locally; its first run on Forgejo is the check.

## Follow-ups

- Unmaintained crates that come in through gpui and the git2 `unsound` notices (reached only through
  gpui test-support dev-dependencies) stay as warnings until gpui moves.
