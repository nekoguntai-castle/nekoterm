#!/usr/bin/env bash
# Unit tests for scripts/ci/classify-changes.sh.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
CLASSIFY=$ROOT/scripts/ci/classify-changes.sh
fail=0

# check_case <label> <expected_csv_of_true_keys_or_NONE_or_ALL> <newline-separated input>
check_case() {
  local label=$1 expected=$2 input=$3
  local actual got="" k v
  actual=$(printf '%s' "$input" | bash "$CLASSIFY")
  for k in lint rust_test need_gui_bin cross_windows docker selftest e2e_gui e2e_ssh1 e2e_ssh2 e2e_mixed; do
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
  if [ "$expected" = "ALL" ]; then
    expected="lint,rust_test,need_gui_bin,cross_windows,docker,selftest,e2e_gui,e2e_ssh1,e2e_ssh2,e2e_mixed"
  fi
  if [ "$got" = "$expected" ]; then
    echo "ok: $label"
  else
    echo "FAIL $label: expected [$expected], got [$got]"
    fail=1
  fi
}

UI_SET="lint,rust_test,need_gui_bin,cross_windows,selftest,e2e_gui,e2e_ssh1,e2e_ssh2,e2e_mixed"

check_case "empty input -> all true" "ALL" ""
check_case "blank lines only -> all true" "ALL" $'\n   \n\r\n'
check_case "doc-only" "NONE" $'docs/testing.md\ndocs/features/updates.md\nREADME.md\nCLAUDE.md\n'
check_case "CHANGES.md" "$UI_SET" $'CHANGES.md\n'
check_case "crate and third_party README/NEKOTERM" "NONE" $'crates/nekoterm-core/README.md\ncrates/nekoterm-setup/README.md\ncrates/nekoterm-store/README.md\nthird_party/alacritty_terminal/NEKOTERM.md\nthird_party/russh/NEKOTERM.md\n'
check_case "LICENSE" "$UI_SET" $'LICENSE\n'
check_case "THIRD-PARTY-RUST.txt" "$UI_SET" $'packaging/windows/licenses/THIRD-PARTY-RUST.txt\n'
check_case "Windows-only, .github, dotconfig, desktop" "NONE" $'scripts/windows/release.ps1\nscripts/ci/pins.ps1\nscripts/ci/conpty-nupkg.sha256\nscripts/ci/minisign.sha256\n.github/workflows/release.yml\n.gitignore\n.gitattributes\n.editorconfig\npackaging/windows/install.ps1\npackaging/windows/README.txt\npackaging/windows/licenses/ConPTY-MIT-LICENSE.txt\npackaging/windows/licenses/spdx/MIT.txt\nassets/nekoterm-url-handler.desktop\n'
check_case "cross-windows scripts" "cross_windows" $'scripts/ci/cross-windows.sh\nscripts/ci/setup-xwin.sh\nscripts/ci/test-cross-gate.sh\nscripts/ci/verify-xwin-sysroot.sh\nscripts/ci/xwin-sysroot.sha256\nscripts/ci/images/nekoterm-ci-cross.Dockerfile\n'
check_case "nekoterm-setup" "lint,rust_test,cross_windows" $'crates/nekoterm-setup/src/main.rs\n'
check_case "nekoterm-seed" "lint,rust_test,need_gui_bin,cross_windows,e2e_gui,e2e_ssh1,e2e_ssh2,e2e_mixed" $'crates/nekoterm-seed/src/lib.rs\n'
check_case "core telnet" "lint,rust_test,need_gui_bin,cross_windows,docker,e2e_mixed" $'crates/nekoterm-core/src/telnet/mod.rs\n'
check_case "core serial" "lint,rust_test,need_gui_bin,cross_windows,e2e_gui,e2e_mixed" $'crates/nekoterm-core/src/serial/mod.rs\n'
check_case "core update" "lint,rust_test,need_gui_bin,cross_windows,e2e_gui" $'crates/nekoterm-core/src/update/mod.rs\n'
check_case "inband engine + fixture + runner" "lint,rust_test,cross_windows,docker" $'crates/nekoterm-core/src/inband/zmodem.rs\ncrates/nekoterm-core/tests/inband_interop.rs\ncrates/nekoterm-core/tests/fixture/inband/Dockerfile\ncrates/nekoterm-core/tests/fixture/inband-fixture.sh\nscripts/ci/inband-tests.sh\n'
check_case "ssh/sftp/telnet integration tests" "lint,rust_test,cross_windows,docker" $'crates/nekoterm-core/tests/ssh_session.rs\ncrates/nekoterm-core/tests/sftp_suite/main.rs\ncrates/nekoterm-core/tests/telnet_docker.rs\nscripts/ci/ssh-tests.sh\nscripts/ci/telnet-tests.sh\n'
check_case "telnet fixture" "need_gui_bin,docker,e2e_mixed" $'crates/nekoterm-core/tests/fixture/telnet/Dockerfile\ncrates/nekoterm-core/tests/fixture/telnet-fixture.sh\n'
check_case "ssh fixture" "need_gui_bin,docker,e2e_ssh1,e2e_ssh2,e2e_mixed" $'crates/nekoterm-core/tests/fixture/Dockerfile\ncrates/nekoterm-core/tests/fixture/fixture.sh\n'
check_case "nekoterm-store (including space in path)" "$UI_SET" $'crates/nekoterm-store/src/store.rs\ncrates/nekoterm-store/tests/fixtures/Gruvbox Dark.itermcolors\n'
check_case "crates/nekoterm" "$UI_SET" $'crates/nekoterm/src/app.rs\n'
check_case "third_party/alacritty_terminal" "$UI_SET" $'third_party/alacritty_terminal/src/term/mod.rs\n'
check_case "assets/shell-integration" "lint,rust_test,need_gui_bin,cross_windows,e2e_gui" $'assets/shell-integration/nekoterm.bash\n'
check_case "selftest.sh" "need_gui_bin,selftest" $'scripts/selftest.sh\n'
check_case "test-shell-snippets and install-pwsh" "need_gui_bin,e2e_gui" $'scripts/test-shell-snippets.sh\nscripts/ci/install-pwsh.sh\n'
check_case "update-hooks test scripts" "rust_test" $'scripts/test-update-hooks.sh\nscripts/ci/check-no-test-hooks.sh\n'
check_case "single e2e-update.sh (gui)" "need_gui_bin,e2e_gui" $'scripts/e2e-update.sh\n'
check_case "single e2e-paths.sh (ssh-2)" "need_gui_bin,e2e_ssh2" $'scripts/e2e-paths.sh\n'
check_case "single e2e-app.sh (ssh-1)" "need_gui_bin,e2e_ssh1" $'scripts/e2e-app.sh\n'
check_case "single e2e-batch.sh (mixed)" "need_gui_bin,e2e_mixed" $'scripts/e2e-batch.sh\n'
check_case "single e2e-quick-commands.sh (mixed)" "need_gui_bin,e2e_mixed" $'scripts/e2e-quick-commands.sh\n'
check_case "unlisted e2e-new.sh -> e2e_gui" "need_gui_bin,e2e_gui" $'scripts/e2e-new.sh\n'

# Unrecognized non-empty group in e2e-groups.txt must fail safe to ALL.
tmp_groups=$(mktemp)
trap 'rm -f "$tmp_groups"' EXIT
printf 'ssh-3 e2e-future.sh\n' > "$tmp_groups"
E2E_GROUPS_FILE="$tmp_groups" check_case "unknown non-empty e2e group -> all true" "ALL" $'scripts/e2e-future.sh\n'
check_case "xwd2png.py and shared e2e harness" "need_gui_bin,selftest,e2e_gui,e2e_ssh1,e2e_ssh2,e2e_mixed" $'scripts/xwd2png.py\nscripts/ci/test-xwd2png.py\nscripts/ci/e2e-run.sh\nscripts/ci/test-e2e-run.sh\n'
check_case "docker fixture ci helpers" "need_gui_bin,docker,e2e_ssh1,e2e_ssh2,e2e_mixed" $'scripts/ci/fixture-id.sh\nscripts/ci/docker-publish-all.sh\n'
check_case "mixed doc + UI" "$UI_SET" $'docs/testing.md\ncrates/nekoterm/src/view.rs\n'
check_case "leading ./ and trailing CR normalization" "need_gui_bin,e2e_ssh2" $'./docs/testing.md\r\n./scripts/e2e-paths.sh\r\n'
check_case "unknown file fail-safe" "ALL" $'docs/testing.md\nsome/unrecognized/file.txt\n'
check_case "ci.yml -> all true" "ALL" $'.forgejo/workflows/ci.yml\n'
check_case "cache-warm.yml -> all true" "ALL" $'.forgejo/workflows/cache-warm.yml\n'
check_case "restore-third-party-mtime.sh -> all true" "ALL" $'scripts/ci/restore-third-party-mtime.sh\n'
check_case "test-cache-keys-match.sh -> all true" "ALL" $'scripts/ci/test-cache-keys-match.sh\n'
check_case "core crate -> all true" "ALL" $'crates/nekoterm-core/src/lib.rs\n'

exit $fail
