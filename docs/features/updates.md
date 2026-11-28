# Updates

NekoTerm looks for a newer release, tells you, and installs it only when you click. Releases are published at
`https://github.com/nekoguntai-castle/nekoterm`, and every release file is signed with the project's minisign key, which is built
into the app. The full rules (what is checked, the accepted hosts, the exact signature format, what is and is not protected) are in the
"Updates" section of [`crates/nekoterm-core/README.md`](../../crates/nekoterm-core/README.md); the short version:

- **Nothing is installed or run that the built-in key did not sign for exactly this file name and exactly this version.** The signature
  must carry the trusted comment `file:<asset name> version:<X.Y.Z>`; an old genuine installer served as a new version, or another
  architecture's file, is refused.
- **Nothing is downloaded until you click Install**, and the check sends only `User-Agent: NekoTerm/<version>`: no id, no data
  directory, no host name.
- The check runs a short time after start and then about once every 24 hours (the time of the last completed check is kept in the
  settings table, so a restart does not check again within a day). A failed automatic check is silent (it is written to the log and
  tried again in an hour). It never runs in a temporary profile, nor when `NEKOTERM_DATA_DIR` is set (the test and end-to-end hook).
- **Settings, General, "Check for updates automatically"** (on by default) turns the automatic check off completely: no request is
  made. The palette action **Check for updates** always works and always says what it found (up to date, a new version, or why the
  check failed).
- A thin notice under the tab bar says "NekoTerm X.Y.Z is available" with **Details**; its close button means Later. Details opens a
  dialog with the version, the release notes as plain text (control, bidi and invisible characters are written out, never markup, never
  a link) and the buttons Install (only where this build can install), **Later** (the default) and **Skip this version**. A skipped
  version is not announced again by the automatic check; the manual check still shows it, and a newer version is announced again.
- **Install** (an installed Windows build): shows download progress with Cancel, verifies the file, then says the installer will start
  and NekoTerm will close; NekoTerm quits through its normal quit path (so the questions about running sessions and unfinished
  transfers are asked first, and Cancel there starts nothing). The installer is started at the last moment. This part is compiled for
  Windows ARM64 and x64 but **has not been run on Windows**.
  The installer is started as `/S /waitpid=<pid> /relaunch` after the quit questions (it waits 60 s for the app to exit, upgrades in
  place and relaunches). The app never sees its exit code (0 installed, 1 failed and rolled back, 2 bad command line, 3 NekoTerm still
  running, 4 timed out waiting; log `%TEMP%\NekoTerm-Setup.log`), so the version is stored first (`update.pending_version`); if the next
  start runs a lower version, one notice says the update was not installed and where the log is. A second Install within 70 s does
  not start a second installer.
- **Linux, macOS and the portable Windows exe** have no package to install: the notice says a new version exists and gives the fixed
  releases page address (built into the app, never taken from the server), with a Copy address button. The portable exe is told from an
  installed build by the setup's `uninstall.exe` and `install-manifest.txt` next to `nekoterm.exe`; the app has no other way to know.
- Not protected against: a local attacker running as you, who can replace the verified installer file before it starts, or the app
  itself. Proxies are not supported in this version (the HTTP client reads the usual proxy variables, which is untested).

Test builds: the cargo feature `update-test-hooks` (never enabled in release builds; `nekoterm --version` and the log say so when it is
on) lets a build talk to a local server over plain http on loopback and trust one extra public key
(`NEKOTERM_UPDATE_TEST_BASE`, `NEKOTERM_UPDATE_TEST_KEY`). `scripts/e2e-update.sh` builds such a binary into its own target directory and
drives the notice, the dialog, Later, Skip, the manual check after a skip, a bad signature (plain refusal, no file left) and the
setting that turns the check off (the local server must see no request).
