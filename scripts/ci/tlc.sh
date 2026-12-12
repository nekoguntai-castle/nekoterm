#!/usr/bin/env bash
# Model-check the TLA+ specs in specs/ with TLC. Each line of specs/models.txt names a spec, a
# config and whether TLC is expected to find no violation ("pass") or exactly one known,
# documented violation ("fail:<property>"; the line flips to "pass" in the PR that fixes it).
#
# The fourth column says when a model runs: "pr" models run every time, "nightly" ones only with
# TLC_TIER=nightly (the scheduled run), because they take minutes.
#
# Downloads a Temurin JRE and tla2tools.jar, both pinned by SHA-256, into TLC_TOOLS_DIR (default
# target/tlc-tools). Usage: scripts/ci/tlc.sh [spec-name-filter]
set -euo pipefail

cd "$(dirname "$0")/../.."
tools="${TLC_TOOLS_DIR:-target/tlc-tools}"
mkdir -p "$tools"
tools="$(cd "$tools" && pwd)"

jre_url='https://github.com/adoptium/temurin21-binaries/releases/download/jdk-21.0.13.1%2B2/OpenJDK21U-jre_x64_linux_hotspot_21.0.13.1_2.tar.gz'
jre_sha='18f44fab9065217f3ba61d0eef8a7b5f3c3713aa7293001b0d4ac10ede3850f0'
tla_url='https://github.com/tlaplus/tlaplus/releases/download/v1.7.4/tla2tools.jar'
# v1.7.4 is the latest non-prerelease TLA+ release. v1.8.0 is a prerelease that upstream re-uploads
# under the same tag (three different jars on 2026-12-10/11), so a pin on it breaks without notice.
tla_sha='936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88'

# TLC 1.7.x does not name the property in "Temporal properties were violated", so an expected
# liveness failure is accepted only when the config checks exactly that one property.
only_property() { # cfg file -> the names after PROPERTY/PROPERTIES, space-separated
  tr -d '\r' < "$1" | awk '
    /^[[:space:]]*[A-Z_]+([[:space:]]|$)/ { on = ($1 ~ /^PROPERT(Y|IES)$/); sub(/^[[:space:]]*[A-Z_]+/, "") }
    on { for (i = 1; i <= NF; i++) if ($i !~ /^\\\*/) print $i }' | sort -u | paste -sd' '
}

fetch() { # url sha256 out
  if [ -f "$3" ] && echo "$2  $3" | sha256sum -c --status; then return 0; fi
  curl -fsSL --retry 4 --retry-delay 5 -o "$3.part" "$1"
  echo "$2  $3.part" | sha256sum -c --status || { echo "checksum mismatch: $1" >&2; exit 1; }
  mv "$3.part" "$3"
}

if [ -n "${TLC_JAVA:-}" ]; then
  java="$TLC_JAVA"
else
  fetch "$jre_url" "$jre_sha" "$tools/jre.tar.gz"
  if [ ! -x "$tools/jre/bin/java" ]; then
    rm -rf "$tools/jre" && mkdir -p "$tools/jre"
    tar -xzf "$tools/jre.tar.gz" -C "$tools/jre" --strip-components=1
  fi
  java="$tools/jre/bin/java"
fi
fetch "$tla_url" "$tla_sha" "$tools/tla2tools.jar"
jar="$tools/tla2tools.jar"

# scripts/ci/pool-trace.sh asks for the tools: eval "$(TLC_PRINT_ENV=1 bash scripts/ci/tlc.sh)".
if [ "${TLC_PRINT_ENV:-}" = 1 ]; then
  echo "export TLC_JAVA='$java' TLC_JAR='$jar'"
  exit 0
fi
export TLC_JAVA="$java" TLC_JAR="$jar"

filter="${1:-}"
failures=0
tier="${TLC_TIER:-pr}"
while read -r spec cfg expected when trace; do
  case "$spec" in ''|'#'*) continue ;; esac
  if [ "$when" = nightly ] && [ "$tier" != nightly ]; then echo "not run: $cfg (nightly only)"; continue; fi
  if [ -n "$filter" ] && [[ "$spec $cfg" != *"$filter"* ]]; then continue; fi
  if [ -n "$trace" ]; then
    # Trace validation (specs/SshPoolTrace.tla), the fifth column is trace=<file under specs/>:
    # "pass" means every run in the file is a behaviour of the spec, "fail:<what>" that none is
    # (the first event no behaviour matches is printed either way).
    case "$trace" in trace=*) ;; *) echo "FAIL: $cfg: bad fifth column '$trace'" >&2; failures=$((failures + 1)); continue ;; esac
    # A "@N" after the file name: the run must be rejected at event N.
    tfile=${trace#trace=}; tfile=${tfile%%@*}; tat=
    case "$trace" in *@*) tat=@${trace##*@} ;; esac
    echo "== $spec on $tfile (expected: $expected${tat:+ at event ${tat#@}})"
    mode=accept
    [[ "$expected" == fail:* ]] && mode=reject$tat
    if bash scripts/ci/pool-trace.sh --expect "$mode" "specs/$tfile" </dev/null; then
      echo "ok: $tfile"
    else
      echo "FAIL: $tfile"
      failures=$((failures + 1))
    fi
    continue
  fi
  meta="$tools/states/${cfg%.cfg}"
  rm -rf "$meta"
  echo "== $spec with $cfg (expected: $expected)"
  t0=$(date +%s)
  set +e
  (cd specs && "$java" -XX:+UseParallelGC -cp "$jar" tlc2.TLC -workers auto -metadir "$meta" \
      -config "$cfg" "$spec" </dev/null) 2>&1 | tee "$tools/${cfg%.cfg}.log" \
      | grep --line-buffered -E '^Progress|^Finished computing'
  code=${PIPESTATUS[0]}
  set -e
  secs=$(( $(date +%s) - t0 ))
  grep -E 'states generated|Error:|violated|Model checking completed|depth of the complete' \
      "$tools/${cfg%.cfg}.log" | head -20 || true
  # TLC exit codes: 0 no error, 12 safety violation, 13 liveness violation; anything else is a
  # broken spec, config or tool.
  if [ "$expected" = pass ] && [ "$code" -eq 0 ]; then
    echo "ok: $cfg (${secs}s)"
  elif [[ "$expected" == fail:* ]] && { [ "$code" -eq 12 ] || [ "$code" -eq 13 ]; } \
      && { grep -qE "(Invariant|Temporal property|Action property) ${expected#fail:} (is|was) violated" \
             "$tools/${cfg%.cfg}.log" \
           || { [ "$code" -eq 13 ] && grep -q 'Temporal properties were violated' "$tools/${cfg%.cfg}.log" \
                && [ "$(only_property "specs/$cfg")" = "${expected#fail:}" ]; }; }; then
    echo "ok: $cfg found the known violation of ${expected#fail:} (${secs}s)"
  else
    echo "FAIL: $cfg exit $code, expected $expected (${secs}s); full output:"
    cat "$tools/${cfg%.cfg}.log"
    failures=$((failures + 1))
  fi
done < specs/models.txt
exit "$failures"
