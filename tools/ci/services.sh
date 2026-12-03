#!/usr/bin/env bash
# The Redis servers the tests use: one server, and a three-node cluster for the cluster suites.
#
#   tools/ci/services.sh up local      redis-server processes on this machine (needs redis-server and redis-cli)
#   tools/ci/services.sh up docker     the three cluster nodes as containers on the host network (CI's `rust` job
#                                      already has the single server as a `services:` container on 6379)
#   tools/ci/services.sh env           the variables the tests read
#   tools/ci/services.sh down
#
# State and logs of the `local` mode live under $TMPDIR/adam-gateway-ci.
set -euo pipefail

cmd=${1:?up, env or down}
mode=${2:-local}
state="${TMPDIR:-/tmp}/adam-gateway-ci"
ports=(7001 7002 7003)

wait_for() {
  local what=$1
  shift
  for _ in $(seq 1 30); do
    if "$@" >/dev/null 2>&1; then return 0; fi
    sleep 1
  done
  echo "$what did not become ready" >&2
  return 1
}

# `cluster_create COMMAND...`: COMMAND runs redis-cli (`env` on this machine, `docker exec <node>` in a container).
cluster_create() {
  "$@" redis-cli --cluster create 127.0.0.1:7001 127.0.0.1:7002 127.0.0.1:7003 --cluster-replicas 0 --cluster-yes >/dev/null
  wait_for "the Redis cluster" sh -c "$* redis-cli -h 127.0.0.1 -p 7001 cluster info | grep -q cluster_state:ok"
}

case "$cmd" in
  env)
    # A Redis test that cannot reach its server fails instead of skipping.
    echo "ANOTHER_TEST_REQUIRE_REDIS=1"
    echo "ANOTHER_TEST_REDIS_URL=redis://127.0.0.1:6379/"
    echo "ANOTHER_TEST_REDIS_CLUSTER_URL=redis://127.0.0.1:7001/"
    ;;
  down)
    if [ -d "$state" ]; then
      redis-cli -h 127.0.0.1 -p 6379 shutdown nosave >/dev/null 2>&1 || true
      for port in "${ports[@]}"; do redis-cli -h 127.0.0.1 -p "$port" shutdown nosave >/dev/null 2>&1 || true; done
      rm -rf "$state"
    fi
    if command -v docker >/dev/null 2>&1; then
      for port in "${ports[@]}"; do docker rm --force "adam-gateway-ci-redis-$port" >/dev/null 2>&1 || true; done
    fi
    ;;
  up)
    "$0" down
    case "$mode" in
      local)
        mkdir -p "$state"
        if ! redis-cli -h 127.0.0.1 -p 6379 ping >/dev/null 2>&1; then
          redis-server --port 6379 --daemonize yes --save '' --appendonly no --logfile "$state/redis-6379.log"
        fi
        wait_for Redis redis-cli -h 127.0.0.1 -p 6379 ping
        for port in "${ports[@]}"; do
          mkdir -p "$state/redis-$port"
          redis-server --port "$port" --dir "$state/redis-$port" --cluster-enabled yes --cluster-config-file nodes.conf \
            --daemonize yes --save '' --appendonly no --logfile "$state/redis-$port.log"
        done
        for port in "${ports[@]}"; do wait_for "Redis $port" redis-cli -h 127.0.0.1 -p "$port" ping; done
        cluster_create env
        ;;
      docker)
        for port in "${ports[@]}"; do
          docker run --detach --name "adam-gateway-ci-redis-$port" --network host docker.io/library/redis:7-alpine \
            redis-server --port "$port" --cluster-enabled yes --cluster-config-file nodes.conf --save '' --appendonly no >/dev/null
        done
        for port in "${ports[@]}"; do wait_for "Redis $port" docker exec "adam-gateway-ci-redis-$port" redis-cli -p "$port" ping; done
        cluster_create docker exec adam-gateway-ci-redis-7001
        ;;
      *) echo "unknown mode: $mode (local or docker)" >&2; exit 2 ;;
    esac
    echo "Redis and a Redis cluster are up ($mode)"
    ;;
  *) echo "unknown command: $cmd (up, env or down)" >&2; exit 2 ;;
esac
