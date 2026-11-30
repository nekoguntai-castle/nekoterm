#!/usr/bin/env bash
# Classify newline-separated repo-relative paths from stdin into CI job flags.
# Prints key=true|false lines for:
#   lint rust_test need_gui_bin cross_windows docker selftest e2e_gui e2e_ssh1 e2e_ssh2 e2e_mixed e2e_direct
# When CI_APPLY_EVENT_POLICY=1, also applies event/label policy (CI_EVENT_NAME, CI_REF,
# CI_PR_LABELS_JSON) and adds: e2e_deferred run_e2e need_gui_artifact.
# Fail-safe: empty input or any unrecognized path sets all job flags and e2e_direct to true.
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
e2e_direct=false

all_true=0
set_all_jobs_true() {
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

set_all_true() {
  set_all_jobs_true
  e2e_direct=true
}

lookup_e2e_group() {
  local base=$1
  [ -f "$GROUPS_FILE" ] || return 0
  sed -e 's/\r$//' -e 's/#.*//' -e '/^[[:space:]]*$/d' "$GROUPS_FILE" \
    | awk -v n="$base" '$1 != "allow-skip" && $1 != "drop-dac" && $1 != "excluded" && $2 == n { print $1; exit }'
}

# Check whether a JSON array of label objects contains {"name": "<target>"}.
# Returns 0 if present, 1 if confirmed absent, 2 on invalid JSON / non-array / missing parser.
pr_has_label() {
  local raw=${1:-} target=${2:-run-e2e}
  if [[ "$raw" =~ ^[[:space:]]*(null|\[[[:space:]]*\])?[[:space:]]*$ ]]; then
    return 1
  fi
  if command -v python3 >/dev/null 2>&1 && python3 -c 'import json' >/dev/null 2>&1; then
    local rc=0
    CI_LABEL_JSON="$raw" CI_LABEL_TARGET="$target" python3 - <<'PY' || rc=$?
import json, os, sys
try:
    data = json.loads(os.environ["CI_LABEL_JSON"])
except Exception:
    sys.exit(2)
if not isinstance(data, list):
    sys.exit(2)
target = os.environ["CI_LABEL_TARGET"]
found = False
for item in data:
    if not isinstance(item, dict):
        sys.exit(2)
    if item.get("name") == target:
        found = True
sys.exit(0 if found else 1)
PY
    return "$rc"
  elif command -v node >/dev/null 2>&1 && node -e 'process.exit(0)' >/dev/null 2>&1; then
    local rc=0
    CI_LABEL_JSON="$raw" CI_LABEL_TARGET="$target" node -e '
let data;
try {
  data = JSON.parse(process.env.CI_LABEL_JSON);
} catch {
  process.exit(2);
}
if (!Array.isArray(data)) {
  process.exit(2);
}
const target = process.env.CI_LABEL_TARGET;
let found = false;
for (const item of data) {
  if (!item || typeof item !== "object" || Array.isArray(item)) {
    process.exit(2);
  }
  if (Object.prototype.hasOwnProperty.call(item, "name") && item.name === target) {
    found = true;
  }
}
process.exit(found ? 0 : 1);
' || rc=$?
    return "$rc"
  fi
  return 2
}

count=0
while IFS= read -r f || [ -n "$f" ]; do
  f=${f%$'\r'}
  while [[ "$f" == ./* ]]; do
    f=${f#./}
  done
  [ -n "${f//[[:space:]]/}" ] || continue
  count=$((count + 1))

  if [ "$all_true" = 1 ] && [ "$e2e_direct" = true ]; then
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
    e2e_direct=true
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
    | scripts/ci/conpty-nupkg.sha256 | scripts/ci/minisign.sha256 \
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
      e2e_direct=true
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

    # In-band transfer engine & fixture/tests (crates/nekoterm does not enable feature `inband`;
    # update this arm if the GUI ever enables in-band transfer).
    crates/nekoterm-core/src/inband/* \
    | crates/nekoterm-core/tests/inband_* \
    | crates/nekoterm-core/tests/fixture/inband/* \
    | crates/nekoterm-core/tests/fixture/inband-fixture.sh \
    | scripts/ci/inband-tests.sh)
      lint=true
      rust_test=true
      cross_windows=true
      docker=true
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
      e2e_direct=true
      ;;

    # Other SSH fixture files (docker + ssh-1, ssh-2, mixed e2e groups).
    crates/nekoterm-core/tests/fixture/*)
      docker=true
      e2e_ssh1=true
      e2e_ssh2=true
      e2e_mixed=true
      e2e_direct=true
      ;;

    # Store keychain test helper (used by e2e-keychain-wait.sh in gui e2e).
    crates/nekoterm-store/tests/support/*)
      lint=true
      rust_test=true
      cross_windows=true
      e2e_gui=true
      e2e_direct=true
      ;;

    # UI, store, terminal emulator, and embedded licence/changelog texts.
    crates/nekoterm-store/* \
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
      e2e_direct=true
      ;;

    scripts/test-update-hooks.sh | scripts/ci/check-no-test-hooks.sh)
      rust_test=true
      ;;

    # Shared E2E / screenshot / harness helpers.
    scripts/lib-e2e.sh | scripts/lib-editor.sh | scripts/lib-xvfb.sh \
    | scripts/xinput.py | scripts/xwd2png.py | scripts/xband.py | scripts/xclip.py \
    | scripts/mouse_probe.py | scripts/pty_device.py \
    | scripts/telnet_flood_server.py | scripts/telnet_plain_server.py \
    | scripts/update_server.py \
    | scripts/ci/e2e-groups.txt | scripts/ci/e2e-run.sh \
    | scripts/ci/test-e2e-run.sh \
    | scripts/ci/shims/* | scripts/ci/shims-seed/* \
    | scripts/ci/test-xwd2png.py)
      selftest=true
      e2e_gui=true
      e2e_ssh1=true
      e2e_ssh2=true
      e2e_mixed=true
      e2e_direct=true
      ;;

    # CI Docker fixture helpers.
    scripts/ci/docker-publish-all.sh | scripts/ci/fixture-id.sh \
    | scripts/ci/test-fixture-id.sh | scripts/ci/forward-ports.sh \
    | scripts/ci/docker-check.sh)
      docker=true
      e2e_ssh1=true
      e2e_ssh2=true
      e2e_mixed=true
      e2e_direct=true
      ;;

    # Update test fixture binary (used by e2e-update.sh in gui e2e).
    crates/nekoterm-core/tests/update_fixture.rs)
      lint=true
      rust_test=true
      cross_windows=true
      e2e_gui=true
      e2e_direct=true
      ;;

    # Core crate, SSH/xattr patches, workspace manifests, and release signing key:
    # enable all 9 jobs without marking E2E as directly touched.
    crates/nekoterm-core/* \
    | third_party/russh/* \
    | third_party/xattr/* \
    | packaging/minisign.pub \
    | Cargo.toml | Cargo.lock | rust-toolchain.toml)
      set_all_jobs_true
      ;;

    # CI core workflow/scripts or any unknown path: fail-safe all true (including e2e_direct).
    .forgejo/workflows/ci.yml \
    | .forgejo/workflows/cache-warm.yml \
    | scripts/ci/setup-rust.sh \
    | scripts/ci/restore-third-party-mtime.sh \
    | scripts/ci/test-restore-third-party-mtime.sh \
    | scripts/ci/test-cache-keys-match.sh \
    | scripts/ci/run-test-bins-parallel.sh \
    | scripts/ci/test-run-test-bins-parallel.sh \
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
  e2e_deferred=false
  is_mq_push=false
  is_main_push=false

  if [ "$event_name" != "pull_request" ] && [ "$event_name" != "push" ]; then
    set_all_true
  else
    if [ "$event_name" = "push" ]; then
      if [[ "$ref" == refs/heads/forgejo-mq/* ]]; then
        is_mq_push=true
      else
        is_main_push=true
        e2e_gui=false
        e2e_ssh1=false
        e2e_ssh2=false
        e2e_mixed=false
      fi
    elif [ "$event_name" = "pull_request" ]; then
      if [ "$e2e_direct" != true ] && { [ "$e2e_gui" = true ] || [ "$e2e_ssh1" = true ] || [ "$e2e_ssh2" = true ] || [ "$e2e_mixed" = true ]; }; then
        label_rc=0
        pr_has_label "${CI_PR_LABELS_JSON:-}" "run-e2e" || label_rc=$?
        if [ "$label_rc" -eq 1 ]; then
          e2e_gui=false
          e2e_ssh1=false
          e2e_ssh2=false
          e2e_mixed=false
          e2e_deferred=true
        fi
      fi
    fi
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
e2e_direct=$e2e_direct
e2e_deferred=$e2e_deferred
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
e2e_direct=$e2e_direct
EOF
