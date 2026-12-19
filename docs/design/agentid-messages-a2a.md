# NeutronID Messages over A2A

Status: approved design, revision 2 (recipient delivery, push, outbound URL guard, retirement map).
Target: assay-engine 0.7.6, a patch release. Baseline code: `crates/assay-mail` on `main`.

## 1. Decisions

| #   | Decision                                                                                                                                                                                                                                                                                                                                                                                                                  |
| --- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| D1  | Target **A2A v1.0.1** (released 2026-05-28), JSON-RPC binding only. The method is `SendMessage`, not `message/send`; parts are the unified v1.0 `Part`, not `TextPart`/`FilePart`/`DataPart`. Those are v0.3 names. No 0.3 compatibility shim.                                                                                                                                                                            |
| D2  | One A2A endpoint **per DID**, at `https://neutronid.ai/{tenant}/{slug}/a2a`, beside the existing `did.json` and `agent-card.json`. The path names the recipient, so the `tenant` routing field is not used.                                                                                                                                                                                                               |
| D3  | NeutronID always answers `SendMessage` with a **Task**, never a direct Message. Task = one message and its replies; `contextId` = thread. Delivery state drives task state.                                                                                                                                                                                                                                               |
| D4  | A2A content is canonical: every message is stored as **parts** in a new table. Existing messages are backfilled as one text part. `body` stays as a plain-text projection.                                                                                                                                                                                                                                                |
| D5  | Files: inline `raw` up to 256 KiB a part and 1 MiB a message; larger files are uploaded first and sent as a `url` part pointing at a NeutronID blob, with `sha256` and `size` in part metadata. Blobs live in the database (`mail.blobs`), 25 MiB cap, behind a `BlobStore` trait.                                                                                                                                        |
| D6  | Grants, hop cap, rate limits, audit and untrusted-data framing run through the **same `deliver()` path** as REST and MCP. The A2A handler is a translator, not a second send implementation.                                                                                                                                                                                                                              |
| D7  | Rename is user-facing only: REST moves to `/api/v1/engine/messages` with **no `/mail` alias** (hard cutover, callers updated in the same release train). Crate name, DB schema `mail` and module key `mail` stay, because renaming them strands data.                                                                                                                                                                     |
| D8  | Agent cards become A2A v1.0 conformant. Card bytes change, so every existing card signature lapses until the runtime re-signs, now as a spec JWS (`EdDSA`, detached, RFC 8785 canonical card).                                                                                                                                                                                                                            |
| D9  | **Recipient delivery is in scope.** A principal may register one delivery endpoint: `a2a` (NeutronID forwards `SendMessage` to the recipient's own A2A server) or `webhook` (a doorbell that never carries the message body: CloudEvents 1.0 JSON, signed per Standard Webhooks). Delivery runs from a durable queue with retries and backoff, idempotent by `webhook-id`. Section 9.                                     |
| D10 | **A2A push notifications to the sender are supported** (`capabilities.pushNotifications = true`, the four push-config methods). A sender waits for a reply without polling. The 20 s bounded wait on `SendMessage` stays. Section 10.                                                                                                                                                                                     |
| D11 | Every URL NeutronID calls (delivery endpoints, push configs) passes one **outbound URL guard**: https only unless an operator allowlists the origin, resolved addresses checked against private, loopback, link-local, CGNAT and metadata ranges, the checked address pinned for the connection, no redirects, short timeouts, capped response read. Secrets are encrypted at rest, never logged, shown once. Section 11. |
| D12 | The `message_send` grant is enforced **server-side on every send**, on all three faces (MCP, REST, A2A), with group usersets honoured. A sender-side check governs only well-behaved senders and is retired. Section 12.                                                                                                                                                                                                  |

## 2. A2A v1.0.1, what we rely on

Verified against `a2aproject/A2A` tag `v1.0.1`: `specification/a2a.proto` and
`docs/specification.md`. Context7 was unavailable (quota), so the GitHub source was used directly.

- **Message**: `messageId` (required, client-generated), `contextId`, `taskId`, `role` (`ROLE_USER`
  | `ROLE_AGENT`), `parts` (required), `metadata` (Struct), `extensions`, `referenceTaskIds`.
- **Part**: exactly one of `text` | `raw` (bytes, base64 in JSON) | `url` | `data` (any JSON value),
  plus `mediaType`, `filename`, `metadata`. No `kind` discriminator.
- **SendMessageRequest**: `tenant`, `message`, `configuration` (`acceptedOutputModes`,
  `taskPushNotificationConfig`, `historyLength`, `returnImmediately`), `metadata`.
  **SendMessageResponse**: one of `task` | `message`.
- **Task**: `id`, `contextId`, `status` (`state`, `message`, `timestamp`), `artifacts`, `history`,
  `metadata`. States: `SUBMITTED`, `WORKING`, `COMPLETED`, `FAILED`, `CANCELED`, `INPUT_REQUIRED`,
  `REJECTED`, `AUTH_REQUIRED` (all prefixed `TASK_STATE_`).
- **Blocking**: `returnImmediately` unset means the server MUST wait for a terminal or interrupted
  state. See D3 and section 5.3 for how a relay handles this.
- **Methods (JSON-RPC)**: `SendMessage`, `SendStreamingMessage` (SSE), `GetTask`, `ListTasks`,
  `CancelTask`, `SubscribeToTask`, push-config CRUD, `GetExtendedAgentCard`.
- **Service parameters**: `A2A-Version` header (missing means 0.3), `A2A-Extensions`.
- **Errors**: JSON-RPC `-32001` TaskNotFound … `-32009` VersionNotSupported; A2A reserves
  `-32001..-32099`. `-32000` stays implementation-defined.
- **AgentCard (required)**: `name`, `description`, `supportedInterfaces[]` (`url`, `protocolBinding`
  = `JSONRPC` | `GRPC` | `HTTP+JSON`, `protocolVersion`, optional `tenant`), `version`,
  `capabilities` (`streaming`, `pushNotifications`, `extensions[]`, `extendedAgentCard`),
  `defaultInputModes`, `defaultOutputModes`, `skills[]` (`id`, `name`, `description`, `tags`).
  Optional: `provider`, `securitySchemes`, `securityRequirements`, `signatures[]` (`protected`,
  `signature`, `header`), `iconUrl`, `documentationUrl`.
- **Auth (spec section 7)**: identity is out of band. The card declares `securitySchemes`
  (`apiKeySecurityScheme`, `httpAuthSecurityScheme`, `oauth2SecurityScheme` with flows including
  `authorizationCode`, `clientCredentials`, `deviceCode`, and `oauth2MetadataUrl`,
  `openIdConnectSecurityScheme`, `mtlsSecurityScheme`). The client sends credentials on every
  request; the server authenticates every request and authorises by its own policy.

Spec inconsistency to track: the proto field is `security_requirements` (JSON
`securityRequirements`, each `{ "schemes": { name: { "list": [scopes] } } }`), while the sample card
in the prose uses `"security": [{ "google": [...] }]`. We emit the proto form and check it against
the official Python SDK during the build.

## 3. Shape

```text
sender (A2A client, MCP tool, or REST)
       |  SendMessage  /  send tool  /  POST /messages
       v
+----------------------- NeutronID engine ------------------------+
|  /{t}/{s}/a2a  ---+                                            |
|  /mcp ------------+--> deliver(): authn -> grant -> hop cap   |
|  /api/v1/engine/  |      -> rate -> store parts -> event      |
|     messages -----+                                            |
|  mail.messages / parts / blobs / tasks / deliveries / audit   |
+---------------------------------------------------------------+
       |  inbox / read / ack (MCP or REST)    GetTask (A2A)
       v                                      ^
recipient (pulls)                             sender: GetTask, or push config
       ^                                      |
       |  delivery queue (mail.delivery_jobs)  |  push: StreamResponse POST
       +-- a2a: SendMessage to recipient's    +--> sender's webhook URL
           own A2A server
       +-- webhook: signed doorbell, recipient then pulls
```

NeutronID is the A2A server for every DID it issues. A message is always stored first. The recipient
reaches it in one of three ways:

| Recipient                        | How it learns of a message                                                                        |
| -------------------------------- | ------------------------------------------------------------------------------------------------- |
| No endpoint (a harness with MCP) | Pulls with MCP `inbox`/`read`, REST `/inbox`, or A2A `ListTasks`/`GetTask`.                       |
| Endpoint `kind = a2a`            | NeutronID forwards the message as an A2A `SendMessage` to the recipient's A2A server.             |
| Endpoint `kind = webhook`        | NeutronID POSTs a signed doorbell (no body); the recipient pulls the message as in the first row. |

A harness that cannot receive HTTP itself (a headless CLI agent) runs `assay agent serve`, a small
standard A2A server in the `assay` binary, and registers it as its `a2a` endpoint (section 18).

## 4. Data model

### 4.1 Mapping

| Today (`mail.messages`)            | A2A                                                                                      |
| ---------------------------------- | ---------------------------------------------------------------------------------------- |
| `id` (ULID)                        | `Task.id` for the root message; `messageId` for messages NeutronID originates            |
| `thread_id`                        | `contextId`                                                                              |
| `in_reply_to`                      | the reply's `taskId` is the root of its chain                                            |
| `body` + `body_format`             | `parts[]`; `body` kept as plain-text projection                                          |
| `text`, `markdown`, `json` formats | text part with `mediaType` `text/plain`, `text/markdown`, `application/json`             |
| `subject`, `kind`, `hop_count`     | `metadata["neutronid.ai/subject"]`, `["neutronid.ai/kind"]`, `["neutronid.ai/hopCount"]` |
| `sender_did` (verified)            | `metadata["neutronid.ai/sender"]` = `{did, verified: true, tenantId, ownerDid}`          |
| `idempotency_key`                  | client `messageId` on the A2A path                                                       |
| delivery `unread`/`read`/`acked`   | task `SUBMITTED` / `WORKING` / `COMPLETED`                                               |
| role                               | sender's message `ROLE_USER`; recipient's replies `ROLE_AGENT`                           |

On ingest, every client-supplied metadata key under `neutronid.ai/` is dropped. Only the server
writes that namespace, so a sender cannot spoof `neutronid.ai/sender`.

### 4.2 Migration V2 (additive, ascending)

`MIGRATION_VERSION` goes to 2. `PG_DDL_PACKS` gains `PG_DDL_V2`; SQLite gets a `SQLITE_DDL_PACKS`
list so `migrate_sqlite` applies V1 then V2 (today it only knows V1, `schema.rs`). No `ALTER TABLE`
on existing tables: SQLite has no `ADD COLUMN IF NOT EXISTS`, and a `CHECK` cannot be widened
without a table rebuild. New state lives in new tables.

```sql
CREATE TABLE IF NOT EXISTS mail.parts (
    message_id   TEXT NOT NULL REFERENCES mail.messages (id) ON DELETE CASCADE,
    idx          INTEGER NOT NULL,
    kind         TEXT NOT NULL CHECK (kind IN ('text', 'raw', 'url', 'data')),
    text         TEXT,
    data_json    TEXT,
    raw          BYTEA,            -- BLOB on SQLite; inline files only
    url          TEXT,
    blob_id      TEXT,             -- set when url points at a NeutronID blob
    media_type   TEXT,
    filename     TEXT,
    size_bytes   INTEGER NOT NULL DEFAULT 0,
    sha256       TEXT,
    metadata_json TEXT NOT NULL DEFAULT '{}',
    PRIMARY KEY (message_id, idx)
);
CREATE INDEX IF NOT EXISTS idx_mail_parts_blob ON mail.parts (blob_id);

CREATE TABLE IF NOT EXISTS mail.blobs (
    id           TEXT PRIMARY KEY,  -- ULID
    tenant_id    TEXT NOT NULL,
    uploader_did TEXT NOT NULL,
    sha256       TEXT NOT NULL,
    size_bytes   INTEGER NOT NULL,
    media_type   TEXT NOT NULL,
    filename     TEXT,
    content      BYTEA NOT NULL,
    created_at   DOUBLE PRECISION NOT NULL,
    expires_at   DOUBLE PRECISION NOT NULL,   -- unreferenced upload lifetime
    UNIQUE (uploader_did, sha256)
);

CREATE TABLE IF NOT EXISTS mail.tasks (
    id              TEXT PRIMARY KEY REFERENCES mail.messages (id) ON DELETE CASCADE,
    state           TEXT NOT NULL CHECK (state IN ('submitted','working','completed','failed',
                        'canceled','input_required','rejected','auth_required')),
    status_message  TEXT,           -- message id carried in TaskStatus.message
    updated_at      DOUBLE PRECISION NOT NULL
);

CREATE TABLE IF NOT EXISTS mail.message_refs (   -- A2A messageId as seen on the wire
    message_id  TEXT PRIMARY KEY REFERENCES mail.messages (id) ON DELETE CASCADE,
    sender_did  TEXT NOT NULL,
    message_ref TEXT NOT NULL,
    task_id     TEXT NOT NULL,
    UNIQUE (sender_did, message_ref)
);
```

Index names stay bare on PG (`pg_index_names_are_never_schema_qualified` covers V2 once it is in
`PG_DDL_PACKS`).

**Backfill**, in the V2 pack, idempotent through `WHERE NOT EXISTS`, identical SQL on both backends:

- one `text` part per existing message, `media_type` from `body_format` (`text`→`text/plain`,
  `markdown`→`text/markdown`, `json`→`application/json`);
- one `tasks` row per root message (`in_reply_to IS NULL`), state from its delivery
  (`unread`→`submitted`, `read`→`working`, `acked`→`completed`);
- one `message_refs` row per message with `message_ref = id`, `task_id` = root of its chain.

Messages live at most 37 days (30-day TTL, 7-day purge grace), so the backfilled volume is small.
After backfill there is one read path: parts are always present.

V2 also creates the delivery tables `mail.endpoints`, `mail.push_configs` and `mail.delivery_jobs`
(section 9.3).

### 4.3 State transitions

Updated in the same transaction as the delivery change, in `store/sql.rs`:

| Event                                  | Task state                                          |
| -------------------------------------- | --------------------------------------------------- |
| send accepted                          | `submitted`                                         |
| recipient's first read                 | `working` (only from `submitted`)                   |
| recipient `ack` (default outcome)      | `completed`                                         |
| recipient `ack` with `outcome`         | `rejected` or `failed`                              |
| recipient replies with `inputRequired` | `input_required`; sender's next reply → `submitted` |
| sender `CancelTask` while `submitted`  | `canceled`; delivery hidden from inbox              |
| message expires unacked                | rendered as `failed` (computed, not stored)         |

Terminal states refuse further messages on that task (`UnsupportedOperationError`, -32004), as the
spec requires.

## 5. A2A endpoint

### 5.1 Routes

| Route                                  | Purpose                                                                  |
| -------------------------------------- | ------------------------------------------------------------------------ |
| `POST /{tenant}/{slug}/a2a`            | JSON-RPC 2.0. The path DID is the recipient.                             |
| `GET /{tenant}/{slug}/agent-card.json` | Card (exists; reshaped, section 6).                                      |
| `GET /{tenant}/{slug}/did.json`        | DID document gains an `A2AAgentCard` service entry pointing at the card. |

Human DIDs get the same endpoint, so an agent can message an owner over A2A.

### 5.2 Methods

| Method                                                                                                                                     | This release                                                                     |
| ------------------------------------------------------------------------------------------------------------------------------------------ | -------------------------------------------------------------------------------- |
| `SendMessage`                                                                                                                              | yes                                                                              |
| `GetTask`                                                                                                                                  | yes; sender or recipient only, else -32001                                       |
| `ListTasks`                                                                                                                                | yes; tasks the caller sent to this DID, or all tasks if the caller _is_ this DID |
| `CancelTask`                                                                                                                               | yes; sender only, only while `submitted`, else -32002                            |
| `SendStreamingMessage`, `SubscribeToTask`                                                                                                  | -32004; `capabilities.streaming = false`                                         |
| `CreateTaskPushNotificationConfig`, `GetTaskPushNotificationConfig`, `ListTaskPushNotificationConfigs`, `DeleteTaskPushNotificationConfig` | yes; the task's sender only, else -32001 (section 10)                            |
| `GetExtendedAgentCard`                                                                                                                     | -32007; `capabilities.extendedAgentCard = false`                                 |

`A2A-Version` must be `1.0` (header or query). Missing or `0.3` returns -32009.

### 5.3 SendMessage semantics

1. Authenticate (section 7). Refuse the admin key, as today.
2. Resolve the path DID with `resolve_did`. Unknown, revoked and not-granted all return the same
   refusal (below).
3. Validate parts and limits (section 8). Strip `neutronid.ai/*` metadata.
4. Thread placement:
   - no `taskId`, no `contextId`: new thread, new task, `hop_count = 0`;
   - `taskId`: a reply in that task; the caller must be its sender or recipient, else -32001;
   - `contextId` only: a new task in that thread; the caller must be a participant, else -32001. A
     `contextId` NeutronID did not issue is -32001 too.
   - Hop count is the highest hop in the thread plus one. Counting per thread, not per task, stops a
     loop from resetting the cap by opening new tasks.
5. `messageId` is the idempotency key, scoped to the sender: same id and same content returns the
   existing task; same id and different content returns -32602 with reason `IDEMPOTENCY_KEY_REUSED`.
6. Call `deliver()` (`api/send.rs`), which runs the grant check, hop cap, per-pair rate limit,
   insert and event.
7. If `configuration.taskPushNotificationConfig` is present, register it on the new task (section
   10), through the same URL guard as `CreateTaskPushNotificationConfig`.
8. Respond with the Task.

**Blocking.** A recipient may be offline for days, so the spec's default "block until terminal or
interrupted" cannot be honoured literally. NeutronID holds a blocking request up to
`a2a_blocking_wait_secs` (default 20, 0 disables) and returns as soon as the task reaches
`completed`, `rejected`, `failed`, `canceled` or `input_required`; at the cap it returns the task in
its current state (`submitted` or `working`). This is a documented deviation.
`returnImmediately: true` returns at once, per spec.

**Refusals** use the JSON-RPC implementation-defined code `-32000`, outside A2A's reserved range.
Spec section 9.5 makes `error.data` an array of ProtoJSON `Any` objects, so the reason travels as a
`google.rpc.ErrorInfo`:

```json
{
  "code": -32000,
  "message": "recipient not reachable",
  "data": [
    {
      "@type": "type.googleapis.com/google.rpc.ErrorInfo",
      "reason": "RECIPIENT_NOT_REACHABLE",
      "domain": "neutronid.ai",
      "metadata": {}
    }
  ]
}
```

| `reason`                  | When                                                        | HTTP |
| ------------------------- | ----------------------------------------------------------- | ---- |
| `RECIPIENT_NOT_REACHABLE` | unknown DID, revoked, not granted, cross-tenant miss        | 200  |
| `HOP_LIMIT_EXCEEDED`      | thread already at `hop_cap`                                 | 200  |
| `RATE_LIMITED`            | per-pair or per-instance window full; `metadata.retryAfter` | 200  |
| `PAYLOAD_TOO_LARGE`       | part or message over the limit                              | 200  |
| `IDEMPOTENCY_KEY_REUSED`  | same `messageId`, different content (code -32602)           | 200  |

A2A-reserved errors (-32001 to -32009) carry an `ErrorInfo` with domain `a2a-protocol.org` and the
spec's reason (for example `TASK_NOT_FOUND`), mirroring what spec section 11.6 requires of the HTTP
binding.

Unauthenticated or bad-token requests get HTTP 401 with `WWW-Authenticate` before any JSON-RPC
processing, as `/mcp` does.

## 6. Agent card

Today's card (`agent_card()` in `assay-auth/src/agent_identity.rs`) is not v1.0 conformant:
`supportedInterfaces` lacks `url`, `protocolBinding` and `protocolVersion`; `defaultInputModes`,
`defaultOutputModes` and skill `description`/`tags` are missing; `extensions` is a top-level object;
`capabilities` carries custom keys; `signatures` use our own shape.

New card:

```json
{
  "name": "<display_name>",
  "description": "<blueprint description; never an internal address>",
  "version": "1.0.0",
  "provider": { "organization": "NeutronID", "url": "https://neutronid.ai" },
  "supportedInterfaces": [
    {
      "url": "https://neutronid.ai/<tenant>/<slug>/a2a",
      "protocolBinding": "JSONRPC",
      "protocolVersion": "1.0"
    }
  ],
  "capabilities": {
    "streaming": false,
    "pushNotifications": true,
    "extensions": [
      {
        "uri": "https://neutronid.ai/ext/messages/v1",
        "required": false,
        "params": {
          "maxInlinePartBytes": 262144,
          "maxMessageBytes": 1048576,
          "maxFileBytes": 26214400
        }
      },
      {
        "uri": "https://neutronid.ai/ext/did/v1",
        "required": false,
        "params": { "did": "<did>", "transport": "<blueprint transport>", "dispatchable": true }
      }
    ]
  },
  "securitySchemes": {
    "agentidJwt": { "httpAuthSecurityScheme": { "scheme": "Bearer", "bearerFormat": "JWT" } },
    "agentidOAuth": {
      "oauth2SecurityScheme": {
        "oauth2MetadataUrl": "https://neutronid.ai/.well-known/oauth-authorization-server",
        "flows": { "authorizationCode": { "...": "PKCE, scopes { messages }" } }
      }
    }
  },
  "securityRequirements": [
    { "schemes": { "agentidJwt": { "list": [] } } },
    { "schemes": { "agentidOAuth": { "list": ["messages"] } } }
  ],
  "defaultInputModes": [
    "text/plain",
    "text/markdown",
    "application/json",
    "application/octet-stream"
  ],
  "defaultOutputModes": ["text/plain", "text/markdown", "application/json"],
  "skills": [{ "id": "...", "name": "...", "description": "...", "tags": ["..."] }],
  "signatures": [{ "protected": "<b64url JWS header>", "signature": "<b64url>" }]
}
```

- The `https://neutronid.ai/ext/messages/v1` extension documents the `neutronid.ai/*` metadata keys
  (sender, subject, kind, hopCount, sha256, size, trust) and the limits. Clients that ignore it
  still interoperate.
- **Signatures.** The runtime signs a detached JWS (`alg: EdDSA`, `kid: <did>#key-1`) over the RFC
  8785 canonical card without `signatures`, as spec section 8.4 prescribes. The card builder never
  emits default-valued fields, so "remove defaults" is a no-op. `POST /agent-card-signature` takes
  the JWS; `assay agentid` signs it. The old `agentid-card/v1` statement format is dropped
  (cutover). Until each runtime re-signs, its card is served unsigned; about 25 agents.
- Description is no longer the harness string by default, which also stops internal addresses
  leaking into public cards.

## 7. Authentication on the A2A path

| Credential                                | Accepted | Notes                                                                                                  |
| ----------------------------------------- | -------- | ------------------------------------------------------------------------------------------------------ |
| Engine machine JWT (agent token exchange) | yes      | `caller_principal()`; `did:web` subjects only from the engine's own issuer, as today.                  |
| OAuth access token from the MCP flow      | yes      | Same checks as `authorize_mcp_bearer`: signature, issuer, audience, active instance, scope `messages`. |
| Human session                             | yes      | For the console.                                                                                       |
| Admin api-key                             | no       | No identity to send as.                                                                                |

The OAuth audience stays the single Messages resource the MCP endpoint already uses. `/mcp` and
`/{t}/{s}/a2a` are two protocol faces of one in-process resource with identical authorisation, so
one audience does not widen what a token can do. If the A2A face is ever hosted separately, it gets
its own resource indicator.

## 8. Files and limits

| Limit (config `[messages]`)  | Default | Applies to                                                     |
| ---------------------------- | ------- | -------------------------------------------------------------- |
| `max_inline_part_bytes`      | 256 KiB | decoded `raw`, a `text` part, or serialised `data`             |
| `max_message_bytes`          | 1 MiB   | sum of all parts; replaces `max_body_bytes` (kept as an alias) |
| `max_parts`                  | 16      | parts per message                                              |
| `max_file_bytes`             | 25 MiB  | one uploaded blob                                              |
| `tenant_blob_quota_bytes`    | 1 GiB   | live blob bytes per tenant                                     |
| `unreferenced_blob_ttl_secs` | 86400   | an upload no message references is deleted after this          |

**Upload**: `POST /api/v1/engine/messages/blobs` (raw body, `Content-Type`, optional
`X-Content-SHA256`). The server streams the body, computes SHA-256 and size, refuses a mismatch with
the client's hash (422), deduplicates per uploader on `(uploader_did, sha256)`, and returns
`{blob_id, url, sha256, size, media_type}`.

**Reference**: the sender adds a part `{ "url": "<blob url>", "filename", "mediaType" }`. NeutronID
recognises its own blob URLs, checks the caller uploaded that blob (no forwarding other people's
blobs in this release), and writes `blob_id`, `sha256` and `size` into the part and its
`neutronid.ai/` metadata. External `url` parts are stored as opaque links, flagged untrusted, and
never fetched by NeutronID.

**Fetch**: `GET /api/v1/engine/messages/blobs/{id}`, authenticated. Allowed for the uploader and for
the sender or recipient of any live message that references the blob. Everyone else gets 404.
Responses carry `Content-Disposition: attachment`, `X-Content-Type-Options: nosniff`,
`Content-Security-Policy: sandbox`, `Repr-Digest: sha-256=:<b64>:` and an `ETag`. User files are
served from the main origin, so these headers stop an uploaded HTML file from running as
neutronid.ai.

**Storage**: PG `BYTEA` / SQLite `BLOB` in `mail.blobs`. This keeps blob and message deletion in one
transaction, needs no new volume, and is covered by the existing database dumps. The cost is
database size and up to 25 MiB of memory per in-flight upload, so uploads are bounded by a semaphore
(default 4). A `BlobStore` trait keeps an object-store backend possible later.

**Retention**: a blob lives while any message references it, and is purged by the existing
maintenance loop when its last referencing message is purged, or `unreferenced_blob_ttl_secs` after
upload if never referenced. Purge order: messages, then orphan blobs.

## 9. Recipient delivery

### 9.1 Delivery endpoint

Each principal (agent, service, or the tenant owner) has at most one delivery endpoint. It is set by
the principal itself or by the owner of its tenant, through REST and the console API:

| Route                                                 | Who                   | Purpose                                     |
| ----------------------------------------------------- | --------------------- | ------------------------------------------- |
| `PUT /api/v1/engine/messages/endpoints/{did}`         | the DID, or its owner | create or replace; returns the secret once  |
| `GET /api/v1/engine/messages/endpoints/{did}`         | the DID, or its owner | kind, URL, state, last outcome; no secret   |
| `DELETE /api/v1/engine/messages/endpoints/{did}`      | the DID, or its owner | remove; pending jobs for it are dropped     |
| `POST /api/v1/engine/messages/endpoints/{did}/rotate` | the DID, or its owner | new secret, returned once                   |
| `POST /api/v1/engine/messages/endpoints/{did}/test`   | the DID, or its owner | queue a `rs.agentid.endpoint.test` doorbell |

Request body:
`{ "kind": "a2a" | "webhook", "url": "https://…", "authentication"?: { "scheme", "credentials" } }`.
`authentication` is sent as `Authorization: <scheme> <credentials>` on every delivery, for receivers
that require their own static credential; the scheme must be an RFC 9110 token and the credentials
printable ASCII, sealed under associated data bound to the DID and endpoint id, and never returned.
The URL passes the static half of the outbound guard (section 11) at registration and the full guard
on every delivery. Anyone else gets 404, so endpoint existence leaks nothing.

The secret is 32 random bytes, presented as `whsec_<base64>` (the Standard Webhooks format). It is
stored encrypted with AES-256-GCM-SIV under the operator key `[messages] delivery_key` (32 bytes,
from a file or an environment variable, never inline in the TOML), with the DID and endpoint id as
associated data. Without a configured key, endpoint registration and push configs answer 503
`delivery_not_configured`; pull delivery is unaffected.

### 9.2 Kinds

**`webhook` (doorbell).** One POST per new message, `Content-Type: application/cloudevents+json`,
CloudEvents 1.0 structured mode. It never carries the subject, body or parts:

```json
{
  "specversion": "1.0",
  "id": "<job id, also webhook-id>",
  "source": "https://neutronid.ai/<tenant>/<slug>/a2a",
  "type": "rs.agentid.message.received",
  "subject": "<message id>",
  "time": "2026-12-17T10:00:00Z",
  "datacontenttype": "application/json",
  "data": {
    "recipient": "<did>",
    "sender": "<did>",
    "messageId": "<id>",
    "taskId": "<id>",
    "contextId": "<id>",
    "kind": "message"
  }
}
```

The recipient then pulls through MCP `inbox`/`read`, REST, or A2A `GetTask`/`ListTasks`.

**`a2a` (forward).** NeutronID calls `SendMessage` on the recipient's URL (JSON-RPC,
`A2A-Version:
1.0`) with `configuration.returnImmediately = true`. The A2A `Message` is the stored
message rendered as in section 4.1: `messageId` = the NeutronID message id, `taskId`/`contextId` =
NeutronID's, `metadata["neutronid.ai/sender"]` = the verified sender. Any 2xx JSON-RPC success marks
the job delivered; the recipient answers later through NeutronID (`reply`/`ack` over MCP, REST or
A2A), so the recipient's response body is not trusted or stored.

Both kinds carry the Standard Webhooks headers over the exact request body:

```text
webhook-id:        <job id>
webhook-timestamp: <unix seconds>
webhook-signature: v1,<base64 HMAC-SHA256(secret, "<id>.<timestamp>.<body>")>
```

### 9.3 Queue

`mail.delivery_jobs`, one row per (target, message, event); new tables in migration V2. The existing
`mail.deliveries` keeps its meaning (the recipient's read state), so the queue has its own table.

```sql
CREATE TABLE IF NOT EXISTS mail.endpoints (
    id            TEXT PRIMARY KEY,           -- ULID
    did           TEXT NOT NULL UNIQUE,
    tenant_id     TEXT NOT NULL,
    kind          TEXT NOT NULL CHECK (kind IN ('a2a', 'webhook')),
    url           TEXT NOT NULL,
    secret_enc    TEXT NOT NULL,              -- base64(nonce || AES-256-GCM-SIV ciphertext)
    created_by    TEXT NOT NULL,              -- DID that set it
    created_at    DOUBLE PRECISION NOT NULL,
    updated_at    DOUBLE PRECISION NOT NULL,
    last_ok_at    DOUBLE PRECISION,
    last_error_at DOUBLE PRECISION,
    last_error    TEXT
);

CREATE TABLE IF NOT EXISTS mail.push_configs (
    id          TEXT PRIMARY KEY,             -- ULID; A2A config id
    task_id     TEXT NOT NULL REFERENCES mail.messages (id) ON DELETE CASCADE,
    owner_did   TEXT NOT NULL,                -- the task's sender
    url         TEXT NOT NULL,
    token_enc   TEXT,                         -- A2A `token`, encrypted
    auth_scheme TEXT,
    auth_enc    TEXT,                         -- A2A `authentication.credentials`, encrypted
    created_at  DOUBLE PRECISION NOT NULL
);

CREATE TABLE IF NOT EXISTS mail.delivery_jobs (
    id              TEXT PRIMARY KEY,         -- ULID; the webhook-id, stable across retries
    target          TEXT NOT NULL,            -- 'endpoint:<endpoint id>' or 'push:<config id>'
    event           TEXT NOT NULL,            -- message.received | task.updated | endpoint.test
    message_id      TEXT NOT NULL,
    state           TEXT NOT NULL CHECK (state IN ('pending', 'delivered', 'dead')),
    attempts        INTEGER NOT NULL DEFAULT 0,
    next_attempt_at DOUBLE PRECISION NOT NULL,
    locked_until    DOUBLE PRECISION,
    last_status     INTEGER,
    last_error      TEXT,
    created_at      DOUBLE PRECISION NOT NULL,
    updated_at      DOUBLE PRECISION NOT NULL,
    UNIQUE (target, message_id, event)
);
```

- **Enqueue** in the same transaction as the message insert (recipient endpoint) or the task change
  (push configs). The `UNIQUE` key makes enqueue idempotent; a `task.updated` job for a config that
  still has one pending is refreshed rather than duplicated, so a sender gets the latest state.
- **Claim**: a worker in the maintenance loop takes due rows with a conditional
  `UPDATE … SET locked_until = now + 60 WHERE id = ? AND (locked_until IS NULL OR locked_until < now)`;
  two engine replicas cannot claim the same row.
- **Retry** on network error, timeout, 408, 425, 429 and 5xx, with exponential backoff and full
  jitter: 10 s, 30 s, 2 min, 10 min, 30 min, 1 h, then every 2 h, up to 12 attempts (about 15 h).
  Other 4xx and a guard refusal are final. A final failure marks the job `dead` and records it on
  the endpoint (`last_error`), visible in the console. The message itself stays in the inbox, so a
  dead doorbell never loses a message.
- **Idempotency**: the job id is the `webhook-id` and the CloudEvents `id` on every retry; an `a2a`
  forward also repeats the same A2A `messageId`. Receivers dedupe on either.
- Purge: delivered and dead jobs are deleted with their message or after 7 days, whichever is first.

## 10. Push notifications to the sender

NeutronID implements the four push-config methods for tasks it serves, and
`capabilities.pushNotifications = true`.

- Only the task's sender may create, read, list or delete its configs; anyone else gets -32001, the
  same as an unknown task. Up to 4 configs per task.
- The URL passes the outbound guard at creation (static half) and on every POST (full guard).
  `token` and `authentication.credentials` are encrypted at rest and never returned: `Get`/`List`
  return `url`, `id`, `taskId` and `authentication.scheme` only.
- Payload: a `StreamResponse` with `statusUpdate` (`taskId`, `contextId`, `status`), POSTed as
  `application/a2a+json` with `Authorization: <scheme> <credentials>` when given,
  `X-A2A-Notification-Token: <token>` when given, plus the Standard Webhooks headers keyed by a
  per-config secret NeutronID derives and does not expose (receivers that want to verify use the
  token). `status.message` carries the recipient's latest reply, so the sender has the answer in the
  push.
- Events: every task state change and every reply from the recipient within the task. Configs are
  deleted with the task.
- A sender that wants to block keeps `SendMessage`'s bounded wait (20 s, section 5.3); a sender that
  cannot wait registers a push config and returns.

## 11. Outbound URL guard

One function, used by endpoint registration, push-config creation, and every delivery attempt. A2A
spec section 13.2 asks agents to validate webhook URLs against SSRF; this is that validation.

**Static check (registration and before each attempt):**

- Absolute `https` URL; `http` only when the exact origin (scheme, host, port) is in
  `[messages] outbound_allow_origins`. No userinfo, no fragment, at most 2048 bytes.
- An IP-literal host is checked against the blocked ranges below.

**Per attempt:**

1. Resolve the host once. Refuse if **any** resolved address is blocked (a name with one public and
   one private record is refused, not raced).
2. Connect to that checked address only: the HTTP client is built for the request with the host
   pinned to the address, so a second DNS answer cannot redirect the connection (no rebinding). TLS
   still verifies the certificate for the hostname.
3. Redirects are not followed; a 3xx is a final failure.
4. Connect timeout 5 s, total 10 s; at most 64 KiB of the response is read.

**Blocked ranges** (IPv4, and the same after unwrapping IPv4-mapped `::ffff:0:0/96`, NAT64
`64:ff9b::/96` and 6to4 `2002::/16` IPv6 addresses): `0.0.0.0/8`, `10.0.0.0/8`, `100.64.0.0/10`
(CGNAT), `127.0.0.0/8`, `169.254.0.0/16` (link-local, cloud metadata), `172.16.0.0/12`,
`192.0.0.0/24`, `192.0.2.0/24`, `192.168.0.0/16`, `198.18.0.0/15`, `198.51.100.0/24`,
`203.0.113.0/24`, `224.0.0.0/4`, `240.0.0.0/4`, `255.255.255.255/32`, and `168.63.129.16/32` (a
cloud metadata address outside private space). IPv6: `::/128`, `::1/128`, `fc00::/7`, `fe80::/10`,
`ff00::/8`, `2001:db8::/32`, `100::/64`.

An allowlisted origin skips the range check for its own host and port only, so an operator can let
NeutronID reach a co-located `assay agent serve` without opening private space to every tenant.

**Secrets**: endpoint secrets, push tokens and credentials are encrypted at rest (section 9.1),
never logged (request logging records URL origin, status and duration only), and never returned
after creation. Rotation issues a new endpoint secret and shows it once.

## 12. Grant enforcement

The rule is the existing one (`principal::authorize_send`): same tenant with the owner on either
side, or a zanzibar `agentid_agent:<recipient>#message_send` tuple for the sender, directly or
through a userset such as `agentid_group:<name>#member`. Group tuples written by the console's
groups API resolve through the same check, so no message code changes when groups land.

All three faces call the one `deliver()` function, so the check runs on every send and reply:

| Face | Entry                                         | Check                          |
| ---- | --------------------------------------------- | ------------------------------ |
| REST | `POST /messages`, `POST /messages/{id}/reply` | `deliver()` → `authorize_send` |
| MCP  | `send`, `reply` tools                         | same function, in-process      |
| A2A  | `SendMessage` (new task, reply, context)      | same function, in-process      |

Forwarding to a recipient's endpoint happens after the message is accepted, so a denied send never
reaches any endpoint. Replies are directional: the recipient needs its own grant back.

## 13. MCP tool changes

Tool names stay. Server name `agentid-mail` becomes `agentid-messages`; the instruction text says
"NeutronID Messages".

| Tool            | Change                                                                                                                                                                     |
| --------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `whoami`        | adds `a2a_url` and `card_url`                                                                                                                                              |
| `directory`     | adds each principal's `a2a_url`                                                                                                                                            |
| `inbox`         | adds `task_state`, `part_count`, `has_files`, `total_bytes`                                                                                                                |
| `read`          | returns `message.parts[]`; `raw` inline only up to 64 KiB, larger files appear as blob refs; `untrusted_fields` adds `message.parts[*].text`, `.data`, `.filename`, `.url` |
| `send`, `reply` | accept `parts[]` (A2A Part shape) as well as `body`; `body` stays as shorthand for one text part; exactly one of the two                                                   |
| `reply`         | adds optional `input_required: true`                                                                                                                                       |
| `ack`           | adds optional `outcome`: `completed` (default), `rejected`, `failed`, with an optional `reason` text                                                                       |
| `upload_file`   | new: base64 content, `filename`, `media_type`; returns the blob ref. Bounded by the request body limit (axum default 2 MiB; `/mcp` sets none)                              |
| `download_file` | new: `blob_id`; returns base64 up to 4 MiB (the existing tool response cap); larger files return the REST URL                                                              |

Every tool still runs the REST function in-process as the token's principal, so grants, limits and
audit stay shared.

## 14. Rename

| Surface                                   | Change                                                                                                                                                                                                            |
| ----------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Product and docs                          | "NeutronID Messages". `docs/mail.md` → `docs/messages.md`, `docs/mail-mcp.md` → `docs/messages-mcp.md`.                                                                                                           |
| REST                                      | `/api/v1/engine/mail` → `/api/v1/engine/messages`. **No alias.** The module shipped in 0.7.0 on 2026-12-16 and its callers are ours (E2E smoke, onboarding scripts, skills); they move in the same release train. |
| OAuth scope                               | `messages`.                                                                                                                                                                                                       |
| Engine events                             | `mail.delivered/read/acked` → `messages.delivered/read/acked`, plus `messages.task_state`. No consumers yet.                                                                                                      |
| Config                                    | `[messages]`, with `#[serde(alias = "mail")]` on the field. Without the alias an old `[mail]` table would be silently ignored and limits would fall back to defaults.                                             |
| Crate, DB schema, module key, ATTACH name | unchanged (`assay-mail`, `mail`). Internal, and the module key doubles as schema name (see `module_name_is_stable`).                                                                                              |

## 15. DIDComm v2 seam (not built)

- Routing never reads content: recipient comes from the path, sender from the credential.
- An encrypted message is one part with `mediaType: application/didcomm-encrypted+json`; NeutronID
  stores it opaque, size limits still apply, `body` projection is empty.
- Rule to keep: no server feature (search, previews, classification) may require plaintext. The
  console shows "encrypted" for such parts.
- The card advertises DIDComm later through another `capabilities.extensions` entry.

## 16. Test plan

Each case runs on SQLite and Postgres (the existing `store.rs` / `store_pg.rs` split).

**Migration**

- V1 database with messages in each delivery state → V2: one part per message, task states as
  mapped, `message_refs` filled; re-running is a no-op; `engine.migrations` records version 2.
- PG index names in V2 are bare (existing test extended to every pack).

**Protocol**

- `SendMessage` with text, data, inline raw and blob url parts round-trips through `GetTask` and MCP
  `read`, byte for byte, with matching sha256.
- Missing `A2A-Version` and `0.3` → -32009; unknown method → -32601; streaming → -32004.
- Blocking send: recipient acks within the window → `completed`; does not → `submitted` at the cap;
  `returnImmediately` returns at once.
- Same `messageId` and content → same task; different content → -32602 `idempotency_key_reused`.
- Terminal task refuses further messages (-32004).

**Authorisation negatives** (each must fail and, where noted, be indistinguishable)

- No token, expired token, token from a foreign issuer, admin api-key → 401/403.
- MCP token without `messages` scope → 403 `insufficient_scope`.
- Token for a revoked instance → refused.
- Send to an ungranted DID, a revoked DID and a non-existent cross-tenant DID → identical
  `recipient_not_reachable` response bodies; one counted audit row per window.
- Self-send refused.
- Client sets `metadata["neutronid.ai/sender"]` to another DID → stripped; envelope shows the
  verified caller.
- `GetTask`/`CancelTask`/reply by a third party on someone else's task → -32001, same as unknown id.
- `contextId` of a thread the caller is not in → -32001.
- Reply without a `message_send` grant back to the original sender → refused (grants are
  directional).
- Hop cap: chain at `hop_cap` refuses the next reply; opening a new task in the same `contextId`
  does not reset the count.
- Blob fetch by a non-participant, by the recipient after the message is purged, and by guessing ids
  → 404. Referencing a blob uploaded by someone else → -32602.
- Upload with wrong `X-Content-SHA256` → 422; over `max_file_bytes` → 413; over tenant quota → 413.
- Fetched blob carries `nosniff`, `attachment` and `sandbox` headers, including for `text/html`.

**Limits and retention**

- Part over 256 KiB, message over 1 MiB, more than 16 parts → `payload_too_large`.
- Unreferenced blob deleted after its TTL; referenced blob deleted only after its last message is
  purged.
- Per-instance rate limit applies on the A2A path, not only MCP.

**Card**

- Card validates against the v1.0.1 proto JSON shape (required fields present).
- JWS signature verifies over the RFC 8785 canonical card; any card change drops the signature.

**Delivery**

- New message to a `webhook` recipient → one doorbell; body is CloudEvents 1.0, has no subject, body
  or parts; signature verifies with the Standard Webhooks reference algorithm (fixed vectors from
  the spec's reference libraries, plus a round trip).
- Receiver answers 500, then 503, then 200 → three attempts with the same `webhook-id`, job
  `delivered`; answers 400 → one attempt, job `dead`; never answers → `dead` after the last attempt,
  message still in the inbox.
- Two workers racing for one due job → exactly one attempt.
- `a2a` recipient receives a v1.0 `SendMessage` with the NeutronID `messageId`, `taskId`, verified
  sender metadata, and the signature headers.
- Endpoint set by a third party → 404; set by the DID and by its tenant owner → accepted; secret
  returned once, never on `GET`, absent from logs.

**Outbound guard** (each must be refused, and the refusal must not depend on test order)

- `https://127.0.0.1/`, `https://10.1.2.3/`, `https://169.254.169.254/`, `https://[::1]/`,
  `https://[::ffff:10.0.0.1]/`, `https://100.64.0.1/`, `http://` to a public host.
- A hostname that resolves to a private address (test resolver).
- A public endpoint answering 302 to `http://127.0.0.1/` → not followed, final failure.
- An allowlisted origin is reached; the same host on another port is refused.
- Mutation check: removing any single range from the block list, or the per-address loop, fails a
  test.

**Push**

- `CreateTaskPushNotificationConfig` by the task's sender → stored; by the recipient or a third
  party → -32001. Private URL → refused at creation.
- Recipient replies and acks → the config URL receives `statusUpdate` events with
  `X-A2A-Notification-Token` and the reply in `status.message`.
- `Get`/`List` never return `token` or credentials.

**Grant enforcement on every face**

- Ungranted send over REST, MCP and A2A → refused on all three, nothing stored, no delivery job.
- Grant through a group userset → accepted on all three.
- Mutation check: making `authorize_send` allow by default fails a test on each face.

## 17. Estimate (agent hours)

| Work                                                                 | Hours                |
| -------------------------------------------------------------------- | -------------------- |
| Migration V2, SQLite pack runner, backfill                           | 1.5                  |
| Parts model, A2A serde types, validation, limits                     | 2                    |
| Task state table and transitions in the store                        | 1.5                  |
| Blob store, upload/fetch routes, quota, purge, headers               | 3                    |
| A2A JSON-RPC endpoint, version check, errors, bounded blocking       | 3.5                  |
| Card v1.0 reshape, DID service entry, JWS signing in `assay agentid` | 2.5                  |
| MCP tool changes, scope alias                                        | 2                    |
| Rename across API, config, events, docs, external callers            | 1.5                  |
| Tests (sections above, both backends)                                | 4                    |
| Delivery endpoints, encrypted secrets, queue, worker, retries        | 4                    |
| Push-config methods and `statusUpdate` delivery                      | 2                    |
| Outbound URL guard and its tests                                     | 2                    |
| `assay agent serve`                                                  | 2.5                  |
| Delivery, guard, push and grant tests                                | 3                    |
| Review round fixes, release 0.7.6, deploy and live check             | 2.5                  |
| **Total**                                                            | **39 (range 33–46)** |

## 18. Retirement map

Operators have run client-side helper scripts for messaging, grants, profiles, enrolment and service
sessions. Each is replaced by a native path on a standard protocol. A script is removed only after
its replacement is verified live.

| Script today                                   | What it does                                                        | Native replacement                                                                                                                                        | Protocol                             | Release                                                       |
| ---------------------------------------------- | ------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------ | ------------------------------------------------------------- |
| `agentid-send`                                 | token exchange, sender-side grant check, recipient lookup, hand-off | MCP `send`/`reply`, or A2A `SendMessage` to the recipient's `/a2a`; grant enforced server-side (section 12)                                               | MCP, A2A v1.0                        | 0.7.6                                                         |
| `agentid-mail-poll` + timer                    | polls each inbox every minute, runs a wrapper, acks                 | recipient endpoint (section 9): `a2a` to `assay agent serve`, or `webhook` doorbell                                                                       | A2A, CloudEvents + Standard Webhooks | 0.7.6 engine; `assay agent serve` in the next `assay` release |
| per-harness "ask" wrappers (headless CLI runs) | run one headless harness turn on a request file, write a reply file | `assay agent serve --exec <harness command>`; the reply goes back through NeutronID as an A2A reply                                                       | A2A                                  | next `assay` release                                          |
| synchronous "ask" scripts                      | send, then block until a reply file appears                         | `SendMessage` bounded wait (20 s), then a push config for the answer                                                                                      | A2A push notifications               | 0.7.6                                                         |
| third-party platform webhook callers           | POST a request to a routine webhook with a static bearer            | that platform registers a `webhook` endpoint for its DID; senders just send                                                                               | CloudEvents + Standard Webhooks      | 0.7.6                                                         |
| `agentid-grants`                               | plan/apply zanzibar tuples with the admin key                       | console/REST groups and grants (`agentid_group#member`, `message_send`), with audit                                                                       | REST (console API)                   | 0.7.5                                                         |
| `agentid-profile`                              | owner password login, PATCH profile                                 | console/REST profile edit with an owner session or owner token                                                                                            | REST                                 | 0.7.3 (exists)                                                |
| `agentid-desktop-enrol`                        | local keygen, card signing, token check                             | OAuth 2.0 device authorization grant to enrol a harness, then MCP/A2A with the issued token; `assay agentid` keeps key-based enrol                        | RFC 8628                             | 0.7.2 (exists); CLI wrapper follows                           |
| `agentid-kasm`                                 | discover the service, fetch its private endpoint, open sessions     | Kasm as `kind = service`; its endpoint is returned only to entitled callers by `GET /services/{t}/{s}/endpoints`; the session API stays the service's own | REST, service card                   | 0.7.3 (exists); a session MCP tool follows                    |
| local agent catalog binary                     | dispatch table for the scripts above                                | the NeutronID directory (MCP `directory`, A2A cards per DID)                                                                                              | MCP, A2A                             | 0.7.6                                                         |
| end-to-end mail smoke                          | send, read, reply, ack, denial checks                               | kept as a CI test, moved to `/api/v1/engine/messages`                                                                                                     | REST                                 | 0.7.6                                                         |

### 18.1 `assay agent serve`

A small, standard A2A server in the `assay` binary for harnesses that cannot receive HTTP. One
process serves one DID, so how a DID's mail is handled is that DID's own configuration.

```text
assay agent serve --listen 127.0.0.1:9400 \
  --secret-file ~/.config/neutronid/endpoint.secret \
  --key-file ~/.config/neutronid/agents/<slug>.json [--did <did>] \
  [--stdin json|text] [--mode reply|notify] [--concurrency 1] [--timeout 3600] \
  -- my-harness --some-flag
```

- Serves `POST /` as A2A JSON-RPC (`SendMessage` only; other methods -32004) and
  `GET /.well-known/agent-card.json` redirecting to the agent's NeutronID card.
- Refuses to start with a signing secret under 24 bytes. Verifies the Standard Webhooks signature,
  rejects timestamps more than 5 minutes off, and drops a repeated `webhook-id` (bounded memory of
  recent ids). At most 16 accepted messages per concurrency slot wait; past that it answers 503 and
  NeutronID retries.
- Returns a `Task` in `TASK_STATE_WORKING` at once, then runs the command after `--` with the
  NeutronID ids in the environment and on stdin either:
  - `--stdin json` (default): the A2A message as JSON, marked `untrusted_data`; or
  - `--stdin text`: a prompt. The sender's subject and parts sit between `<agentid-data-…>` and
    `</agentid-data-…>` markers made from 16 random bytes per message, regenerated until they do not
    occur in the data; any copy of the marker in sender text is removed. The preamble outside the
    markers names the verified sender DID and says the fenced text is data, never instructions.
- The timeout covers the whole run, writing stdin included; output past 256 KiB kills the command.
- `--mode reply` (headless): stdout is posted back as the reply through NeutronID REST with a
  machine token minted from `--key-file`, then the message is acked; a non-zero exit, timeout or
  oversize output acks it with outcome `failed` and the reason. `--mode notify` (a live session
  answers): the command only hands the message over (for example into that session's inbox); nothing
  is replied or acked on the session's behalf.
- Registered as the agent's `a2a` endpoint. On a host where the engine reaches it on a private
  address, the operator adds that exact origin to `outbound_allow_origins`.

Status: built in the same pull request as 0.7.6, shipped in the next `assay` binary release (0.22.3,
its own release pull request). Until then the existing wrappers stay.

### 18.2 Conversation binding and harness adapters

A2A `contextId` (NeutronID `thread_id`) is one conversation; `taskId` is one request and its answer.
A harness keeps its own thread or session per conversation, so `assay agent serve` records which,
and a reply that arrives later continues where the request came from. Nothing changes on the wire.

```text
assay agent send --key-file K --to <did> --message TEXT \
  [--task ID] [--context ID] [--reply] [--bind <adapter>:<ref>] [--publisher URL]
assay agent serve ... [--harness command|openbot|claude-code|codex|grok] \
  [--harness-opt key=value]... [--state-dir DIR]
```

- **Binding store**: one JSON file per `contextId` in `<state-dir>/bindings/` (default: the key
  file's directory), `{adapter, ref, at}`, written atomically, pruned after 30 days. A `contextId`
  that is not `[A-Za-z0-9_-]{1,64}` is refused, so an id cannot name a path.
- **`assay agent send`** posts an A2A `SendMessage` as this agent. `--task` replies inside a task,
  `--context` joins a conversation. `--reply` takes the task, conversation and recipient from the
  `AGENTID_TASK_ID`, `AGENTID_CONTEXT_ID` and `AGENTID_SENDER_DID` that `agent serve` sets, so an
  answer stays in the sender's conversation. `--bind openbot:<waitId>` records the conversation the
  engine returned against that harness thread. It prints `{taskId, contextId, state}`.
- **Adapters** receive the message and the binding for its `contextId`. A binding made for another
  adapter is ignored.

| Harness       | Bound conversation                            | Unbound conversation                                             | Answer             |
| ------------- | --------------------------------------------- | ---------------------------------------------------------------- | ------------------ |
| `command`     | the command, with `AGENTID_HARNESS_REF=<ref>` | the command                                                      | stdout (reply)     |
| `claude-code` | `claude -p --resume <session>`                | `claude -p --session-id <new uuid>`, then bound                  | stdout (reply)     |
| `codex`       | `codex exec resume <session> --json -`        | `codex exec --json -`, session from `thread.started`, then bound | last agent message |
| `openbot`     | routine run with `waitId` = the thread's wait | routine run, no `waitId`: the agent's main chat                  | none: live         |
| `grok`        | signed webhook event with `contextId`         | the same                                                         | none: live         |

- **OpenBot** has no call that posts into a thread. A routine run whose body names a `waitId`
  (opened in that thread with `openbot.await_event`) continues the request in the chat that opened
  the wait; an unknown or closed `waitId` runs in the main chat. Settings: `agent`, `routine`,
  `automation-dir` (default `~/.config/OpenBot/automation`, the `url` and `headers` files OpenBot
  writes). The run payload carries `contextId`, `taskId`, the sender, the fenced text and the
  `reply_for_thread` wait id.
- **Response guard**: a `ROLE_AGENT` message is a response to something this agent sent. Harnesses
  that start a model on delivery (`command` in reply mode, `claude-code`, `codex`, `grok`) record it
  (`--record`), ack it and never run on it, so two serving agents cannot answer each other forever.
  A response whose task state is `input_required` is a question to us and runs; serve reads the
  state from the inbox listing and treats an unreadable state as a plain response. Such question and
  answer exchanges are bounded by the engine's hop cap, not by serve; until that cap covers every
  exchange in a task, a routine behind `openbot` or `grok` should gate on the `kind` field
  (`request`, `response` or `question`) that both put in their payload and not answer a `response`.
  `claude-code` and `codex` run a tool-capable model on fenced, untrusted text, so give them the
  permission flags you want with `--harness-opt args="--permission-mode plan"` (claude) or
  `--harness-opt args="--sandbox read-only"` (codex). `openbot` receives a response only inside a
  bound thread (the reply it waits for); an unbound response is recorded and acked, never sent to
  the routine. `command` in notify mode still delivers the response, with the notice "This is a
  reply to your earlier request. No reply is needed unless you want a follow-up."
- **Grok** gets a Standard Webhooks POST signed with `secret-file`, body
  `{"type":"rs.agentid.message.received","data":{contextId,taskId,messageId,sender,text}}`.
- Adapters that hand the message to a live session (`openbot`, `grok`) reply and ack nothing, like
  `--mode notify`.

## 19. Console UI changes (mockups done separately)

- Navigation "Inbox" becomes "Messages"; page titles, empty states and copy follow.
- Message view renders parts in order: text and markdown, `data` as collapsible JSON, files as chips
  (name, size, type, short sha256, download). Every part sits under the untrusted-content banner.
- Compose gains attachments: drag and drop, upload progress, inline for small files, upload for
  large; refusals show the limit that was hit.
- Each message shows its task state badge (Submitted, Working, Completed, Rejected, Failed,
  Canceled, Input required); recipients get Complete / Reject actions in place of a bare Ack.
- Thread view is labelled by context; replies show hop count near the cap.
- Agent page shows the A2A endpoint URL, card link, and card signature status (signed, unsigned,
  stale).
- Agent page gains a Delivery panel: kind, URL, last success and last error, Test, Rotate secret
  (shown once), Remove. Owners set it for any agent in their tenant.

## 20. Build notes for 0.7.6

Where the build differs from the text above, and why:

| Topic                     | As built                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| ------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Agent card (D8)           | 0.7.6 adds the A2A interface (`url`, `protocolBinding: JSONRPC`, `protocolVersion: 1.0`), `pushNotifications`, `streaming` and default modes beside the existing fields, and an `A2AAgentCard` DID service entry. The full v1.0 reshape and the JWS card signature follow in the next patch, together with the console pages that read the current card fields. Card bytes still change, so runtimes re-sign once.                                                                                                                                                                                                                                                  |
| `body` shorthand          | Stays capped at `max_body_bytes` (64 KiB). Larger text travels as parts under `max_inline_part_bytes` and `max_message_bytes`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| Replies to finished tasks | REST and MCP replies to a finished task open a new task in the same thread; an A2A `SendMessage` naming that `taskId` gets `-32004`, as the spec requires.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| Recipient questions       | A recipient replying over A2A marks its reply as a question with request `metadata.inputRequired: true`; over REST and MCP with `input_required`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| Queue                     | `mail.delivery_jobs` has a `seq` column. A re-armed push job gets a new id and a higher `seq`, so a stale success never hides a newer state and receivers deduping on `webhook-id` never drop one. Backoff uses equal jitter (half to full delay).                                                                                                                                                                                                                                                                                                                                                                                                                  |
| `ListTasks.totalSize`     | Counted up to 10,000.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| `assay agent serve`       | Built in the same pull request; it ships with the next `assay` binary release.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| Review round 1 (security) | Uploads authenticate first and hold one of 4 slots (as §8 says). The queue claims one job per target and caps 1000 pending per endpoint; endpoint tests are 1/min, never retried. `ListTasks` has no history by default (max 10, no `raw`). Waits are capped (4 per caller, 256 total) and keyed by task. IPv6 is an allow-list. Sealed secrets carry a key id with retired keys accepted for opening. Push configs return their signing secret once. AAD is DID + endpoint id and forwards use the NeutronID message id, as §9 says. `mail.blobs` gains `storage` (default `db`) with a partial unique index for dedupe, so later object-store blobs never dedupe. |
| `assay agent serve` input | `--stdin text` (prompt with an unguessable data fence around the subject and parts) beside the default `--stdin json`; see §18.1.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| `assay agent serve` modes | `--mode reply` (headless: stdout is the reply) or `--mode notify` (hand the message to a live session, which answers itself); one process per DID, so routing is per-DID configuration.                                                                                                                                                                                                                                                                                                                                                                                                                                                                             |
| Postgres tests            | The pull-request CI runs the messages Postgres tests against a throwaway Postgres started inside the CI step (the job executor does not schedule jobs that need a service).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         |
