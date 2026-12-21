#!/bin/sh

set -e

[ $# -eq 1 ]

version=$1
repository=raviqqe/muffy
image=ghcr.io/$repository
digest=$(docker buildx imagetools inspect --format '{{.Manifest.Digest}}' $image:$version)
commit=$(gh api repos/$repository/commits/refs/tags/v$version --jq .sha)

gh attestation verify oci://$image@$digest \
  --deny-self-hosted-runners \
  --repo $repository \
  --signer-workflow $repository/.github/workflows/release.yaml \
  --source-digest $commit \
  --source-ref refs/heads/main

echo image=$image@$digest >>$GITHUB_OUTPUT
