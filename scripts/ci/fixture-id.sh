# Sourced by scripts/ci/ssh-tests.sh and telnet-tests.sh (not run on its own).
#
# Two CI runs (or two jobs of one run) on the same runner must not share fixture containers or
# volumes: one run's `fixture.sh stop` would remove the other's containers mid-test. When the CI
# system names the run and the job (GITHUB_RUN_ID / GITHUB_JOB, which Forgejo Actions sets too),
# build NEKOTERM_FIXTURE_ID from them: the fixture scripts put it into every container name and
# label, and docker-publish-all.sh into the names and labels of the volumes it creates. Without
# those variables (a local run) nothing is set, and the fixture falls back to the id it derives
# from the checkout path, as before. An id the caller already set is kept.
#
# The id is `<readable part>-<8 hex of a hash of the full, untruncated name>`. The readable part is
# lower-cased, reduced to [a-z0-9-] and cut to fit a container name, which makes two long job names
# (or "My Job" and "my-job") look alike; the hash is taken over the whole raw text, so they still
# differ. A matrix / job index is part of both when the workflow provides one: set
# NEKOTERM_CI_MATRIX (for example `${{ strategy.job-index }}` or the matrix values) or the runner's
# own GITHUB_JOB_INDEX / MATRIX_INDEX.
if [ -z "${NEKOTERM_FIXTURE_ID:-}" ] && [ -n "${GITHUB_RUN_ID:-}" ]; then
  _matrix="${NEKOTERM_CI_MATRIX:-${GITHUB_JOB_INDEX:-${MATRIX_INDEX:-}}}"
  _raw="ci-${GITHUB_RUN_ID}-${GITHUB_RUN_ATTEMPT:-1}${_matrix:+-m${_matrix}}-${GITHUB_JOB:-job}"
  if command -v sha256sum >/dev/null 2>&1; then
    _hash=$(printf %s "$_raw" | sha256sum | cut -c1-8)
  else
    _hash=$(printf %s "$_raw" | shasum -a 256 | cut -c1-8)
  fi
  _fid=$(printf %s "$_raw" | tr 'A-Z' 'a-z' | tr -c 'a-z0-9-' '-' | cut -c1-31)
  export NEKOTERM_FIXTURE_ID="${_fid}-${_hash}"
  unset _fid _raw _hash _matrix
fi

# Remove the volumes docker-publish-all.sh made for this run: exactly this run's when it has an id,
# every CI-labelled one otherwise (the fallback name is shared by definition).
remove_fixture_volumes() {
  local label=nekoterm-ci=1
  [ -z "${NEKOTERM_FIXTURE_ID:-}" ] || label=nekoterm-ci-run=$NEKOTERM_FIXTURE_ID
  docker volume ls -q --filter "label=$label" | xargs -r docker volume rm -f >/dev/null 2>&1 || true
}
