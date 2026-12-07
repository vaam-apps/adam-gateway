# The checks CI runs, runnable before you push. CI calls the same scripts (tools/ci/), so a pass
# here is a pass there. `just` lists the recipes; https://just.systems installs just.

# List the recipes.
default:
    @just --list --unsorted

# Everything CI runs on a pull request, on this machine's tools: fmt, clippy, the tests, cargo-deny and helm lint when installed.
check:
    tools/ci/check.sh

# The same, inside a Rust container (Docker or podman).
check-in-container:
    tools/ci/check.sh --container

# fmt, clippy and every test, with Redis and a Redis cluster started as local processes.
rust:
    tools/ci/rust.sh

# cargo deny: advisories, bans, licenses, sources.
deny:
    tools/ci/deny.sh

# The chart lints and renders.
chart:
    tools/ci/chart.sh

# Trivy on an image saved with `docker save`, or on a published reference: a fixable HIGH or CRITICAL finding fails.
image-scan target:
    tools/ci/image-scan.sh {{target}}

# Start Redis and a Redis cluster for running tests by hand; `just services-down` stops them.
services-up:
    tools/ci/services.sh up local
    @echo "Then:"; tools/ci/services.sh env | sed 's/^/  export /'

# Stop the test servers.
services-down:
    tools/ci/services.sh down

# OpenAI's Python and JavaScript SDKs against the gateway (needs python3 and node 22); `just conformance python` runs one.
conformance *args:
    tools/ci/conformance.sh {{args}}
