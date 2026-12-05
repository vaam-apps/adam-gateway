#!/usr/bin/env bash
# CI's `rust` job: fmt, clippy and the tests of the whole workspace.
#
# The tests need Redis (the signed-request store, the rate limits) and a three-node Redis cluster for the cluster suites.
# They fail loudly, instead of skipping, when ANOTHER_TEST_REQUIRE_REDIS is set and no server answers, so a green run has
# run them. Where the servers come from is CI_SERVICES:
#
#   local      (default) this script starts redis-server processes on this machine and stops them at the end
#   external   the servers are up already and the ANOTHER_TEST_* variables name them (CI: Redis is a `services:`
#              container on 6379, the cluster is started here as containers)
#
# The tests read ADR-0033 and ADR-0034 reference vectors, and the signed-body vectors copied from the stream codec, in docs/adr/vectors: they must stay byte-identical.
set -euo pipefail
cd "$(dirname "$0")/../.."
source tools/ci/lib.sh

mode=${CI_SERVICES:-local}
case "$mode" in
  local)
    need redis-server "Install Redis 7, or set CI_SERVICES=external and name a server in ANOTHER_TEST_REDIS_URL."
    trap 'tools/ci/services.sh down' EXIT
    step "Redis and a Redis cluster (local)"
    tools/ci/services.sh up local
    endstep
    ;;
  external)
    : "${ANOTHER_TEST_REDIS_URL:?CI_SERVICES=external needs ANOTHER_TEST_REDIS_URL}"
    if [ -z "${ANOTHER_TEST_REDIS_CLUSTER_URL:-}" ]; then
      trap 'tools/ci/services.sh down' EXIT
      step "Redis cluster (docker)"
      tools/ci/services.sh up docker
      endstep
      export ANOTHER_TEST_REDIS_CLUSTER_URL=redis://127.0.0.1:7001/
    fi
    ;;
  *) echo "unknown CI_SERVICES: $mode (local or external)" >&2; exit 2 ;;
esac
if [ "$mode" = local ]; then
  while IFS= read -r line; do export "${line?}"; done < <(tools/ci/services.sh env)
else
  export ANOTHER_TEST_REQUIRE_REDIS=1
fi

step "cargo fmt"
cargo fmt --all -- --check
endstep
step "cargo clippy"
cargo clippy --workspace --locked --all-targets -- -D warnings
endstep
step "cargo test"
cargo test --workspace --locked
endstep
