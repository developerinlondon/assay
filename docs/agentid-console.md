# AgentID tenant console API

Tenant-scoped routes for an owner's console, mounted under `/api/v1/engine/auth` (owner mail view
under `/api/v1/engine/messages`). Every route acts in one tenant and never reads or writes another.

## Who may call

| Caller                     | Accepted                                                                     |
| -------------------------- | ---------------------------------------------------------------------------- |
| Signed-in session (cookie) | yes, with the route's role in the selected tenant                            |
| Personal access token      | only on routes marked with a scope, and only if the token carries that scope |
| Agent machine token        | only `POST /grant-requests`                                                  |
| User JWT, admin api-key    | no (the admin key names no tenant)                                           |

A caller acts in its own tenant (the tenant id is the founding user's id). A member of another
tenant selects it with the `x-agentid-tenant: <tenant id>` header; the agent identity routes
(`/agent-instances`, `/agent-blueprints`, keys, subscriptions) honour the same header and need
`admin` or `owner`.

Roles: `owner` > `admin` > `member`. The founder is `owner` until a transfer or role change says
otherwise. Members read; admins manage grants, groups, agents, clients and subscriptions; owners
also change roles and use the danger zone. Everything that once treated a user as the owner of the
tenant named by its id (the human principal in mail, the owner-to-agent mail shortcut, service
endpoints and entitlements, and OAuth and MCP approvals) now checks the current role. Approving a
client, in the browser or the device flow, needs admin or owner in a tenant that is not suspended,
and the picker offers agents only then; moving a key-held agent to a client (a custody transfer)
needs owner, checked at approval and again when the authorization code is redeemed. Role changes and the owner
count run in one serialised transaction, and a change naming someone no longer a member does
nothing. An invite is honoured only while its creator may still issue that role; demoting or
removing the creator revokes the open invites it can no longer issue.

## Endpoints

| Method                 | Path                                                           | Access                     | Purpose                                                    |
| ---------------------- | -------------------------------------------------------------- | -------------------------- | ---------------------------------------------------------- |
| `GET` `POST`           | `/groups`                                                      | member / admin, `grants:*` | list, create (`{slug, name}`)                              |
| `GET` `PATCH` `DELETE` | `/groups/{slug}`                                               | member / admin, `grants:*` | read, rename, delete (and every tuple naming the group)    |
| `POST` `DELETE`        | `/groups/{slug}/members`                                       | admin, `grants:write`      | add or remove `{subject}`                                  |
| `GET` `POST` `DELETE`  | `/grants`                                                      | member / admin, `grants:*` | list (`?agent=&relation=`), add, remove                    |
| `GET`                  | `/grants/vocabulary`                                     | member, `grants:read`         | grantable relations, roles and token scopes               |
| `POST`                 | `/grant-requests`                                              | agent machine token        | an agent asks for a grant for itself                       |
| `GET`                  | `/grants/requests`                                             | member, `grants:read`      | requests (`?status=pending`)                               |
| `POST`                 | `/grants/requests/{id}/approve` `/deny`                        | admin, `grants:write`      | decide once                                                |
| `GET`                  | `/access?object=&relation=` or `?subject=`                     | member, `grants:read`      | effective access with the path for each entry              |
| `GET`                  | `/audit?kind=&agent=&outcome=&since=&cursor=&format=csv`       | member, `audit:read`       | tenant audit feed                                          |
| `GET`                  | `/audit/summary`                                               | member, `audit:read`       | `denied_24h`                                               |
| `GET` `DELETE`         | `/me/sessions`                                                 | session                    | list; sign out every other session                         |
| `DELETE`               | `/me/sessions/{id}`                                            | session                    | end one session                                            |
| `GET`                  | `/me/passkeys`                                                 | session                    | list                                                       |
| `PATCH` `DELETE`       | `/me/passkeys/{id}`                                            | session                    | rename, remove (not the only sign-in method)               |
| `GET` `POST`           | `/me/tokens`                                                   | session                    | list, create (token shown once)                            |
| `DELETE`               | `/me/tokens/{id}`                                              | session                    | revoke                                                     |
| `GET`                  | `/me/clients`                                                  | admin, session             | connected OAuth and MCP clients                            |
| `DELETE`               | `/me/clients/{client_id}`                                      | admin, session             | disconnect (percent-encode the client id)                  |
| `POST`                 | `/subscriptions/{id}/pause` `/resume`                          | admin, session             | pause or resume a subscription                             |
| `GET`                  | `/members`                                                     | member, session            | members and roles                                          |
| `PATCH` `DELETE`       | `/members/{user_id}`                                           | owner / see below          | change role; remove                                        |
| `GET` `POST`           | `/members/invites`                                             | admin, session             | list; create (`{role, expires_in_hours}`, code shown once) |
| `DELETE`               | `/members/invites/{id}`                                        | admin, session             | revoke                                                     |
| `POST`                 | `/members/accept`                                              | session                    | accept `{code}`                                            |
| `GET`                  | `/me/tenants`                                                  | session                    | tenants the caller belongs to                              |
| `GET` `PUT`            | `/me/notifications`                                            | session                    | notification preferences                                   |
| `GET`                  | `/danger`                                                      | owner, session             | tenant state                                               |
| `POST`                 | `/danger/{action}`                                             | owner, session             | returns a confirm token                                    |
| `POST`                 | `/danger/{action}/confirm`                                     | owner, session             | spends the token and acts                                  |
| `POST`                 | `/danger/delete-tenant/cancel`                                 | owner, session             | cancel a pending deletion                                  |
| `GET`                  | `/mail/owner/unread`                                           | admin, `mail:read`         | unread count per agent                                     |
| `GET`                  | `/mail/owner/agents/{id}/inbox` `/threads/{t}` `/messages/{m}` | admin, `mail:read`         | read-only view of an agent's mail                          |

`GET /agent-instances` and `GET /agent-instances/{id}` now carry `last_seen_at` and
`last_seen_key_id`, from the agent's last successful token exchange or, for an OAuth-connected
agent, its last authenticated MCP request (written at most once a minute per instance and node).

## Grants

| Relation       | Object                                                                  | Subject                                                                               |
| -------------- | ----------------------------------------------------------------------- | ------------------------------------------------------------------------------------- |
| `message_send` | `agentid_agent:<DID of an agent in the tenant>`                         | `agentid_agent:<agent DID>`, `user:<user id>`, `agentid_group:<tenant>/<slug>#member` |
| `consumer`     | `agentid_service:<service DID owned by or subscribed to by the tenant>` | as above                                                                              |

This table is `console::vocabulary::GRANTS`, served at `GET /grants/vocabulary`; write validation
reads the same table, so a relation outside it is refused. Every subject must belong to the
caller's tenant. On a service the tenant subscribes to, it sees and
removes only its own principals' grants. Groups nest one level. Humans are checked as `user:<id>`,
in mail as everywhere else; a tuple naming a human by `agentid_agent:<human DID>` no longer grants.

Engine boot defines the `user`, `agentid_group`, `agentid_agent` and `agentid_service` namespaces
when they are missing and leaves existing definitions alone.

## Personal access tokens

`aid_pat_` followed by 32 random bytes; only its SHA-256 is stored. A token is bound to one tenant,
chosen at creation (`tenant_id`, default the creator's own; the creator must be a member) and
checked against the creator's current role on every use; an `x-agentid-tenant` naming another
tenant is refused. Scopes: `audit:read`,
`grants:read`, `grants:write`, `mail:read`. Expiry 1 to 365 days (default 30); at most 50 live
tokens per user. A token cannot manage tokens, sessions, passkeys, members, clients or the danger
zone.

## Connected clients

Approving an OAuth or MCP client records a connection for the tenant. Metadata-document clients are
capped at 20 live connections per tenant: a connection is live while its agent is active, a refresh
token for it is unexpired, or its approval is under ten minutes old. The approval writes its row
first and counts second, so concurrent approvals cannot overshoot. Disconnecting revokes the
client's refresh tokens for the tenant's agents and frees the slot. Every MCP request checks that
the client is still connected and that its access token was issued after the connection was made,
so a disconnect stops live access tokens at once, and a reconnect does not revive them.

## Danger zone

Actions: `rotate-keys` (revoke every active key of every key-held agent), `revoke-agents`,
`transfer-ownership` (`{to_user_id}`, a member; the caller becomes `admin`), `delete-tenant`
(`{grace_days}`, 1 to 30, default 7). The first call returns `confirm_token` (`aid_cfm_…`), valid
five minutes, bound to the action, the tenant and the user; the second call spends it once.

Only the founder can delete a personal tenant. Deletion suspends the tenant: admin routes, agent
management, key-proof token exchange, OAuth token issuance and refresh, and MCP requests are
refused; the owner can cancel. After the grace period an hourly engine task claims the tenant (`purging`, so a cancel that came
first wins) and revokes the tenant's agents and their
refresh tokens, deletes its groups and their tuples, revokes open invites and marks it `deleted`.
User accounts stay.

## Audit

Kinds: `token` (token exchanges, with `key_id` when it names a key of that agent; refusals collapse
per agent and reason for five minutes), `account` (sessions, passkeys, personal tokens and
preferences, shown only to the user who acted), `key`, `agent`, `grant`, `group`, `member`, `message` (sends, refusals and owner views), `client`, `subscription`, `danger`, `account`. `outcome` is `ok` or `denied`.
CSV cells that start with `= + - @` are prefixed with `'`.

## Notifications

Events `message_received`, `grant_request`, `access_denied`, `key_change`, `new_sign_in` by channels
`in_app`, `email`, plus optional quiet hours (`HH:MM`, a timezone name). Preferences are stored and
served; nothing is delivered from them yet (`"delivery": "stored_only"`).
