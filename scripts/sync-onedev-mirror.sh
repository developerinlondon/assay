#!/usr/bin/env bash
# Sync main and tags from GitHub (primary) to the OneDev mirror.
# OneDev main requires a pull request with a passing build, so this
# pushes a mirror branch, opens a pull request via the OneDev API,
# waits for the build, merges, and verifies the mirror matches.
# Token: OpenBao platform/agentgit/deepbrain-oss/assay#api-token via bao-kv.
set -euo pipefail
umask 007

REPO="${ASSAY_CLONE:-/home/eda/code/nsm-oss/assay}"
ONDEV_API="${ONDEV_API:-https://agentgit.org/api}"
ONDEV_PROJECT_PATH="${ONDEV_PROJECT_PATH:-deepbrain-oss/assay}"
SYNC_TIMEOUT="${SYNC_TIMEOUT:-900}"
LOCK="/tmp/assay-onedev-mirror.lock"

log() { printf '%s sync-onedev-mirror: %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$*"; }

exec 9>"$LOCK"
if ! flock -n 9; then
  log "another sync is already running; exiting"
  exit 0
fi

cd "$REPO"
git fetch --quiet origin --tags
git fetch --quiet mirror

SRC="$(git rev-parse origin/main)"
DST="$(git rev-parse mirror/main)"
log "github main=$SRC onedev main=$DST"

TOKEN="$(~/.local/bin/bao-kv get platform/agentgit/deepbrain-oss/assay api-token | tr -d '\r\n')"
if [ -z "$TOKEN" ]; then
  log "no OneDev API token in OpenBao (platform/agentgit/deepbrain-oss/assay#api-token)"
  exit 1
fi

api() {
  local method="$1" path="$2" body="${3:-}"
  if [ -n "$body" ]; then
    printf 'header = "Authorization: Bearer %s"\nheader = "Content-Type: application/json"\n' "$TOKEN" \
      | curl -sS -m 30 --config - -X "$method" --data-binary @<(printf '%s' "$body") "$ONDEV_API$path"
  else
    printf 'header = "Authorization: Bearer %s"\n' "$TOKEN" \
      | curl -sS -m 30 --config - -X "$method" "$ONDEV_API$path"
  fi
}

PID="${ONDEV_PROJECT_ID:-}"
if [ -z "$PID" ]; then
  PID="$(api GET "/projects/$(printf '%s' "$ONDEV_PROJECT_PATH" | sed 's|/|%2F|g')" | jq -r '.id // empty')"
fi
if [ -z "$PID" ]; then
  log "could not resolve OneDev project id for $ONDEV_PROJECT_PATH"
  exit 1
fi
log "onedev project id=$PID"

sync_tags() {
  git push --quiet mirror --tags 2>/dev/null || log "warning: tag push reported errors (existing tags are skipped by git)"
}

if [ "$SRC" = "$DST" ]; then
  sync_tags
  log "already in sync; tags pushed"
  exit 0
fi

BR="mirror/main-$(date -u +%Y%m%d%H%M%S)-${SRC:0:8}"
log "pushing $BR from $SRC"
git push --quiet mirror "$SRC:refs/heads/$BR"
sync_tags

TITLE="mirror: sync main ${SRC:0:8}"
DESC="Automated mirror sync from the GitHub primary. Source commit $SRC. Do not edit; this pull request is created by scripts/sync-onedev-mirror.sh."
CREATE_BODY="$(jq -nc --arg t "$TITLE" --arg d "$DESC" --arg b "$BR" \
  '{title: $t, description: $d, sourceBranch: $b, targetBranch: "main"}')"
RESP="$(api POST "/projects/$PID/pulls" "$CREATE_BODY")"
NUM="$(printf '%s' "$RESP" | jq -r '.number // empty')"
if [ -z "$NUM" ]; then
  log "pull request create failed: $RESP"
  NUM="$(api GET "/projects/$PID/pulls?status=OPEN" \
    | jq -r --arg b "$BR" '.[] | select(.sourceBranch == $b) | .number' | head -n1)"
fi
if [ -z "$NUM" ]; then
  log "no pull request number available; leaving branch $BR for inspection"
  exit 1
fi
log "pull request #$NUM opened for $BR"

deadline=$((SECONDS + SYNC_TIMEOUT))
while [ "$SECONDS" -lt "$deadline" ]; do
  PULL="$(api GET "/projects/$PID/pulls/$NUM")"
  log "pull state: $(printf '%s' "$PULL" | jq -c '{status, buildStatus, mergeable, detailedMergeStatus} // .')"
  BUILD="$(printf '%s' "$PULL" | jq -r '.buildStatus // empty')"
  case "$BUILD" in
    SUCCESSFUL|SUCCEEDED|PASSED) break ;;
    FAILED|FAILURE|ERROR)
      log "build failed for pull request #$NUM; leaving branch $BR for inspection"
      exit 1
      ;;
  esac
  sleep 20
done
if [ "$SECONDS" -ge "$deadline" ]; then
  log "timed out after ${SYNC_TIMEOUT}s waiting for build on pull request #$NUM"
  exit 1
fi

merged=""
for method in fastForward mergeCommit squash; do
  BODY="$(jq -nc --arg m "$method" '{mergeMethod: $m}')"
  OUT="$(api PUT "/projects/$PID/pulls/$NUM/merge" "$BODY")"
  STATE="$(printf '%s' "$OUT" | jq -r '.status // empty')"
  log "merge attempt ($method): status=$STATE"
  if [ "$STATE" = "MERGED" ] || [ "$STATE" = "CLOSED" ]; then
    merged="$method"
    break
  fi
done
if [ -z "$merged" ]; then
  log "merge failed for pull request #$NUM; leaving branch $BR for inspection"
  exit 1
fi

git push --quiet mirror --delete "$BR" 2>/dev/null || log "warning: could not delete remote branch $BR"
git fetch --quiet mirror
NEW_DST="$(git rev-parse mirror/main)"
if [ "$NEW_DST" != "$SRC" ]; then
  log "verify failed: mirror main is $NEW_DST, expected $SRC (merge method $merged may have rewritten history)"
  exit 1
fi
log "mirror in sync at $SRC (merge method $merged)"
