#!/usr/bin/env bash
# Package the chart and push it to an OCI registry, then check that the
# version resolves there (#296).
#
# Helm >= 3.19 pushes the manifest by digest and then tags it, which first
# reads back the manifest it just pushed. Registries can still answer 404 at
# that moment (GHCR on the first v0.1.0 tag: `failed to perform "Tag" on
# destination: sha256:...: not found`; Quay in helm/helm#31348). Pushing
# again is idempotent, so the push is retried with backoff, and the last try
# is repeated with --debug for diagnosis.
#
# Usage: push-chart.sh <chart dir> <version> <oci://registry/namespace> [helm args...]
#   e.g. push-chart.sh deploy/helm/ledge 0.1.0 oci://ghcr.io/guarapiche-labs/charts
# Extra args (e.g. --plain-http for a local test registry) go to helm push
# and to the check. PUSH_ATTEMPTS (default 5) and PUSH_DELAY (seconds, default
# 10; the n-th retry waits n times that) tune the retries.
set -euo pipefail

if [ "$#" -lt 3 ]; then
  echo "usage: $0 <chart dir> <version> <oci://registry/namespace> [helm args...]" >&2
  exit 2
fi
chart=$1 version=$2 dest=$3
shift 3
attempts=${PUSH_ATTEMPTS:-5}
delay=${PUSH_DELAY:-10}

name=$(awk '$1 == "name:" { print $2; exit }' "$chart/Chart.yaml")
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
helm package "$chart" --version "$version" --app-version "$version" --destination "$work"
pkg="$work/$name-$version.tgz"

# Retry `$@` up to $attempts times; the last failure is repeated with --debug.
retry() {
  local i
  for ((i = 1; i <= attempts; i++)); do
    if "$@"; then
      return 0
    fi
    if ((i < attempts)); then
      echo "::warning::'$1 $2' failed (attempt $i of $attempts); retrying in $((i * delay)) s"
      sleep $((i * delay))
    fi
  done
  echo "::error::'$1 $2' failed $attempts times; once more with --debug:"
  "$@" --debug || true
  return 1
}

retry helm push "$pkg" "$dest" "$@"
# The tag must resolve: a push that "succeeded" but left no tag would only
# show up later, as a missing chart on Artifact Hub.
retry helm show chart "$dest/$name" --version "$version" "$@" >/dev/null
echo "Pushed and verified: ${dest#oci://}/$name:$version"
