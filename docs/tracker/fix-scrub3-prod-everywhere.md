# Prod Shield on every door to a Production host, and the rule gaps of scrub 3

- Session: Windows
- Branch: `fix/scrub3-prod-everywhere`
- State: in review
- Started: 2026-12-20
- Replaces: new
- Follows: none
- PR: (set when opened)

Scrub 3 stream 1: B1-1 (owner decision D10), A1a-3, A1a-1, B3-3.

**B1-1.** A tab's environment label now has two sources and the strictest wins (`env_source.rs`): its
own levels (bookmark, folders, profile) and the saved places that carry a label. A "place" is a saved SSH
bookmark, labelled itself or through a folder, with its destination (user, host as ssh_config resolves it,
port; the same `Destination` the secrets binding uses). A tab whose `SshView::known_destination()` equals a
place's gets that label and the Prod Shield, whatever door it came in by (quick connect, `ssh_config`
row, Recent, typed address). Strictest = Production first, then the order of the label list. The list of
places is read from the store off the UI thread (`Root::reload_places`) whenever the sidebar's tree changes
and replaced as a whole; the tab-mark cache key carries the pane's destination and the places generation,
and the firewall arming, SFTP lock and broadcast check are redone when new places arrive. One resolver
(`pane_labelled`) feeds both the mark and the shield, so they cannot disagree. Reconnect keeps the
destination (same `SshView`), splits are separate views with their own destination, tmux gateway panes use
the gateway's.

**A1a-3.** New rules: `..` and `.` segments resolved before the broad-target test (`rm -rf /usr/..`,
`a/..`, `../..`, `$PWD/..`, `$(pwd)/..`); `watch` as a wrapper; output redirected onto a disk (`> /dev/sda`,
`>>`, `&>`); `mkswap /dev/..`; `mv` of `/` or `/*` (or a broad folder to `/dev/null`); `kill ... -1`;
`docker rm/rmi/stop/kill/restart $(docker ps/images/... -q)` with no filter; `redis-cli`/`valkey-cli`
`flushall`/`flushdb`; `mongo`/`mongosh` `dropDatabase(`/`.drop(`; SQL `/* */` comments read as white space.
Also fixed on the way: `dd of=/dev/null` (and zero, stdout, stderr, tty) is no longer asked about. The
existing custom-rule test used `redis-cli flushall` as its example; it uses `systemctl stop nginx` now.

**A1a-1.** Text committed through the input method with a line break (`view.rs commit_text`) takes the
paste's road (`ViewEvent::PasteRequested`) when the pane's firewall is armed and the terminal is not hiding
input, so each line is read before anything is sent. Decision: `prod_shield::commit_needs_check`.

**B3-3.** Chosen: keep the honest "PROD limited" badge (the check does read the screen only there), and make
the tip say what to do on a server: add the snippet to the server's shell start file and reconnect
(`Limit::tip_for(remote)`). No installer button: NekoTerm does not edit files on a server.

Tests: `prod_shield` (rule table and a false-positive table, commit decision, tip), `env_source` (match,
user/host/port differences, folder labels, strictest wins both ways, unknown labels). gpui test
`a_tab_to_a_labelled_place_is_production_without_its_bookmark` in `root/tab_move_tests.rs` is
`cfg(not(windows))`: written on Windows, runs on Linux CI only.

Not covered: telnet, RDP and VNC tabs are not matched by place (SSH only); places are resolved with the
ssh_config of the last tree load (an `ssh_config` edit is picked up at the next tree change); no view-level
test for `commit_text` (the decision is unit-tested); the badge/tip text has not been seen on screen.

## Follow-ups

- Match telnet, RDP and VNC tabs to labelled places too (needs their destination on the pane).
- Re-read the labelled places when `ssh_config` changes, not only when the tree does.

## Review round 1 (fixes on the same branch)

- A failed or missing read of the labelled places keeps the earlier list (`env_source::judge`), logs it and retries with backoff (2, 4, ... 32 s; the next tree change also reads again). An empty list that did arrive still replaces.
- A bookmark that names no user matches every user at its host and port (`Place::any_user`); a bookmark with a user stays exact.
- The places are shared through a global (`env_source::Shared`), set after each read and used to seed a new window's Root, so a tab moved or restored into a new window is shielded at once. No separate guard in the move path: the moved tab is judged by the receiving window's places.
- `watch 'rm -rf /'` (quoted command) is inspected as a command line. `mv`, `kill`, `redis-cli`, `valkey-cli`, `keydb-cli`, `mongo`, `mongosh`, `watch`, `tee` added to `names_guarded_command`, so deep nesting that hides them is refused.
- Disks also: `/dev/mapper/*` (not `control`), `md`, `loop`, `zd`, `sr`, `dm-`, `/dev/disk/by-*/*`; `tee` and `cp` (last word) onto a disk. A `>` inside quotes is no redirect (`grep '>' /dev/sda1`).
- The server tip is for SSH panes only. docs/features/shell-integration.md says how to get the snippet onto a server.
