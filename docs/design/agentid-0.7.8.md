# NeutronID engine 0.7.12: persona, grants, governance, who an agent acts for

Renumbered several times: an auth hotfix shipped as 0.7.7, large files as 0.7.8, the upstream
sign-in fix as 0.7.9, crash survival as 0.7.10 and the login-form error as 0.7.11, so this release
is assay-engine 0.7.12 (assay-auth 0.8.0, assay-mail 0.3.0, assay-vault 0.6.8, assay-lua 0.24.0).
The file keeps its 0.7.8 name.

Status: built and reviewed; section 13 added for AgentKit Pages phase 2. Tracking: Peg AP-66.

Every migration below is additive (new tables, nullable columns, defaults). No existing column
changes meaning, so 0.7.11 and 0.7.12 roll forward and back on the same database. auth goes to V23
(V22, then V23 for section 13), mail to V5.

## 1. Signed A2A 1.0 card and persona

### 1.1 Card reshape (D8)

`agent_card_for` emits the card from `agentid-messages-a2a.md` section 6: `provider`, one
`supportedInterfaces` entry (`url`, `protocolBinding: JSONRPC`, `protocolVersion: 1.0`),
`capabilities{streaming, pushNotifications, extensions[]}`, `securitySchemes`,
`securityRequirements`, default modes, skills with `description` and `tags`. Custom keys leave
`capabilities` and the top-level `extensions` object. `did`, `kind`, `runtime` and `transport` move
into the `https://neutronid.ai/ext/did/v1` extension params; limits into
`https://neutronid.ai/ext/messages/v1`.

### 1.2 JWS card signature

- The runtime signs a detached JWS: protected header
  `{"alg":"EdDSA","kid":"<did>#<key_id>","typ":"JOSE"}`, payload the RFC 8785 canonical card without
  `signatures`. Card content is strings, booleans, integers and arrays, with ASCII keys, so
  canonical form is sorted keys plus compact serde_json output. A test pins this against the RFC
  8785 appendix vectors that fall in that subset.
- `POST /agent-card-signature {did, protected, signature}`. The server checks `alg`, resolves `kid`
  to an active key of that DID, verifies over its own canonical bytes of the current card, and
  stores `card_jws_protected`, `card_jws_signature` and `card_sha256` (auth V22 columns on
  `agent_instances`).
- Serving attaches `signatures:[{protected, signature}]` only when the current card's SHA-256 equals
  `card_sha256` and the key is still active. Any profile, persona or icon change drops the signature
  until the runtime re-signs. The `agentid-card/v1` statement format is removed (cutover;
  `assay agentid` signs the JWS).

### 1.3 Persona extension

Card entry, public part only:

```json
{
  "uri": "https://neutronid.ai/ext/persona/v1",
  "required": false,
  "params": {
    "pronouns": "they/them",
    "voice": { "language": "en", "locale": "en-GB", "accent": "...", "style": "..." }
  }
}
```

- `pronouns` is one of `he/him`, `she/her`, `it/its`, `they/them`, or absent. Nothing is inferred.
- Private voice part: `{provider, voice_id, cloned_voice_ref, rate, pitch}` (rate 0.25 to 4.0, pitch
  -20 to +20 semitones, ids up to 200 chars, `cloned_voice_ref` an opaque reference, never audio).
  It never appears on the card, the DID document or the directory.
- Storage: `auth.agent_profiles` gains `persona_public JSONB '{}'`, `persona_private JSONB '{}'`.
- Write: `ProfilePatch` gains `persona: {public?, private?}`; both the owner
  (`PATCH
  /agent-instances/{id}`) and the agent (`PATCH /agent-self`) may set it. Validation is
  strict (`deny_unknown_fields`, enum pronouns, BCP 47 shape for language/locale, 64-char accent and
  style).
- Read of the private part: the owner tenant, the agent itself, and members of a tenant that holds
  an **approved, active** row in `auth.subscriptions` for that DID. `GET /agents/{did}/persona`
  returns `{public, private?}`.
- MCP `whoami` returns `persona{public, private}` (self). `directory` returns `pronouns` and public
  `voice` per principal; private parts are added only for entries the caller's tenant subscribes to,
  under the rule above.

### 1.4 Icon

- `PUT /agent-instances/{id}/icon` (owner) and `PUT /agent-self/icon` (agent) take raw bytes, at
  most 16 KiB, PNG, JPEG or WebP accepted by magic number. SVG and anything else is refused (no
  scriptable formats). `DELETE` clears it.
- Stored as `auth.agent_profiles.icon BLOB/BYTEA` and `icon_type`.
- The card carries `iconUrl: "data:<type>;base64,..."`. Nothing external is fetched or linked, so
  there is no URL to rewrite and no tracker.

## 2. Self-service delivery endpoints

- MCP tools `set_delivery_endpoint{kind, url, cloudevents_mode?}` and `get_delivery_endpoint` for
  the caller's own DID. They wrap the existing `PUT`/`GET /endpoints/{did}` logic (SSRF guard, 1/min
  test limit, secret returned once on create or rotate).
- `mail.endpoints` gains
  `ce_mode TEXT NOT NULL DEFAULT 'structured' CHECK (ce_mode IN
  ('structured','binary'))` (mail
  V4).
- Binary mode, per the CloudEvents HTTP protocol binding 1.0: body is the event `data` as
  `application/json`; `ce-specversion`, `ce-id`, `ce-source`, `ce-type`, `ce-subject`, `ce-time`
  headers carry the attributes. Standard Webhooks signing covers the body actually sent, so
  receivers verify the same way in either mode.
- Console: `GET /endpoints/{did}` already returns `last_ok_at`, `last_error_at`, `last_error`; it
  gains `ce_mode` and `last_delivery{job_id, status, at, http_status?}` from the newest
  `delivery_jobs` row. Set and test routes are unchanged.

## 3. Grants (authz review requested)

### 3.1 Expiring tuples

- `auth.zanzibar_tuples.expires_at DOUBLE PRECISION NULL` (epoch seconds, like the other auth
  timestamps). The primary key is unchanged; rewriting a tuple updates `expires_at` (upsert), so the
  latest write wins and a permanent grant can be shortened or extended explicitly.
- Enforcement is inside the check CTE, in both the seed and the recursive step:
  `AND (t.expires_at IS NULL OR t.expires_at > $now)`. `$now` is bound once per check so one
  evaluation sees one clock. The same predicate is added to `list_tuples`, `expand`,
  `lookup_resources` and `lookup_subjects`, Postgres and SQLite. An expired tuple is dead before the
  sweeper runs; the sweeper only tidies.
- Sweeper: an engine task every 60 s deletes up to 1000 expired tuples per pass and writes one
  `authz.grant.expired` audit row per tuple under the object's tenant.
- `POST /grants` and the preset route accept `expires_in_days` (1 to 365).
  `POST
  /grants/requests/{id}/approve` accepts `days` ("approve for N days").

### 3.2 Presets

Code templates that expand into ordinary tuples, written in one transaction and audited per tuple
with `detail.preset`:

| Preset             | Input              | Tuples                                                                                            |
| ------------------ | ------------------ | ------------------------------------------------------------------------------------------------- |
| `messaging_peer`   | agent A, agent B   | `agentid_agent:A#message_send@agentid_agent:B` and `agentid_agent:B#message_send@agentid_agent:A` |
| `service_consumer` | service S, subject | `agentid_service:S#consumer@<subject>`                                                            |

`POST /grants/presets/{name}`, scope `grants:write`. Each tuple passes the same `validated_tuple`
checks as a single grant, so the caller must own every object it writes. For a cross-tenant
`messaging_peer` the caller owns one side only, so the preset writes its own side and files a grant
request for the other.

### 3.3 Explain ("why denied")

- `resolved_via` (eval.rs:70) is filled: the CTE already carries `path`; on allow it returns the
  path, which the evaluator maps back to tuples. Union returns the first allowing branch;
  intersection returns all branches; exclusion returns the base branch.
- `GET /access/explain?object&relation&subject`, tenant **Owner** role only, object owned by the
  tenant. Returns `{allowed, resolved_via[], expired[], reason}`, where `expired` lists matching
  tuples past `expires_at` and `reason` is one of `allowed`, `no_tuple`, `expired`,
  `depth_exceeded`, `cycle`.

### 3.4 Agent MCP tools

All act as the calling agent; none can widen its own access.

| Tool              | Does                                                                                                                |
| ----------------- | ------------------------------------------------------------------------------------------------------------------- |
| `grants_describe` | vocabulary and presets (read only)                                                                                  |
| `grants_list`     | tuples where the caller is the object or the direct subject, with `expires_at`                                      |
| `access_check`    | `message_send` from the caller to a target DID; subject is fixed to the caller, no `resolved_via`                   |
| `grant_request`   | files a request for the target's owner to approve; refused when target == caller, and the agent has no approve path |

## 4. Governance (authz review requested)

### 4.1 Hash-chained audit

- `auth.tenant_audit` gains `seq BIGINT`, `prev_hash TEXT`, `hash TEXT`, `source TEXT`,
  `delegation JSONB NULL`. New table
  `auth.tenant_audit_head(tenant_id PK, seq, hash,
  anchor_seq, anchor_hash)`.
- `hash = sha256(prev_hash || 0x0a || JCS(id, tenant_id, seq, created_at, kind, action, outcome,
  actor, agent_did, key_id, subject, detail, source, delegation))`.
  The collapse counters (`count`, `last_at`) are mutable by design and excluded; the verifier says
  so.
- Append takes the head row `FOR UPDATE` (Postgres) inside the insert transaction; SQLite is
  single-writer. Rows written before V22 have `seq NULL` and sit outside the chain; the chain starts
  at the first V22 row with `prev_hash` = 64 zeros.
- `POST /audit/verify` (Owner): walks from the anchor in `seq` order, recomputes, returns
  `{ok, checked, first_bad_seq?, head_seq, anchor_seq}`. Bounded to 100,000 rows per call with a
  `from_seq` continuation.

### 4.2 Retention

`auth.tenant_settings` (or the existing tenant state row) gains `audit_retention_days` (default 365,
30 to 3650), set by `PUT /audit/retention` (Owner). The sweeper deletes rows older than the window
in `seq` order and moves the anchor (`anchor_seq`, `anchor_hash`) to the last deleted row, so
verification still starts from a known hash.

### 4.3 Streaming export

- `auth.audit_sinks(tenant_id PK, url, secret_enc, cursor_seq, last_ok_at, last_error_at,
  last_error, created_at)`.
  `PUT`/`GET`/`DELETE /audit/sink`, `POST /audit/sink/test` (Owner).
- A worker posts batches of up to 100 rows in `seq` order, signed with Standard Webhooks headers
  (the signer moves from `assay-mail` to `assay-auth`, which `assay-mail` re-exports, so there is
  one implementation). The URL passes the same SSRF guard as delivery endpoints. The cursor only
  advances on a 2xx; retries back off to 1 h. Each row carries `seq`, `prev_hash` and `hash`, so the
  receiver can verify the chain independently.

### 4.4 Delegation chain fields

`delegation` on audit rows and an optional `act` claim (RFC 8693 shape) on agent tokens:
`[{sub: did, via: "biscuit"|"token_exchange"}]`. 0.7.9 defines and stores them; nothing issues
delegated tokens yet. Hashed into the chain from the start, so adding biscuits later does not change
the hash input.

## 5. Per-service token audience (RFC 8707) (authz review requested)

- `POST /agent-token` accepts `resource` (absolute `https` URI). Accepted only when it equals the
  resource URI of an active `kind: service` agent (its DID's first `service_endpoints` URL) and the
  caller holds `consumer` on that `agentid_service` (or is in the service's tenant). Otherwise
  `invalid_target` (RFC 8707 section 2).
- The token's `aud` is then that resource alone. Without `resource`, `aud` stays the engine-wide
  audience.
- The engine's own verifier checks `aud` against its configured audiences, so a service-scoped token
  is refused by the engine and by every other service that checks `aud`.
- Docs: services must require their own resource as `aud`; the engine-wide aud stays only for
  compatibility and will be deprecated.

## 6. Console data gaps

| Item                  | Change                                                                                                                                      |
| --------------------- | ------------------------------------------------------------------------------------------------------------------------------------------- |
| audit source          | `source` (`console`, `mcp`, `a2a`, `rest`, `system`) set by the writer                                                                      |
| held result           | `OUTCOME_HELD = "held"` for messages parked for approval                                                                                    |
| filter counts, search | `GET /audit/summary` counts per kind/outcome/source under the current filters; `q` does escaped `LIKE` on actor, subject, action, agent_did |
| members               | `last_active` (newest session use), `sign_in_method` (password, passkey, oidc)                                                              |
| Viewer role           | `Role::Viewer` below Member: read-only console, no grants, no messages                                                                      |
| email-bound invites   | invite `email`; accept requires the signed-in user's verified email to match                                                                |
| sessions              | `device`, `browser` parsed from the stored user agent                                                                                       |
| passkeys              | `kind` (platform, cross-platform, synced from backup flags), `last_used_at` updated on sign-in                                              |
| connected apps        | `scopes`, `last_used_at` from `mcp_connections`                                                                                             |
| danger-zone preview   | `GET /danger/{action}/preview` returns agent, active key and member counts affected                                                         |
| agent harness, keys   | owner `PATCH` sets `harness`; `GET /agent-instances/{id}/keys` lists key history (created, rotated, revoked)                                |
| DID lookup            | `GET /agent-instances/by-did?did=` for owners, backing `agent.html?did=`                                                                    |
| presence              | `GET /agents/{did}/presence` (`last_seen`, `online` within 5 min) for owners and approved subscribers                                       |

### Notification email

Preferences exist; nothing sends. 0.7.9 adds a `NotificationMailer` on the same lettre SMTP
transport as recovery, configured by `auth.notifications.smtp` (falls back to `auth.recovery.smtp`).
It sends `grant_request`, `access_denied` (collapsed, at most 1/hour per tenant), `key_change` and
`new_sign_in` to members whose preferences include `email`. Infra needed: an SMTP relay account. The
secret catalog already lists `secrets/platform/smtp`; the deploy needs its host, port, username,
password and a verified `from` address on the agentid domain (SPF and DKIM for that domain at the
relay). If that entry is not a relay that can send as the agentid domain, the deploy stays on in-app
only until one is provisioned.

## 7. Tests and mutation runner

- Each section gets integration tests in the existing harnesses (`assay-auth/tests/console`,
  `assay-mail/tests`). Expiry and CTE changes run on SQLite and on Postgres (`TEST_DATABASE_URL`).
- A mutation runner in `docs/design/agentid-0.7.8-mutants/` (same format as the messages one)
  covers: expiry predicate in seed and recursion, self-grant refusal, explain owner gate, private
  persona gate, icon type check, chain hash input and verify, retention anchor, resource/aud
  binding, binary-mode headers. Results committed.

## 8. Build order

1. Sections 1, 2, 6 (no authz semantics changes) while review runs.
2. Sections 3, 4, 5 after review.
3. Version bump to 0.7.9, CHANGELOG, mutation results, PR, stop before merge.

## 9. Build notes (sections 1, 2, 6)

| Topic              | As built                                                                                                                                                       |
| ------------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Card JWS storage   | Reuses `card_statement` (protected header) and `card_signature`; serving re-verifies over the current canonical card, so no hash column is needed.             |
| Messages extension | Published by URI only; the limits live in `assay-mail` config, which the card builder in `assay-auth` cannot see.                                              |
| Client signing     | `assay agentid` finds its `kid` by matching its public key in the DID document; Lua gets `agentid.card_jws(card_json, kid, key)`.                              |
| DID lookup path    | `GET /agent-lookup?did=` rather than `/agent-instances/by-did`, so it cannot collide with `/agent-instances/{id}`.                                             |
| Key history        | `GET /agent-instances/{id}/keys`; owner `PATCH` accepts `harness` as an alias of `runtime`.                                                                    |
| Audit facets       | `GET /audit/facets` takes the list filters and returns `{total, kind, outcome, source}`.                                                                       |
| `held`             | Agent grant requests are written as `held`.                                                                                                                    |
| Members            | `last_active_at` and `sign_in_method` come from the newest sign-in (`auth.session_meta`); the user-agent string is not stored, only device and browser labels. |
| Viewer             | `Read` routes admit Viewer; `Member`, `Manage`, `Admin` and `Owner` routes do not. Viewers get no notification email.                                          |
| Danger zone        | `GET /danger` gains `impact{active_agents, active_keys, members}` instead of a separate preview route.                                                         |
| Passkeys           | `kind` is `synced` (backup-eligible), `device_bound` or `unknown`; `last_used_at` is set with the sign-count update.                                           |
| Connected apps     | `scopes` are the client's default scopes; `last_used_at` is the bound agent's last MCP or token use.                                                           |
| Notification email | Sent through the recovery SMTP relay (`auth.recovery.smtp`); no separate setting. Quiet hours do not apply to email yet.                                       |

## 10. Review resolutions (Fable design review: BUILD-WITH-CHANGES)

Every finding is adopted. Where this table and sections 3 to 5 differ, this table wins.

| ID    | Resolution                                                                                                                                                                                                                                                                                                                                                   |
| ----- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| H1    | Cross-tenant service token needs `subscription_approved(service_did, caller_tenant)` and a `consumer` tuple. Every refusal is one uniform `invalid_target`.                                                                                                                                                                                                  |
| H2    | `resource` is the service DID and `aud` is that DID. No URL audiences.                                                                                                                                                                                                                                                                                       |
| H3    | The engine signs the audit head `(tenant, seq, hash, anchor_seq, anchor_hash, ts)`; each sink batch carries it. Retention appends a chained `audit.retention.prune` row before deleting. Verify takes `expect{seq, hash}`, checks the signature and reports its trust anchor. Limit: whoever holds both the database and the engine key can rewrite history. |
| M1    | Expiry is enforced in the CTE seed and recursion and in `arrow_targets`, with one `now` per `check()`. An arrow mutant covers it.                                                                                                                                                                                                                            |
| M2    | `write_tuple` writes a permanent tuple: over an expired, unswept one it clears the expiry, as writing after the sweep would; over a live one it keeps the expiry. `set_grant(tuple, expires_at)` is used only by grants, presets and approve, and audits extend or shorten. Approve states `days` or `permanent: true`.                                      |
| M3    | A foreign subject is allowed only as a direct active `agentid_agent` on `message_send`. Pending cross-tenant requests are capped at 3 per (requester tenant, target tenant), counted apart from same-tenant ones. `reason` never goes into email. `grant_request` is rate-limited per agent. A tenant can block another tenant's requests.                   |
| M4    | No same-tenant shortcut for service tokens: minting always requires `consumer`.                                                                                                                                                                                                                                                                              |
| M5    | `agentid-token-exchange/v2` statement `prefix\ndid\nresource\nexp`, required whenever `resource` is sent.                                                                                                                                                                                                                                                    |
| M6    | One append function for every writer. The head row is upserted before it is locked. `UNIQUE (tenant_id, seq)`. SQLite takes `BEGIN IMMEDIATE`. Locks are taken in tenant order. The chain start is in the signed head, and verify reports `unchained_after_start`.                                                                                           |
| M7    | A chained `audit.rollup` row is written when a collapse window closes. Dropped appends are counted and reported by verify.                                                                                                                                                                                                                                   |
| M8    | Retention decreases go through the danger-zone delay, are emailed to owners, and are chained. Deletion never passes the sink cursor (bounded grace) and only removes a contiguous prefix.                                                                                                                                                                    |
| M9    | `outbound` (guard, pinned client, SecretBox) moves to `assay-auth`. The guard runs on every attempt, redirects are refused, AAD is `audit_sink:<tenant>`, the test endpoint is limited to 1/min, `last_error` holds a status class only, and webhook-id is deterministic.                                                                                    |
| M10   | Real JCS (RFC 8785). `created_at` is hashed as integer microseconds. Floats and integers above 2^53 are refused in `detail`. Test vectors are pinned.                                                                                                                                                                                                        |
| L1–L9 | Adopted as written, including: token `exp` capped at the consumer tuple's `expires_at`; a `grants` MCP scope for the grant tools; persona and presence gated by `subscription_approved`; no private persona in audit detail.                                                                                                                                 |

## 11. Build notes (sections 3 to 5)

| Topic                 | As built                                                                                                                                                                  |
| --------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Expiry clock          | `evaluate_at(…, now)` threads one clock through the CTE (bound parameter) and `arrow_targets`. List, expand and lookups use the database clock.                           |
| `resolved_via`        | The CTE carries the tuple path; a branch that does not allow is truncated from the trace, and arrow edges lead their target's path.                                       |
| Grant writes          | `set_grant` returns the previous expiry; the audit detail names the change (`created`, `extended`, `shortened`, `made_permanent`, `unchanged`).                           |
| Cross-tenant requests | Filed in the target tenant with `requested_by` the requester's DID; the per-pair cap counts pending rows by the requester's tenant. Rate: 10 requests per agent per hour. |
| MCP grant tools       | Listed for every client, refused without the `grants` scope. Deployments add `grants` to `[auth.oidc_provider.mcp] scopes` to offer it at consent.                        |
| Service audience      | `invalid_target` is the same body for every refusal. The token's `expires_in` reports the capped lifetime.                                                                |
| Audit store           | `AuditChain` is a supertrait of `ConsoleStore`; one `append_audit` takes the head row (`FOR UPDATE` on Postgres, `BEGIN IMMEDIATE` on SQLite).                            |
| Rollups               | Written on the next event with the same dedupe key after its window closed, before the new row.                                                                           |
| Signed head           | A JWT from the engine's token key (`sub: agentid-audit-head`), verifiable with the engine JWKS.                                                                           |
| Retention             | Default 365 days (30 to 3650). Decreases wait 7 days. Rows the sink has not taken are kept 30 extra days.                                                                 |
| Sink                  | Starts at the anchor, so a new sink receives all retained rows. Backoff doubles from 30 s to 1 h. The sealing key is the messages delivery key.                           |
| Outbound move         | `assay-mail` re-exports `assay_auth::outbound`; the messages mutation runner points at the new paths.                                                                     |

## 12. Deletion and data rights (owner request; Fable reviews with the rest)

All server-enforced, audited, and two-step where destructive (request returns a confirmation,
`.../confirm` performs it, as the danger zone does).

### 12.1 Remove an agent

- `POST /agent-instances/{id}/remove` then `/remove/confirm` (owner). Only a `revoked` instance can
  be removed.
- The instance row stays as a tombstone (`status = removed`, display name cleared). Its keys,
  profile, persona, icon, endpoints, push configs, grants (as object and as subject, group
  memberships included) and last-seen rows are purged.
- The card and DID document answer `410 Gone` with `{"did", "removed_at"}`; the slug and DID are
  never reissued (the unique constraints keep the row). Lists, the directory and lookups skip
  removed instances. Audit history is kept.

### 12.2 Delete my account

- `POST /me/delete` then `/me/delete/confirm` (session only). Refused with `409` while the user is
  the last owner of a tenant that has other members or active agents; they transfer ownership or
  delete the tenant first.
- Confirmation revokes every session and token at once and marks the account `pending_deletion` with
  a 7-day restore window (`POST /me/delete/cancel` after signing in again, which only this state
  allows). The purge after the window deletes the user, passkeys, sessions, tokens, memberships,
  invites they created and their own empty tenant.

### 12.3 Delete messages

- `DELETE /messages/{id}` and `DELETE /threads/{id}` (owner or admin of the mailbox's tenant, or the
  agent itself for its own mailbox). Soft delete on this side only: the row is hidden from this
  mailbox, the other party's copy is untouched. A purge after `purge_grace_secs` removes it; blobs
  no other message references go through the existing blob delete queue.
- Audit rows carry ids and counts, never subject or content.

### 12.4 Export and erase

- `POST /me/export` builds a JSON archive of the caller's own data (profile, memberships, sessions
  metadata, passkeys metadata, tokens metadata, notification preferences, audit rows where they are
  the actor, agents they own with profiles but no key material) and returns it as an attachment.
  Rate-limited to one per hour.
- "Erase me" is account deletion plus anonymisation of actor and subject references to the user in
  tenant audit. The chain hashes `actor` and `subject` through per-field SHA-256 digests stored
  beside them (`actor_digest`, `subject_digest`), so erasure replaces the values with
  `erased:<random>`, sets `redacted`, keeps the digests, and the row still verifies. A chained
  `account.erased` event records which rows were redacted (ids only).

### 12.5 Review resolutions (Fable, §12: BUILD-WITH-CHANGES)

| ID      | Resolution                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| ------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| H4      | `actor` and `subject` enter the chain as per-row commitments `SHA-256(salt ‖ value)` with a fresh 32-byte salt stored beside each (`actor_salt`, `subject_salt`). Erase deletes value and salt. The hash input changes in 0.7.9, before release.                                                                                                                                                                                                                                                                |
| H5      | Verify recomputes each commitment from (salt, value) on every unredacted row; every redacted row must be named by a later chained `account.erased` row in the same tenant, else it is counted in `unexplained_redactions`. In tenants the user does not own, the actor becomes a stable per-(user, tenant) pseudonym. Redaction happens at purge (day 7); confirm chains and emails an `erasure_pending` notice to that tenant's owners, who can place a hold.                                                  |
| M11     | Detail never carries a user identifier (writers use member handles); `agent_did`, `dedupe_key` and `delegation` are covered by the same commitment rule where they name the user; the purge list includes `agent_identity_events.actor` and `grant_requests.requested_by/decided_by`. Rows already exported stay in plaintext at the receiver; the chained `account.erased` row is the notice.                                                                                                                  |
| M12     | Per-side deleted markers on messages; the row is purged only when both sides deleted it or the other side no longer exists; a stub keeps `(sender_did, idempotency_key)` so a purged key cannot be replayed. Admins name the mailbox; not-yours is 404.                                                                                                                                                                                                                                                         |
| M13     | An agent's own delete is an archive: still visible to tenant admins until purge, with a 7-day floor. A held message deleted by its sender counts as withdrawn and stays visible to the approver.                                                                                                                                                                                                                                                                                                                |
| M14     | `/me/delete/confirm` and `/me/export` need a fresh step-up (a password, passkey or upstream sign-in within 5 minutes; an invite sign-up is none); confirm emails the user.                                                                                                                                                                                                                                                                                                                                      |
| M15     | Last-owner check and the pending mark happen in one transaction with member rows locked, and again at purge; a pending owner does not count. Pending state is enforced in `owner()` like `lifecycle_block`, so only cancel is reachable, and user JWTs are refused. Confirm revokes sessions, PATs, invites the user created, OAuth and MCP refresh tokens and connections. An empty tenant has no other members, no active agents, no active subscribers and no sink behind. The user id stays as a tombstone. |
| M16     | Remove purges `mcp_connections` and refresh tokens, re-enrol codes, pending custody transfers, grant requests naming the DID in any tenant, subscriptions to it and `agentid_service:<did>` tuples, queued delivery jobs, and its mailbox (by the §12.3 rule). Tuples are deleted by SQL on object and subject, expired ones included. `removed` is terminal: one compare-and-set from `revoked`; reinstate, re-enrol and custody transfer refuse it; tenant deletion keeps tombstones.                         |
| L10–L13 | Export carries no session ids, token hashes or confirm tokens, needs a session (never a PAT), is `Cache-Control: no-store`, and appends `account.export`. For tenants the user left, only time and action of their rows. Removing an agent needs Owner. Tenant purge honours the sink-cursor grace.                                                                                                                                                                                                             |

### 12.6 Build notes

| Topic             | As built                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| ----------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Commitments       | Salt and digest columns for `actor`, `subject` and `delegation` (auth V22, unreleased). The chain hashes `actor_c`, `subject_c`, `delegation_c`. A field without its salt is accepted only on a `redacted` row. `agent_did` names agents only and stays plain.                                                                                                                                                                                                                                                                                                |
| Erasure           | One transaction per tenant: rows whose actor, subject or delegation name the user (`usr_…`, `user:usr_…[/…                                                                                                                                                                                                                                                                                                                                                                                                                                                    |
| Holds             | `PUT`/`DELETE /audit/erasure-holds/{user_id}` (owner). A held tenant gets a chained `account.erasure_held` row instead. `erasure_pending` and `erasure_held` use kind `audit` so every member sees them.                                                                                                                                                                                                                                                                                                                                                      |
| Step-up           | The calling session was created within 5 minutes with method `password` or `passkey` (from `session_meta`). There is no separate re-authentication ceremony: the console sends the user through sign-in again.                                                                                                                                                                                                                                                                                                                                                |
| Pending account   | `auth.account_state`. `owner()` refuses every route but `Access::Restore` (`/me/delete/cancel`) while a row exists; `human_principal` returns none, which refuses user JWTs and sessions on mail and A2A.                                                                                                                                                                                                                                                                                                                                                     |
| Last-owner check  | One transaction: Postgres takes the `tenant_members:<tenant>` advisory lock (the one role changes take) per owned tenant in tenant order; SQLite takes `BEGIN IMMEDIATE`. Pending or deleted owners do not count; the founder counts unless a member row demotes them. Run again when the purge claims the account.                                                                                                                                                                                                                                           |
| Purge             | Hourly with the tenant purge. Deletes passkeys, ceremonies, sessions and their metadata, upstream links, recovery tokens, personal tokens, memberships, invites the user created, preferences, export stamps, OAuth tokens, sessions and consents, holds on the user; scrubs email, name and password; `agent_identity_events.actor` and `grant_requests.requested_by/decided_by` become `erased`. The personal tenant is marked deleted when the user was its only owner.                                                                                    |
| Agent removal     | `remove_instance` is one transaction: compare-and-set `revoked` → `removed`, then the purge list. `update_instance` refuses removed rows, so reinstate and revoke answer `404`; re-enrol and custody transfer already need `active`. Mail data goes through `AuthCtx::data_hooks`, which assay-mail registers in `MailCtx::with_auth`.                                                                                                                                                                                                                        |
| Messages          | Per-side `*_deleted_at` and `*_deleted_by` (`agent` or `admin`) and `purged_at` on `mail.messages` (mail V4). Agent views hide a deleted side; the owner's view still shows the agent's own deletes until the purge. Purge needs both sides deleted, past the grace (admin) or `max(grace, 7 days)` (agent); a removed agent's side counts as an admin delete. The stub keeps the row and its delivery so a replayed idempotency key returns the stub, not a new message. Blobs left unreferenced go when they expire, as before.                             |
| Held messages     | Mail has no held-for-approval messages, so the withdrawn rule in M13 has nothing to act on yet.                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| Export            | Audit rows come from `tenants_mentioning` plus the existing search, up to 1000 per tenant. Agent profiles leave out service endpoints and private persona.                                                                                                                                                                                                                                                                                                                                                                                                    |
| Photo and renames | Added from the console baseline audit. `auth.user_photos` holds one raster photo per user (the agent icon check and cap); it is `photo` (a `data:` URL) in `whoami`, `/members`, the directory and the export, and the purge deletes it. `PATCH /agent-instances/{id}/name` renames an agent and drops its card signature. Agent renames (`agent.renamed`), group renames (`authz.group.rename`), profile renames (`account.renamed`) and photo changes are chained tenant audit rows.                                                                        |
| Admin-key audit   | `assay_auth::admin_audit::record` on every write in `admin.rs` and `oidc_provider/admin.rs`. Tenants come from the tuple's DIDs (and group prefixes, user subjects) or the user id; a change no tenant owns goes to `_admin`, which no console member can read and which verifies like any chain. Kind `admin` (or `grant`, `client`) so tenant members see the rows; `account` rows are visible only to their actor. Secrets (client secret hashes, upstream client secrets, passwords) are never in before or after; emails appear only as `email_changed`. |

## 13. Who an agent acts for (service tokens)

A service-audience token (`resource` given) carries two more claims. Engine-audience tokens are
unchanged.

| Claim          | Meaning                                                                                                                                                                                                                                                                                                                                              |
| -------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `act_for`      | The agent's `enrolled_by`, set only when all three hold: that user added the key that signed the token exchange (`agent_keys.added_by` equals `enrolled_by`); the user owns the agent's tenant; the account is not pending deletion, purging or deleted. The bare user id (`usr_…`), equal to the `sub` the engine's OIDC provider issues that user. |
| `tenant_owner` | An owner of the agent's tenant (`tenancy::owners`): the enroller when the enroller is an owner, otherwise the lexicographically first owner. Whenever `act_for` is set it equals `tenant_owner` and `enrolled_by`. With several owners the value can differ between agents, so a service must not key a tenant on it.                                |

For the NeutronID pages: `act_for` is the live owner who enrolled the agent, and only for a key that
owner added. A key someone else adds next to the enroller's keys mints without `act_for`.

**Rule.** Any operation that revokes all of an agent's keys sets `enrolled_by` to its caller, under
the caller's `auth_epoch` guard, in the same transaction: rotate-key, a revoking re-enrol code (its
issuer; the code is stored at the issuer's epoch, and an account holding an unused code cannot be
claimed) and a custody transfer (the approving owner). A co-owner's revoke-all is a visible
takeover: `act_for` names the person now accountable, the co-owner, and never the original owner. An
admin's revoke-all makes the admin the enroller, so the agent acts for no one. The danger-zone
`rotate-keys` is the one revoke-all that leaves `enrolled_by` alone: it adds no key, so no key is
left to act for anyone, and the next key the agent gets comes through a path above that records who
added it.

Every store write that adds, replaces or activates an agent key, or sets `added_by` or
`enrolled_by`, on SQLite and Postgres. Tests run on both backends unless named for one; mutant ids
are positions in `agentid-0.7.8-mutants/run.py` and lines of its `results.txt`.

| Path                                                                                                                                               | `added_by` set                                                                                                                  | `enrolled_by` effect                                                                                                | Test                                                                                                                                                                                                  | Mutant                           |
| -------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------- |
| Stamp, `POST /agent-blueprints/{id}/instances` (`create_instance_at_epoch`, `insert_instance`, `insert_initial_key`; the admin API key is refused) | the stamping user                                                                                                               | set to the stamping user; the insert lands only at the caller's `auth_epoch`                                        | `every_key_add_path_records_who_added_the_key`, `epoch_bound_writes`                                                                                                                                  | 78, 79, 106                      |
| Store `create_instance` without an epoch (embedders, tests)                                                                                        | the instance's `enrolled_by`                                                                                                    | as given                                                                                                            | `enroller_round_trips`                                                                                                                                                                                | 79                               |
| OAuth / MCP stamp of a new engine-custodied agent (consent and device approval)                                                                    | the approving user                                                                                                              | set to the approving user                                                                                           | `every_oauth_stamp_or_binding_records_the_approving_user`                                                                                                                                             | 106, 98                          |
| OAuth / MCP bind of an existing engine-custodied agent (`set_enrolled_by`)                                                                         | none, no key                                                                                                                    | set to the approving user, tenant-scoped; lands only at the approving user's `auth_epoch`                           | `every_oauth_stamp_or_binding_records_the_approving_user`, `enroller_round_trips`                                                                                                                     | 107, 104, 105, 131, 132          |
| Custody transfer to the engine (`transfer_to_engine_custody`)                                                                                      | none; every key is revoked                                                                                                      | set to the approving owner; lands only at the `auth_epoch` the owner approved at, carried in the authorization code | `custody_transfer_holds`, `a_completed_transfer_makes_the_approving_owner_accountable`, `a_transfer_dies_if_the_approving_account_changes_hands_before_redemption`                                    | 102, 103, 127 to 130             |
| Key replacement, `POST /agent-instances/{id}/rotate-key` (`update_instance`, `replace_all_keys`; owner or admin session)                           | the signed-in user; every older key is revoked; lands only at the caller's `auth_epoch`, else 409                               | set to the signed-in user in the same statement; audited as `key.replaced_by_owner` with actor `user:<id>`          | `whoever_replaces_every_key_with_rotate_key_answers_for_the_agent`, `every_key_add_path_records_who_added_the_key`, `enroller_round_trips`, `epoch_bound_writes`                                      | 76, 77, 82, 83, 84, 85, 125, 126 |
| Re-enrolment with a revoking code (`keep_existing_keys: false`; `apply_key_change`, `insert_key`)                                                  | the code's `issued_by`                                                                                                          | set to `issued_by` when recorded; audited as `key.reenrolled` with actor `user:<issuer>`                            | `no_key_another_member_adds_acts_for_the_owner`, `a_re_enrolled_key_acts_for_the_codes_issuer`, `enroller_round_trips`                                                                                | 72, 73, 80, 81, 87, 92, 93, 124  |
| Re-enrolment with a keep-existing code                                                                                                             | the code's `issued_by`                                                                                                          | cleared unless the issuer is the enroller                                                                           | `no_key_another_member_adds_acts_for_the_owner`, `every_key_add_path_records_who_added_the_key`, `enroller_round_trips`                                                                               | 86, 88, 89, 90, 91               |
| Danger-zone `rotate-keys` (owner, two-step confirm), revokes every active key of every key-held agent                                              | none, no key                                                                                                                    | unchanged; no key is left, and the next key records its adder                                                       | `a_confirm_token_is_bound_to_its_action_tenant_and_one_use`                                                                                                                                           | none; it writes neither column   |
| Self-rotation, `POST /agent-key-rotation`, signed by the old key                                                                                   | the old key's `added_by`                                                                                                        | unchanged                                                                                                           | `a_key_the_agent_rotates_itself_keeps_its_act_for`, `every_key_add_path_records_who_added_the_key`                                                                                                    | 74, 75                           |
| Re-enrol code issue (`create_reenrol_code_at_epoch`), which fixes the `added_by` of the key it admits                                              | `issued_by` is the issuer; the insert lands only while the issuer holds admin or owner in the tenant and is at its `auth_epoch` | none                                                                                                                | `a_code_needs_an_issuer_who_holds_admin`, `a_code_dies_with_its_issuers_place_in_the_tenant`, `epoch_bound_writes`, `a_founder_removal_in_flight_holds_up_a_code` (PG; SQLite serialises every write) | 95, 96, 97, 111, 112, 134        |
| V17 migration of the instance's first key, then the one-time upgrade backfill (`backfill_in`)                                                      | NULL, then the founder while still NULL                                                                                         | NULL, then the founder while still NULL                                                                             | `console_tenant` `backfill`, `console_store_covers_every_query_pg`                                                                                                                                    | 59 to 63, 99, 100                |
| Account claim (`store/claim.rs`), a read                                                                                                           | refuses while a key in another tenant names the account                                                                         | refuses while an agent in another tenant names it                                                                   | `claim_refuses_what_it_enrolled_elsewhere`                                                                                                                                                            | 108, 109, 110                    |

Status changes and key revocations touch neither column, and no path re-activates a revoked key.

- Both claims are left out, never guessed, so a service that requires them fails closed: `act_for`
  when the agent has no `enrolled_by`, the signing key has no `added_by` or another one, the
  enroller is not an owner of the tenant, or that account is pending deletion, purging or deleted;
  `tenant_owner` when the chosen owner's account is; both while the tenant is pending deletion,
  purging or deleted.
- A service that serves only an owner's own agents requires `act_for` and requires it equal to
  `tenant_owner`. A key an admin or a co-owner adds next to the enroller's keys carries no
  `act_for`. A keep-existing code from anyone but the enroller clears `enrolled_by`, so the
  enroller's own keys stop acting for anyone; a revoke-all by the enroller restores it. A revoke-all
  (rotate-key or a revoking code) makes its caller the enroller: from a co-owner, the new key acts
  for the co-owner, an owner who now answers for every key the agent holds; from an admin, including
  a key swapped in while the enroller was demoted, it acts for no one. Revoked agents, revoked keys,
  removed `consumer` grants and revoked subscriptions get no service token at all; a key the agent
  rotates itself keeps its adder.
- An engine-custodied agent gets no service-audience token. The key exchange is the only
  service-audience mint and refuses engine custody before it looks at keys (`exchange_with_key` in
  `agent_identity.rs`, "engine-custodied agent: obtain tokens through OAuth"); OAuth issues tokens
  only for the MCP resource. Pinned by `an_engine_custodied_agent_gets_no_service_token` (mutant
  101).
- An account pending deletion approves no OAuth consent or device request, as it manages no agent
  identity over REST (`an_account_pending_deletion_approves_nothing`, mutant 98). A re-enrolment is
  audited with source `rest` (mutant 94) and actor `user:<issuer>` (mutant 124); a code issued
  before issuers were recorded is audited as `reenrol-code`. An identity event that fails to store
  counts toward the tenant chain's `dropped_appends`
  (`an_identity_event_that_fails_to_store_is_counted_as_dropped`, mutant 133), including a drop
  before the tenant's first append, which creates the genesis head
  (`a_drop_before_any_append_is_counted` and `console_store`, mutants 135-137).
- Storage: `agent_keys.added_by`, `agent_instances.enrolled_by` and `agent_reenrol_codes.issued_by`
  (auth V23), nullable, no foreign key, so a purged account's tombstone id stays. Both block an
  account claim when they name the account in another tenant. A user's unused codes are voided when
  the user is removed from the tenant, takes a role other than owner (a transfer included), or
  confirms account deletion.
- Agents stamped before V23 have no `enrolled_by` and keys no `added_by`. Once, at the first boot
  after the V23 DDL, the engine attributes an instance with no `enrolled_by`, and each of its keys
  with no `added_by`, to its tenant's founder `U` (the tenant id) when all of these hold for the
  tenant:
  - no `tenant_members` row other than `U`'s own with role `owner` or `none`;
  - no `tenant_invites` row in any state (accepting one sets `used_by`; confirming an account
    deletion revokes its creator's open ones, and only the creator's purge deletes them; the first
    invite into the tenant is `U`'s own and `U` is live, so any past join shows here);
  - no `tenant_audit` row with kind `member` or an action `danger.*` (transfers, leaves);
  - `U` exists and is not pending deletion, purging or deleted.

  This is sound although released account claims wrote no audit row: a claim is refused while the
  tenant has agent instances, so each instance was created by whoever held `U` at the time, and
  without the conditions above nobody else could stamp, bind or add a key to one. The keys are set
  in the same transaction as the instance, under the same marker, and only when the instance's
  update hit. Each attribution chains one row through the tenant's locked append: kind `agent`,
  action `agent.enrolled_by_backfilled`, actor and source `system`, the agent's DID as subject,
  detail `{instance_id, enrolled_by_backfilled_at_upgrade: true}`.
- The run and its marker, an `engine.migrations` row `auth.enrolled_by_backfill`, commit in one
  transaction (`BEGIN IMMEDIATE` on SQLite). The marker stops later boots, so an instance whose
  `enrolled_by` is NULL after the upgrade is never attributed. Each row is set only while still NULL
  and audited only when that update hit, so Postgres replicas booting together attribute and audit
  each agent once.
- Every other pre-V23 instance and key keeps NULL: removed members and purged accounts leave no
  trace of who enrolled it. Recovery is re-enrolment: a signed-in owner issues a re-enrol code with
  `keep_existing_keys: false`; redeeming it revokes every old key and makes the issuer both the new
  key's adder and the enroller.
- The claims are computed when the token is minted. A live token keeps them until `exp`, at most 900
  s and never past the `consumer` grant's expiry; a transfer, demotion or account deletion shows on
  the next mint.
