//! Shared HTTP harness for the agent lifecycle tests.

#![allow(dead_code)]

use std::sync::Arc;

use assay_auth::AuthCtx;
use assay_auth::jwt::{JwtConfig, generate_ephemeral_ed25519};
use assay_auth::store::{
    Session, SessionStore, SqliteAgentIdentityStore, SqliteSessionStore, SqliteUserStore, User,
    UserStore,
};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::FromRef;
use axum::http::{Request, StatusCode, header};
use ed25519_dalek::{Signer, SigningKey};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use tower::ServiceExt;

pub const OWNER: &str = "usr_owner01";
pub const STRANGER: &str = "usr_other02";
pub const ADMIN_KEY: &str = "admin-test-key";

#[derive(Clone)]
pub struct TestState {
    pub auth: AuthCtx,
}

impl FromRef<TestState> for AuthCtx {
    fn from_ref(s: &TestState) -> Self {
        s.auth.clone()
    }
}

impl FromRef<TestState> for assay_auth::state::AdminApiKeys {
    fn from_ref(_: &TestState) -> Self {
        assay_auth::state::AdminApiKeys::from_keys([ADMIN_KEY])
    }
}

pub struct Reply {
    pub status: StatusCode,
    pub body: Value,
}

pub enum Auth<'a> {
    None,
    Session(&'a str),
    Bearer(&'a str),
}

pub struct Lab {
    pub app: Router,
    pub ctx: AuthCtx,
    /// Unmigrated and unused when the lab runs on Postgres.
    pub pool: SqlitePool,
    #[cfg(feature = "backend-postgres")]
    pub pg: Option<crate::common::PgDb>,
}

pub struct Agent {
    pub id: String,
    pub did: String,
    pub key: SigningKey,
}

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

pub fn b64(bytes: &[u8]) -> String {
    data_encoding::BASE64URL_NOPAD.encode(bytes)
}

pub fn public(key: &SigningKey) -> String {
    b64(&key.verifying_key().to_bytes())
}

pub fn sign(key: &SigningKey, statement: &str) -> String {
    b64(&key.sign(statement.as_bytes()).to_bytes())
}

pub fn did_parts(did: &str) -> (String, String) {
    let parts: Vec<&str> = did.split(':').collect();
    (parts[3].to_string(), parts[4].to_string())
}

pub async fn add_user(users: &dyn UserStore, sessions: &dyn SessionStore, id: &str) {
    users
        .create_user(&User {
            id: id.to_string(),
            email: Some(format!("{id}@example.com")),
            email_verified: true,
            display_name: Some(id.to_string()),
            created_at: 1.0,
            did_slug: None,
        })
        .await
        .unwrap();
    let t = now() as f64;
    sessions
        .create(&Session {
            id: format!("sess_{id}"),
            user_id: id.to_string(),
            csrf_token: format!("csrf_{id}"),
            created_at: t,
            expires_at: t + 3600.0,
            ip_hash: None,
            user_agent_hash: None,
        })
        .await
        .unwrap();
}

pub async fn lab() -> Lab {
    let pool = crate::common::setup_sqlite().await;
    let jwt = JwtConfig::new(
        "https://auth.example.com".to_string(),
        vec!["engine".to_string()],
    );
    jwt.set_active(generate_ephemeral_ed25519("k1").unwrap(), Vec::new());
    let users = Arc::new(SqliteUserStore::new(pool.clone()));
    let sessions = Arc::new(SqliteSessionStore::new(pool.clone()));
    add_user(users.as_ref(), sessions.as_ref(), OWNER).await;
    add_user(users.as_ref(), sessions.as_ref(), STRANGER).await;
    let ctx = AuthCtx::new(users, sessions)
        .with_jwt(jwt)
        .with_agent_identity(Arc::new(SqliteAgentIdentityStore::new(pool.clone())));
    let app = Router::new()
        .nest("/api", assay_auth::agent_identity::router::<TestState>())
        .nest("/api", assay_auth::session::router::<TestState>())
        .nest(
            "/pub",
            assay_auth::agent_identity::publisher_router::<TestState>(),
        )
        .with_state(TestState { auth: ctx.clone() });
    Lab {
        app,
        ctx,
        pool,
        #[cfg(feature = "backend-postgres")]
        pg: None,
    }
}

impl Lab {
    /// Run `sql`, with `?` placeholders bound to `binds`, on the lab's
    /// database whichever backend it is.
    pub async fn exec(&self, sql: &str, binds: &[&str]) {
        #[cfg(feature = "backend-postgres")]
        if let Some(db) = &self.pg {
            let numbered = numbered(sql);
            let mut q = sqlx::query(&numbered);
            for b in binds {
                q = q.bind(*b);
            }
            q.execute(&db.pool).await.unwrap();
            return;
        }
        let mut q = sqlx::query(sql);
        for b in binds {
            q = q.bind(*b);
        }
        q.execute(&self.pool).await.unwrap();
    }

    /// The first column of every row `sql` returns, read as text, with
    /// `?` placeholders bound to `binds`, whichever backend the lab is.
    pub async fn texts(&self, sql: &str, binds: &[&str]) -> Vec<String> {
        #[cfg(feature = "backend-postgres")]
        if let Some(db) = &self.pg {
            let numbered = numbered(sql);
            let mut q = sqlx::query_scalar(&numbered);
            for b in binds {
                q = q.bind(*b);
            }
            return q.fetch_all(&db.pool).await.unwrap();
        }
        let mut q = sqlx::query_scalar(sql);
        for b in binds {
            q = q.bind(*b);
        }
        q.fetch_all(&self.pool).await.unwrap()
    }

    /// Re-run the auth migrations on the lab's database.
    pub async fn migrate(&self) {
        #[cfg(feature = "backend-postgres")]
        if let Some(db) = &self.pg {
            assay_auth::schema::migrate_postgres(&db.pool)
                .await
                .unwrap();
            return;
        }
        assay_auth::schema::migrate_sqlite(&self.pool)
            .await
            .unwrap();
    }

    /// Drop the lab's Postgres database, if it has one.
    pub async fn finish(self) {
        #[cfg(feature = "backend-postgres")]
        if let Some(db) = &self.pg {
            db.drop_database().await;
        }
    }

    pub async fn call(
        &self,
        method: &str,
        uri: &str,
        auth: Auth<'_>,
        body: Option<Value>,
    ) -> Reply {
        self.call_in(method, uri, auth, None, body).await
    }

    /// [`Lab::call`] naming the Org with the tenant header.
    pub async fn call_in(
        &self,
        method: &str,
        uri: &str,
        auth: Auth<'_>,
        org: Option<&str>,
        body: Option<Value>,
    ) -> Reply {
        let mut req = Request::builder().method(method).uri(uri);
        if let Some(org) = org {
            req = req.header("x-agentid-tenant", org);
        }
        match auth {
            Auth::None => {}
            Auth::Session(user) => {
                req = req.header(header::COOKIE, format!("assay_session=sess_{user}"));
            }
            Auth::Bearer(token) => {
                req = req.header(header::AUTHORIZATION, format!("Bearer {token}"));
            }
        }
        let req = match body {
            Some(b) => req
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(b.to_string())),
            None => req.body(Body::empty()),
        }
        .unwrap();
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        Reply { status, body }
    }

    pub async fn agent(&self, tenant: &str, name: &str, seed: u8) -> Agent {
        let bp = self
            .call(
                "POST",
                "/api/agent-blueprints",
                Auth::Session(tenant),
                Some(json!({
                    "display_name": name, "harness": "claude-code", "transport": "mcp",
                    "grants": ["mail:send"],
                })),
            )
            .await;
        assert_eq!(bp.status, StatusCode::CREATED);
        let key = SigningKey::from_bytes(&[seed; 32]);
        let inst = self
            .call(
                "POST",
                &format!(
                    "/api/agent-blueprints/{}/instances",
                    bp.body["id"].as_str().unwrap()
                ),
                Auth::Session(tenant),
                Some(json!({ "display_name": name, "public_key": public(&key) })),
            )
            .await;
        assert_eq!(inst.status, StatusCode::CREATED);
        Agent {
            id: inst.body["id"].as_str().unwrap().to_string(),
            did: inst.body["did"].as_str().unwrap().to_string(),
            key,
        }
    }

    pub async fn exchange(&self, did: &str, key: &SigningKey) -> Reply {
        let statement = format!("neutronid-token-exchange/v1\n{did}\n{}", now() + 120);
        self.call(
            "POST",
            "/api/agent-token",
            Auth::None,
            Some(json!({ "did": did, "statement": statement, "signature": sign(key, &statement) })),
        )
        .await
    }

    pub async fn token(&self, did: &str, key: &SigningKey) -> String {
        let r = self.exchange(did, key).await;
        assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
        r.body["access_token"].as_str().unwrap().to_string()
    }

    pub async fn rotate(
        &self,
        did: &str,
        old_key_id: &str,
        old: &SigningKey,
        new: &SigningKey,
    ) -> Reply {
        let statement = format!(
            "agentid-key-rotation/v1\n{did}\n{old_key_id}\n{}\n{}",
            public(new),
            now() + 120
        );
        self.call(
            "POST",
            "/api/agent-key-rotation",
            Auth::None,
            Some(json!({
                "did": did, "statement": statement,
                "signature": sign(old, &statement), "new_key_signature": sign(new, &statement),
                "runtime": "codex",
            })),
        )
        .await
    }

    pub async fn issue_code(&self, owner: &str, instance: &str, body: Value) -> Reply {
        self.call(
            "POST",
            &format!("/api/agent-instances/{instance}/reenrol-code"),
            Auth::Session(owner),
            Some(body),
        )
        .await
    }

    pub async fn reenrol(&self, did: &str, code: &str, key: &SigningKey) -> Reply {
        let statement = format!(
            "agentid-reenrol/v1\n{did}\n{}\n{}",
            public(key),
            now() + 120
        );
        self.call(
            "POST",
            "/api/agent-reenrol",
            Auth::None,
            Some(json!({
                "did": did, "code": code, "public_key": public(key),
                "statement": statement, "signature": sign(key, &statement),
            })),
        )
        .await
    }

    pub async fn revoke(&self, owner: &str, instance: &str, key_id: &str) -> StatusCode {
        self.call(
            "POST",
            &format!("/api/agent-instances/{instance}/keys/{key_id}/revoke"),
            Auth::Session(owner),
            None,
        )
        .await
        .status
    }

    /// An engine-protected route that accepts agent machine tokens:
    /// 200 for the service's own live token, 401/403 otherwise.
    pub async fn gate(&self, agent: &Agent, token: &str) -> StatusCode {
        let (tenant, slug) = did_parts(&agent.did);
        self.call(
            "GET",
            &format!("/api/services/{tenant}/{slug}/entitlements"),
            Auth::Bearer(token),
            None,
        )
        .await
        .status
    }
}

#[cfg(feature = "backend-postgres")]
fn numbered(sql: &str) -> String {
    let mut out = String::new();
    for (n, part) in sql.split('?').enumerate() {
        if n > 0 {
            out.push_str(&format!("${n}"));
        }
        out.push_str(part);
    }
    out
}

pub fn active_key_ids(record: &Value) -> Vec<String> {
    record["keys"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|k| k["status"] == "active")
        .map(|k| k["key_id"].as_str().unwrap().to_string())
        .collect()
}
