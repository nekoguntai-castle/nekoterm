#!/usr/bin/env bash
# Deepen a shallow checkout (`fetch-depth: 1`) just enough to compute `git merge-base <target> HEAD`.
# Always deepens the actual local HEAD commit SHA (`git rev-parse HEAD`), never remote `HEAD`,
# and falls back to plain (unfiltered) fetches if the remote rejects `--filter=blob:none`.
#
# Usage:
#   scripts/ci/fetch-merge-base.sh <target-commit-or-ref> [<remote-refspec>]
# Example:
#   scripts/ci/fetch-merge-base.sh "$BASE_SHA"
#   scripts/ci/fetch-merge-base.sh origin/main +refs/heads/main:refs/remotes/origin/main
set -euo pipefail

if [ "$#" -lt 1 ] || [ "$#" -gt 2 ]; then
  echo "usage: $0 <target-commit-or-ref> [<remote-refspec>]" >&2
  exit 2
fi

target=$1
refspec=${2:-$1}
head_sha=$(git rev-parse HEAD)

fetch_shallow() {
  git fetch --filter=blob:none --no-tags "$@" 2>/dev/null \
    || git fetch --no-tags "$@" 2>/dev/null \
    || true
}

for depth in 50 200; do
  fetch_shallow --depth="$depth" origin "$refspec"
  fetch_shallow --depth="$depth" origin "$head_sha"
  if git merge-base "$target" HEAD >/dev/null 2>&1; then
    exit 0
  fi
done

if [ -f "$(git rev-parse --git-path shallow)" ]; then
  fetch_shallow --unshallow origin "$head_sha"
fi
fetch_shallow origin "$refspec"
fetch_shallow origin "$head_sha"
