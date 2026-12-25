# OAuth for MCP clients

> **Historical API.** The standalone engine 0.11 no longer provides these application routes. Check
> the [auth schema](engine-store-migration.md#auth-compatibility) before upgrading.

The OIDC provider can act as the authorization server for one MCP resource (NeutronID:
`https://neutronid.ai/mcp`). Any MCP client that follows the MCP authorization spec, revision
**2026-07-28**, can add the resource, send the owner through sign-in, and receive a token whose
subject is a NeutronID agent instance. Without the config block below, none of these endpoints exist
and the provider behaves as before.

## Enable

```toml
[auth.oidc_provider.mcp]
resource = "https://neutronid.ai/mcp"
resource_name = "NeutronID" # optional, shown in resource metadata
scopes = ["messages"] # default
access_token_ttl_secs = 900 # default
dynamic_registration = true # RFC 7591, default on
client_id_metadata_documents = true # default on
device_authorization = true # RFC 8628, default on
registration_idle_days = 30 # registrations with no token for this long are deleted
client_ip_header = "cf-connecting-ip" # believed only from trusted_proxies; unset = socket peer
# with several lines the last is used, and in a comma
# list (x-forwarded-for) the rightmost entry
trusted_proxies = ["88.198.19.148/32"] # CIDRs of the proxy peers allowed to set that header
```

The engine refuses to boot with `client_ip_header` but no `trusted_proxies`, or with a value that is
not a CIDR.

On lab the NeutronID engine listens on `10.99.0.1:8084` and `cloudflared` on the host connects to
it; the host's NAT rewrites those connections so the engine sees the peer `88.198.19.148` (verified
with `ss -tnp` on 2026-12-17). Lab therefore sets `client_ip_header = "cf-connecting-ip"` and
`trusted_proxies = ["88.198.19.148/32"]`. If that NAT rule is removed the peer becomes `10.99.0.1`;
listing both is safe, since only processes on the host can use either address.

`auth.audience` must not contain the resource: the engine refuses to boot if it does, because the
engine API would then accept MCP tokens.

The engine must also have the agent identity store (it stamps agents) and the OIDC provider on.

## Endpoints

Issuer `https://auth.neutronid.ai/auth` in the examples.

| Path                                                                                     | Purpose                                                                               |
| ---------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------- |
| `/.well-known/oauth-authorization-server/auth` (host root)                               | RFC 8414 metadata, path-inserted form clients try first                               |
| `/.well-known/openid-configuration/auth` (host root)                                     | same document, OIDC path-inserted form                                                |
| `/auth/.well-known/openid-configuration`, `/auth/.well-known/oauth-authorization-server` | same document, path-appended forms                                                    |
| `/.well-known/oauth-protected-resource/mcp` and `/.well-known/oauth-protected-resource`  | RFC 9728 metadata for the resource                                                    |
| `POST /auth/register`                                                                    | RFC 7591 registration, public clients only                                            |
| `GET /auth/authorize`                                                                    | code flow; `resource` routes it to the agent consent page                             |
| `POST /auth/authorize/agent`                                                             | owner's decision on the agent consent page                                            |
| `POST /auth/device_authorization`                                                        | RFC 8628 start                                                                        |
| `GET/POST /auth/device`                                                                  | owner enters the user code, names the agent, approves                                 |
| `POST /auth/token`                                                                       | `authorization_code`, `refresh_token`, `urn:ietf:params:oauth:grant-type:device_code` |

The resource metadata must also be reachable at the resource's own origin
(`https://neutronid.ai/.well-known/oauth-protected-resource/mcp`); the MCP endpoint's front door
proxies it.

## Client registration

- **Client ID metadata document**: `client_id` is an `https` URL with a path. The server fetches it
  over HTTPS only, after resolving the host and refusing any loopback, private, link-local, CGNAT or
  other non-public address; the connection is pinned to the checked address, redirects are not
  followed, and the body is capped at 16 KiB with a 5 s timeout. The document's `client_id` must
  equal the URL. It is cached for its `max-age` (5 minutes to 1 day, default 1 hour).
- **Dynamic registration**: open, 20 per address (IPv6: per /64) per hour and 1000 per hour in
  total, capped at 10,000 live registrations. Only `token_endpoint_auth_method: none`. A
  registration that never obtains a token is deleted after an hour; one in use lives until it has
  gone `registration_idle_days` without a token. At the cap the oldest never-used registration is
  evicted; registration is refused only when every one is in use. A background task deletes expired
  registrations and device codes every 10 minutes. A metadata-document client is not deleted when
  its cache expires (its next use refetches). One that never obtained a token is deleted an hour
  after its cache expires, or 25 hours after it was first fetched, whichever comes first; one that
  did is forgotten after it has gone longer than a refresh token lives (30 days, plus 2 hours)
  without a token. A refetch never resets either clock.
- Metadata-document fetches: port 443 only, never through a proxy, at most 30 per host per minute. A
  never-seen client is fetched only from `/authorize` or `/device_authorization`. The caller pays
  first (the signed-in owner, else the caller's address, 20 per minute each), then a global cap of
  120 per minute that owners and anonymous callers each have separately, then the host's bucket of
  30 per minute, which is charged only once the caller's own budget allows the fetch. Refreshing an
  expired cache has its own buckets, charged narrowest first: 2 per minute per client id, 30 per
  host, then 240 per minute overall, kept separately for clients that have issued a token and those
  that never have. When a refresh is refused the cached client is served, at most one hour past its
  expiry, and an `oauth.cimd.served_stale` event is logged; after that hour a de-listed redirect URI
  stops working.
- Device authorization: 30 per address and 600 overall per 10 minutes.
- **Redirect URIs** for both: `https` or plain `http` on `127.0.0.1`, `[::1]` or `localhost`. A
  loopback URI matches on any port (RFC 8252 §7.3); everything else is an exact string match.

## Consent and the agent

When a request names the resource (or comes from a dynamically registered client), the signed-in
owner sees the client name and what vouches for it: the domain of a metadata-document client, or
"self-registered; the name is unverified" plus the redirect host. The owner names a new agent or
picks one of their own active agents (never a `kind = service` agent), then approves. The page is
server-rendered on the issuer origin, protected by the session's CSRF token, and cannot be framed.

Approving a new agent stamps an instance in the owner's tenant under one blueprint per client and
tenant (`bp_mcp_<hash of tenant and client_id>`, harness and transport `mcp`). The instance has
`custody = "engine"`: there is no client key, and the Ed25519 token exchange refuses it. Picking an
existing engine-custodied agent binds the client to it unchanged.

Picking an agent that holds its own key (`custody = "client"`) is a custody transfer, offered only
in the browser authorization-code flow. The device flow lists such agents as unavailable and refuses
them, so a phished device code cannot move an agent. The page warns that the transfer cannot be
undone, and the approval must carry `confirm_transfer=<that agent's id>` from the confirmation
checkbox (the field may repeat; one must name the chosen agent). Without it the page is shown again
and nothing changes.

Approval changes nothing yet: the authorization code records the pending transfer (agent, tenant,
approving user). Only when the client redeems the code with a valid PKCE verifier does the transfer
run, in one transaction: the agent becomes engine-custodied, every key it held is revoked, unused
re-enrol codes are voided and a `custody.transferred` event (old and new custody, `client_id`, the
approving user) is written to the agent's audit trail. A code that is never redeemed leaves the
agent as it was; a code redeemed after the agent changed (revoked, made a service, already moved) is
refused with `invalid_grant`. Machine tokens minted before the transfer stop working, and the old
key can no longer exchange or rotate. The DID, slug, profile and grants stay the same. The token
endpoint never mints a token for a client-custodied agent without a pending transfer.

## Tokens

Access tokens are EdDSA JWTs signed by the engine key, valid for 15 minutes:

| Claim                                                                   | Value                                                               |
| ----------------------------------------------------------------------- | ------------------------------------------------------------------- |
| `iss`                                                                   | the issuer                                                          |
| `sub`                                                                   | agent instance DID, `did:web:neutronid.ai:<tenant>:<slug>`          |
| `aud`                                                                   | the resource, exactly as canonicalised (`https://neutronid.ai/mcp`) |
| `client_id`, `tenant_id`, `instance_id`, `blueprint_id`, `scope`, `jti` | as named                                                            |
| `token_use`                                                             | `access`                                                            |

Refresh tokens rotate on every use; replaying a spent one, or losing a concurrent rotation, revokes
all of the agent's refresh tokens. Revoking the instance (`POST /agent-instances/{id}/status` with
`revoked`) revokes its refresh tokens at once, and a refresh against a revoked instance fails.

## Validating at the resource

The token's audience is the MCP resource, not the engine API, so the engine's own bearer check
(`aud` must be in `auth.audience`) refuses it. The MCP endpoint calls
`assay_auth::oidc_provider::mcp::grant::authorize_mcp_bearer(&ctx, &headers)`, which checks
signature and issuer, `aud == resource`, `token_use == "access"`, a `did:web:` subject, and that the
instance is still active. On failure it returns the 401 with
`WWW-Authenticate: Bearer error="invalid_token", scope="messages", resource_metadata="…"`.

## Consent integrity

The approval form carries a hash of the request it was rendered for (the resume cookie: `__Host-`
prefixed and `Secure` on an https issuer, plain on an http one); if a later authorize navigation
replaces that cookie, the approval is refused. Dynamic clients can never use the ordinary
user-consent endpoint, and errors for a dynamic client redirect only when an owner is signed in. The
device page shows the user code and tells the owner to approve only a device they started
themselves.

## Audit

Registration, metadata-document fetches and refusals, consent decisions, stamping, device approvals
and token issuance are logged under the tracing target `assay_auth::audit`.
