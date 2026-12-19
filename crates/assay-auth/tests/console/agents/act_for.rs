//! Who an agent acts for. A service token carries `act_for`, the human who
//! enrolled the agent, when that human also added the key that signed the
//! exchange and owns the agent's tenant with a live account, and
//! `tenant_owner`, an owner of its tenant. A service that serves only owners' agents compares the two, so
//! each must be absent rather than guessed when the engine cannot vouch.
//! Every test runs on SQLite and, when `TEST_DATABASE_URL` is set, on
//! Postgres.

use super::harness::*;
use super::lab::{ADMIN_KEY, Agent, Auth, Lab, OWNER, STRANGER, did_parts, public};
use super::{THIRD, as_in, ask, confirm, join_as, with_third_on};
use axum::http::StatusCode;
use ed25519_dalek::SigningKey;
use serde_json::{Value, json};

async fn agent_in(l: &Lab, user: &str, tenant: &str, name: &str, seed: u8) -> Agent {
    let bp = as_in(
        l,
        user,
        tenant,
        "POST",
        "/api/agent-blueprints",
        Some(json!({ "display_name": name, "harness": "claude-code", "transport": "mcp" })),
    )
    .await;
    assert_eq!(bp.status, StatusCode::CREATED, "{:?}", bp.body);
    let key = SigningKey::from_bytes(&[seed; 32]);
    let inst = as_in(
        l,
        user,
        tenant,
        "POST",
        &format!(
            "/api/agent-blueprints/{}/instances",
            bp.body["id"].as_str().unwrap()
        ),
        Some(json!({ "display_name": name, "public_key": public(&key) })),
    )
    .await;
    assert_eq!(inst.status, StatusCode::CREATED, "{:?}", inst.body);
    Agent {
        id: inst.body["id"].as_str().unwrap().to_string(),
        did: inst.body["did"].as_str().unwrap().to_string(),
        key,
    }
}

async fn enroller(l: &Lab, a: &Agent) -> Option<String> {
    let store = l.ctx.agent_identity.as_ref().unwrap();
    let inst = store.get_instance_by_did(&a.did).await.unwrap().unwrap();
    inst.enrolled_by
}

/// `(act_for, tenant_owner)` of a fresh service token for `a`. Whenever
/// `act_for` is present it is both the enroller and the tenant owner.
async fn who(l: &Lab, svc: &Agent, a: &Agent) -> (Value, Value) {
    let r = mint(l, a, Some(&svc.did), "v2").await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    let c = claims(r.body["access_token"].as_str().unwrap());
    let (act_for, owner) = (c["act_for"].clone(), c["tenant_owner"].clone());
    if !act_for.is_null() {
        assert_eq!(act_for, owner, "act_for is the tenant owner");
        assert_eq!(
            act_for.as_str(),
            enroller(l, a).await.as_deref(),
            "act_for is the enroller"
        );
    }
    (act_for, owner)
}

async fn consumer(l: &Lab, svc: &Agent, a: &Agent) {
    assert_eq!(consume(l, OWNER, svc, a, None).await, StatusCode::CREATED);
}

async fn set_account(l: &Lab, user: &str, status: &str) {
    l.exec(
        "INSERT INTO auth.account_state (user_id, status, delete_after, erase, requested_at, updated_at)
         VALUES (?, ?, NULL, FALSE, 0, 0)",
        &[user, status],
    )
    .await;
}

/// Drop who added each of `a`'s keys, as for keys from before it was
/// recorded.
async fn forget_adders(l: &Lab, a: &Agent) {
    l.exec(
        "UPDATE auth.agent_keys SET added_by = NULL WHERE instance_id = ?",
        &[&a.id],
    )
    .await;
}

async fn forget_enroller(l: &Lab, a: &Agent) {
    l.exec(
        "UPDATE auth.agent_instances SET enrolled_by = NULL WHERE id = ?",
        &[&a.id],
    )
    .await;
}

/// Who added each of `a`'s active keys, by public key.
async fn adders(l: &Lab, a: &Agent) -> Vec<(String, Option<String>)> {
    let store = l.ctx.agent_identity.as_ref().unwrap();
    let mut keys: Vec<_> = store
        .list_keys(&a.id)
        .await
        .unwrap()
        .into_iter()
        .filter(|k| k.is_active())
        .map(|k| (k.public_key, k.added_by))
        .collect();
    keys.sort();
    keys
}

fn holder(a: &Agent, by: &str) -> (String, Option<String>) {
    (public(&a.key), Some(by.to_string()))
}

async fn transfer_to(l: &Lab, user: &str) {
    let token = ask(
        l,
        OWNER,
        "transfer-ownership",
        json!({ "to_user_id": user }),
    )
    .await
    .body["confirm_token"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        confirm(l, OWNER, "transfer-ownership", &token).await,
        StatusCode::OK
    );
}

async fn the_founders_agent_acts_for_the_founder_and_engine_tokens_say_nothing(l: &Lab) {
    let svc = service(l).await;
    let a = l.agent(OWNER, "ada", 1).await;
    consumer(l, &svc, &a).await;
    assert_eq!(who(l, &svc, &a).await, (json!(OWNER), json!(OWNER)));

    let engine = mint(l, &a, None, "v1").await;
    let c = claims(engine.body["access_token"].as_str().unwrap());
    assert!(
        c.get("act_for").is_none() && c.get("tenant_owner").is_none(),
        "engine-audience tokens are unchanged: {c}"
    );
}

async fn an_admins_agent_acts_for_no_one_until_the_admin_owns_the_tenant(l: &Lab) {
    let svc = service(l).await;
    join_as(l, OWNER, STRANGER, "admin").await;
    let founders = l.agent(OWNER, "ada", 1).await;
    let admins = agent_in(l, STRANGER, OWNER, "bob", 2).await;
    consumer(l, &svc, &founders).await;
    consumer(l, &svc, &admins).await;
    assert_eq!(
        who(l, &svc, &admins).await,
        (Value::Null, json!(OWNER)),
        "an admin's agent acts for no one"
    );

    transfer_to(l, STRANGER).await;
    assert_eq!(
        who(l, &svc, &admins).await,
        (json!(STRANGER), json!(STRANGER)),
        "the next token follows the new owner"
    );
    assert_eq!(
        who(l, &svc, &founders).await,
        (Value::Null, json!(STRANGER)),
        "the demoted founder's agent acts for no one"
    );
}

async fn a_removed_members_agent_acts_for_no_one(l: &Lab) {
    let svc = service(l).await;
    join_as(l, OWNER, THIRD, "admin").await;
    let a = agent_in(l, THIRD, OWNER, "cid", 3).await;
    consumer(l, &svc, &a).await;
    let r = l
        .call(
            "DELETE",
            &format!("/api/members/{THIRD}"),
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert!(r.status.is_success(), "{:?}", r.body);
    assert_eq!(who(l, &svc, &a).await, (Value::Null, json!(OWNER)));
}

async fn an_agent_without_an_owner_enroller_names_the_lexically_first_owner(l: &Lab) {
    let svc = service(l).await;
    join_as(l, OWNER, THIRD, "admin").await;
    join_as(l, OWNER, STRANGER, "admin").await;
    for (user, joined) in [(THIRD, 1), (STRANGER, 2)] {
        l.exec(
            &format!(
                "UPDATE auth.tenant_members SET role = 'owner', created_at = {joined}
                 WHERE tenant_id = ? AND user_id = ?"
            ),
            &[OWNER, user],
        )
        .await;
        l.exec(
            "UPDATE auth.authz_grants SET policy = 'role:owner'
             WHERE principal = ? AND scope = 'org/' || ? AND policy LIKE 'role:%'",
            &[user, OWNER],
        )
        .await;
    }
    let a = l.agent(OWNER, "cid", 1).await;
    consumer(l, &svc, &a).await;
    forget_enroller(l, &a).await;
    assert!(STRANGER < OWNER && STRANGER < THIRD);
    assert_eq!(
        who(l, &svc, &a).await,
        (Value::Null, json!(STRANGER)),
        "the choice must not depend on who joined first"
    );
}

async fn deleted_accounts_and_suspended_tenants_drop_the_claims(l: &Lab) {
    let svc = service(l).await;
    join_as(l, OWNER, STRANGER, "admin").await;
    let a = agent_in(l, STRANGER, OWNER, "bob", 2).await;
    consumer(l, &svc, &a).await;

    set_account(l, STRANGER, "purging").await;
    assert_eq!(
        who(l, &svc, &a).await,
        (Value::Null, json!(OWNER)),
        "an enroller being purged vouches for nothing"
    );
    set_account(l, OWNER, "deleted").await;
    assert_eq!(
        who(l, &svc, &a).await,
        (Value::Null, Value::Null),
        "a deleted owner is no owner"
    );

    let b = l.agent(THIRD, "cid", 3).await;
    l.exec(
        "INSERT INTO auth.tenant_state (tenant_id, status, delete_after, requested_by, updated_at)
         VALUES (?, 'pending_deletion', 9e12, ?, 0)",
        &[THIRD, THIRD],
    )
    .await;
    let store = l.ctx.agent_identity.as_ref().unwrap();
    let inst = store.get_instance(THIRD, &b.id).await.unwrap().unwrap();
    assert_eq!(adders(l, &b).await, vec![holder(&b, THIRD)]);
    let found = assay_auth::agent_lifecycle::accountable::accountable(
        l.ctx.console.as_deref(),
        &inst,
        Some(THIRD),
    )
    .await
    .unwrap();
    assert_eq!(
        (found.act_for, found.tenant_owner),
        (None, None),
        "a tenant pending deletion vouches for no one"
    );
}

async fn a_key_with_no_recorded_adder_has_no_act_for(l: &Lab) {
    let svc = service(l).await;
    let a = l.agent(OWNER, "ada", 1).await;
    consumer(l, &svc, &a).await;
    forget_adders(l, &a).await;
    assert_eq!(who(l, &svc, &a).await, (Value::Null, json!(OWNER)));
}

/// Re-enrol `a` under a new key; `unrecorded` drops the code's issuer, as
/// for a code issued before issuers were recorded.
async fn reenrol(l: &Lab, a: &Agent, keep: bool, unrecorded: bool, seed: u8) -> Agent {
    let code = l
        .issue_code(OWNER, &a.id, json!({ "keep_existing_keys": keep }))
        .await;
    assert_eq!(code.status, StatusCode::CREATED, "{:?}", code.body);
    let code = code.body["code"].as_str().unwrap().to_string();
    if unrecorded {
        l.exec("UPDATE auth.agent_reenrol_codes SET issued_by = NULL", &[])
            .await;
    }
    let key = SigningKey::from_bytes(&[seed; 32]);
    let r = l.reenrol(&a.did, &code, &key).await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    Agent {
        id: a.id.clone(),
        did: a.did.clone(),
        key,
    }
}

async fn a_re_enrolled_key_acts_for_the_codes_issuer(l: &Lab) {
    let svc = service(l).await;
    let a = l.agent(OWNER, "ada", 1).await;
    consumer(l, &svc, &a).await;

    forget_adders(l, &a).await;
    let kept = reenrol(l, &a, true, false, 11).await;
    assert_eq!(
        who(l, &svc, &kept).await,
        (json!(OWNER), json!(OWNER)),
        "the owner issued the code that admitted the key"
    );
    assert_eq!(
        who(l, &svc, &a).await.0,
        Value::Null,
        "the surviving key's adder is still unknown"
    );
    let legacy = reenrol(l, &kept, false, true, 12).await;
    assert_eq!(
        who(l, &svc, &legacy).await.0,
        Value::Null,
        "a code with no recorded issuer names no one"
    );
    let fresh = reenrol(l, &legacy, false, false, 13).await;
    assert_eq!(who(l, &svc, &fresh).await, (json!(OWNER), json!(OWNER)));
    let reenrolled = audit(l, Auth::Session(OWNER), "?q=key.reenrolled").await;
    assert_eq!(reenrolled.len(), 3, "{reenrolled:?}");
    assert!(
        reenrolled.iter().all(|e| e["source"] == "rest"),
        "the agent re-enrolled itself over the API: {reenrolled:?}"
    );
    let mut actors: Vec<_> = reenrolled.iter().map(|e| e["actor"].clone()).collect();
    actors.sort_by_key(|a| a.to_string());
    let owner = json!(format!("user:{OWNER}"));
    assert_eq!(
        actors,
        vec![json!("reenrol-code"), owner.clone(), owner],
        "each row names the code's issuer, when recorded"
    );

    let r = l
        .call(
            "POST",
            &format!("/api/agent-instances/{}/reenrol-code", a.id),
            Auth::Bearer(ADMIN_KEY),
            Some(json!({})),
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "the admin key issues no codes"
    );
}

async fn set_role(l: &Lab, user: &str, role: &str) {
    let r = l
        .call(
            "PATCH",
            &format!("/api/members/{user}"),
            Auth::Session(OWNER),
            Some(json!({ "role": role })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
}

/// A co-owner's agent: it acts for the co-owner while the co-owner owns.
async fn co_owners_agent(l: &Lab, svc: &Agent) -> Agent {
    join_as(l, OWNER, THIRD, "admin").await;
    set_role(l, THIRD, "owner").await;
    let a = agent_in(l, THIRD, OWNER, "cid", 3).await;
    consumer(l, svc, &a).await;
    assert_eq!(who(l, svc, &a).await, (json!(THIRD), json!(THIRD)));
    a
}

async fn act_for_is_the_sub_the_engine_issues_its_human(l: &Lab) {
    let svc = service(l).await;
    let a = l.agent(OWNER, "ada", 1).await;
    consumer(l, &svc, &a).await;
    let session = l.ctx.sessions.get(&format!("sess_{OWNER}")).await.unwrap();
    let human = session.expect("signed in").user_id;
    let id_token = assay_auth::oidc_provider::token::build_id_token_claims(
        "https://issuer.test",
        &human,
        "client",
        "sid",
        &["openid".to_string()],
        None,
        None,
        false,
        None,
    );
    let r = mint(l, &a, Some(&svc.did), "v2").await;
    let token = r.body["access_token"].as_str().unwrap();
    let c = claims(token);
    assert_eq!(c["act_for"], id_token["sub"]);
    let act_for = c["act_for"].as_str().unwrap();
    assert!(
        act_for.starts_with("usr_") && !act_for.contains(':'),
        "{act_for}"
    );
}

async fn an_owner_removed_from_the_tenant_no_longer_has_its_agent_act_for_it(l: &Lab) {
    let svc = service(l).await;
    let a = co_owners_agent(l, &svc).await;
    let r = l
        .call(
            "DELETE",
            &format!("/api/members/{THIRD}"),
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert!(r.status.is_success(), "{:?}", r.body);
    assert_eq!(who(l, &svc, &a).await, (Value::Null, json!(OWNER)));
}

async fn an_owner_demoted_to_admin_no_longer_has_its_agent_act_for_it(l: &Lab) {
    let svc = service(l).await;
    let a = co_owners_agent(l, &svc).await;
    set_role(l, THIRD, "admin").await;
    assert_eq!(who(l, &svc, &a).await, (Value::Null, json!(OWNER)));
    set_role(l, THIRD, "owner").await;
    assert_eq!(
        who(l, &svc, &a).await,
        (json!(THIRD), json!(THIRD)),
        "authority returns with the role"
    );
}

async fn a_suspended_agent_gets_no_service_token(l: &Lab) {
    let svc = service(l).await;
    let a = l.agent(OWNER, "ada", 1).await;
    consumer(l, &svc, &a).await;
    let r = l
        .call(
            "POST",
            &format!("/api/agent-instances/{}/status", a.id),
            Auth::Session(OWNER),
            Some(json!({ "status": "revoked" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    let r = mint(l, &a, Some(&svc.did), "v2").await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{:?}", r.body);
    assert!(r.body.get("access_token").is_none());
}

async fn a_revoked_key_gets_no_service_token(l: &Lab) {
    let svc = service(l).await;
    let a = l.agent(OWNER, "ada", 1).await;
    consumer(l, &svc, &a).await;
    let store = l.ctx.agent_identity.as_ref().unwrap();
    let key = store.list_keys(&a.id).await.unwrap().remove(0);
    assert!(l.revoke(OWNER, &a.id, &key.key_id).await.is_success());
    let r = mint(l, &a, Some(&svc.did), "v2").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{:?}", r.body);
    assert!(r.body.get("access_token").is_none());
}

async fn a_key_the_agent_rotates_itself_keeps_its_act_for(l: &Lab) {
    let svc = service(l).await;
    let a = l.agent(OWNER, "ada", 1).await;
    consumer(l, &svc, &a).await;
    let store = l.ctx.agent_identity.as_ref().unwrap();
    let old = store.list_keys(&a.id).await.unwrap().remove(0);
    let new = SigningKey::from_bytes(&[21; 32]);
    let r = l.rotate(&a.did, &old.key_id, &a.key, &new).await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    let rotated = Agent {
        id: a.id.clone(),
        did: a.did.clone(),
        key: new,
    };
    assert_eq!(
        who(l, &svc, &rotated).await,
        (json!(OWNER), json!(OWNER)),
        "the same holder rotated, so the same human stays accountable"
    );
}

async fn an_owner_pending_deletion_or_deleted_vouches_for_no_agent(l: &Lab) {
    let svc = service(l).await;
    let a = co_owners_agent(l, &svc).await;
    set_account(l, THIRD, "pending_deletion").await;
    let (act_for, _) = who(l, &svc, &a).await;
    assert_eq!(act_for, Value::Null, "pending deletion");
    l.exec(
        "UPDATE auth.account_state SET status = 'deleted' WHERE user_id = ?",
        &[THIRD],
    )
    .await;
    assert_eq!(who(l, &svc, &a).await, (Value::Null, json!(OWNER)));
}

async fn a_removed_consumer_grant_or_revoked_subscription_gets_no_service_token(l: &Lab) {
    let svc = service(l).await;
    let a = l.agent(OWNER, "ada", 1).await;
    consumer(l, &svc, &a).await;
    let r = l
        .call(
            "DELETE",
            "/api/grants",
            Auth::Session(OWNER),
            Some(json!({
                "object": format!("agentid_service:{}", svc.did),
                "relation": "consumer",
                "subject": agent_subject(&a.did),
            })),
        )
        .await;
    assert!(r.status.is_success(), "{:?}", r.body);
    let r = mint(l, &a, Some(&svc.did), "v2").await;
    assert_eq!(r.body["error"], "invalid_target", "{:?}", r.body);

    let eve = l.agent(STRANGER, "eve", 2).await;
    let (tenant, slug) = did_parts(&svc.did);
    let install = l
        .call(
            "POST",
            &format!("/api/services/{tenant}/{slug}/install"),
            Auth::Session(STRANGER),
            Some(json!({})),
        )
        .await;
    let sub = install.body["id"].as_str().unwrap().to_string();
    l.call(
        "POST",
        &format!("/api/service-subscriptions/{sub}/approval"),
        Auth::Session(OWNER),
        Some(json!({ "approved": true })),
    )
    .await;
    assert_eq!(
        consume(l, STRANGER, &svc, &eve, None).await,
        StatusCode::CREATED
    );
    assert_eq!(
        mint(l, &eve, Some(&svc.did), "v2").await.status,
        StatusCode::OK
    );
    let r = l
        .call(
            "POST",
            &format!("/api/subscriptions/{sub}/revoke"),
            Auth::Session(STRANGER),
            None,
        )
        .await;
    assert!(r.status.is_success(), "{:?}", r.body);
    let r = mint(l, &eve, Some(&svc.did), "v2").await;
    assert_eq!(r.body["error"], "invalid_target", "{:?}", r.body);
}

/// A re-enrol code `user` issues in the founder's tenant.
async fn code_from(l: &Lab, user: &str, a: &Agent, keep: bool) -> String {
    let r = as_in(
        l,
        user,
        OWNER,
        "POST",
        &format!("/api/agent-instances/{}/reenrol-code", a.id),
        Some(json!({ "keep_existing_keys": keep })),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    r.body["code"].as_str().unwrap().to_string()
}

async fn redeem(l: &Lab, a: &Agent, code: &str, seed: u8) -> Agent {
    let key = SigningKey::from_bytes(&[seed; 32]);
    let r = l.reenrol(&a.did, code, &key).await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    Agent {
        id: a.id.clone(),
        did: a.did.clone(),
        key,
    }
}

/// `user` replaces every key of the founder's agent `a` with a new one.
async fn replace_key(l: &Lab, user: &str, a: &Agent, seed: u8) -> Agent {
    let key = SigningKey::from_bytes(&[seed; 32]);
    let r = as_in(
        l,
        user,
        OWNER,
        "POST",
        &format!("/api/agent-instances/{}/rotate-key", a.id),
        Some(json!({ "public_key": public(&key) })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    Agent {
        id: a.id.clone(),
        did: a.did.clone(),
        key,
    }
}

/// The agent rotates the key `a` holds to a new one.
async fn rotate_self(l: &Lab, a: &Agent, seed: u8) -> Agent {
    let store = l.ctx.agent_identity.as_ref().unwrap();
    let old = store
        .list_keys(&a.id)
        .await
        .unwrap()
        .into_iter()
        .find(|k| k.is_active() && k.public_key == public(&a.key))
        .unwrap();
    let key = SigningKey::from_bytes(&[seed; 32]);
    let r = l.rotate(&a.did, &old.key_id, &a.key, &key).await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    Agent {
        id: a.id.clone(),
        did: a.did.clone(),
        key,
    }
}

/// The founder's agent, and a co-owner (THIRD) and an admin (STRANGER) in
/// the founder's tenant.
async fn founders_agent_among_others(l: &Lab, svc: &Agent) -> Agent {
    join_as(l, OWNER, STRANGER, "admin").await;
    join_as(l, OWNER, THIRD, "admin").await;
    set_role(l, THIRD, "owner").await;
    let a = l.agent(OWNER, "ada", 1).await;
    consumer(l, svc, &a).await;
    assert_eq!(who(l, svc, &a).await, (json!(OWNER), json!(OWNER)));
    a
}

/// Neither an admin nor a co-owner can mint the founder's `act_for` with a
/// key of their own from a re-enrol code. A keep-existing code from anyone
/// but the enroller also clears the enroller, so even the founder's own key
/// acts for no one afterwards. A code that revokes every older key makes its
/// issuer the enroller, accountable only while an owner, and the audit
/// names that issuer.
async fn no_key_another_member_adds_acts_for_the_owner(l: &Lab) {
    let svc = service(l).await;
    let a = founders_agent_among_others(l, &svc).await;
    for (user, seed) in [(STRANGER, 40), (THIRD, 50)] {
        let b = l.agent(OWNER, &format!("keep{seed}"), seed).await;
        consumer(l, &svc, &b).await;
        assert_eq!(who(l, &svc, &b).await.0, json!(OWNER));
        let kept = redeem(l, &b, &code_from(l, user, &b, true).await, seed + 1).await;
        assert_eq!(
            who(l, &svc, &kept).await.0,
            Value::Null,
            "{user}: a key added under a keep-existing code"
        );
        let rotated = rotate_self(l, &kept, seed + 2).await;
        assert_eq!(
            who(l, &svc, &rotated).await.0,
            Value::Null,
            "{user}: its holder rotating it changes nothing"
        );
        assert_eq!(enroller(l, &b).await, None, "{user}");
        assert_eq!(
            who(l, &svc, &b).await.0,
            Value::Null,
            "{user}: the founder's own key lost its enroller"
        );
    }

    let dropped = redeem(l, &a, &code_from(l, STRANGER, &a, false).await, 60).await;
    assert_eq!(
        who(l, &svc, &dropped).await.0,
        Value::Null,
        "an admin's code: the admin enrolls but owns nothing"
    );
    assert_eq!(enroller(l, &a).await.as_deref(), Some(STRANGER));
    let dropped = redeem(l, &a, &code_from(l, THIRD, &a, false).await, 62).await;
    assert_eq!(
        who(l, &svc, &dropped).await,
        (json!(THIRD), json!(THIRD)),
        "a co-owner's code makes the co-owner the enroller"
    );
    let rows = audit(l, Auth::Session(OWNER), "?q=key.reenrolled").await;
    assert!(
        rows.iter()
            .any(|e| e["actor"] == format!("user:{THIRD}").as_str() && e["source"] == "rest"),
        "{rows:?}"
    );
}

/// Rotate-key revokes every key, so whoever calls it becomes the enroller
/// and the audit names them. An admin's key acts for no one; a co-owner's
/// acts for the co-owner. The original owner is named only once it
/// replaces the key itself.
async fn whoever_replaces_every_key_with_rotate_key_answers_for_the_agent(l: &Lab) {
    let svc = service(l).await;
    let a = founders_agent_among_others(l, &svc).await;
    let admins = replace_key(l, STRANGER, &a, 63).await;
    assert_eq!(enroller(l, &a).await.as_deref(), Some(STRANGER));
    assert_eq!(
        who(l, &svc, &admins).await.0,
        Value::Null,
        "an admin replacing the key owns nothing"
    );
    let co_owners = replace_key(l, THIRD, &a, 64).await;
    assert_eq!(
        who(l, &svc, &co_owners).await,
        (json!(THIRD), json!(THIRD)),
        "a co-owner replacing the key takes it over"
    );
    let rows = audit(l, Auth::Session(OWNER), "?q=key.replaced_by_owner").await;
    for user in [STRANGER, THIRD] {
        assert!(
            rows.iter()
                .any(|e| e["actor"] == format!("user:{user}").as_str()),
            "{user}: {rows:?}"
        );
    }
    assert_eq!(
        mint(l, &admins, Some(&svc.did), "v2").await.status,
        StatusCode::BAD_REQUEST,
        "a replaced key mints nothing"
    );
    let own = replace_key(l, OWNER, &a, 65).await;
    assert_eq!(who(l, &svc, &own).await, (json!(OWNER), json!(OWNER)));

    let b = agent_in(l, THIRD, OWNER, "cid", 66).await;
    consumer(l, &svc, &b).await;
    assert_eq!(who(l, &svc, &b).await, (json!(THIRD), json!(THIRD)));
    set_role(l, THIRD, "admin").await;
    let swapped = replace_key(l, STRANGER, &b, 67).await;
    set_role(l, THIRD, "owner").await;
    assert_eq!(enroller(l, &b).await.as_deref(), Some(STRANGER));
    assert_eq!(
        who(l, &svc, &swapped).await.0,
        Value::Null,
        "a key swapped in while the enroller was demoted"
    );

    let r = l
        .call(
            "POST",
            &format!("/api/agent-instances/{}/rotate-key", a.id),
            Auth::Bearer(ADMIN_KEY),
            Some(json!({ "public_key": public(&SigningKey::from_bytes(&[68; 32])) })),
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "the admin key adds no keys: {:?}",
        r.body
    );
}

/// Every way a key reaches an agent records who added it.
async fn every_key_add_path_records_who_added_the_key(l: &Lab) {
    let a = founders_agent_among_others(l, &service(l).await).await;
    assert_eq!(adders(l, &a).await, vec![holder(&a, OWNER)], "stamped");
    let b = agent_in(l, STRANGER, OWNER, "bob", 2).await;
    assert_eq!(
        adders(l, &b).await,
        vec![holder(&b, STRANGER)],
        "stamped by an admin"
    );

    let kept = redeem(l, &a, &code_from(l, STRANGER, &a, true).await, 70).await;
    let mut expected = vec![holder(&a, OWNER), holder(&kept, STRANGER)];
    expected.sort();
    assert_eq!(adders(l, &a).await, expected, "keep-existing code");
    assert_eq!(enroller(l, &a).await, None, "another's keep code clears it");
    let rotated = rotate_self(l, &kept, 71).await;
    let mut expected = vec![holder(&a, OWNER), holder(&rotated, STRANGER)];
    expected.sort();
    assert_eq!(adders(l, &a).await, expected, "self-rotation inherits");

    let dropped = redeem(l, &a, &code_from(l, OWNER, &a, false).await, 72).await;
    assert_eq!(
        adders(l, &a).await,
        vec![holder(&dropped, OWNER)],
        "re-enrolment by the owner"
    );
    let replaced = replace_key(l, THIRD, &a, 73).await;
    assert_eq!(
        adders(l, &a).await,
        vec![holder(&replaced, THIRD)],
        "replaced by a co-owner"
    );
    assert_eq!(
        enroller(l, &a).await.as_deref(),
        Some(THIRD),
        "the co-owner who replaced every key is now the enroller"
    );
}

/// An engine-custodied agent mints no service-audience token through the
/// key exchange, even with a key it held before the transfer.
async fn an_engine_custodied_agent_gets_no_service_token(l: &Lab) {
    let svc = service(l).await;
    let a = l.agent(OWNER, "ada", 1).await;
    consumer(l, &svc, &a).await;
    let store = l.ctx.agent_identity.as_ref().unwrap();
    let moved = assay_auth::store::AgentEvent {
        id: "evt_custody".to_string(),
        tenant_id: OWNER.to_string(),
        instance_id: a.id.clone(),
        did: a.did.clone(),
        event: "custody.transferred".to_string(),
        actor: OWNER.to_string(),
        detail: json!({ "old_custody": "client", "new_custody": "engine" }),
        created_at: 50.0,
    };
    assert!(store.transfer_to_engine_custody(&moved, 0).await.unwrap());
    let r = mint(l, &a, Some(&svc.did), "v2").await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{:?}", r.body);
    assert_eq!(
        r.body["error"], "engine-custodied agent: obtain tokens through OAuth",
        "{:?}",
        r.body
    );
    assert!(r.body.get("access_token").is_none());
}

async fn refused(l: &Lab, a: &Agent, code: &str, seed: u8, why: &str) {
    let key = SigningKey::from_bytes(&[seed; 32]);
    let r = l.reenrol(&a.did, code, &key).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{why}: {:?}", r.body);
}

async fn a_code_dies_with_its_issuers_place_in_the_tenant(l: &Lab) {
    join_as(l, OWNER, STRANGER, "admin").await;
    join_as(l, OWNER, THIRD, "admin").await;
    set_role(l, THIRD, "owner").await;
    let a = l.agent(OWNER, "ada", 1).await;

    let removed = code_from(l, STRANGER, &a, false).await;
    let r = l
        .call(
            "DELETE",
            &format!("/api/members/{STRANGER}"),
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert!(r.status.is_success(), "{:?}", r.body);
    refused(l, &a, &removed, 34, "issuer removed").await;

    let demoted = code_from(l, THIRD, &a, true).await;
    set_role(l, THIRD, "admin").await;
    refused(l, &a, &demoted, 35, "issuer demoted").await;

    let still = code_from(l, OWNER, &a, true).await;
    redeem(l, &a, &still, 36).await;
}

macro_rules! on_both_backends {
    ($($name:ident),* $(,)?) => {
        mod sqlite {
            $(
                #[tokio::test]
                async fn $name() {
                    let l = super::with_third_on(false).await.unwrap();
                    super::$name(&l).await;
                    l.finish().await;
                }
            )*
        }
        mod postgres {
            $(
                #[tokio::test]
                async fn $name() {
                    let Some(l) = super::with_third_on(true).await else {
                        eprintln!("TEST_DATABASE_URL unset; skipping");
                        return;
                    };
                    super::$name(&l).await;
                    l.finish().await;
                }
            )*
        }
    };
}

on_both_backends!(
    the_founders_agent_acts_for_the_founder_and_engine_tokens_say_nothing,
    an_admins_agent_acts_for_no_one_until_the_admin_owns_the_tenant,
    a_removed_members_agent_acts_for_no_one,
    an_agent_without_an_owner_enroller_names_the_lexically_first_owner,
    deleted_accounts_and_suspended_tenants_drop_the_claims,
    a_key_with_no_recorded_adder_has_no_act_for,
    a_re_enrolled_key_acts_for_the_codes_issuer,
    act_for_is_the_sub_the_engine_issues_its_human,
    an_owner_removed_from_the_tenant_no_longer_has_its_agent_act_for_it,
    an_owner_demoted_to_admin_no_longer_has_its_agent_act_for_it,
    a_suspended_agent_gets_no_service_token,
    a_revoked_key_gets_no_service_token,
    a_key_the_agent_rotates_itself_keeps_its_act_for,
    an_owner_pending_deletion_or_deleted_vouches_for_no_agent,
    a_removed_consumer_grant_or_revoked_subscription_gets_no_service_token,
    no_key_another_member_adds_acts_for_the_owner,
    whoever_replaces_every_key_with_rotate_key_answers_for_the_agent,
    every_key_add_path_records_who_added_the_key,
    an_engine_custodied_agent_gets_no_service_token,
    a_code_dies_with_its_issuers_place_in_the_tenant,
);
