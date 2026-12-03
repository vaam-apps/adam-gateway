#!/usr/bin/env bash
# Everything CI runs on a pull request, on this machine's tools: `just check`.
#
#   tools/ci/check.sh              fmt, clippy and tests (tools/ci/rust.sh), then cargo-deny and the chart checks
#                                  when cargo-deny and helm are installed
#   tools/ci/check.sh --container  the same inside the toolchain image of the Dockerfile (Docker or podman)
set -euo pipefail
cd "$(dirname "$0")/../.."
source tools/ci/lib.sh

if [ "${1:-}" = --container ]; then
  engine=${CONTAINER_ENGINE:-docker}
  need "$engine" "Install Docker or podman, or set CONTAINER_ENGINE."
  image=docker.io/library/rust:1.98.1-bookworm
  # Redis comes from the distribution here; the tests start their own servers (CI_SERVICES=local).
  exec "$engine" run --rm -v "$PWD:/work" -w /work -e CARGO_TARGET_DIR=/work/target/in-container "$image" bash -c \
    'apt-get update -qq && apt-get install -y -qq redis-server cmake >/dev/null && rustup component add clippy rustfmt && tools/ci/check.sh'
fi

tools/ci/rust.sh

if have cargo-deny; then tools/ci/deny.sh; else echo "skipped cargo-deny: not installed (cargo install --locked cargo-deny)"; fi
if have helm; then tools/ci/chart.sh; else echo "skipped the chart checks: helm is not installed"; fi
echo "check: ok"
