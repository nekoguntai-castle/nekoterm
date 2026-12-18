# Crash report after a panic, close-button crash on Linux, PAX length check

- Session: Windows
- Branch: `fix/scrub2-crash-reports`
- State: in review
- Started: 2026-12-18
- Replaces: new
- Follows: none
- PR: (not opened yet)

Stream 1 of scrub 2 (A3-1, A6-1, A3-2), one commit each.

- A3-1 (decision D9): release stays `panic = "abort"`. `crash_report::install` (first thing in `run`) sets a panic hook that writes `crash-report.txt` into the data folder (time, version, OS, thread, message cut to 300 characters, location, backtrace; every line through the problem report's redactor). The next start shows one toast "NekoTerm closed unexpectedly last time." with a Report button, which opens Report a problem; that dialog has a Last crash section (check box) and a Delete crash report button; closing the toast deletes the file. The `catch_unwind` guards in `queue.rs`, `transfer.rs` and `serial/ports.rs` stay (tests need them) with comments that release aborts.
- A6-1: the X11 close button called our `on_window_should_close` handler while gpui held its client state borrowed, and our `cx.defer` work (quit, dialogs) ran at the end of that same update, still inside the borrow, so something asked the platform again ("RefCell already borrowed", abort). The handlers of the main, rail and view windows now use `window_hub::after_platform_callback` (main-thread executor, a later turn). The cause is gpui's (it keeps the borrow across the callback); no gpui change is made.
- A3-2: `parse_pax_records` uses checked arithmetic for a record's end.

Not covered: the toast and dialog on screen; the close button with a real window manager; a real panic in a release build on Windows (the hook is unit tested through its pure parts only).

## Follow-ups

- gpui 0.2.2 holds the X11 client state borrowed across `should_close` and `close`; other callbacks that reach the platform from there would hit the same panic. Upstream fix would be to drop the borrow before calling them.
- Opening the report from the toast does not delete the file; it is offered again at the next start until it is deleted.
