# Background pack: optional download of pictures, one at a time

- Session: Windows
- Branch: `feat/builtin-backgrounds`
- State: in progress
- Started: 2026-12-13
- Replaces: new
- Follows: none
- PR: (not yet)

The owner asked for the abstract backgrounds made for the README screenshots to be available as
default pictures, in high resolution for different monitor sizes, without growing the install.
Generated 5120x2880 JPEGs (Aurora, Lagoon, Ember, Dawn to start; about 20 more are planned, so the catalog is one table, `PICTURES` in `crates/nekoterm/src/bg_pack.rs`) live in `assets/backgrounds/` with 320x180 previews in `assets/backgrounds/thumbs/` (embedded in the app). Each is published as an extra release asset (`NekoTerm-<version>-background-<id>.jpg` with a `.minisig`, signed like the installers; the release scripts list the folder). Settings > Background, under Picture, has a Background pack row: every picture is a chip; clicking one that is not downloaded downloads that one file (only on a click, signature checked by `nekoterm_core::update::download_background`, 8 MB cap, progress on the chip, Cancel), saves it to `<data folder>/backgrounds/<id>.jpg` and uses it; Download all and Remove downloaded sit under the chips. The setting `ui.bg_image` holds `builtin:<id>`, which resolves to that file and loads through the normal bounded
picture path. `builtin:<id>` is not machine-local (it travels in profile export and sync).

Release notes for the next release (CHANGES.md has no unreleased section, and a test needs its
first heading to be a version, so this goes into the release change): "Settings > Background, under
Picture, has a Background pack row: Aurora, Lagoon, Ember and Dawn, abstract pictures that are not
part of the install. Click one to download it from this version's release (it is checked against the
project's signing key; nothing downloads until you click) and use it as the picture. Download all and
Remove downloaded manage the whole set."

## Follow-ups

- The Profiles editor shows a pack picture by name but offers only Choose... and No picture; add the
  four chips there.
- Previews stay in the window's image memory for the life of the settings page (about 24 small pictures once the pack is full); call `Window::drop_image` when the page closes if that ever matters.
- Removing the pack while a pack picture is chosen leaves the setting in place; the picture row then
  says the pack is not downloaded. Consider clearing it, or asking first.
- The download takes the pictures from the release of the running version: a build whose release has
  no pictures (every release before this feature) says "The release of this version has no
  background pictures."
- Tests of the signing scripts (`scripts/windows/test-local-signing.ps1`) do not cover
  `-Backgrounds` yet; the scripts were parsed and the new helpers run, but signing a folder that has
  the pictures was not run (no minisign.exe on the Windows dev box).
- `SIZE_TEXT` in `bg_pack.rs` (the pack's total size in the hint line) is typed by hand: update it when pictures are added, or compute it once the sizes are known.
- Download progress is bytes only; a bar would need a gpui progress widget.
