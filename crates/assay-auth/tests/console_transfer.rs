//! Ownership transfer is all-or-nothing. A store in front of the real one
//! fails the second loose role write, and turns the atomic role change into
//! one that must roll back. Transfer must leave both roles as they were.

#![cfg(all(
    feature = "backend-sqlite",
    feature = "auth-oidc-provider",
    feature = "auth-zanzibar"
))]

mod common;
#[path = "console/harness.rs"]
mod harness;
#[path = "lifecycle/lab.rs"]
mod lab;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use anyhow::Result;
use assay_auth::console::*;
use axum::http::StatusCode;
use harness::*;
use lab::{Auth, OWNER, STRANGER};
use serde_json::{Value, json};

struct FailingStore {
    inner: Arc<dyn ConsoleStore>,
    puts: AtomicUsize,
    armed: Arc<AtomicBool>,
    hide_members: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl assay_auth::console::audit_store::AuditChain for FailingStore {
    async fn append_audit(&self, r: &AuditRecord, c: Option<f64>) -> anyhow::Result<Option<i64>> {
        self.inner.append_audit(r, c).await
    }
    async fn record_dropped(&self, t: &str) -> anyhow::Result<()> {
        self.inner.record_dropped(t).await
    }
    async fn backfill_enrolled_by(&self, now: f64) -> anyhow::Result<u64> {
        self.inner.backfill_enrolled_by(now).await
    }
    async fn audit_head(
        &self,
        t: &str,
    ) -> anyhow::Result<Option<assay_auth::console::chain::AuditHead>> {
        self.inner.audit_head(t).await
    }
    async fn audit_tenants(&self) -> anyhow::Result<Vec<String>> {
        self.inner.audit_tenants().await
    }
    async fn audit_chain(&self, t: &str, a: i64, l: i64) -> anyhow::Result<Vec<AuditRecord>> {
        self.inner.audit_chain(t, a, l).await
    }
    async fn count_unchained(&self, t: &str, s: f64) -> anyhow::Result<i64> {
        self.inner.count_unchained(t, s).await
    }
    async fn prune_audit(
        &self,
        m: &AuditRecord,
        through: i64,
        cutoff: f64,
    ) -> anyhow::Result<assay_auth::console::audit_store::Pruned> {
        self.inner.prune_audit(m, through, cutoff).await
    }
    async fn audit_settings(
        &self,
        t: &str,
    ) -> anyhow::Result<Option<assay_auth::console::audit_store::AuditSettings>> {
        self.inner.audit_settings(t).await
    }
    async fn put_audit_settings(
        &self,
        s: &assay_auth::console::audit_store::AuditSettings,
    ) -> anyhow::Result<()> {
        self.inner.put_audit_settings(s).await
    }
    async fn all_audit_settings(
        &self,
    ) -> anyhow::Result<Vec<assay_auth::console::audit_store::AuditSettings>> {
        self.inner.all_audit_settings().await
    }
    async fn audit_sink(
        &self,
        t: &str,
    ) -> anyhow::Result<Option<assay_auth::console::audit_store::AuditSink>> {
        self.inner.audit_sink(t).await
    }
    async fn put_audit_sink(
        &self,
        s: &assay_auth::console::audit_store::AuditSink,
    ) -> anyhow::Result<()> {
        self.inner.put_audit_sink(s).await
    }
    async fn delete_audit_sink(&self, t: &str) -> anyhow::Result<bool> {
        self.inner.delete_audit_sink(t).await
    }
    async fn all_audit_sinks(
        &self,
    ) -> anyhow::Result<Vec<assay_auth::console::audit_store::AuditSink>> {
        self.inner.all_audit_sinks().await
    }
    async fn sink_progress(
        &self,
        t: &str,
        c: Option<i64>,
        e: Option<&str>,
        n: f64,
    ) -> anyhow::Result<()> {
        self.inner.sink_progress(t, c, e, n).await
    }
    async fn claim_sink_test(&self, t: &str, n: f64) -> anyhow::Result<bool> {
        self.inner.claim_sink_test(t, n).await
    }
    async fn redaction_state(
        &self,
        t: &str,
    ) -> anyhow::Result<assay_auth::console::audit_store::Redactions> {
        self.inner.redaction_state(t).await
    }
    async fn tenants_mentioning(&self, n: &str) -> anyhow::Result<Vec<String>> {
        self.inner.tenants_mentioning(n).await
    }
    async fn erase_mentions(
        &self,
        e: &assay_auth::console::chain::Erasure,
        m: &AuditRecord,
    ) -> anyhow::Result<Vec<String>> {
        self.inner.erase_mentions(e, m).await
    }
}

#[async_trait::async_trait]
impl assay_auth::console::account::AccountStore for FailingStore {
    async fn account_state(
        &self,
        u: &str,
    ) -> anyhow::Result<Option<assay_auth::console::account::AccountState>> {
        self.inner.account_state(u).await
    }
    async fn begin_account_deletion(
        &self,
        s: &assay_auth::console::account::AccountState,
    ) -> anyhow::Result<Vec<assay_auth::console::account::Blocker>> {
        self.inner.begin_account_deletion(s).await
    }
    async fn cancel_account_deletion(&self, u: &str) -> anyhow::Result<bool> {
        self.inner.cancel_account_deletion(u).await
    }
    async fn expedite_account_deletion(&self, u: &str, n: f64) -> anyhow::Result<bool> {
        self.inner.expedite_account_deletion(u, n).await
    }
    async fn due_account_deletions(
        &self,
        n: f64,
    ) -> anyhow::Result<Vec<assay_auth::console::account::AccountState>> {
        self.inner.due_account_deletions(n).await
    }
    async fn claim_account_purge(
        &self,
        u: &str,
        n: f64,
    ) -> anyhow::Result<Result<(), Vec<assay_auth::console::account::Blocker>>> {
        self.inner.claim_account_purge(u, n).await
    }
    async fn finish_account_purge(&self, u: &str, n: f64) -> anyhow::Result<()> {
        self.inner.finish_account_purge(u, n).await
    }
    async fn set_erasure_hold(
        &self,
        t: &str,
        u: &str,
        b: Option<&str>,
        n: f64,
    ) -> anyhow::Result<bool> {
        self.inner.set_erasure_hold(t, u, b, n).await
    }
    async fn erasure_held(&self, t: &str, u: &str) -> anyhow::Result<bool> {
        self.inner.erasure_held(t, u).await
    }
    async fn claim_export(&self, u: &str, n: f64) -> anyhow::Result<bool> {
        self.inner.claim_export(u, n).await
    }
    async fn user_photo(&self, u: &str) -> anyhow::Result<Option<(String, Vec<u8>)>> {
        self.inner.user_photo(u).await
    }
    async fn set_user_photo(
        &self,
        u: &str,
        p: Option<(&str, &[u8])>,
        n: f64,
    ) -> anyhow::Result<bool> {
        self.inner.set_user_photo(u, p, n).await
    }
}

#[async_trait::async_trait]
impl ConsoleStore for FailingStore {
    async fn create_group(&self, group: &Group) -> anyhow::Result<bool> {
        self.inner.create_group(group).await
    }
    async fn list_groups(&self, tenant_id: &str) -> anyhow::Result<Vec<Group>> {
        self.inner.list_groups(tenant_id).await
    }
    async fn get_group(&self, tenant_id: &str, slug: &str) -> anyhow::Result<Option<Group>> {
        self.inner.get_group(tenant_id, slug).await
    }
    async fn rename_group(
        &self,
        tenant_id: &str,
        slug: &str,
        name: &str,
        now: f64,
    ) -> anyhow::Result<bool> {
        self.inner.rename_group(tenant_id, slug, name, now).await
    }
    async fn delete_group(&self, tenant_id: &str, slug: &str) -> anyhow::Result<bool> {
        self.inner.delete_group(tenant_id, slug).await
    }
    async fn create_grant_request(&self, request: &GrantRequest) -> anyhow::Result<()> {
        self.inner.create_grant_request(request).await
    }
    async fn list_grant_requests(
        &self,
        tenant_id: &str,
        status: Option<&str>,
    ) -> anyhow::Result<Vec<GrantRequest>> {
        self.inner.list_grant_requests(tenant_id, status).await
    }
    async fn get_grant_request(
        &self,
        tenant_id: &str,
        id: &str,
    ) -> anyhow::Result<Option<GrantRequest>> {
        self.inner.get_grant_request(tenant_id, id).await
    }
    async fn decide_grant_request(
        &self,
        tenant_id: &str,
        id: &str,
        status: &str,
        decided_by: &str,
        now: f64,
    ) -> anyhow::Result<bool> {
        self.inner
            .decide_grant_request(tenant_id, id, status, decided_by, now)
            .await
    }
    async fn reopen_grant_request(&self, tenant_id: &str, id: &str) -> anyhow::Result<()> {
        self.inner.reopen_grant_request(tenant_id, id).await
    }
    async fn transition_subscription(
        &self,
        subscriber_tenant_id: &str,
        id: &str,
        from: &str,
        to: &str,
        now: f64,
    ) -> anyhow::Result<bool> {
        self.inner
            .transition_subscription(subscriber_tenant_id, id, from, to, now)
            .await
    }
    async fn create_token(&self, token: &PersonalToken) -> anyhow::Result<()> {
        self.inner.create_token(token).await
    }
    async fn create_token_at_epoch(
        &self,
        token: &PersonalToken,
        epoch: i64,
    ) -> anyhow::Result<bool> {
        self.inner.create_token_at_epoch(token, epoch).await
    }
    async fn list_tokens(&self, user_id: &str) -> anyhow::Result<Vec<PersonalToken>> {
        self.inner.list_tokens(user_id).await
    }
    async fn token_by_hash(&self, token_hash: &str) -> anyhow::Result<Option<PersonalToken>> {
        self.inner.token_by_hash(token_hash).await
    }
    async fn revoke_token(&self, user_id: &str, id: &str, now: f64) -> anyhow::Result<bool> {
        self.inner.revoke_token(user_id, id, now).await
    }
    async fn touch_token(&self, id: &str, now: f64) -> anyhow::Result<()> {
        self.inner.touch_token(id, now).await
    }
    async fn list_audit(
        &self,
        tenant_id: &str,
        query: &AuditQuery,
    ) -> anyhow::Result<Vec<AuditRecord>> {
        self.inner.list_audit(tenant_id, query).await
    }
    async fn count_audit(&self, tenant_id: &str, outcome: &str, since: f64) -> anyhow::Result<i64> {
        self.inner.count_audit(tenant_id, outcome, since).await
    }
    async fn passkey_last_used(&self, user_id: &str) -> anyhow::Result<Vec<(Vec<u8>, f64)>> {
        self.inner.passkey_last_used(user_id).await
    }
    async fn put_session_meta(
        &self,
        meta: &assay_auth::console::SessionMeta,
    ) -> anyhow::Result<()> {
        self.inner.put_session_meta(meta).await
    }
    async fn session_meta(
        &self,
        user_id: &str,
    ) -> anyhow::Result<Vec<assay_auth::console::SessionMeta>> {
        self.inner.session_meta(user_id).await
    }
    async fn member_sign_ins(
        &self,
        tenant_id: &str,
    ) -> anyhow::Result<Vec<assay_auth::console::SessionMeta>> {
        self.inner.member_sign_ins(tenant_id).await
    }
    async fn set_request_block(
        &self,
        tenant_id: &str,
        blocked: &str,
        block: bool,
        now: f64,
    ) -> anyhow::Result<()> {
        self.inner
            .set_request_block(tenant_id, blocked, block, now)
            .await
    }
    async fn request_blocked(&self, tenant_id: &str, from: &str) -> anyhow::Result<bool> {
        self.inner.request_blocked(tenant_id, from).await
    }
    async fn audit_facets(
        &self,
        tenant_id: &str,
        query: &assay_auth::console::AuditQuery,
    ) -> anyhow::Result<Vec<(String, String, String, i64)>> {
        self.inner.audit_facets(tenant_id, query).await
    }
    async fn touch_last_seen(
        &self,
        tenant_id: &str,
        instance_id: &str,
        key_id: Option<&str>,
        now: f64,
    ) -> anyhow::Result<()> {
        self.inner
            .touch_last_seen(tenant_id, instance_id, key_id, now)
            .await
    }
    async fn last_seen(&self, tenant_id: &str) -> anyhow::Result<Vec<LastSeen>> {
        self.inner.last_seen(tenant_id).await
    }
    async fn passkey_names(&self, user_id: &str) -> anyhow::Result<Vec<(Vec<u8>, String)>> {
        self.inner.passkey_names(user_id).await
    }
    async fn rename_passkey(
        &self,
        user_id: &str,
        credential_id: &[u8],
        name: &str,
    ) -> anyhow::Result<bool> {
        self.inner
            .rename_passkey(user_id, credential_id, name)
            .await
    }
    async fn delete_passkey(&self, user_id: &str, credential_id: &[u8]) -> anyhow::Result<bool> {
        self.inner.delete_passkey(user_id, credential_id).await
    }
}

#[async_trait::async_trait]
impl TenancyStore for FailingStore {
    /// Once armed, the second loose role write fails.
    async fn put_member(&self, tenant_id: &str, user_id: &str, role: &str, now: f64) -> Result<()> {
        if self.armed.load(Ordering::SeqCst) && self.puts.fetch_add(1, Ordering::SeqCst) == 1 {
            anyhow::bail!("injected failure on the second role write");
        }
        self.inner.put_member(tenant_id, user_id, role, now).await
    }

    /// Once armed, the atomic change also demotes the incoming owner after
    /// both writes, so no owner remains and the transaction must roll back.
    async fn change_roles(
        &self,
        tenant_id: &str,
        changes: &[RoleChange],
        now: f64,
    ) -> Result<bool> {
        let mut all = changes.to_vec();
        if self.armed.load(Ordering::SeqCst)
            && let Some(first) = changes.first()
        {
            all.push(RoleChange {
                user_id: first.user_id.clone(),
                role: Some("member".into()),
            });
        }
        self.inner.change_roles(tenant_id, &all, now).await
    }

    async fn list_members(&self, tenant_id: &str) -> anyhow::Result<Vec<Member>> {
        self.inner.list_members(tenant_id).await
    }
    /// Hiding members simulates the window between the accept handler's
    /// membership check and its write.
    async fn get_member(&self, tenant_id: &str, user_id: &str) -> Result<Option<Member>> {
        if self.hide_members.load(Ordering::SeqCst) {
            return Ok(None);
        }
        self.inner.get_member(tenant_id, user_id).await
    }
    async fn join_member(
        &self,
        tenant_id: &str,
        user_id: &str,
        role: &str,
        now: f64,
    ) -> anyhow::Result<bool> {
        self.inner.join_member(tenant_id, user_id, role, now).await
    }
    async fn delete_member(&self, tenant_id: &str, user_id: &str) -> anyhow::Result<bool> {
        self.inner.delete_member(tenant_id, user_id).await
    }
    async fn memberships(&self, user_id: &str) -> anyhow::Result<Vec<Member>> {
        self.inner.memberships(user_id).await
    }
    async fn create_invite(&self, invite: &Invite) -> anyhow::Result<()> {
        self.inner.create_invite(invite).await
    }
    async fn create_invite_at_epoch(&self, invite: &Invite, epoch: i64) -> anyhow::Result<bool> {
        self.inner.create_invite_at_epoch(invite, epoch).await
    }
    async fn list_invites(&self, tenant_id: &str) -> anyhow::Result<Vec<Invite>> {
        self.inner.list_invites(tenant_id).await
    }
    async fn revoke_invite(&self, tenant_id: &str, id: &str, now: f64) -> anyhow::Result<bool> {
        self.inner.revoke_invite(tenant_id, id, now).await
    }
    async fn redeem_invite(
        &self,
        code_hash: &str,
        user_id: &str,
        verified_email: Option<&str>,
        now: f64,
    ) -> anyhow::Result<Option<Invite>> {
        self.inner
            .redeem_invite(code_hash, user_id, verified_email, now)
            .await
    }
    async fn create_confirmation(&self, c: &Confirmation) -> anyhow::Result<()> {
        self.inner.create_confirmation(c).await
    }
    async fn consume_confirmation(
        &self,
        token_hash: &str,
        tenant_id: &str,
        user_id: &str,
        action: &str,
        now: f64,
    ) -> anyhow::Result<Option<Confirmation>> {
        self.inner
            .consume_confirmation(token_hash, tenant_id, user_id, action, now)
            .await
    }
    async fn tenant_state(&self, tenant_id: &str) -> anyhow::Result<Option<TenantState>> {
        self.inner.tenant_state(tenant_id).await
    }
    async fn put_tenant_state(&self, state: &TenantState) -> anyhow::Result<()> {
        self.inner.put_tenant_state(state).await
    }
    async fn clear_tenant_state(&self, tenant_id: &str, status: &str) -> anyhow::Result<bool> {
        self.inner.clear_tenant_state(tenant_id, status).await
    }
    async fn due_deletions(&self, now: f64) -> anyhow::Result<Vec<TenantState>> {
        self.inner.due_deletions(now).await
    }
    async fn claim_deletion(&self, tenant_id: &str, now: f64) -> anyhow::Result<bool> {
        self.inner.claim_deletion(tenant_id, now).await
    }
    async fn notification_prefs(&self, user_id: &str) -> anyhow::Result<Option<Value>> {
        self.inner.notification_prefs(user_id).await
    }
    async fn put_notification_prefs(
        &self,
        user_id: &str,
        prefs: &Value,
        now: f64,
    ) -> anyhow::Result<()> {
        self.inner.put_notification_prefs(user_id, prefs, now).await
    }
    async fn messaging_default(&self, tenant_id: &str) -> anyhow::Result<Option<String>> {
        self.inner.messaging_default(tenant_id).await
    }
    async fn put_messaging_default(
        &self,
        tenant_id: &str,
        value: Option<&str>,
        now: f64,
    ) -> anyhow::Result<()> {
        self.inner
            .put_messaging_default(tenant_id, value, now)
            .await
    }
    async fn tenant_rev(&self, tenant_id: &str) -> anyhow::Result<i64> {
        self.inner.tenant_rev(tenant_id).await
    }
    async fn create_service_binding(
        &self,
        binding: &assay_auth::console::tenancy_store::ServiceBinding,
    ) -> anyhow::Result<bool> {
        self.inner.create_service_binding(binding).await
    }
    async fn list_service_bindings(
        &self,
        tenant_id: &str,
        service_did: Option<&str>,
    ) -> anyhow::Result<Vec<assay_auth::console::tenancy_store::ServiceBinding>> {
        self.inner
            .list_service_bindings(tenant_id, service_did)
            .await
    }
    async fn delete_service_binding(&self, tenant_id: &str, id: &str) -> anyhow::Result<bool> {
        self.inner.delete_service_binding(tenant_id, id).await
    }
    async fn org_for_service(
        &self,
        service_did: &str,
    ) -> anyhow::Result<Option<assay_auth::console::tenancy_store::ServiceBinding>> {
        self.inner.org_for_service(service_did).await
    }
}

#[tokio::test]
async fn a_transfer_that_fails_midway_leaves_both_roles_as_they_were() {
    let armed = Arc::new(AtomicBool::new(false));
    let flag = armed.clone();
    let l = console_lab_wrapped(move |inner| {
        Arc::new(FailingStore {
            inner,
            puts: AtomicUsize::new(0),
            armed: flag,
            hide_members: Arc::new(AtomicBool::new(false)),
        })
    })
    .await;
    let code = l
        .call(
            "POST",
            "/api/members/invites",
            Auth::Session(OWNER),
            Some(json!({ "role": "member" })),
        )
        .await
        .body["code"]
        .as_str()
        .unwrap()
        .to_string();
    l.call(
        "POST",
        "/api/members/accept",
        Auth::Session(STRANGER),
        Some(json!({ "code": code })),
    )
    .await;
    let token = l
        .call(
            "POST",
            "/api/danger/transfer-ownership",
            Auth::Session(OWNER),
            Some(json!({ "to_user_id": STRANGER })),
        )
        .await
        .body["confirm_token"]
        .as_str()
        .unwrap()
        .to_string();
    armed.store(true, Ordering::SeqCst);
    let r = l
        .call(
            "POST",
            "/api/danger/transfer-ownership/confirm",
            Auth::Session(OWNER),
            Some(json!({ "confirm_token": token })),
        )
        .await;
    assert_ne!(r.status, StatusCode::OK, "{:?}", r.body);
    let members = l
        .call("GET", "/api/members", Auth::Session(OWNER), None)
        .await;
    let role = |u: &str| -> Value {
        members.body["members"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["user_id"] == u)
            .unwrap()["role"]
            .clone()
    };
    assert_eq!(role(OWNER), "owner", "the founder kept owner");
    assert_eq!(role(STRANGER), "member", "the heir was not promoted");
}

#[tokio::test]
async fn an_accepted_invite_never_overwrites_the_last_owners_role() {
    let hide = Arc::new(AtomicBool::new(false));
    let flag = hide.clone();
    let l = console_lab_wrapped(move |inner| {
        Arc::new(FailingStore {
            inner,
            puts: AtomicUsize::new(0),
            armed: Arc::new(AtomicBool::new(false)),
            hide_members: flag,
        })
    })
    .await;
    let invite = |by: &'static str| {
        let l = &l;
        async move {
            l.call(
                "POST",
                "/api/members/invites",
                Auth::Session(by),
                Some(json!({ "role": "member" })),
            )
            .await
            .body["code"]
                .as_str()
                .unwrap()
                .to_string()
        }
    };
    let code = invite(OWNER).await;
    l.call(
        "POST",
        "/api/members/accept",
        Auth::Session(STRANGER),
        Some(json!({ "code": code })),
    )
    .await;
    let r = l
        .call(
            "PATCH",
            &format!("/api/members/{STRANGER}"),
            Auth::Session(OWNER),
            Some(json!({ "role": "owner" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
    let r = l
        .call(
            "PATCH",
            &format!("/api/members/{OWNER}"),
            Auth::Session(OWNER),
            Some(json!({ "role": "admin" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "STRANGER is now the only owner");
    let code = invite(OWNER).await;
    hide.store(true, Ordering::SeqCst);
    let r = l
        .call(
            "POST",
            "/api/members/accept",
            Auth::Session(STRANGER),
            Some(json!({ "code": code })),
        )
        .await;
    hide.store(false, Ordering::SeqCst);
    assert_eq!(r.status, StatusCode::CONFLICT, "{:?}", r.body);
    let role = l
        .ctx
        .console
        .as_ref()
        .unwrap()
        .get_member(OWNER, STRANGER)
        .await
        .unwrap()
        .unwrap()
        .role;
    assert_eq!(role, "owner", "the last owner kept its role");
}
