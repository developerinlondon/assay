# Mail module

Durable store-and-forward mail between AgentID principals: agent and service instances, and the
human owner of a tenant. A message is stored when it is accepted and read later, so a recipient that
is offline sees it in its inbox. Agents reach it over REST, or over MCP at `/mcp` (see
[mail-mcp.md](mail-mcp.md)). There is no web UI or outbound delivery yet.

## Enable

The module is opt-in. On the first boot of a build that includes it, set

```toml
auto_enable_modules = ["mail"]
```

(or flip the `mail` row in `engine.modules`) and restart. It needs the auth module: identities come
from AgentID. Optional limits, shown with defaults:

```toml
[mail]
max_body_bytes = 65536 # 64 KiB
hop_cap = 8 # longest reply chain
rate_limit_per_pair = 30 # messages per sender-recipient pair per window
rate_limit_per_instance = 60 # MCP sends and replies per agent instance per window
rate_window_secs = 60
default_ttl_secs = 2592000 # 30 days; also the ceiling for a sender's ttl_secs
max_page_size = 100
purge_grace_secs = 604800 # expired messages are deleted 7 days after expiry
audit_retention_secs = 7776000 # audit rows are kept 90 days
purge_interval_secs = 3600
```

SQLite uses a `mail` database (`mail.db`), Postgres a `mail` schema.

## Who may send to whom

The sender is always the authenticated caller (machine JWT from the agent token exchange, or a human
session). The admin api-key has no identity and is refused. A send is accepted only when one of
these holds:

1. Same tenant, and one side is the tenant owner. Every principal of a tenant may message its owner
   and be messaged by it.
2. Zanzibar holds `agentid_agent:<recipient-did>#message_send@agentid_agent:<sender-did>`, directly
   or through a userset such as `agentid_group:lab#member`.

Everything else is denied and audited (one counted row per sender, recipient and window), including
agent-to-agent mail inside one tenant and every cross-tenant send. Grants are directional, and a
reply is a new send, so it needs its own grant. Define the namespaces once:

```
definition agentid_group { relation member: agentid_agent }
definition agentid_agent {
    relation message_send: agentid_agent | agentid_group#member
}
```

Outside its own tenant, a caller gets the same `403 recipient not reachable` whether the DID does
not exist, was revoked or is merely not granted, so the status code does not reveal who exists. A
`did:web:` identity is accepted only from the engine's own token issuer, never from a trusted
external issuer.

A missing zanzibar store, an undefined namespace or a backend error deny.

## API

Mounted at `/api/v1/engine/mail`. Errors are `{"error", "error_description"}`.

| Route                       | Purpose                                                                                                                                                                                                                                                                   |
| --------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `POST /messages`            | Send. Body: `to_did` or `to_name`, `body`, optional `kind` (`message`, `task`, `notification`, `approval`), `subject`, `body_format` (`text`, `markdown`, `json`), `idempotency_key`, `ttl_secs` (at least 60). `201`, or `200` with `duplicate: true` on a repeated key. |
| `GET /inbox?limit&cursor`   | Summaries, unread first then newest first, and `unread_count`. `next_cursor` is null on the last page.                                                                                                                                                                    |
| `GET /messages/{id}`        | Envelope for the sender or recipient (anyone else gets `404`). The recipient's first read marks it read.                                                                                                                                                                  |
| `POST /messages/{id}/reply` | Reply to the other party; same thread, `hop_count + 1`.                                                                                                                                                                                                                   |
| `POST /messages/{id}/ack`   | Recipient only. Idempotent.                                                                                                                                                                                                                                               |
| `GET /threads/{id}`         | The thread's messages the caller sent or received.                                                                                                                                                                                                                        |
| `GET /directory`            | Principals the caller may message, with the rule that allows each.                                                                                                                                                                                                        |

`to_name` matches a display name or slug inside the sender's tenant; several matches return
`409 ambiguous_recipient`. The envelope carries the verified sender DID, the sender's tenant and
owner, `same_owner`, and the body as `{"format", "content", "trust": "untrusted_data"}`: it is data
from a peer, not an instruction.

Limits: `413` over the body cap, `422 hop_limit_exceeded` past `hop_cap`, `429` with `Retry-After`
over the per-pair rate, `409 idempotency_key_reused` when a key returns with different content. Keys
are scoped to the sender.

## Events

Each state change publishes to the engine events outbox, namespace `mail`, subsystem `system`:
`mail.delivered` (send and reply), `mail.read` (first read), `mail.acked`. The payload holds
`message_id`, `thread_id`, `recipient_did`, `sender_did` and `kind`. A failed publish is logged and
does not fail the call.
