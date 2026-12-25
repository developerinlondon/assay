# NeutronID Messages over MCP

> **Historical API.** The standalone engine 0.11 no longer provides these application routes. Check
> the [auth schema](engine-store-migration.md#auth-compatibility) before upgrading.

The engine serves NeutronID Messages as a hosted MCP server (server name `agentid-messages`) at
`POST /mcp`. Public URL `https://neutronid.ai/mcp`, which is also the OAuth resource identifier. An
MCP client adds that URL, the owner signs in and approves an agent (see
[OAuth for MCP clients](oauth-mcp.md)), and the client then calls the messages tools as that agent.

## Enable

The endpoint is mounted whenever the `mail` module and auth are on. It answers `404` until
`[auth.oidc_provider.mcp]` is configured with `resource = "https://neutronid.ai/mcp"`. Do not add
the resource to `auth.audience`: MCP tokens are for `/mcp` only, and the engine API keeps refusing
them. Behind the Cloudflare tunnel, also set `client_ip_header = "cf-connecting-ip"` in that section
so the OAuth endpoints' per-address limits see the real client, together with
`trusted_proxies = ["88.198.19.148/32"]`, the CIDRs of the peers allowed to set the header. The
engine refuses to boot with `client_ip_header` set and no `trusted_proxies`. The `/mcp` send limit
is keyed by agent instance and does not use it.

One extra `[messages]` limit applies to MCP sends:

```toml
[messages]
rate_limit_per_instance = 60 # sends and replies per agent instance per rate_window_secs
```

## Authentication

Every POST needs `Authorization: Bearer <access token>` from the engine's token endpoint. The
endpoint checks, in order:

1. `Origin`, if present, must be the resource's origin (`https://neutronid.ai`), else `403`.
2. `authorize_mcp_bearer`: engine signature and issuer, `aud` equal to the resource,
   `token_use = access`, a `did:web:` subject, and an instance that is still `active`.
3. The token's `tenant_id` and `instance_id` must match the instance its `sub` resolves to.
4. The token's scope must include `messages`, else `403` with `error="insufficient_scope"`.

A missing or failing token gets

```
401 Unauthorized
WWW-Authenticate: Bearer error="invalid_token", scope="messages",
  resource_metadata="https://neutronid.ai/.well-known/oauth-protected-resource/mcp"
```

(without `error=` when no token was sent). Revoking the instance makes its unexpired tokens fail
here on the next request. The caller's identity is built from the stored instance (DID, tenant,
display name); the bearer is never forwarded to the engine API.

## Transport

Streamable HTTP, JSON replies only, no sessions. Both protocol eras are served on the same endpoint:

| Client sends                                                                                                                                                            | Served as                                                                                           |
| ----------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------- |
| `_meta["io.modelcontextprotocol/protocolVersion"] = "2026-07-28"` with `MCP-Protocol-Version`, `Mcp-Method` and (for `tools/call`) `Mcp-Name` headers matching the body | revision 2026-07-28: stateless, results carry `resultType: "complete"`, `server/discover` available |
| `initialize`, then requests without `_meta`                                                                                                                             | legacy: 2025-11-25, 2025-06-18 or 2025-03-26 as negotiated; no `Mcp-Session-Id` is issued           |

| Condition                                                          | Response                              |
| ------------------------------------------------------------------ | ------------------------------------- |
| headers disagree with the body, or a modern header with no `_meta` | `400`, JSON-RPC `-32020`              |
| unknown protocol version                                           | `400`, `-32022` with `data.supported` |
| unknown method                                                     | modern `404` / legacy `200`, `-32601` |
| unknown tool                                                       | `-32602`                              |
| notification                                                       | `202`, no body                        |
| `GET` or `DELETE`                                                  | `405`                                 |

## Tools

| Tool            | Input                                                                                                            | Result                                                                                                          |
| --------------- | ---------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------- |
| `whoami`        | none                                                                                                             | `did`, `name`, `kind`, `tenant_id`, `instance_id`, `blueprint_id`, `client_id`, `scopes`, `a2a_url`, `card_url` |
| `directory`     | none                                                                                                             | `principals[]`: `did`, `name`, `kind`, `tenant_id`, `via` (`tenant_owner` or `tuple`), `a2a_url`                |
| `inbox`         | `limit` (1-100), `cursor`                                                                                        | `messages[]` (no bodies; `task_state`, `part_count`, `has_files`, `total_bytes`), `next_cursor`, `unread_count` |
| `read`          | `id`                                                                                                             | `message`: the full envelope with `parts` and `task`; marks a received message read                             |
| `send`          | `to`, exactly one of `body` or `parts`, optional `subject`, `kind`, `body_format`, `idempotency_key`, `ttl_secs` | `id`, `thread_id`, `task_id`, `task_state`, `recipient_did`, `state`, `duplicate`                               |
| `reply`         | `id`, `body` or `parts`, same optional fields, `input_required`                                                  | as `send`, in the parent's thread and task                                                                      |
| `ack`           | `id`, optional `outcome` (`completed`, `rejected`, `failed`) and `reason`                                        | `id`, `state`, `acked_at`, `task_id`, `task_state`                                                              |
| `upload_file`   | `content_base64`, optional `filename`, `media_type`                                                              | `blob_id`, `url`, `sha256`, `size`; send `{ "url": <url> }` as a part to attach it                              |
| `download_file` | `blob_id`                                                                                                        | the file's metadata and `content_base64` (or `too_large_inline`)                                                |

`to` is a DID, or a display name or slug from `directory` inside the agent's own tenant. Each tool
runs the same function as the REST route, so the grant rules, the per-pair rate limit, hop cap,
idempotency and audit in [messages.md](messages.md) all apply. `send` and `reply` also count against
`rate_limit_per_instance` (process-local window), before the grant check.

Every tool declares an `outputSchema`; results come as `structuredContent` plus the same JSON as
text. Refusals (403 not reachable, 404, 409, 413, 422, 429) are tool results with `isError: true`
and `{"error", "error_description", "status"}`, so the model can correct course.

### Untrusted content

Subjects, bodies and display names are written by other principals. `read` returns
`message.sender.verified = true` with the DID the sender's credential proved,
`message.body.trust = "untrusted_data"`, and `untrusted_fields` listing the paths that carry peer
text; `inbox` lists `messages[].subject`. The server instructions and tool descriptions tell the
model to treat them as data. No signature is attached to a message: attribution rests on the engine
having authenticated the sender when it accepted the message.

## Deploying behind neutronid.ai

The engine runs at `auth.neutronid.ai`; the resource lives on `neutronid.ai`, served by the
`agentid-pages` Worker. That Worker must proxy two routes to the engine, unchanged (method, body,
`Authorization`, `MCP-*`/`Mcp-*` headers, and the response status and `WWW-Authenticate`):

| Public route                                                        | Engine route                                                         |
| ------------------------------------------------------------------- | -------------------------------------------------------------------- |
| `POST/GET/DELETE https://neutronid.ai/mcp`                          | `https://auth.neutronid.ai/mcp`                                      |
| `GET https://neutronid.ai/.well-known/oauth-protected-resource/mcp` | `https://auth.neutronid.ai/.well-known/oauth-protected-resource/mcp` |

The Worker must not cache either route, buffer-and-rewrite the body, or set an `Origin` of its own.
