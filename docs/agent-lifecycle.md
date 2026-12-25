# Agent runtimes, profiles and key rotation

> **Historical API.** The standalone engine 0.11 no longer provides these application routes. Check
> the [auth schema](engine-store-migration.md#auth-compatibility) before upgrading.

A NeutronID agent keeps one DID for its whole life: `did:web:neutronid.ai:<tenant>:<slug>`. Changing
the software it runs in, the models it calls, its description, or the machine it lives on never
mints a new identity. Grants, the mail inbox and history are keyed by the DID, so they stay attached
through every change described here.

All paths are under `/api/v1/engine/auth`.

## Model

| Concept           | Meaning                                                                                                                                                                                                             | Stored in                                         |
| ----------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------- |
| DID               | The agent. Never changes.                                                                                                                                                                                           | `auth.agent_instances` (unchanged)                |
| Runtime           | The software that holds the agent's private key and acts as it (for example `claude-code`, `codex`, `aider`). Also returned as `harness` for older clients.                                                         | `auth.agent_profiles`, default from the blueprint |
| Transport         | How peers reach the agent (`mcp`, `a2a`, `webhook`, ...).                                                                                                                                                           | `auth.agent_profiles`, default from the blueprint |
| Description       | Public one-paragraph description for the A2A card, at most 500 characters.                                                                                                                                          | `auth.agent_profiles`                             |
| Kind              | `agent` (default) or `service`. Set by the owner only. Consoles use it to list services apart from agents.                                                                                                          | `auth.agent_profiles`                             |
| Model backends    | Descriptive list of the model providers the runtime calls: `{provider, model?, label?, primary?}`. No keys and no authorization meaning. At most 16 entries and at most one `primary`.                              | `auth.agent_profiles`                             |
| Service endpoints | Private addresses of a service: `{name, url, protocol?}`, at most 8. Set by the owner only. Never in the card or DID document; returned only to the owner, the agent itself and callers the owner entitled (below). | `auth.agent_profiles`                             |
| Keys              | Ed25519 verification keys of the DID. Normally exactly one, held by the runtime. More than one only while a move overlaps, or when the agent genuinely runs live in two runtimes (at most 4).                       | `auth.agent_keys`                                 |

There is no key per model backend: backends never hold the agent's key, the runtime does.

Every change is written to `auth.agent_identity_events` (append-only) and logged under the
`assay_auth::audit` tracing target.

### Field rules

- `runtime`, `transport`, `provider`, `label`: 1-64 characters from `A-Z a-z 0-9 . _ - / + :` and
  space, starting with a letter or digit.
- `model`: 1-128 characters from the same set plus `@`.
- None of these may look like a URL (`://`, `www.`), start with a known credential prefix (`sk-`,
  `ghp_`, `AKIA`, `eyJ`, ...) or contain a run of 24 or more letters and digits mixed: they are
  published in the card.
- `description`: at most 500 characters, no control characters, and no word that is a URL or
  credential-shaped (it is public); an empty string clears it.
- `service_endpoints[].url`: `http` or `https` with a host, at most 512 characters, and no user
  info, query or fragment (where credentials hide).
- Unknown fields are refused with `422`, so a backend or endpoint entry cannot carry a credential by
  accident.

## Reading an agent

`GET /whoami` accepts an agent's machine token as well as a session cookie:

```json
{
  "kind": "agent",
  "principal": "agent",
  "kind": "agent",
  "did": "did:web:neutronid.ai:usr_x:k3m9...",
  "tenant_id": "usr_x",
  "instance_id": "inst_...",
  "display_name": "Eda",
  "status": "active",
  "harness": "claude-code",
  "runtime": "claude-code",
  "transport": "mcp",
  "model_backends": [{ "provider": "anthropic", "model": "claude", "primary": true }],
  "key_id": "key-1"
}
```

`key_id` is the key the presented token was minted with. `GET /agent-self` returns the full record
(the same shape as the owner's `GET /agent-instances/{id}`), including `keys`.

## Agent self-service (machine token)

The agent authenticates with the bearer token from `POST /agent-token`. The target is always the
token's own DID; there is no path or body field naming another agent.

```http
PATCH /agent-self
Authorization: Bearer <machine token>

{ "runtime": "codex", "transport": "mcp", "description": "Research assistant",
  "model_backends": [{ "provider": "xai", "model": "grok", "primary": true }] }
```

Each field is optional; an omitted field is left as it is, and a list replaces the whole list.
`kind` and `service_endpoints` are refused with `403`: only the owner sets them, so a stolen machine
token cannot repoint a service. Fields are written column by column, so concurrent updates of
different fields do not undo each other, and an update that changes nothing writes no event. Returns
the updated record.

## Token exchange

`POST /agent-token` is unchanged for single-key agents. An agent with more than one active key may
pass `key_id` to name the signing key; without it each active key is tried. The minted token carries
an `agent_key` claim naming the key.

## Moving to another runtime or machine

The move keeps the DID. The new runtime registers its own key, and the old key is revoked in the
same transaction. Pick one of two flows.

### A. Signed rotation (the old runtime is still reachable)

No bearer token is needed: possession of both keys is the authentication. A stolen 15-minute token
therefore cannot swap the key.

```
statement = "agentid-key-rotation/v1\n" + did + "\n" + old_key_id + "\n" + new_public_key + "\n" + exp
```

`exp` is a Unix time at most 300 s ahead. The old key signs the statement (`signature`) and the new
key signs the same statement (`new_key_signature`), both Ed25519, base64url without padding.

```http
POST /agent-key-rotation

{ "did": "...", "statement": "...", "signature": "...", "new_key_signature": "...",
  "runtime": "codex" }
```

`runtime` is optional and updates the agent's runtime in the same step. Only `old_key_id` is
revoked, so a second live runtime's key is untouched. A revoked key cannot rotate. Returns the
updated record; the new key's id is in `keys`.

### B. Owner re-enrol code (the old runtime is gone)

1. The owner, signed in, issues a code:

   ```http
   POST /agent-instances/{id}/reenrol-code

   { "ttl_secs": 900, "keep_existing_keys": false, "runtime": "codex" }
   ```

   Returns `{ "code": "...", "expires_at": ... }` once. The code is stored only as a SHA-256 hash,
   is single use, expires after `ttl_secs` (60 to 86400, default 900), and issuing a new code voids
   any earlier unused one. Any later owner key replacement (`rotate-key`), key revocation or status
   change voids it too, in the same transaction, and `DELETE /agent-instances/{id}/reenrol-code`
   withdraws it. With `keep_existing_keys: true` the existing keys stay active, for an agent that
   will run live in two runtimes.

2. The new machine proves it holds its new key and redeems the code:

   ```
   statement = "agentid-reenrol/v1\n" + did + "\n" + public_key + "\n" + exp
   ```

   ```http
   POST /agent-reenrol

   { "did": "...", "code": "...", "public_key": "...", "statement": "...", "signature": "..." }
   ```

   The code must belong to that DID. Unless the code says otherwise, every previously active key is
   revoked.

Both flows require the agent to be `active` and refuse engine-custodied agents (agents created
through OAuth consent have no client key).

## Owner endpoints (session)

| Method and path                                     | Effect                                                                                                               |
| --------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------- |
| `PATCH /agent-instances/{id}`                       | Same body as `PATCH /agent-self`, plus `kind` and `service_endpoints`, for any of the owner's agents.                |
| `POST /agent-instances/{id}/reenrol-code`           | Issue a re-enrol code (above).                                                                                       |
| `DELETE /agent-instances/{id}/reenrol-code`         | Void unused re-enrol codes; returns `{ "voided": n }`.                                                               |
| `POST /service-subscriptions/{id}/approval`         | `{ "approved": true or false }` on a subscription to one of the owner's services.                                    |
| `POST /agent-instances/{id}/keys/{key_id}/revoke`   | Revoke one key.                                                                                                      |
| `POST /agent-instances/{id}/rotate-key`             | Existing: set a new key directly; all other keys are revoked.                                                        |
| `GET /agent-instances/{id}/events`                  | The audit trail, newest first. `limit` (1-200), `before=<event id>` for the next page, `event=<name>` to filter.     |
| `GET /agent-instances`, `GET /agent-instances/{id}` | Now include `harness`, `runtime`, `transport`, `description`, `kind`, `model_backends`, `service_endpoints`, `keys`. |

Another tenant's agent answers `404`, the same as a missing one.

## Private service endpoints

```http
GET /services/{tenant}/{slug}/endpoints
Authorization: Bearer <machine token>   (or the session cookie)
```

Answers only for an agent whose owner set `kind: service`; any other agent is `404`. Returns
`{ "service_did": "...", "endpoints": [...] }` when the caller's tenant owns the service, or holds
an active subscription to it (`POST /services/{tenant}/{slug}/install`) that the service owner
approved with `POST /service-subscriptions/{id}/approval`; otherwise `403`. Installing alone grants
nothing. The owner finds subscription ids with `GET /services/{tenant}/{slug}/entitlements`. Agent
callers must present an engine-issued machine token. The admin key is refused.

## Revocation timing

Machine tokens live 900 s. Each one names its key in `agent_key`, and every engine route that
accepts an agent token (`extract_caller`, `require_admin_or_jwt`, `whoami`, `agent-self`, and the
vault's Bitwarden-compatible API) checks on each request that the instance is `active` and the named
key is still active. A rotated or revoked key's tokens fail with `401`, and every token of a revoked
agent with `403`, on the next request.

What remains:

- A party that verifies engine tokens offline against the published JWKS cannot see a revocation and
  accepts the token until it expires, at most 900 s. Such parties should call `GET /whoami` with the
  token when they need a live answer.
- A token without `agent_key` (minted before this release) is refused once any of the agent's keys
  is revoked at or after the second it was issued. Within that same second it is still accepted.
- OAuth tokens for MCP (engine-custodied agents) are checked per request by their own resource
  check, which already requires an `active` instance.

## Published documents

- The DID document lists every active key as an `Ed25519VerificationKey2020` method `#<key_id>` and
  its service entry carries `agentRuntime`.
- The A2A card's `description` is the profile description, else the runtime, else the display name.
  Blueprint text is published only if it passes the field rules above, so old free-text harness
  values stay private. `capabilities.transport` is the transport, and `extensions` carries `kind`,
  `runtime` and `model_backends`. Service endpoints never appear.
- The engine cannot sign for the agent. After a change the stored card signature no longer matches
  and is dropped; the agent signs the new card through `POST /agent-card-signature`.
