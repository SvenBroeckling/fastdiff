#!/bin/bash
# Build a ci/*.Dockerfile and copy the image's /out directory to <dest>.
# Works with the plain docker builder (no buildx needed).
#   ci/build-artifacts.sh <dockerfile> <dest> [docker build args...]
set -euo pipefail
df=${1:?dockerfile}; dest=${2:?dest dir}; shift 2
tag="fastdiff-ci-$(basename "$df" .Dockerfile)-$$"
docker build -f "$df" -t "$tag" "$@" .
cid=$(docker create "$tag" /bin/true)
trap 'docker rm -f "$cid" >/dev/null; docker rmi "$tag" >/dev/null || true' EXIT
mkdir -p "$dest"
docker cp "$cid:/out/." "$dest/"
ls -la "$dest"
