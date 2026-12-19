//! Agent persona (pronouns, voice) and icon. The public part is published;
//! the private voice part reaches only the owner tenant, the agent itself
//! and tenants holding an owner-approved subscription to the DID.

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use super::internal;
use super::proof::agent_caller;
use super::updates::{apply_update, caller_tenant, owned_instance};
use crate::agent_identity::{err, identity_store, resolve_actor};
use crate::ctx::AuthCtx;
use crate::state::AdminApiKeys;
use crate::store::lifecycle::{
    AgentIcon, AgentProfile, PersonaPrivate, PersonaPublic, ProfileUpdate, VoicePrivate,
    VoicePublic,
};
use crate::store::{AgentIdentityStore, AgentInstance};

pub const PERSONA_EXTENSION_URI: &str = "https://neutronid.ai/ext/persona/v1";
pub const PRONOUNS: [&str; 4] = ["he/him", "she/her", "it/its", "they/them"];
pub const MAX_ICON_BYTES: usize = 16 * 1024;
const MAX_TEXT: usize = 64;
const MAX_REF: usize = 200;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersonaPatch {
    pub public: Option<PersonaPublic>,
    pub private: Option<PersonaPrivate>,
}

type Validated = (Option<PersonaPublic>, Option<PersonaPrivate>);

impl PersonaPatch {
    pub fn validate(self) -> Result<Validated, String> {
        if let Some(p) = &self.public {
            validate_public(p)?;
        }
        if let Some(v) = self.private.as_ref().and_then(|p| p.voice.as_ref()) {
            validate_private_voice(v)?;
        }
        Ok((self.public, self.private))
    }
}

fn validate_public(p: &PersonaPublic) -> Result<(), String> {
    if let Some(pr) = &p.pronouns
        && !PRONOUNS.contains(&pr.as_str())
    {
        return Err(format!("pronouns must be one of {}", PRONOUNS.join(", ")));
    }
    let Some(VoicePublic {
        language,
        locale,
        accent,
        style,
    }) = &p.voice
    else {
        return Ok(());
    };
    if let Some(l) = language
        && !valid_language(l)
    {
        return Err("voice.language must be a 2-3 letter lowercase language code".into());
    }
    if let Some(l) = locale
        && !valid_locale(l)
    {
        return Err("voice.locale must be a BCP 47 tag such as en-GB".into());
    }
    text("voice.accent", accent.as_deref(), MAX_TEXT)?;
    text("voice.style", style.as_deref(), MAX_TEXT)
}

fn validate_private_voice(v: &VoicePrivate) -> Result<(), String> {
    text("voice.provider", v.provider.as_deref(), MAX_TEXT)?;
    text("voice.voice_id", v.voice_id.as_deref(), MAX_REF)?;
    text(
        "voice.cloned_voice_ref",
        v.cloned_voice_ref.as_deref(),
        MAX_REF,
    )?;
    if let Some(r) = v.rate
        && !(0.25..=4.0).contains(&r)
    {
        return Err("voice.rate must be between 0.25 and 4.0".into());
    }
    if let Some(p) = v.pitch
        && !(-20.0..=20.0).contains(&p)
    {
        return Err("voice.pitch must be between -20 and 20 semitones".into());
    }
    Ok(())
}

fn valid_language(l: &str) -> bool {
    (2..=3).contains(&l.len()) && l.bytes().all(|b| b.is_ascii_lowercase())
}

fn valid_locale(l: &str) -> bool {
    let mut parts = l.split('-');
    l.len() <= 35
        && parts.next().is_some_and(valid_language)
        && parts.all(|s| (2..=8).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric()))
}

fn text(field: &str, value: Option<&str>, max: usize) -> Result<(), String> {
    match value {
        Some(v)
            if v.trim().is_empty()
                || v.chars().count() > max
                || v.chars().any(char::is_control) =>
        {
            Err(format!("{field} must be 1-{max} printable characters"))
        }
        _ => Ok(()),
    }
}

/// The card extension entry; `None` when nothing public is set.
pub fn card_extension(profile: Option<&AgentProfile>) -> Option<Value> {
    let public = &profile?.persona_public;
    (*public != PersonaPublic::default())
        .then(|| json!({ "uri": PERSONA_EXTENSION_URI, "required": false, "params": public }))
}

/// Public and private parts, for callers entitled to both.
pub fn full_view(profile: Option<&AgentProfile>) -> Value {
    let p = profile.cloned().unwrap_or_default();
    json!({ "public": p.persona_public, "private": p.persona_private })
}

pub fn public_view(profile: Option<&AgentProfile>) -> Value {
    json!({ "public": profile.map(|p| p.persona_public.clone()).unwrap_or_default() })
}

/// Raster formats only, by magic number. SVG and anything scriptable is
/// refused.
pub fn sniff_icon(bytes: &[u8]) -> Result<&'static str, String> {
    if bytes.is_empty() || bytes.len() > MAX_ICON_BYTES {
        return Err(format!("icon must be 1-{MAX_ICON_BYTES} bytes"));
    }
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Ok("image/png");
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Ok("image/jpeg");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Ok("image/webp");
    }
    Err("icon must be PNG, JPEG or WebP".into())
}

pub fn icon_data_url(profile: Option<&AgentProfile>) -> Option<String> {
    let icon = profile?.icon.as_ref()?;
    Some(format!(
        "data:{};base64,{}",
        icon.content_type,
        data_encoding::BASE64.encode(&icon.bytes)
    ))
}

fn icon_update(body: Option<Bytes>) -> Result<ProfileUpdate, Box<Response>> {
    let icon = match body {
        Some(bytes) => {
            let content_type = sniff_icon(&bytes).map_err(|m| err(StatusCode::BAD_REQUEST, &m))?;
            Some(AgentIcon {
                content_type: content_type.to_string(),
                bytes: bytes.to_vec(),
            })
        }
        None => None,
    };
    Ok(ProfileUpdate {
        icon: Some(icon),
        ..ProfileUpdate::default()
    })
}

async fn set_icon(
    store: &dyn AgentIdentityStore,
    instance: &AgentInstance,
    body: Option<Bytes>,
    actor: &str,
) -> Result<Value, Box<Response>> {
    let update = icon_update(body)?;
    apply_update(store, instance, update, actor).await
}

async fn self_icon(ctx: AuthCtx, headers: HeaderMap, body: Option<Bytes>) -> Response {
    let agent = match agent_caller(&ctx, &headers).await {
        Ok(a) => a,
        Err(r) => return *r,
    };
    let store = match identity_store(&ctx) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    let actor = agent.instance.did.clone();
    super::respond(set_icon(store.as_ref(), &agent.instance, body, &actor).await)
}

pub async fn put_self_icon(
    State(ctx): State<AuthCtx>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    self_icon(ctx, headers, Some(body)).await
}

pub async fn delete_self_icon(State(ctx): State<AuthCtx>, headers: HeaderMap) -> Response {
    self_icon(ctx, headers, None).await
}

async fn instance_icon(
    ctx: AuthCtx,
    keys: AdminApiKeys,
    id: String,
    headers: HeaderMap,
    body: Option<Bytes>,
) -> Response {
    let (tenant, store, actor) = match resolve_actor(&headers, &ctx, &keys).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let instance = match owned_instance(store.as_ref(), &tenant, &id).await {
        Ok(i) => i,
        Err(r) => return *r,
    };
    super::respond(set_icon(store.as_ref(), &instance, body, &actor).await)
}

pub async fn put_instance_icon(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    instance_icon(ctx, keys, id, headers, Some(body)).await
}

pub async fn delete_instance_icon(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    instance_icon(ctx, keys, id, headers, None).await
}

/// An active agent and whether the caller's tenant may see its private
/// parts: its own tenant, or an owner-approved subscription to the DID.
pub(crate) async fn entitled_view(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    did: &str,
) -> Result<(AgentInstance, Option<AgentProfile>, bool), Box<Response>> {
    let tenant = caller_tenant(headers, ctx, keys).await?;
    let store = identity_store(ctx)?;
    let instance = match store.get_instance_by_did(did).await {
        Ok(Some(i)) if i.status == "active" => i,
        Ok(_) => return Err(err(StatusCode::NOT_FOUND, "agent not found")),
        Err(e) => return Err(internal("lookup agent", e)),
    };
    let entitled = tenant == instance.tenant_id
        || store
            .subscription_approved(&instance.did, &tenant)
            .await
            .map_err(|e| internal("check subscription", e))?;
    let profile = store
        .get_profile(&instance.id)
        .await
        .map_err(|e| internal("get profile", e))?;
    Ok((instance, profile, entitled))
}

pub async fn get_persona(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(did): Path<String>,
) -> Response {
    let (instance, profile, entitled) = match entitled_view(&ctx, &keys, &headers, &did).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let mut view = if entitled {
        full_view(profile.as_ref())
    } else {
        public_view(profile.as_ref())
    };
    view["did"] = json!(instance.did);
    Json(view).into_response()
}

/// `{pronouns, voice}` (public) for an agent DID, plus `private` when the
/// viewer tenant owns it or holds an approved subscription to it. `None` for
/// humans, unknown and inactive DIDs.
pub async fn persona_for(
    store: &dyn AgentIdentityStore,
    viewer_tenant: &str,
    did: &str,
) -> anyhow::Result<Option<Value>> {
    let Some(instance) = store
        .get_instance_by_did(did)
        .await?
        .filter(|i| i.status == "active")
    else {
        return Ok(None);
    };
    let profile = store.get_profile(&instance.id).await?;
    let entitled = viewer_tenant == instance.tenant_id
        || store.subscription_approved(did, viewer_tenant).await?;
    Ok(Some(if entitled {
        full_view(profile.as_ref())
    } else {
        public_view(profile.as_ref())
    }))
}
