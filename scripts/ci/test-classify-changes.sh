#!/usr/bin/env bash
# Unit tests for scripts/ci/classify-changes.sh.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
CLASSIFY=$ROOT/scripts/ci/classify-changes.sh
fail=0

RAW_KEYS="lint rust_test need_gui_bin cross_windows docker selftest e2e_gui e2e_ssh1 e2e_ssh2 e2e_mixed"
POLICY_KEYS="$RAW_KEYS run_e2e need_gui_artifact"

check_output() {
  local label=$1 keys=$2 expected=$3 actual=$4
  local got="" k v line_count count_k
  line_count=$(printf '%s\n' "$actual" | grep -c '=' || true)
  local expected_lines=0
  for k in $keys; do
    expected_lines=$((expected_lines + 1))
  done
  if [ "$line_count" -ne "$expected_lines" ]; then
    echo "FAIL $label: expected $expected_lines lines, got $line_count"
    printf '%s\n' "$actual"
    fail=1
    return
  fi
  for k in $keys; do
    count_k=$(printf '%s\n' "$actual" | awk -F= -v k="$k" '$1 == k { c++ } END { print c+0 }')
    if [ "$count_k" -ne 1 ]; then
      echo "FAIL $label: expected 1 line for $k, got $count_k"
      fail=1
      return
    fi
    v=$(printf '%s\n' "$actual" | awk -F= -v k="$k" '$1 == k { print $2 }')
    if [ "$v" = "true" ]; then
      got="${got:+$got,}$k"
    elif [ "$v" != "false" ]; then
      echo "FAIL $label: missing or invalid value for $k: [$v]"
      fail=1
      return
    fi
  done
  [ -n "$got" ] || got="NONE"
  if [ "$got" = "$expected" ]; then
    echo "ok: $label"
  else
    echo "FAIL $label: expected [$expected], got [$got]"
    fail=1
  fi
}

# check_case <label> <expected_csv_of_true_keys_or_NONE_or_ALL> <newline-separated input>
check_case() {
  local label=$1 expected=$2 input=$3
  local actual
  actual=$(printf '%s' "$input" | bash "$CLASSIFY")
  if [ "$expected" = "ALL" ]; then
    expected="lint,rust_test,need_gui_bin,cross_windows,docker,selftest,e2e_gui,e2e_ssh1,e2e_ssh2,e2e_mixed"
  fi
  check_output "$label" "$RAW_KEYS" "$expected" "$actual"
}

# check_policy_case <label> <event_name> <ref> <expected_csv_or_NONE_or_ALL_ACTIVE> <input>
check_policy_case() {
  local label=$1 event_name=$2 ref=$3 expected=$4 input=$5
  local actual
  actual=$(printf '%s' "$input" | CI_APPLY_EVENT_POLICY=1 CI_EVENT_NAME="$event_name" CI_REF="$ref" bash "$CLASSIFY")
  if [ "$expected" = "ALL_ACTIVE" ]; then
    expected="lint,rust_test,need_gui_bin,cross_windows,docker,selftest,e2e_gui,e2e_ssh1,e2e_ssh2,e2e_mixed,run_e2e,need_gui_artifact"
  fi
  check_output "$label" "$POLICY_KEYS" "$expected" "$actual"
}

UI_SET="lint,rust_test,need_gui_bin,cross_windows,selftest,e2e_gui,e2e_ssh1,e2e_ssh2,e2e_mixed"
CORE_SET="lint,rust_test,need_gui_bin,cross_windows,docker,selftest,e2e_gui,e2e_ssh1,e2e_ssh2,e2e_mixed"

check_case "empty input -> all true" "ALL" ""
check_case "blank lines only -> all true" "ALL" $'\n   \n\r\n'
check_case "doc-only" "NONE" $'docs/testing.md\ndocs/features/updates.md\nREADME.md\nCLAUDE.md\n'
check_case "CHANGES.md" "$UI_SET" $'CHANGES.md\n'
check_case "crate and third_party README/NEKOTERM" "NONE" $'crates/nekoterm-core/README.md\ncrates/nekoterm-setup/README.md\ncrates/nekoterm-store/README.md\ncrates/nekoterm-report/README.md\ncrates/nekoterm-term-core/README.md\ncrates/nekoterm-ipc/README.md\ncrates/nekoterm-ui/README.md\nthird_party/alacritty_terminal/NEKOTERM.md\nthird_party/russh/NEKOTERM.md\n'
check_case "LICENSE" "$UI_SET" $'LICENSE\n'
check_case "THIRD-PARTY-RUST.txt" "$UI_SET" $'packaging/windows/licenses/THIRD-PARTY-RUST.txt\n'
check_case "Windows-only, .github, dotconfig, desktop" "NONE" $'scripts/windows/release.ps1\nscripts/ci/pins.ps1\nscripts/ci/conpty-nupkg.sha256\nscripts/ci/minisign.sha256\n.github/workflows/release.yml\n.gitignore\n.gitattributes\n.editorconfig\npackaging/windows/install.ps1\npackaging/windows/README.txt\npackaging/windows/licenses/ConPTY-MIT-LICENSE.txt\npackaging/windows/licenses/spdx/MIT.txt\nassets/nekoterm-url-handler.desktop\n'
check_case "macOS-only packaging and scripts" "NONE" $'scripts/macos/release.sh\nscripts/macos/package.sh\nscripts/macos/make-icon.sh\nscripts/macos/check-bin-version.sh\nscripts/gen-third-party.py\nscripts/macos/test-packaging.sh\npackaging/macos/Info.plist.in\npackaging/macos/entitlements.plist\npackaging/macos/README.txt\n'
check_case "Linux-only packaging and scripts" "NONE" $'scripts/linux/package.sh\nscripts/linux/check-bin-version.sh\nscripts/linux/test-packaging.sh\npackaging/linux/README.txt\n'
check_case "cross-windows scripts" "cross_windows" $'scripts/ci/cross-windows.sh\nscripts/ci/setup-xwin.sh\nscripts/ci/test-cross-gate.sh\nscripts/ci/verify-xwin-sysroot.sh\nscripts/ci/xwin-sysroot.sha256\nscripts/ci/images/nekoterm-ci-cross.Dockerfile\n'
check_case "nekoterm-setup" "lint,rust_test,cross_windows" $'crates/nekoterm-setup/src/main.rs\n'
check_case "nekoterm-seed" "lint,rust_test,need_gui_bin,cross_windows,e2e_gui,e2e_ssh1,e2e_ssh2,e2e_mixed" $'crates/nekoterm-seed/src/lib.rs\n'
check_case "core telnet" "lint,rust_test,need_gui_bin,cross_windows,docker,e2e_mixed" $'crates/nekoterm-core/src/telnet/mod.rs\n'
check_case "core serial" "lint,rust_test,need_gui_bin,cross_windows,e2e_gui,e2e_mixed" $'crates/nekoterm-core/src/serial/mod.rs\n'
check_case "core update" "lint,rust_test,need_gui_bin,cross_windows,e2e_gui" $'crates/nekoterm-core/src/update/mod.rs\n'
check_case "inband engine + fixture + runner" "lint,rust_test,need_gui_bin,cross_windows,docker,e2e_gui" $'crates/nekoterm-core/src/inband/zmodem.rs\ncrates/nekoterm-core/tests/inband_interop.rs\ncrates/nekoterm-core/tests/fixture/inband/Dockerfile\ncrates/nekoterm-core/tests/fixture/inband-fixture.sh\nscripts/ci/inband-tests.sh\n'
check_case "ssh/sftp/telnet integration tests" "lint,rust_test,cross_windows,docker" $'crates/nekoterm-core/tests/ssh_session.rs\ncrates/nekoterm-core/tests/sftp_suite/main.rs\ncrates/nekoterm-core/tests/telnet_docker.rs\nscripts/ci/ssh-tests.sh\nscripts/ci/telnet-tests.sh\n'
check_case "mosh and ET tests, fixture and runner" "lint,rust_test,need_gui_bin,cross_windows,docker,e2e_mixed" $'crates/nekoterm-core/tests/mosh.rs\ncrates/nekoterm-core/tests/resilient_start.rs\ncrates/nekoterm-core/tests/fixture/resilient/Dockerfile\ncrates/nekoterm-core/tests/fixture/resilient-fixture.sh\nscripts/ci/resilient-tests.sh\n'
check_case "remote desktop tests, fixture and runner" "lint,rust_test,need_gui_bin,cross_windows,docker,e2e_mixed" $'crates/nekoterm-core/tests/vnc_real.rs\ncrates/nekoterm-core/tests/rdp_real.rs\ncrates/nekoterm-core/tests/fixture/rd/Dockerfile\ncrates/nekoterm-core/tests/fixture/rd-fixture.sh\nscripts/ci/rd-tests.sh\n'
check_case "telnet fixture" "need_gui_bin,docker,e2e_mixed" $'crates/nekoterm-core/tests/fixture/telnet/Dockerfile\ncrates/nekoterm-core/tests/fixture/telnet-fixture.sh\n'
check_case "ssh fixture" "need_gui_bin,docker,e2e_ssh1,e2e_ssh2,e2e_mixed" $'crates/nekoterm-core/tests/fixture/Dockerfile\ncrates/nekoterm-core/tests/fixture/fixture.sh\n'
check_case "nekoterm-store (including space in path)" "$UI_SET" $'crates/nekoterm-store/src/store.rs\ncrates/nekoterm-store/tests/fixtures/Gruvbox Dark.itermcolors\n'
check_case "nekoterm-store test support helper" "lint,rust_test,need_gui_bin,cross_windows,e2e_gui" $'crates/nekoterm-store/tests/support/fake_secret_service.py\n'
check_case "update_fixture test binary" "lint,rust_test,need_gui_bin,cross_windows,e2e_gui" $'crates/nekoterm-core/tests/update_fixture.rs\n'
check_case "crates/nekoterm-ui" "$UI_SET" $'crates/nekoterm-ui/src/ui/widgets.rs\n'
check_case "crates/nekoterm" "$UI_SET" $'crates/nekoterm/src/app.rs\n'
check_case "nekoterm update UI" "lint,rust_test,need_gui_bin,cross_windows,e2e_gui" $'crates/nekoterm/src/update/dialog.rs\ncrates/nekoterm/src/bin/nekoterm-update-fixture.rs\n'
check_case "nekoterm streams/telnet/serial UI" "lint,rust_test,need_gui_bin,cross_windows,e2e_gui,e2e_mixed" $'crates/nekoterm/src/streams/view.rs\ncrates/nekoterm/src/telnet_view.rs\ncrates/nekoterm/src/serial_view.rs\n'
check_case "nekoterm files/transfers/drop UI" "lint,rust_test,need_gui_bin,cross_windows,e2e_ssh2" $'crates/nekoterm/src/files/board.rs\ncrates/nekoterm/src/transfers_panel.rs\ncrates/nekoterm/src/transfer_strip_view.rs\ncrates/nekoterm/src/drop_upload_dialog.rs\n'
check_case "nekoterm x11 and agent_fwd UI" "lint,rust_test,need_gui_bin,cross_windows,e2e_ssh1,e2e_ssh2" $'crates/nekoterm/src/x11_dialog.rs\ncrates/nekoterm/src/agent_fwd.rs\n'
check_case "nekoterm single_instance/deep_link/cli" "lint,rust_test,need_gui_bin,cross_windows,e2e_gui,e2e_ssh2,e2e_mixed" $'crates/nekoterm-ipc/src/single_instance/unix.rs\ncrates/nekoterm-ipc/src/deep_link.rs\ncrates/nekoterm/src/cli.rs\n'
check_case "nekoterm ai_panel and mcp_modal (selftest + e2e_gui + e2e_ssh2)" "lint,rust_test,need_gui_bin,cross_windows,selftest,e2e_gui,e2e_ssh2" $'crates/nekoterm/src/ai/mod.rs\ncrates/nekoterm/src/ai_panel.rs\ncrates/nekoterm/src/mcp/mod.rs\ncrates/nekoterm/src/mcp_modal.rs\n'
check_case "nekoterm remote_desktop UI (e2e_mixed)" "lint,rust_test,need_gui_bin,cross_windows,e2e_mixed" $'crates/nekoterm/src/remote_desktop_view.rs\n'
check_case "nekoterm report/mcp_server (no E2E)" "lint,rust_test,cross_windows" $'crates/nekoterm-report/src/redact.rs\ncrates/nekoterm/src/report_ui.rs\ncrates/nekoterm/src/mcp_server.rs\n'
check_case "crates/nekoterm-term-core" "$UI_SET" $'crates/nekoterm-term-core/src/find.rs\n'
check_case "nekoterm fail-safe UI files" "$UI_SET" $'crates/nekoterm/src/root.rs\ncrates/nekoterm/src/terminal.rs\ncrates/nekoterm/src/ssh_view.rs\ncrates/nekoterm/src/settings_ui/search.rs\ncrates/nekoterm/src/ui/panes.rs\ncrates/nekoterm/Cargo.toml\ncrates/nekoterm/build.rs\ncrates/nekoterm/src/brand_new_module.rs\n'
check_case "nekoterm union: update + files" "lint,rust_test,need_gui_bin,cross_windows,e2e_gui,e2e_ssh2" $'crates/nekoterm/src/update/hooks.rs\ncrates/nekoterm/src/files/ops.rs\n'
check_case "nekoterm union: report_ui + x11" "lint,rust_test,need_gui_bin,cross_windows,e2e_ssh1,e2e_ssh2" $'crates/nekoterm/src/report_ui.rs\ncrates/nekoterm/src/x11.rs\n'
check_case "nekoterm union: ai_panel + root.rs -> full UI" "$UI_SET" $'crates/nekoterm/src/ai_panel.rs\ncrates/nekoterm/src/root.rs\n'
check_case "third_party/alacritty_terminal" "$UI_SET" $'third_party/alacritty_terminal/src/term/mod.rs\n'
check_case "assets/shell-integration" "lint,rust_test,need_gui_bin,cross_windows,e2e_gui" $'assets/shell-integration/nekoterm.bash\n'
check_case "selftest.sh" "need_gui_bin,selftest" $'scripts/selftest.sh\n'
check_case "test-shell-snippets and install-pwsh" "need_gui_bin,e2e_gui" $'scripts/test-shell-snippets.sh\nscripts/ci/install-pwsh.sh\n'
check_case "test-update-hooks.sh" "rust_test,need_gui_bin,e2e_gui" $'scripts/test-update-hooks.sh\n'
check_case "check-no-test-hooks.sh" "rust_test" $'scripts/ci/check-no-test-hooks.sh\n'
check_case "single e2e-update.sh (gui)" "need_gui_bin,e2e_gui" $'scripts/e2e-update.sh\n'
check_case "single e2e-ai-mcp.sh (gui)" "need_gui_bin,e2e_gui" $'scripts/e2e-ai-mcp.sh\n'
check_case "single e2e-autolock.sh (gui)" "need_gui_bin,e2e_gui" $'scripts/e2e-autolock.sh\n'
check_case "single e2e-paths.sh (ssh-2)" "need_gui_bin,e2e_ssh2" $'scripts/e2e-paths.sh\n'
check_case "single e2e-app.sh (ssh-2)" "need_gui_bin,e2e_ssh2" $'scripts/e2e-app.sh\n'
check_case "single e2e-batch.sh (ssh-1)" "need_gui_bin,e2e_ssh1" $'scripts/e2e-batch.sh\n'
check_case "single e2e-quick-commands.sh (mixed)" "need_gui_bin,e2e_mixed" $'scripts/e2e-quick-commands.sh\n'
check_case "single e2e-secrets-offers.sh (mixed)" "need_gui_bin,e2e_mixed" $'scripts/e2e-secrets-offers.sh\n'
check_case "single e2e-remote-desktop.sh (mixed)" "need_gui_bin,e2e_mixed" $'scripts/e2e-remote-desktop.sh\n'
check_case "unlisted e2e-new.sh -> e2e_gui" "need_gui_bin,e2e_gui" $'scripts/e2e-new.sh\n'

# Unrecognized non-empty group in e2e-groups.txt must fail safe to ALL.
tmp_groups=$(mktemp)
trap 'rm -f "$tmp_groups"' EXIT
printf 'ssh-3 e2e-future.sh\n' > "$tmp_groups"
E2E_GROUPS_FILE="$tmp_groups" check_case "unknown non-empty e2e group -> all true" "ALL" $'scripts/e2e-future.sh\n'
check_case "xwd2png.py and shared e2e harness" "need_gui_bin,selftest,e2e_gui,e2e_ssh1,e2e_ssh2,e2e_mixed" $'scripts/lib-shot.sh\nscripts/xwd2png.py\nscripts/ci/test-xwd2png.py\nscripts/ci/test-xinput.py\nscripts/ci/e2e-run.sh\nscripts/ci/test-e2e-run.sh\n'
check_case "docker fixture ci helpers" "need_gui_bin,docker,e2e_ssh1,e2e_ssh2,e2e_mixed" $'scripts/ci/fixture-id.sh\nscripts/ci/docker-publish-all.sh\n'
check_case "mixed doc + UI" "$UI_SET" $'docs/testing.md\ncrates/nekoterm/src/view.rs\n'
check_case "leading ./ and trailing CR normalization" "need_gui_bin,e2e_ssh2" $'./docs/testing.md\r\n./scripts/e2e-paths.sh\r\n'
check_case "unknown file fail-safe" "ALL" $'docs/testing.md\nsome/unrecognized/file.txt\n'
check_case "ci.yml -> all true" "ALL" $'.forgejo/workflows/ci.yml\n'
check_case "cache-warm.yml -> all true" "ALL" $'.forgejo/workflows/cache-warm.yml\n'
check_case "restore-third-party-mtime.sh -> all true" "ALL" $'scripts/ci/restore-third-party-mtime.sh\n'
check_case "prune-target-cache.sh -> all true" "ALL" $'scripts/ci/prune-target-cache.sh\n'
check_case "test-prune-target-cache.sh -> all true" "ALL" $'scripts/ci/test-prune-target-cache.sh\n'
check_case "test-cache-keys-match.sh -> all true" "ALL" $'scripts/ci/test-cache-keys-match.sh\n'
check_case "run-test-bins-parallel.sh -> all true" "ALL" $'scripts/ci/run-test-bins-parallel.sh\n'
check_case "test-run-test-bins-parallel.sh -> all true" "ALL" $'scripts/ci/test-run-test-bins-parallel.sh\n'
check_case "test-seed-features-match.sh -> all true" "ALL" $'scripts/ci/test-seed-features-match.sh\n'
check_case "setup-ci-build-env.sh -> all true" "ALL" $'scripts/ci/setup-ci-build-env.sh\n'
check_case "test-setup-ci-build-env.sh -> all true" "ALL" $'scripts/ci/test-setup-ci-build-env.sh\n'
check_case "core crate -> all job flags" "$CORE_SET" $'crates/nekoterm-core/src/lib.rs\n'
check_case "Cargo.lock -> all job flags" "$CORE_SET" $'Cargo.lock\n'
check_case "Cargo.lock + e2e-paths.sh -> all true" "ALL" $'Cargo.lock\nscripts/e2e-paths.sh\n'
check_case "e2e-paths.sh + Cargo.lock -> all true" "ALL" $'scripts/e2e-paths.sh\nCargo.lock\n'

# Event policy mode tests (CI_APPLY_EVENT_POLICY=1).
check_policy_case "policy: PR + doc-only" "pull_request" "refs/pull/1/merge" \
  "NONE" $'docs/testing.md\n'

check_policy_case "policy: PR + nekoterm-ui file -> run all e2e" "pull_request" "refs/pull/1/merge" \
  "lint,rust_test,need_gui_bin,cross_windows,selftest,e2e_gui,e2e_ssh1,e2e_ssh2,e2e_mixed,run_e2e,need_gui_artifact" \
  $'crates/nekoterm-ui/src/ui/widgets.rs\n'

check_policy_case "policy: PR + UI file -> run all e2e" "pull_request" "refs/pull/1/merge" \
  "lint,rust_test,need_gui_bin,cross_windows,selftest,e2e_gui,e2e_ssh1,e2e_ssh2,e2e_mixed,run_e2e,need_gui_artifact" \
  $'crates/nekoterm/src/app.rs\n'

check_policy_case "policy: PR + nekoterm update -> run e2e_gui" "pull_request" "refs/pull/1/merge" \
  "lint,rust_test,need_gui_bin,cross_windows,e2e_gui,run_e2e,need_gui_artifact" \
  $'crates/nekoterm/src/update/hooks.rs\n'

check_policy_case "policy: PR + nekoterm files -> run e2e_ssh2" "pull_request" "refs/pull/1/merge" \
  "lint,rust_test,need_gui_bin,cross_windows,e2e_ssh2,run_e2e,need_gui_artifact" \
  $'crates/nekoterm/src/files/board.rs\n'

check_policy_case "policy: PR + nekoterm report_ui/mcp_server -> no e2e or gui artifact" "pull_request" "refs/pull/1/merge" \
  "lint,rust_test,cross_windows" \
  $'crates/nekoterm/src/report_ui.rs\ncrates/nekoterm/src/mcp_server.rs\n'

check_policy_case "policy: PR + nekoterm ai_panel -> run selftest + e2e_gui + e2e_ssh2" "pull_request" "refs/pull/1/merge" \
  "lint,rust_test,need_gui_bin,cross_windows,selftest,e2e_gui,e2e_ssh2,run_e2e,need_gui_artifact" \
  $'crates/nekoterm/src/ai_panel.rs\n'

check_policy_case "policy: PR + core update -> run e2e_gui" "pull_request" "refs/pull/1/merge" \
  "lint,rust_test,need_gui_bin,cross_windows,e2e_gui,run_e2e,need_gui_artifact" \
  $'crates/nekoterm-core/src/update/mod.rs\n'

check_policy_case "policy: PR + core ssh -> run all e2e" "pull_request" "refs/pull/1/merge" \
  "ALL_ACTIVE" \
  $'crates/nekoterm-core/src/ssh/mod.rs\n'

check_policy_case "policy: PR + Cargo.lock -> run all e2e" "pull_request" "refs/pull/1/merge" \
  "ALL_ACTIVE" \
  $'Cargo.lock\n'

check_policy_case "policy: PR + Cargo.lock + e2e-paths.sh -> run all e2e" "pull_request" "refs/pull/1/merge" \
  "ALL_ACTIVE" \
  $'Cargo.lock\nscripts/e2e-paths.sh\n'

check_policy_case "policy: PR + e2e-paths.sh alone -> run e2e_ssh2" "pull_request" "refs/pull/1/merge" \
  "need_gui_bin,e2e_ssh2,run_e2e,need_gui_artifact" \
  $'scripts/e2e-paths.sh\n'

check_policy_case "policy: PR + nekoterm-seed -> run all e2e" "pull_request" "refs/pull/1/merge" \
  "lint,rust_test,need_gui_bin,cross_windows,e2e_gui,e2e_ssh1,e2e_ssh2,e2e_mixed,run_e2e,need_gui_artifact" \
  $'crates/nekoterm-seed/src/lib.rs\n'

check_policy_case "policy: PR + update_fixture.rs -> run e2e_gui" "pull_request" "refs/pull/1/merge" \
  "lint,rust_test,need_gui_bin,cross_windows,e2e_gui,run_e2e,need_gui_artifact" \
  $'crates/nekoterm-core/tests/update_fixture.rs\n'

check_policy_case "policy: PR + nekoterm-store support -> run e2e_gui" "pull_request" "refs/pull/1/merge" \
  "lint,rust_test,need_gui_bin,cross_windows,e2e_gui,run_e2e,need_gui_artifact" \
  $'crates/nekoterm-store/tests/support/fake_secret_service.py\n'

check_policy_case "policy: PR + empty input -> all active" "pull_request" "refs/pull/1/merge" \
  "ALL_ACTIVE" \
  $''

check_policy_case "policy: PR + ci.yml -> run all e2e" "pull_request" "refs/pull/1/merge" \
  "ALL_ACTIVE" \
  $'.forgejo/workflows/ci.yml\n'

check_policy_case "policy: mq push + UI file -> run all e2e" "push" "refs/heads/forgejo-mq/108" \
  "lint,rust_test,need_gui_bin,cross_windows,selftest,e2e_gui,e2e_ssh1,e2e_ssh2,e2e_mixed,run_e2e,need_gui_artifact" \
  $'crates/nekoterm/src/app.rs\n'

check_policy_case "policy: mq push + core update -> run e2e_gui only" "push" "refs/heads/forgejo-mq/108" \
  "lint,rust_test,need_gui_bin,cross_windows,e2e_gui,run_e2e,need_gui_artifact" \
  $'crates/nekoterm-core/src/update/mod.rs\n'

check_policy_case "policy: mq batch push + UI file -> run all e2e" "push" "refs/heads/forgejo-mq/batch/1" \
  "lint,rust_test,need_gui_bin,cross_windows,selftest,e2e_gui,e2e_ssh1,e2e_ssh2,e2e_mixed,run_e2e,need_gui_artifact" \
  $'crates/nekoterm/src/app.rs\n'

check_policy_case "policy: mq batch push + core update -> run e2e_gui only" "push" "refs/heads/forgejo-mq/batch/1" \
  "lint,rust_test,need_gui_bin,cross_windows,e2e_gui,run_e2e,need_gui_artifact" \
  $'crates/nekoterm-core/src/update/mod.rs\n'

check_policy_case "policy: main push + core update -> no e2e, no gui artifact" "push" "refs/heads/main" \
  "lint,rust_test,cross_windows" \
  $'crates/nekoterm-core/src/update/mod.rs\n'

check_policy_case "policy: main push + UI file -> selftest + gui artifact, no e2e" "push" "refs/heads/main" \
  "lint,rust_test,need_gui_bin,cross_windows,selftest,need_gui_artifact" \
  $'crates/nekoterm/src/app.rs\n'

check_policy_case "policy: schedule -> all active" "schedule" "refs/heads/main" \
  "ALL_ACTIVE" \
  $''

check_policy_case "policy: workflow_dispatch -> all active" "workflow_dispatch" "refs/heads/main" \
  "ALL_ACTIVE" \
  $''

check_policy_case "policy: empty CI_EVENT_NAME -> all active" "" "refs/heads/main" \
  "ALL_ACTIVE" \
  $'crates/nekoterm/src/app.rs\n'

check_policy_case "policy: pull_request_target -> all active" "pull_request_target" "refs/heads/main" \
  "ALL_ACTIVE" \
  $'crates/nekoterm/src/app.rs\n'

# Parity check: every steps.filter.outputs.<k> referenced in ci.yml must be emitted by both
# classify-changes.sh (CI_APPLY_EVENT_POLICY=1) and ci.yml's non-PR/non-push inline block.
check_ci_filter_outputs_parity() {
  local ci_yml=$ROOT/.forgejo/workflows/ci.yml
  local refs policy_out inline_block k
  refs=$(grep -oE 'steps\.filter\.outputs\.[A-Za-z0-9_]+' "$ci_yml" | sed 's/^steps\.filter\.outputs\.//' | LC_ALL=C sort -u)
  if [ -z "$refs" ]; then
    echo "FAIL ci.yml parity: found 0 steps.filter.outputs.* references"
    fail=1
    return
  fi
  policy_out=$(printf '' | CI_APPLY_EVENT_POLICY=1 CI_EVENT_NAME="schedule" CI_REF="refs/heads/main" bash "$CLASSIFY")
  inline_block=$(awk '
    /if \[ "\$EVENT_NAME" != "pull_request" \] && \[ "\$EVENT_NAME" != "push" \]; then/ { in_blk = 1; next }
    in_blk && /^[[:space:]]*else[[:space:]]*$/ { exit }
    in_blk { print }
  ' "$ci_yml")
  while IFS= read -r k; do
    [ -n "$k" ] || continue
    if ! printf '%s\n' "$policy_out" | grep -qE "^${k}=(true|false)$"; then
      echo "FAIL ci.yml parity: classify-changes.sh (policy) missing output key '$k'"
      fail=1
      return
    fi
    if ! printf '%s\n' "$inline_block" | grep -qE "(^|[[:space:]])${k}=(true|false)([[:space:]]|\\)|$)"; then
      echo "FAIL ci.yml parity: ci.yml non-PR/non-push inline block missing output key '$k'"
      fail=1
      return
    fi
  done <<< "$refs"
  echo "ok: ci.yml steps.filter.outputs.* parity"
}
check_ci_filter_outputs_parity

exit $fail
