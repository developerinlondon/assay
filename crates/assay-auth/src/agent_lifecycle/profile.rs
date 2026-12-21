//! An agent's mutable profile (runtime, transport, description, model
//! backends, private service endpoints) and the composed record the owner
//! and the agent read. The public card and DID document use only the
//! validated public parts.

use serde::Deserialize;
use serde_json::{Value, json};

use crate::store::lifecycle::ProfileUpdate;
use crate::store::{
    AgentIdentityStore, AgentInstance, AgentKey, AgentProfile, Blueprint, ModelBackend,
    ServiceEndpoint,
};

pub const MAX_ACTIVE_KEYS: usize = 4;
pub const KIND_AGENT: &str = "agent";
pub const KIND_SERVICE: &str = "service";
const MAX_BACKENDS: usize = 16;
const MAX_ENDPOINTS: usize = 8;
const DESCRIPTION_MAX: usize = 500;
const URL_MAX: usize = 512;

fn label_char(c: char, extra: &str) -> bool {
    c.is_ascii_alphanumeric() || " ._-/+:".contains(c) || extra.contains(c)
}

fn valid_chars(value: &str, max: usize, extra: &str) -> bool {
    let count = value.chars().count();
    count > 0
        && count <= max
        && value
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        && value.chars().all(|c| label_char(c, extra))
}

const SECRET_PREFIXES: &[&str] = &[
    "sk-",
    "sk_",
    "rk_",
    "xoxb-",
    "xoxp-",
    "ghp_",
    "gho_",
    "ghs_",
    "github_pat_",
    "glpat-",
    "AKIA",
    "ASIA",
    "AIza",
    "ya29.",
    "eyJ",
];

/// A URL, a known credential prefix, or a long mixed letter-and-digit run
/// (an API key or token). Names published in the card must be none of these.
pub fn looks_secret(value: &str) -> bool {
    if value.contains("://") || value.starts_with("www.") {
        return true;
    }
    if SECRET_PREFIXES.iter().any(|p| value.starts_with(p)) {
        return true;
    }
    value
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|run| {
            run.len() >= 24
                && run.chars().any(|c| c.is_ascii_digit())
                && run.chars().any(|c| c.is_ascii_alphabetic())
        })
}

/// Runtime, transport, provider, label and protocol names.
pub fn valid_label(value: &str) -> bool {
    valid_chars(value, 64, "") && !looks_secret(value)
}

fn valid_model(value: &str) -> bool {
    valid_chars(value, 128, "@") && !looks_secret(value)
}

fn validate_backends(entries: &[ModelBackend]) -> Result<(), String> {
    if entries.len() > MAX_BACKENDS {
        return Err(format!(
            "model_backends allows at most {MAX_BACKENDS} entries"
        ));
    }
    let mut seen = Vec::new();
    for e in entries {
        let fields_ok = valid_label(&e.provider)
            && e.model.as_deref().is_none_or(valid_model)
            && e.label.as_deref().is_none_or(valid_label);
        if !fields_ok {
            return Err("model_backends entries need a valid provider, model and label".into());
        }
        let identity = (e.provider.as_str(), e.model.as_deref());
        if seen.contains(&identity) {
            return Err("model_backends lists the same provider and model twice".into());
        }
        seen.push(identity);
    }
    if entries.iter().filter(|e| e.primary).count() > 1 {
        return Err("model_backends allows at most one primary entry".into());
    }
    Ok(())
}

fn valid_endpoint_url(raw: &str) -> bool {
    if raw.len() > URL_MAX {
        return false;
    }
    let Ok(url) = url::Url::parse(raw) else {
        return false;
    };
    // Credentials ride in userinfo, query or fragment; none belong here.
    matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
}

fn validate_endpoints(entries: &[ServiceEndpoint]) -> Result<(), String> {
    if entries.len() > MAX_ENDPOINTS {
        return Err(format!(
            "service_endpoints allows at most {MAX_ENDPOINTS} entries"
        ));
    }
    let mut names = Vec::new();
    for e in entries {
        if !valid_label(&e.name)
            || !valid_endpoint_url(&e.url)
            || !e.protocol.as_deref().is_none_or(valid_label)
        {
            return Err(
                "service_endpoints entries need a name and an http(s) URL without credentials, query or fragment"
                    .into(),
            );
        }
        if names.contains(&e.name.as_str()) {
            return Err("service_endpoints names must be unique".into());
        }
        names.push(&e.name);
    }
    Ok(())
}

fn clean_description(raw: &str) -> Result<Option<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > DESCRIPTION_MAX || trimmed.chars().any(char::is_control) {
        return Err(format!(
            "description must be at most {DESCRIPTION_MAX} characters without control characters"
        ));
    }
    let leaks = trimmed.split_whitespace().any(|word| {
        looks_secret(word) || looks_secret(word.trim_matches(|c: char| !c.is_ascii_alphanumeric()))
    });
    if leaks {
        return Err(
            "description is public and must not contain a URL or credential-shaped text".into(),
        );
    }
    Ok(Some(trimmed.to_string()))
}

/// Partial update shared by the agent's own and the owner's endpoint.
/// Omitted fields are unchanged; lists replace the whole list; an empty
/// `description` clears it.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfilePatch {
    /// `harness` is accepted as the older name.
    #[serde(alias = "harness")]
    pub runtime: Option<String>,
    pub transport: Option<String>,
    pub description: Option<String>,
    /// Owner only: the agent's own update refuses it.
    pub kind: Option<String>,
    pub model_backends: Option<Vec<ModelBackend>>,
    pub service_endpoints: Option<Vec<ServiceEndpoint>>,
    pub persona: Option<super::persona::PersonaPatch>,
}

impl ProfilePatch {
    pub fn is_empty(&self) -> bool {
        self.runtime.is_none()
            && self.transport.is_none()
            && self.description.is_none()
            && self.kind.is_none()
            && self.model_backends.is_none()
            && self.service_endpoints.is_none()
            && self.persona.is_none()
    }

    /// Check every field and return the column-wise update.
    pub fn validate(self) -> Result<ProfileUpdate, String> {
        let label_rule = "must be 1-64 characters of A-Z a-z 0-9 . _ - / + : or space, starting with a letter or digit, and not a URL or credential";
        if let Some(runtime) = &self.runtime
            && !valid_label(runtime)
        {
            return Err(format!("runtime {label_rule}"));
        }
        if let Some(transport) = &self.transport
            && !valid_label(transport)
        {
            return Err(format!("transport {label_rule}"));
        }
        if let Some(kind) = &self.kind
            && kind != KIND_AGENT
            && kind != KIND_SERVICE
        {
            return Err("kind must be \"agent\" or \"service\"".into());
        }
        if let Some(backends) = &self.model_backends {
            validate_backends(backends)?;
        }
        if let Some(endpoints) = &self.service_endpoints {
            validate_endpoints(endpoints)?;
        }
        let description = match &self.description {
            Some(raw) => Some(clean_description(raw)?),
            None => None,
        };
        let (persona_public, persona_private) = match self.persona {
            Some(p) => p.validate()?,
            None => (None, None),
        };
        Ok(ProfileUpdate {
            persona_public,
            persona_private,
            icon: None,
            runtime: self.runtime,
            transport: self.transport,
            description,
            kind: self.kind,
            model_backends: self.model_backends,
            service_endpoints: self.service_endpoints,
        })
    }

    /// Validate and fold into `profile`.
    pub fn apply(self, profile: AgentProfile, now: f64) -> Result<AgentProfile, String> {
        let mut out = self.validate()?.applied_to(profile);
        out.updated_at = now;
        Ok(out)
    }
}

pub fn empty_profile(instance: &AgentInstance) -> AgentProfile {
    AgentProfile {
        instance_id: instance.id.clone(),
        tenant_id: instance.tenant_id.clone(),
        ..AgentProfile::default()
    }
}

/// The runtime currently holding the agent's key: the profile's, else the
/// blueprint's harness.
pub fn effective_runtime(blueprint: Option<&Blueprint>, profile: Option<&AgentProfile>) -> String {
    profile
        .and_then(|p| p.runtime.clone())
        .or_else(|| blueprint.map(|b| b.harness.clone()))
        .unwrap_or_default()
}

pub fn effective_kind(profile: Option<&AgentProfile>) -> String {
    profile
        .and_then(|p| p.kind.clone())
        .unwrap_or_else(|| KIND_AGENT.to_string())
}

pub fn effective_transport(
    blueprint: Option<&Blueprint>,
    profile: Option<&AgentProfile>,
) -> String {
    profile
        .and_then(|p| p.transport.clone())
        .or_else(|| blueprint.map(|b| b.transport.clone()))
        .unwrap_or_default()
}

/// Blueprint values predate validation and may hold free text; only a
/// value that passes it is published.
pub fn public_label(value: String) -> Option<String> {
    valid_label(&value).then_some(value)
}

pub fn active_keys(keys: &[AgentKey]) -> Vec<&AgentKey> {
    keys.iter().filter(|k| k.is_active()).collect()
}

/// The full record: the instance's own fields plus its profile and keys.
/// `harness` repeats `runtime` for clients that predate runtimes.
pub fn agent_record(
    instance: &AgentInstance,
    blueprint: Option<&Blueprint>,
    profile: Option<&AgentProfile>,
    keys: &[AgentKey],
) -> Value {
    let runtime = effective_runtime(blueprint, profile);
    let mut record = serde_json::to_value(instance).unwrap_or_else(|_| json!({}));
    record["harness"] = json!(runtime);
    record["runtime"] = json!(runtime);
    record["transport"] = json!(effective_transport(blueprint, profile));
    record["description"] = json!(profile.and_then(|p| p.description.clone()));
    record["kind"] = json!(effective_kind(profile));
    record["persona"] = super::persona::full_view(profile);
    record["model_backends"] = json!(
        profile
            .map(|p| p.model_backends.clone())
            .unwrap_or_default()
    );
    record["service_endpoints"] = json!(
        profile
            .map(|p| p.service_endpoints.clone())
            .unwrap_or_default()
    );
    record["keys"] = json!(keys);
    record
}

/// Blueprint, profile and keys of one instance.
pub async fn load_parts(
    store: &dyn AgentIdentityStore,
    instance: &AgentInstance,
) -> anyhow::Result<(Option<Blueprint>, Option<AgentProfile>, Vec<AgentKey>)> {
    let blueprint = store
        .get_blueprint(&instance.tenant_id, &instance.blueprint_id)
        .await?;
    let profile = store.get_profile(&instance.id).await?;
    let keys = store.list_keys(&instance.id).await?;
    Ok((blueprint, profile, keys))
}

pub async fn record_for(
    store: &dyn AgentIdentityStore,
    instance: &AgentInstance,
) -> anyhow::Result<Value> {
    let (blueprint, profile, keys) = load_parts(store, instance).await?;
    Ok(agent_record(
        instance,
        blueprint.as_ref(),
        profile.as_ref(),
        &keys,
    ))
}

/// Records for a list of one tenant's instances, three queries in all.
pub async fn records_for_tenant(
    store: &dyn AgentIdentityStore,
    tenant_id: &str,
    instances: &[AgentInstance],
) -> anyhow::Result<Vec<Value>> {
    let blueprints = store.list_blueprints(tenant_id).await?;
    let profiles = store.list_profiles(tenant_id).await?;
    let keys = store.list_tenant_keys(tenant_id).await?;
    Ok(instances
        .iter()
        .map(|inst| {
            let own_keys: Vec<AgentKey> = keys
                .iter()
                .filter(|k| k.instance_id == inst.id)
                .cloned()
                .collect();
            agent_record(
                inst,
                blueprints.iter().find(|b| b.id == inst.blueprint_id),
                profiles.iter().find(|p| p.instance_id == inst.id),
                &own_keys,
            )
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn backend(provider: &str, model: Option<&str>, primary: bool) -> ModelBackend {
        ModelBackend {
            provider: provider.to_string(),
            model: model.map(str::to_string),
            label: None,
            primary,
        }
    }

    #[test]
    fn labels_reject_free_text_and_control_characters() {
        assert!(valid_label("claude-code"));
        assert!(valid_label("claude-code"));
        assert!(valid_label("grok bot/2"));
        assert!(!valid_label(""));
        assert!(!valid_label("-leading"));
        assert!(!valid_label("tab\there"));
        assert!(!valid_label(&"x".repeat(65)));
        assert!(!valid_label("Endpoint: http://10.0.0.1/v1 (lab only)"));
    }

    #[test]
    fn credential_and_url_shaped_names_are_refused() {
        for bad in [
            "sk-ant-api03-Zm9vYmFyYmF6",
            "http://10.0.0.5:8790/v1",
            "ghp_abc",
            "eyJhbGciOiJFZERTQSJ9",
            "Zm9vYmFyYmF6cXV4Zm9vYmFyYmF6cXV4",
        ] {
            assert!(looks_secret(bad), "{bad}");
            assert!(!valid_label(bad) && !valid_model(bad), "{bad}");
        }
        for good in [
            "claude-3-5-sonnet-20241022",
            "gpt-4o-mini-2024-07-18",
            "grok",
            "xai",
            "openai",
        ] {
            assert!(!looks_secret(good), "{good}");
        }
    }

    #[test]
    fn backends_allow_one_primary_and_no_duplicates() {
        let ok = vec![
            backend("anthropic", Some("claude"), true),
            backend("xai", Some("grok"), false),
        ];
        assert!(validate_backends(&ok).is_ok());
        let two_primary = vec![backend("a", None, true), backend("b", None, true)];
        assert!(validate_backends(&two_primary).is_err());
        let dup = vec![
            backend("a", Some("m"), false),
            backend("a", Some("m"), false),
        ];
        assert!(validate_backends(&dup).is_err());
        let many: Vec<_> = (0..17)
            .map(|i| backend(&format!("p{i}"), None, false))
            .collect();
        assert!(validate_backends(&many).is_err());
    }

    #[test]
    fn backends_refuse_unknown_fields_such_as_credentials() {
        let parsed: Result<ModelBackend, _> =
            serde_json::from_value(json!({"provider": "openai", "api_key": "sk-123"}));
        assert!(parsed.is_err());
    }

    #[test]
    fn endpoint_urls_carry_no_credentials() {
        let ep = |url: &str| ServiceEndpoint {
            name: "broker".to_string(),
            url: url.to_string(),
            protocol: None,
        };
        assert!(validate_endpoints(&[ep("http://10.0.0.5:8790/v1")]).is_ok());
        assert!(validate_endpoints(&[ep("https://user:pw@example.com/")]).is_err());
        assert!(validate_endpoints(&[ep("https://example.com/?token=x")]).is_err());
        assert!(validate_endpoints(&[ep("ftp://example.com/")]).is_err());
        assert!(validate_endpoints(&[ep("https://a.example/"), ep("https://b.example/")]).is_err());
    }

    #[test]
    fn patch_applies_validated_fields_and_clears_description() {
        let base = AgentProfile {
            description: Some("old".to_string()),
            ..AgentProfile::default()
        };
        let patch = ProfilePatch {
            runtime: Some("codex".to_string()),
            description: Some("   ".to_string()),
            ..ProfilePatch::default()
        };
        let out = patch.apply(base.clone(), 5.0).expect("valid patch");
        assert_eq!(out.runtime.as_deref(), Some("codex"));
        assert_eq!(out.description, None);
        assert_eq!(out.updated_at, 5.0);
        let bad = ProfilePatch {
            runtime: Some("bad\nruntime".to_string()),
            ..ProfilePatch::default()
        };
        assert!(bad.apply(base.clone(), 6.0).is_err());
        let service = ProfilePatch {
            kind: Some("service".to_string()),
            ..ProfilePatch::default()
        };
        assert_eq!(
            service
                .apply(base.clone(), 7.0)
                .expect("service")
                .kind
                .as_deref(),
            Some("service")
        );
        let robot = ProfilePatch {
            kind: Some("robot".to_string()),
            ..ProfilePatch::default()
        };
        assert!(robot.apply(base, 8.0).is_err());
    }

    #[test]
    fn record_reports_runtime_as_harness_with_blueprint_default() {
        let instance = AgentInstance {
            id: "inst_a".to_string(),
            blueprint_id: "bpt_a".to_string(),
            tenant_id: "usr_a".to_string(),
            slug: "abc".to_string(),
            display_name: "A".to_string(),
            did: "did:web:identity.example.test:usr_a:abc".to_string(),
            public_key: "k".to_string(),
            status: "active".to_string(),
            card_signature: None,
            card_statement: None,
            custody: "client".to_string(),
            enrolled_by: None,
            created_at: 1.0,
        };
        let bp = Blueprint {
            id: "bpt_a".to_string(),
            tenant_id: "usr_a".to_string(),
            display_name: "A".to_string(),
            harness: "claude-code".to_string(),
            default_skills: vec![],
            transport: "mcp".to_string(),
            grants: vec![],
            policy: json!({}),
            skills_manifest: vec![],
            created_at: 1.0,
            updated_at: 1.0,
        };
        let rec = agent_record(&instance, Some(&bp), None, &[]);
        assert_eq!(rec["harness"], json!("claude-code"));
        assert_eq!(rec["runtime"], json!("claude-code"));
        assert_eq!(rec["kind"], json!("agent"));
        let moved = AgentProfile {
            runtime: Some("codex".to_string()),
            ..empty_profile(&instance)
        };
        let rec = agent_record(&instance, Some(&bp), Some(&moved), &[]);
        assert_eq!(rec["harness"], json!("codex"));
        assert_eq!(rec["transport"], json!("mcp"));
        assert_eq!(rec["did"], json!(instance.did));
    }
}
