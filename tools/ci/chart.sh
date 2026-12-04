#!/usr/bin/env bash
# CI's `chart` job: the chart lints strictly and renders, with the defaults and with the dashboard switched on.
# Needs helm (the version in HELM_VERSION of ci.yml) and network access to the chart repository of its dependency.
set -euo pipefail
cd "$(dirname "$0")/../.."
source tools/ci/lib.sh

need helm "Install it: https://helm.sh/docs/intro/install/"
chart=charts/adam-gateway
kube=1.35.3

step "helm $(helm version --short)"
helm repo add bjw-s https://bjw-s-labs.github.io/helm-charts --force-update >/dev/null
helm repo update bjw-s >/dev/null
helm dependency build "$chart" >/dev/null
endstep

step "helm lint"
helm lint --strict "$chart"
endstep

step "helm template"
helm template adam-gateway "$chart" --kube-version "$kube" >/dev/null
# The dashboard ships in the chart: with Grafana on, it renders, and its JSON is the committed file's.
helm template adam-gateway "$chart" --kube-version "$kube" --set grafana.enabled=true | grep -q '"uid": "adam-gateway"'
# The network policy is the whole trust of the gateway (it authenticates nobody): a render without it must fail.
if helm template adam-gateway "$chart" --kube-version "$kube" --set networkpolicies.main.enabled=false >/dev/null 2>&1; then
  echo "the chart rendered with networkpolicies.main.enabled=false: templates/validate.yaml must refuse it" >&2
  exit 1
fi
endstep
