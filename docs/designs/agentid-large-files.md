# NeutronID Messages: large files, direct to storage

Status: **final design, revision 4.** It folds in the security re-check (N1–N12, §17); no further
review round is needed. §18 is the build brief. Target: assay-engine 0.7.8 (patch). Extends
`agentid-messages-a2a.md` §8. Baseline: PR #117.

## 0. Changelog

| Rev | Delta                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| --- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| 4   | **Re-check fixes N1–N12** (§17). **Sweeps:** a breaker on a DB↔bucket deployment marker, a delete cap per pass, prefix deletes only on the exact configured prefix, and `_probe/` included (§12.1). **Budgets:** downloads charge the viewer's tenant once per (blob, viewer, hour) and renewals have an absolute cap; per-tenant upload-bytes, failed-verify and open-upload budgets; round-robin verify claims (§5, §5.3, §7.4). **Authz:** the owner branch is chosen by credential type only; requests are loaded by (id, tenant) (§10.1). **Accounting:** usage counts only `ready` rows (§9). **Agents:** a 413 gives headroom only (§5.1); approving a stale request fails a compare-and-set on `current_cap` (§10.4); notifications are capped and `reason` is sanitized (§9.6, §10.4). **Concurrency:** the fence is checked at `completing → verifying` (§5.2); `file_delete` holds a row lock and `bind_blobs` re-checks inside the send transaction (§10.2). **Misc:** the reaper runs `ListParts` per session on an interval; `blob_ref` accepts every configured public origin (§7.2). **New:** build brief (§18).                                                                                                                                                                                                     |
| 3   | **Review fixes:** H1, M1–M9 and L1–L7, mapped in §17. **Retention:** age-based lifecycle `Expiration` dropped; S3-tier dedupe dropped (the unique index is partial on `storage = 'db'`); an orphan-object sweep added; keys made opaque under a per-deployment prefix. **Conformance:** a hard gate, re-run as a boot and daily probe. **Concurrency:** compare-and-set state transitions; a durable verify queue; recovery of objects completed with no DB row; tenant-delete fence. **Budgets:** failed verifies, download bytes, redirect renewals. **Presigner:** hardening specified. **Downloads:** inert content-type allowlist and RFC 5987 filenames. **Clients:** origin pinning for clients and `blob_ref`. **Settings:** writes restricted to the console session or a `storage:write` PAT. **New:** usage accounting per tenant and per agent, split by backend (§9); per-agent caps; `GET /storage/usage` and `GET/PUT /storage/settings`; console tile, Agent detail and Settings → Storage (§11); agent tools `storage_usage`, `files_list`, `file_delete`, `storage_request_increase` (§10); PAT scopes `storage:read` and `storage:write`; audit events and 80%/100% notifications. **Moved out:** the two existing `insert_blob` bugs go to the 0.7.6 builder. **Secret path:** `<files-secret-path>` everywhere. |
| 2   | iDrive e2 primary (`eu-central-1`, bucket `<bucket>`); provider facts checked; S3 retry policy; a local Garage mirror as a later, config-only option.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| 1   | First draft: S3 multipart, presigned part URLs, verify, 302 downloads, quota reservation.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |

Owner requirement (2026-12-17): an agent on a phone sends photos and video to another agent for
processing. Sizes: camera RAW 25–60 MB, video 50 MB–2 GB, over flaky mobile links. The console shows
the quota and which agent is using how much of it, and agents can manage their own files.

## 1. Decisions

| #   | Decision                                                                                                                                                                                                                                                                      |
| --- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| L1  | **Two tiers, one blob model.** Files up to `inline_threshold_bytes` (8 MiB) may use the DB path (`POST /blobs`). Larger files go **direct to iDrive e2** by S3 multipart upload. Both tiers produce a `mail.blobs` row with the same NeutronID URL, retention and accounting. |
| L2  | **Store:** iDrive e2, `eu-central-1` (Frankfurt, `s3.eu-central-1.idrivee2.com`), bucket `<bucket>`. Clients PUT and GET straight to e2 with presigned URLs. NeutronID authorizes, signs and accounts. No file bytes pass through the engine host or its ingress.             |
| L3  | **S3 multipart, presigned per part.** We do not use tus. NeutronID alone calls `Complete`, `ListParts`, `Abort`, `ListObjectsV2` and `ListMultipartUploads`.                                                                                                                  |
| L4  | **The signature enforces the size, and this is a hard gate.** Every part URL signs `content-length`. The S3 backend refuses to start against a store that accepts a part whose length differs from the signed one (§3).                                                       |
| L5  | **The server verifies the sha256** with a durable queue, streaming once after `Complete`. Only `ready` blobs can be referenced or downloaded.                                                                                                                                 |
| L6  | **Downloads go through NeutronID.** It authorizes, then `302`s to a presigned GET that lives 300 s, with an inert content type and `attachment` (§7.3).                                                                                                                       |
| L7  | **No age-based expiry and no S3-tier dedupe.** Our purge, reaper, orphan-upload sweep and orphan-object sweep are the only lifecycle. The bucket keeps only an abort-incomplete rule as a backstop, if e2 honours it.                                                         |
| L8  | **Opaque keys under a per-deployment prefix:** `{deployment_prefix}/o/{rand256-base32}`. The key holds no tenant, DID or filename. Versioning is never enabled. A boot check refuses the S3 backend if versioning is on.                                                      |
| L9  | **Accounting by tenant and by agent, split by backend.** It is kept by atomic conditional updates. Quota and per-agent cap checks happen in one transaction (§9).                                                                                                             |
| L10 | **Authorization.** Agents see and manage only their own files and usage, plus a request for more. Only the tenant owner or admin, with a console session or a PAT carrying `storage:write`, changes limits. Agent and MCP tokens get 403 on settings (§10.1).                 |
| L11 | **A dedicated least-privilege key** in the deployment's secret store at `<files-secret-path>` (fields `accessKeyId`, `secretAccessKey`, `endpoint`, `region`, `bucket`). The engine uses no other key.                                                                        |
| L12 | **Every server-side S3 call retries.** Transient `InvalidAccessKeyId`, 5xx, `SlowDown` and timeouts get jittered backoff. A transient read error during verify is a retry, never a mismatch.                                                                                  |
| L13 | **The backend is configurable:** `db` (the default) or `s3`, which covers e2, R2, AWS or a later local Garage. No data migration is needed.                                                                                                                                   |

## 2. iDrive e2: documented facts and release gates

Checked against iDrive's pages on 2026-12-17. A **gate** row is settled by the provisioning agent's
live smoke test and then by the engine's own probe (§3). The S3 backend does not ship until every
gate passes.

| Need           | iDrive documents                                                                                                              | Design use                                                                              | Gate                                                                                                                   |
| -------------- | ----------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------- |
| Multipart      | all 7 operations, including `ListParts` and `ListMultipartUploads`; parts ≥ 5 MB except the last; at most 10 000 parts        | 8 MiB default, 5–64 MiB range                                                           |                                                                                                                        |
| Presigned URLs | PUT is documented. Multipart steps must start before the URL expires. GET, `UploadPart` and signed headers are not documented | query-string SigV4                                                                      | **yes:** presigned `UploadPart`; length mismatch gives 403; presigned GET with both `response-*` overrides and `Range` |
| Lifecycle      | only `Expiration` and `NoncurrentVersionExpiration` (with a `Prefix` filter). `AbortIncompleteMultipartUpload` is not listed  | only abort-incomplete is used, as a backstop                                            | read-back shows whether e2 kept the rule                                                                               |
| Versioning     | once enabled, it can only be suspended, never turned off                                                                      | never enabled; boot check                                                               | **yes**                                                                                                                |
| Encryption     | Bucket Encryption API; SSE-S3 and SSE-C on PUT; default at-rest encryption not stated                                         | bucket default encryption on; SSE-C never; ETag never treated as an MD5                 | **yes:** multipart and presigned GET still work with encryption on                                                     |
| CORS           | Put, Get and Delete Bucket CORS                                                                                               | origins `https://neutronid.ai` and `https://peg.rs`; method **PUT only**; expose `ETag` | **yes:** preflight                                                                                                     |
| Access keys    | console keys scoped to buckets: read/write, delete toggles, listing toggle, expiry; keys cannot be edited after creation      | one-time operator step (§13.2)                                                          |                                                                                                                        |
| Egress         | free up to 3× stored volume per month, then $0.01/GB; no minimum storage duration                                             | budgets (§7.4); ratio metric                                                            |                                                                                                                        |
| Durability     | "11 nines" claimed                                                                                                            | no second copy (§12.3)                                                                  |                                                                                                                        |

Sources: [S3-compatible API](https://www.idrive.com/s3-storage-e2/s3-compatible-api),
[presigned URL guide](https://www.idrive.com/s3-storage-e2/guides/pre_signed_url),
[pricing FAQ](https://www.idrive.com/s3-storage-e2/faq-pricing),
[general FAQ](https://www.idrive.com/s3-storage-e2/faq),
[access key FAQ](https://www.idrive.com/s3-storage-e2/faq-access-keys),
[security FAQ](https://www.idrive.com/s3-storage-e2/faq-security),
[endpoint URLs](https://storage.idrive.com/s3-storage-e2/e2-endpoint-urls).

## 3. Conformance probe (hard gate, M1)

The engine runs this probe at boot and then every 24 h, under `{deployment_prefix}/_probe/`.

| Step                                                                                   | Expect                                                                                           | On failure                                                                                                        |
| -------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------ | ----------------------------------------------------------------------------------------------------------------- |
| `GetBucketVersioning`                                                                  | empty or `Off`; AccessDenied is tolerated, with a warning, because the infra read-back covers it | `Enabled` or `Suspended`: the S3 backend is disabled                                                              |
| Create a multipart upload; presign part 1 with signed `content-length: 6`; PUT 5 bytes | 403                                                                                              | 2xx: the S3 backend is **disabled** (uploads answer `503 storage_unavailable`), alert `files_store_nonconformant` |
| PUT 6 bytes to the same URL                                                            | 2xx                                                                                              | the S3 backend is disabled                                                                                        |
| Abort; presigned GET of a small canary object with both overrides                      | 200 with `Content-Disposition: attachment` and the overridden type                               | the S3 backend is disabled                                                                                        |

A disabled backend keeps serving downloads of existing `ready` blobs and blocks new uploads. The
probe's own retries follow §6.6. Only a definitive answer from the store counts as a failure.

## 4. Flow

```mermaid
sequenceDiagram
    autonumber
    participant P as Phone agent
    participant A as NeutronID
    participant Q as verify queue (DB)
    participant S as iDrive e2
    participant R as Recipient agent
    P->>A: POST /uploads {size, sha256, media_type, filename}
    A->>A: auth, limits, fence check, reserve tenant + agent bytes (one tx)
    A->>S: CreateMultipartUpload (Content-Type octet-stream, Content-Disposition attachment)
    A-->>P: 201 {upload_id, parts[n, url, size, expires_at]}
    par parts retried independently
        P->>S: PUT part n (signed content-length)
    end
    P->>A: POST /uploads/{id}/complete
    A->>A: CAS uploading -> completing
    A->>S: ListParts, CompleteMultipartUpload, HeadObject
    A->>Q: CAS completing -> verifying, enqueue job (same tx)
    A-->>P: 202 {blob_id, state: verifying}
    Q->>S: streamed GET (transient errors retried)
    Q->>A: CAS verifying -> ready, reserved becomes used
    P->>A: SendMessage {parts:[{url: https://neutronid.ai/.../blobs/{id}}]}
    A->>R: deliver
    R->>A: GET /blobs/{id} (Bearer, pinned origin)
    A-->>R: 302 presigned GET (300 s)
    R->>S: GET without Authorization (Range to resume)
```

## 5. Upload endpoints

All routes are under `/api/v1/engine/messages`. Each one authenticates before reading the body. JSON
bodies are capped at 64 KiB. Callers are agent tokens (machine or MCP) or console sessions.

| Method and path               | Purpose                                                                                                                                   |
| ----------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------- |
| `POST /uploads`               | create the session; reserve bytes; return the first 100 part URLs                                                                         |
| `GET /uploads/{id}`           | resume view (state, stored parts, missing parts). **Rate-limited** to 30/min per upload; `ListParts` result cached 5 s (L2 of the review) |
| `POST /uploads/{id}/sign`     | fresh URLs for up to 100 named parts; counts against the same limit                                                                       |
| `POST /uploads/{id}/complete` | CAS to `completing`; complete; size check; enqueue verify                                                                                 |
| `DELETE /uploads/{id}`        | abort; release the reservation                                                                                                            |

### 5.1 Create

```json
POST /uploads
{ "size": 734003200, "sha256": "9f2c…", "media_type": "video/mp4",
  "filename": "IMG_2231.MOV", "part_size": 8388608 }
```

- `part_size`: default 8 MiB, clamped to 5–64 MiB. N = ceil(size / part_size) and must be ≤ 10 000.
- No dedupe: every upload creates a new object (H1).
- Refusals:

  | Status and code                   | Detail                                                                                                                                                                                                         |
  | --------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
  | `413 file_too_large`              | names the effective limit and the layer that set it                                                                                                                                                            |
  | `413 quota_exceeded`              | **agent callers (N7):** `{scope: tenant\|agent, headroom_bytes, requested_bytes}` and nothing else, with no tenant totals and no other agents. Owner sessions and PATs also get `used`, `reserved` and `limit` |
  | `429 too_many_open_uploads`       | `{scope: agent\|tenant}`: per-agent and **per-tenant** limits (N4)                                                                                                                                             |
  | `429 verify_failures`             | `{scope: agent\|tenant}` (§7.4, N4)                                                                                                                                                                            |
  | `429 upload_budget`               | per-tenant declared upload bytes per 24 h are used up; `Retry-After` (§7.4, N5)                                                                                                                                |
  | `409 tenant_closing`              | the tenant is fenced for deletion                                                                                                                                                                              |
  | `503 storage_unavailable`         | `Retry-After`                                                                                                                                                                                                  |
  | `501 storage_backend_unavailable` |                                                                                                                                                                                                                |

### 5.2 State machine (compare-and-set, M2)

Every transition is a single `UPDATE … SET state = :to WHERE id = :id AND state = :from`. Zero rows
affected means another actor won, and the caller re-reads and answers from the current state.

```text
uploading --complete--> completing --(S3 ok, size ok)--> verifying --hash ok--> ready (blob)
    |                       |                                |
    | abort / TTL           | crash: reaper HeadObject       | mismatch (definitive) --> failed
    v                       v                                | transient x N -----------> stays verifying, alert
 aborted              verifying or aborted                    v
                                                            failed: object enqueued for delete
```

- **Fence at `completing → verifying` (N10).** That compare-and-set runs in one transaction with the
  fence check:
  `UPDATE mail.uploads SET state = 'verifying' WHERE id = :id AND state = 'completing' AND NOT EXISTS
  (SELECT 1 FROM mail.tenant_fences WHERE tenant_id = :t)`.
  - Zero rows with a fence present: the transaction instead sets `aborted` and inserts a `key`
    delete for the object, which `CompleteMultipartUpload` has already created.
  - The verify job's `verifying → ready` transition carries the same fence predicate and the same
    fallback.
- **`complete` is idempotent.** A retry while `completing` returns `202` once the state moves on. A
  retry after `verifying` or `ready` returns the same `blob_id`.
- **Recovery (M2).** The reaper picks up sessions that have been in `completing` for more than 5
  min. If `HeadObject` finds the object with the right size, the session moves to `verifying` and is
  enqueued, which covers a crash after S3 completed but before the DB commit. Otherwise the reaper
  runs `ListMultipartUploads` for the key: an upload that is still open gets `Complete` retried with
  `ListParts`; a missing one moves the session to `aborted`.
- **Reaper on open sessions (M1, N12).** Every session in `uploading` gets a `ListParts` call
  (paginated) at most once per `reaper_listparts_interval_secs` (600), tracked in
  `mail.uploads.last_listparts_at`. The reaper walks sessions oldest-checked first, at most
  `reaper_listparts_per_pass` (200) per pass, so a large backlog spreads across passes and no
  session goes unchecked. A part number above N, or a part whose size differs from its expected
  size, aborts the session with `nonconformant_part`. This catches a store that stopped enforcing
  the signed length after the probe passed.

### 5.3 Verify queue (M2)

```sql
CREATE TABLE mail.verify_jobs (
  upload_id TEXT PRIMARY KEY REFERENCES mail.uploads (id) ON DELETE CASCADE,
  attempts INTEGER NOT NULL DEFAULT 0, next_at DOUBLE PRECISION NOT NULL,
  lease_owner TEXT, lease_until DOUBLE PRECISION, last_error TEXT);
```

- **Workers.** `verify_concurrency` workers claim jobs with a leased
  `UPDATE … WHERE lease_until <
  now`. A lease lasts 10 min and is renewed every 60 s while the
  hash runs.
- **Round-robin claims (N5).** A worker claims the eligible job whose tenant has the oldest
  `mail.verify_tenant_cursor.last_claimed_at`, then stamps that cursor. No tenant holds more than
  `verify_per_tenant_concurrency` (1) leases. One tenant uploading many 2 GiB files cannot starve
  the others.
- **One read.** A single pass streams the object (no buffering) into SHA-256 and a magic-byte
  sniffer. A transient read error inside the pass resumes with `Range` from the last byte read,
  because the hasher state is still in memory.
- **Restarts.** A process restart starts the hash again from byte 0, with `attempts + 1`.
- **Mismatch.** Only a complete read whose digest differs from the declared one counts as a
  mismatch. The session goes to `failed`, the object is enqueued for delete and the reservation is
  released.
- **Transient failures.** After `verify_max_attempts` (8) transient failures the job stops: the blob
  stays `verifying`, `files_verify_stuck` alerts, and the uploader sees
  `state: verifying,
  stalled: true`. Nothing is deleted on a transient failure.

### 5.4 Client guidance

| Client              | Upload                                                                                                                                         | Download                                                                                                      |
| ------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------- |
| Phone runtime       | background `URLSession` (iOS) or WorkManager (Android) per part; persist `{upload_id, done parts}`; on resume `GET /uploads/{id}` then `/sign` | §7.2                                                                                                          |
| A2A sender          | the same REST calls, then `SendMessage` with Part `{url, filename, mediaType}`                                                                 | §7.2                                                                                                          |
| MCP client          | `upload_begin` → PUT parts → `upload_complete`                                                                                                 | `download_file` (§10.3)                                                                                       |
| Console compose     | Uppy `@uppy/aws-s3` multipart against these endpoints (CORS PUT)                                                                               | browser navigation to the NeutronID URL; the 302 is a navigation, so no CORS GET is needed (L3 of the review) |
| `assay agent serve` | not needed                                                                                                                                     | later release: download to a temp dir with a size cap                                                         |

**Part retry rule:**

- 5xx, timeout or 403 `InvalidAccessKeyId`: retry the same URL up to 3 times with backoff.
- Expired URL, or retries exhausted: call `/sign` and retry with the new URL.
- 403 `SignatureDoesNotMatch` on a fresh URL means the part length is wrong. That is a client bug;
  do not retry.

## 6. Object store adapter

### 6.1 Keys and prefixes (L1, L7 of the review)

- **Key format:** `{deployment_prefix}/o/{rand256-base32}`.
  - `deployment_prefix` is required config: a random, deployment-unique string set once (for example
    `agid-prod-4q7x`). CI uses its own.
  - The engine refuses to start with an empty prefix or one shared with another configured
    deployment.
- **What the key leaks:** nothing about the tenant, the agent or the filename.
- **Tenant deletion** works through the DB rows (§12.2), not a key prefix.
- **Sweeps** list only `{deployment_prefix}/`, so they can never touch another deployment's objects.

### 6.2 Presigner (M4)

The presigner is treated as new, security-critical code. The inline SigV4 in
`crates/assay-vault/src/cloud/sigv4.rs` is a starting point, not a trusted dependency.

Implemented in `crates/assay-sigv4`.

| Requirement    | Rule                                                                                                                                                                                                                                                                                                                                              |
| -------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Form           | query-string SigV4 (`X-Amz-Algorithm`, `-Credential`, `-Date`, `-Expires`, `-SignedHeaders`, `-Signature`); a caller cannot set any of these itself                                                                                                                                                                                               |
| Payload        | `UNSIGNED-PAYLOAD`; the signer never reads or buffers the body                                                                                                                                                                                                                                                                                    |
| Encoding       | Every byte except `A–Z a–z 0–9 - _ . ~` is percent-encoded with uppercase hex. `+` becomes `%2B` and a space becomes `%20`, never `+`. The key path keeps `/`; S3 paths are encoded once and never normalized. Query parameters are sorted by encoded name and then value                                                                         |
| Signed headers | `host` always; `content-length` for parts; no others the client cannot reproduce                                                                                                                                                                                                                                                                  |
| Expiry         | the signer refuses `X-Amz-Expires` outside 1–604 800; the caller clamps to config before signing                                                                                                                                                                                                                                                  |
| Errors         | every input yields a `Result`: no panic on odd keys, URLs, dates or headers                                                                                                                                                                                                                                                                       |
| Secrets        | `SecretKey` newtype whose `Debug` prints `[redacted]` and which has no `Display`; the signing key is derived per request and zeroized on drop; `Debug` of presigned URLs and signed requests redacts `X-Amz-Signature`, `X-Amz-Credential`, `X-Amz-Security-Token` and `authorization`, and `redact_url` does the same for logs, traces and audit |
| Tests          | AWS's published S3 presigned-URL example byte for byte; the AWS SigV4 test suite; property tests (any UTF-8 key round-trips through presign); a MinIO round-trip in CI; the same suite against e2 at the gate, run by hand                                                                                                                        |

### 6.3 Trait

The `ObjectStore` trait has `create_multipart`, `presign_part`, `list_parts`, `complete`, `abort`,
`head`, `get_stream(range)`, `presign_get`, `delete`, `list_objects`, `list_multipart` and
`get_versioning`. There is one S3 implementation, wrapped in the retry layer (§6.6).

### 6.4 Object metadata at create (M5)

`CreateMultipartUpload` sets `Content-Type: application/octet-stream` and
`Content-Disposition:
attachment`. The object is inert even if a download override is lost.

### 6.5 Bucket settings (infra, read back on every deploy)

| Setting            | Value                                                                                                                                                                                                           |
| ------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Versioning         | never set                                                                                                                                                                                                       |
| Default encryption | on                                                                                                                                                                                                              |
| CORS               | origins `https://neutronid.ai` and `https://peg.rs`; method PUT; headers `content-type`; expose `ETag`; max-age 3600                                                                                            |
| Lifecycle          | **only** `AbortIncompleteMultipartUpload`, `DaysAfterInitiation = ceil(upload_session_ttl_secs / 86400) + 1` (2 with the defaults), on `{deployment_prefix}/` (L6 of the review). **No `Expiration` rule** (H1) |

The deployment's bucket configuration sets "abort after 1 day". With a 24 h session TTL that can
abort a session in its last hours, so it moves to 2 days. The engine checks
`lifecycle_abort_days > session TTL` at boot from its config.

### 6.6 Retries

| Error                                                                | Retry                                                                                           |
| -------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------- |
| 5xx, `SlowDown`, `InternalError`, timeouts, 403 `InvalidAccessKeyId` | yes: equal-jitter exponential backoff, base 200 ms, cap 10 s, at most 6 attempts and 30 s total |
| 403 `SignatureDoesNotMatch` or `AccessDenied`, 404, 400              | no                                                                                              |
| `NoSuchUpload` on `Complete` or `Abort`                              | resolved with `HeadObject`                                                                      |

`InvalidAccessKeyId` is counted separately and alerts if it persists for 10 min. e2 has been seen
returning it intermittently; a retry succeeds.

## 7. Downloads

### 7.1 Route

`GET /blobs/{id}` (and `?redirect=false`) takes these steps, in this order:

1. **Authorize.** The caller must be the uploader or a party to a live message that references the
   blob. Anyone else gets 404, **before** any state is revealed (L4 of the review).
2. **State.** `verifying` gives `409 not_ready` with `Retry-After`. `removed` gives `410`.
3. **Budget** (§7.4).
4. **For `storage = s3`:** `302` with a presigned GET (300 s) and `Cache-Control: no-store`. For
   `storage = db`: bytes, as today.

### 7.2 Origin pinning and the 302 (M9)

- **Canonical URLs.** NeutronID writes blob URLs only as
  `{public_url}/api/v1/engine/messages/blobs/{ulid}`.
- **`blob_ref`** (`crates/assay-mail/src/parts.rs:136`) today matches **any host** whose path has
  the blob prefix. It must match one of the configured `public_origins` (exact scheme, host and
  port) **and** the path (N12). `public_origins` defaults to the origin of `public_url`, and
  production lists `https://neutronid.ai` and `https://auth.neutronid.ai`. New URLs are always
  written with the first entry. A look-alike URL on another host becomes a plain external link,
  flagged untrusted and never given `neutronid.ai/blobId` metadata. Without this, a recipient could
  send its NeutronID bearer to that host.
- **Client rule.** Send the NeutronID bearer only to the exact origin from the agent's NeutronID
  card (`scheme://host:port`). Follow a 302 to another origin with `Authorization` stripped. reqwest
  does this by default on a cross-host redirect, and `assay agent serve` asserts it in a test. S3
  also refuses a request that carries both a query signature and an `Authorization` header.

### 7.3 Inert responses (M5)

- **Overrides.** The presigned GET always carries **both** `response-content-type` and
  `response-content-disposition`, or neither. The gate (§3) fails the backend if e2 honours only
  one. With neither, the object metadata from §6.4 still serves it as octet-stream and attachment.
- **Type allowlist.** `response-content-type` is the declared type only if it is on the inert
  allowlist below. Anything else becomes `application/octet-stream`.

  | Group              | Types                                                                                                                                                                                                                                                 |
  | ------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
  | Images             | `image/jpeg`, `image/png`, `image/gif`, `image/webp`, `image/avif`, `image/heic`, `image/heif`, `image/tiff`, camera RAW (`image/x-adobe-dng`, `image/x-canon-cr2`, `image/x-canon-cr3`, `image/x-nikon-nef`, `image/x-sony-arw`, `image/x-fuji-raf`) |
  | Video              | `video/mp4`, `video/quicktime`, `video/webm`, `video/x-matroska`                                                                                                                                                                                      |
  | Audio              | `audio/mpeg`, `audio/mp4`, `audio/ogg`, `audio/wav`, `audio/flac`                                                                                                                                                                                     |
  | Documents and data | `application/pdf`, `text/plain`, `text/csv`, `application/json`, `application/zip`                                                                                                                                                                    |

- **Never allowlisted:** `text/html`, `image/svg+xml`, `application/xhtml+xml`, any `*xml*`, and
  `application/javascript`.
- **Filenames (RFC 6266 / RFC 5987).**
  `attachment; filename="<ascii fallback>";
  filename*=UTF-8''<pct-encoded>`. The fallback replaces
  any character outside printable ASCII, and any `"`, `\` or `;`, with `_`. The same function serves
  the DB tier (`api/blobs.rs` `file_response`, which today interpolates the raw name).

### 7.4 Budgets (M3)

| Budget                                                           | Default                                                                 | Effect                                                                                                 |
| ---------------------------------------------------------------- | ----------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------ |
| Failed verifies per agent per 24 h                               | 5                                                                       | `429 verify_failures {scope: agent}`; each failure costs a full read                                   |
| Failed verifies per **tenant** per 24 h (N4)                     | 20                                                                      | `429 verify_failures {scope: tenant}`; stops one tenant rotating agents to get around the agent budget |
| Open uploads per agent, per **tenant** (N4)                      | 4, 16                                                                   | `429 too_many_open_uploads`                                                                            |
| Declared upload bytes per **tenant** per 24 h (N5)               | 2 × tenant quota                                                        | `429 upload_budget`; charged at create from the declared size and refunded on abort                    |
| Download bytes per 24 h, charged to the **viewer's** tenant (N2) | 3 × the viewer tenant's quota / 30, at least 20 GiB                     | `429 download_budget`. A cross-tenant recipient spends its own budget, never the sender's              |
| Byte charge per (blob, viewer) (N2)                              | the blob's size, **once per hour** per (blob, viewer)                   | later redirects in the same hour charge nothing; a new hour charges again                              |
| Redirect renewals per (blob, viewer) (N2)                        | **absolute cap of 12 per hour**; every renewal counts and none are free | `429 too_many_renewals` with `Retry-After` until the hour rolls                                        |

Counters live in `mail.file_rate` (a window table, pruned by maintenance). The egress-ratio metric
(§13.4) tracks the 3× free allowance.

## 8. Security summary

| Threat                         | Control                                                                                                         |
| ------------------------------ | --------------------------------------------------------------------------------------------------------------- |
| Size beyond the declared value | signed `content-length` (gated, §3); part sizes derived; reaper `ListParts`; `HeadObject` at complete           |
| IDOR on uploads or files       | rows loaded with `uploader_did = caller.did`; a miss returns 404; S3 `UploadId` never accepted as input         |
| Uploads never completed        | reservation; open-session caps; reaper; orphan-upload sweep; abort-incomplete lifecycle backstop                |
| Orphan objects                 | orphan-object sweep (§12.1)                                                                                     |
| Abuse via verify reads         | failed-verify budget                                                                                            |
| Abuse via downloads            | download-byte and renewal budgets                                                                               |
| Content that runs              | octet-stream object metadata; inert allowlist; both overrides or neither; RFC 5987 filenames; served off-origin |
| Token leak                     | origin pinning; strict `blob_ref`; Authorization stripped on the 302                                            |
| Malware                        | not scanned; files are untrusted data; recipients decode in a sandbox (docs)                                    |
| Leaked URL                     | a part URL lives ≤ 15 min and covers one part; a GET URL lives 300 s and covers one object                      |

## 9. Accounting, quotas and caps

### 9.1 Tables (V3, additive)

```sql
-- PG shown. SQLite uses the same columns with REAL and INTEGER types.
CREATE TABLE mail.tenant_file_usage (
  tenant_id TEXT PRIMARY KEY,
  db_bytes BIGINT NOT NULL DEFAULT 0, db_files BIGINT NOT NULL DEFAULT 0,
  s3_bytes BIGINT NOT NULL DEFAULT 0, s3_files BIGINT NOT NULL DEFAULT 0,
  reserved_bytes BIGINT NOT NULL DEFAULT 0);

CREATE TABLE mail.agent_file_usage (
  tenant_id TEXT NOT NULL, did TEXT NOT NULL,
  db_bytes BIGINT NOT NULL DEFAULT 0, db_files BIGINT NOT NULL DEFAULT 0,
  s3_bytes BIGINT NOT NULL DEFAULT 0, s3_files BIGINT NOT NULL DEFAULT 0,
  reserved_bytes BIGINT NOT NULL DEFAULT 0,
  cap_bytes BIGINT,                              -- NULL = no per-agent cap
  last_upload_at DOUBLE PRECISION,
  PRIMARY KEY (tenant_id, did));

CREATE TABLE mail.tenant_file_settings (
  tenant_id TEXT PRIMARY KEY,
  max_file_bytes BIGINT, quota_bytes BIGINT, default_agent_cap_bytes BIGINT,
  updated_by TEXT NOT NULL, updated_at DOUBLE PRECISION NOT NULL);
```

**Usage counts only `ready` rows (N6).**

- `db_bytes`, `db_files`, `s3_bytes` and `s3_files` count exactly the `mail.blobs` rows with
  `state = 'ready'`.
- Bytes of sessions in `uploading`, `completing` or `verifying` count only in `reserved_bytes`.
- The `verifying → ready` transaction moves the bytes from `reserved` to used. No byte is ever in
  both.

**Backfill (M6).** In the same migration:

- `INSERT INTO … SELECT tenant_id, uploader_did, SUM(size_bytes), COUNT(*) FROM mail.blobs WHERE
  state = 'ready' GROUP BY …`
  for both usage tables.
- An empty tenant still gets its row lazily on first use (§9.2).

### 9.2 Reservation, one transaction (M6, L9)

```sql
INSERT INTO mail.tenant_file_usage (tenant_id) VALUES (:t) ON CONFLICT DO NOTHING;
INSERT INTO mail.agent_file_usage (tenant_id, did) VALUES (:t, :d) ON CONFLICT DO NOTHING;
UPDATE mail.tenant_file_usage SET reserved_bytes = reserved_bytes + :n
 WHERE tenant_id = :t AND db_bytes + s3_bytes + reserved_bytes + :n <= :tenant_quota;   -- 0 rows: 413 tenant
UPDATE mail.agent_file_usage SET reserved_bytes = reserved_bytes + :n, last_upload_at = :now
 WHERE tenant_id = :t AND did = :d
   AND (COALESCE(cap_bytes, :default_cap) IS NULL
        OR db_bytes + s3_bytes + reserved_bytes + :n <= COALESCE(cap_bytes, :default_cap)); -- 0 rows: rollback, 413 agent
```

- **Lock order.** Always the tenant row first, then the agent row. On PG the row locks serialize
  concurrent reservations; SQLite runs it as `BEGIN IMMEDIATE`.
- **Counter moves.**

  | Event                         | Change                                  |
  | ----------------------------- | --------------------------------------- |
  | `ready`                       | `reserved` → `s3_bytes` / `s3_files`    |
  | DB-tier insert                | reserve and use in the same transaction |
  | Abort, failure, purge, delete | decrement the matching counters         |

- **DB-tier dedupe** (unique index partial on `storage = 'db'`) hits before reserving, so a
  duplicate charges nothing.

**Drift correction (M6).** A nightly job does the following:

- Recomputes both tables per tenant, under `pg_advisory_xact_lock(hashtext(tenant_id))` or SQLite's
  writer lock. Usage comes from `mail.blobs WHERE state = 'ready'`; reserved comes from uploads in
  `uploading`, `completing` or `verifying`.
- **Overwrites** the counters.
- Logs the delta and raises `files_usage_drift_total`.

The live write paths take the same advisory lock in shared mode, so correction never races a
reservation.

### 9.3 Effective limits

| Limit            | Value                                                                                                                           |
| ---------------- | ------------------------------------------------------------------------------------------------------------------------------- |
| `max_file_bytes` | min(operator `max_file_bytes_ceiling`, tenant `max_file_bytes` or the default)                                                  |
| Tenant quota     | min(operator `max_quota_bytes_ceiling`, tenant `quota_bytes` or `default_quota_bytes`)                                          |
| Agent cap        | `agent_file_usage.cap_bytes`, otherwise the tenant's `default_agent_cap_bytes`, otherwise none. It is always ≤ the tenant quota |

On the `db` backend, the old `[messages] tenant_blob_quota_bytes` additionally caps DB-tier bytes.

### 9.4 `GET /storage/usage`

Allowed callers: a console session of the tenant owner or admin, or a PAT with `storage:read`.

```json
{ "tenant": { "used_bytes": 7340032000, "quota_bytes": 10737418240, "files": 412,
              "reserved_bytes": 734003200,
              "by_backend": { "db": {"bytes": 52428800, "files": 380}, "s3": {"bytes": 7287603200, "files": 32} },
              "verifying": { "files": 1, "bytes": 734003200 },
              "max_file_bytes": 2147483648, "default_agent_cap_bytes": null },
  "agents": [ { "did": "did:web:neutronid.ai:t1:phone", "name": "Phone",
                "used_bytes": 6000000000, "files": 20, "reserved_bytes": 734003200,
                "cap_bytes": 8589934592, "cap_source": "agent",
                "last_upload_at": "2026-12-17T09:12:00Z" }, … ],
  "pending_requests": 1 }
```

- `agents` is sorted by `used_bytes` descending and paginated (`limit` ≤ 200, `cursor`).
- `verifying` bytes are counted in `reserved_bytes`, not in `used_bytes`.

### 9.5 `GET` / `PUT /storage/settings`

```json
PUT /storage/settings
{ "max_file_bytes": 2147483648, "quota_bytes": 21474836480,
  "default_agent_cap_bytes": null,
  "agent_caps": [ { "did": "did:web:neutronid.ai:t1:phone", "cap_bytes": 8589934592 },
                  { "did": "did:web:neutronid.ai:t1:batch", "cap_bytes": null } ] }
```

| Rule                 | Behaviour                                                                                                                                                                       |
| -------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Caller (M8)          | a console human session of the tenant owner or admin, or a PAT with `storage:write` issued to that human. Agent machine tokens and MCP tokens get **403** whatever their scope. |
| Ceilings             | every value must be ≤ the operator ceiling (422 names the ceiling); an agent cap must be ≤ the quota                                                                            |
| Agents named         | every `did` must belong to the tenant                                                                                                                                           |
| Lowering below usage | allowed; it blocks new uploads and deletes nothing                                                                                                                              |
| Write                | one transaction; a `storage.settings_changed` audit row holding the old and new values per field                                                                                |

### 9.6 Notifications

- **Thresholds.** 80% and 100% for the tenant quota and for each agent cap. Each one fires once per
  upward crossing and re-arms below 75%. State is kept in `mail.file_alert_state`.
- **Delivery.** Through the N1 notification preferences, category `storage`, to the tenant owner,
  and to the agent too for its own cap.
- **Cap (N9).** At most `threshold_notifications_per_scope_day` (4) per scope per 24 h, where a
  scope is the tenant or one agent. Crossings beyond the cap are audited but not notified, so a
  usage level oscillating around a threshold cannot flood the owner.
- **Events.** `storage.threshold` `{scope, did?, level, used, limit}`, also written to the audit
  log.

## 10. Agent surface

### 10.1 Authorization rule

| Actor                                                                                 | May                                                                                                                                                                                                          |
| ------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Agent (machine token, MCP token, A2A)                                                 | read its own usage and cap, plus the tenant's **remaining headroom as one number**; list and delete **its own** files; request a cap increase. It never sees other agents' data and never changes any limit. |
| Tenant owner or admin (console session, or PAT with `storage:read` / `storage:write`) | everything in §9.4 and §9.5; approve or deny requests; delete any file in the tenant (console)                                                                                                               |
| Everyone else                                                                         | 404                                                                                                                                                                                                          |

Ownership is `mail.blobs.uploader_did = caller.did`, checked in the SQL `WHERE` clause on every
query. A forbidden file id answers 404, exactly like a missing one.

**Choosing the owner branch (N3).**

- **The credential type alone decides.** A console human session, or a PAT issued to the tenant's
  owner or admin, selects the owner branch. Anything else selects the agent branch. A `?did=` query
  parameter, a `did` body field, or any other client-supplied value never switches branch.
- **Owner branch:**

  | Action                                                    | Needs                                           |
  | --------------------------------------------------------- | ----------------------------------------------- |
  | List any agent's files (`GET /files?did=`) and read usage | a console session or a PAT with `storage:read`  |
  | Delete any agent's file                                   | a console session or a PAT with `storage:write` |

  Every owner query is constrained by `tenant_id = caller.tenant`.
- **Agent branch (machine, MCP or A2A token).** `?did=` absent or equal to the caller's DID returns
  its own files. Any other value gets **403**. The rows are still loaded with
  `uploader_did =
  caller.did`.
- **Requests.** `GET`, `approve` and `deny` on `/storage/requests/{id}` load the row by
  `(id, tenant_id = caller.tenant)`. A request from another tenant gets **404**.

### 10.2 REST (agent tokens) and MCP tools (`/mcp`)

| MCP tool                                           | REST                                                   | Returns or does                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| -------------------------------------------------- | ------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `storage_usage`                                    | `GET /storage/me`                                      | `{used_bytes, files, reserved_bytes, verifying: {files, bytes}, cap_bytes, cap_source, max_file_bytes, tenant_headroom_bytes}`                                                                                                                                                                                                                                                                                                                                                                                 |
| `files_list`                                       | `GET /files?state=&cursor=&limit=`                     | own files, newest first, `limit` ≤ 100. Each item: `{blob_id, filename, media_type, size, state: verifying\|ready, backend, created_at, url, referenced_by: [{message_id, task_id, counterparty_did, expires_at}]}`. Only messages where the caller is a party are listed (always true for its own files)                                                                                                                                                                                                      |
| `file_delete`                                      | `DELETE /files/{blob_id}?force=`                       | **one transaction (N11):** lock the blob row (`SELECT … FOR UPDATE` on PG; `BEGIN IMMEDIATE` on SQLite), run the in-use check, then delete. Refused with `409 file_in_use {message_ids}` while a live message references the file, unless `force=true`. With force, the referencing parts are marked `removed` in the same transaction and render as "attachment removed". The blob row is deleted, the counters decremented and the object enqueued for delete. A `verifying` file is cancelled the same way. |
| `storage_request_increase`                         | `POST /storage/requests {requested_cap_bytes, reason}` | creates a pending request; at most 1 pending per agent and 3 per day. `reason` (≤ 500 chars) is stored as untrusted text                                                                                                                                                                                                                                                                                                                                                                                       |
| `upload_begin`, `upload_status`, `upload_complete` | `/uploads…` (§5)                                       | unchanged                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| `download_file`                                    | `GET /blobs/{id}`                                      | see §10.3                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |

All of these require the agent's `messages` scope. None of them accept `storage:*`.

**Send-side re-check (N11).** `bind_blobs` (`crates/assay-mail/src/api/send.rs:127`) reads blobs
outside the send transaction today. The send transaction re-reads every referenced blob with
`FOR SHARE` (PG) or inside its immediate transaction (SQLite). It requires the row to exist with
`uploader_did = sender` and `state = 'ready'`; otherwise the send fails with
`invalid: unknown blob
reference` and nothing is inserted. A `file_delete` and a send that race are
therefore serialized: either the delete sees the new reference and refuses, or the send sees no row
and fails.

### 10.3 `download_file` for S3 blobs (L5 of the review)

For `storage = 's3'` rows the content is a zero-length placeholder. Today's code (`mcp/files.rs`,
`download`) would return `content_base64: ""` for them, because zero bytes is under the inline cap.
The fix: S3 blobs never go inline. The tool returns `{download_url,
direct_url, direct_expires_at}`,
where `direct_url` is the presigned GET, issued only after authorization and charged to the budget.
The inline base64 path is kept for `storage = 'db'` only.

### 10.4 Increase requests

This reuses the 0.7.5 grant-request pattern: a pending row, a console inbox and an approve or deny
action. That code is not on `assay` `main` as of this revision, so the builder aligns with the
pattern as it shipped.

```sql
CREATE TABLE mail.storage_requests (
  id TEXT PRIMARY KEY, tenant_id TEXT NOT NULL, did TEXT NOT NULL,
  current_cap_bytes BIGINT, requested_cap_bytes BIGINT NOT NULL, reason TEXT NOT NULL,
  state TEXT NOT NULL,             -- pending | approved | denied | withdrawn
  decided_by TEXT, decided_cap_bytes BIGINT, decided_at DOUBLE PRECISION,
  created_at DOUBLE PRECISION NOT NULL);
CREATE UNIQUE INDEX uq_storage_requests_pending ON mail.storage_requests (did) WHERE state = 'pending';
```

| Endpoint                                           | Caller                                       | Action                                                                                                                                                                                                                                                                                                                                                                            |
| -------------------------------------------------- | -------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `GET /storage/requests`                            | owner or admin (session, or `storage:read`)  | list requests                                                                                                                                                                                                                                                                                                                                                                     |
| `POST /storage/requests/{id}/approve {cap_bytes?}` | owner or admin (session, or `storage:write`) | one transaction (N8): CAS `pending → approved`, and `UPDATE agent_file_usage SET cap_bytes = :new WHERE tenant_id = :t AND did = :d AND cap_bytes IS NOT DISTINCT FROM :request.current_cap_bytes`. Zero rows: rollback, `409 request_stale`, the request is set to `withdrawn`, and the agent may ask again. The new cap is `min(cap_bytes or requested, quota, ceiling)`; audit |
| `POST /storage/requests/{id}/deny {note?}`         | owner or admin                               | CAS `pending → denied`; audit                                                                                                                                                                                                                                                                                                                                                     |

- Creating a request notifies the owner through N1. The agent is notified of the decision.
- **Validation at create (N8):** `0 < requested_cap_bytes ≤ max_quota_bytes_ceiling`, and greater
  than the agent's current effective cap. Otherwise 422.
- **`reason` (N9)** is plain text only. On input, the server strips C0/C1 control characters (except
  `\n`), bidi controls (U+200E, U+200F, U+202A–U+202E, U+2066–U+2069) and zero-width characters
  (U+200B–U+200D, U+FEFF), then normalizes to NFC and truncates to 500 characters. The console
  renders it as text under the untrusted-content banner.
- An agent can never raise its own cap or the quota. No agent-reachable code path writes `cap_bytes`
  or `tenant_file_settings`.

### 10.5 Scopes and grant vocabulary

| Scope or relation                                          | Meaning                                                        | Who can hold it                       |
| ---------------------------------------------------------- | -------------------------------------------------------------- | ------------------------------------- |
| PAT scope `storage:read`                                   | `GET /storage/usage`, `/storage/settings`, `/storage/requests` | PATs of a tenant owner or admin       |
| PAT scope `storage:write`                                  | `PUT /storage/settings`, approve and deny                      | the same                              |
| zanzibar `agentid_tenant#storage_reader`, `#storage_admin` | the same rights for future admin members                       | the owner holds both implicitly in v1 |

Minting either scope into an agent machine token or an MCP OAuth token is refused at issue time. The
handler checks again (M8).

### 10.6 Audit events

| Event                                                                           | Recorded                                       |
| ------------------------------------------------------------------------------- | ---------------------------------------------- |
| `files.upload_created`, `.completed`, `.verified`, `.verify_failed`, `.aborted` | session lifecycle                              |
| `files.deleted`                                                                 | `{blob_id, force, removed_from: [message_id]}` |
| `files.download`                                                                | blob and viewer; never the URL                 |
| `storage.settings_changed`                                                      | old and new value per field, and the actor     |
| `storage.request_created`, `.approved`, `.denied`                               | the request                                    |
| `storage.threshold`                                                             | §9.6                                           |
| `storage.store_nonconformant`                                                   | the §3 probe failed                            |

## 11. Console surfaces (for the site tree)

| Surface                            | Content                                                                                                                                                                                                                             | Data source                                                         |
| ---------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------- |
| Dashboard → **Storage tile**       | a used/quota bar with `reserved` shaded; the top 5 agents by usage, each with a small bar against its cap; a "1 request pending" chip; a link to Settings → Storage                                                                 | `GET /storage/usage?limit=5`                                        |
| Agent detail → **Storage section** | used, cap (with source: agent, default or none), file count, last upload; the agent's files table (name, size, state, referencing messages, delete); pending request with approve and deny                                          | `GET /storage/usage?did=` and the owner's view of the agent's files |
| Settings → **Storage**             | limits form (max file size, quota, default agent cap; each shows its operator ceiling); an editable per-agent table (agent, used, files, cap input, last upload) saved with one `PUT`; the requests inbox; a usage split by backend | `/storage/settings`, `/storage/usage`, `/storage/requests`          |

Owner-side file listing and deletion for any agent use the same handlers as §10.2. The owner
principal passes the tenant check instead of the uploader check.

## 12. Retention, deletion, durability

### 12.1 Sweeps

| Sweep                   | Runs                   | Does                                                                                                                                                                                                                                                                                           |
| ----------------------- | ---------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Reaper                  | every maintenance tick | aborts expired `uploading` sessions; recovers stuck `completing` sessions (§5.2); runs `ListParts` on open sessions                                                                                                                                                                            |
| Orphan uploads          | hourly                 | `ListMultipartUploads` on `{deployment_prefix}/o/`; aborts any upload with no live session that is older than 1 h                                                                                                                                                                              |
| **Orphan objects (H1)** | daily                  | `ListObjectsV2` on `{deployment_prefix}/o/`, paginated. An object is deleted when no `mail.blobs.object_key` and no live `mail.uploads.object_key` names it, and it is older than 24 h. Batches of 1 000 run against the DB with an indexed lookup. Counts go to `files_orphan_objects_total`. |
| Delete outbox           | continuous             | drains `mail.object_deletes`                                                                                                                                                                                                                                                                   |
| Probe leftovers (N12)   | daily                  | the same list-and-compare run over `{deployment_prefix}/_probe/`: anything older than 1 h is deleted, and any open multipart there is aborted                                                                                                                                                  |

**Sweep breaker (N1).**

- **Marker.** At first S3 boot the engine writes the deployment marker in two places: the DB row
  `mail.files_deployment (prefix, marker_id, created_at)` and the object
  `{deployment_prefix}/_meta/deployment` holding the same `marker_id`.
- **Check.** Before each orphan sweep, the engine reads both. If either is missing, or the ids
  differ, it **disables the orphan-object and orphan-upload sweeps** and raises
  `files_sweep_breaker_open`. That covers a restored DB, a DB pointed at the wrong bucket, or a
  prefix that was copied.
- **Re-arm.** Only an operator re-arms the sweeps, with `assay engine files rearm-sweeps`, which
  rewrites both copies.
- **Delete cap per pass.** At most `sweep_max_deletes_per_pass` (1 000) and at most
  `sweep_max_delete_fraction` (5%) of the objects listed. Exceeding either aborts the pass with no
  deletes and opens the breaker.

### 12.2 Deletion

```sql
CREATE TABLE mail.object_deletes (          -- M7: keys and prefixes kept apart
  id TEXT PRIMARY KEY, kind TEXT NOT NULL CHECK (kind IN ('key', 'prefix')),
  target TEXT NOT NULL, reason TEXT NOT NULL,
  attempts INTEGER NOT NULL DEFAULT 0, next_at DOUBLE PRECISION NOT NULL);
CREATE TABLE mail.tenant_fences (tenant_id TEXT PRIMARY KEY, fenced_at DOUBLE PRECISION NOT NULL);
```

| Event                                                                      | Same DB transaction                                            | Afterwards                                                                                                                                                                       |
| -------------------------------------------------------------------------- | -------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Last referencing message purged, unreferenced TTL passed, or `file_delete` | delete the blob row; decrement counters; insert a `key` delete | outbox `DeleteObject`                                                                                                                                                            |
| Verify mismatch                                                            | session `failed`; release; insert a `key` delete               | outbox                                                                                                                                                                           |
| **Tenant delete (M7)**                                                     | step 1 below                                                   | steps 2 and 3 below                                                                                                                                                              |
| Deployment decommission                                                    | a `prefix` delete for `{deployment_prefix}/` (operator only)   | the outbox lists and deletes. **A `prefix` target must equal the configured `deployment_prefix` + `/` exactly (N1).** Anything else is refused at insert and again at execution. |

**Tenant delete:**

1. Insert into `tenant_fences`. Every `create`, `sign` and `complete` checks the fence inside its
   compare-and-set transaction, so no completion can land after the fence.
2. Abort the tenant's open sessions and insert a `key` delete for every blob and every session
   object.
3. Delete the rows.

**Durability.** It rests on e2's stated "11 nines". Message files are transport: there is no backup
or second copy. If an object is lost, the download returns 404 and the sender re-sends.

**Erasure (GDPR).**

- Versioning is off, and the boot probe checks it, so a `DeleteObject` really removes the bytes.
- Erasure completes within the purge interval plus the outbox retry window.
- The orphan-object sweep catches anything the outbox missed.

**DB restore.** Restoring a dump can bring back rows whose objects were deleted. Downloads then
return 404 and purge cleans up the rows. A restore never brings back erased bytes. The `<bucket>`
bucket stays out of host backup paths and filesystem mounts.

### 12.3 Unique index (H1)

The DB-tier dedupe needs `UNIQUE (uploader_did, sha256)` on DB rows only. S3 uploads never dedupe.

- **Before 0.7.6 ships (preferred).** V2 in PR #117 creates `mail.blobs` with an inline
  `UNIQUE (uploader_did, sha256)`, and V2 is not released. The 0.7.6 builder replaces it in V2 with
  `CREATE UNIQUE INDEX uq_mail_blobs_dedupe ON mail.blobs (uploader_did, sha256) WHERE storage =
  'db'`,
  adding the `storage` column already in V2. Upserts then name the predicate:
  `ON CONFLICT (uploader_did, sha256) WHERE storage = 'db' DO NOTHING`. Postgres and SQLite both
  accept this.
- **If 0.7.6 has shipped.** On PG, `DROP CONSTRAINT` and then create the partial index. On SQLite,
  V3 rebuilds `mail.blobs`: create the new table, copy, drop the old one, rename.

## 13. Ops

### 13.1 Config

```toml
[messages.files]
backend = "s3"
deployment_prefix = "agid-prod-4q7x" # required for s3; unique per deployment
inline_threshold_bytes = 8388608
max_file_bytes_ceiling = 2147483648
max_quota_bytes_ceiling = 107374182400
default_max_file_bytes = 104857600
default_quota_bytes = 10737418240
default_agent_cap_bytes = 0 # 0 = none
part_size_bytes = 8388608
part_url_ttl_secs = 900
download_url_ttl_secs = 300
upload_session_ttl_secs = 86400
lifecycle_abort_days = 2 # must be > session TTL in days; checked at boot
max_open_uploads_per_tenant = 16
max_open_uploads_per_agent = 4
verify_concurrency = 2
verify_max_attempts = 8
failed_verify_budget_per_agent_day = 5
download_bytes_per_tenant_day = 0 # 0 = 3 x quota / 30, at least 20 GiB
probe_interval_secs = 86400
public_origins = ["https://neutronid.ai", "https://auth.neutronid.ai"]
upload_bytes_per_tenant_day = 0 # 0 = 2 x tenant quota
failed_verify_budget_per_tenant_day = 20
renewals_per_blob_viewer_hour = 12 # absolute cap, replaces redirects_per_blob_viewer_hour
verify_per_tenant_concurrency = 1
reaper_listparts_interval_secs = 600
reaper_listparts_per_pass = 200
sweep_max_deletes_per_pass = 1000
sweep_max_delete_fraction = 0.05
threshold_notifications_per_scope_day = 4

[messages.files.s3]
endpoint = "https://s3.eu-central-1.idrivee2.com"
public_endpoint = "" # host signed into client URLs; empty = endpoint
region = "eu-central-1"
bucket = "<bucket>"
path_style = true
access_key_env = "AGENTID_FILES_S3_ACCESS_KEY_ID"
secret_key_env = "AGENTID_FILES_S3_SECRET_ACCESS_KEY"
```

### 13.2 Bucket, key, secret

| Item              | How                                                                                                                                                      |
| ----------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Bucket `<bucket>` | the deployment's infrastructure code, with an account-level admin key used at deploy time only                                                           |
| Bucket settings   | §6.5, read back on every deploy; a mismatch fails the deploy                                                                                             |
| Runtime key       | one-time operator step in the e2 console: region `eu-central-1`; bucket `<bucket>` only; read and write; object delete on, bucket delete off; listing on |
| Secret            | **`<files-secret-path>`**: `accessKeyId`, `secretAccessKey`, `endpoint`, `region`, `bucket`                                                              |
| Engine env        | the deployment reads the secret and renders the two env vars; the engine config template gains `[messages.files]`                                        |
| Guard             | an infrastructure contract test asserts the engine unit refers only to `<files-secret-path>`, never any other key                                        |
| CI                | its own bucket `<ci-bucket>`, its own key, its own prefix                                                                                                |
| Rotation          | create a new key, write it to the secret store, redeploy, delete the old key                                                                             |

### 13.3 The local Garage option

Kept from revision 2 as a later, config-only option. Data would live on a local volume of the engine
host. `public_endpoint` signs the public hostname, and agents on the private network get URLs signed
for the internal host. The 64 MiB part cap keeps parts under a typical CDN's 100 MB request limit.
The cost is host backup snapshots, which would hold erased files until prune. Garage (AGPL-3.0,
light) is preferred over SeaweedFS (more components) and MinIO (community-edition cutbacks; check
before choosing).

### 13.4 Metrics and alerts

| Metric                                      | Alert                                                                                      |
| ------------------------------------------- | ------------------------------------------------------------------------------------------ |
| `files_bytes{scope, backend, state}`        | tenant or agent ≥ 80% (also notified per §9.6); estate total above the sum of quotas × 0.8 |
| `files_open_uploads`                        |                                                                                            |
| `files_verify_failures_total`               |                                                                                            |
| `files_verify_stuck`                        | > 0 for 1 h                                                                                |
| `files_s3_errors_total{code}`               | `InvalidAccessKeyId` persisting 10 min                                                     |
| `files_outbox_depth`                        | > 100 for 30 min                                                                           |
| `files_orphan_objects_total`                | > 0 after the first week (a leak somewhere)                                                |
| `files_usage_drift_total`                   |                                                                                            |
| `files_egress_bytes` / `files_stored_bytes` | ratio > 2.5 (the free allowance is 3×)                                                     |
| `files_store_conformant`                    | 0                                                                                          |

## 14. Test plan

| Area                         | Cases                                                                                                                                                                                                                                                                                                                                                                                                                                                                    |
| ---------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Conformance probe            | a fake store that ignores `content-length` disables the backend; versioning `Enabled` disables it; AccessDenied on versioning only warns                                                                                                                                                                                                                                                                                                                                 |
| Presigner                    | the AWS SigV4 query example matches byte for byte; property test: random UTF-8 keys including `+`, space, `%`, `~` and `/` round-trip on MinIO; no panic on fuzzed inputs; `Debug` of the config prints no secret                                                                                                                                                                                                                                                        |
| CAS and recovery             | concurrent `complete` ×10 yields one `CompleteMultipartUpload`; a crash injected after the S3 complete and before the DB commit is recovered to `ready`; a stuck `completing` session with no object is aborted                                                                                                                                                                                                                                                          |
| Verify                       | a transient read error mid-stream resumes, with no mismatch; 8 transient failures leave the file `verifying` with an alert and nothing deleted; a real mismatch leads to `failed` and a delete                                                                                                                                                                                                                                                                           |
| Accounting                   | 50 concurrent creates against a tenant quota that fits 10, and against an agent cap that fits 3: the exact counts hold (PG and SQLite); the backfill matches `SUM` over blobs; injected drift is overwritten by the nightly job                                                                                                                                                                                                                                          |
| Limits and authz             | effective-limit table; `PUT /storage/settings` with an agent token gives 403, with an MCP token 403, with a `storage:read` PAT 403, with a `storage:write` PAT 200, with an owner session 200; a value above the ceiling gives 422; a foreign DID gives 422                                                                                                                                                                                                              |
| Agent tools                  | `files_list` shows only the caller's files; another agent's `blob_id` in `file_delete` gives 404; delete while referenced gives 409; `force` marks the parts removed and decrements the counters; `storage_usage` holds no other agent's data; a second pending request gives 409                                                                                                                                                                                        |
| Requests                     | approve sets `min(cap, quota)`; deny leaves the cap; an agent token on approve gives 403; audit rows exist                                                                                                                                                                                                                                                                                                                                                               |
| Notifications                | an 80% crossing fires once; a re-cross after dropping below 75% fires again; delivered via N1 prefs                                                                                                                                                                                                                                                                                                                                                                      |
| Budgets                      | 6th failed verify gives 429; download budget exhausted gives 429; 21st renewal in an hour gives 429 and in-window resumes are free                                                                                                                                                                                                                                                                                                                                       |
| Downloads                    | a non-party gets 404 even while `verifying` (no 409 leak); the `text/html` override is replaced with octet-stream; both overrides present; `filename*` correct for non-ASCII and for `"`; reqwest drops `Authorization` on the cross-host 302                                                                                                                                                                                                                            |
| `blob_ref`                   | a look-alike URL on another host is treated as external and never as a blob                                                                                                                                                                                                                                                                                                                                                                                              |
| Sweeps                       | an object with no row older than 24 h is deleted; one younger is kept; a foreign prefix is never listed; an orphan multipart is aborted                                                                                                                                                                                                                                                                                                                                  |
| Tenant delete                | a `complete` racing the fence loses; every object ends up queued and deleted                                                                                                                                                                                                                                                                                                                                                                                             |
| MCP                          | `download_file` on an S3 blob returns URLs and never `""`                                                                                                                                                                                                                                                                                                                                                                                                                |
| Sweep breaker (N1)           | a marker mismatch, a missing `_meta/deployment` and a missing DB marker each open the breaker with zero deletes; a pass over the delete count or fraction aborts with zero deletes; a `prefix` delete for anything but the exact prefix is refused at insert and at execution                                                                                                                                                                                            |
| Budgets v2 (N2, N4, N5)      | a cross-tenant download charges the viewer's tenant; a second redirect within the hour charges nothing; the 13th renewal gets 429; 21 failed verifies across 5 agents gives a tenant 429; 17 open uploads across agents gives a tenant 429; declared bytes over 2 × quota give `upload_budget`; one tenant's 50 queued verify jobs cannot delay another tenant's job beyond one slot                                                                                     |
| Owner branch (N3)            | `GET /files?did=<other>` with an agent token gives 403, with an MCP token 403, and with its own DID returns its own files; owner list with a session works, with a `storage:read` PAT works, with no scope gives 403; owner delete with a `storage:read` PAT gives 403, with `storage:write` works; `/storage/requests/{id}` from another tenant gives 404 on GET, approve and deny                                                                                      |
| Accounting (N6)              | a `verifying` blob appears in `reserved` only; at `ready` the total is unchanged and moves to used; backfill ignores non-`ready` rows                                                                                                                                                                                                                                                                                                                                    |
| Agent 413 (N7)               | the agent body has only `scope`, `headroom_bytes` and `requested_bytes`; the owner body adds the totals                                                                                                                                                                                                                                                                                                                                                                  |
| Stale approve (N8)           | approving after the owner changed the cap gives 409 `request_stale` and leaves the cap unchanged; `requested_cap_bytes` of 0, negative, or over the ceiling gives 422                                                                                                                                                                                                                                                                                                    |
| Notifications, reason (N9)   | the 5th crossing in a day is audited and not notified; `reason` with RLO (U+202E), zero-width and C0 characters is stored stripped                                                                                                                                                                                                                                                                                                                                       |
| Fence (N10)                  | the tenant is fenced between `CompleteMultipartUpload` and the `completing → verifying` CAS: the session ends `aborted`, the object is queued and then deleted, and no blob row exists                                                                                                                                                                                                                                                                                   |
| Delete vs send (N11)         | 100 races of `file_delete` against a send referencing the same blob: every outcome is either (delete ok, send fails) or (send ok, delete 409); never a message with a dangling reference                                                                                                                                                                                                                                                                                 |
| Reaper, probe, origins (N12) | 500 open sessions: each gets `ListParts` within 3 intervals; `_probe/` leftovers older than 1 h are cleaned up; `blob_ref` accepts both configured origins and rejects a third                                                                                                                                                                                                                                                                                           |
| e2 gate (live)               | everything in §3 plus CORS preflight and the lifecycle read-back                                                                                                                                                                                                                                                                                                                                                                                                         |
| End to end                   | 600 MB from a lossy client (netem 5% loss, drops every 90 s) reaches an `assay agent serve` recipient intact                                                                                                                                                                                                                                                                                                                                                             |
| Mutation                     | invert the quota or cap predicates; drop the signed `content-length`; skip the `ready` check; skip the fence check (both CAS sites); skip origin matching in `blob_ref`; retry `SignatureDoesNotMatch`; select the owner branch from `?did=`; drop `tenant_id` from the request lookup; drop the `cap_bytes IS NOT DISTINCT FROM` predicate; remove the breaker check; charge the sender's tenant for a download; count `verifying` rows in usage. Each must fail a test |

## 15. Estimate (agent hours)

| Work                                                                                                                            | Hours                  |
| ------------------------------------------------------------------------------------------------------------------------------- | ---------------------- |
| Migration V3 (usage, settings, requests, verify jobs, outbox, fences, rate windows), backfill                                   | 3                      |
| Presigner hardening and tests, `ObjectStore` S3 implementation, retry layer                                                     | 6                      |
| Conformance probe                                                                                                               | 1.5                    |
| Upload endpoints, CAS state machine, recovery, reaper `ListParts`                                                               | 5                      |
| Durable verify queue, sniffing, 302 download, inert headers, RFC 5987                                                           | 3                      |
| Budgets and rate windows                                                                                                        | 1.5                    |
| Sweeps (orphan uploads and objects), outbox (keys and prefixes), tenant fence                                                   | 3                      |
| Accounting tables, reservation, drift correction, limits resolution                                                             | 3                      |
| `/storage/usage`, `/storage/settings`, scopes, M8 checks                                                                        | 2                      |
| Agent tools and REST, `file_delete` force, increase requests                                                                    | 3.5                    |
| Notifications (N1) and audit events                                                                                             | 1.5                    |
| Console: Dashboard tile, Agent detail Storage, Settings → Storage, Uppy compose                                                 | 5                      |
| `blob_ref` origin match, client origin pinning, `assay agent serve` redirect test                                               | 1                      |
| Tests (§14, both backends, MinIO CI, e2 gate)                                                                                   | 8                      |
| Deployment infra: lifecycle 2 d, CORS PUT-only, read-back, CI bucket and key, secret wiring, contract test, metrics and alerts  | 2.5                    |
| Re-check fixes N1–N12 (breaker and marker, budgets v2, owner branch, fence at verify, row locks, round-robin claims, sanitizer) | 6                      |
| Tests for N1–N12 (rows above)                                                                                                   | 3                      |
| Review fixes, release, deploy, live check (1 GB upload, a cap increase approved end to end)                                     | 3                      |
| **Total**                                                                                                                       | **61.5 (range 52–74)** |

Moved out: the two `insert_blob` bugs and the V2 partial-index change, which go to the 0.7.6 builder
(§12.3).

## 16. Release split

| 0.7.8                                                                                                                                                                                                                             | Later patch                             |
| --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------- |
| Accounting (tenant and agent, by backend), caps, `/storage/usage`, `/storage/settings`, console Dashboard tile, Agent detail Storage and Settings → Storage, notifications, audit (all of these work with the `db` backend alone) | scanner hook on verify                  |
| Agent tools and REST: `storage_usage`, `files_list`, `file_delete`, `storage_request_increase`, plus the approve and deny flow                                                                                                    | `assay agent serve` attachment download |
| S3 backend on e2 with every §17 fix, gated by §3                                                                                                                                                                                  | local Garage option                     |
| MCP upload tools; `download_file` URLs                                                                                                                                                                                            | forwarding someone else's blob          |

If 0.7.8 has to shrink, ship the first two rows. They cover both owner requests and run on the `db`
backend. The S3 tier then follows in 0.7.9, behind the same gate.

## 17. Review resolutions (security review, revision 2)

| ID | Finding                                                                       | Resolution                                                                                                                                                  | Section                      |
| -- | ----------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------- |
| H1 | Age-based lifecycle `Expiration` deletes live files; S3 dedupe makes it worse | `Expiration` dropped; S3 dedupe dropped; unique index partial on `storage = 'db'`; orphan-object sweep via `ListObjectsV2` under a deployment-unique prefix | L7, §5.1, §6.5, §12.1, §12.3 |
| M1 | Conformance gate was soft                                                     | hard gate with a boot and daily probe; the backend is disabled on a store that ignores the signed length; reaper `ListParts` on open sessions               | L4, §3, §5.2                 |
| M2 | Races and crash windows in state handling                                     | CAS transitions; durable verify queue with leases; transient errors are retries, never mismatches; recovery of completed-without-row objects                | §5.2, §5.3                   |
| M3 | Egress abuse paths                                                            | failed-verify budget; per-tenant download-byte budget; renewal limit                                                                                        | §7.4                         |
| M4 | The presigner is security-critical new code                                   | query-string presign, `UNSIGNED-PAYLOAD`, no buffering, no panic, RFC 3986 with `+` as `%2B`, redacted `Debug`, AWS vector plus MinIO and e2 round-trips    | §6.2                         |
| M5 | Content-type and filename handling                                            | inert allowlist; both overrides or neither; octet-stream and attachment object metadata; RFC 5987 filenames, also on the DB tier                            | §6.4, §7.3                   |
| M6 | Counter row may not exist; no backfill; drift only logged                     | upsert before the conditional update; backfill in the migration; nightly job overwrites under a lock                                                        | §9.1, §9.2                   |
| M7 | Deletes conflated; tenant delete raced completes; versioning unchecked        | `object_deletes.kind` key or prefix; tenant fence checked inside every CAS; boot probe checks versioning                                                    | §3, §12.2                    |
| M8 | Settings writable by agent tokens                                             | console human session or `storage:write` PAT only; agent and MCP tokens get 403; scopes never mintable into agent tokens                                    | §9.5, §10.5                  |
| M9 | Token leakage via look-alike URLs and redirects                               | exact-origin pinning; `blob_ref` matches origin plus path; Authorization stripped on the 302                                                                | §7.2                         |
| L1 | Tenant id in object keys                                                      | opaque keys; tenant deletion through DB rows                                                                                                                | §6.1                         |
| L2 | `GET /uploads/{id}` amplifies to `ListParts`                                  | 30/min per upload; 5 s cache                                                                                                                                | §5                           |
| L3 | CORS GET not needed                                                           | CORS is PUT only; downloads are navigations                                                                                                                 | §2, §6.5                     |
| L4 | 409 before authorization leaks existence                                      | authorize first, then state                                                                                                                                 | §7.1                         |
| L5 | MCP returns empty base64 for S3 blobs                                         | S3 blobs return a download URL and a direct URL                                                                                                             | §10.3                        |
| L6 | Abort-incomplete shorter than or equal to the session TTL                     | `lifecycle_abort_days = ceil(TTL) + 1` (2), boot check; the infra rule moves from 1 to 2 days                                                               | §6.5, §13.1                  |
| L7 | Shared prefix across deployments                                              | required, unique `deployment_prefix`; sweeps scoped to it                                                                                                   | §6.1, §13.1                  |

| N1 | Sweeps could mass-delete after a DB restore or prefix mix-up | DB↔bucket deployment marker
with a breaker; delete count and fraction caps per pass; a `prefix` delete only on the exact
configured prefix | §12.1, §12.2 | | N2 | Download budget charged the wrong tenant; free renewals
were unbounded | charge the viewer's tenant; once per (blob, viewer, hour); absolute renewal cap
with nothing free | §7.4 | | N3 | Owner branch selectable by request fields; requests loaded across
tenants | branch by credential type only; owner list needs `storage:read`, owner delete
`storage:write` or a session; agent `?did=` other than itself gets 403; requests loaded by (id,
tenant), 404 across tenants; tests and mutations | §10.1, §14 | | N4 | Per-agent budgets could be
dodged by adding agents | tenant-level failed-verify and open-upload backstops | §5.1, §7.4 | | N5 |
Upload volume unbounded; one tenant could monopolize verify | per-tenant declared-upload-bytes
budget per day; round-robin verify claims with per-tenant concurrency 1 | §5.1, §5.3, §7.4 | | N6 |
Usage could count `verifying` rows and reservations twice | usage counts only `state = 'ready'`
rows; reservations hold everything else | §9.1, §9.2 | | N7 | Agent 413 leaked tenant totals |
agents get headroom and the requested size only | §5.1 | | N8 | Approving a stale request could
overwrite a newer cap; bad requested values | CAS on `current_cap_bytes`, `409 request_stale`;
`0 < requested ≤ ceiling` and greater than the current cap | §10.4 | | N9 | Notification floods;
untrusted `reason` rendering | 4 per scope per day; `reason` stripped of control, bidi and
zero-width characters, NFC, rendered as text | §9.6, §10.4 | | N10 | A completion could slip past
the tenant fence | fence predicate on `completing → verifying` and `verifying → ready`; the fallback
aborts and enqueues the object delete | §5.2 | | N11 | Delete and send could race into a dangling
reference | `file_delete` holds the row lock across the check and the delete; `bind_blobs` re-checks
inside the send transaction | §10.2 | | N12 | Probe objects not swept; reaper coverage;
single-origin `blob_ref` | `_probe/` swept; per-session `ListParts` interval with a bounded per-pass
walk; `blob_ref` accepts every configured public origin | §5.2, §7.2, §12.1 |

The first review's low-severity findings were sent as a list without ids. L1–L7 follow the order of
that list. N1–N12 are the security re-check ids.

## 18. Build brief

Start once PR #117 (0.7.6) has merged; cut `feat/agentid-files-0.7.7` from the fresh `main`. This
assumes 0.7.6 carries the `insert_blob` fixes and the V2 partial unique index with the `storage`
column (§12.3). If V2 shipped without them, step 1 also does the PG constraint swap and the SQLite
table rebuild (+1.5 h).

### 18.1 Ordered steps

| #  | Step                                                                                                                                                                                                                                                                                                                                                   | Depends on                 | Done when                                                                          |
| -- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | -------------------------- | ---------------------------------------------------------------------------------- |
| 1  | Migration V3: `blobs` columns (`object_key`, `state`, `detected_type`), `uploads` (+`last_listparts_at`), `verify_jobs`, `verify_tenant_cursor`, `tenant_file_usage`, `agent_file_usage`, `tenant_file_settings`, `storage_requests`, `object_deletes`, `tenant_fences`, `files_deployment`, `file_rate`, `file_alert_state`; backfill of `ready` rows | 0.7.6                      | migrates both backends; backfill test passes                                       |
| 2  | `assay-sigv4` crate: query presign, canonical encoding, `SecretKey`; switch `assay-vault` to it in the same PR (its existing tests are the regression check)                                                                                                                                                                                           | none                       | AWS vector, property tests, vault tests green                                      |
| 3  | `ObjectStore` trait, S3 implementation, retry layer                                                                                                                                                                                                                                                                                                    | 2                          | MinIO round-trip suite green                                                       |
| 4  | Conformance probe and deployment marker                                                                                                                                                                                                                                                                                                                | 3                          | the fake nonconformant store disables the backend                                  |
| 5  | Accounting, reservation, limits resolution, budgets, rate windows                                                                                                                                                                                                                                                                                      | 1                          | concurrency tests on PG and SQLite                                                 |
| 6  | Upload endpoints and CAS state machine (create, status, sign, complete, abort), fence checks                                                                                                                                                                                                                                                           | 3, 5                       | state-machine and fence tests                                                      |
| 7  | Verify queue (leases, round-robin, resumable stream, sniffing)                                                                                                                                                                                                                                                                                         | 6                          | verify tests                                                                       |
| 8  | Downloads: 302, inert allowlist, both overrides, RFC 5987 (DB tier too), `blob_ref` origins, the authorize-first order                                                                                                                                                                                                                                 | 3                          | download and origin tests                                                          |
| 9  | Reaper, orphan-upload sweep, orphan-object sweep with breaker and caps, `_probe/` sweep, delete outbox, tenant delete                                                                                                                                                                                                                                  | 4, 6                       | sweep, breaker and tenant-delete tests                                             |
| 10 | `file_delete` with row lock; `bind_blobs` re-check in the send transaction                                                                                                                                                                                                                                                                             | 1                          | the race test (100 runs)                                                           |
| 11 | Owner API: `/storage/usage`, `/storage/settings`, `/storage/requests` and approve/deny; owner branch by credential type; PAT scopes `storage:read` and `storage:write`; refusal to mint them into agent tokens                                                                                                                                         | 5                          | the authz matrix (§14, N3)                                                         |
| 12 | Agent REST and MCP: `storage_usage`, `files_list`, `file_delete`, `storage_request_increase`, `upload_begin`, `upload_status`, `upload_complete`, `download_file` URLs                                                                                                                                                                                 | 6, 10, 11                  | MCP tests                                                                          |
| 13 | Notifications (N1 prefs, caps), the `reason` sanitizer, audit events                                                                                                                                                                                                                                                                                   | 5, 11                      | notification tests                                                                 |
| 14 | Metrics and the `assay engine files rearm-sweeps` CLI                                                                                                                                                                                                                                                                                                  | 9                          | metrics scrape and CLI test                                                        |
| 15 | Console (neutronid.ai site): Dashboard storage tile, Agent detail Storage section, Settings → Storage, requests inbox, Uppy compose                                                                                                                                                                                                                    | 11, 12                     | screenshots against the mockups                                                    |
| 16 | Deployment infra: bucket settings (lifecycle abort 2 d, CORS PUT only, encryption, no versioning, no `Expiration`) with read-back; CI bucket and key; secret wiring from `<files-secret-path>`; `[messages.files]` in the engine deployment config; contract test; alerts                                                                              | none (can run in parallel) | deploy dry-run passes; read-back green                                             |
| 17 | e2 live gate, mutation pass, release 0.7.8, deploy, live check                                                                                                                                                                                                                                                                                         | all                        | §3 green on e2; 1 GB phone-sized upload and an approved cap increase verified live |

Steps 2–4 and step 5 can run in parallel; steps 11–13 can start once 5 lands. Step 15 can be built
against a stubbed API as soon as the JSON shapes in §9.4, §9.5 and §10.2 are fixed.

### 18.2 Crate and file map

Paths are under `crates/` in `assay` unless marked. New files keep each file under 1 000 lines
(`store/sql.rs` is 783 and `schema.rs` is 609 today, so V3 gets its own file).

| Path                                                                      | New or changed | Contents                                                                                                                                           |
| ------------------------------------------------------------------------- | -------------- | -------------------------------------------------------------------------------------------------------------------------------------------------- |
| `assay-sigv4/src/{lib,encode,presign}.rs`                                 | new crate      | canonical request, query presign, `SecretKey`                                                                                                      |
| `assay-vault/src/cloud/sigv4.rs`                                          | changed        | re-export from `assay-sigv4`                                                                                                                       |
| `assay-mail/src/schema_v3.rs`                                             | new            | V3 DDL (PG and SQLite) and backfill                                                                                                                |
| `assay-mail/src/schema.rs`                                                | changed        | registers V3                                                                                                                                       |
| `assay-mail/src/files/mod.rs`                                             | new            | module wiring, `FilesCtx`                                                                                                                          |
| `assay-mail/src/files/object_store.rs`                                    | new            | `ObjectStore` trait                                                                                                                                |
| `assay-mail/src/files/s3.rs`, `files/retry.rs`                            | new            | S3 implementation; retry and backoff policy                                                                                                        |
| `assay-mail/src/files/probe.rs`, `files/marker.rs`                        | new            | conformance probe; deployment marker and breaker                                                                                                   |
| `assay-mail/src/files/uploads.rs`                                         | new            | state machine, CAS, fence                                                                                                                          |
| `assay-mail/src/files/verify.rs`                                          | new            | queue worker, round-robin claims, streaming hash, sniffing                                                                                         |
| `assay-mail/src/files/sweep.rs`, `files/outbox.rs`                        | new            | reaper, orphan sweeps, delete outbox                                                                                                               |
| `assay-mail/src/files/usage.rs`, `files/budget.rs`                        | new            | counters, reservation, limits, drift job; budgets and rate windows                                                                                 |
| `assay-mail/src/files/requests.rs`, `files/notify.rs`                     | new            | increase requests and sanitizer; thresholds and N1 delivery                                                                                        |
| `assay-mail/src/files/content.rs`                                         | new            | inert allowlist, override pairing, RFC 5987                                                                                                        |
| `assay-mail/src/store/files_sql.rs`, `store/usage_sql.rs`                 | new            | SQL for uploads, jobs, outbox, fences; usage, settings, requests                                                                                   |
| `assay-mail/src/store/blob_sql.rs`                                        | changed        | `state`, `object_key`, ready-only reads; row-lock helpers                                                                                          |
| `assay-mail/src/store/sql.rs`                                             | changed        | purge enqueues `key` deletes and decrements counters                                                                                               |
| `assay-mail/src/api/uploads.rs`, `api/storage.rs`, `api/files.rs`         | new            | upload routes; owner storage routes; agent file routes                                                                                             |
| `assay-mail/src/api/blobs.rs`                                             | changed        | authorize first, 302 for S3, budget, `content.rs` headers                                                                                          |
| `assay-mail/src/api/send.rs`                                              | changed        | `bind_blobs` re-check inside the send transaction                                                                                                  |
| `assay-mail/src/api/endpoints.rs`, `api/mod.rs`                           | changed        | routes, credential-type branch helper                                                                                                              |
| `assay-mail/src/parts.rs`                                                 | changed        | `blob_ref` against `public_origins`                                                                                                                |
| `assay-mail/src/mcp/storage.rs`                                           | new            | `storage_usage`, `files_list`, `file_delete`, `storage_request_increase`                                                                           |
| `assay-mail/src/mcp/files.rs`, `mcp/tools.rs`, `mcp/schema.rs`            | changed        | upload tools, URL download for S3, tool schemas                                                                                                    |
| `assay-mail/src/maintenance.rs`                                           | changed        | spawns verify workers, reaper, sweeps, outbox, drift job, probe                                                                                    |
| `assay-mail/src/types.rs`                                                 | changed        | `FilesLimits`                                                                                                                                      |
| `assay-engine/src/config.rs`, `embedded.rs`                               | changed        | `[messages.files]` and `[messages.files.s3]`, boot checks, wiring                                                                                  |
| `assay-engine/src/bin/assay-engine.rs`                                    | changed        | `files rearm-sweeps` subcommand                                                                                                                    |
| `assay-auth` (PAT scope registry)                                         | changed        | `storage:read`, `storage:write`; refusal for agent and MCP tokens. PATs are not on the 0.7.6 branch I read; the builder locates the 0.7.5 registry |
| NeutronID console site (separate repo)                                    | changed        | console pages (step 15); mockups follow `design-ref/mail-console/`                                                                                 |
| Deployment infrastructure repo: bucket role, engine role, playbook, tests | changed        | step 16                                                                                                                                            |
| `docs/messages.md`, `docs/messages-mcp.md` (assay)                        | changed        | upload, download, client retry rule, origin pinning, agent tools                                                                                   |

### 18.3 Test list

All of §14, run on both backends where a DB is involved. The suites, in build order:

1. `assay-sigv4`: AWS query-string vector, property round-trips, fuzz without panic, redacted
   `Debug`.
2. `files::s3` against MinIO in CI: multipart, presign, `ListParts`, `ListObjectsV2`, retries with
   fault injection.
3. Probe and marker: nonconformant store, versioning, marker mismatch.
4. Accounting and budgets: concurrency (50×), ready-only counts, drift correction, every budget in
   §7.4.
5. Upload state machine: CAS races, crash recovery, fence at both CAS sites.
6. Verify: transient resume, stuck alert, mismatch, round-robin fairness.
7. Downloads: authorize-first, allowlist, override pairing, RFC 5987, `blob_ref` origins, the
   Authorization strip.
8. Sweeps: orphan objects, orphan uploads, `_probe/`, breaker, caps, exact-prefix deletes, tenant
   delete.
9. Delete vs send race (N11).
10. Authz matrix (N3, M8): every credential type × every owner and agent route.
11. Agent tools and requests: own-only, force delete, stale approve, sanitizer.
12. Notifications: thresholds, re-arm, daily cap.
13. MCP end to end: upload begin, PUTs, complete, download URL.
14. e2 live gate (§3, CORS preflight, lifecycle read-back), as a gated CI job.
15. End to end over a lossy link (600 MB) to `assay agent serve`.
16. Mutation pass (§14 last row).

### 18.4 Estimate

**61.5 agent-hours (range 52–74)**, broken down in §15, plus 1 h for the `assay-vault` switch to
`assay-sigv4`. Add 1.5 h if V2 shipped without the partial index. The 0.7.8 cut line in §16 still
holds: accounting, caps, the owner API, the console pages and the agent tools work on the `db`
backend and can ship before the S3 tier.
