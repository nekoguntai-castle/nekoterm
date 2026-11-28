#!/usr/bin/env bash
# Install PowerShell (pwsh) from the official release tarball, pinned by version and sha256, so that
# scripts/test-shell-snippets.sh runs its PowerShell part in CI instead of skipping it.
# The checksum is the one GitHub publishes for the release asset (the `digest` field of
# https://api.github.com/repos/PowerShell/PowerShell/releases/tags/v$VERSION); when the pin moves,
# take the new value from there, never from the download itself.
# Needs libicu (apt: libicu76 on Debian 13). Runs as root in the job container.
set -euo pipefail

VERSION=7.7.0
SHA256=c89d9c682d2c403dfe726f3df948e359675235a5bd6fab535776de69729ca0cb
URL=https://github.com/PowerShell/PowerShell/releases/download/v$VERSION/powershell-$VERSION-linux-x64.tar.gz

[ "$(uname -m)" = x86_64 ] || { echo "install-pwsh: only linux-x64 is pinned (this is $(uname -m))" >&2; exit 1; }
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
curl --proto '=https' --proto-redir '=https' --tlsv1.2 -fsSL --retry 3 -o "$tmp/pwsh.tar.gz" "$URL"
echo "$SHA256  $tmp/pwsh.tar.gz" | sha256sum -c -
dest=/opt/microsoft/powershell/$VERSION
mkdir -p "$dest"
tar --no-same-owner -xzf "$tmp/pwsh.tar.gz" -C "$dest"
chmod +x "$dest/pwsh"
ln -sf "$dest/pwsh" /usr/local/bin/pwsh
pwsh -NoProfile -Command '$PSVersionTable.PSVersion.ToString()'
