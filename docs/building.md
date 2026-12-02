# Building NekoTerm

Back to the [README](../README.md). Windows details (prerequisites, shaders, packaging) are in
[windows-arm64.md](windows-arm64.md).

## Workspace

| crate | what it is |
| --- | --- |
| `crates/nekoterm` | the GUI app (binary `nekoterm`): window, tabs, sidebar with bookmarks, settings, themes, saved passwords, terminal view |
| `crates/nekoterm-store` | SQLite persistence: bookmarks and groups, settings, secrets (OS keychain or encrypted vault), themes, history, import/export (see its [README](../crates/nekoterm-store/README.md)) |
| `crates/nekoterm-core` | UI-agnostic library: local PTY sessions, SSH client sessions (`ssh` feature, built on russh), telnet, serial and log engines (see its [README](../crates/nekoterm-core/README.md)) |
| `third_party/xattr` | patched copy of `xattr` 0.2.3 (see "The xattr patch" below) |
| `third_party/alacritty_terminal` | `alacritty_terminal` 0.26.0 plus two counters on the grid (lines scrolled into history, resets) that command marks need (`NEKOTERM.md` there) |
| `third_party/russh` | `russh` 0.65.4 plus a small patch for per-channel flow control (`NEKOTERM.md` and `NEKOTERM.patch` there) |

## Build

Rust 1.89 or newer (developed on 1.98; `File::try_lock` and `as_chunks` need it).

### Linux

Install a C toolchain and the X11/Wayland, xkbcommon and font development
packages gpui links against. On Debian/Ubuntu:

```bash
sudo apt install build-essential pkg-config libxcb1-dev libxkbcommon-dev libxkbcommon-x11-dev \
    libwayland-dev libfontconfig-dev libvulkan1 mesa-vulkan-drivers
```

(`libxcb1-dev libxkbcommon-dev libxkbcommon-x11-dev` are the ones that were
missing in our environment and break the link step; the others are the usual
gpui requirements. A Vulkan driver is required at run time.)

```bash
# Package NekoTerm-<version>-linux-<arch>.tar.gz (x64 or arm64) and verify contents:
scripts/linux/package.sh --arch x64 --bin target/release/nekoterm --out-dir dist --verify-tar

# Fast self-test of ELF/version checks and tarball packaging:
scripts/linux/test-packaging.sh
```

### Windows

Windows on ARM64 (`aarch64-pc-windows-msvc`) is the first non-Linux platform to ship; x64 is built the same way. The code
also cross-compiles from Linux for both (`scripts/ci/cross-windows.sh`). It has been built and run on a Windows 11 ARM64
machine; [windows-arm64.md](windows-arm64.md) has what was verified, the build prerequisites (Visual Studio Build Tools,
the Windows SDK, clang-cl, the ConPTY package) and the packaging scripts. macOS is untested.

Native build, from a PowerShell 7 session:

```powershell
cargo build --release -p nekoterm

# installer, portable exe and zip, with checksums (checks prerequisites first):
scripts/windows/release.ps1 -ConptyDir <extracted ConPTY package> -Arch arm64 -OutDir dist
```

`release.ps1` writes `NekoTerm-Setup-<version>-<arch>.exe`, `NekoTerm-portable-<version>-<arch>.exe` and
`NekoTerm-<version>-windows-<arch>.zip`, each with a `.sha256`. `-Arch` takes `arm64`, `x64` or `all`.

### macOS

macOS packaging and release workflow details (Xcode Metal toolchain, `.app` bundle, `.dmg` creation,
optional Developer ID signing and notarization) are in [macos.md](macos.md).

```bash
cargo build --release -p nekoterm

# build and package NekoTerm-<version>-macos-<arch>.dmg (arm64, x64, or all):
scripts/macos/release.sh --arch arm64 --out-dir dist --verify-dmg
```

### The xattr patch

`xattr` 0.2.3 (a gpui dependency) does not compile against current `libc` on
Linux because it references `libc::ENOATTR`. The workspace `Cargo.toml` patches
it with `third_party/xattr`, which maps that constant to `ENODATA`. Remove the
patch once upstream fixes it.

```bash
cargo build --release --workspace
```

#### Licence notices (Windows)

`packaging/windows/licenses/THIRD-PARTY-RUST.txt` lists every crate compiled into the Windows `nekoterm.exe` and `nekoterm-setup.exe` (both targets, release, default features) with its licence text. It is generated and checked in:

```powershell
scripts\windows\gen-third-party.ps1          # rewrite the file after a Cargo.lock change (offline; run `cargo fetch --locked` first if a crate source is missing)
scripts\windows\gen-third-party.ps1 -Check   # fail if the committed file is stale
```

`scripts\windows\copy-licences.ps1 -Dest <package folder>` copies the licence files into the package and runs the check. The portable exe embeds the same file (`nekoterm --third-party`; about 1 MB of the exe).
## Run

```bash
cargo run --release -p nekoterm
```
