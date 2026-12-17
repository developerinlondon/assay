#!/usr/bin/env python3
"""Mutation check for the AgentID Messages security guards.

Each mutant edits one source file, runs the tests named for it, and must
make them fail; the file is restored afterwards. Run from the repo root:

    PYTHONDONTWRITEBYTECODE=1 python3 docs/design/agentid-messages-mutants/run.py > docs/design/agentid-messages-mutants/results.txt

Arguments, if any, select mutants whose name contains one of them.
The in-flight check is enforced twice (due query and claim UPDATE), so its
mutant removes both.

CARGO overrides the cargo command (for a resource-bounded wrapper). The
Postgres-only mutants (R2 advisory locks) are listed but need
TEST_DATABASE_URL; without it they are reported as SKIPPED.
"""
import os
import shlex
import signal
import subprocess
import sys

CARGO = shlex.split(os.environ.get("CARGO", "cargo"))
M = "crates/assay-mail/"
A = "crates/assay/"
GUARD = M + "src/outbound/guard.rs"


def guard_ranges():
    lines = open(GUARD).read().split("\n")
    out = []
    for head in ("const BLOCKED_V4: &[([u8; 4], u32)] = &[", "const BLOCKED_V6: &[(Ipv6Addr, u32)] = &["):
        i = lines.index(head) + 1
        while lines[i].strip() != "];":
            out.append((f"drop range {lines[i].strip()}", GUARD, lines[i] + "\n", "",
                        "assay-mail", ["--lib", "outbound::guard"], False))
            i += 1
    return out


MUTANTS = guard_ranges() + [
    ("v6 global-unicast allow-list removed", GUARD, "if !v6_in(ip, GLOBAL_UNICAST.0, GLOBAL_UNICAST.1) {", "if false {", "assay-mail", ["--lib", "outbound::guard"], False),
    ("6to4 not unwrapped", GUARD, "if let Some(v4) = six_to_four(ip) {", "if let Some(v4) = None::<Ipv4Addr> {", "assay-mail", ["--lib", "outbound::guard"], False),
    ("mapped v4 not unwrapped", GUARD, "if let Some(v4) = ip.to_ipv4_mapped() {", "if let Some(v4) = None::<Ipv4Addr> {", "assay-mail", ["--lib", "outbound::guard"], False),
    ("is_blocked always false", GUARD, "pub fn is_blocked(ip: IpAddr) -> bool {", "pub fn is_blocked(ip: IpAddr) -> bool {\n    if true { return false; }", "assay-mail", ["--test", "delivery"], False),
    ("only first resolved address checked", GUARD, "for addr in &addrs {", "for addr in addrs.iter().take(1) {", "assay-mail", ["--test", "delivery"], False),
    ("http allowed without allowlist", GUARD, '"http" if allowlisted => {}', '"http" => {}', "assay-mail", ["--test", "delivery", "--lib"], False),
    ("redirects followed", M + "src/outbound/http.rs", "reqwest::redirect::Policy::none()", "reqwest::redirect::Policy::limited(5)", "assay-mail", ["--test", "delivery"], False),
    ("address not pinned", M + "src/outbound/http.rs", "builder = builder.resolve(&checked.host, checked.addr);", "let _ = &checked.addr;", "assay-mail", ["--test", "delivery"], False),
    ("grant: owner rule allows everyone", M + "src/principal.rs", "pub async fn authorize_send(", "pub async fn authorize_send_unused(", "assay-mail", ["--test", "grants"], True),
    ("F1 read body before auth", M + "src/api/blobs.rs", "    let caller = req.caller().await?;\n    let body = read_upload(req, body).await?;", "    let body = read_upload(req, body).await?;\n    let caller = req.caller().await?;", "assay-mail", ["--test", "files"], False),
    ("F1 no declared-length check", M + "src/api/blobs.rs", "    if declared.is_some_and(|n| n > max as u64) {", "    if declared.is_some_and(|n| n > u64::MAX - 1) {", "assay-mail", ["--test", "files"], False),
    ("F1 unbounded read", M + "src/api/blobs.rs", "axum::body::to_bytes(body, max)", "axum::body::to_bytes(body, usize::MAX)", "assay-mail", ["--test", "files"], False),
    ("F1 no upload gate", M + "src/api/blobs.rs", "req.ctx.upload_gate.acquire()", "std::sync::Arc::new(tokio::sync::Semaphore::new(1)).acquire_owned()", "assay-mail", ["--test", "files"], False),
    ("F2 test while pending allowed", M + "src/store/outbox_sql.rs", "return Ok(TestQueued::Pending);", "let _ = 0;", "assay-mail", ["--test", "delivery"], False),
    ("F2 test interval ignored", M + "src/store/outbox_sql.rs", "return Ok(TestQueued::TooSoon);", "let _ = 1;", "assay-mail", ["--test", "delivery"], False),
    ("F2 test retried", M + "src/delivery/worker.rs", "|| job.event == payload::EVENT_TEST", '|| job.event == "never"', "assay-mail", ["--test", "delivery"], False),
    ("F2 batch by job not target", M + "src/store/outbox_sql.rs", "GROUP BY j.target ORDER BY last_try, due LIMIT ?2", "GROUP BY j.id ORDER BY last_try, due LIMIT ?2", "assay-mail", ["--test", "delivery"], False),
    ("F2 no pending cap", M + "src/store/sql.rs", "q.state = 'pending') < 1000", "q.state = 'pending') < 1000000", "assay-mail", ["--test", "delivery"], False),
    ("F3 history by default", M + "src/a2a/methods.rs", "            .unwrap_or(0)\n            .min(LIST_HISTORY_CAP),", "            .unwrap_or(usize::MAX)\n            .min(LIST_HISTORY_CAP),", "assay-mail", ["--test", "a2a"], False),
    ("F3 no history cap", M + "src/a2a/methods.rs", "            .unwrap_or(0)\n            .min(LIST_HISTORY_CAP),", "            .unwrap_or(0),", "assay-mail", ["--test", "a2a"], False),
    ("F2 in-flight target not excluded (due query and claim)", M + "src/store/outbox_sql.rs", [("    AND NOT EXISTS (SELECT 1 FROM mail.delivery_jobs k WHERE k.target = j.target \\\n        AND k.state = 'pending' AND k.locked_until >= ?1) \\\n    AND NOT EXISTS (SELECT 1 FROM mail.delivery_jobs b", "    AND NOT EXISTS (SELECT 1 FROM mail.delivery_jobs b"), ("    AND NOT EXISTS (SELECT 1 FROM mail.delivery_jobs k WHERE k.target = ?5 \\\n        AND k.id <> ?3 AND k.state = 'pending' AND k.locked_until >= ?2)\"", "    AND ?5 IS NOT NULL\"")], None, "assay-mail", ["--test", "delivery"], False),
    ("F3 raw in listings", M + "src/a2a/methods.rs", "render_task(ctx, task, history, false)", "render_task(ctx, task, history, true)", "assay-mail", ["--test", "a2a"], False),
    ("F3 reads not limited", M + "src/a2a/methods.rs", '    rate_ok(call, "read")?;\n    let id = str_param', "    let id = str_param", "assay-mail", ["--test", "a2a"], False),
    ("R3 short key accepted", A + "src/agent_serve.rs", "    if key.len() < MIN_SECRET_BYTES {", "    if key.len() < 1 {", "assay-lua", ["--test", "agent_serve"], False),
    ("N1 subject outside the fence", A + "src/agent_serve.rs", 'let mut data = format!("Subject: {subject}\\n");', 'let mut data = String::new();', "assay-lua", ["--lib", "agent_serve"], False),
    ("N1 predictable fence", A + "src/agent_serve.rs", 'let fence = fence_for(&data);', 'let fence = "agentid-data-0000".to_string();', "assay-lua", ["--lib", "agent_serve"], False),
    ("N2 no wait limit on upload slots", M + "src/api/blobs.rs", "tokio::time::timeout(limits.upload_slot_wait, req.ctx.upload_gate.acquire())", "tokio::time::timeout(std::time::Duration::from_secs(3600), req.ctx.upload_gate.acquire())", "assay-mail", ["--test", "files"], False),
    ("N2 no read timeout on uploads", M + "src/api/blobs.rs", "tokio::time::timeout(limits.upload_read_timeout, axum::body::to_bytes(body, max))", "tokio::time::timeout(std::time::Duration::from_secs(3600), axum::body::to_bytes(body, max))", "assay-mail", ["--test", "files"], False),
    ("N3 oldest-first instead of round robin", M + "src/store/outbox_sql.rs", "GROUP BY j.target ORDER BY last_try, due LIMIT ?2", "GROUP BY j.target ORDER BY due LIMIT ?2", "assay-mail", ["--test", "delivery"], False),
    ("N3 no target backoff", M + "src/store/outbox_sql.rs", "AND b.state = 'pending' AND b.attempts > 0 AND b.next_attempt_at > ?1)", "AND 1 = 0)", "assay-mail", ["--test", "delivery"], False),
    ("suspended tenant still resolves", "crates/assay-auth/src/principal/mod.rs", "            && crate::console::tenancy::lifecycle_block(console, &instance.tenant_id)\n                .await?\n                .is_some()", "            && crate::console::tenancy::lifecycle_block(console, &instance.tenant_id)\n                .await?\n                .is_some()\n            && false", "assay-mail", ["--test", "delivery"], False),
    ("CORS no PATCH on auth", "crates/assay-engine/src/server.rs", "            Method::PATCH,\n", "", "assay-engine", ["--test", "mail_module"], False),
    ("CORS no tenant header", "crates/assay-engine/src/server.rs", "            header::HeaderName::from_static(assay_auth::console::tenancy::TENANT_HEADER),\n", "", "assay-engine", ["--test", "mail_module"], False),
    ("CORS messages mount without layer", "crates/assay-engine/src/server.rs", "        messages = messages.layer(cors_layer(origins));", "        let _ = origins;", "assay-engine", ["--test", "mail_module"], False),
    ("L1 several uploads per caller", M + "src/api/blobs.rs", "set.insert(did.to_string()).then(", "(set.insert(did.to_string()) || true).then(", "assay-mail", ["--test", "files"], False),
    ("L2 no claim index", M + "src/schema.rs", "pub const SQLITE_DDL_PACKS: &[&[(&str, &str)]] = &[SQLITE_DDL_V1, SQLITE_DDL_V2, SQLITE_DDL_V3];", "pub const SQLITE_DDL_PACKS: &[&[(&str, &str)]] = &[SQLITE_DDL_V1, SQLITE_DDL_V2];", "assay-mail", ["--test", "delivery"], False),
    ("L3 target hold uncapped", M + "src/store/outbox_sql.rs", "AND b.updated_at > ?1 - 300)", "AND b.updated_at > ?1 - 1e12)", "assay-mail", ["--test", "delivery"], False),
    ("L4 REST origin unchecked", M + "src/api/mod.rs", "    if foreign && !bearer {", "    if foreign && !bearer && false {", "assay-mail", ["--test", "api"], False),
    ("L4 bearer requests refused too", M + "src/api/mod.rs", "    if foreign && !bearer {", "    if foreign {", "assay-mail", ["--test", "api"], False),
    ("R2 no blob quota lock (Postgres)", M + "src/store/blob_sql.rs", 'Some("SELECT pg_advisory_xact_lock(hashtext(?1))")', "None", "assay-mail", ["--test", "store_pg"], False),
    ("R2 no push-config lock (Postgres)", M + "src/store/outbox_sql.rs", 'Some("SELECT pg_advisory_xact_lock(hashtext(?1))")', "None", "assay-mail", ["--test", "store_pg"], False),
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
    for name, path, old, new, pkg, args, rename in MUTANTS:
        if only and not any(o in name for o in only):
            continue
        if "store_pg" in args and not os.environ.get("TEST_DATABASE_URL"):
            print(f"SKIPPED  {name}")
            continue
        orig = open(path).read()
        edits = old if isinstance(old, list) else [(old, new)]
        if any(o not in orig for o, _ in edits):
            print(f"NOT_APPLIED  {name}")
            survivors += 1
            continue
        mutated = orig
        for o, n in edits:
            mutated = mutated.replace(o, n, 1)
        if rename:
            mutated += "\npub async fn authorize_send(\n    _auth: &AuthCtx,\n    _sender: &Principal,\n    _recipient: &Principal,\n) -> anyhow::Result<Option<Grant>> {\n    Ok(Some(Grant::Tuple))\n}\n"
        open(path, "w").write(mutated)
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
