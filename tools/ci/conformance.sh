#!/usr/bin/env bash
# CI's `conformance` job: OpenAI's own Python and JavaScript SDKs call the gateway's Responses API and its legacy Chat Completions
# front door (docs/conformance.md).
#
# It builds the gateway, starts it with conformance/gateway.yaml in front of a fake upstream (conformance/fake_upstream.py), and
# runs conformance/python and conformance/js against it. Each SDK is installed at the exact version its requirements file pins.
# Needs cargo, python3 (3.10 or newer, with venv), node (22 or newer) and npm.
#
#   tools/ci/conformance.sh [python|js]     one SDK only (default: both)
set -euo pipefail
cd "$(dirname "$0")/../.."
source tools/ci/lib.sh

only=${1:-both}
case "$only" in both | python | js) ;; *) echo "usage: conformance.sh [python|js]" >&2; exit 2 ;; esac
need cargo "Install the Rust toolchain."
need python3 "Install Python 3.10 or newer."
[ "$only" = python ] || need node "Install Node 22 or newer."
[ "$only" = python ] || need npm "Install Node 22 or newer."

work=$(mktemp -d)
pids=()
cleanup() {
  for pid in "${pids[@]:-}"; do [ -n "$pid" ] && kill "$pid" 2>/dev/null || true; done
  rm -rf "$work"
}
trap cleanup EXIT

step "build the gateway"
cargo build -p adam-gateway --locked
target=${CARGO_TARGET_DIR:-target}
binary="$target/debug/adam-gateway"
[ -x "$binary" ] || { echo "conformance.sh: $binary was not built" >&2; exit 1; }
endstep

step "start the fake upstream and the gateway"
python3 conformance/fake_upstream.py "$work/upstream.port" >"$work/upstream.log" 2>&1 &
pids+=($!)
for _ in $(seq 1 50); do [ -s "$work/upstream.port" ] && break; sleep 0.1; done
[ -s "$work/upstream.port" ] || { echo "the fake upstream did not start" >&2; cat "$work/upstream.log" >&2; exit 1; }
upstream_port=$(cat "$work/upstream.port")
gateway_port=$(python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')
sed -e "s|@GATEWAY_PORT@|$gateway_port|g" -e "s|@UPSTREAM_PORT@|$upstream_port|g" -e "s|@WORK@|$work|g" \
  conformance/gateway.yaml >"$work/gateway.yaml"
"$binary" --config "$work/gateway.yaml" >"$work/gateway.log" 2>&1 &
pids+=($!)
for _ in $(seq 1 100); do
  python3 - "$gateway_port" <<'PY' && break || sleep 0.1
import sys, urllib.request
urllib.request.urlopen(f"http://127.0.0.1:{sys.argv[1]}/readyz", timeout=1)
PY
done
if ! python3 -c "import sys, urllib.request; urllib.request.urlopen('http://127.0.0.1:$gateway_port/readyz', timeout=1)"; then
  echo "the gateway did not become ready:" >&2
  tail -50 "$work/gateway.log" >&2
  exit 1
fi
endstep

export GATEWAY_URL="http://127.0.0.1:$gateway_port"
export UPSTREAM_URL="http://127.0.0.1:$upstream_port"
status=0

if [ "$only" != js ]; then
  step "OpenAI Python SDK"
  python3 -m venv "$work/venv"
  "$work/venv/bin/python" -m pip install --quiet --disable-pip-version-check -r conformance/python/requirements.txt
  "$work/venv/bin/python" -m pip freeze | grep -i -E '^(openai|websockets)=='
  "$work/venv/bin/python" -I -m unittest discover -v -s conformance/python -p 'test_*.py' || status=1
  endstep
fi

if [ "$only" != python ]; then
  step "OpenAI JavaScript SDK"
  cp conformance/js/package.json conformance/js/package-lock.json "$work/"
  (cd "$work" && npm ci --silent --no-audit --no-fund && npm ls openai ws --depth=0)
  # The tests are run from the repository, the SDK is found beside them: link the installed modules.
  ln -s "$work/node_modules" conformance/js/node_modules
  node --test --test-reporter=spec conformance/js/responses.test.mjs conformance/js/chat_completions.test.mjs || status=1
  rm -f conformance/js/node_modules
  endstep
fi

step "usage facts"
# Every model call was metered once, as `responses`, `compact` or `chat_completions_legacy`; a read, a cancel, a count and a refusal
# were not.
python3 - "$work/usage.jsonl" "$only" <<'PY' || status=1
import collections, json, sys
path, only = sys.argv[1], sys.argv[2]
events = [json.loads(line) for line in open(path) if line.strip()]
count = collections.Counter(event["operation"] for event in events)
print("usage events:", dict(count))
sdks = 2 if only == "both" else 1
assert set(count) <= {"responses", "compact", "chat_completions_legacy"}, f"an unexpected operation: {set(count)}"
assert count["responses"] >= 6 * sdks, "model calls were not metered"
assert count["compact"] == 2 * sdks, f"expected {2 * sdks} compact calls, saw {count['compact']}"
# Per SDK: whole and streamed on two upstreams (4), a tool call whole and streamed and its round trip (3), reasoning (1) = 8.
assert count["chat_completions_legacy"] == 8 * sdks, f"expected {8 * sdks} legacy chat calls, saw {count['chat_completions_legacy']}"
PY
endstep

if [ "$status" != 0 ]; then
  echo "--- gateway log (tail)" >&2
  tail -40 "$work/gateway.log" >&2
fi
exit "$status"
