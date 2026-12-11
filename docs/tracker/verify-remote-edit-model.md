# Formal verification phase 2: remote edit upload-on-save

- Session: Windows
- Branch: `verify/remote-edit-model`
- State: in review
- Started: 2026-12-10
- Replaces: new
- Follows: `verify-pool-tla-pilot.md`

TLA+ model `specs/RemoteEdit.tla` (safety, liveness and three expected-failure configs on pull
requests, a bigger model nightly) and a randomized model test of the pure functions in
`files/edit.rs` (`files/edit/tests/model.rs`). Test-only; no product change. The test copies some
glue from `files/mod.rs` rather than calling it (listed in `specs/README.md`).

## Follow-ups

- A conflict question closed by a reconnect is never asked again: the file stays "waiting for you"
  and later saves are not uploaded until Stop editing (nothing is lost). Fix, with a gpui test.
- A lasting read error (full disk, sharing violation) is retried every poll with no reason shown.
- An upload that fails after the rename landed leaves the baseline old, so the next save reports a
  false "changed on the server".
- A saved edit shows the previous failure reason until the next poll.
- Plausible, unconfirmed: a "Stop editing" question left open across a reconnect matches files by
  name and can discard a newer edit; an owner.lock whose `try_lock` failed lets another process
  sweep a live folder.
- Moving the glue in `files/mod.rs` into plain `EditManager` functions would let the model test call
  it instead of copying it.
