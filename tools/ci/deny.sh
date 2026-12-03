#!/usr/bin/env bash
# CI's `deny` job: cargo-deny's four checks (advisories, bans, licenses, sources) over the workspace, with deny.toml.
set -euo pipefail
cd "$(dirname "$0")/../.."
source tools/ci/lib.sh

need cargo-deny "Install it with: cargo install --locked cargo-deny"
step "cargo deny"
cargo deny --version
cargo deny check
endstep
