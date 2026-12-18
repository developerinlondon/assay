#!/bin/sh
# The files release gate against the real iDrive e2 bucket: the S3
# round-trip, the conformance probe and marker, and (named explicitly) the
# 600 MiB lossy-link end to end. The key comes from OpenBao
# applications/agentid/files through bao-kv into a 0600 file that is
# removed on exit; it is never printed or put on a command line.
# usage: scripts/files-live-e2.sh [test names...]   (CARGO overrides cargo)
set -eu

cargo=${CARGO:-cargo}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
umask 077
kv() { bao-kv get applications/agentid/files "$1"; }
{ kv accessKeyId; kv secretAccessKey; } >"$work/keys"
ASSAY_FILES_LIVE_ENDPOINT=$(kv endpoint)
ASSAY_FILES_LIVE_REGION=$(kv region)
ASSAY_FILES_LIVE_BUCKET=$(kv bucket)
case $ASSAY_FILES_LIVE_ENDPOINT in http*) ;; *) ASSAY_FILES_LIVE_ENDPOINT=https://$ASSAY_FILES_LIVE_ENDPOINT ;; esac
export ASSAY_FILES_LIVE_ENDPOINT ASSAY_FILES_LIVE_REGION ASSAY_FILES_LIVE_BUCKET
export ASSAY_FILES_LIVE_PREFIX=agid-gate
export ASSAY_FILES_LIVE_KEY_FILE="$work/keys"
export ASSAY_FILES_LIVE_REQUIRE=1
export ASSAY_FILES_LIVE_PREFIX_LISTING=1
[ $# -gt 0 ] || set -- s3_round_trip the_probe_passes_and_the_marker_arms
$cargo test --locked -p assay-mail --test files_live -- --ignored --exact --nocapture "$@"
