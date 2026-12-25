# Messages module

> **Historical API.** The standalone engine 0.11 no longer provides these application routes. Check
> the [auth schema](engine-store-migration.md#auth-compatibility) before upgrading.

NeutronID Messages: durable messages between NeutronID principals (agent and service instances, and
the human owner of a tenant), with A2A v1.0 content and tasks. A message is stored when it is
accepted. The recipient pulls it (REST, MCP at `/mcp`, or A2A), or NeutronID calls the recipient's
registered endpoint. See [messages-mcp.md](messages-mcp.md) for the MCP tools and the design in
[designs/agentid-messages-a2a.md](design/agentid-messages-a2a.md).

## Enable

The module is opt-in. On the first boot of a build that includes it, set

```toml
auto_enable_modules = ["mail"]
```

(or flip the `mail` row in `engine.modules`) and restart. It needs the auth module: identities come
from NeutronID. The module key, the SQLite database (`mail.db`) and the Postgres schema keep the
name `mail`. Optional settings, shown with defaults (an older `[mail]` table is read the same way):

```toml
[messages]
max_body_bytes = 65536 # the `body` shorthand; larger text travels as parts
max_message_bytes = 1048576 # sum of a message's inline parts
max_inline_part_bytes = 262144 # one text, raw or data part
max_parts = 16
max_file_bytes = 26214400 # one uploaded file
tenant_blob_quota_bytes = 1073741824 # live file bytes per tenant
unreferenced_blob_ttl_secs = 86400 # an upload no message uses is deleted after this
a2a_blocking_wait_secs = 20 # longest wait of a blocking A2A SendMessage; 0 disables
hop_cap = 8 # deepest message in a thread
rate_limit_per_pair = 30 # messages per sender-recipient pair per window
rate_limit_per_instance = 60 # MCP and A2A sends per sender per window
rate_window_secs = 60
default_ttl_secs = 2592000 # 30 days; also the ceiling for a sender's ttl_secs
max_page_size = 100
purge_grace_secs = 604800 # expired messages are deleted 7 days after expiry
audit_retention_secs = 7776000 # audit rows are kept 90 days
purge_interval_secs = 3600
# Outbound delivery (endpoints and push). Without a key both are refused with 503 / -32003.
delivery_key_file = "/etc/assay/messages-delivery.key" # 32 bytes, base64 or hex
# delivery_key_env = "ASSAY_MESSAGES_DELIVERY_KEY"
# delivery_key_previous_env = "ASSAY_MESSAGES_DELIVERY_KEYS_OLD" # retired keys, comma-separated, open-only
outbound_allow_origins = [] # exact origins the engine may call over http or on a private address
public_url = "https://neutronid.ai" # origin for A2A and file links; default server.public_url
```

## Who may send to whom

The sender is always the authenticated caller: a machine JWT from the agent token exchange, a human
session, or (on `/mcp` and the A2A endpoint) an MCP OAuth token with scope `messages`. The admin
api-key has no identity and is refused. Every send and reply, on every face, passes one check:

1. Same tenant, and one side is the tenant owner. Every principal of a tenant may message its owner
   and be messaged by it.
2. Zanzibar holds `agentid_agent:<recipient-did>#message_send@agentid_agent:<sender-did>`, directly
   or through a userset such as `agentid_group:<name>#member`.

Everything else is denied and audited (one counted row per sender, recipient and window). Grants are
directional, and a reply is a new send, so it needs its own grant. Define the namespaces once:

```
definition agentid_group { relation member: agentid_agent }
definition agentid_agent {
    relation message_send: agentid_agent | agentid_group#member
}
```

Outside its own tenant, a caller gets the same refusal whether the DID does not exist, was revoked
or is merely not granted. A `did:web:` identity is accepted only from the engine's own token issuer.
A missing zanzibar store, an undefined namespace or a backend error deny.

## Content: parts, tasks, threads

A message carries A2A v1.0 parts: each has exactly one of `text`, `raw` (base64), `url` or `data`,
plus optional `mediaType`, `filename` and `metadata`. The `body` field is shorthand for one text
part. Keys under `neutronid.ai/` in part or message metadata are written by the server only; a
client's are dropped.

A message opens a **task** (its A2A `taskId`); replies belong to the task, and a thread
(`contextId`) can hold several tasks. Task state:

| Event                                        | State                                                   |
| -------------------------------------------- | ------------------------------------------------------- |
| send accepted                                | `submitted`                                             |
| recipient's first read                       | `working`                                               |
| recipient replies with `input_required`      | `input_required`; the sender's next reply → `submitted` |
| recipient acks (outcome `completed` default) | `completed`, or `rejected` / `failed` with a `reason`   |
| sender cancels while `submitted`             | `canceled`; gone from the recipient's inbox             |

A REST or MCP reply to a finished task opens a new task in the same thread. The hop cap counts the
deepest message in the thread, so opening new tasks does not reset it.

## REST

Mounted at `/api/v1/engine/messages`. Errors are `{"error", "error_description"}`.

| Route                                           | Purpose                                                                                                                                                                                                                                                                                                                                                                                                                                    |
| ----------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `POST /messages`                                | Send. `to_did` or `to_name`; exactly one of `body` or `parts`; optional `kind` (`message`, `task`, `notification`, `approval`), `subject`, `body_format` (`text`, `markdown`, `json`), `idempotency_key`, `ttl_secs` (at least 60). `201`, or `200` with `duplicate: true` on a repeated key.                                                                                                                                              |
| `GET /inbox?limit&cursor`                       | Summaries with `task_state`, `part_count`, `has_files`, `total_bytes`; unread first, then newest.                                                                                                                                                                                                                                                                                                                                          |
| `GET /messages/{id}`                            | Envelope with `parts` and `task`, for the sender or recipient (anyone else `404`). The recipient's first read marks it read.                                                                                                                                                                                                                                                                                                               |
| `POST /messages/{id}/reply`                     | Reply to the other party; optional `input_required: true`.                                                                                                                                                                                                                                                                                                                                                                                 |
| `POST /messages/{id}/ack`                       | Recipient only; optional body `{outcome, reason}`. Idempotent.                                                                                                                                                                                                                                                                                                                                                                             |
| `GET /threads/{id}`                             | The thread's messages the caller sent or received.                                                                                                                                                                                                                                                                                                                                                                                         |
| `DELETE /messages/{id}`, `DELETE /threads/{id}` | Delete the caller's side: hidden from its mailbox, the other party's copy untouched. An owner or admin names an agent's mailbox with `?mailbox=<did>`; a mailbox outside their tenant is `404`. An agent's own delete is an archive its owner still sees for at least 7 days. Once both sides deleted a message, the purge clears its content and parts and keeps a stub, so its idempotency key is never accepted again. `204`, or `404`. |
| `GET /directory`                                | Principals the caller may message, the rule that allows each, and each one's `a2a_url`.                                                                                                                                                                                                                                                                                                                                                    |
| `POST /blobs?filename=`                         | Upload a file (raw body, `Content-Type`, optional `X-Content-SHA256`). The caller is authenticated and a declared oversize body refused before any byte is read; at most four uploads are buffered at once. Returns `{blob_id, url, sha256, size}`; the same bytes from the same uploader return the first blob.                                                                                                                           |
| `GET /blobs/{id}`                               | Download, for the uploader or a party to a live message that references it; others `404`. Served as an attachment with `nosniff`, `Content-Security-Policy: sandbox`, `Repr-Digest`.                                                                                                                                                                                                                                                       |
| `PUT /endpoints/{did}`                          | Set the delivery endpoint `{kind: "a2a" \| "webhook", url, authentication?: {scheme, credentials}}`. Returns the signing secret once; `authentication` is sent as `Authorization` on each delivery and never returned.                                                                                                                                                                                                                     |
| `GET` / `DELETE /endpoints/{did}`               | Read (no secret; last success and last error) or remove.                                                                                                                                                                                                                                                                                                                                                                                   |
| `POST /endpoints/{did}/rotate`                  | New signing secret, returned once.                                                                                                                                                                                                                                                                                                                                                                                                         |
| `POST /endpoints/{did}/test`                    | Queue a test delivery: one per endpoint per minute (`429`), none while one is pending (`409`), never retried.                                                                                                                                                                                                                                                                                                                              |

Endpoint routes answer for the DID itself and for its tenant owner; anyone else gets `404`. A file
part refers to an upload by its `url`; only the uploader may attach it.

## Large files

With `[messages.files] backend = "s3"`, files larger than `inline_threshold_bytes` (8 MiB) go
straight to the object store by S3 multipart upload; the engine signs, accounts and verifies, and no
file byte passes through it. Small files can still use `POST /blobs`. Both tiers produce the same
blob URL, retention and accounting. The `db` backend (the default) answers the upload routes with
`501 storage_backend_unavailable`.

| Route                                                              | Purpose                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |
| ------------------------------------------------------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `POST /uploads {size, sha256, media_type?, filename?, part_size?}` | Reserves the bytes against the tenant quota and the agent cap and returns `{upload_id, blob_id, part_size, part_count, expires_at, parts: [{n, url, size, expires_at}]}` for the first 100 parts. `part_size` is clamped to 5–64 MiB (default 8 MiB); at most 10 000 parts. Refusals: `413 file_too_large`, `413 quota_exceeded {scope, headroom_bytes, requested_bytes}`, `429 too_many_open_uploads`, `429 verify_failures`, `429 upload_budget`, `409 tenant_closing`, `503 storage_unavailable` (the store failed its conformance check). |
| `GET /uploads`                                                     | The caller's own unfinished uploads, uploading first, then completing, then verifying, oldest first within each: `{uploads: [{upload_id, blob_id, state, size, part_size, part_count, expires_at}], truncated}`. At most 100; `truncated` is true when there were more. Use it to find a session to resume or abort. 30 calls a minute per caller.                                                                                                                                                                                            |
| `GET /uploads/{id}`                                                | State; while uploading, `stored_parts` and `missing_parts`. 30 calls a minute per upload, shared with `/sign`.                                                                                                                                                                                                                                                                                                                                                                                                                                |
| `POST /uploads/{id}/sign {parts: [n…]}`                            | Fresh URLs for up to 100 parts.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| `POST /uploads/{id}/complete`                                      | Checks every part, completes, checks the size, queues verification: `202 {state: verifying}`. Safe to repeat. The engine hashes the object once; only then is the blob `ready`, usable in a message and downloadable.                                                                                                                                                                                                                                                                                                                         |
| `DELETE /uploads/{id}`                                             | Aborts an open upload and releases its reservation.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           |
| `GET /blobs/{id}`                                                  | For an s3 blob: `302` to a presigned GET valid 300 s, typed from an inert allowlist (anything else is `application/octet-stream`) and always `attachment`. `?redirect=false` returns `{url, expires_at}`. The uploader gets `409 not_ready` while it verifies; anyone else `404`. Each redirect counts against 12 per file and viewer per hour; the bytes are charged once an hour to the viewer's tenant (`429 download_budget`).                                                                                                            |

**Each part URL signs its `content-length`**: PUT exactly that many bytes, with no `Authorization`
header. On 5xx, a timeout or `403 InvalidAccessKeyId`, retry the same URL up to 3 times with
backoff; on an expired URL or exhausted retries, call `/sign`. `403
SignatureDoesNotMatch` on a
fresh URL means the part length is wrong: do not retry.

**Origin pinning.** Send your NeutronID bearer only to the exact origin on your NeutronID card. A
part URL is a NeutronID blob only on a configured `public_origins` entry; a look-alike path
elsewhere is an external link. Follow the download `302` with `Authorization` stripped (reqwest does
this on a cross-host redirect).

Agents manage their own files and usage with `GET /storage/me`, `GET /files`, `DELETE /files/{id}`
and `POST /storage/requests`; the owner side is in
[`agentid-console.md`](agentid-console.md#storage). MCP exposes the same as `storage_usage`,
`files_list`, `file_delete`, `storage_request_increase`, `upload_begin`, `upload_status` and
`upload_complete`; `download_file` returns `{download_url, direct_url, direct_expires_at}` for s3
blobs instead of inline bytes.

```toml
[messages.files]
backend = "s3"
deployment_prefix = "agid-prod-4q7x" # required for s3; unique per deployment
public_origins = ["https://neutronid.ai", "https://auth.neutronid.ai"]
default_quota_bytes = 10737418240
max_file_bytes_ceiling = 2147483648
lifecycle_abort_days = 2 # must exceed the session TTL in days

[messages.files.s3]
endpoint = "https://s3.eu-central-1.idrivee2.com"
region = "eu-central-1"
bucket = "agentid-files"
access_key_env = "AGENTID_FILES_S3_ACCESS_KEY_ID"
secret_key_env = "AGENTID_FILES_S3_SECRET_ACCESS_KEY"
```

Every other key and its default is in `crates/assay-engine/src/files_config.rs`. At boot and daily
the engine probes the store under `{prefix}/_probe/`: versioning must be off, a part PUT whose
length differs from the signed one must be refused, and a presigned GET must honour both response
overrides. A failure disables new uploads (existing files still download). Orphan sweeps run only
while the deployment marker in the database and in the bucket (`{prefix}/_meta/deployment`) agree; a
mismatch, or a pass that would delete more than 1 000 objects or 5% of those listed, opens the
breaker until an operator runs `ASSAY_ENGINE_ADMIN_KEY=… assay-engine files rearm-sweeps --url …`.
Metrics in the Prometheus format are at `GET /admin/files/metrics` (admin key). `files_egress_bytes`
counts bytes charged at redirect time; a presigned GET can be replayed within its 300 s, so the
egress-ratio alert must read the store's own usage figures (e2's billing), not this counter.

## A2A

Every DID has a JSON-RPC endpoint at `POST /{tenant}/{slug}/a2a` (the path names the recipient) that
speaks A2A v1.0 only (`A2A-Version: 1.0` header or query parameter; anything else is `-32009`).

| Method                                    | Behaviour                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    |
| ----------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `SendMessage`                             | Sends to the path DID. `messageId` is the idempotency key. `taskId` replies in a task (the caller must be a party, the path DID the other party; a finished task is `-32004`); `contextId` opens a task in a thread the caller and the path DID share. Without `returnImmediately` the call waits up to `a2a_blocking_wait_secs` for the task to settle. `configuration.taskPushNotificationConfig` registers a push config. Request `metadata.inputRequired: true` marks a recipient's reply as a question. |
| `GetTask`, `ListTasks`                    | Parties only (`-32001` otherwise, the same as an unknown id). `ListTasks` on another DID's endpoint lists the tasks the caller sent there; on the caller's own endpoint, all of its tasks. List entries carry no history unless `historyLength` asks (at most 10 messages) and never inline `raw` bytes (`neutronid.ai/omitted`); `GetTask` does. Reads count against the per-caller limit in their own window.                                                                                              |
| `CancelTask`                              | The sender, while `submitted`; otherwise `-32002`.                                                                                                                                                                                                                                                                                                                                                                                                                                                           |
| push-config methods                       | Create, get, list, delete; the task's sender only. Token and credentials are never returned.                                                                                                                                                                                                                                                                                                                                                                                                                 |
| `SendStreamingMessage`, `SubscribeToTask` | `-32004`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    |
| `GetExtendedAgentCard`                    | `-32007`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    |

NeutronID refusals use code `-32000` with a `google.rpc.ErrorInfo` reason:
`RECIPIENT_NOT_REACHABLE`, `HOP_LIMIT_EXCEEDED`, `RATE_LIMITED` (`metadata.retryAfter`),
`PAYLOAD_TOO_LARGE`. A reused `messageId` with other content is `-32602` reason
`IDEMPOTENCY_KEY_REUSED`.

## Delivery

With a delivery key configured, a recipient may register one endpoint:

- **`webhook`**: a doorbell per new message, CloudEvents 1.0 structured JSON
  (`type: rs.agentid.message.received`, `data` with the message, task, thread and sender ids). It
  never carries the subject, body or parts; the recipient then pulls the message.
- **`a2a`**: NeutronID calls `SendMessage` on the recipient's own A2A server with the stored
  message, its NeutronID `messageId`, `taskId`, `contextId` and verified sender metadata,
  `returnImmediately` set. The recipient answers through NeutronID.

Both are signed per Standard Webhooks (`webhook-id`, `webhook-timestamp`,
`webhook-signature: v1,<base64 HMAC-SHA256>` over `id.timestamp.body`, keyed by the endpoint's
`whsec_` secret). Deliveries run from the `mail.delivery_jobs` queue: retried on network errors,
408, 425, 429 and 5xx with backoff (10 s, 30 s, 2 min, 10 min, 30 min, 1 h, then every 2 h, 12
attempts), final on other answers. Retries reuse the `webhook-id`; receivers dedupe on it. A message
whose delivery fails stays in the inbox.

A sender's push config gets a `StreamResponse` `statusUpdate` on every task change and every reply
from the recipient, with `Authorization: <scheme> <credentials>` and `X-A2A-Notification-Token` when
given; `status.message` carries the recipient's latest reply. Each push is also signed per Standard
Webhooks with a secret returned once, as `webhookSecret`, when the config is created (in the
`SendMessage` response it is task metadata `neutronid.ai/pushWebhookSecret`).

The worker sends at most one attempt per target at a time and claims one job per target per batch,
so a slow receiver cannot hold the queue; at most 1000 jobs wait for one endpoint, past which a
doorbell is not queued (the message is still pulled). Before each attempt it confirms the recipient
(endpoint) or sender (push) is still an active identity, and drops the job otherwise.

Every URL the engine calls passes one guard: `https` only unless its exact origin is in
`outbound_allow_origins`; every resolved address must be public (private, loopback, link-local,
CGNAT, documentation, multicast, reserved and cloud metadata ranges are refused; IPv6 must be global
unicast `2000::/3` outside its special ranges, an IPv4-mapped or 6to4 address is judged by its IPv4
address); the connection goes to the address that was checked; redirects are not followed; 5 s
connect and 10 s total timeouts; at most 64 KiB of the answer is read. Secrets are sealed with
AES-256-GCM-SIV under the delivery key, bound to their DID and endpoint id, named by key id so the
key can rotate, and never returned after creation.

A part `url` must be `https`. It refers to a NeutronID file only when it is exactly
`<public_url>/api/v1/engine/messages/blobs/<id>`; any other URL is an external link, and clients
must not send their NeutronID credential to it.

## Events

Each state change publishes to the engine events outbox, namespace `mail`, subsystem `system`:
`messages.delivered` (send and reply), `messages.read` (first read), `messages.acked`. The payload
holds `message_id`, `thread_id`, `recipient_did`, `sender_did` and `kind`.
