//! An upstream sign-in that ends in an error reaches the login form with a
//! plain message and a logged reference, instead of a blank form.

use axum::http::StatusCode;

use assay_auth::oidc_provider::types::OidcClient;

use super::callback::{Harness, Idp, get, harness_opts};

const AUTHORIZE: &str = "/auth/authorize?client_id=app-1&response_type=code\
    &redirect_uri=https%3A%2F%2Fapp.example.com%2Fcb&scope=openid&state=xyz\
    &code_challenge=E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM&code_challenge_method=S256";

async fn invite_only(idp: &Idp) -> Harness {
    let h = harness_opts(idp, true, false).await;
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
