# NeutronID tenant console API

> **Historical API.** The standalone engine 0.11 no longer provides these application routes. Check
> the [auth schema](engine-store-migration.md#auth-compatibility) before upgrading.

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
needs owner, checked at approval and again when the authorization code is redeemed. Role changes and
the owner count run in one serialised transaction, and a change naming someone no longer a member
does nothing. An invite is honoured only while its creator may still issue that role; demoting or
removing the creator revokes the open invites it can no longer issue. Any admin can clear an owner's
`act_for` on an agent by redeeming a keep-existing re-enrol code it issued; that costs the owner's
services availability only, grants the admin nothing, and is audited as `key.reenrolled`.

## Endpoints

| Method                 | Path                                                           | Access                     | Purpose                                                                                             |
| ---------------------- | -------------------------------------------------------------- | -------------------------- | --------------------------------------------------------------------------------------------------- |
| `GET` `POST`           | `/groups`                                                      | member / admin, `grants:*` | list, create (`{slug, name}`)                                                                       |
| `GET` `PATCH` `DELETE` | `/groups/{slug}`                                               | member / admin, `grants:*` | read, rename, delete (and every tuple naming the group)                                             |
| `POST` `DELETE`        | `/groups/{slug}/members`                                       | admin, `grants:write`      | add or remove `{subject}`                                                                           |
| `GET` `POST` `DELETE`  | `/grants`                                                      | member / admin, `grants:*` | list (`?agent=&relation=`), add, remove                                                             |
| `GET`                  | `/grants/vocabulary`                                           | member, `grants:read`      | grantable relations, roles and token scopes                                                         |
| `POST`                 | `/grant-requests`                                              | agent machine token        | an agent asks for a grant for itself                                                                |
| `GET`                  | `/grants/requests`                                             | member, `grants:read`      | requests (`?status=pending`)                                                                        |
| `POST`                 | `/grants/requests/{id}/approve` `/deny`                        | admin, `grants:write`      | decide once                                                                                         |
| `GET`                  | `/access?object=&relation=` or `?subject=`                     | member, `grants:read`      | effective access with the path for each entry                                                       |
| `GET`                  | `/audit?kind=&agent=&outcome=&since=&cursor=&format=csv`       | member, `audit:read`       | tenant audit feed                                                                                   |
| `GET`                  | `/audit/summary`                                               | member, `audit:read`       | `denied_24h`                                                                                        |
| `GET` `DELETE`         | `/me/sessions`                                                 | session                    | list; sign out every other session                                                                  |
| `DELETE`               | `/me/sessions/{id}`                                            | session                    | end one session                                                                                     |
| `GET`                  | `/me/passkeys`                                                 | session                    | list                                                                                                |
| `PATCH` `DELETE`       | `/me/passkeys/{id}`                                            | session                    | rename, remove (not the only sign-in method)                                                        |
| `GET` `POST`           | `/me/tokens`                                                   | session                    | list, create (token shown once)                                                                     |
| `DELETE`               | `/me/tokens/{id}`                                              | session                    | revoke                                                                                              |
| `GET`                  | `/me/clients`                                                  | admin, session             | connected OAuth and MCP clients                                                                     |
| `DELETE`               | `/me/clients/{client_id}`                                      | admin, session             | disconnect (percent-encode the client id)                                                           |
| `POST`                 | `/subscriptions/{id}/pause` `/resume`                          | admin, session             | pause or resume a subscription                                                                      |
| `GET`                  | `/members`                                                     | member, session            | members and roles                                                                                   |
| `PATCH` `DELETE`       | `/members/{user_id}`                                           | owner / see below          | change role; remove                                                                                 |
| `GET` `POST`           | `/members/invites`                                             | admin, session             | list; create (`{role, expires_in_hours}`, code shown once)                                          |
| `DELETE`               | `/members/invites/{id}`                                        | admin, session             | revoke                                                                                              |
| `POST`                 | `/members/accept`                                              | session                    | accept `{code}`                                                                                     |
| `GET`                  | `/me/tenants`                                                  | session                    | tenants the caller belongs to                                                                       |
| `GET` `PUT`            | `/me/notifications`                                            | session                    | notification preferences                                                                            |
| `GET`                  | `/danger`                                                      | owner, session             | tenant state                                                                                        |
| `POST`                 | `/danger/{action}`                                             | owner, session             | returns a confirm token                                                                             |
| `POST`                 | `/danger/{action}/confirm`                                     | owner, session             | spends the token and acts                                                                           |
| `POST`                 | `/danger/delete-tenant/cancel`                                 | owner, session             | cancel a pending deletion                                                                           |
| `POST`                 | `/agent-instances/{id}/remove` `/remove/confirm`               | owner, session             | remove a revoked agent for good (below)                                                             |
| `POST`                 | `/me/delete` `/me/delete/confirm`                              | session, fresh sign-in     | delete my account (`{erase}`); confirm needs a fresh sign-in                                        |
| `POST`                 | `/me/delete/cancel`                                            | session                    | restore the account within 7 days                                                                   |
| `POST`                 | `/me/export`                                                   | session, fresh sign-in     | my data as a JSON attachment, once an hour                                                          |
| `PUT` `DELETE`         | `/me/photo`                                                    | session                    | profile photo: PNG, JPEG or WebP, at most 16 KiB                                                    |
| `PATCH`                | `/agent-instances/{id}/name`                                   | admin, session             | rename an agent (`{display_name}`); the agent re-signs its card                                     |
| `PUT` `DELETE`         | `/audit/erasure-holds/{user_id}`                               | owner, session             | keep, or stop keeping, a user's rows from erasure                                                   |
| `GET`                  | `/mail/owner/unread`                                           | admin, `mail:read`         | unread count per agent                                                                              |
| `GET`                  | `/mail/owner/agents/{id}/inbox` `/threads/{t}` `/messages/{m}` | admin, `mail:read`         | read-only view of an agent's mail                                                                   |
| `GET`                  | `/mail/owner/inbox`                                            | admin, `mail:read`         | tenant-wide inbox: `folder`, `recipient`, `mode`, `q`, `before`, `limit`; counts and recipient rail |
| `GET`                  | `/mail/owner/messages/{m}` `/threads/{t}`                      | admin, `mail:read`         | one message or thread tenant-wide, with delivery mode, state and attempts                           |
| `POST`                 | `/mail/owner/messages/{m}/ack`                                 | admin, session             | acknowledge for the recipient; audited under the owner                                              |
| `GET`                  | `/mail/owner/delivery`                                         | admin, `mail:read`         | per-agent delivery mode, endpoint, last delivery, failures in 24 h                                  |
| `PUT`                  | `/mail/owner/delivery/{id}`                                    | admin, session             | set `push`, `wake` or `pull` and the wake settings                                                  |
| `POST`                 | `/mail/owner/delivery/{id}/test`                               | admin, session             | queue a test delivery to the agent's endpoint                                                       |
| `GET`                  | `/mail/owner/agents/{id}/contacts`                             | admin, `mail:read`         | counterparts with last message, held count and wake flags                                           |
| `PUT`                  | `/mail/owner/agents/{id}/contacts/{did}/wake`                  | admin, session             | per-contact wake flag                                                                               |
| `GET`                  | `/mail/owner/notifications`                                    | member, session            | derived feed: `filter=all\|unread\|needs_action`                                                    |
| `POST`                 | `/mail/owner/notifications/read`                               | member, session            | mark everything read up to now                                                                      |

`GET /agent-instances` and `GET /agent-instances/{id}` now carry `last_seen_at` and
`last_seen_key_id`, from the agent's last successful token exchange or, for an OAuth-connected
agent, its last authenticated MCP request (written at most once a minute per instance and node).

## Grants

| Relation       | Object                                                                  | Subject                                                                               |
| -------------- | ----------------------------------------------------------------------- | ------------------------------------------------------------------------------------- |
| `message_send` | `agentid_agent:<DID of an agent in the tenant>`                         | `agentid_agent:<agent DID>`, `user:<user id>`, `agentid_group:<tenant>/<slug>#member` |
| `consumer`     | `agentid_service:<service DID owned by or subscribed to by the tenant>` | as above                                                                              |

This table is `console::vocabulary::GRANTS`, served at `GET /grants/vocabulary`; write validation
reads the same table, so a relation outside it is refused. Every subject must belong to the caller's
tenant. On a service the tenant subscribes to, it sees and removes only its own principals' grants.
Groups nest one level. Humans are checked as `user:<id>`, in mail as everywhere else; a tuple naming
a human by `agentid_agent:<human DID>` no longer grants.

Engine boot defines the `user`, `agentid_group`, `agentid_agent` and `agentid_service` namespaces
when they are missing and leaves existing definitions alone.

## Personal access tokens

`aid_pat_` followed by 32 random bytes; only its SHA-256 is stored. A token is bound to one tenant,
chosen at creation (`tenant_id`, default the creator's own; the creator must be a member) and
checked against the creator's current role on every use; an `x-agentid-tenant` naming another tenant
is refused. Scopes: `audit:read`, `grants:read`, `grants:write`, `mail:read`, `storage:read`,
`storage:write`. An MCP client asking for a `storage:*` scope is refused; agent tokens never carry
one. Expiry 1 to 365 days (default 30); at most 50 live tokens per user. A token cannot manage
tokens, sessions, passkeys, members, clients or the danger zone.

## Connected clients

Approving an OAuth or MCP client records a connection for the tenant. Metadata-document clients are
capped at 20 live connections per tenant: a connection is live while its agent is active, a refresh
token for it is unexpired, or its approval is under ten minutes old. The approval writes its row
first and counts second, so concurrent approvals cannot overshoot. Disconnecting revokes the
client's refresh tokens for the tenant's agents and frees the slot. Every MCP request checks that
the client is still connected and that its access token was issued after the connection was made, so
a disconnect stops live access tokens at once, and a reconnect does not revive them.

## Danger zone

Actions: `rotate-keys` (revoke every active key of every key-held agent), `revoke-agents`,
`transfer-ownership` (`{to_user_id}`, a member; the caller becomes `admin`), `delete-tenant`
(`{grace_days}`, 1 to 30, default 7). The first call returns `confirm_token` (`aid_cfm_…`), valid
five minutes, bound to the action, the tenant and the user; the second call spends it once.

Only the founder can delete a personal tenant. Deletion suspends the tenant: admin routes, agent
management, key-proof token exchange, OAuth token issuance and refresh, and MCP requests are
refused; the owner can cancel. After the grace period an hourly engine task claims the tenant
(`purging`, so a cancel that came first wins) and revokes the tenant's agents and their refresh
tokens, deletes its groups and their tuples, revokes open invites and marks it `deleted`. User
accounts stay.

## Deletion and data rights

**Remove an agent.** Only a `revoked` agent can be removed, by an owner, in two calls like the
danger zone. The instance stays as a `removed` tombstone with its display name cleared, so its slug
and DID are never issued again; its card and DID document answer `410 Gone` with
`{did, removed_at}`. Its keys, profile, persona and icon, re-enrol codes, last-seen, MCP
connections, refresh tokens, pending custody transfers, grant requests naming it in any tenant,
subscriptions to it, and every tuple naming it (group memberships and expired tuples included) are
deleted; so are its delivery endpoints, push configs and queued deliveries, and its side of every
message. `removed` is terminal: reinstating, re-enrolling and custody transfer refuse it. Lists, the
directory and lookups skip it. Its audit history stays.

**Delete my account.** A fresh sign-in (password or passkey within five minutes) is needed to
confirm. Confirming is refused with `409` and `blockers` while the caller is the last owner of a
tenant that has other members, active agents, active subscribers or an audit sink. Otherwise the
account is marked pending deletion and every session, personal access token, invite the user
created, OAuth refresh token, OAuth consent and MCP connection is revoked, and the user is emailed.
While pending, only `/me/delete/cancel` answers and user JWTs are refused. After seven days an
hourly task checks the blockers again, then deletes passkeys, sessions, tokens, upstream links,
memberships, invites, preferences and the password, scrubs email and name, and replaces the user id
in agent identity events and grant requests. The user id stays as a tombstone. An empty personal
tenant is marked deleted.

**Erase.** `{"erase": true}` also redacts the user from tenant audit at the purge. Each tenant that
names them gets a chained `account.erasure_pending` row and its owners an email; an owner can place
a hold. Redacted rows carry a pseudonym stable within the tenant (`erased:<16 hex>`), drop the salts
of the replaced fields, and are named by a chained `account.erased` row, so `POST /audit/verify`
still passes and reports `redacted_rows` and `unexplained_redactions`. Rows already sent to an audit
sink stay as they were at the receiver.

**Export.** `POST /me/export` returns profile, memberships, session, passkey and token metadata,
notification preferences, audit rows the user acted in (only time and action in tenants they left)
and their agents' public profiles. No session ids, token hashes, confirm tokens or keys. Session
only, after a fresh sign-in, one an hour, `Cache-Control: no-store`; it appends `account.export`.

## Audit

Writes made with the operator admin key are chained too, with `source: "admin"`, actor
`admin:<key id>` and `detail.before` / `detail.after`; see the CHANGELOG for the list.

Kinds: `token` (token exchanges, with `key_id` when it names a key of that agent; refusals collapse
per agent and reason for five minutes), `account` (sessions, passkeys, personal tokens and
preferences, shown only to the user who acted), `key`, `agent`, `grant`, `group`, `member`,
`message` (sends, refusals and owner views), `client`, `subscription`, `danger`, `account`.
`outcome` is `ok` or `denied`. CSV cells that start with `= + - @` are prefixed with `'`.

## Notifications

Events `message_received`, `grant_request`, `access_denied`, `key_change`, `new_sign_in` by channels
`in_app`, `email`, plus optional quiet hours (`HH:MM`, a timezone name). Preferences are stored and
served; nothing is delivered from them yet (`"delivery": "stored_only"`).

## Storage

Message files count against a tenant quota and, optionally, a per-agent cap. These routes live under
the messages mount, `/api/v1/engine/messages`. The console pages built on them: the Dashboard
storage tile (`GET /storage/usage?limit=5`), Agent detail → Storage (`GET /storage/usage?did=` and
`GET /files?did=`) and Settings → Storage (`/storage/settings`, `/storage/usage`,
`/storage/requests`).

**Who is the owner.** The credential alone decides. A console session, or a personal access token,
is the owner branch: the caller must be an owner or admin of the selected tenant, and a token needs
the scope in the table. Anything else (an agent's machine token, an MCP token, A2A) is the agent
branch, which only ever sees the caller's own files. A `?did=` or body field never switches branch.

| Route                                                  | Owner branch needs | Returns or does                                                                                                                                                                                                                                                                                                                                                                                                                                                    |
| ------------------------------------------------------ | ------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `GET /storage/usage?limit&cursor&did`                  | `storage:read`     | `{tenant: {used_bytes, quota_bytes, files, reserved_bytes, by_backend: {db, s3}, verifying: {files, bytes}, max_file_bytes, default_agent_cap_bytes}, agents: [{did, name, used_bytes, files, reserved_bytes, cap_bytes, cap_source, last_upload_at}], next_cursor, pending_requests}`. Agents sorted by use, `limit` ≤ 200. `cap_source` is `agent`, `default` or `none`. Bytes still verifying are in `reserved_bytes`, never `used_bytes`. Agent tokens: `403`. |
| `GET /storage/settings`                                | `storage:read`     | `{max_file_bytes, quota_bytes, default_agent_cap_bytes, agent_caps: [{did, cap_bytes}], effective, ceilings, defaults}`. `null` means the operator default.                                                                                                                                                                                                                                                                                                        |
| `PUT /storage/settings`                                | `storage:write`    | Body as the `GET`, minus `effective`/`ceilings`/`defaults`; one transaction; audited as `storage.settings_changed` with old and new values. A value over its ceiling `422 above_ceiling` (names it); a cap over the quota `422`; a DID outside the tenant `422 unknown_agent`. Lowering below use blocks new uploads and deletes nothing. Agent and MCP tokens: `403`.                                                                                             |
| `GET /storage/requests?state`                          | `storage:read`     | Increase requests, newest first. `reason` is untrusted text: render it as text.                                                                                                                                                                                                                                                                                                                                                                                    |
| `GET /storage/requests/{id}`                           | `storage:read`     | One request; another tenant's id is `404`.                                                                                                                                                                                                                                                                                                                                                                                                                         |
| `POST /storage/requests/{id}/approve {cap_bytes?}`     | `storage:write`    | Sets the agent cap to `min(cap_bytes or requested, quota, ceiling)`. If the cap changed since the request was made: `409 request_stale`, the request becomes `withdrawn`, and the agent may ask again.                                                                                                                                                                                                                                                             |
| `POST /storage/requests/{id}/deny`                     | `storage:write`    | Marks it denied; the cap is unchanged.                                                                                                                                                                                                                                                                                                                                                                                                                             |
| `GET /files?did&state&cursor&limit`                    | `storage:read`     | Files, newest first, `limit` ≤ 100: `{blob_id, uploader_did, filename, media_type, size, state: ready\|verifying, backend: db\|s3, created_at, url, referenced_by: [{message_id, task_id, counterparty_did, expires_at}]}`. Agents: their own; `?did=` naming anyone else is `403`.                                                                                                                                                                                |
| `DELETE /files/{id}?force`                             | `storage:write`    | Deletes the file. While a live message references it: `409 file_in_use {message_ids}` unless `force=true`, which turns those parts into an "attachment removed" text part. A verifying upload is cancelled. Agents: their own only (`404` otherwise).                                                                                                                                                                                                              |
| `GET /storage/me`                                      | agent branch       | `{used_bytes, files, reserved_bytes, verifying, cap_bytes, cap_source, max_file_bytes, tenant_headroom_bytes}`: no other agent's data and no tenant totals.                                                                                                                                                                                                                                                                                                        |
| `POST /storage/requests {requested_cap_bytes, reason}` | agent branch       | Asks for a bigger cap: above the current cap and at most the operator ceiling (`422`), one pending at a time (`409`), three a day (`429`). Control, bidi and zero-width characters are stripped from `reason`, which is cut to 500 characters.                                                                                                                                                                                                                     |

**Notifications.** Crossing 80% and 100% of the tenant quota, or of an agent's cap, publishes a
`storage.threshold` engine event
(`{scope, did, level, used, limit, tenant_id, category: "storage",
audience}`), once per upward
crossing, re-armed below 75%, at most four per scope a day. Every crossing is audited, notified or
not. A new increase request publishes `storage.request_created` (audience owner) and a decision
publishes `storage.request_decided` (`approved`, `denied` or `withdrawn`; audience agent). In 0.7.8
all of these are engine events and audit rows; email delivery honouring the `storage` notification
category arrives in 0.7.9 (NotificationMailer).

**Audit.** `files.upload_created`, `files.upload_completed`, `files.verified`,
`files.verify_failed`, `files.aborted`, `files.deleted`, `files.download`,
`storage.settings_changed`, `storage.request_created`, `storage.request_approved`,
`storage.request_denied`, `storage.threshold`, `storage.store_nonconformant`. They land in the
tenant feed under kind `storage`.

## Delivery modes

Each agent has one delivery mode, set by the tenant owner. A message is always stored first.

| Mode   | What the engine does on arrival                                                                                                                                               |
| ------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `push` | Calls the agent's endpoint (a doorbell, or an A2A forward). The default for an agent that has an endpoint.                                                                    |
| `wake` | Calls the agent's endpoint with `rs.agentid.wake.requested` (ids, counts and the wake command, host and session). The endpoint is a runner on the host that starts the agent. |
| `pull` | Nothing. The agent checks its inbox. The default for an agent with no endpoint, and always when set, endpoint or not.                                                         |

A `wake` delivery is held (stored, nobody woken) unless the sender may wake the agent. Senders in
the same tenant may by default. A sender in another tenant may only when the agent's `cross_tenant`
switch is on and that contact's wake flag is on. Wakes inside `batch_secs` of a wake still pending
for the agent share it, and it runs when the window closes. The mode is recorded on each delivery
when the message arrives, so changing it does not rewrite history.
