//! Write-time rules for grant objects and subjects. Zanzibar stores any
//! string; the tenant API is what keeps every object and subject inside the
//! caller's tenant.

use axum::http::StatusCode;
use axum::response::Response;

use super::{console_store, fail, internal};
use crate::ctx::AuthCtx;
use crate::principal::{
    AGENT_TYPE, GROUP_TYPE, MEMBER_RELATION, SERVICE_TYPE, USER_TYPE, parse_did,
};
use crate::zanzibar::{ObjectRef, SubjectRef, Tuple, TupleFilter, ZanzibarStore};

const PAGE: i64 = 1000;
const MAX_PAGES: i64 = 50;

pub fn group_object(tenant: &str, slug: &str) -> ObjectRef {
    ObjectRef::new(GROUP_TYPE, format!("{tenant}/{slug}"))
}

pub fn group_userset(tenant: &str, slug: &str) -> SubjectRef {
    SubjectRef::userset(GROUP_TYPE, format!("{tenant}/{slug}"), MEMBER_RELATION)
}

/// `true` when the slug part is a valid group slug: `[a-z0-9-]`, 1 to 64.
pub fn valid_slug(slug: &str) -> bool {
    (1..=64).contains(&slug.len())
        && slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// String-level ownership: does this subject name a principal or group of
/// `tenant`? Used to filter and to allow deleting tuples whose principal is
/// no longer active.
pub fn subject_in_tenant(subject: &SubjectRef, tenant: &str) -> bool {
    match (subject.subject_type.as_str(), subject.subject_rel.as_str()) {
        (AGENT_TYPE, "") => parse_did(&subject.subject_id).is_some_and(|(t, _)| t == tenant),
        (USER_TYPE, "") => subject.subject_id == tenant,
        (GROUP_TYPE, MEMBER_RELATION) => subject
            .subject_id
            .split_once('/')
            .is_some_and(|(t, slug)| t == tenant && valid_slug(slug)),
        _ => false,
    }
}

fn bad_subject() -> Box<Response> {
    fail(
        StatusCode::BAD_REQUEST,
        "subject must be an active agent of your tenant, user:<you>, or one of your groups as agentid_group:<tenant>/<slug>#member",
    )
}

/// Parse and check a subject for a new tuple: an active agent of `tenant`,
/// the tenant's owner, or an existing group of `tenant`.
pub async fn live_subject(
    ctx: &AuthCtx,
    tenant: &str,
    raw: &str,
) -> Result<SubjectRef, Box<Response>> {
    let subject = SubjectRef::parse(raw.trim()).ok_or_else(bad_subject)?;
    if !subject_in_tenant(&subject, tenant) {
        return Err(bad_subject());
    }
    match subject.subject_type.as_str() {
        AGENT_TYPE => {
            let store = crate::agent_identity::identity_store(ctx)?;
            let instance = store
                .get_instance_by_did(&subject.subject_id)
                .await
                .map_err(|e| internal("look up agent", e))?;
            match instance {
                Some(i) if i.tenant_id == tenant && i.status == "active" => Ok(subject),
                _ => Err(bad_subject()),
            }
        }
        GROUP_TYPE => {
            let (_, slug) = subject.subject_id.split_once('/').ok_or_else(bad_subject)?;
            let group = console_store(ctx)?
                .get_group(tenant, slug)
                .await
                .map_err(|e| internal("look up group", e))?;
            group.map(|_| subject).ok_or_else(bad_subject)
        }
        _ => Ok(subject),
    }
}

/// How the caller relates to a grant object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectScope {
    /// The object belongs to the caller's tenant.
    Owned,
    /// Another tenant's service the caller subscribes to: the caller may
    /// grant and see only its own principals.
    Subscribed,
}

fn bad_object() -> Box<Response> {
    fail(
        StatusCode::BAD_REQUEST,
        "object must be agentid_agent:<your agent DID> for message_send, or agentid_service:<a service DID you own or subscribe to> for consumer",
    )
}

/// Check that `relation` on `raw` is a grant the caller may manage. With
/// `live`, the object must exist now (writes); without, ownership by name
/// is enough (deletes and listings of stale tuples).
pub async fn grant_object(
    ctx: &AuthCtx,
    tenant: &str,
    raw: &str,
    relation: &str,
    live: bool,
) -> Result<(ObjectRef, ObjectScope), Box<Response>> {
    let object = ObjectRef::parse(raw.trim()).ok_or_else(bad_object)?;
    let kind = crate::console::vocabulary::grant_kind(relation).ok_or_else(|| {
        fail(
            StatusCode::BAD_REQUEST,
            "relation is not in the grant vocabulary (GET /grants/vocabulary)",
        )
    })?;
    let expected = kind.object_type;
    if object.object_type != expected {
        return Err(bad_object());
    }
    let owned_by_name = parse_did(&object.object_id).is_some_and(|(t, _)| t == tenant);
    if owned_by_name {
        if live {
            let store = crate::agent_identity::identity_store(ctx)?;
            let instance = store
                .get_instance_by_did(&object.object_id)
                .await
                .map_err(|e| internal("look up object", e))?;
            if !instance.is_some_and(|i| i.tenant_id == tenant && i.status == "active") {
                return Err(bad_object());
            }
        }
        return Ok((object, ObjectScope::Owned));
    }
    if expected == SERVICE_TYPE && subscribes_to(ctx, tenant, &object.object_id, live).await? {
        return Ok((object, ObjectScope::Subscribed));
    }
    Err(bad_object())
}

async fn subscribes_to(
    ctx: &AuthCtx,
    tenant: &str,
    service_did: &str,
    active_only: bool,
) -> Result<bool, Box<Response>> {
    let store = crate::agent_identity::identity_store(ctx)?;
    let rows = store
        .list_subscriptions_for_service(service_did, Some(tenant))
        .await
        .map_err(|e| internal("list subscriptions", e))?;
    Ok(rows
        .iter()
        .any(|s| s.subscriber_tenant_id == tenant && (!active_only || s.status == "active")))
}

/// Every tuple matching `filter`, across pages. Bounded so a runaway
/// object cannot pin a request.
pub async fn all_tuples(
    z: &dyn ZanzibarStore,
    mut filter: TupleFilter,
) -> Result<Vec<Tuple>, Box<Response>> {
    let mut out = Vec::new();
    for page in 0..MAX_PAGES {
        filter.limit = Some(PAGE);
        filter.offset = Some(page * PAGE);
        let rows = z
            .list_tuples(&filter)
            .await
            .map_err(|e| internal("list tuples", e))?;
        let n = rows.len() as i64;
        out.extend(rows);
        if n < PAGE {
            break;
        }
    }
    Ok(out)
}

pub fn object_filter(object: &ObjectRef, relation: Option<&str>) -> TupleFilter {
    TupleFilter {
        object_type: Some(object.object_type.clone()),
        object_id: Some(object.object_id.clone()),
        relation: relation.map(str::to_string),
        ..TupleFilter::default()
    }
}

pub fn subject_filter(subject: &SubjectRef, object_type: Option<&str>) -> TupleFilter {
    TupleFilter {
        object_type: object_type.map(str::to_string),
        subject_type: Some(subject.subject_type.clone()),
        subject_id: Some(subject.subject_id.clone()),
        ..TupleFilter::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ownership_by_name_never_crosses_tenants() {
        let mine = SubjectRef::direct(AGENT_TYPE, "did:web:identity.example.test:usr_a:k1");
        let theirs = SubjectRef::direct(AGENT_TYPE, "did:web:identity.example.test:usr_b:k1");
        assert!(subject_in_tenant(&mine, "usr_a"));
        assert!(!subject_in_tenant(&theirs, "usr_a"));
        assert!(subject_in_tenant(
            &SubjectRef::direct(USER_TYPE, "usr_a"),
            "usr_a"
        ));
        assert!(!subject_in_tenant(
            &SubjectRef::direct(USER_TYPE, "usr_b"),
            "usr_a"
        ));
        assert!(subject_in_tenant(&group_userset("usr_a", "ops"), "usr_a"));
        assert!(!subject_in_tenant(&group_userset("usr_b", "ops"), "usr_a"));
        let bare_group = SubjectRef::direct(GROUP_TYPE, "usr_a/ops");
        assert!(!subject_in_tenant(&bare_group, "usr_a"));
        let legacy = SubjectRef::userset(GROUP_TYPE, "ops", MEMBER_RELATION);
        assert!(!subject_in_tenant(&legacy, "usr_a"));
    }

    #[test]
    fn slugs_are_lowercase_and_bounded() {
        assert!(valid_slug("builders-2"));
        assert!(!valid_slug(""));
        assert!(!valid_slug("Builders"));
        assert!(!valid_slug("a/b"));
        assert!(!valid_slug(&"a".repeat(65)));
    }
}
