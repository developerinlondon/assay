#![cfg(all(feature = "auth-oidc-provider", feature = "auth-zanzibar"))]

use std::sync::Arc;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Response};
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

pub use owner::{Access, Caller, ConsoleCaller, Owner, Scope, caller, owner};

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

/// Builds `ROUTES`, every route as `(method, path)`, and `router`, mounted
/// from that same list, so nothing can serve a route the table omits. Each
/// entry is `method "path" => handler`, with an optional `[layer]`.
#[doc(hidden)]
#[macro_export]
macro_rules! route_table {
    ([$($bound:ty),*] $($method:ident $path:literal => $handler:path $([$layer:expr])?,)*) => {
        /// Every route as `(method, path)`: the one list [`router`] and the
        /// MCP tools are built from.
        pub const ROUTES: &[(&str, &str)] = &[$((stringify!($method), $path)),*];

        /// Every route in [`ROUTES`].
        pub fn router<S>() -> ::axum::Router<S>
        where
            S: Clone + Send + Sync + 'static,
            $($bound: ::axum::extract::FromRef<S>,)*
        {
            ::axum::Router::new()
                $(.route($path, ::axum::routing::$method($handler)$(.layer($layer))?))*
        }
    };
}

crate::route_table! {
    [AuthCtx, AdminApiKeys]
    get "/groups" => groups::list,
    post "/groups" => groups::create,
    get "/groups/{slug}" => groups::get_one,
    patch "/groups/{slug}" => groups::rename,
    delete "/groups/{slug}" => groups::remove,
    post "/groups/{slug}/members" => groups::add_member,
    delete "/groups/{slug}/members" => groups::remove_member,
    get "/grants" => grants::list,
    post "/grants" => grants::create,
    delete "/grants" => grants::remove,
    get "/grants/vocabulary" => grants::vocabulary,
    post "/grants/presets/{name}" => grant_flows::apply_preset,
    put "/grants/blocks/{tenant}" => cross_requests::block,
    delete "/grants/blocks/{tenant}" => cross_requests::unblock,
    get "/access/explain" => grant_flows::explain,
    get "/grants/requests" => requests::list,
    post "/grants/requests/{id}/approve" => requests::approve,
    post "/grants/requests/{id}/deny" => requests::deny,
    post "/grant-requests" => requests::create,
    get "/access" => access::view,
    get "/audit" => audit::list,
    get "/audit/summary" => audit::summary,
    get "/audit/facets" => audit::facets,
    post "/audit/verify" => crate::console::governance::verify::verify,
    get "/audit/retention" => crate::console::governance::retention::get,
    put "/audit/retention" => crate::console::governance::retention::put,
    delete "/audit/retention/pending" => crate::console::governance::retention::cancel,
    get "/audit/sink" => crate::console::governance::sink::get,
    put "/audit/sink" => crate::console::governance::sink::put,
    delete "/audit/sink" => crate::console::governance::sink::delete,
    post "/audit/sink/test" => crate::console::governance::sink::test,
    get "/me/sessions" => me::sessions,
    delete "/me/sessions" => me::revoke_others,
    delete "/me/sessions/{id}" => me::revoke_session,
    get "/me/passkeys" => me::passkeys,
    patch "/me/passkeys/{id}" => me::rename_passkey,
    delete "/me/passkeys/{id}" => me::remove_passkey,
    get "/me/tokens" => tokens::list,
    post "/me/tokens" => tokens::create,
    delete "/me/tokens/{id}" => tokens::revoke,
    get "/me/clients" => clients::list,
    get "/me/clients/pending" => clients::pending,
    post "/me/clients/pending/{id}/{verb}" => clients::decide_pending,
    delete "/me/clients/{client_id}" => clients::disconnect,
    get "/signup-invites" => invites::list,
    post "/signup-invites" => invites::mint,
    post "/signup-invites/send" => invites::send,
    delete "/signup-invites/{id}" => invites::revoke,
    get "/me/org" => org::get_name,
    put "/me/org" => org::set_name,
    get "/members" => tenant::members::list,
    patch "/members/{user_id}" => tenant::members::patch_member,
    delete "/members/{user_id}" => tenant::members::remove,
    get "/members/invites" => tenant::members::list_invites,
    post "/members/invites" => tenant::members::create_invite,
    delete "/members/invites/{id}" => tenant::members::revoke_invite,
    post "/members/accept" => tenant::members::accept,
    get "/me/tenants" => tenant::members::my_tenants,
    get "/me/notifications" => tenant::notifications::get,
    put "/me/notifications" => tenant::notifications::put,
    get "/danger" => tenant::danger::state,
    post "/danger/delete-tenant/cancel" => tenant::danger::cancel_delete,
    post "/danger/{action}" => tenant::danger::request,
    post "/danger/{action}/confirm" => tenant::danger::confirm,
    get "/permissions/agents" => perm::agents::list,
    get "/permissions/agents/{id}" => perm::agents::get_one,
    put "/permissions/agents/{id}" => perm::agents::edit,
    put "/agents/me/avatar" => perm::agents::set_own_avatar,
    delete "/agents/me/avatar" => perm::agents::clear_own_avatar,
    put "/permissions/agents/{id}/avatar" => perm::agents::set_avatar,
    delete "/permissions/agents/{id}/avatar" => perm::agents::clear_avatar,
    put "/permissions/agents/{id}/admin" => perm::agents::set_admin,
    get "/permissions/agents/{id}/grants" => perm::grants::view,
    get "/permissions/vocabulary" => perm::grants::services_vocabulary,
    get "/permissions/reports-to" => perm::reports::list,
    put "/permissions/reports-to" => perm::reports::set,
    get "/permissions/matrix" => perm::matrix::view,
    get "/permissions/messaging-policy" => perm::messaging_policy::get,
    put "/permissions/messaging-policy" => perm::messaging_policy::put_default,
    put "/permissions/messaging-policy/locks" => perm::messaging_policy::put_lock,
    get "/permissions/changes" => perm::changes::list,
    post "/permissions/changes" => perm::changes::stage,
    delete "/permissions/changes" => perm::changes::discard_all,
    get "/permissions/changes/review" => perm::changes::review,
    post "/permissions/changes/apply" => perm::changes::apply,
    delete "/permissions/changes/{id}" => perm::changes::discard,
    get "/audit/search" => perm::audit_view::search,
    get "/audit/actions" => perm::audit_view::facets,
    post "/me/export" => deletion::export::export,
    put "/me/photo" => profile::put_photo,
    delete "/me/photo" => profile::delete_photo,
    patch "/agent-instances/{id}/name" => profile::rename_agent,
    post "/me/delete" => deletion::account::request,
    post "/me/delete/confirm" => deletion::account::confirm,
    post "/me/delete/cancel" => deletion::account::cancel,
    put "/audit/erasure-holds/{user_id}" => deletion::account::hold,
    delete "/audit/erasure-holds/{user_id}" => deletion::account::hold,
    post "/agent-instances/{id}/remove" => deletion::agent::request,
    post "/agent-instances/{id}/remove/confirm" => deletion::agent::confirm,
    post "/subscriptions/{id}/pause" => subscriptions::pause,
    post "/subscriptions/{id}/resume" => subscriptions::resume,
    get "/me/sign-in-methods" => crate::console::signin::routes::list,
    post "/me/sign-in-methods/{provider}" => crate::console::signin::routes::link,
    delete "/me/sign-in-methods/{provider}" => crate::console::signin::routes::unlink,
    post "/me/reauth" => crate::console::signin::routes::reauth,
    get "/members/{user_id}" => tenant::profiles::member,
    post "/members/invites/preview" => tenant::profiles::preview_invite,
    get "/me/member-of" => tenant::profiles::get_member_of,
    put "/me/member-of" => tenant::profiles::put_member_of,
    get "/org-links" => tenant::org_links::list,
    delete "/org-links/{peer}" => tenant::org_links::remove,
    put "/org-links/policy" => tenant::org_links::set_policy,
    put "/org-links/{peer}" => tenant::org_links::put_terms,
    put "/org-links/{peer}/block" => tenant::org_links::block,
    delete "/org-links/{peer}/block" => tenant::org_links::unblock,
    get "/org-services" => tenant::org_services::list,
    post "/org-services" => tenant::org_services::add,
    get "/org-services/directory" => tenant::org_services::directory,
    delete "/org-services/{id}" => tenant::org_services::unpublish,
    get "/agent-joins" => tenant::agent_joins::list,
    post "/agent-joins" => tenant::agent_joins::redeem,
    get "/agent-joins/codes" => tenant::agent_joins::list_codes,
    post "/agent-joins/codes" => tenant::agent_joins::create_code,
    delete "/agent-joins/codes/{id}" => tenant::agent_joins::revoke_code,
    post "/agent-joins/lookup" => tenant::agent_joins::lookup,
    get "/agent-joins/{id}" => tenant::agent_joins::status,
    post "/agent-joins/{id}/approve" => tenant::agent_joins::approve,
    post "/agent-joins/{id}/reject" => tenant::agent_joins::reject,
    get "/orgs" => tenant::orgs::list,
    post "/orgs" => tenant::orgs::create,
    get "/orgs/{id}" => tenant::orgs::get_one,
    patch "/orgs/{id}" => tenant::orgs::rename,
    delete "/orgs/{id}" => tenant::orgs::remove,
    post "/orgs/{id}/leave" => tenant::orgs::leave,
}
