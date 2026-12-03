#!/usr/bin/env bash
# The chart a release publishes: a copy of charts/adam-gateway whose values pin the released image by tag AND digest,
# linted and rendered, with every image in the render being exactly `<image>:<version>@<digest>`. The chart in git is
# not touched; it leaves the digest empty (`digest: "" # x-release-digest`), since it cannot know it.
#
#   tools/ci/pin-chart.sh VERSION DIGEST OUT
#
# Leaves the pinned copy at OUT/adam-gateway, its dependencies built. The release job packages that copy. Needs helm.
set -euo pipefail
cd "$(dirname "$0")/../.."
source tools/ci/lib.sh

version=${1:?VERSION}
digest=${2:?DIGEST}
out=${3:?OUT}
component=adam-gateway
chart="charts/$component"
image="ghcr.io/vaam-apps/adam-gateway"

need helm "Install it: https://helm.sh/docs/intro/install/"
[[ "$digest" =~ ^sha256:[0-9a-f]{64}$ ]] || { echo "pin-chart.sh: $digest is not sha256:<64 hex>" >&2; exit 1; }
grep -qxE " +version: \"${version//./\\.}\" # x-release-please-version" "$chart/values.yaml" \
  || { echo "pin-chart.sh: $chart/values.yaml's image version is not $version" >&2; exit 1; }

copy="$out/$component"
rm -rf "$copy"
mkdir -p "$out"
cp -R "$chart" "$copy"
rm -rf "$copy/charts" "$copy/Chart.lock"
sed -i -E "s|^( +)digest: \"\" # x-release-digest\$|\\1digest: \"$digest\" # x-release-digest|" "$copy/values.yaml"
[ "$(grep -c "digest: \"$digest\" # x-release-digest" "$copy/values.yaml")" = 1 ] \
  || { echo "pin-chart.sh: could not pin the digest in $chart/values.yaml (no single empty x-release-digest line)" >&2; exit 1; }

helm repo add bjw-s https://bjw-s-labs.github.io/helm-charts --force-update >/dev/null
helm dependency build "$copy" >/dev/null
helm lint --strict "$copy" >/dev/null
render=$(helm template "$component" "$copy" --kube-version 1.35.3)
images=$(grep -oE "image: \"?${image}[^\" ]*" <<<"$render" | sed -E 's/^image: "?//' | sort -u)
if [ "$images" != "$image:$version@$digest" ]; then
  echo "pin-chart.sh: the render of the pinned $chart names, for $image:" >&2
  echo "${images:-  nothing}" >&2
  echo "instead of exactly $image:$version@$digest" >&2
  exit 1
fi
echo "ok: $component $version pins $image:$version@$digest"
