# Updates

NekoTerm looks for a newer release, tells you, and installs it only when you click. Releases are published at
`https://github.com/nekoguntai-castle/nekoterm`, and every release file is signed with the project's minisign key, which is built
into the app. The full rules (what is checked, the accepted hosts, the exact signature format, what is and is not protected) are in the
"Updates" section of [`crates/nekoterm-core/README.md`](../../crates/nekoterm-core/README.md); the short version:

- **Nothing is installed or run that the built-in key did not sign for exactly this file name and exactly this version.** The signature
  must carry the trusted comment `file:<asset name> version:<version>` (`X.Y.Z`, or `X.Y.Z-rc.N` for a release candidate); an old genuine installer served as a new version, or another
  architecture's file, is refused.
- **Nothing is downloaded until you click Install**, and the check sends only `User-Agent: NekoTerm/<version>`: no id, no data
  directory, no host name.
- The check runs a short time after start and then about once every 24 hours (the time of the last completed check is kept in the
  settings table, so a restart does not check again within a day). On the release-candidate channel (the default of a release-candidate
  build, or chosen in Settings) it runs about every 4 hours (`update::state::interval_for`); the channel decides, not the version of the
  build, so a final build set to Release candidates also checks every 4 hours and a release-candidate build set to Stable once a day. A failed automatic check is silent (it is written to the log and
  tried again in an hour). It never runs in a temporary profile, nor when `NEKOTERM_DATA_DIR` is set (the test and end-to-end hook). The Updates row in Settings says so: when the check is off it names every reason that applies (the setting is off, `NEKOTERM_DATA_DIR` is set, a temporary session) and says that **Check now** still works (`update::status`). A skipped version has its own row, **Skipped version**, with a **Reset** button: reset clears the stored `update.skipped_version`, and the automatic check may announce that version again. A skipped version that is not newer than the running build (an update was installed) is not shown and is cleared at start-up.
- **Settings, Updates and sync, "Check for updates automatically"** (on by default) turns the automatic check off completely: no request is
  made, and the result of an automatic check that was already running is dropped. The palette action **Check for updates** always works
  and always says what it found (up to date, "no release published yet", a new version, or why the check failed). A build whose own
  version is neither `X.Y.Z` nor `X.Y.Z-rc.N` has updating switched off (no check, no offer, one log line). A release-candidate build (`0.1.0-rc.1`) keeps updating on.
- **The update mark**: while a newer version on the chosen channel is known, a small round arrow icon sits in the tab bar left of the settings gear, with the tooltip "NekoTerm X is available". Clicking it opens the same Details dialog; it never opens anything by itself and never takes the keyboard. It is hidden when updating is off, when the offer is not newer than this build, and after **Skip this version** (unless the installer for it is already downloaded). The same mark, with its text, sits on the Settings, Updates and sync, **Updates** row, next to **Check now** (the manual check, as the palette action) and the time of the last completed check. Rules: `update::mark::mark_version`.
- A thin notice under the tab bar says "NekoTerm X.Y.Z is available" with **Details**; its close button means Later. Details opens a
  dialog with the version, the release notes as plain text (control, bidi and invisible characters are written out, never markup, never
  a link) and the buttons Install (only where this build can install), **Later** (the default) and **Skip this version**. A skipped
  version is not announced again by the automatic check; the manual check still shows it, and a newer version is announced again.
- **Install** (an installed Windows build): shows download progress with Cancel (offered only while it can still be honoured; a cancel
  that arrives after the file was verified still wins and deletes it), verifies the file, and then: if the Details dialog is still in
  front and no quit is under way, NekoTerm asks to close (the question about running sessions is **always** asked when a session is live,
  whatever "confirm on close" says: the quit is caused by a download that finished); otherwise nothing quits by itself, the notice says
  "downloaded and ready to install" and you click Install again. Cancel on the question changes nothing. Nothing is shut down before the
  app has re-opened the verified file and checked that an installer may be started. If the installer cannot be started, the pending row
  is removed, the file is dropped, you are told in plain words, and NekoTerm closes after the notice (the transfers were already shut down).
  This part is compiled for Windows ARM64 and x64 but **has not been run on Windows**.
  The installer is started as `NekoTerm-Setup-<v>-<arch>.exe /S /dir=<InstallLocation> /waitpid=<pid> /relaunch` after the quit
  questions (it waits 60 s for the app to exit, upgrades in place and relaunches). The app never sees its exit code (0 installed, 1 failed and rolled back, 2 bad command line, 3 NekoTerm still
  running, 4 timed out waiting; log `%TEMP%\NekoTerm-Setup.log`), so the version is stored first (`update.pending_version`), with the
  path of the executable that started it and when (`PendingRow`: one value, `{"version", "exe", "written"}`); if the next start of
  that same executable runs a lower version, one notice says the update was not installed and where the log is. Another executable
  sharing the data folder (a portable exe beside the installed one) leaves the row alone and says nothing (`Pending::NotMine`). The
  path is the resolved one (Linux's `<path> (deleted)` for a binary replaced while it ran is recorded as `<path>`); on Windows it is
  compared without regard to case, `/` or `\`, the `\\?\` prefix and a trailing separator. A row whose executable could not be told
  (`exe: null`), or a bare version written by an older build, is reported once by whichever executable starts next. A row older than
  30 days (`PENDING_ROW_DAYS`) is cleared without a notice, so one whose executable is gone does not stay. The start removes only
  the row it read: one another executable wrote meanwhile stays. The row is written right before the
  start and removed again if the start fails. A second Install within 70 s of a successful start does not start a second installer (the
  guard starts only after a start that worked). All of this is one state machine (`crates/nekoterm/src/update/state.rs`: Idle, Checking,
  Downloading, ready = Idle with a verified file, Quitting, Started) with unit-tested transitions.
- **macOS (`NekoTerm.app` bundles)** and **Linux (user-writable installs)** also support in-app updates after the download and minisign check:
  - **macOS** (`NekoTerm-<version>-macos-<arch>.dmg`): enabled only when running from a writable `NekoTerm.app/Contents/MacOS/nekoterm` bundle whose parent folder is also writable (e.g. `~/Applications/NekoTerm.app` or a user-writable `/Applications/NekoTerm.app`), and never when running from a mounted `/Volumes/` disk image or Gatekeeper `/AppTranslocation/`. After NekoTerm exits, a detached `/bin/sh` helper (with all paths passed via positional argv, never interpolated) mounts the DMG read-only (`hdiutil attach`), verifies a real `NekoTerm.app` directory and executable, stages with `ditto` on the same filesystem, swaps atomically with rollback on failure, cleans up the DMG, and relaunches via `open -n` (log: `~/Library/Logs/NekoTerm-Update.log`).
  - **Linux** (`NekoTerm-<version>-linux-<arch>.tar.gz`): enabled only when running from a user-writable `nekoterm` binary with `install-manifest.txt` alongside it, outside Flatpak (`/.flatpak-info`) and system/package prefixes (`/usr/`, `/bin/`, `/sbin/`, `/nix/store/`, `/snap/`). Before NekoTerm exits, a bounded pure-Rust `.tar.gz` reader extracts and validates the single `nekoterm-<version>-linux-<arch>/` tree (rejecting symlinks, hardlinks, devices, FIFOs, `..` traversal, missing `install-manifest.txt`, or non-ELF `nekoterm`) into a private sibling `.nekoterm-update-<pid>` directory; after exit, a detached `/bin/sh` helper swaps the binary, manifest, and assets atomically with rollback on failure, removes the verified tarball, and relaunches `nekoterm` (log: `~/.local/state/nekoterm/update.log`).
- **Portable Windows exes, system/distro Linux packages, Flatpak/Nix/Snap, and read-only/translocated macOS bundles** cannot update in place: the notice says a new version exists and gives the fixed releases page address (built into the app, never taken from the server), with a Copy address button. An installed Windows build is: the per-user key `HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\NekoTerm` exists, its `InstallLocation` is an absolute path to the folder of the running exe (canonical paths, case-insensitive), that exe is called `nekoterm.exe` (a portable exe dropped into the install folder stays portable) and `install-manifest.txt` is in that folder; anything else is portable. The rule is one function (`installed_rule`) tested on every OS; the registry value is read at any length (and read again, three tries, if it grows between the size query and the read), and the registry shapes (no terminating NUL, empty, expandable, a number), the held-file sharing (sharing violation, os error 32) and the junction case are tested on Windows. These Windows tests are compiled and linted in CI (the Windows cross build) but run only on a Windows machine; no CI job runs them.
- The `updates` folder (under the data folder) is only ever a real folder the app made: a link or file under that name is removed itself,
  never followed.
- Not protected against: a local attacker running as you, who can replace the installer file while it is still being downloaded (before it is verified) or in the short moment after the app closes its handle on the verified file and before the installer/updater starts (on Windows the handle, opened without write and delete sharing, keeps everyone from changing the file in between), or the app
  itself. Proxies are not supported in this version (the HTTP client reads the usual proxy variables, which is untested).

Test builds: the cargo feature `update-test-hooks` (never enabled by any cargo invocation of the workspace, and never in release
builds; `nekoterm --version` and the log say so when it is on) lets a build talk to a local server on loopback and trust one extra
public key (`NEKOTERM_UPDATE_TEST_BASE`, `NEKOTERM_UPDATE_TEST_KEY`). `scripts/test-update-hooks.sh` runs the tests that need it in their
own target directory; `scripts/ci/check-no-test-hooks.sh` (run by CI) fails if a normal `--workspace --all-targets` build says "test
hooks". On Windows, `scripts/windows/check-exe-version.ps1` (run by `release.ps1`, `package.ps1` and `build-portable.ps1`, so the zip, the exe inside the setup payload and the portable exe all pass it: `package.ps1` and `build-portable.ps1` check the exe they are given and compare its SHA-256 with the copy that ships; `build-setup.ps1`, also when run on its own, extracts `nekoterm.exe` from the payload zip and checks that) refuses an exe whose bytes contain a test-hook variable name (`NEKOTERM_UPDATE_TEST_*`, a static scan that works for any architecture), whose `--version` says "test hooks" or is not `nekoterm <version>`. An exe that cannot be run on the build host (arm64 on x64) fails unless `-AllowUnchecked` is given, and `release.ps1` then reports "version not checked". `scripts/e2e-update.sh` builds such a binary into its own target directory and drives the notice, the dialog, Later, Skip, the
manual check after a skip, a bad signature (plain refusal, no file left), the install question, a failed installer start, a lookup that
answers 404, a symlinked `updates` folder, and the setting that turns the check off (the local server must see no request).

## What the review found, and what is still not covered

An independent review of the first version (and the coordinator's own run against the real GitHub) found, and this round fixed with
regression tests: test hooks reachable from `cargo build --workspace --all-targets` (a self dev-dependency); a symlinked `updates`
folder making the start-up clean-up delete what the link pointed to; nothing re-checking the verified file or the installer start
before the app shut down (and the 70 s guard set before the spawn); a cancel that lost to a finished download; an install-quit that
skipped the session question when "confirm on close" was off, or that fired after the Details dialog was closed; a version that did not
parse falling back to 0.0.0; a 404 from the real GitHub (no release yet) shown as a server error; the Windows handle held with delete
sharing; a redirect chain that could outlive the 30 s lookup; invisible Hangul fillers, soft hyphen and unbounded combining marks in
release notes; tests that proved less than their names (endless body, wrong `Content-Length`, redirect cap, trusted comment before the
installer request, signature size bound, "last check stored", "no raw escape").

Still not covered: **the Windows, macOS, and Linux in-place install paths have not yet run end-to-end against real installed binaries** (pure rules, tar extraction/rejection, and static-script argument construction are unit-tested); **proxies** are not supported or tested; the TLS handshake against the real release server and a download from the real CDN have not been exercised; a **same-user local attacker** (who owns the app, its key and the update folder) is out of scope; the app never sees the installer's exit code (only the next start's version tells); portable Windows exes, system Linux packages, and read-only/DMG/translocated macOS bundles get a notice only.

## Release candidates

A release candidate has the version `X.Y.Z-rc.N` (`N` a positive integer; no other pre-release form is accepted anywhere) and the tag `vX.Y.Z-rc.N`. How they are cut: `docs/windows-arm64.md`, "Release candidates".

- **Ordering**: `0.1.0-rc.1 < 0.1.0-rc.2 < 0.1.0 < 0.1.1`. Every candidate is older than its own final release, and a candidate of the next version (`0.1.1-rc.1`) is newer than `0.1.0`.
- **Channels** decide which releases a check may offer (next section). A candidate is never offered on the **stable** channel: the client asks GitHub for `releases/latest`, which never returns a pre-release (the workflow publishes candidates as pre-releases and not "latest"), so it never even sees one; if a document ever did carry a `-rc.N` tag, or `"prerelease": true`, the stable channel treats it as "no update" (second line of defence, tested).
- **A candidate install is offered the next candidate or the final release**: `0.1.0-rc.1` sees `0.1.0-rc.2`, and `0.1.0-rc.3` sees `0.1.0`, both installed the usual way (signature, trusted comment `file:<name> version:<full version>`).
- A candidate build's own version parses, so its updating stays on (it used to be switched off for any version that was not `X.Y.Z`). The setup exe accepts a candidate payload (`DisplayVersion` in the uninstall entry is the full `0.1.0-rc.1`), and, in interactive mode, asks before replacing a newer version with an older one by the same ordering (final over candidate is an upgrade, candidate over final a downgrade). In silent mode (`/S`, which the in-app update uses) there is no question: the setup proceeds with the downgrade and only writes a warning line to `%TEMP%NekoTerm-Setup.log`. The in-app update only ever installs a version newer than the running one, so this matters for a hand-run `/S` setup of an older file.


## Update channels

The setting **Update channel** (Settings, Updates and sync; machine-local, not exported) has three values:

- **Follow this build** (the default): Release candidates when the running build is itself a candidate (`X.Y.Z-rc.N`), Stable otherwise.
- **Stable**: final releases only. One request, `GET /repos/nekoguntai-castle/nekoterm/releases/latest`. A candidate is never offered. A candidate build that chooses Stable waits for the next final release above its own version (`0.1.0-rc.3` is offered `0.1.0`, never an older one).
- **Release candidates**: newer candidates and final releases. One request, `GET /repos/nekoguntai-castle/nekoterm/releases?per_page=30`, with the same host, TLS, redirect, 1 MB size and 30 s time limits as the stable lookup (a list over the bound is refused). Drafts are skipped, and so is every tag that is not strictly `vX.Y.Z` or `vX.Y.Z-rc.N`; GitHub's `prerelease` flag is not looked at (it is set on every candidate). The highest version greater than the running one is offered, whatever the order of the list. A final build that chooses this channel is offered `0.1.1-rc.1` but never `0.1.0-rc.3` or `0.1.0` again.

Everything after the choice of release is identical on both channels: the installer and signature names come from the tag, the minisign signature is verified, the trusted comment must read `file:<asset> version:<full version>`, and nothing is downloaded before the click. Never a downgrade: `0.1.0-rc.1 < 0.1.0-rc.2 < 0.1.0 < 0.1.1-rc.1 < 0.1.1`, and only a version above the running one is offered.

**Only the 30 newest releases are looked at** (`per_page=30`, GitHub lists newest first by creation date; the choice itself does not depend on the order). A running build older than the 30th newest release on the list would see only those 30; that is enough while candidates and finals are cut at the current pace, and a single entry that does not parse is skipped rather than failing the whole list. If two entries carry the same tag, the one with a usable installer for this system is the one offered.

**Skipping.** There is one skip slot (the version "Skip this version" stored). An automatic check on the release-candidate channel leaves that exact version out of the choice, so a skipped candidate never hides a newer version that is not skipped (for a build on `rc.1` with `rc.2` and `rc.3` out, skipping `rc.3` makes the automatic check offer `rc.2`; a later `rc.4` is offered at once), and a skip made on one channel blocks only that version on the other. A manual check ignores the skip and shows the newest. If every newer version is skipped, the automatic check says nothing.

**Changing the channel** leaves nothing from the old channel behind. A check in flight is dropped and restarted on the new channel (a manual one is restarted as manual, so it still answers); the offer, the notice and a held installer are dropped. A download under way is cancelled, and if it finishes anyway its file is deleted and the offer dropped. While the app is closing for an install the switch is remembered and applied when that ends (the installer failed to start, or the 70 second guard ran out); an installer that has already been started cannot be recalled. In each case a new check follows on the new channel, under the same rules as the daily check (the setting is on, not the temporary profile, not a test run). The test server (`scripts/update_server.py`, and `Fixture::publish_list` in the flow tests) serves the release list as well as `releases/latest`; the flow tests cover an rc build seeing the next rc, a stable build not seeing `0.1.1-rc.1` and one opted in seeing it, a skipped draft, a skipped malformed tag, the highest version winning, a list over the size bound, a 404 on the list, an asset on a foreign host, and a skipped version passed over.

## After an update: What's new and reopened tabs

Two separate things happen after an update. They share nothing but the moment.

### The What's new tab (every update, however it was installed)

The notes are part of the program. `CHANGES.md` at the repository root has one section per version (`## 0.1.0-rc.3`, newest first, plain lines and `- ` bullets); it is compiled in with `include_str!`, and the tab shows the section of the version that is running. The release notes published with a release come from the same section. A test fails if the newest section is older than the version in `Cargo.toml`, so a release cannot go out without notes.

NekoTerm keeps one setting row, `last_run_version` (machine-local, no control in Settings, not exported), and writes the running version into it at every start that changes it. At a start:

- It is **missing and the profile already existed** (settings or bookmarks were there before this start): the update came from a build that did not store it. The tab opens.
- It is **older than the running version** (compared as versions: `rc.2` is older than `rc.3`, and every `rc` is older than the final release): the tab opens.
- It is **missing and the profile is new** (a fresh install): nothing opens. A welcome tab is a separate feature.
- It is the same, or newer (a downgrade): nothing opens.
- A stored value that does not parse counts as missing. A development build whose version does not parse never opens the tab. A temporary profile and a store that did not open neither read nor write it.

The tab opens in front of the restored tabs, once. Close it with Ctrl+Shift+W.

**A store that opens late.** The decision (and the Welcome tab's, and the update-restart tabs) belongs to the first start-up window, and it waits for the store: a window that opened while the store could not be opened yet (busy, being retried) makes it when the store opens, once (`StartWork` in `root.rs`). The window that does it is the oldest open window still waiting for it (`window_hub::gets_start_work`), whichever window hears first that the store opened. Such a window already has its default tab, where the user may be typing: the What's new or Welcome tab and the update-restart tabs are then added behind it (`Placement::NewTabBehind`), and the tab in front and the keyboard stay where they are. The opt-in restore of the last session is not added to that window.

### Reopened tabs (only after an update installed from inside the app)

When an update is installed from inside the app (Install, then Install and close), the next start also brings the tabs back (setting **After an update, reopen my tabs**, Settings, Updates and sync, on by default). One tab per session, in order:

- a saved connection (SSH, telnet or serial bookmark) and a quick connect become a **Reconnect tab**: it says it is not connected, shows the address of a quick connect (written out, one line, cut), and has a Reconnect button and Enter (a held key does not repeat it; a second press while the connect is still preparing does nothing, and Reconnect never closes a quick-connect bar you are typing in). Nothing connects by itself and no password or passphrase is stored. Reconnect goes through the usual connect flow (host key, unlock, password questions) and opens the session as a new tab at the end of the strip. **The placeholder is closed only after the new tab exists**: a cancelled unlock, a deleted bookmark, a refused address or a failed start keeps it, and when it is the last tab the window never empties.
- a plain local shell is started **fresh** (default shell and directory). It is not a connection, holds no secret and asks nothing, so a placeholder would only add a click. A local-shell bookmark is a Reconnect tab like any other bookmark.
- **never written down**: Private quick connects, Files (SFTP) panes, and sessions that have no address to open again (opened from a link). A Private tab is never recorded; `update::restore::record_for` is the one place that decides, and its tests cover it.
- **titles**: a record keeps the bookmark's title or the quick connect's host as it was when the tab opened, never the live terminal title (a program can put a command line in it).
- **split layouts are dropped**: each pane becomes its own tab. A quick connect that was a split pane comes back as its own tab. Panes opened from the command line as a local shell come back as plain local shells, and sessions opened from the command line with an address are not recorded.
- a Reconnect tab not used before the next update is carried over. At most 30 tabs are kept.
- **tabs left out are named**: when tabs were not reopened (over the limit, or a record that no longer passes the checks), the notice names the first 10 by title (the name you gave the tab, else its title) and says "and N more" for the rest (session_restore::left_out_titles_clause). The same holds for the notice after **Restore last session** (tabs that could not be read, tabs over the limit of 30 per window, tabs in windows past the limit of 8); a count written by an older build has no title and stays a count.

With the setting off, no tabs are saved (and an older snapshot file is removed); the What's new tab still opens by the rule above.

**Restore works only from rc.3 onward.** The file is written by the version that is doing the update, so rc.2 to rc.3 reopens no tabs (rc.2 does not write it). The What's new tab still opens, by the stored-version rule. Tabs come back from rc.3 to rc.4.

**Why this is allowed next to D3.** `docs/ui-design.md` D3 made restore on start opt-in (default off) so that launching never reconnects anything by surprise. This is a narrow exception: it applies only to the start that follows an update the person installed from inside the app, only once (the file is deleted when read), it never connects, and the person can turn it off with one setting. It is not "restore on start": a normal start restores nothing, and the general feature (item 15) is still opt-in and default off.

**The file.** Right before the installer starts, after the quit questions, NekoTerm writes `update-restore.json` in the profile data folder, or removes an older one when there is nothing to write (no verified installer for an offer, or the setting is off). It holds the format, the time, the installed version and the tab records (no release title or notes; an older file that has them is still read) (kind `local`, `bookmark` with its id, or `quick` with its text; title). It is written to a temporary file, flushed and renamed, so it is whole or absent. If the installer cannot be started it is removed again. The next start reads it (at most 256 KB, at most 30 tabs), **deletes it whatever it held**, and uses it only if it is not older than 24 hours, is for exactly the version now running and parses; everything in it is cleaned again as untrusted text. A temporary profile writes and reads nothing, and a store that failed to open leaves the file alone. Before the installer starts, the pending-update row also records what the quit did about the file (`restart_file`: `{"written": <tabs>}` or `{"failed": "<reason>"}`; absent when no file was meant). At the next start a failed write, or a file that is not there although tabs were written, shows one warning toast ("The tabs could not be saved before the update ..." or "NekoTerm saved N tab(s) before the update but could not find them now ..."). The session file of a normal quit works alike: a failed write is stored as `session.write_failed` (its kind, write or remove, and the reason) and the next start says so once ("could not be saved", or "an older session file could not be removed" when the quit only had to remove it) and clears that record, but only if no newer one was written meanwhile. The start also drops the `restart_file` note from the row once it has reported it, so it is said once.

Tests: `whats_new.rs` (the stored-version rule, rc ordering, fresh install, downgrade, section parsing, notes not behind the build), `update/restore.rs` (round trip, staleness, malformed files, hostile text, the tab cap, the decision, records from live panes: bookmark label or host never a terminal title, Private and Files leave nothing, `sync_file` removes an old file, write and take once), `notice_view.rs` (address shown written out and cut, a held Enter), `root.rs` (the placeholder closes only when the new pane was placed, opening before closing, a pending replace goes with its placeholder), the settings registry and store tests (`last_run_version`, `profile_exists`), and `scripts/e2e-update.sh` (sections F, S, I, and W for the tab itself: fresh install, a profile from rc.2, an older stored version; the app logs `whats-new: opening the notes for <version>` when it opens it).
