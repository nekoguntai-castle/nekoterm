# Crash report after a panic, close-button crash on Linux, PAX length check

- Session: Windows
- Branch: `fix/scrub2-crash-reports`
- State: in review
- Started: 2026-12-18
- Replaces: new
- Follows: none
- PR: (not opened yet)

Stream 1 of scrub 2 (A3-1, A6-1, A3-2), one commit each, plus a review-round commit.

- A3-1 (decision D9): release stays `panic = "abort"`. `crash_report::install` (first thing in `run`; only in a build that aborts on panic, so a caught panic in a test or development build never offers a crash that did not happen) sets a panic hook that writes `crash-report.txt` into the data folder, to a temporary name and renamed. A second panicking thread waits up to 2 s for the first one's file before the process aborts. The file holds the time, version, OS, thread, the place in the code, and a short message: a literal message is kept (redacted, at most 300 characters); a message built from values keeps only its start up to the first ": " (colon and space), at most 80 characters, redacted before it is cut. No backtrace (the release build has no symbols). This computer's names are removed from every line.
- Offer: the next start shows one toast "NekoTerm closed unexpectedly last time." with a Report button (matched on the toast id) that opens Report a problem. The toast's x only hides it for this start. The dialog has a Last crash section (check box) and a Delete crash report button; once the dialog has shown the report it is renamed `crash-report.seen.txt`, so it is not offered at start-up again but stays in the dialog until deleted. The offer claim is given back when the window goes away first.
- `catch_unwind` guards in `queue.rs`, `transfer.rs` and `serial/ports.rs` stay (tests need them), with comments that release aborts.
- A6-1: the X11 close button called our `on_window_should_close` handler while gpui held its client state borrowed, and our `cx.defer` work (quit, dialogs) ran at the end of that same update, still inside the borrow ("RefCell already borrowed", abort). The handlers of the main, rail and view windows use `window_hub::after_platform_callback` (main-thread executor, a later turn). The rail window's handler was missed in the first round and is fixed; a source guard test (`close_callback_guard`) fails if any close callback in the app or UI crate uses `.defer(`. Two close clicks in one turn no longer stack two questions (`Root::close_question`, `question_already_open`). The cause is gpui's (it keeps the borrow across the callback); no gpui change.
- A3-2: `parse_pax_records` uses checked arithmetic for a record's end.

Not covered: the toast and dialog on screen; the close button with a real window manager; a real panic in a release build on Windows (the hook is unit tested through its pure parts; on Linux one real panic wrote a correct file in the first round).

## Follow-ups

- gpui 0.2.2 holds the X11 client state borrowed across `should_close` and `close`; other callbacks that reach the platform from there would hit the same panic. Upstream fix would be to drop the borrow before calling them.
- The crash file has no backtrace; if release builds ever keep symbols, a redacted short one could be added.
