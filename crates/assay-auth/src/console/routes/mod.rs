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

pub use owner::{Access, Caller, ConsoleCaller, Owner, Scope, agent_instance, caller, owner};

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

/// One `ROUTES` row: method, path, permission, and the path parameter
/// naming the Org (`org`) or the object acted on.
pub type Route = (
    &'static str,
    &'static str,
    &'static str,
    Option<(&'static str, &'static str)>,
);

/// Builds `ROUTES` and `router`, mounted from that same list, so nothing
/// can serve a route the table omits. Each entry is
/// `method "path" => handler ["permission" kind = "param"]`, the target
/// optional, then an optional `[layer]`.
#[doc(hidden)]
#[macro_export]
macro_rules! route_table {
    ([$($bound:ty),*] $($method:ident $path:literal => $handler:path [$action:literal $($kind:ident = $param:literal)?] $([$layer:expr])?,)*) => {
        /// Every route: the one list [`router`] and the MCP tools are built
        /// from.
        pub const ROUTES: &[$crate::console::routes::Route] = &[
            $((stringify!($method), $path, $action, $crate::route_table!(@target $($kind = $param)?))),*
        ];

        /// Every route in [`ROUTES`], each run with its permission in scope.
        pub fn router<S>() -> ::axum::Router<S>
        where
            S: Clone + Send + Sync + 'static,
            $($bound: ::axum::extract::FromRef<S>,)*
        {
            ::axum::Router::new()
                $(.route(
                    $path,
                    ::axum::routing::$method($handler)
                        $(.layer($layer))?
                        .layer(::axum::middleware::from_fn(|req: ::axum::extract::Request, next: ::axum::middleware::Next| {
                            $crate::authz::need::scope(
                                $action,
                                $crate::route_table!(@target $($kind = $param)?),
                                req,
                                next,
                            )
                        })),
                ))*
        }
    };
    (@target) => { None };
    (@target $kind:ident = $param:literal) => { Some((stringify!($kind), $param)) };
}

crate::route_table! {
    [AuthCtx, AdminApiKeys]
    get "/groups" => groups::list ["groups.read"],
    post "/groups" => groups::create ["groups.manage"],
    get "/groups/{slug}" => groups::get_one ["groups.read" group = "slug"],
    patch "/groups/{slug}" => groups::rename ["groups.manage" group = "slug"],
    delete "/groups/{slug}" => groups::remove ["groups.manage" group = "slug"],
    post "/groups/{slug}/members" => groups::add_member ["groups.manage" group = "slug"],
    delete "/groups/{slug}/members" => groups::remove_member ["groups.manage" group = "slug"],
    get "/authz-grants" => crate::authz::routes::list ["authz.read"],
    get "/authz-grants/policies" => crate::authz::routes::policies ["authz.read"],
    post "/authz-grants" => crate::authz::routes::change_handler ["authz.manage"],
    delete "/authz-grants" => crate::authz::routes::change_handler ["authz.manage"],
    get "/grants" => grants::list ["grants.read"],
    post "/grants" => grants::create ["grants.manage"],
    delete "/grants" => grants::remove ["grants.manage"],
    get "/grants/vocabulary" => grants::vocabulary ["grants.read"],
    post "/grants/presets/{name}" => grant_flows::apply_preset ["grants.manage"],
    put "/grants/blocks/{tenant}" => cross_requests::block ["grants.manage"],
    delete "/grants/blocks/{tenant}" => cross_requests::unblock ["grants.manage"],
    get "/access/explain" => grant_flows::explain ["access.explain"],
    get "/grants/requests" => requests::list ["grants.read"],
    post "/grants/requests/{id}/approve" => requests::approve ["grants.manage" request = "id"],
    post "/grants/requests/{id}/deny" => requests::deny ["grants.manage" request = "id"],
    post "/grant-requests" => requests::create ["self"],
    get "/access" => access::view ["grants.read"],
    get "/audit" => audit::list ["audit.read"],
    get "/audit/summary" => audit::summary ["audit.read"],
    get "/audit/facets" => audit::facets ["audit.read"],
    post "/audit/verify" => crate::console::governance::verify::verify ["audit.govern"],
    get "/audit/retention" => crate::console::governance::retention::get ["audit.govern"],
    put "/audit/retention" => crate::console::governance::retention::put ["audit.govern"],
    delete "/audit/retention/pending" => crate::console::governance::retention::cancel ["audit.govern"],
    get "/audit/sink" => crate::console::governance::sink::get ["audit.govern"],
    put "/audit/sink" => crate::console::governance::sink::put ["audit.govern"],
    delete "/audit/sink" => crate::console::governance::sink::delete ["audit.govern"],
    post "/audit/sink/test" => crate::console::governance::sink::test ["audit.govern"],
    get "/me/sessions" => me::sessions ["self"],
    delete "/me/sessions" => me::revoke_others ["self"],
    delete "/me/sessions/{id}" => me::revoke_session ["self"],
    get "/me/passkeys" => me::passkeys ["self"],
    patch "/me/passkeys/{id}" => me::rename_passkey ["self"],
    delete "/me/passkeys/{id}" => me::remove_passkey ["self"],
    get "/me/tokens" => tokens::list ["self"],
    post "/me/tokens" => tokens::create ["self"],
    delete "/me/tokens/{id}" => tokens::revoke ["self"],
    get "/me/clients" => clients::list ["clients.manage"],
    get "/me/clients/pending" => clients::pending ["clients.manage"],
    post "/me/clients/pending/{id}/{verb}" => clients::decide_pending ["clients.manage"],
    delete "/me/clients/{client_id}" => clients::disconnect ["clients.manage"],
    get "/signup-invites" => invites::list ["self"],
    post "/signup-invites" => invites::mint ["self"],
    post "/signup-invites/send" => invites::send ["self"],
    delete "/signup-invites/{id}" => invites::revoke ["self"],
    get "/me/org" => org::get_name ["self"],
    put "/me/org" => org::set_name ["self"],
    get "/members" => tenant::members::list ["members.read"],
    patch "/members/{user_id}" => tenant::members::patch_member ["members.patch" member = "user_id"],
    delete "/members/{user_id}" => tenant::members::remove ["members.remove" member = "user_id"],
    get "/members/invites" => tenant::members::list_invites ["invites.manage"],
    post "/members/invites" => tenant::members::create_invite ["invites.manage"],
    delete "/members/invites/{id}" => tenant::members::revoke_invite ["invites.manage" invite = "id"],
    post "/members/accept" => tenant::members::accept ["self"],
    get "/me/notifications" => tenant::notifications::get ["self"],
    put "/me/notifications" => tenant::notifications::put ["self"],
    get "/danger" => tenant::danger::state ["danger.manage"],
    post "/danger/delete-tenant/cancel" => tenant::danger::cancel_delete ["danger.manage"],
    post "/danger/{action}" => tenant::danger::request ["danger.manage"],
    post "/danger/{action}/confirm" => tenant::danger::confirm ["danger.manage"],
    get "/permissions/agents" => perm::agents::list ["agents.read"],
    get "/permissions/agents/{id}" => perm::agents::get_one ["agents.read" agent = "id"],
    put "/permissions/agents/{id}" => perm::agents::edit ["agents.manage" agent = "id"],
    put "/agents/me/avatar" => perm::agents::set_own_avatar ["self"],
    delete "/agents/me/avatar" => perm::agents::clear_own_avatar ["self"],
    put "/permissions/agents/{id}/avatar" => perm::agents::set_avatar ["agents.manage" agent = "id"],
    delete "/permissions/agents/{id}/avatar" => perm::agents::clear_avatar ["agents.manage" agent = "id"],
    put "/permissions/agents/{id}/admin" => perm::agents::set_admin ["agents.manage" agent = "id"],
    get "/permissions/agents/{id}/grants" => perm::grants::view ["agents.read" agent = "id"],
    get "/permissions/vocabulary" => perm::grants::services_vocabulary ["grants.read"],
    get "/permissions/reports-to" => perm::reports::list ["grants.read"],
    put "/permissions/reports-to" => perm::reports::set ["grants.manage"],
    get "/permissions/matrix" => perm::matrix::view ["grants.read"],
    get "/permissions/messaging-policy" => perm::messaging_policy::get ["grants.read"],
    put "/permissions/messaging-policy" => perm::messaging_policy::put_default ["grants.manage"],
    put "/permissions/messaging-policy/locks" => perm::messaging_policy::put_lock ["grants.manage"],
    get "/permissions/changes" => perm::changes::list ["grants.read"],
    post "/permissions/changes" => perm::changes::stage ["grants.manage"],
    delete "/permissions/changes" => perm::changes::discard_all ["grants.manage"],
    get "/permissions/changes/review" => perm::changes::review ["grants.read"],
    post "/permissions/changes/apply" => perm::changes::apply ["grants.manage"],
    delete "/permissions/changes/{id}" => perm::changes::discard ["grants.manage"],
    get "/audit/search" => perm::audit_view::search ["audit.read"],
    get "/audit/actions" => perm::audit_view::facets ["audit.read"],
    post "/me/export" => deletion::export::export ["self"],
    put "/me/photo" => profile::put_photo ["self"],
    delete "/me/photo" => profile::delete_photo ["self"],
    patch "/agent-instances/{id}/name" => profile::rename_agent ["agents.rename" agent = "id"],
    post "/me/delete" => deletion::account::request ["self"],
    post "/me/delete/confirm" => deletion::account::confirm ["self"],
    post "/me/delete/cancel" => deletion::account::cancel ["self"],
    put "/audit/erasure-holds/{user_id}" => deletion::account::hold ["audit.govern"],
    delete "/audit/erasure-holds/{user_id}" => deletion::account::hold ["audit.govern"],
    post "/agent-instances/{id}/remove" => deletion::agent::request ["agents.remove" agent = "id"],
    post "/agent-instances/{id}/remove/confirm" => deletion::agent::confirm ["agents.remove" agent = "id"],
    post "/subscriptions/{id}/pause" => subscriptions::pause ["subscriptions.manage"],
    post "/subscriptions/{id}/resume" => subscriptions::resume ["subscriptions.manage"],
    get "/me/sign-in-methods" => crate::console::signin::routes::list ["self"],
    post "/me/sign-in-methods/{provider}" => crate::console::signin::routes::link ["self"],
    delete "/me/sign-in-methods/{provider}" => crate::console::signin::routes::unlink ["self"],
    post "/me/reauth" => crate::console::signin::routes::reauth ["self"],
    get "/members/{user_id}" => tenant::profiles::member ["members.read" member = "user_id"],
    post "/members/invites/preview" => tenant::profiles::preview_invite ["open"],
    get "/me/member-of" => tenant::profiles::get_member_of ["self"],
    put "/me/member-of" => tenant::profiles::put_member_of ["self"],
    get "/org-links" => tenant::org_links::list ["org_links.read"],
    delete "/org-links/{peer}" => tenant::org_links::remove ["org_links.manage"],
    put "/org-links/policy" => tenant::org_links::set_policy ["org_links.manage"],
    put "/org-links/{peer}" => tenant::org_links::put_terms ["org_links.manage"],
    put "/org-links/{peer}/block" => tenant::org_links::block ["org_links.manage"],
    delete "/org-links/{peer}/block" => tenant::org_links::unblock ["org_links.manage"],
    get "/org-services" => tenant::org_services::list ["services.read"],
    post "/org-services" => tenant::org_services::add ["services.add"],
    get "/org-services/directory" => tenant::org_services::directory ["services.read"],
    delete "/org-services/{id}" => tenant::org_services::unpublish ["services.unpublish" service = "id"],
    get "/agent-joins" => tenant::agent_joins::list ["joins.manage"],
    post "/agent-joins" => tenant::agent_joins::redeem ["open"],
    get "/agent-joins/codes" => tenant::agent_joins::list_codes ["joins.manage"],
    post "/agent-joins/codes" => tenant::agent_joins::create_code ["joins.manage"],
    delete "/agent-joins/codes/{id}" => tenant::agent_joins::revoke_code ["joins.manage"],
    post "/agent-joins/lookup" => tenant::agent_joins::lookup ["open"],
    get "/agent-joins/{id}" => tenant::agent_joins::status ["open"],
    post "/agent-joins/{id}/approve" => tenant::agent_joins::approve ["joins.manage" join = "id"],
    post "/agent-joins/{id}/reject" => tenant::agent_joins::reject ["joins.manage" join = "id"],
    get "/orgs" => tenant::orgs::list ["self"],
    post "/orgs" => tenant::orgs::create ["self"],
    get "/orgs/{id}" => tenant::orgs::get_one ["org.read" org = "id"],
    patch "/orgs/{id}" => tenant::orgs::rename ["org.rename" org = "id"],
    delete "/orgs/{id}" => tenant::orgs::remove ["org.delete" org = "id"],
    post "/orgs/{id}/leave" => tenant::orgs::leave ["org.leave" org = "id"],
    post "/orgs/{id}/role/check" => tenant::bindings::role_check ["open"],
    post "/orgs/{id}/service-bindings" => tenant::bindings::create ["bindings.manage" org = "id"],
    get "/orgs/{id}/service-bindings" => tenant::bindings::list ["bindings.read" org = "id"],
    delete "/orgs/{id}/service-bindings/{binding_id}" => tenant::bindings::remove ["bindings.manage" org = "id"],
    get "/services/{service_did}/org-binding" => tenant::bindings::for_service ["open"],
    get "/actor" => perm::actors::self_actor ["agents.read"],
    get "/actors" => perm::actors::list ["agents.read"],
}
