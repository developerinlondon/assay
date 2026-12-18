#![cfg(all(feature = "auth-oidc-provider", feature = "auth-zanzibar"))]

use std::sync::Arc;

use axum::Router;
use axum::extract::FromRef;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{delete, get, patch, post, put};
use serde_json::json;

use crate::ctx::AuthCtx;
use crate::state::AdminApiKeys;
use crate::zanzibar::ZanzibarStore;

use super::store::ConsoleStore;

pub mod access;
pub mod audit;
pub mod clients;
pub mod cross_requests;
pub mod deletion;
pub mod grant_flows;
pub mod grants;
pub mod groups;
pub mod invites;
pub mod last_seen;
pub mod me;
pub mod namespaces;
pub mod org;
pub mod owner;
pub mod perm;
pub mod profile;
pub mod requests;
pub mod subjects;
pub mod subscriptions;
pub mod tenant;
pub mod tokens;

pub use owner::{Access, Owner, Scope, owner};

pub(crate) type Reply = Result<Response, Box<Response>>;

pub(crate) fn fail(status: StatusCode, message: &str) -> Box<Response> {
    Box::new((status, Json(json!({ "error": message }))).into_response())
}

pub(crate) fn internal(context: &str, e: impl std::fmt::Display) -> Box<Response> {
    tracing::error!(error = %e, "console: {context}");
    fail(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
}

pub(crate) fn flatten(result: Reply) -> Response {
    result.unwrap_or_else(|r| *r)
}

pub(crate) fn console_store(ctx: &AuthCtx) -> Result<Arc<dyn ConsoleStore>, Box<Response>> {
    ctx.console.clone().ok_or_else(|| {
        fail(
            StatusCode::SERVICE_UNAVAILABLE,
            "console store not configured",
        )
    })
}

pub(crate) fn zanzibar(ctx: &AuthCtx) -> Result<Arc<dyn ZanzibarStore>, Box<Response>> {
    ctx.zanzibar.clone().ok_or_else(|| {
        fail(
            StatusCode::SERVICE_UNAVAILABLE,
            "authorization store not configured",
        )
    })
}

pub(crate) fn new_id(prefix: &str) -> String {
    let bytes = crate::agent_identity::random_bytes::<12>();
    format!(
        "{prefix}_{}",
        data_encoding::BASE32_NOPAD
            .encode(&bytes)
            .to_ascii_lowercase()
    )
}

pub(crate) fn now_secs() -> f64 {
    crate::agent_identity::now_secs()
}

/// Every console route, mounted under `/api/v1/engine/auth`.
pub fn router<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    AuthCtx: FromRef<S>,
    AdminApiKeys: FromRef<S>,
{
    Router::new()
        .route("/groups", get(groups::list).post(groups::create))
        .route(
            "/groups/{slug}",
            get(groups::get_one)
                .patch(groups::rename)
                .delete(groups::remove),
        )
        .route(
            "/groups/{slug}/members",
            post(groups::add_member).delete(groups::remove_member),
        )
        .route(
            "/grants",
            get(grants::list)
                .post(grants::create)
                .delete(grants::remove),
        )
        .route("/grants/vocabulary", get(grants::vocabulary))
        .route("/grants/presets/{name}", post(grant_flows::apply_preset))
        .route(
            "/grants/blocks/{tenant}",
            axum::routing::put(cross_requests::block).delete(cross_requests::unblock),
        )
        .route("/access/explain", get(grant_flows::explain))
        .route("/grants/requests", get(requests::list))
        .route("/grants/requests/{id}/approve", post(requests::approve))
        .route("/grants/requests/{id}/deny", post(requests::deny))
        .route("/grant-requests", post(requests::create))
        .route("/access", get(access::view))
        .route("/audit", get(audit::list))
        .route("/audit/summary", get(audit::summary))
        .route("/audit/facets", get(audit::facets))
        .route(
            "/audit/verify",
            post(crate::console::governance::verify::verify),
        )
        .route(
            "/audit/retention",
            get(crate::console::governance::retention::get)
                .put(crate::console::governance::retention::put),
        )
        .route(
            "/audit/retention/pending",
            axum::routing::delete(crate::console::governance::retention::cancel),
        )
        .route(
            "/audit/sink",
            get(crate::console::governance::sink::get)
                .put(crate::console::governance::sink::put)
                .delete(crate::console::governance::sink::delete),
        )
        .route(
            "/audit/sink/test",
            post(crate::console::governance::sink::test),
        )
        .route("/me/sessions", get(me::sessions).delete(me::revoke_others))
        .route("/me/sessions/{id}", delete(me::revoke_session))
        .route("/me/passkeys", get(me::passkeys))
        .route(
            "/me/sign-in-methods",
            get(crate::console::signin::routes::list),
        )
        .route(
            "/me/sign-in-methods/{provider}",
            post(crate::console::signin::routes::link)
                .delete(crate::console::signin::routes::unlink),
        )
        .route("/me/reauth", post(crate::console::signin::routes::reauth))
        .route(
            "/me/passkeys/{id}",
            patch(me::rename_passkey).delete(me::remove_passkey),
        )
        .route("/me/tokens", get(tokens::list).post(tokens::create))
        .route("/me/tokens/{id}", delete(tokens::revoke))
        .route("/me/clients", get(clients::list))
        .route("/me/clients/pending", get(clients::pending))
        .route(
            "/me/clients/pending/{id}/{verb}",
            post(clients::decide_pending),
        )
        .route("/me/clients/{client_id}", delete(clients::disconnect))
        .route("/signup-invites", get(invites::list).post(invites::mint))
        .route("/signup-invites/send", post(invites::send))
        .route("/signup-invites/{id}", delete(invites::revoke))
        .route("/me/org", get(org::get_name).put(org::set_name))
        .route("/members", get(tenant::members::list))
        .route(
            "/members/{user_id}",
            get(tenant::profiles::member)
                .patch(tenant::members::patch_member)
                .delete(tenant::members::remove),
        )
        .route(
            "/members/invites",
            get(tenant::members::list_invites).post(tenant::members::create_invite),
        )
        .route(
            "/members/invites/{id}",
            delete(tenant::members::revoke_invite),
        )
        .route("/members/accept", post(tenant::members::accept))
        .route(
            "/members/invites/preview",
            post(tenant::profiles::preview_invite),
        )
        .route(
            "/me/member-of",
            get(tenant::profiles::get_member_of).put(tenant::profiles::put_member_of),
        )
        .route("/org-links", get(tenant::org_links::list))
        .route(
            "/org-links/policy",
            axum::routing::put(tenant::org_links::set_policy),
        )
        .route(
            "/org-links/{peer}",
            axum::routing::put(tenant::org_links::put_terms).delete(tenant::org_links::remove),
        )
        .route(
            "/org-links/{peer}/block",
            axum::routing::put(tenant::org_links::block).delete(tenant::org_links::unblock),
        )
        .route(
            "/org-services",
            get(tenant::org_services::list).post(tenant::org_services::add),
        )
        .route(
            "/org-services/directory",
            get(tenant::org_services::directory),
        )
        .route(
            "/org-services/{id}",
            delete(tenant::org_services::unpublish),
        )
        .route(
            "/agent-joins",
            get(tenant::agent_joins::list).post(tenant::agent_joins::redeem),
        )
        .route(
            "/agent-joins/codes",
            get(tenant::agent_joins::list_codes).post(tenant::agent_joins::create_code),
        )
        .route(
            "/agent-joins/codes/{id}",
            delete(tenant::agent_joins::revoke_code),
        )
        .route("/agent-joins/lookup", post(tenant::agent_joins::lookup))
        .route("/agent-joins/{id}", get(tenant::agent_joins::status))
        .route(
            "/agent-joins/{id}/approve",
            post(tenant::agent_joins::approve),
        )
        .route(
            "/agent-joins/{id}/reject",
            post(tenant::agent_joins::reject),
        )
        .route("/me/tenants", get(tenant::members::my_tenants))
        .route("/orgs", get(tenant::orgs::list).post(tenant::orgs::create))
        .route(
            "/orgs/{id}",
            get(tenant::orgs::get_one)
                .patch(tenant::orgs::rename)
                .delete(tenant::orgs::remove),
        )
        .route("/orgs/{id}/leave", post(tenant::orgs::leave))
        .route(
            "/me/notifications",
            get(tenant::notifications::get).put(tenant::notifications::put),
        )
        .route("/danger", get(tenant::danger::state))
        .route(
            "/danger/delete-tenant/cancel",
            post(tenant::danger::cancel_delete),
        )
        .route("/danger/{action}", post(tenant::danger::request))
        .route("/danger/{action}/confirm", post(tenant::danger::confirm))
        .route("/permissions/agents", get(perm::agents::list))
        .route(
            "/permissions/agents/{id}",
            get(perm::agents::get_one).put(perm::agents::edit),
        )
        .route(
            "/agents/me/avatar",
            put(perm::agents::set_own_avatar).delete(perm::agents::clear_own_avatar),
        )
        .route(
            "/permissions/agents/{id}/avatar",
            put(perm::agents::set_avatar).delete(perm::agents::clear_avatar),
        )
        .route(
            "/permissions/agents/{id}/admin",
            put(perm::agents::set_admin),
        )
        .route("/permissions/agents/{id}/grants", get(perm::grants::view))
        .route(
            "/permissions/vocabulary",
            get(perm::grants::services_vocabulary),
        )
        .route(
            "/permissions/reports-to",
            get(perm::reports::list).put(perm::reports::set),
        )
        .route("/permissions/matrix", get(perm::matrix::view))
        .route(
            "/permissions/messaging-policy",
            get(perm::messaging_policy::get).put(perm::messaging_policy::put_default),
        )
        .route(
            "/permissions/messaging-policy/locks",
            put(perm::messaging_policy::put_lock),
        )
        .route(
            "/permissions/changes",
            get(perm::changes::list)
                .post(perm::changes::stage)
                .delete(perm::changes::discard_all),
        )
        .route("/permissions/changes/review", get(perm::changes::review))
        .route("/permissions/changes/apply", post(perm::changes::apply))
        .route("/permissions/changes/{id}", delete(perm::changes::discard))
        .route("/audit/search", get(perm::audit_view::search))
        .route("/audit/actions", get(perm::audit_view::facets))
        .route("/me/export", post(deletion::export::export))
        .route(
            "/me/photo",
            axum::routing::put(profile::put_photo).delete(profile::delete_photo),
        )
        .route("/agent-instances/{id}/name", patch(profile::rename_agent))
        .route("/me/delete", post(deletion::account::request))
        .route("/me/delete/confirm", post(deletion::account::confirm))
        .route("/me/delete/cancel", post(deletion::account::cancel))
        .route(
            "/audit/erasure-holds/{user_id}",
            axum::routing::put(deletion::account::hold).delete(deletion::account::hold),
        )
        .route(
            "/agent-instances/{id}/remove",
            post(deletion::agent::request),
        )
        .route(
            "/agent-instances/{id}/remove/confirm",
            post(deletion::agent::confirm),
        )
        .route("/subscriptions/{id}/pause", post(subscriptions::pause))
        .route("/subscriptions/{id}/resume", post(subscriptions::resume))
}
