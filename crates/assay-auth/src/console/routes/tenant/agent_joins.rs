//! Adding an agent by join code. An admin mints a short-lived code; the
//! agent redeems it unauthenticated, proving its key, and waits as a
//! pending join; an admin approves it, which creates the agent, or rejects
//! it. Until approval no agent, DID or key exists for it.

use crate::console::orgs::screens::OrgScreensStore;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use super::super::audit::{Event, record};
use super::super::owner::{account_changed, caller_at_epoch};
use super::super::{
    Access, Caller, Reply, caller, console_store, fail, flatten, internal, new_id, now_secs,
};
use super::orgs::org_label;
use crate::agent_identity::{
    create_instance_with_fresh_slug, identity_store, random_bytes, require_public_key,
    verify_instance_proof,
};
use crate::agent_lifecycle::proof::{parse_join, sha256_hex};
use crate::console::orgs::screens::{
    AgentJoin, JOIN_APPROVED, JOIN_PENDING, JOIN_REJECTED, JoinCode, Redeemed,
};
use crate::ctx::AuthCtx;
use crate::session::client_ip::PeerIp;
use crate::state::AdminApiKeys;
use crate::store::lifecycle::ProfileUpdate;
use crate::store::{AgentIdentityStore, Blueprint, CUSTODY_CLIENT};

const CODE_ALPHABET: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const DEFAULT_TTL_MINUTES: u32 = 60;
const MAX_TTL_MINUTES: u32 = 1440;
const MAX_USES: i64 = 10;
const MAX_OPEN_CODES: usize = 20;
const MAX_PENDING_JOINS: i64 = 20;
const MAX_NAME_CHARS: usize = 80;
const MAX_RUNTIME_CHARS: usize = 60;
const SPENT: &str = "this join code can no longer be used";

/// Sixteen Crockford base32 characters (80 bits) in groups of four.
fn mint_code() -> String {
    let chars: Vec<char> = random_bytes::<16>()
        .iter()
        .map(|b| CODE_ALPHABET[(*b as usize) % CODE_ALPHABET.len()] as char)
        .collect();
    chars
        .chunks(4)
        .map(|c| c.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join("-")
}

/// Codes are compared case-blind and without separators.
fn code_hash(code: &str) -> String {
    let canonical: String = code
        .chars()
        .filter(|c| !matches!(c, '-' | ' '))
        .map(|c| c.to_ascii_uppercase())
        .collect();
    sha256_hex(&canonical)
}

fn live(code: &JoinCode, now: f64) -> bool {
    code.revoked_at.is_none() && code.expires_at > now && code.uses < code.max_uses
}

fn code_state(code: &JoinCode, now: f64) -> &'static str {
    match () {
        _ if code.revoked_at.is_some() => "revoked",
        _ if code.uses >= code.max_uses => "used",
        _ if code.expires_at <= now => "expired",
        _ => "live",
    }
}

fn no_store(mut r: Response) -> Response {
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

async fn join_event(ctx: &AuthCtx, me: &Caller, action: &str, subject: &str, detail: Value) {
    record(
        ctx,
        Event::new(&me.tenant_id, "agent_join", action, &me.actor())
            .subject(subject)
            .detail(detail),
    )
    .await;
}

#[derive(Debug, Default, Deserialize)]
pub struct CodeBody {
    pub ttl_minutes: Option<u32>,
    pub max_uses: Option<i64>,
}

pub async fn create_code(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    body: Option<Json<CodeBody>>,
) -> Response {
    let body = body.map(|Json(b)| b).unwrap_or_default();
    flatten(create_code_inner(&ctx, &keys, &headers, body).await)
}

async fn create_code_inner(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    body: CodeBody,
) -> Reply {
    let me = caller(headers, ctx, keys, Access::Admin).await?;
    let ttl = body.ttl_minutes.unwrap_or(DEFAULT_TTL_MINUTES);
    let max_uses = body.max_uses.unwrap_or(1);
    if !(1..=MAX_TTL_MINUTES).contains(&ttl) || !(1..=MAX_USES).contains(&max_uses) {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "ttl_minutes must be 1 to 1440 and max_uses 1 to 10",
        ));
    }
    let store = console_store(ctx)?;
    let now = now_secs();
    let open = store
        .list_join_codes(&me.tenant_id)
        .await
        .map_err(|e| internal("list join codes", e))?
        .iter()
        .filter(|c| live(c, now))
        .count();
    if open >= MAX_OPEN_CODES {
        return Err(fail(
            StatusCode::CONFLICT,
            "too many open join codes; revoke one first",
        ));
    }
    let code = mint_code();
    let url = install_link(ctx.signup_url.as_deref(), &code)
        .map_err(|_| fail(StatusCode::INTERNAL_SERVER_ERROR, "invalid signup URL"))?;
    let row = JoinCode {
        id: new_id("ajc"),
        tenant_id: me.tenant_id.clone(),
        code_hash: code_hash(&code),
        created_by: me.user_id.clone(),
        created_at: now,
        expires_at: now + f64::from(ttl) * 60.0,
        max_uses,
        uses: 0,
        revoked_at: None,
    };
    store
        .create_join_code(&row)
        .await
        .map_err(|e| internal("create join code", e))?;
    let detail = json!({ "expires_at": row.expires_at, "max_uses": max_uses });
    join_event(ctx, &me, "agent_join.code", &row.id, detail).await;
    let org = org_label(ctx, store.as_ref(), &me.tenant_id)
        .await?
        .unwrap_or_else(|| json!({ "name": me.tenant_id }));
    let out = json!({
        "id": row.id,
        "code": code,
        "join": format!("install.md#join={code}"),
        "url": url,
        "line": format!("Read {url} and follow it to join {}", org["name"].as_str().unwrap_or_default()),
        "expires_at": row.expires_at,
        "max_uses": max_uses,
        "uses": 0,
    });
    Ok(no_store((StatusCode::CREATED, Json(out)).into_response()))
}

pub async fn list_codes(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(
        async {
            let me = caller(&headers, &ctx, &keys, Access::Admin).await?;
            let now = now_secs();
            let codes: Vec<Value> = console_store(&ctx)?
                .list_join_codes(&me.tenant_id)
                .await
                .map_err(|e| internal("list join codes", e))?
                .iter()
                .map(|c| {
                    let mut v = json!(c);
                    v["state"] = json!(code_state(c, now));
                    v
                })
                .collect();
            Ok(Json(json!({ "codes": codes })).into_response())
        }
        .await,
    )
}

pub async fn revoke_code(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    flatten(revoke_code_inner(&ctx, &keys, &headers, &id).await)
}

async fn revoke_code_inner(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    id: &str,
) -> Reply {
    let me = caller(headers, ctx, keys, Access::Admin).await?;
    let revoked = console_store(ctx)?
        .revoke_join_code(&me.tenant_id, id, now_secs())
        .await
        .map_err(|e| internal("revoke join code", e))?;
    if !revoked {
        return Err(fail(
            StatusCode::NOT_FOUND,
            "no open join code with that id",
        ));
    }
    join_event(ctx, &me, "agent_join.code_revoke", id, Value::Null).await;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[derive(Debug, Deserialize)]
pub struct LookupBody {
    pub code: String,
}

/// Unauthenticated: which Org a live code joins, for the agent to confirm.
pub async fn lookup(State(ctx): State<AuthCtx>, Json(body): Json<LookupBody>) -> Response {
    flatten(
        async {
            let store = console_store(&ctx)?;
            let code = store
                .join_code_by_hash(&code_hash(&body.code))
                .await
                .map_err(|e| internal("join code", e))?
                .filter(|c| live(c, now_secs()))
                .ok_or_else(|| fail(StatusCode::NOT_FOUND, SPENT))?;
            let org = org_label(&ctx, store.as_ref(), &code.tenant_id)
                .await?
                .ok_or_else(|| fail(StatusCode::NOT_FOUND, SPENT))?;
            Ok(Json(json!({ "org": org, "expires_at": code.expires_at })).into_response())
        }
        .await,
    )
}

#[derive(Debug, Deserialize)]
pub struct RedeemBody {
    pub code: String,
    pub display_name: String,
    pub public_key: String,
    pub runtime: Option<String>,
    /// `agentid-join/v1\n<code>\n<public_key>\n<exp>`, signed by the key.
    pub statement: String,
    pub signature: String,
}

fn asked_from(ctx: &AuthCtx, headers: &HeaderMap, peer: &PeerIp) -> Option<String> {
    ctx.login_guard
        .client_ip()
        .resolve(headers, peer)
        .map(|ip| ip.to_string())
}

/// Unauthenticated: the agent asks to join, proving it holds the key.
pub async fn redeem(
    State(ctx): State<AuthCtx>,
    peer: PeerIp,
    headers: HeaderMap,
    Json(body): Json<RedeemBody>,
) -> Response {
    let asked_from = asked_from(&ctx, &headers, &peer);
    flatten(redeem_inner(&ctx, asked_from, body).await)
}

fn checked_request(body: &RedeemBody, now: f64) -> Result<(String, Option<String>), Box<Response>> {
    let name = body.display_name.trim().to_string();
    if name.is_empty() || name.chars().count() > MAX_NAME_CHARS {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "display_name must be 1 to 80 characters",
        ));
    }
    let runtime = body
        .runtime
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .map(str::to_string);
    if runtime
        .as_ref()
        .is_some_and(|r| r.chars().count() > MAX_RUNTIME_CHARS)
    {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "runtime must be at most 60 characters",
        ));
    }
    require_public_key(&body.public_key)?;
    let signed_key = parse_join(&body.statement, body.code.trim(), now as i64)?;
    if signed_key != body.public_key {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "statement is invalid or expired",
        ));
    }
    verify_instance_proof(&body.public_key, &body.statement, &body.signature)?;
    Ok((name, runtime))
}

async fn redeem_inner(ctx: &AuthCtx, asked_from: Option<String>, body: RedeemBody) -> Reply {
    let now = now_secs();
    let (display_name, runtime) = checked_request(&body, now)?;
    let store = console_store(ctx)?;
    let hash = code_hash(&body.code);
    let code = store
        .join_code_by_hash(&hash)
        .await
        .map_err(|e| internal("join code", e))?;
    if let Some(code) = code
        && crate::console::tenancy::lifecycle_block(store.as_ref(), &code.tenant_id)
            .await
            .map_err(|e| internal("org state", e))?
            .is_some()
    {
        return Err(fail(StatusCode::NOT_FOUND, SPENT));
    }
    let join = AgentJoin {
        id: new_id("ajn"),
        tenant_id: String::new(),
        code_id: String::new(),
        display_name,
        public_key: body.public_key,
        runtime,
        asked_from,
        status: JOIN_PENDING.to_string(),
        instance_id: None,
        did: None,
        decided_by: None,
        decided_at: None,
        created_at: now,
    };
    let join = match store
        .redeem_join_code(&hash, join, MAX_PENDING_JOINS, now)
        .await
        .map_err(|e| internal("redeem join code", e))?
    {
        Redeemed::Pending(j) => j,
        Redeemed::Invalid => return Err(fail(StatusCode::NOT_FOUND, SPENT)),
        Redeemed::Full => {
            return Err(fail(
                StatusCode::TOO_MANY_REQUESTS,
                "that Org has too many agents waiting; try later",
            ));
        }
    };
    record(
        ctx,
        Event::new(
            &join.tenant_id,
            "agent_join",
            "agent_join.request",
            "agent:pending",
        )
        .subject(&join.id)
        .detail(json!({ "display_name": join.display_name, "asked_from": join.asked_from })),
    )
    .await;
    let org = org_label(ctx, store.as_ref(), &join.tenant_id).await?;
    let out = json!({ "id": join.id, "status": join.status, "org": org });
    Ok((StatusCode::ACCEPTED, Json(out)).into_response())
}

/// Unauthenticated: the agent polls its join by the id it was given.
pub async fn status(State(ctx): State<AuthCtx>, Path(id): Path<String>) -> Response {
    flatten(
        async {
            let join = console_store(&ctx)?
                .get_join(&id)
                .await
                .map_err(|e| internal("get join", e))?
                .ok_or_else(|| fail(StatusCode::NOT_FOUND, "no such join"))?;
            let did = join.did.filter(|_| join.status == JOIN_APPROVED);
            Ok(Json(json!({ "id": join.id, "status": join.status, "did": did })).into_response())
        }
        .await,
    )
}

pub async fn list(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(
        async {
            let me = caller(&headers, &ctx, &keys, Access::Admin).await?;
            let joins = console_store(&ctx)?
                .list_joins(&me.tenant_id)
                .await
                .map_err(|e| internal("list joins", e))?;
            Ok(Json(json!({ "joins": joins })).into_response())
        }
        .await,
    )
}

/// One of the tenant's own blueprints (`key` names which), made on first use.
pub(crate) async fn house_blueprint(
    store: &dyn AgentIdentityStore,
    tenant: &str,
    key: &str,
    name: &str,
) -> anyhow::Result<String> {
    let id = format!("bpt_{key}_{tenant}");
    if store.get_blueprint(tenant, &id).await?.is_some() {
        return Ok(id);
    }
    let now = now_secs();
    let bp = Blueprint {
        id: id.clone(),
        tenant_id: tenant.to_string(),
        display_name: name.to_string(),
        harness: "external".to_string(),
        default_skills: Vec::new(),
        transport: "a2a".to_string(),
        grants: Vec::new(),
        policy: json!({}),
        skills_manifest: Vec::new(),
        created_at: now,
        updated_at: now,
    };
    if let Err(e) = store.create_blueprint(&bp).await
        && store.get_blueprint(tenant, &id).await?.is_none()
    {
        return Err(e);
    }
    Ok(id)
}

pub async fn approve(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    flatten(approve_inner(&ctx, &keys, &headers, &id).await)
}

/// The join is claimed first, so two approvals cannot make two agents; if
/// the agent cannot be made the join goes back to pending.
async fn approve_inner(ctx: &AuthCtx, keys: &AdminApiKeys, headers: &HeaderMap, id: &str) -> Reply {
    let (me, epoch) = caller_at_epoch(headers, ctx, keys, Access::Admin).await?;
    let store = console_store(ctx)?;
    let identity = identity_store(ctx)?;
    let join = decided(ctx, &me, id, JOIN_APPROVED).await?;
    let made = async {
        let bp = house_blueprint(identity.as_ref(), &me.tenant_id, "join", "Joined agents").await?;
        let Some(inst) = create_instance_with_fresh_slug(
            identity.as_ref(),
            &me.tenant_id,
            &bp,
            &join.display_name,
            &join.public_key,
            CUSTODY_CLIENT,
            &me.user_id,
            epoch,
        )
        .await?
        else {
            return Ok(None);
        };
        if let Some(runtime) = &join.runtime {
            let update = ProfileUpdate {
                runtime: Some(runtime.clone()),
                ..Default::default()
            };
            identity
                .patch_profile(&inst.id, &me.tenant_id, &update, now_secs())
                .await?;
        }
        anyhow::Ok(Some(inst))
    }
    .await;
    let inst = match made {
        Ok(Some(inst)) => inst,
        failed => {
            store
                .settle_join(id, None)
                .await
                .map_err(|e| internal("reopen join", e))?;
            return Err(match failed {
                Err(e) => internal("create joined agent", e),
                _ => account_changed(),
            });
        }
    };
    store
        .settle_join(id, Some((&inst.id, &inst.did)))
        .await
        .map_err(|e| internal("settle join", e))?;
    let detail = json!({ "instance_id": inst.id, "did": inst.did });
    join_event(ctx, &me, "agent_join.approve", id, detail).await;
    let out = json!({ "id": id, "status": JOIN_APPROVED, "instance_id": inst.id, "did": inst.did });
    Ok(Json(out).into_response())
}

/// Move a pending join of the caller's tenant to `status`: 404 when it is
/// not this tenant's, 409 when it was decided already.
async fn decided(
    ctx: &AuthCtx,
    me: &Caller,
    id: &str,
    status: &str,
) -> Result<AgentJoin, Box<Response>> {
    let store = console_store(ctx)?;
    let join = store
        .get_join(id)
        .await
        .map_err(|e| internal("get join", e))?
        .filter(|j| j.tenant_id == me.tenant_id)
        .ok_or_else(|| fail(StatusCode::NOT_FOUND, "no such join"))?;
    if !store
        .decide_join(&me.tenant_id, id, status, &me.user_id, now_secs())
        .await
        .map_err(|e| internal("decide join", e))?
    {
        return Err(fail(StatusCode::CONFLICT, "that join was decided already"));
    }
    Ok(join)
}

pub async fn reject(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    flatten(reject_inner(&ctx, &keys, &headers, &id).await)
}

async fn reject_inner(ctx: &AuthCtx, keys: &AdminApiKeys, headers: &HeaderMap, id: &str) -> Reply {
    let me = caller(headers, ctx, keys, Access::Admin).await?;
    decided(ctx, &me, id, JOIN_REJECTED).await?;
    join_event(ctx, &me, "agent_join.reject", id, Value::Null).await;
    Ok(Json(json!({ "id": id, "status": JOIN_REJECTED })).into_response())
}

fn install_link(signup: Option<&str>, code: &str) -> Result<String, url::ParseError> {
    let Some(signup) = signup else {
        return Ok(format!(
            "https://{}/install.md#join={code}",
            crate::store::did_host()
        ));
    };
    let mut url = url::Url::parse(signup)?.join("/install.md")?;
    url.set_fragment(Some(&format!("join={code}")));
    Ok(url.into())
}

#[test]
fn install_link_uses_the_configured_website() {
    assert_eq!(
        install_link(Some("https://app.example.test/start?ref=mail"), "join123").unwrap(),
        "https://app.example.test/install.md#join=join123"
    );
}
