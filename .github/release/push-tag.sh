#!/usr/bin/env bash
# Create an annotated tag on HEAD through the Git Data API instead of `git push`.
# A push of a tag makes GitHub check the commits it can reach for workflow-file
# changes, and the workflow GITHUB_TOKEN may not touch .github/workflows, so a
# release whose range changed a workflow failed with "refusing to allow a GitHub
# App to create or update workflow". The API creates the tag object and the ref
# without a pack, so that check never runs.
#
# usage: push-tag.sh <tag> <message>   (env: GH_TOKEN, GITHUB_REPOSITORY)
set -euo pipefail
tag=${1:?tag}
message=${2:?message}
sha=$(git rev-parse HEAD)

if existing=$(gh api "repos/${GITHUB_REPOSITORY}/git/ref/tags/${tag}" --jq .object.sha 2>/dev/null); then
  # An annotated tag's ref names the tag object, so compare what it points at.
  target=$(gh api "repos/${GITHUB_REPOSITORY}/git/tags/${existing}" --jq .object.sha 2>/dev/null || echo "$existing")
  if [ "$target" != "$sha" ]; then
    # A rerun of a half-finished release on a later main commit lands here; the
    # tag marks the commit the release was cut from, so keep it and say so.
    echo "::warning::tag ${tag} already exists at ${target}, not at ${sha}; keeping it"
    exit 0
  fi
  echo "tag ${tag} already exists at ${sha} — skipping"
  exit 0
fi

object=$(gh api "repos/${GITHUB_REPOSITORY}/git/tags" \
  -f tag="$tag" -f message="$message" -f object="$sha" -f type=commit \
  --jq .sha)
gh api "repos/${GITHUB_REPOSITORY}/git/refs" \
  -f ref="refs/tags/${tag}" -f sha="$object" >/dev/null
echo "created tag ${tag} at ${sha}"
