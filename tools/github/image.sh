#!/bin/sh

set -e

repository=raviqqe/muffy
image=ghcr.io/$repository
digest=$(docker buildx imagetools inspect --format '{{.Manifest.Digest}}' $image:$VERSION)

gh attestation verify oci://$image@$digest \
  --deny-self-hosted-runners \
  --repo $repository \
  --signer-workflow $repository/.github/workflows/release.yaml \
  --source-ref refs/heads/main

echo image=$image@$digest >>$GITHUB_OUTPUT
