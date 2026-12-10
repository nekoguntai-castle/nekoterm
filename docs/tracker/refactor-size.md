# Codebase size reduction (no behaviour change)

- Session: Windows
- Branch: `refactor/size-ui2`
- State: in review
- Started: 2026-12-10
- Replaces: new
- Follows: none

Identical rendering and behaviour, fewer lines. Net lines removed so far:

- scripts: -828 (PR 310)
- library crates: -528 (PR 312)
- tests: -1647 (PR 316)
- app UI layout helpers and `Btn` builder: -1112 (PR 317)
- this PR: about -755 of code (settings rows about -465, `Msg` table -217, dialog root and footer -73)

What this PR changes:

- `settings_ui.rs`: `bool_row` / `flag_row` (check box rows), `choice_segs` / `extra_choice_segs`
  (segmented choices) replace the closures each row spelled out. The key queued and the value
  written are the same as before. Flag check boxes read the current value when clicked, as the
  Window and Shell rows did before; the host discovery rows used the value from the last render
  and now read it at the click too.
- `i18n.rs`: one `messages!` table generates `Msg`, `Msg::ALL`, `en()` and `ja()`.
- `ui::modal`: `dialog_root` and `dialog_footer` next to `modal_frame`; used where the code was
  an exact match.

Study result: the realistic reduction without losing a feature is about 2% of the codebase; 50%
would need removing features.

Verified: test list identical before and after, `cargo fmt --all --check`, clippy with
`-D warnings`, `nekoterm-ui` and `nekoterm --lib` tests. Not covered: code under `cfg(not(windows))`
was not compiled on the Windows ARM64 build machine.

## Follow-ups

- Sync check boxes (disabled while sync is off) and the rows that flush at once (SSH bar, Prod
  Shield) still spell out their closures.
