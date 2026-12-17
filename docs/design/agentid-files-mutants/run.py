#!/usr/bin/env python3
"""Mutation check for the AgentID large-files and storage guards (design
§14, last row). Each mutant edits one source file, runs the tests named
for it, and must make them fail; the file is restored afterwards. Run from
the repo root:

    PYTHONDONTWRITEBYTECODE=1 python3 docs/design/agentid-files-mutants/run.py > docs/design/agentid-files-mutants/results.txt

Arguments, if any, select mutants whose name contains one of them. CARGO
overrides the cargo command (for a resource-bounded wrapper).
"""
import os
import shlex
import signal
import subprocess
import sys

CARGO = shlex.split(os.environ.get("CARGO", "cargo"))
M = "crates/assay-mail/src/"
USAGE = M + "store/usage_sql.rs"
UPL = M + "store/files_sql.rs"
LF = ["--test", "large_files"]
ST = ["--test", "storage"]
PG = ["--test", "files_pg"]  # needs TEST_DATABASE_URL

MUTANTS = [
    ("Fable L2 purge deletes a blob a send just referenced", M + "store/sql.rs", "AND NOT EXISTS (SELECT 1 FROM mail.parts p WHERE p.blob_id = ?1)\",", "\",", PG),
    ("Fable L1 refused create still calls the store", M + "files/uploads.rs", "    if pre != Create::Created {", "    if false {", LF),
    ("Fable L1 complete not rate limited", M + "files/uploads.rs", "    let u = owned(ctx, me, id).await?;\n    rate_check(ctx, id).await?;\n    match u.state.as_str() {", "    let u = owned(ctx, me, id).await?;\n    match u.state.as_str() {", LF),
    ("Fable M4 request-created event dropped", M + "files/storage.rs", "                notify::REQUEST_CREATED_EVENT,", '                "storage.never",', ST),
    ("Fable L8 db download not audited", M + "files/download.rs", '"files.download",\n            json!({ "blob_id": blob.id, "viewer": viewer.did, "backend": "db" }),', '"files.never",\n            json!({ "blob_id": blob.id, "viewer": viewer.did, "backend": "db" }),', ST),
    ("Fable M3 outbox key outside the prefix deleted", M + "files/sweep.rs", '"key" if !job.target.starts_with(&own) || own == "/" => {', '"key" if false => {', LF),
    ("Fable M3 outbox drains with the breaker open", M + "files/sweep.rs", "    if breaker(ctx).await? {\n        return Ok(0);\n    }\n    let own", "    let own", LF),
    ("Fable L4 capped breaker not persisted", M + "files/sweep.rs", "Ok(ctx.files.breaker_open() || ctx.store.alert_level(&breaker_key(ctx)).await? > 0)", "Ok(ctx.files.breaker_open())", LF),
    ("Fable L4 fraction applied to tiny listings", M + "files/sweep.rs", "let fraction_cap = if listed.len() < FRACTION_FLOOR {", "let fraction_cap = if false {", LF),
    ("H1 verify attempts decoded as INT4", UPL, "SELECT j.upload_id, j.tenant_id, CAST(j.attempts AS BIGINT) FROM", "SELECT j.upload_id, j.tenant_id, j.attempts FROM", PG),
    ("M2 short or misaligned read counted as a mismatch", M + "files/verify.rs", "None if offset != u.size_bytes as u64 => {", "None if false => {", LF),
    ("M2 ignored Range accepted", M + "files/store/s3.rs", "if from > 0 && resp.status().as_u16() != 206 {", "if false {", ["--lib", "files::store::s3"]),
    ("M3 no per-tenant create lock", UPL, "                if $pg {\n                    // The open-session counts", "                if false {\n                    // The open-session counts", PG),
    ("quota predicate inverted", USAGE, "WHERE tenant_id = ?1 AND db_bytes + s3_bytes + reserved_bytes + ?3 <= ?4", "WHERE tenant_id = ?1 AND db_bytes + s3_bytes + reserved_bytes + ?3 >= ?4", ST),
    ("cap predicate inverted", USAGE, "OR db_bytes + s3_bytes + reserved_bytes + ?3 <= COALESCE(cap_bytes, ?4))", "OR db_bytes + s3_bytes + reserved_bytes + ?3 >= COALESCE(cap_bytes, ?4))", ST),
    ("signed content-length dropped", M + "files/store/s3.rs", '&[("content-length", &len)],', "&[],", ["--lib", "files::store::s3"]),
    ("ready check skipped (verifying file served)", M + "files/download.rs", "Some(u) if u.state == VERIFYING => {", 'Some(u) if u.state == "never" => {', LF),
    ("fence skipped at completing -> verifying", UPL, "WHERE id = ?1 AND state = 'completing' AND {NOT_FENCED}", "WHERE id = ?1 AND state = 'completing'", LF),
    ("fence skipped at verifying -> ready", UPL, "WHERE id = ?1 AND state = 'verifying' AND {NOT_FENCED}", "WHERE id = ?1 AND state = 'verifying'", LF),
    ("blob_ref origin not matched", M + "parts.rs", "    if !ours\n", "    if false\n", ["--lib", "parts"]),
    ("SignatureDoesNotMatch retried", M + "files/store/object_store.rs", "            _ => StoreErrorKind::Definitive,", "            _ => StoreErrorKind::Transient,", ["--lib", "files::store"]),
    ("owner branch chosen from ?did=", M + "api/storage.rs", "    let limit = q.limit.unwrap_or(50);\n    if owner_credential(&req.headers) {", "    let limit = q.limit.unwrap_or(50);\n    if owner_credential(&req.headers) || q.did.is_some() {", ST),
    ("tenant dropped from request lookup", USAGE, '"SELECT {REQ_COLS} FROM mail.storage_requests WHERE id = ?1 AND tenant_id = ?2"', '"SELECT {REQ_COLS} FROM mail.storage_requests WHERE id = ?1 AND ?2 = ?2"', ST),
    ("cap_bytes IS NOT DISTINCT FROM dropped", USAGE, "AND did = ?2 AND cap_bytes IS NOT DISTINCT FROM ?4", "AND did = ?2 AND ?4 IS ?4", ST),
    ("sweep breaker check removed", M + "files/sweep.rs", "    if breaker(ctx).await? || !probe::check_marker(ctx, false).await? {", "    if false {", LF),
    ("download charged to the sender's tenant", M + "files/download.rs", '&format!("db:t:{}", viewer.tenant_id),', '&format!("db:t:{}", blob.tenant_id),', LF),
    ("verifying bytes counted as used", USAGE, 'pub(super) const RESERVED_TO_S3: &str = "reserved_bytes = reserved_bytes - ?3, \\', 'pub(super) const RESERVED_TO_S3: &str = "reserved_bytes = reserved_bytes - 0, \\', LF),
    ("settings write needs only storage:read", M + "api/storage.rs", "pub(super) async fn put_settings(req: Req, b: axum::body::Body) -> Response {\n    let o = tri!(as_owner(&req, Scope::StorageWrite).await);", "pub(super) async fn put_settings(req: Req, b: axum::body::Body) -> Response {\n    let o = tri!(as_owner(&req, Scope::StorageRead).await);", ST),
    ("send does not re-check the blob", M + "store/sql.rs", "                    if held.is_none() {\n                        return Ok(InsertOutcome::UnknownBlob);", "                    if held.is_none() && false {\n                        return Ok(InsertOutcome::UnknownBlob);", ["--test", "store"]),
    ("delete ignores live references", M + "store/file_sql.rs", "if !refs.is_empty() && !force {", "if !refs.is_empty() && force {", ST),
    ("upload loaded for any caller", UPL, '"SELECT {UPLOAD_COLS} FROM mail.uploads WHERE id = ?1 AND uploader_did = ?2"', '"SELECT {UPLOAD_COLS} FROM mail.uploads WHERE id = ?1 AND ?2 = ?2"', LF),
    ("download authorized after state", M + "files/download.rs", "    let Some(blob) = crate::blobs::readable(ctx, viewer, id).await? else {\n        let pending = ctx.store.get_upload(id, &viewer.did).await?;", "    let Some(blob) = crate::blobs::readable(ctx, viewer, id).await? else {\n        let pending = ctx.store.get_upload_any(id).await?;", LF),
    ("html allowed through the inert allowlist", M + "files/content.rs", '    "application/zip",\n];', '    "application/zip",\n    "text/html",\n];', ["--lib", "files::content"]),
    ("renewal cap ignored", M + "files/download.rs", ".rate_take(&format!(\"rn:{pair}\"), hour, 1, cap)", ".rate_take(&format!(\"rn:{pair}\"), hour, 1, i64::MAX)", LF),
    ("verify mismatch not failed", M + "files/verify.rs", "Pass::Digest(digest, detected) if digest == u.sha256 => {", "Pass::Digest(digest, detected) if digest == u.sha256 || true => {", LF),
    ("reaper ignores wrong-size parts", M + "files/uploads.rs", "|| p.size as i64 != part_size_of(u, p.number)", "|| false", LF),
    ("delete cap per pass ignored", M + "files/sweep.rs", "if stray.len() > cfg.sweep_max_deletes_per_pass || stray.len() > fraction_cap {", "if false {", LF),
    ("prefix delete outside the deployment allowed", M + "files/sweep.rs", '!p.is_empty() && target == format!("{p}/")', "!target.is_empty()", LF),
    ("probe accepts an ignored signed length", M + "files/probe.rs", "    if (200..300).contains(&short) {", "    if false {", LF),
    ("storage scopes minted into MCP tokens", "crates/assay-auth/src/oidc_provider/mcp/grant.rs", "        if s.starts_with(OWNER_ONLY_SCOPE_PREFIX) {\n            return Err", "        if false {\n            return Err", ["--lib", "storage_scopes"], "assay-auth"),
    ("reason not sanitized", M + "files/storage.rs", "            !(control || bidi || zero_width)", "            true", ST),
    ("notification cap ignored", M + "files/notify.rs", "let cap = ctx.files.cfg.threshold_notifications_per_scope_day;", "let cap = i64::MAX;", ST),
]


def run(pkg, args):
    proc = subprocess.run(CARGO + ["test", "-p", pkg] + args, capture_output=True, text=True)
    out = proc.stdout + proc.stderr
    if "error[" in out or "could not compile" in out:
        return "COMPILE_ERROR"
    return "PASS" if proc.returncode == 0 else "FAIL"


def main():
    # A SIGTERM must still run the `finally` that restores the mutated file.
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(130))
    survivors = 0
    only = sys.argv[1:]
    for entry in MUTANTS:
        name, path, old, new, args = entry[:5]
        pkg = entry[5] if len(entry) > 5 else "assay-mail"
        if only and not any(o in name for o in only):
            continue
        orig = open(path).read()
        if old not in orig:
            print(f"NOT_APPLIED  {name}", flush=True)
            survivors += 1
            continue
        open(path, "w").write(orig.replace(old, new, 1))
        try:
            result = run(pkg, args)
        finally:
            open(path, "w").write(orig)
        if result != "FAIL":
            survivors += 1
        print(f"{'KILLED' if result == 'FAIL' else result:8} {name}", flush=True)
    sys.exit(1 if survivors else 0)


if __name__ == "__main__":
    main()
