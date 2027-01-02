#!/usr/bin/env bash
# Classify newline-separated repo-relative paths from stdin into CI job flags.
# Prints key=true|false lines for:
#   lint rust_test need_gui_bin cross_windows docker selftest e2e_gui e2e_ssh1 e2e_ssh2 e2e_mixed
# When CI_APPLY_EVENT_POLICY=1, also applies event policy (CI_EVENT_NAME, CI_REF)
# and adds: run_e2e need_gui_artifact.
# Fail-safe: empty input or any unrecognized path sets all flags to true.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
GROUPS_FILE=${E2E_GROUPS_FILE:-$ROOT/scripts/ci/e2e-groups.txt}

lint=false
rust_test=false
cross_windows=false
docker=false
selftest=false
e2e_gui=false
e2e_ssh1=false
e2e_ssh2=false
e2e_mixed=false

all_true=0
set_all_true() {
  lint=true
  rust_test=true
  cross_windows=true
  docker=true
  selftest=true
  e2e_gui=true
  e2e_ssh1=true
  e2e_ssh2=true
  e2e_mixed=true
  all_true=1
}

lookup_e2e_group() {
  local base=$1
  [ -f "$GROUPS_FILE" ] || return 0
  sed -e 's/\r$//' -e 's/#.*//' -e '/^[[:space:]]*$/d' "$GROUPS_FILE" \
    | awk -v n="$base" '$1 != "allow-skip" && $1 != "drop-dac" && $1 != "excluded" && $2 == n { print $1; exit }'
}

count=0
while IFS= read -r f || [ -n "$f" ]; do
  f=${f%$'\r'}
  while [[ "$f" == ./* ]]; do
    f=${f#./}
  done
  [ -n "${f//[[:space:]]/}" ] || continue
  count=$((count + 1))

  if [ "$all_true" = 1 ]; then
    continue
  fi

  # Top-level *.md (no '/' in path), except CHANGES.md which is embedded via include_str! in whats_new.rs.
  if [[ "$f" != */* && "$f" == *.md && "$f" != "CHANGES.md" ]]; then
    continue
  fi

  # Single-segment crate/third_party docs and Windows PowerShell scripts.
  if [[ "$f" =~ ^crates/[^/]+/README\.md$ ]] \
    || [[ "$f" =~ ^third_party/[^/]+/NEKOTERM\.md$ ]] \
    || [[ "$f" =~ ^scripts/ci/[^/]+\.ps1$ ]] \
    || [[ "$f" =~ ^packaging/windows/[^/]+\.ps1$ ]]; then
    continue
  fi

  # scripts/e2e*.sh mapped via scripts/ci/e2e-groups.txt.
  if [[ "$f" =~ ^scripts/e2e[^/]*\.sh$ ]]; then
    grp=$(lookup_e2e_group "${f##*/}")
    case "$grp" in
      gui)   e2e_gui=true ;;
      ssh-1) e2e_ssh1=true ;;
      ssh-2) e2e_ssh2=true ;;
      mixed) e2e_mixed=true ;;
      "")    e2e_gui=true ;; # Unlisted script: let e2e-run.sh check catch it.
      *)     set_all_true ;; # Unknown non-empty group: fail safe.
    esac
    continue
  fi

  case "$f" in
    # Ignored (enable nothing).
    docs/* \
    | .gitignore | .gitattributes | .editorconfig \
    | .github/* \
    | scripts/windows/* \
    | scripts/macos/* \
    | scripts/linux/* \
    | scripts/gen-third-party.py \
    | scripts/ci/conpty-nupkg.sha256 | scripts/ci/minisign.sha256 \
    | packaging/macos/* \
    | packaging/linux/* \
    | packaging/windows/README.txt \
    | packaging/windows/licenses/ConPTY-* \
    | packaging/windows/licenses/spdx/* \
    | assets/nekoterm-url-handler.desktop)
      ;;

    # Cross-Windows CI only.
    scripts/ci/cross-windows.sh \
    | scripts/ci/setup-xwin.sh \
    | scripts/ci/test-cross-gate.sh \
    | scripts/ci/verify-xwin-sysroot.sh \
    | scripts/ci/xwin-sysroot.sha256 \
    | scripts/ci/images/nekoterm-ci-cross.Dockerfile)
      cross_windows=true
      ;;

    # Installer / setup crate (no Linux GUI or Docker integration impact).
    crates/nekoterm-setup/*)
      lint=true
      rust_test=true
      cross_windows=true
      ;;

    # UI-free e2e seed helper crate (used by e2e scripts, not selftest or docker unit/integration tests).
    crates/nekoterm-seed/*)
      lint=true
      rust_test=true
      cross_windows=true
      e2e_gui=true
      e2e_ssh1=true
      e2e_ssh2=true
      e2e_mixed=true
      ;;

    # Telnet core module (docker telnet integration + mixed e2e telnet/logging/deep-links).
    crates/nekoterm-core/src/telnet/*)
      lint=true
      rust_test=true
      cross_windows=true
      docker=true
      e2e_mixed=true
      ;;

    # Serial core module (gui serial e2e + mixed e2e logging).
    crates/nekoterm-core/src/serial/*)
      lint=true
      rust_test=true
      cross_windows=true
      e2e_gui=true
      e2e_mixed=true
      ;;

    # Auto-update core module (gui e2e-update).
    crates/nekoterm-core/src/update/*)
      lint=true
      rust_test=true
      cross_windows=true
      e2e_gui=true
      ;;

    # In-band transfer engine & fixture/tests (GUI enables feature `inband`, so engine changes
    # also trigger `e2e_gui`).
    crates/nekoterm-core/src/inband/* \
    | crates/nekoterm-core/tests/inband_* \
    | crates/nekoterm-core/tests/fixture/inband/* \
    | crates/nekoterm-core/tests/fixture/inband-fixture.sh \
    | scripts/ci/inband-tests.sh)
      lint=true
      rust_test=true
      cross_windows=true
      docker=true
      e2e_gui=true
      ;;

    # Mosh and Eternal Terminal: core tests, fixture and runner (docker + mixed e2e e2e-resilient).
    crates/nekoterm-core/tests/resilient_* \
    | crates/nekoterm-core/tests/mosh.rs \
    | crates/nekoterm-core/tests/et.rs \
    | crates/nekoterm-core/tests/fixture/resilient/* \
    | crates/nekoterm-core/tests/fixture/resilient-fixture.sh \
    | scripts/ci/resilient-tests.sh)
      lint=true
      rust_test=true
      cross_windows=true
      docker=true
      e2e_mixed=true
      ;;

    # Remote desktop (VNC/RDP): core real-server tests, fixture and runner (docker + mixed e2e e2e-remote-desktop).
    crates/nekoterm-core/tests/vnc_real.rs \
    | crates/nekoterm-core/tests/rdp_real.rs \
    | crates/nekoterm-core/tests/fixture/rd/* \
    | crates/nekoterm-core/tests/fixture/rd-fixture.sh \
    | scripts/ci/rd-tests.sh)
      lint=true
      rust_test=true
      cross_windows=true
      docker=true
      e2e_mixed=true
      ;;

    # SSH / SFTP / telnet core integration tests & runners.
    crates/nekoterm-core/tests/ssh_* \
    | crates/nekoterm-core/tests/sftp_* \
    | crates/nekoterm-core/tests/telnet_* \
    | scripts/ci/ssh-tests.sh \
    | scripts/ci/telnet-tests.sh)
      lint=true
      rust_test=true
      cross_windows=true
      docker=true
      ;;

    # Telnet fixture (docker + mixed e2e group).
    crates/nekoterm-core/tests/fixture/telnet/* \
    | crates/nekoterm-core/tests/fixture/telnet-fixture.sh)
      docker=true
      e2e_mixed=true
      ;;

    # Other SSH fixture files (docker + ssh-1, ssh-2, mixed e2e groups).
    crates/nekoterm-core/tests/fixture/*)
      docker=true
      e2e_ssh1=true
      e2e_ssh2=true
      e2e_mixed=true
      ;;

    # Store keychain test helper (used by e2e-keychain-wait.sh in gui e2e).
    crates/nekoterm-store/tests/support/*)
      lint=true
      rust_test=true
      cross_windows=true
      e2e_gui=true
      ;;

    # GUI auto-update UI & fixture binary (e2e-update.sh in gui).
    crates/nekoterm/src/update/* \
    | crates/nekoterm/src/bin/nekoterm-update-fixture.rs)
      lint=true
      rust_test=true
      cross_windows=true
      e2e_gui=true
      ;;

    # Telnet / serial / session-logging stream views (e2e-serial in gui; e2e-telnet, e2e-logging, e2e-deep-links in mixed).
    crates/nekoterm/src/streams/* \
    | crates/nekoterm/src/telnet_view.rs \
    | crates/nekoterm/src/serial_view.rs)
      lint=true
      rust_test=true
      cross_windows=true
      e2e_gui=true
      e2e_mixed=true
      ;;

    # SFTP Files pane, transfer strip/panel, and drag-and-drop upload UI (e2e-sftp-browser in ssh-2).
    crates/nekoterm/src/files/* \
    | crates/nekoterm/src/transfers_*.rs \
    | crates/nekoterm/src/transfer_strip*.rs \
    | crates/nekoterm/src/drop_*.rs)
      lint=true
      rust_test=true
      cross_windows=true
      e2e_ssh2=true
      ;;

    # X11 forwarding and SSH agent forwarding UI (e2e-x11 in ssh-1, e2e-ssh in ssh-2).
    crates/nekoterm/src/x11*.rs \
    | crates/nekoterm/src/agent_fwd*.rs)
      lint=true
      rust_test=true
      cross_windows=true
      e2e_ssh1=true
      e2e_ssh2=true
      ;;

    # Single-instance IPC, deep links, and CLI argument handling (gui + e2e-app/e2e-paths in ssh-2 + e2e-deep-links/e2e-logging in mixed).
    crates/nekoterm-ipc/* \
    | crates/nekoterm/src/single_instance/* \
    | crates/nekoterm/src/deep_link.rs \
    | crates/nekoterm/src/cli.rs)
      lint=true
      rust_test=true
      cross_windows=true
      e2e_gui=true
      e2e_ssh2=true
      e2e_mixed=true
      ;;

    # AI panel and MCP settings UI: AiPanel::new runs on every window open and
    # subscribes to SettingsGlobal -> mcp_modal::load_servers (exercised by selftest, e2e-ai-mcp in gui, and e2e-paths in ssh-2).
    crates/nekoterm/src/ai/* \
    | crates/nekoterm/src/ai_panel.rs \
    | crates/nekoterm/src/mcp/* \
    | crates/nekoterm/src/mcp_modal.rs)
      lint=true
      rust_test=true
      cross_windows=true
      selftest=true
      e2e_gui=true
      e2e_ssh2=true
      ;;

    # Remote desktop UI (e2e-remote-desktop.sh in mixed).
    crates/nekoterm/src/remote_desktop*.rs)
      lint=true
      rust_test=true
      cross_windows=true
      e2e_mixed=true
      ;;

    # Crash reporting and standalone MCP server (not constructed in Root::new; unit-tested & cross-compiled).
    crates/nekoterm-report/* \
    | crates/nekoterm/src/report/* \
    | crates/nekoterm/src/report_ui.rs \
    | crates/nekoterm/src/mcp_server.rs)
      lint=true
      rust_test=true
      cross_windows=true
      ;;

    # UI, store, terminal-core crate, terminal emulator, and embedded licence/changelog texts.
    crates/nekoterm-store/* \
    | crates/nekoterm-term-core/* \
    | crates/nekoterm-ui/* \
    | crates/nekoterm/* \
    | third_party/alacritty_terminal/* \
    | CHANGES.md \
    | LICENSE \
    | packaging/windows/licenses/THIRD-PARTY-RUST.txt)
      lint=true
      rust_test=true
      cross_windows=true
      selftest=true
      e2e_gui=true
      e2e_ssh1=true
      e2e_ssh2=true
      e2e_mixed=true
      ;;

    # Shell integration scripts (embedded/tested in core + e2e gui).
    assets/shell-integration/*)
      lint=true
      rust_test=true
      cross_windows=true
      e2e_gui=true
      ;;

    scripts/selftest.sh)
      selftest=true
      ;;

    scripts/test-shell-snippets.sh | scripts/ci/install-pwsh.sh)
      e2e_gui=true
      ;;

    scripts/test-update-hooks.sh)
      rust_test=true
      e2e_gui=true
      ;;

    scripts/ci/check-no-test-hooks.sh)
      rust_test=true
      ;;

    # Shared E2E / screenshot / harness helpers.
    scripts/lib-e2e.sh | scripts/lib-editor.sh | scripts/lib-shot.sh | scripts/lib-xvfb.sh \
    | scripts/xinput.py | scripts/xwd2png.py | scripts/xband.py | scripts/xclip.py \
    | scripts/mouse_probe.py | scripts/pty_device.py \
    | scripts/telnet_flood_server.py | scripts/telnet_plain_server.py \
    | scripts/update_server.py \
    | scripts/ci/e2e-groups.txt | scripts/ci/e2e-run.sh \
    | scripts/ci/test-e2e-run.sh \
    | scripts/ci/shims/* | scripts/ci/shims-seed/* \
    | scripts/ci/test-xwd2png.py | scripts/ci/test-xinput.py)
      selftest=true
      e2e_gui=true
      e2e_ssh1=true
      e2e_ssh2=true
      e2e_mixed=true
      ;;

    # CI Docker fixture helpers.
    scripts/ci/docker-publish-all.sh | scripts/ci/fixture-id.sh \
    | scripts/ci/test-fixture-id.sh | scripts/ci/forward-ports.sh \
    | scripts/ci/docker-check.sh)
      docker=true
      e2e_ssh1=true
      e2e_ssh2=true
      e2e_mixed=true
      ;;

    # Update test fixture binary (used by e2e-update.sh in gui e2e).
    crates/nekoterm-core/tests/update_fixture.rs)
      lint=true
      rust_test=true
      cross_windows=true
      e2e_gui=true
      ;;

    # Core crate, SSH/xattr patches, workspace manifests, and release signing key.
    crates/nekoterm-core/* \
    | third_party/russh/* \
    | third_party/xattr/* \
    | packaging/minisign.pub \
    | Cargo.toml | Cargo.lock | rust-toolchain.toml)
      set_all_true
      ;;

    # CI core workflow/scripts or any unknown path: fail-safe all true.
    .forgejo/workflows/ci.yml \
    | .forgejo/workflows/cache-warm.yml \
    | scripts/ci/setup-rust.sh \
    | scripts/ci/setup-ci-build-env.sh \
    | scripts/ci/test-setup-ci-build-env.sh \
    | scripts/ci/restore-third-party-mtime.sh \
    | scripts/ci/test-restore-third-party-mtime.sh \
    | scripts/ci/prune-target-cache.sh \
    | scripts/ci/test-prune-target-cache.sh \
    | scripts/ci/test-cache-keys-match.sh \
    | scripts/ci/run-test-bins-parallel.sh \
    | scripts/ci/test-run-test-bins-parallel.sh \
    | scripts/ci/test-seed-features-match.sh \
    | scripts/ci/check-no-doctests.sh \
    | scripts/ci/compile-unit-tests.sh \
    | scripts/ci/core-features.sh \
    | scripts/ci/lookup-test-bin.py \
    | scripts/ci/prebaked-fixture-env.sh \
    | scripts/ci/fetch-merge-base.sh \
    | scripts/ci/test-ci-helpers.sh \
    | scripts/ci/classify-changes.sh \
    | scripts/ci/test-classify-changes.sh \
    | *)
      set_all_true
      ;;
  esac
done

if [ "$count" -eq 0 ]; then
  set_all_true
fi

if [ "${CI_APPLY_EVENT_POLICY:-0}" = "1" ]; then
  event_name=${CI_EVENT_NAME:-}
  ref=${CI_REF:-}
  is_main_push=false

  if [ "$event_name" != "pull_request" ] && [ "$event_name" != "push" ]; then
    set_all_true
  elif [ "$event_name" = "push" ] && [[ "$ref" != refs/heads/forgejo-mq/* ]]; then
    is_main_push=true
    e2e_gui=false
    e2e_ssh1=false
    e2e_ssh2=false
    e2e_mixed=false
  fi

  run_e2e=false
  if [ "$e2e_gui" = true ] || [ "$e2e_ssh1" = true ] || [ "$e2e_ssh2" = true ] || [ "$e2e_mixed" = true ]; then
    run_e2e=true
  fi

  need_gui_bin=false
  if [ "$selftest" = true ] || [ "$run_e2e" = true ]; then
    need_gui_bin=true
  fi

  need_gui_artifact=false
  if [ "$selftest" = true ] || { [ "$is_main_push" != true ] && [ "$run_e2e" = true ]; }; then
    need_gui_artifact=true
  fi

  cat <<EOF
lint=$lint
rust_test=$rust_test
need_gui_bin=$need_gui_bin
cross_windows=$cross_windows
docker=$docker
selftest=$selftest
e2e_gui=$e2e_gui
e2e_ssh1=$e2e_ssh1
e2e_ssh2=$e2e_ssh2
e2e_mixed=$e2e_mixed
run_e2e=$run_e2e
need_gui_artifact=$need_gui_artifact
EOF
  exit 0
fi

need_gui_bin=false
if [ "$selftest" = true ] || [ "$e2e_gui" = true ] || [ "$e2e_ssh1" = true ] || [ "$e2e_ssh2" = true ] || [ "$e2e_mixed" = true ]; then
  need_gui_bin=true
fi

cat <<EOF
lint=$lint
rust_test=$rust_test
need_gui_bin=$need_gui_bin
cross_windows=$cross_windows
docker=$docker
selftest=$selftest
e2e_gui=$e2e_gui
e2e_ssh1=$e2e_ssh1
e2e_ssh2=$e2e_ssh2
e2e_mixed=$e2e_mixed
EOF
