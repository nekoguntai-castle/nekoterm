# Formal verification phase 3: sync (store apply, overlapping runs, stamps)

- Session: Windows
- Branch: `verify/sync-model`
- State: in progress
- Started: 2026-12-12
- Replaces: new
- Follows: `verify-secrets-lease-model.md`
- PR: none yet

TLA+ model `specs/Sync.tla` (TLC: safety and liveness on pull requests, a bigger model nightly) and
a randomized model test of the real `prepare_sync` / `apply_sync`
(`crates/nekoterm-store/src/sync/tests/model.rs`). No product code changed. Details and the list
of what is left out: `specs/README.md`, "Sync.tla".

## Follow-ups

- Fixed on `fix/sync-password-baseline`: a password differing from the file's was replaced with no
  question when its bookmark was in the diff (a pulled title with a password rotated here). Each
  password slot is now judged against a keyed hash of its value at the last sync with passwords
  (`password_baseline` in `sync-state.json`), in the diff or not (`Strict` in the spec). Tests
  `a_pulled_title_does_not_replace_a_password_rotated_here` and
  `model_of_passwords_never_drops_one_silently` are no longer ignored.
- Fixed on the same branch: a device that never synced passwords had `baseline_revision == remote
  revision`, so its first include sync pushed its own password over the file's with no question.
  With no recorded value for a slot, a differing password is now a question
  (`a_first_include_sync_does_not_overwrite_the_files_password`).
- Follow-up (password fix): the password hashes use a subkey of the store's binding key (kept in
  the vault or keychain, never in `sync-state.json`). Not done: a bookmark deleted on one side
  while its password changed on the other is still decided by the delete (the model has no
  delete-versus-password case); a whole-bookmark conflict (both sides changed the bookmark)
  answers every password slot with the bookmark's answer, with no per-slot question. Not done
  either: the mirror of the destination question (this side pushes a new destination while the
  other side rotated the password of the old one) is decided by the push, and the old password
  in the file is replaced (a plan warning says so only for a slot the file holds for another
  destination).
- Plausible: the recorded stamp is read after the apply (`start_apply`, `run_auto_sync_worker`), so
  another device's write in between is recorded as synced and the poll never pulls it. Fix: take
  the stamp from the apply (the file it wrote or validated).
- Plausible, benign: an older run can record an older stamp after a newer one (one redundant poll).

## State

TLC in CI (workflow_dispatch on this branch): `Sync.cfg` pass (9.6M states, 39-44 s), `SyncSecretsStrict.cfg` pass (1.0M, 5 s), `SyncLiveFixed.cfg` pass (1 s), `SyncBig.cfg` pass (98M states, 465 s; nightly), and the three known failures found as expected (`SyncStampOrder`, `SyncSecrets`, `SyncLive`, 1-3 s each). Mutation check: dropping the stamp check in Apply makes `RevisionsGrow` fail. Model test: 24 sequences in about 4 s; the two password findings are fixed on `fix/sync-password-baseline` (no ignored tests left). Remains: open the PR.

## Review notes (independent read-only review)

- The passing configs (`Sync.cfg`, `SyncSecretsStrict.cfg`, `SyncBig.cfg`) use `StatAfter=FALSE` and `Monotone=TRUE`, the fixed stamp behaviour. Only `SyncStampOrder.cfg` and `SyncLive.cfg` model the stamp behaviour of today's code.
- Simplification: when a pulled bookmark has no password in the file, the model writes the local password into the file. The code writes none and keeps the local password locally. No password is lost either way, so the loss properties are unaffected.
- Not modelled: cross-entity effects in `build_merged_model` (groups, profiles); the model has one entity and one password slot set.
- The Rust model test checks that no password is dropped silently, not that the merged password is the right one.
