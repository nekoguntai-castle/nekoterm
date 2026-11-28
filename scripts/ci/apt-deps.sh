#!/usr/bin/env bash
# Install the Debian/Ubuntu packages CI jobs need.
#   scripts/ci/apt-deps.sh build      compile/link gpui and the workspace
#   scripts/ci/apt-deps.sh test       build deps + what the keychain tests need (private D-Bus bus, fake secret service)
#   scripts/ci/apt-deps.sh selftest   build deps + headless GUI runtime
#   scripts/ci/apt-deps.sh e2e        build deps + GUI runtime + everything scripts/e2e*.sh call (Debian 13)
#   scripts/ci/apt-deps.sh docker     only what the fixture scripts need
#   scripts/ci/apt-deps.sh cross      LLVM 19 (clang, lld-link, llvm-lib) for scripts/ci/cross-windows.sh
# Jobs run as root in the runner image; sudo is used when not root.
set -euo pipefail

SUDO=""
[ "$(id -u)" = 0 ] || SUDO="sudo"

build=(build-essential pkg-config lld libxcb1-dev libxkbcommon-dev libxkbcommon-x11-dev
  libwayland-dev libfontconfig-dev libvulkan1 libssl-dev)
runtime=(xvfb x11-utils x11-apps python3-pil mesa-vulkan-drivers vulkan-tools
  fontconfig fonts-dejavu-core fonts-noto-cjk libxkbcommon-x11-0)

# tests/keychain_hang.rs and keychain_unlock.rs start their own bus and a fake secret service in
# Python; with CI set they fail (not skip) when these are missing.
keychain_tests=(dbus-daemon python3 python3-dbus python3-gi openssl)

# Debian 13 (trixie) ships LLVM 19 in the main archive; cross-windows.sh needs
# LLVM >= 17. The tools live in /usr/lib/llvm-19/bin, which the job puts on PATH.
cross=(build-essential pkg-config libssl-dev ca-certificates curl clang-19 lld-19 llvm-19)

# scripts/e2e*.sh: docker-cli talks to the host's podman through the socket (fixture scripts run
# `docker exec`); socat forwards fixture ports; ssh-keygen for the fixture; iproute2 (ss), procps
# (pkill), bc and tmux are used by checks (a missing tmux would silently skip a case; sudo: see scripts/ci/shims/sudo);
# xauth/x11-utils for the X11 forwarding test; sqlite3 module comes with python3.
e2e=(docker-cli socat openssh-client netcat-openbsd iproute2 procps bc tmux xauth x11-apps
  python3 python3-dbus python3-gi dbus-daemon openssl ca-certificates curl git nodejs)

case "${1:-build}" in
  build) pkgs=("${build[@]}") ;;
  test) pkgs=("${build[@]}" "${keychain_tests[@]}") ;;
  selftest) pkgs=("${build[@]}" "${runtime[@]}") ;;
  # socat forwards fixture ports to the job's 127.0.0.1; ssh-keygen is used by
  # the SSH fixture; nc is the ProxyCommand the tests use; xvfb is the local X server of the X11 forwarding tests;
  # nekoterm-core alone needs no X11/Wayland dev packages.
  e2e) pkgs=("${build[@]}" "${runtime[@]}" "${e2e[@]}") ;;
  docker) pkgs=(build-essential pkg-config lld libssl-dev socat openssh-client netcat-openbsd xvfb) ;;
  cross) pkgs=("${cross[@]}") ;;
  *) echo "usage: $0 build|test|selftest|e2e|docker|cross" >&2; exit 2 ;;
esac

export DEBIAN_FRONTEND=noninteractive
$SUDO apt-get update -qq
$SUDO apt-get install -y -qq --no-install-recommends "${pkgs[@]}"
