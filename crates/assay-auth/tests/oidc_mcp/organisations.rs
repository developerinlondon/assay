use super::*;
use assay_auth::console::orgs::{Org, OrgStore, org_did};

async fn setup() -> Harness {
    harness_opts(
        true,
        HashMap::new(),
        Opts {
            organisation_only: true,
            ..Opts::default()
        },
    )
    .await
}

async fn create(h: &Harness, id: &str, name: &str) {
    let org = Org {
        tenant_id: id.into(),
        name: name.into(),
        did: org_did(id),
        created_at: 1.0,
    };
    h.ctx
        .console
        .as_ref()
        .unwrap()
        .create_org(&org, &h.user_id)
        .await
        .unwrap();
}

fn field<'a>(page: &'a Reply, name: &str) -> &'a str {
    page.body
        .split_once(&format!(r#"name="{name}" value=""#))
        .unwrap_or_else(|| panic!("missing {name}"))
        .1
        .split('"')
        .next()
        .unwrap()
}

async fn browser(h: &Harness) -> Reply {
    let client = h.register_client().await;
    h.get(&h.authorize_url(&client, ""), &h.session_cookie())
        .await
}

async fn post(h: &Harness, page: &Reply, decision: &str, org: Option<&str>) -> Reply {
    let mut fields = vec![
        ("csrf_token", h.csrf.as_str()),
        ("decision", decision),
        ("request_binding", field(page, "request_binding")),
        ("resume", field(page, "resume")),
    ];
    if let Some(org) = org {
        fields.push(("org", org));
    }
    if page.body.contains("org_binding") {
        fields.push(("org_binding", field(page, "org_binding")));
        fields.push(("agent", "new"));
        fields.push(("agent_name", "Example helper"));
    }
    h.post_form("/auth/authorize/agent", &h.session_cookie(), &fields)
        .await
}

#[tokio::test]
async fn missing_or_insufficient_membership_has_no_account_fallback() {
    let h = setup().await;
    let page = browser(&h).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN);
    assert!(page.body.contains("Create an organisation"));
    create(&h, "org_read", "Read only").await;
    h.ctx
        .console
        .as_ref()
        .unwrap()
        .put_member("org_read", &h.user_id, "viewer", 2.0)
        .await
        .unwrap();
    assert_eq!(browser(&h).await.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn selected_organisation_alone_can_supply_and_receive_agents() {
    let h = setup().await;
    create(&h, "org_one", "Research & Design").await;
    let one = browser(&h).await;
    assert!(one.body.contains("Research &amp; Design"));
    assert_eq!(field(&one, "org"), "org_one");
    let done = post(&h, &one, "allow", Some("org_one")).await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    assert!(done.query().contains_key("code"));
    let agents = h.ctx.agent_identity.as_ref().unwrap();
    assert_eq!(
        agents.list_instances("org_one", None).await.unwrap().len(),
        1
    );
    assert!(
        agents
            .list_instances(&h.user_id, None)
            .await
            .unwrap()
            .is_empty()
    );

    create(&h, "org_two", "Operations").await;
    let page = browser(&h).await;
    assert!(page.body.contains("Choose an organisation"));
    assert!(!page.body.contains("Example helper"));
    assert!(!page.body.contains("Approve and connect"));
    assert!(!page.body.contains(&h.user_id));
    for (org, status) in [
        (None, StatusCode::BAD_REQUEST),
        (Some(h.user_id.as_str()), StatusCode::FORBIDDEN),
        (Some("org_foreign"), StatusCode::FORBIDDEN),
    ] {
        assert_eq!(post(&h, &page, "choose_org", org).await.status, status);
    }
    let first = post(&h, &page, "choose_org", Some("org_one")).await;
    assert!(first.body.contains("Example helper"));
    let second = post(&h, &page, "choose_org", Some("org_two")).await;
    assert!(second.body.contains("Operations"));
    assert!(!second.body.contains("Example helper"));
    assert_eq!(
        post(&h, &second, "allow", None).await.status,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        post(&h, &second, "allow", Some("org_one")).await.status,
        StatusCode::BAD_REQUEST
    );
    h.ctx
        .console
        .as_ref()
        .unwrap()
        .delete_member("org_two", &h.user_id)
        .await
        .unwrap();
    assert_eq!(
        post(&h, &second, "allow", Some("org_two")).await.status,
        StatusCode::FORBIDDEN
    );
    assert!(
        agents
            .list_instances("org_two", None)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn device_selection_keeps_the_grant_pending_until_approval() {
    let h = setup().await;
    create(&h, "org_one", "Design").await;
    create(&h, "org_two", "Operations").await;
    let id = h.register_client().await;
    let start = h
        .post_form(
            "/auth/device_authorization",
            "",
            &[("client_id", &id), ("resource", RESOURCE)],
        )
        .await;
    let user_code = start.json()["user_code"].as_str().unwrap().to_string();
    let cookie = h.session_cookie();
    let pick = h
        .get(&format!("/auth/device?user_code={user_code}"), &cookie)
        .await;
    assert!(pick.body.contains("Choose an organisation"));
    let mut form = vec![
        ("csrf_token", h.csrf.as_str()),
        ("user_code", user_code.as_str()),
        ("org", "org_two"),
        ("decision", "choose_org"),
    ];
    let page = h.post_form("/auth/device", &cookie, &form).await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(field(&page, "org"), "org_two");
    form.pop();
    form.extend([
        ("decision", "allow"),
        ("org_binding", field(&page, "org_binding")),
        ("agent", "new"),
        ("agent_name", "Device helper"),
    ]);
    let done = h.post_form("/auth/device", &cookie, &form).await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.body);
    let agents = h.ctx.agent_identity.as_ref().unwrap();
    assert_eq!(
        agents.list_instances("org_two", None).await.unwrap().len(),
        1
    );
    assert!(
        agents
            .list_instances(&h.user_id, None)
            .await
            .unwrap()
            .is_empty()
    );
}
