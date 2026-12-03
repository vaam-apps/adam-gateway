#!/usr/bin/env bash
# Shared by the scripts in tools/ci. Sourced, never run.

# A heading in the log (a folded group on GitHub Actions).
step() {
  if [ -n "${GITHUB_ACTIONS:-}" ]; then echo "::group::$*"; else echo "==> $*"; fi
}
endstep() {
  if [ -n "${GITHUB_ACTIONS:-}" ]; then echo "::endgroup::"; fi
}

# The command exists, or stop with `hint`.
need() {
  command -v "$1" >/dev/null 2>&1 || { echo "$1 is not installed. $2" >&2; exit 1; }
}

# The command exists.
have() {
  command -v "$1" >/dev/null 2>&1
}
