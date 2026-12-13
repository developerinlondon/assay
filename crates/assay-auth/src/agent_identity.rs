//! Agent identity endpoints: blueprints and instances (slice 3 inc-1).
//!
//! A blueprint is a private, non-callable template owned by one
//! user. Stamping one mints an instance with its own random slug,
//! DID and registered public key. Owner scope comes only from the
//! verified caller — never a request parameter.

use std::sync::Arc;

use axum::Router;
use axum::extract::{FromRef, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::ctx::AuthCtx;
use crate::gate::{CallerSource, extract_caller};
use crate::state::AdminApiKeys;
use crate::store::{AgentIdentityStore, AgentInstance, Blueprint};

pub const AGENT_DID_DOMAIN: &str = "agentid.rs";

const SLUG_ALPHABET: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
const SLUG_LEN: usize = 12;

fn random_bytes<const N: usize>() -> [u8; N] {
    use rand::RngCore;
    let mut buf = [0u8; N];
    rand::rng().fill_bytes(&mut buf);
    buf
}

fn mint_slug() -> String {
    random_bytes::<SLUG_LEN>()
        .iter()
        .map(|b| SLUG_ALPHABET[(*b as usize) % SLUG_ALPHABET.len()] as char)
        .collect()
}

fn agent_did(tenant_id: &str, slug: &str) -> String {
    format!("did:web:{AGENT_DID_DOMAIN}:{tenant_id}:{slug}")
}

fn valid_public_key(key: &str) -> bool {
    matches!(data_encoding::BASE64URL_NOPAD.decode(key.as_bytes()), Ok(bytes) if bytes.len() == 32)
}

fn now_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn err(status: StatusCode, message: &str) -> Box<Response> {
    Box::new((status, Json(json!({ "error": message }))).into_response())
}

// v1: tenant is the caller's user id (single-user tenants).
async fn tenant_id(
    headers: &HeaderMap,
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
) -> Result<String, Box<Response>> {
    let caller = extract_caller(headers, ctx, keys).await?;
    match caller.source {
        CallerSource::SessionCookie | CallerSource::Jwt => Ok(caller.user_id),
        CallerSource::AdminApiKey => Err(err(
            StatusCode::FORBIDDEN,
            "agent identities require a user session, not the admin key",
        )),
    }
}

fn identity_store(ctx: &AuthCtx) -> Result<Arc<dyn AgentIdentityStore>, Box<Response>> {
    ctx.agent_identity.clone().ok_or_else(|| {
        err(
            StatusCode::SERVICE_UNAVAILABLE,
            "agent identity store not configured",
        )
    })
}

async fn resolve(
    headers: &HeaderMap,
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
) -> Result<(String, Arc<dyn AgentIdentityStore>), Box<Response>> {
    let tenant = tenant_id(headers, ctx, keys).await?;
    Ok((tenant, identity_store(ctx)?))
}

#[derive(Debug, Deserialize)]
pub struct CreateBlueprintBody {
    pub display_name: String,
    pub harness: String,
    #[serde(default)]
    pub default_skills: Vec<String>,
    pub transport: String,
    #[serde(default)]
    pub grants: Vec<String>,
    #[serde(default)]
    pub policy: Option<Value>,
}

fn blank(value: &str) -> bool {
    value.trim().is_empty()
}

async fn create_blueprint(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Json(body): Json<CreateBlueprintBody>,
) -> Response {
    let (tenant, store) = match resolve(&headers, &ctx, &keys).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    if blank(&body.display_name) || blank(&body.harness) || blank(&body.transport) {
        return *err(
            StatusCode::BAD_REQUEST,
            "display_name, harness and transport are required",
        );
    }
    let now = now_secs();
    let blueprint = Blueprint {
        id: format!(
            "bpt_{}",
            data_encoding::BASE64URL_NOPAD.encode(&random_bytes::<12>())
        ),
        tenant_id: tenant,
        display_name: body.display_name,
        harness: body.harness,
        default_skills: body.default_skills,
        transport: body.transport,
        grants: body.grants,
        policy: body.policy.unwrap_or_else(|| json!({})),
        created_at: now,
        updated_at: now,
    };
    match store.create_blueprint(&blueprint).await {
        Ok(()) => (StatusCode::CREATED, Json(blueprint)).into_response(),
        Err(e) => *err(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("create blueprint: {e}"),
        ),
    }
}

async fn list_blueprints(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    let (tenant, store) = match resolve(&headers, &ctx, &keys).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    match store.list_blueprints(&tenant).await {
        Ok(rows) => Json(rows).into_response(),
        Err(e) => *err(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("list blueprints: {e}"),
        ),
    }
}

async fn get_blueprint(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let (tenant, store) = match resolve(&headers, &ctx, &keys).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    match store.get_blueprint(&tenant, &id).await {
        Ok(Some(row)) => Json(row).into_response(),
        Ok(None) => *err(StatusCode::NOT_FOUND, "blueprint not found"),
        Err(e) => *err(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("get blueprint: {e}"),
        ),
    }
}

#[derive(Debug, Deserialize)]
pub struct StampInstanceBody {
    pub display_name: String,
    pub public_key: String,
}

async fn stamp_instance(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<StampInstanceBody>,
) -> Response {
    let (tenant, store) = match resolve(&headers, &ctx, &keys).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    if blank(&body.display_name) {
        return *err(StatusCode::BAD_REQUEST, "display_name is required");
    }
    if !valid_public_key(&body.public_key) {
        return *err(
            StatusCode::BAD_REQUEST,
            "public_key must be base64url(no-pad) ed25519 (32 bytes)",
        );
    }
    match store.get_blueprint(&tenant, &id).await {
        Ok(Some(_)) => {}
        Ok(None) => return *err(StatusCode::NOT_FOUND, "blueprint not found"),
        Err(e) => {
            return *err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("get blueprint: {e}"),
            );
        }
    }
    let mut last_err = String::new();
    for _ in 0..5 {
        let slug = mint_slug();
        let instance = AgentInstance {
            id: format!(
                "inst_{}",
                data_encoding::BASE64URL_NOPAD.encode(&random_bytes::<12>())
            ),
            blueprint_id: id.clone(),
            tenant_id: tenant.clone(),
            did: agent_did(&tenant, &slug),
            slug,
            display_name: body.display_name.clone(),
            public_key: body.public_key.clone(),
            status: "active".to_string(),
            created_at: now_secs(),
        };
        match store.create_instance(&instance).await {
            Ok(()) => return (StatusCode::CREATED, Json(instance)).into_response(),
            Err(e) => {
                last_err = format!("{e}");
                if !(last_err.contains("UNIQUE") || last_err.contains("duplicate key")) {
                    break;
                }
            }
        }
    }
    *err(
        StatusCode::INTERNAL_SERVER_ERROR,
        &format!("stamp instance: {last_err}"),
    )
}

#[derive(Debug, Deserialize)]
pub struct ListInstancesQuery {
    pub blueprint_id: Option<String>,
}

async fn list_instances(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Query(query): Query<ListInstancesQuery>,
) -> Response {
    let (tenant, store) = match resolve(&headers, &ctx, &keys).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    match store
        .list_instances(&tenant, query.blueprint_id.as_deref())
        .await
    {
        Ok(rows) => Json(rows).into_response(),
        Err(e) => *err(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("list instances: {e}"),
        ),
    }
}

async fn get_instance(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let (tenant, store) = match resolve(&headers, &ctx, &keys).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    match store.get_instance(&tenant, &id).await {
        Ok(Some(row)) => Json(row).into_response(),
        Ok(None) => *err(StatusCode::NOT_FOUND, "instance not found"),
        Err(e) => *err(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("get instance: {e}"),
        ),
    }
}

pub fn router<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    AuthCtx: FromRef<S>,
    AdminApiKeys: FromRef<S>,
{
    Router::new()
        .route(
            "/agent-blueprints",
            post(create_blueprint).get(list_blueprints),
        )
        .route("/agent-blueprints/{id}", get(get_blueprint))
        .route("/agent-blueprints/{id}/instances", post(stamp_instance))
        .route("/agent-instances", get(list_instances))
        .route("/agent-instances/{id}", get(get_instance))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::str::FromStr;

    fn blueprint(id: &str, tenant: &str) -> Blueprint {
        Blueprint {
            id: id.to_string(),
            tenant_id: tenant.to_string(),
            display_name: "Coding agent".to_string(),
            harness: "claude-code".to_string(),
            default_skills: vec!["work".to_string()],
            transport: "mcp".to_string(),
            grants: vec![],
            policy: json!({}),
            created_at: 1.0,
            updated_at: 1.0,
        }
    }

    fn instance(id: &str, bp: &str, tenant: &str, slug: &str) -> AgentInstance {
        AgentInstance {
            id: id.to_string(),
            blueprint_id: bp.to_string(),
            tenant_id: tenant.to_string(),
            slug: slug.to_string(),
            display_name: "Paul".to_string(),
            did: agent_did(tenant, slug),
            public_key: data_encoding::BASE64URL_NOPAD.encode(&[3u8; 32]),
            status: "active".to_string(),
            created_at: 2.0,
        }
    }

    #[test]
    fn slug_and_did_shape() {
        let mut seen = HashSet::new();
        for _ in 0..100 {
            let slug = mint_slug();
            assert_eq!(slug.len(), SLUG_LEN);
            assert!(slug.bytes().all(|b| SLUG_ALPHABET.contains(&b)));
            seen.insert(slug);
        }
        assert!(seen.len() > 95);
        assert_eq!(
            agent_did("usr_a", "k7x2q9m4t8zz"),
            "did:web:agentid.rs:usr_a:k7x2q9m4t8zz"
        );
    }

    #[test]
    fn public_key_validation() {
        assert!(valid_public_key(
            &data_encoding::BASE64URL_NOPAD.encode(&[9u8; 32])
        ));
        assert!(!valid_public_key("AAAA"));
        assert!(!valid_public_key("not!base64url"));
    }

    #[cfg(feature = "backend-sqlite")]
    async fn test_pool() -> sqlx::SqlitePool {
        use sqlx::Executor;
        use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
        let suffix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos();
        let engine_uri = format!("file:agentid_eng_{suffix}?mode=memory&cache=shared");
        let auth_uri = format!("file:agentid_auth_{suffix}?mode=memory&cache=shared");
        let opts = SqliteConnectOptions::from_str("sqlite::memory:").unwrap();
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .after_connect(move |conn, _| {
                let engine_uri = engine_uri.clone();
                let auth_uri = auth_uri.clone();
                Box::pin(async move {
                    conn.execute(format!("ATTACH DATABASE '{engine_uri}' AS engine").as_str())
                        .await?;
                    conn.execute(format!("ATTACH DATABASE '{auth_uri}' AS auth").as_str())
                        .await?;
                    Ok(())
                })
            })
            .connect_with(opts)
            .await
            .expect("connect sqlite");
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS engine.migrations (
                module TEXT NOT NULL, version INTEGER NOT NULL,
                PRIMARY KEY (module, version))",
        )
        .execute(&pool)
        .await
        .expect("engine.migrations");
        crate::schema::migrate_sqlite(&pool).await.expect("migrate");
        for user in ["usr_a", "usr_b"] {
            sqlx::query("INSERT INTO auth.users (id, created_at) VALUES (?, 0.0)")
                .bind(user)
                .execute(&pool)
                .await
                .expect("insert user");
        }
        pool
    }

    #[cfg(feature = "backend-sqlite")]
    #[tokio::test]
    async fn store_isolation_and_slug_uniqueness() {
        let pool = test_pool().await;
        let store = crate::store::SqliteAgentIdentityStore::new(pool);
        store
            .create_blueprint(&blueprint("bpt_a", "usr_a"))
            .await
            .expect("bp a");
        store
            .create_blueprint(&blueprint("bpt_b", "usr_b"))
            .await
            .expect("bp b");

        assert!(
            store
                .get_blueprint("usr_a", "bpt_a")
                .await
                .expect("get a")
                .is_some()
        );
        assert!(
            store
                .get_blueprint("usr_b", "bpt_a")
                .await
                .expect("get cross")
                .is_none()
        );
        assert_eq!(
            store.list_blueprints("usr_b").await.expect("list b").len(),
            1
        );

        let inst_a = instance("inst_a", "bpt_a", "usr_a", "abc123def456");
        store.create_instance(&inst_a).await.expect("inst a");
        assert!(
            store
                .get_instance("usr_a", "inst_a")
                .await
                .expect("get inst")
                .is_some()
        );
        assert!(
            store
                .get_instance("usr_b", "inst_a")
                .await
                .expect("get inst cross")
                .is_none()
        );
        assert_eq!(
            store
                .list_instances("usr_a", Some("bpt_a"))
                .await
                .expect("list inst")
                .len(),
            1
        );

        let dup = instance("inst_dup", "bpt_a", "usr_a", "abc123def456");
        assert!(store.create_instance(&dup).await.is_err());
        let other_tenant = instance("inst_b", "bpt_b", "usr_b", "abc123def456");
        store
            .create_instance(&other_tenant)
            .await
            .expect("same slug other tenant");
    }
}
