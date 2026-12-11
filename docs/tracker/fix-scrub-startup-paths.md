# Bug scrub fix 8: startup and Windows paths

- Session: Windows
- Branch: `fix/scrub-startup-paths`
- State: in review
- Started: 2026-12-10
- Replaces: new
- Follows: none
- PR: not opened yet

Fixes from bug scrub 1:

- G-2: a command-line argument that is not valid Unicode is refused with a message and exit
  code 2 (was a panic in `std::env::args()`).
- G-3: the `--dir` check and the restored-folder check no longer call `is_dir` unbounded on the
  UI thread; they are asked on a helper thread and given up on after 400 ms (the same bounded
  helper the Unix spawn path uses, now exported from `nekoterm-core`).
- B-4: `MoveFileExW` / `ReplaceFileW` get extended-length (`\\?\`) paths when the path is long,
  so a download into a path past MAX_PATH can be published.
- B-6: one reserved Windows device-name rule set (`nekoterm_core::ssh::sftp::path::is_windows_reserved_name`),
  used by the download sanitiser and the Files pane. The Files pane now also refuses COM0/LPT0;
  the core rule no longer treats `COM¹x` as reserved.
- E-6: the PATH lookup of the Unix spawn path asks each directory through the bounded helper.

Review round: the Windows spawn path (`pty/windows.rs`) is bounded too (start folder and PATH search); a folder that did not answer is kept in the saved session and `--dir` says it "did not answer in time"; after 16 stuck helpers fixed drives are still asked directly; stuck-path keys ignore case on Windows; `extended_length` handles `//?/` spellings and measures the absolute path.

Verified on Windows ARM64: G-2, B-4, B-6, G-3 and the bounded-lookup logic of E-6 (the lookup
logic is platform independent and tested with an injected slow probe). The Unix `access` call
itself runs only on Linux and macOS.

## Follow-ups

- The 8.3 short-alias and length rules of the download sanitiser are still not applied to
  names typed in the Files pane.
- The other UI-thread `is_dir` probes (`files/mod.rs`, `files/local.rs`, `inband_ui.rs`, `root.rs`) are not bounded yet.
- G-2 under the GUI subsystem shows nothing to a user who started the app from Explorer; a message box would.
- Unix: after 16 stuck helpers every new path is "unknown" (Windows asks fixed drives directly); reading the mount table would tell local paths there.
