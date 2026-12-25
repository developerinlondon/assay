use assay_auth::store::{Session, SessionStore, User, UserStore};

pub const OWNER: &str = "usr_owner01";

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

pub async fn add_user(users: &dyn UserStore, sessions: &dyn SessionStore, id: &str) {
    users
        .create_user(&User {
            id: id.to_string(),
            email: Some(format!("{id}@example.com")),
            email_verified: true,
            display_name: Some(id.to_string()),
            created_at: 1.0,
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
