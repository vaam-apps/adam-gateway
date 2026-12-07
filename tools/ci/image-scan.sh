#!/usr/bin/env bash
# CI's image scan: Trivy on the built image, before anything is pushed. A fixable HIGH or CRITICAL finding fails the run.
#
#   tools/ci/image-scan.sh IMAGE.tar   an image saved with `docker save`
#   tools/ci/image-scan.sh REF         an image Trivy can pull anonymously, for example a published one
#
# Trivy is the pinned release binary, checked against the release's sha256, and not a third-party action. The table is
# printed and, on GitHub Actions, written to the job summary. Change the pin here only: ci.yml and release.yml call this script.
set -euo pipefail
cd "$(dirname "$0")/../.."
source tools/ci/lib.sh

TRIVY_VERSION=0.70.0
# The linux-amd64 archive's sha256, from the release's trivy_${TRIVY_VERSION}_checksums.txt.
TRIVY_SHA256=8b4376d5d6befe5c24d503f10ff136d9e0c49f9127a4279fd110b727929a5aa9

target=${1:?usage: tools/ci/image-scan.sh IMAGE.tar|REF}

install_trivy() {
  if have trivy && [ "$(trivy --version | sed -n 1p)" = "Version: ${TRIVY_VERSION}" ]; then
    return
  fi
  if [ "$(uname -s)-$(uname -m)" != Linux-x86_64 ]; then
    echo "Install Trivy ${TRIVY_VERSION} (https://trivy.dev), or run this on linux-amd64." >&2
    exit 1
  fi
  need curl "Install curl."
  local dir="${RUNNER_TEMP:-${TMPDIR:-/tmp}}/trivy-${TRIVY_VERSION}"
  mkdir -p "${dir}"
  curl -sSfL -o "${dir}/trivy.tar.gz" \
    "https://github.com/aquasecurity/trivy/releases/download/v${TRIVY_VERSION}/trivy_${TRIVY_VERSION}_Linux-64bit.tar.gz"
  echo "${TRIVY_SHA256}  ${dir}/trivy.tar.gz" | sha256sum -c -
  tar -xzf "${dir}/trivy.tar.gz" -C "${dir}" trivy
  export PATH="${dir}:${PATH}"
}

step "Install Trivy ${TRIVY_VERSION}"
install_trivy
endstep

args=(image --skip-version-check --scanners vuln --ignore-unfixed --severity HIGH,CRITICAL --exit-code 1 --format table)
case "${target}" in
  *.tar) args+=(--input "${target}") ;;
  *) args+=("${target}") ;;
esac

step "Trivy: fixable HIGH and CRITICAL vulnerabilities in ${target##*/}"
report="$(mktemp)"
status=0
trivy "${args[@]}" --output "${report}" || status=$?
cat "${report}"
if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
  {
    echo "### Trivy ${TRIVY_VERSION}: fixable HIGH and CRITICAL vulnerabilities"
    echo
    if [ "${status}" -eq 0 ]; then echo "None found."; else echo "The scan failed (exit ${status})."; fi
    echo
    echo '```text'
    cat "${report}"
    echo '```'
  } >> "${GITHUB_STEP_SUMMARY}"
fi
endstep
exit "${status}"
