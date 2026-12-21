#!/bin/sh

set -e

repository=raviqqe/muffy
image=ghcr.io/$repository
digest=$(docker buildx imagetools inspect --format '{{.Manifest.Digest}}' $image:$VERSION)
commit=$(gh api repos/$repository/commits/refs/tags/v$VERSION --jq .sha)

gh attestation verify oci://$image@$digest \
  --deny-self-hosted-runners \
  --repo $repository \
  --signer-workflow $repository/.github/workflows/release.yaml \
  --source-digest $commit \
  --source-ref refs/heads/main

echo image=$image@$digest >>$GITHUB_OUTPUT
