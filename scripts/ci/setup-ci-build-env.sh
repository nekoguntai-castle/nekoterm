#!/usr/bin/env bash
# Configure fast Linux linker selection, optional rustc parallel frontend threads, and
# optional WebDAV sccache for CI Rust build jobs.
#
# Usage:
#   scripts/ci/setup-ci-build-env.sh [--linker=fast|none] [--threads=<N>] [--print]
#
# Options:
#   --linker=fast   Select mold if installed, else ld.lld, and append -C link-arg=-fuse-ld=<linker>
#                   to RUSTFLAGS (preserving existing flags without duplicating -fuse-ld=).
#   --linker=none   Leave RUSTFLAGS unchanged (default; for jobs such as `lint` that do not link).
#   --threads=<N>   Enable rustc's parallel frontend (-Z threads=<N>, with RUSTC_BOOTSTRAP=1) for
#                   positive integer N (preserving existing RUSTFLAGS without duplicating -Z threads=).
#   --print         Print shell `export ...` lines to stdout (status/warnings go to stderr).
#
# Environment:
#   GITHUB_ENV                When set, appends KEY=VALUE lines for subsequent workflow steps.
#   RUSTFLAGS                 Preserved when --linker=fast or --threads=<N> appends flags.
#   SCCACHE_WEBDAV_ENDPOINT   When non-empty and `sccache` is on PATH, starts the sccache server
#                             and enables RUSTC_WRAPPER=sccache, SCCACHE_IDLE_TIMEOUT=0, and
#                             SCCACHE_IGNORE_SERVER_IO_ERROR=1. Auth vars
#                             (SCCACHE_WEBDAV_USERNAME / SCCACHE_WEBDAV_PASSWORD) are read by
#                             `sccache --start-server` directly from the environment and are
#                             never logged or written to GITHUB_ENV.
set -euo pipefail

linker_mode="none"
rustc_threads=""
print_mode=0

for arg in "$@"; do
  case "$arg" in
    --linker=fast) linker_mode="fast" ;;
    --linker=none) linker_mode="none" ;;
    --threads=*)
      rustc_threads=${arg#--threads=}
      case "$rustc_threads" in
        '' | *[!0-9]*)
          echo "setup-ci-build-env: --threads requires a positive integer (got '$rustc_threads')" >&2
          exit 2
          ;;
      esac
      if [ "$((10#$rustc_threads))" -lt 1 ]; then
        echo "setup-ci-build-env: --threads requires a positive integer (got '$rustc_threads')" >&2
        exit 2
      fi
      ;;
    --print)       print_mode=1 ;;
    -h|--help)
      echo "usage: $0 [--linker=fast|none] [--threads=<N>] [--print]" >&2
      exit 0
      ;;
    *)
      echo "setup-ci-build-env: unknown argument: $arg" >&2
      exit 2
      ;;
  esac
done

log_info() {
  if [ "$print_mode" -eq 1 ]; then
    echo "setup-ci-build-env: $*" >&2
  else
    echo "setup-ci-build-env: $*"
  fi
}

log_warn() {
  echo "setup-ci-build-env: warning: $*" >&2
}

quote_sh() {
  local v=$1 out=""
  while [[ "$v" == *"'"* ]]; do
    out+="${v%%\'*}'\\''"
    v=${v#*\'}
  done
  printf "'%s%s'" "$out" "$v"
}

emit_env() {
  local key=$1 val=$2
  if [ -n "${GITHUB_ENV:-}" ]; then
    if [[ "$val" == *$'\n'* ]]; then
      local delim="__NEKOTERM_ENV_EOF_$$__"
      printf '%s<<%s\n%s\n%s\n' "$key" "$delim" "$val" "$delim" >> "$GITHUB_ENV"
    else
      printf '%s=%s\n' "$key" "$val" >> "$GITHUB_ENV"
    fi
  fi
  if [ "$print_mode" -eq 1 ]; then
    printf 'export %s=%s\n' "$key" "$(quote_sh "$val")"
  fi
}

trim_ws() {
  local s=$1
  s=${s#"${s%%[![:space:]]*}"}
  s=${s%"${s##*[![:space:]]}"}
  printf '%s' "$s"
}

# 1. Linker selection and optional parallel rustc frontend threads.
cur_rf=$(trim_ws "${RUSTFLAGS:-}")
rf_changed=0

if [ "$linker_mode" = "fast" ]; then
  case " $cur_rf " in
    *"-fuse-ld="*)
      log_info "linker: preserving existing -fuse-ld= in RUSTFLAGS"
      ;;
    *)
      linker_flag=""
      linker_name=""
      if command -v mold >/dev/null 2>&1; then
        linker_flag="-C link-arg=-fuse-ld=mold"
        linker_name="mold"
      elif command -v ld.lld >/dev/null 2>&1; then
        linker_flag="-C link-arg=-fuse-ld=lld"
        linker_name="lld"
      fi

      if [ -n "$linker_flag" ]; then
        if [ -n "$cur_rf" ]; then
          cur_rf="$cur_rf $linker_flag"
        else
          cur_rf="$linker_flag"
        fi
        rf_changed=1
        log_info "linker: selected $linker_name"
      else
        log_info "linker: neither mold nor ld.lld found; leaving RUSTFLAGS unchanged"
      fi
      ;;
  esac
fi

if [ -n "$rustc_threads" ]; then
  emit_env "RUSTC_BOOTSTRAP" "1"
  case " $cur_rf " in
    *"-Z threads="* | *"-Zthreads="*)
      log_info "threads: preserving existing -Z threads= in RUSTFLAGS"
      ;;
    *)
      if [ -n "$cur_rf" ]; then
        cur_rf="$cur_rf -Z threads=$rustc_threads"
      else
        cur_rf="-Z threads=$rustc_threads"
      fi
      rf_changed=1
      log_info "threads: enabled -Z threads=$rustc_threads (RUSTC_BOOTSTRAP=1)"
      ;;
  esac
fi

if [ "$rf_changed" -eq 1 ]; then
  emit_env "RUSTFLAGS" "$cur_rf"
fi

# 2. Optional WebDAV sccache activation.
webdav_endpoint=$(trim_ws "${SCCACHE_WEBDAV_ENDPOINT:-}")
if [ -z "$webdav_endpoint" ]; then
  log_info "sccache: disabled (SCCACHE_WEBDAV_ENDPOINT is unset)"
elif ! command -v sccache >/dev/null 2>&1; then
  log_info "sccache: disabled (sccache binary not found on PATH)"
else
  # Start the background server with closed stdio so command substitutions and CI steps
  # cannot hang on inherited daemon file descriptors. Credentials stay in the process
  # environment and are never echoed or written to GITHUB_ENV.
  if SCCACHE_IDLE_TIMEOUT=0 SCCACHE_WEBDAV_ENDPOINT="$webdav_endpoint" sccache --start-server </dev/null >/dev/null 2>&1; then
    sccache --zero-stats </dev/null >/dev/null 2>&1 || true
    emit_env "RUSTC_WRAPPER" "sccache"
    emit_env "SCCACHE_IDLE_TIMEOUT" "0"
    emit_env "SCCACHE_IGNORE_SERVER_IO_ERROR" "1"
    log_info "sccache: enabled (WebDAV backend)"
  else
    log_warn "sccache --start-server failed; continuing without sccache"
  fi
fi
