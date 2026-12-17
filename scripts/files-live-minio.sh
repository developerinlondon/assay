#!/bin/sh
# The files tier's S3 round-trip and conformance probe against a throwaway
# MinIO-compatible server (pgsty/silo, pinned and sha256-checked; upstream
# MinIO no longer publishes binaries).
# usage: scripts/files-live-minio.sh   (CARGO overrides the cargo command)
set -eu

release=RELEASE.2026-12-16T00-00-00Z
deb=silo_20261216000000.0.0-1PGSTY_amd64.deb
sha256=6a2454ed0c9b58fba15aac8967d56c140aafaa81f05c4a9dcd2fb2f4e49b8b40
port=${FILES_LIVE_PORT:-19001}
cargo=${CARGO:-cargo}

work=$(mktemp -d)
pid=
trap '[ -n "$pid" ] && kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null; rm -rf "$work"' EXIT

curl -fsSL -o "$work/silo.deb" "https://github.com/pgsty/silo/releases/download/$release/$deb"
echo "$sha256  $work/silo.deb" | sha256sum -c -
dpkg-deb -x "$work/silo.deb" "$work/root"

MINIO_ROOT_USER=files-live
MINIO_ROOT_PASSWORD=$(od -An -N24 -tx1 /dev/urandom | tr -d ' \n')
export MINIO_ROOT_USER MINIO_ROOT_PASSWORD
"$work/root/usr/bin/silo" server "$work/data" --address "127.0.0.1:$port" \
    --console-address 127.0.0.1:0 >"$work/silo.log" 2>&1 &
pid=$!

ready=
for _ in $(seq 1 60); do
    if curl -fs -o /dev/null "http://127.0.0.1:$port/minio/health/live"; then ready=1; break; fi
    sleep 1
done
if [ -z "$ready" ]; then
    cat "$work/silo.log" >&2
    echo "files-live: server did not become ready" >&2
    exit 1
fi

umask 077
printf '%s\n%s\n' "$MINIO_ROOT_USER" "$MINIO_ROOT_PASSWORD" >"$work/keys"
export ASSAY_FILES_LIVE_ENDPOINT="http://127.0.0.1:$port"
export ASSAY_FILES_LIVE_REGION=us-east-1
export ASSAY_FILES_LIVE_BUCKET=files-live
export ASSAY_FILES_LIVE_PREFIX=ci
export ASSAY_FILES_LIVE_CREATE_BUCKET=1
export ASSAY_FILES_LIVE_KEY_FILE="$work/keys"
export ASSAY_FILES_LIVE_REQUIRE=1
$cargo test --locked -p assay-mail --test files_live -- --ignored --exact \
    s3_round_trip the_probe_passes_and_the_marker_arms
