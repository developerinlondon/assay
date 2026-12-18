//! An upstream sign-in that ends in an error reaches the login form with a
//! plain message and a logged reference, instead of a blank form.

use axum::http::StatusCode;
use url::Url;

use assay_auth::oidc_provider::types::OidcClient;

use super::callback::{Harness, Idp, get, harness_cfg, sign_in};

const AUTHORIZE: &str = "/auth/authorize?client_id=app-1&response_type=code\
    &redirect_uri=https%3A%2F%2Fapp.example.com%2Fcb&scope=openid&state=xyz\
    &code_challenge=E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM&code_challenge_method=S256";

async fn invite_only(idp: &Idp) -> Harness {
    let h = harness_cfg(idp, true, true, true).await;
    let mut client = OidcClient::new("app-1", "App", 0.0);
    client.redirect_uris = vec!["https://app.example.com/cb".into()];
    h.ctx
        .oidc_provider
        .as_ref()
        .unwrap()
        .clients
        .create(&client)
        .await
        .unwrap();
    h
}

fn params(location: &str) -> std::collections::HashMap<String, String> {
    Url::parse(&format!("https://auth.example.com{location}"))
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect()
}

#[tokio::test]
async fn an_uninvited_google_sign_in_reaches_the_login_form_with_a_reference() {
    let idp = Idp::start().await;
    let h = invite_only(&idp).await;
    let (logs, _guard) = super::logs::capture();
    let claims = serde_json::json!({"sub": "g-9", "email": "new@example.com",
                                    "email_verified": true, "name": "New"});

    let callback = sign_in(&h.app, &idp, AUTHORIZE, claims).await;
    assert_eq!(callback.status, StatusCode::SEE_OTHER, "{}", callback.body);
    let authorize = get(&h.app, &callback.location(), None).await;
    assert_eq!(
        authorize.status,
        StatusCode::SEE_OTHER,
        "{}",
        authorize.body
    );

    let login = authorize.location();
    assert!(login.starts_with("/auth/login?"), "{login}");
    let q = params(&login);
    assert_eq!(
        q.get("error").map(String::as_str),
        Some("invite_required"),
        "{login}"
    );
    let reference = q
        .get("error_reference")
        .expect("reference on the login url");
    let logged = logs.text();
    assert!(
        logged.contains(reference.as_str()) && logged.contains("invite_required"),
        "{logged}"
    );
    assert!(
        logged.contains("WARN") || logged.contains("ERROR"),
        "{logged}"
    );
}

#[tokio::test]
async fn a_repeated_or_malformed_error_key_never_makes_authorize_answer_400() {
    let idp = Idp::start().await;
    let h = invite_only(&idp).await;
    for extra in [
        "&error=a&error=b",
        "&error_reference=ab&error_reference=cd",
        "&error=%FF%FE&error_reference=%",
    ] {
        let reply = get(&h.app, &format!("{AUTHORIZE}{extra}"), None).await;
        assert_eq!(
            reply.status,
            StatusCode::SEE_OTHER,
            "{extra}: {}",
            reply.body
        );
        assert!(reply.location().starts_with("/auth/login?"), "{extra}");
    }
}
