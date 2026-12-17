#!/bin/sh
# assay-sigv4's live S3 round-trip against a throwaway MinIO-compatible
# server (pgsty/silo; upstream MinIO no longer publishes binaries).
# usage: scripts/sigv4-live-minio.sh   (CARGO overrides the cargo command)
set -eu

release=RELEASE.2026-12-16T00-00-00Z
deb=silo_20261216000000.0.0-1PGSTY_amd64.deb
sha256=6a2454ed0c9b58fba15aac8967d56c140aafaa81f05c4a9dcd2fb2f4e49b8b40
port=${SIGV4_LIVE_PORT:-19000}
cargo=${CARGO:-cargo}

work=$(mktemp -d)
pid=
trap '[ -n "$pid" ] && kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null; rm -rf "$work"' EXIT

curl -fsSL -o "$work/silo.deb" "https://github.com/pgsty/silo/releases/download/$release/$deb"
echo "$sha256  $work/silo.deb" | sha256sum -c -
dpkg-deb -x "$work/silo.deb" "$work/root"

MINIO_ROOT_USER=sigv4-live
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
    echo "sigv4-live: server did not become ready" >&2
    exit 1
fi

export ASSAY_SIGV4_MINIO_ENDPOINT="http://127.0.0.1:$port"
export ASSAY_SIGV4_MINIO_REGION=us-east-1
export ASSAY_SIGV4_MINIO_BUCKET=sigv4-live
export ASSAY_SIGV4_MINIO_CREATE_BUCKET=1
export ASSAY_SIGV4_MINIO_ACCESS_KEY_ID="$MINIO_ROOT_USER"
export ASSAY_SIGV4_MINIO_SECRET_ACCESS_KEY="$MINIO_ROOT_PASSWORD"
export ASSAY_SIGV4_REQUIRE_LIVE=1
$cargo test --locked -p assay-sigv4 --test live_s3 -- --ignored --exact minio_round_trip
