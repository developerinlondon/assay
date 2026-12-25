//! Signing in to an app as one Org: the user picks exactly one of their
//! own Orgs at consent, and the code, tokens and userinfo carry that Org
//! alone, re-checked against the user's memberships at every mint.

use std::net::SocketAddr;

use assay_auth::console::tenancy_store::TenantState;
use assay_auth::oidc_provider::types::{OidcClient, TokenAuthMethod};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode, header};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tower::ServiceExt;

use super::harness::claims;
use super::lab::{ADMIN_KEY, Lab, OWNER, STRANGER, TestState};
use super::org_screens::add_service;
use super::orgs::{create, join_org};
use super::{THIRD, with_third_on};

const CB: &str = "https://app.example.com/callback";
const VERIFIER: &str = "verifier-verifier-verifier-verifier-verifier-0123";

struct Rig {
    l: Lab,
    spec: Router,
}

struct Page {
    status: StatusCode,
    location: Option<String>,
    resume: Option<String>,
    body: String,
}

async fn rig(pg: bool) -> Option<Rig> {
    let l = with_third_on(pg).await?;
    let mut client = OidcClient::new("example-app", "Example App", 1.0);
    client.redirect_uris = vec![CB.to_string()];
    client.token_endpoint_auth_method = TokenAuthMethod::None;
    let provider = l.ctx.oidc_provider.as_ref().unwrap();
    provider.clients.create(&client).await.unwrap();
    let spec = Router::new()
        .merge(assay_auth::oidc_provider::spec_router::<TestState>())
        .merge(assay_auth::oidc_provider::admin_router::<TestState>())
        .with_state(TestState {
            auth: l.ctx.clone(),
        });
    Some(Rig { l, spec })
}

#[tokio::test]
async fn organisation_only_sign_in_requires_a_choice_even_after_granting_one_org() {
    let mut r = rig(false).await.unwrap();
    r.spec = Router::new()
        .merge(assay_auth::oidc_provider::spec_router::<TestState>())
        .with_state(TestState {
            auth: r.l.ctx.clone().with_organisation_only(true),
        });
    assert_eq!(
        authorize(&r, OWNER, "", true).await.status,
        StatusCode::FORBIDDEN
    );
    let first = create(&r.l, OWNER, "Acme").await;
    sign_in_as(&r, OWNER, &first, "").await;
    create(&r.l, OWNER, "Beta").await;
    let page = authorize(&r, OWNER, "", true).await;
    assert_eq!(page.status, StatusCode::OK);
    let body: Value = serde_json::from_str(&page.body).unwrap();
    assert!(body["default_org"].is_null());
    assert_eq!(body["orgs"].as_array().unwrap().len(), 2);
    let forged = decide(&r, OWNER, &page, Some(OWNER), "allow").await;
    assert_eq!(forged.status, StatusCode::FORBIDDEN);
}

async fn send(r: &Rig, mut req: Request<Body>) -> Page {
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40_000))));
    let resp = r.spec.clone().oneshot(req).await.unwrap();
    let header = |name| {
        resp.headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };
    let location = header(header::LOCATION);
    let resume = resp
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(|v| v.split(';').next().filter(|c| c.contains("resume")))
        .map(str::to_string);
    let status = resp.status();
    let body = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    Page {
        status,
        location,
        resume,
        body: String::from_utf8_lossy(&body).into_owned(),
    }
}

async fn authorize(r: &Rig, user: &str, extra: &str, json: bool) -> Page {
    let challenge = data_encoding::BASE64URL_NOPAD.encode(&Sha256::digest(VERIFIER.as_bytes()));
    let uri = format!(
        "/authorize?response_type=code&client_id=example-app&redirect_uri={CB}\
         &scope=openid%20org&state=st1&code_challenge={challenge}&code_challenge_method=S256{extra}"
    );
    let mut req = Request::get(uri).header(header::COOKIE, format!("assay_session=sess_{user}"));
    if json {
        req = req.header(header::ACCEPT, "application/json");
    }
    send(r, req.body(Body::empty()).unwrap()).await
}

async fn decide(r: &Rig, user: &str, page: &Page, org: Option<&str>, decision: &str) -> Page {
    let resume = page.resume.clone().expect("resume cookie");
    let token = resume.split_once('=').unwrap().1.to_string();
    let csrf = format!("csrf_{user}");
    let mut pairs = vec![
        ("csrf_token", csrf.as_str()),
        ("resume_token", token.as_str()),
        ("decision", decision),
    ];
    if let Some(o) = org {
        pairs.push(("org", o));
    }
    let form = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs)
        .finish();
    let req = Request::post("/authorize/consent")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(
            header::COOKIE,
            format!("assay_session=sess_{user}; {resume}"),
        )
        .body(Body::from(form))
        .unwrap();
    send(r, req).await
}

fn code_of(page: &Page) -> String {
    let loc = page.location.as_deref().expect("redirect");
    let url = url::Url::parse(loc).unwrap();
    url.query_pairs()
        .find(|(k, _)| k == "code")
        .map(|(_, v)| v.into_owned())
        .unwrap_or_else(|| panic!("no code in {loc}"))
}

async fn token(r: &Rig, pairs: &[(&str, &str)]) -> (StatusCode, Value) {
    let form = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs)
        .finish();
    let req = Request::post("/token")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(form))
        .unwrap();
    let p = send(r, req).await;
    (
        p.status,
        serde_json::from_str(&p.body).unwrap_or(Value::Null),
    )
}

async fn exchange(r: &Rig, code: &str) -> Value {
    let (status, body) = token(
        r,
        &[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", CB),
            ("client_id", "example-app"),
            ("code_verifier", VERIFIER),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

async fn refresh(r: &Rig, rt: &str) -> (StatusCode, Value) {
    token(
        r,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", rt),
            ("client_id", "example-app"),
        ],
    )
    .await
}

async fn userinfo(r: &Rig, at: &str) -> (StatusCode, Value) {
    let req = Request::get("/userinfo")
        .header(header::AUTHORIZATION, format!("Bearer {at}"))
        .body(Body::empty())
        .unwrap();
    let p = send(r, req).await;
    (
        p.status,
        serde_json::from_str(&p.body).unwrap_or(Value::Null),
    )
}

/// Sign `user` in as `org` through the picker and return the token set.
async fn sign_in_as(r: &Rig, user: &str, org: &str, extra: &str) -> Value {
    let page = authorize(r, user, extra, false).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let done = decide(r, user, &page, Some(org), "allow").await;
    assert!(
        done.status.is_redirection(),
        "{} {}",
        done.status,
        done.body
    );
    exchange(r, &code_of(&done)).await
}

fn str_of<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str()
        .unwrap_or_else(|| panic!("{k} missing in {v}"))
}

async fn picking_one_org_binds_every_token_to_it(pg: bool) {
    let Some(r) = rig(pg).await else {
        return;
    };
    let acme = create(&r.l, OWNER, "Acme").await;
    let gamma = create(&r.l, OWNER, "Gamma").await;
    let beta = create(&r.l, STRANGER, "Beta").await;

    let listed = authorize(&r, OWNER, "", true).await;
    assert_eq!(listed.status, StatusCode::OK, "{}", listed.body);
    let listed: Value = serde_json::from_str(&listed.body).unwrap();
    let ids: Vec<&str> = listed["orgs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| str_of(o, "id"))
        .collect();
    assert_eq!(ids, [OWNER, acme.as_str(), gamma.as_str()]);
    assert!(
        !listed.to_string().contains(&beta),
        "only the user's own Orgs"
    );
    let acme_row = &listed["orgs"][1];
    assert_eq!(str_of(acme_row, "name"), "Acme");
    assert_eq!(str_of(acme_row, "role"), "owner");
    let acme_did = str_of(acme_row, "did").to_string();
    assert_eq!(str_of(&listed, "default_org"), OWNER);

    let html = authorize(&r, OWNER, "", false).await;
    assert!(html.body.contains(r#"name="org" value=""#), "{}", html.body);
    assert!(
        html.body
            .contains("Only the organisation you select is shared with Example App.")
    );
    assert!(html.body.contains("Selected organisation"));
    assert!(!html.body.contains("choosing Allow also subscribes"));

    let tokens = sign_in_as(&r, OWNER, &acme, "").await;
    for kind in ["id_token", "access_token"] {
        let c = claims(str_of(&tokens, kind));
        assert_eq!(str_of(&c, "sub"), OWNER, "{kind}: sub is unchanged");
        assert_eq!(str_of(&c, "org_id"), acme, "{kind}");
        assert_eq!(str_of(&c, "org_did"), acme_did, "{kind}");
        assert_eq!(str_of(&c, "org_role"), "owner", "{kind}");
        let raw = c.to_string();
        assert!(
            !raw.contains(&gamma) && !raw.contains("Gamma") && !raw.contains(&beta),
            "{kind} names no other Org: {raw}"
        );
    }
    let (status, info) = userinfo(&r, str_of(&tokens, "access_token")).await;
    assert_eq!(status, StatusCode::OK, "{info}");
    assert_eq!(str_of(&info, "org_id"), acme);
    assert_eq!(str_of(&info, "org_role"), "owner");
    assert!(!info.to_string().contains(&gamma), "{info}");

    let (status, renewed) = refresh(&r, str_of(&tokens, "refresh_token")).await;
    assert_eq!(status, StatusCode::OK, "{renewed}");
    for kind in ["id_token", "access_token"] {
        let c = claims(str_of(&renewed, kind));
        assert_eq!(str_of(&c, "org_id"), acme, "refresh keeps the Org");
        assert!(!c.to_string().contains(&gamma));
    }
    let (status, again) = refresh(&r, str_of(&renewed, "refresh_token")).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(
        str_of(&claims(str_of(&again, "access_token")), "org_id"),
        acme
    );
    r.l.finish().await;
}

#[tokio::test]
async fn picking_one_org_binds_every_token_to_it_sqlite() {
    picking_one_org_binds_every_token_to_it(false).await;
}

#[tokio::test]
async fn picking_one_org_binds_every_token_to_it_pg() {
    picking_one_org_binds_every_token_to_it(true).await;
}

async fn an_org_the_user_is_not_in_is_refused(pg: bool) {
    let Some(r) = rig(pg).await else {
        return;
    };
    create(&r.l, OWNER, "Acme").await;
    let beta = create(&r.l, STRANGER, "Beta").await;

    let page = authorize(&r, OWNER, "", false).await;
    let forged = decide(&r, OWNER, &page, Some(&beta), "allow").await;
    assert_eq!(forged.status, StatusCode::FORBIDDEN, "{}", forged.body);
    assert!(forged.location.is_none(), "no code is issued");

    let page = authorize(&r, OWNER, "", false).await;
    let none = decide(&r, OWNER, &page, None, "allow").await;
    assert_eq!(
        none.status,
        StatusCode::BAD_REQUEST,
        "an Org must be picked"
    );
    assert!(none.location.is_none());

    let page = authorize(&r, OWNER, "", false).await;
    let denied = decide(&r, OWNER, &page, None, "deny").await;
    let loc = denied.location.expect("deny redirects");
    assert!(loc.contains("error=access_denied"), "{loc}");
    r.l.finish().await;
}

#[tokio::test]
async fn an_org_the_user_is_not_in_is_refused_sqlite() {
    an_org_the_user_is_not_in_is_refused(false).await;
}

#[tokio::test]
async fn an_org_the_user_is_not_in_is_refused_pg() {
    an_org_the_user_is_not_in_is_refused(true).await;
}

async fn leaving_the_org_ends_the_binding(pg: bool) {
    let Some(r) = rig(pg).await else {
        return;
    };
    let acme = create(&r.l, OWNER, "Acme").await;
    join_org(&r.l, OWNER, &acme, STRANGER, "member").await;
    let tokens = sign_in_as(&r, STRANGER, &acme, "").await;
    assert_eq!(
        str_of(&claims(str_of(&tokens, "id_token")), "org_role"),
        "member"
    );

    for sql in [
        "DELETE FROM auth.tenant_members WHERE tenant_id = ? AND user_id = ?",
        "DELETE FROM auth.authz_grants WHERE org = ? AND principal = ?",
    ] {
        r.l.exec(sql, &[&acme, STRANGER]).await;
    }
    let (status, _) = userinfo(&r, str_of(&tokens, "access_token")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "userinfo re-checks");
    let (status, body) = refresh(&r, str_of(&tokens, "refresh_token")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(str_of(&body, "error"), "invalid_grant");
    r.l.finish().await;
}

#[tokio::test]
async fn leaving_the_org_ends_the_binding_sqlite() {
    leaving_the_org_ends_the_binding(false).await;
}

#[tokio::test]
async fn leaving_the_org_ends_the_binding_pg() {
    leaving_the_org_ends_the_binding(true).await;
}

async fn consent_is_remembered_per_org(pg: bool) {
    let Some(r) = rig(pg).await else {
        return;
    };
    let acme = create(&r.l, OWNER, "Acme").await;
    let gamma = create(&r.l, OWNER, "Gamma").await;
    sign_in_as(&r, OWNER, &acme, "").await;

    let again = authorize(&r, OWNER, "", false).await;
    assert!(again.status.is_redirection(), "remembered: {}", again.body);
    let tokens = exchange(&r, &code_of(&again)).await;
    assert_eq!(
        str_of(&claims(str_of(&tokens, "access_token")), "org_id"),
        acme
    );

    // A login redirect must still let the owner switch away from the remembered org.
    let login = authorize(&r, "expired", "&prompt=select_account", false).await;
    let base = url::Url::parse("https://id.example.test").unwrap();
    let redirect = base.join(login.location.as_deref().unwrap()).unwrap();
    assert_eq!(redirect.path(), "/auth/login");
    let (_, resume) = redirect
        .query_pairs()
        .find(|(k, _)| k == "return_to")
        .unwrap();
    let resume = base.join(&resume).unwrap();
    let request = Request::get(&resume[url::Position::BeforePath..])
        .header(header::COOKIE, format!("assay_session=sess_{OWNER}"))
        .header(header::ACCEPT, "application/json")
        .body(Body::empty())
        .unwrap();
    let choose = send(&r, request).await;
    assert_eq!(
        choose.status,
        StatusCode::OK,
        "select_account shows the picker"
    );
    let listed: Value = serde_json::from_str(&choose.body).unwrap();
    assert_eq!(
        str_of(&listed, "default_org"),
        acme,
        "last pick preselected"
    );

    let tokens = sign_in_as(&r, OWNER, &gamma, "&prompt=select_account").await;
    assert_eq!(
        str_of(&claims(str_of(&tokens, "access_token")), "org_id"),
        gamma
    );
    let again = authorize(&r, OWNER, "", false).await;
    assert!(again.status.is_redirection());
    let tokens = exchange(&r, &code_of(&again)).await;
    assert_eq!(
        str_of(&claims(str_of(&tokens, "access_token")), "org_id"),
        gamma,
        "the latest Org consented to is reused"
    );

    r.l.exec(
        "DELETE FROM auth.oidc_org_consents WHERE org_id = ?",
        &[&gamma],
    )
    .await;
    let after = authorize(&r, OWNER, "", false).await;
    assert!(after.status.is_redirection(), "{}", after.body);
    let tokens = exchange(&r, &code_of(&after)).await;
    assert_eq!(
        str_of(&claims(str_of(&tokens, "access_token")), "org_id"),
        acme,
        "Acme's consent stands alone and never stood for Gamma"
    );
    r.l.finish().await;
}

#[tokio::test]
async fn consent_is_remembered_per_org_sqlite() {
    consent_is_remembered_per_org(false).await;
}

#[tokio::test]
async fn consent_is_remembered_per_org_pg() {
    consent_is_remembered_per_org(true).await;
}

async fn one_org_is_shown_and_none_is_an_error(pg: bool) {
    let Some(r) = rig(pg).await else {
        return;
    };
    let page = authorize(&r, THIRD, "", false).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("Signing in as"), "{}", page.body);
    assert!(
        page.body
            .contains(&format!(r#"name="org" value="{THIRD}" checked"#)),
        "the only Org is shown, selected"
    );

    let console = r.l.ctx.console.as_ref().unwrap();
    console
        .put_tenant_state(&TenantState {
            tenant_id: THIRD.to_string(),
            status: "deleted".to_string(),
            delete_after: None,
            requested_by: THIRD.to_string(),
            updated_at: 1.0,
        })
        .await
        .unwrap();
    let page = authorize(&r, THIRD, "", false).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN);
    assert!(page.body.contains("No Org to sign in as"), "{}", page.body);
    let page = authorize(&r, THIRD, "", true).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN);
    let body: Value = serde_json::from_str(&page.body).unwrap();
    assert_eq!(str_of(&body, "error"), "no_orgs");
    let back = decide(&r, THIRD, &page, None, "deny").await;
    assert!(back.location.unwrap().contains("error=access_denied"));
    r.l.finish().await;
}

#[tokio::test]
async fn one_org_is_shown_and_none_is_an_error_sqlite() {
    one_org_is_shown_and_none_is_an_error(false).await;
}

#[tokio::test]
async fn one_org_is_shown_and_none_is_an_error_pg() {
    one_org_is_shown_and_none_is_an_error(true).await;
}

async fn link_service(r: &Rig, tenant: &str, slug: &str) -> StatusCode {
    let body = serde_json::json!({ "org_id": tenant, "slug": slug }).to_string();
    let req = Request::put("/admin/oidc/clients/example-app/service")
        .header(header::AUTHORIZATION, format!("Bearer {ADMIN_KEY}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();
    send(r, req).await.status
}

async fn subscriptions(r: &Rig, service_did: &str, org: &str) -> Vec<String> {
    let store = r.l.ctx.agent_identity.as_ref().unwrap();
    store
        .list_subscriptions_for_service(service_did, Some(org))
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.status)
        .collect()
}

async fn consent_installs_the_service_with_permission_once(pg: bool) {
    let Some(r) = rig(pg).await else {
        return;
    };
    let maker = create(&r.l, OWNER, "Maker").await;
    let added = add_service(&r.l, OWNER, &maker, "board", 71).await;
    assert_eq!(added.status, StatusCode::CREATED, "{:?}", added.body);
    let did = added.body["did"].as_str().unwrap().to_string();
    assert_eq!(
        link_service(&r, &maker, "nope").await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(link_service(&r, &maker, "board").await, StatusCode::OK);

    let acme = create(&r.l, OWNER, "Acme").await;
    join_org(&r.l, OWNER, &acme, STRANGER, "member").await;
    join_org(&r.l, OWNER, &acme, THIRD, "admin").await;
    let page = authorize(&r, STRANGER, "", false).await;
    assert!(page.body.contains("choosing Allow also subscribes"));
    assert!(page.body.contains("<bdi>board</bdi>"));
    let refused = decide(&r, STRANGER, &page, Some(&acme), "allow").await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    assert!(
        refused.body.contains("Board isn&#39;t on for Acme yet"),
        "{}",
        refused.body
    );
    assert!(subscriptions(&r, &did, &acme).await.is_empty());

    sign_in_as(&r, THIRD, &acme, "").await;
    assert_eq!(subscriptions(&r, &did, &acme).await, ["active"]);
    sign_in_as(&r, THIRD, &acme, "&prompt=consent").await;
    sign_in_as(&r, STRANGER, &acme, "").await;
    assert_eq!(subscriptions(&r, &did, &acme).await, ["active"]);

    revoke_subscriptions(&r, &did, &acme).await;
    let remembered = authorize(&r, STRANGER, "", false).await;
    assert_eq!(
        remembered.status,
        StatusCode::FORBIDDEN,
        "{}",
        remembered.body
    );
    let asked = authorize(&r, THIRD, "", false).await;
    assert_eq!(
        asked.status,
        StatusCode::OK,
        "a remembered admin is asked again"
    );
    sign_in_as(&r, THIRD, &acme, "").await;
    assert_eq!(subscriptions(&r, &did, &acme).await, ["revoked", "active"]);
    let back = authorize(&r, STRANGER, "", false).await;
    assert!(back.status.is_redirection(), "{}", back.body);
    r.l.finish().await;
}

async fn revoke_subscriptions(r: &Rig, service_did: &str, org: &str) {
    let store = r.l.ctx.agent_identity.as_ref().unwrap();
    for s in store
        .list_subscriptions_for_service(service_did, Some(org))
        .await
        .unwrap()
    {
        store
            .set_subscription_status(org, &s.id, "revoked", 2.0)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn consent_installs_the_service_with_permission_once_sqlite() {
    consent_installs_the_service_with_permission_once(false).await;
}

#[tokio::test]
async fn consent_installs_the_service_with_permission_once_pg() {
    consent_installs_the_service_with_permission_once(true).await;
}

async fn two_installs_leave_one_active_subscription(pg: bool) {
    let Some(r) = rig(pg).await else {
        return;
    };
    let (_, did) = linked_board(&r).await;
    let acme = org_with_admin(&r).await;
    let (a, b) = tokio::join!(
        sign_in_as(&r, THIRD, &acme, "&prompt=consent"),
        sign_in_as(&r, THIRD, &acme, "&prompt=consent"),
    );
    drop((a, b));
    assert_eq!(subscriptions(&r, &did, &acme).await, ["active"]);

    let store = r.l.ctx.agent_identity.as_ref().unwrap();
    let mut dup = store
        .list_subscriptions_for_service(&did, Some(&acme))
        .await
        .unwrap()
        .remove(0);
    dup.id = "sub_duplicate".to_string();
    assert!(
        store.create_subscription(&dup).await.is_err(),
        "the store refuses a second live subscription"
    );
    r.l.finish().await;
}

#[tokio::test]
async fn two_installs_leave_one_active_subscription_sqlite() {
    two_installs_leave_one_active_subscription(false).await;
}

#[tokio::test]
async fn two_installs_leave_one_active_subscription_pg() {
    two_installs_leave_one_active_subscription(true).await;
}

async fn linked_board(r: &Rig) -> (String, String) {
    let maker = create(&r.l, OWNER, "Maker").await;
    let added = add_service(&r.l, OWNER, &maker, "board", 71).await;
    assert_eq!(added.status, StatusCode::CREATED, "{:?}", added.body);
    let did = added.body["did"].as_str().unwrap().to_string();
    assert_eq!(link_service(r, &maker, "board").await, StatusCode::OK);
    (maker, did)
}

async fn org_with_admin(r: &Rig) -> String {
    let acme = create(&r.l, OWNER, "Acme").await;
    join_org(&r.l, OWNER, &acme, THIRD, "admin").await;
    acme
}

async fn unpublished_linked_service_refuses_everyone(pg: bool) {
    let Some(r) = rig(pg).await else {
        return;
    };
    let (maker, did) = linked_board(&r).await;
    let acme = org_with_admin(&r).await;
    sign_in_as(&r, THIRD, &acme, "").await;
    assert_eq!(subscriptions(&r, &did, &acme).await, ["active"]);

    let store = r.l.ctx.agent_identity.as_ref().unwrap();
    let inst = store
        .get_instance_by_slug(&maker, "board")
        .await
        .unwrap()
        .expect("linked instance");
    assert!(
        store
            .update_instance(&maker, &inst.id, None, Some("revoked"), None)
            .await
            .unwrap(),
        "instance unpublished"
    );

    // Subscribed admin, remembered grant: the unpublished service refuses
    // before the subscription is even consulted.
    let remembered = authorize(&r, THIRD, "", false).await;
    assert_eq!(
        remembered.status,
        StatusCode::NOT_FOUND,
        "{}",
        remembered.body
    );
    assert!(
        remembered.body.contains("available right now"),
        "{}",
        remembered.body
    );
    // Fresh consent takes the same refusal at approve time.
    let asked = authorize(&r, THIRD, "&prompt=consent", false).await;
    assert_eq!(asked.status, StatusCode::OK, "{}", asked.body);
    let refused = decide(&r, THIRD, &asked, Some(&acme), "allow").await;
    assert_eq!(refused.status, StatusCode::NOT_FOUND, "{}", refused.body);
    assert!(
        refused.body.contains("available right now"),
        "{}",
        refused.body
    );
    r.l.finish().await;
}

#[tokio::test]
async fn unpublished_linked_service_refuses_everyone_sqlite() {
    unpublished_linked_service_refuses_everyone(false).await;
}

#[tokio::test]
async fn unpublished_linked_service_refuses_everyone_pg() {
    unpublished_linked_service_refuses_everyone(true).await;
}

async fn service_link_admin(r: &Rig, method: &str, auth: Option<&str>) -> StatusCode {
    let mut req = Request::builder()
        .method(method)
        .uri("/admin/oidc/clients/example-app/service")
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(a) = auth {
        req = req.header(header::AUTHORIZATION, a);
    }
    let body = serde_json::json!({ "org_id": "t", "slug": "s" }).to_string();
    send(r, req.body(Body::from(body)).unwrap()).await.status
}

async fn service_link_admin_is_operator_only(pg: bool) {
    let Some(r) = rig(pg).await else {
        return;
    };
    for method in ["PUT", "DELETE"] {
        assert_eq!(
            service_link_admin(&r, method, None).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            service_link_admin(&r, method, Some("Bearer not-the-operator-key")).await,
            StatusCode::UNAUTHORIZED
        );
    }
    let maker = create(&r.l, OWNER, "Maker").await;
    add_service(&r.l, OWNER, &maker, "board", 71).await;
    assert_eq!(link_service(&r, &maker, "board").await, StatusCode::OK);
    let provider = r.l.ctx.oidc_provider.as_ref().unwrap();
    assert!(
        provider
            .clients
            .service("example-app")
            .await
            .unwrap()
            .is_some()
    );
    let key = format!("Bearer {ADMIN_KEY}");
    let first = service_link_admin(&r, "DELETE", Some(&key)).await;
    assert!(first.is_success(), "{first}");
    assert!(
        provider
            .clients
            .service("example-app")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        service_link_admin(&r, "DELETE", Some(&key)).await,
        StatusCode::NOT_FOUND
    );
    r.l.finish().await;
}

#[tokio::test]
async fn service_link_admin_is_operator_only_sqlite() {
    service_link_admin_is_operator_only(false).await;
}

#[tokio::test]
async fn service_link_admin_is_operator_only_pg() {
    service_link_admin_is_operator_only(true).await;
}

async fn deleting_a_client_drops_its_service_link(pg: bool) {
    let Some(r) = rig(pg).await else {
        return;
    };
    let maker = create(&r.l, OWNER, "Maker").await;
    add_service(&r.l, OWNER, &maker, "board", 71).await;
    assert_eq!(link_service(&r, &maker, "board").await, StatusCode::OK);
    let provider = r.l.ctx.oidc_provider.as_ref().unwrap();
    let key = format!("Bearer {ADMIN_KEY}");
    let req = Request::delete("/admin/oidc/clients/example-app")
        .header(header::AUTHORIZATION, key)
        .body(Body::empty())
        .unwrap();
    assert!(send(&r, req).await.status.is_success());
    let mut again = OidcClient::new("example-app", "Example App", 1.0);
    again.redirect_uris = vec![CB.to_string()];
    provider.clients.create(&again).await.unwrap();
    assert!(
        provider
            .clients
            .service("example-app")
            .await
            .unwrap()
            .is_none()
    );
    r.l.finish().await;
}

#[tokio::test]
async fn deleting_a_client_drops_its_service_link_sqlite() {
    deleting_a_client_drops_its_service_link(false).await;
}

#[tokio::test]
async fn deleting_a_client_drops_its_service_link_pg() {
    deleting_a_client_drops_its_service_link(true).await;
}
