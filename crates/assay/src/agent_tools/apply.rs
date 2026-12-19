//! `assay agent apply`: converge a tenant's NeutronID state to a policy file
//! (groups, message_send grants, agent profiles, delivery endpoints) through
//! the engine's console API as the tenant owner. Owner credentials and
//! `*_bao` values are read with `bao-kv`; an endpoint's `secret_file` receives
//! the engine's signing secret (mode 0600) when it is created or rotated.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

const AGENT: &str = "agentid_agent";
const GROUP: &str = "agentid_group";
const RELATION: &str = "message_send";

/// One change to make against an engine session.
#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    pub label: String,
    pub owner: String,
    pub method: &'static str,
    pub path: String,
    pub body: Value,
    pub secret_file: Option<PathBuf>,
}

pub struct Policy {
    pub raw: Value,
    tenant: String,
}

impl Policy {
    pub fn new(raw: Value) -> Result<Self, String> {
        let tenant = raw["tenant"]
            .as_str()
            .ok_or("policy has no tenant")?
            .to_string();
        raw["engine"].as_str().ok_or("policy has no engine")?;
        raw["owner_bao"].as_str().ok_or("policy has no owner_bao")?;
        raw["agents"]
            .as_object()
            .ok_or("policy `agents` must be an object")?;
        let strings = |v: &Value, what: &str| -> Result<(), String> {
            let ok = v.as_array().is_some_and(|a| a.iter().all(Value::is_string));
            ok.then_some(())
                .ok_or_else(|| format!("policy {what} must be an array of strings"))
        };
        let grants = raw["grants"]
            .as_array()
            .ok_or("policy `grants` must be an array")?;
        for (i, rule) in grants.iter().enumerate() {
            strings(&rule["objects"], &format!("grants[{i}].objects"))?;
            strings(&rule["subjects"], &format!("grants[{i}].subjects"))?;
        }
        let groups = raw["groups"]
            .as_object()
            .ok_or("policy `groups` must be an object")?;
        for (slug, members) in groups {
            strings(members, &format!("groups.{slug}"))?;
        }
        let policy = Self { raw, tenant };
        if let Some(t) = policy
            .desired_grants()?
            .iter()
            .find(|t| policy.is_foreign(t))
        {
            return Err(format!(
                "policy grant {} <- {} crosses tenants; declare it as an engine authz tuple",
                t.0, t.2
            ));
        }
        Ok(policy)
    }

    pub fn did(&self, name: &str) -> Result<String, String> {
        let name = self.raw["aliases"][name].as_str().unwrap_or(name);
        let slug = self.raw["agents"][name]
            .as_str()
            .ok_or_else(|| format!("policy has no agent {name}"))?;
        Ok(format!("did:web:neutronid.ai:{}:{slug}", self.tenant))
    }

    fn agent(&self, name: &str) -> Result<String, String> {
        Ok(format!("{AGENT}:{}", self.did(name)?))
    }

    fn subject(&self, reference: &str) -> Result<String, String> {
        if reference.starts_with("did:web:") {
            return Ok(format!("{AGENT}:{reference}"));
        }
        match reference.strip_prefix('@') {
            Some(slug) => Ok(format!("{GROUP}:{}/{slug}#member", self.tenant)),
            None => self.agent(reference),
        }
    }

    fn names(value: &Value) -> Vec<&str> {
        value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect()
    }

    /// A tuple with an agent in another tenant: an engine authz tuple the
    /// tenant console cannot create, so apply neither adds nor removes it.
    fn is_foreign(&self, tuple: &(String, String, String)) -> bool {
        let prefix = format!("{AGENT}:did:web:neutronid.ai:");
        [&tuple.0, &tuple.2].iter().any(|x| {
            x.strip_prefix(&prefix)
                .is_some_and(|rest| rest.split(':').next() != Some(self.tenant.as_str()))
        })
    }

    pub fn desired_grants(&self) -> Result<BTreeSet<(String, String, String)>, String> {
        let mut out = BTreeSet::new();
        for rule in self.raw["grants"].as_array().into_iter().flatten() {
            for object in Self::names(&rule["objects"]) {
                for subject in Self::names(&rule["subjects"]) {
                    out.insert((
                        self.agent(object)?,
                        RELATION.to_string(),
                        self.subject(subject)?,
                    ));
                }
            }
        }
        Ok(out)
    }

    pub fn desired_members(&self, slug: &str) -> Result<BTreeSet<String>, String> {
        Self::names(&self.raw["groups"][slug])
            .into_iter()
            .map(|n| self.agent(n))
            .collect()
    }
}

pub fn plan_groups(
    listed: &Value,
    policy: &Policy,
    owner: &str,
) -> Result<(Vec<Step>, Vec<Step>), String> {
    let mut have: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for g in listed["groups"].as_array().into_iter().flatten() {
        let slug = g["slug"].as_str().unwrap_or_default().to_string();
        have.insert(
            slug,
            Policy::names(&g["members"])
                .into_iter()
                .map(str::to_string)
                .collect(),
        );
    }
    let step = |label: String, method, path: String, body| Step {
        label,
        owner: owner.to_string(),
        method,
        path,
        body,
        secret_file: None,
    };
    let wanted: Vec<String> = policy.raw["groups"]
        .as_object()
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    let (mut add, mut stale) = (Vec::new(), Vec::new());
    for slug in &wanted {
        let want = policy.desired_members(slug)?;
        let current = have.get(slug).cloned().unwrap_or_default();
        if !have.contains_key(slug) {
            add.push(step(
                format!("+ group {slug}"),
                "POST",
                "/auth/groups".into(),
                json!({"slug": slug, "name": slug}),
            ));
        }
        for m in want.difference(&current) {
            add.push(step(
                format!("+ member {slug}: {m}"),
                "POST",
                format!("/auth/groups/{slug}/members"),
                json!({"subject": m}),
            ));
        }
        for m in current.difference(&want) {
            stale.push(step(
                format!("- member {slug}: {m}"),
                "DELETE",
                format!("/auth/groups/{slug}/members"),
                json!({"subject": m}),
            ));
        }
    }
    Ok((add, stale))
}

/// The message_send grants of this tenant the engine lists.
fn plan_grants_have(listed: &Value, policy: &Policy) -> BTreeSet<(String, String, String)> {
    listed["grants"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|g| g["relation"] == RELATION)
        .map(|g| {
            (
                g["object"].as_str().unwrap_or_default().to_string(),
                RELATION.to_string(),
                g["subject"].as_str().unwrap_or_default().to_string(),
            )
        })
        .filter(|t| !policy.is_foreign(t))
        .collect()
}

pub fn plan_grants(
    listed: &Value,
    policy: &Policy,
    owner: &str,
) -> Result<(Vec<Step>, Vec<Step>), String> {
    let have = plan_grants_have(listed, policy);
    let want = policy.desired_grants()?;
    let step = |sign: &str, method, t: &(String, String, String)| Step {
        label: format!("{sign} grant {} {} <- {}", t.0, t.1, t.2),
        owner: owner.to_string(),
        method,
        path: "/auth/grants".into(),
        body: json!({"object": t.0, "relation": t.1, "subject": t.2}),
        secret_file: None,
    };
    Ok((
        want.difference(&have)
            .map(|t| step("+", "POST", t))
            .collect(),
        have.difference(&want)
            .map(|t| step("-", "DELETE", t))
            .collect(),
    ))
}

/// The patch for one profile entry against the instance the engine lists.
pub fn profile_patch(profile: &Value, instance: &Value) -> Value {
    let mut patch = serde_json::Map::new();
    for key in ["kind", "description"] {
        if let Some(want) = profile.get(key).filter(|v| !v.is_null())
            && (key != "kind" || want.as_str().is_some_and(|s| !s.is_empty()))
            && instance.get(key) != Some(want)
        {
            patch.insert(key.into(), want.clone());
        }
    }
    if let Some(wanted) = profile["service_endpoints"].as_object() {
        let have: BTreeMap<&str, &str> = instance["service_endpoints"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|e| Some((e["name"].as_str()?, e["url"].as_str()?)))
            .collect();
        let want: BTreeMap<&str, &str> = wanted
            .iter()
            .filter_map(|(k, v)| Some((k.as_str(), v.as_str()?)))
            .collect();
        if have != want {
            let list: Vec<Value> = want
                .iter()
                .map(|(n, u)| json!({"name": n, "url": u}))
                .collect();
            patch.insert("service_endpoints".into(), Value::Array(list));
        }
    }
    Value::Object(patch)
}

/// What to do about one endpoint entry, given the engine's current answer.
pub fn endpoint_step(
    entry: &Value,
    did: &str,
    url: &str,
    current: Option<&Value>,
    owner: &str,
    secret_file: Option<PathBuf>,
) -> Option<Step> {
    let kind = entry["kind"].as_str().unwrap_or_default();
    let same = current.is_some_and(|c| c["kind"] == kind && c["url"] == url);
    let make = |label: String, path: String, body: Value, method| Step {
        label,
        owner: owner.to_string(),
        method,
        path,
        body,
        secret_file: secret_file.clone(),
    };
    let agent = entry["agent"].as_str().unwrap_or_default();
    if same {
        let missing = secret_file.as_ref().is_some_and(|p| !p.exists());
        return missing.then(|| {
            make(
                format!("~ endpoint {agent}: rotate secret (file missing)"),
                format!("/messages/endpoints/{did}/rotate"),
                json!({}),
                "POST",
            )
        });
    }
    Some(make(
        format!("~ endpoint {agent}: {kind}"),
        format!("/messages/endpoints/{did}"),
        json!({"kind": kind, "url": url}),
        "PUT",
    ))
}

pub fn write_secret(path: &Path, secret: &str) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    if let Some(dir) = path.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let tmp = PathBuf::from(format!("{}.tmp", path.display()));
    let _ = std::fs::remove_file(&tmp);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| format!("{}: {e}", tmp.display()))?;
    writeln!(file, "{secret}").map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

pub fn expand_home(path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => PathBuf::from(path),
    }
}

fn bao_field(bao: &str, path: &str, field: &str, token_auth: bool) -> Option<String> {
    let mut cmd = std::process::Command::new(bao);
    cmd.args(["get", path, field]);
    if token_auth {
        cmd.env("BAO_KV_AUTH", "token");
    }
    let out = cmd.output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !text.is_empty()).then_some(text)
}

fn bao_ref(bao: &str, reference: &str) -> Result<String, String> {
    let (path, field) = reference.rsplit_once(':').unwrap_or(("", reference));
    (!path.is_empty())
        .then(|| bao_field(bao, path, field, false))
        .flatten()
        .ok_or_else(|| format!("OpenBao field {reference} is not readable"))
}

/// Owner credentials go only over https, or to a loopback engine.
fn require_safe_engine(url: &str) -> Result<(), String> {
    let parsed = reqwest::Url::parse(url).map_err(|e| format!("engine {url}: {e}"))?;
    let loopback = matches!(parsed.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
    let userinfo = !parsed.username().is_empty() || parsed.password().is_some();
    ((parsed.scheme() == "https" || (parsed.scheme() == "http" && loopback)) && !userinfo)
        .then_some(())
        .ok_or_else(|| {
            format!("refusing to send owner credentials to {url}: use https or a loopback address, without userinfo")
        })
}

/// One logged-in console session for a tenant owner.
struct Engine {
    http: reqwest::Client,
    base: String,
    cookie: String,
}

impl Engine {
    async fn login(engine_url: &str, bao: &str, owner_bao: &str) -> Result<Self, String> {
        let creds = [
            ("email", "password"),
            ("operator_email", "operator_password"),
        ]
        .iter()
        .find_map(|(u, p)| {
            Some((
                bao_field(bao, owner_bao, u, true)?,
                bao_field(bao, owner_bao, p, true)?,
            ))
        })
        .ok_or_else(|| format!("no email/password pair at {owner_bao}"))?;
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(20))
            .build()
            .map_err(|e| e.to_string())?;
        let base = format!("{}/api/v1/engine", engine_url.trim_end_matches('/'));
        let resp = http
            .post(format!("{base}/auth/login"))
            .json(&json!({"email": creds.0, "password": creds.1}))
            .send()
            .await
            .map_err(|e| format!("owner login at {owner_bao}: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!(
                "owner login at {owner_bao} refused http={}",
                resp.status()
            ));
        }
        let cookie = resp
            .headers()
            .get_all(reqwest::header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok()?.split(';').next().map(str::to_string))
            .collect::<Vec<_>>()
            .join("; ");
        Ok(Self { http, base, cookie })
    }

    async fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<(u16, Value), String> {
        let method = reqwest::Method::from_bytes(method.as_bytes()).map_err(|e| e.to_string())?;
        let mut req = self
            .http
            .request(method, format!("{}{path}", self.base))
            .header(reqwest::header::COOKIE, &self.cookie);
        if let Some(body) = body {
            req = req.json(body);
        }
        let resp = req.send().await.map_err(|e| format!("{path}: {e}"))?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        Ok((
            status,
            serde_json::from_str(&text).unwrap_or_else(|_| json!({"error": text})),
        ))
    }

    async fn must(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        ok: &[u16],
    ) -> Result<Value, String> {
        let (status, value) = self.call(method, path, body).await?;
        if ok.contains(&status) {
            Ok(value)
        } else {
            let detail: String = value["error"].to_string().chars().take(300).collect();
            Err(format!("{method} {path} refused http={status}: {detail}"))
        }
    }
}

struct Sessions {
    engine_url: String,
    bao: String,
    open: BTreeMap<String, Engine>,
}

impl Sessions {
    async fn get(&mut self, owner: &str) -> Result<&Engine, String> {
        if !self.open.contains_key(owner) {
            let engine = Engine::login(&self.engine_url, &self.bao, owner).await?;
            self.open.insert(owner.to_string(), engine);
        }
        Ok(&self.open[owner])
    }
}

async fn plan_profiles(s: &mut Sessions, policy: &Policy) -> Result<Vec<Step>, String> {
    let mut steps = Vec::new();
    for p in policy.raw["profiles"].as_array().into_iter().flatten() {
        let owner = p["owner_bao"].as_str().ok_or("profile without owner_bao")?;
        let slug = p["slug"].as_str().ok_or("profile without slug")?;
        let listed = s
            .get(owner)
            .await?
            .must("GET", "/auth/agent-instances", None, &[200])
            .await?;
        let matches: Vec<&Value> = listed
            .as_array()
            .into_iter()
            .flatten()
            .filter(|i| i["slug"] == slug)
            .collect();
        let [inst] = matches.as_slice() else {
            return Err(format!(
                "profile slug {slug} not found among {owner}'s agents"
            ));
        };
        let patch = profile_patch(p, inst);
        if patch.as_object().is_some_and(|m| !m.is_empty()) {
            let keys: BTreeSet<&str> = patch
                .as_object()
                .into_iter()
                .flatten()
                .map(|(k, _)| k.as_str())
                .collect();
            steps.push(Step {
                label: format!(
                    "~ profile {slug}: {}",
                    keys.into_iter().collect::<Vec<_>>().join(", ")
                ),
                owner: owner.to_string(),
                method: "PATCH",
                path: format!(
                    "/auth/agent-instances/{}",
                    inst["id"]
                        .as_str()
                        .ok_or_else(|| format!("instance {slug} has no id"))?
                ),
                body: patch,
                secret_file: None,
            });
        }
    }
    Ok(steps)
}

async fn plan_endpoints(
    s: &mut Sessions,
    policy: &Policy,
    owner: &str,
) -> Result<Vec<Step>, String> {
    let mut steps = Vec::new();
    for e in policy.raw["endpoints"].as_array().into_iter().flatten() {
        let did = policy.did(e["agent"].as_str().unwrap_or_default())?;
        let url = match (
            e["url"].as_str().filter(|u| !u.is_empty()),
            e["url_bao"].as_str(),
        ) {
            (Some(u), _) => u.to_string(),
            (None, Some(r)) => bao_ref(&s.bao, r)?,
            _ => return Err("endpoint needs url or url_bao".into()),
        };
        let secret_file = e["secret_file"].as_str().map(expand_home);
        let (status, current) = s
            .get(owner)
            .await?
            .call("GET", &format!("/messages/endpoints/{did}"), None)
            .await?;
        if status != 200 && status != 404 {
            let detail: String = current["error"].to_string().chars().take(300).collect();
            return Err(format!(
                "GET endpoint {} refused http={status}: {detail}",
                e["agent"]
            ));
        }
        let current = (status == 200).then_some(&current);
        if let Some(mut step) = endpoint_step(e, &did, &url, current, owner, secret_file) {
            if step.method == "PUT"
                && let Some(auth) = e.get("authentication")
            {
                step.body["authentication"] = json!({
                    "scheme": auth["scheme"],
                    "credentials": bao_ref(&s.bao, auth["credentials_bao"].as_str().unwrap_or_default())?,
                });
            }
            steps.push(step);
        }
    }
    Ok(steps)
}

/// Plan and, unless `dry_run`, apply the policy, printing each change before
/// it is made so a failure shows how far it got.
pub async fn run(policy_path: &str, dry_run: bool, allow_mass_revoke: bool) -> Result<(), String> {
    let bao = std::env::var("ASSAY_BAO_KV").unwrap_or_else(|_| "bao-kv".to_string());
    run_with(policy_path, dry_run, allow_mass_revoke, &bao).await
}

/// [`run`] with the `bao-kv` program named, so tests need no process-wide env.
pub async fn run_with(
    policy_path: &str,
    dry_run: bool,
    allow_mass_revoke: bool,
    bao: &str,
) -> Result<(), String> {
    let text = std::fs::read_to_string(expand_home(policy_path))
        .map_err(|e| format!("{policy_path}: {e}"))?;
    let policy =
        Policy::new(serde_json::from_str(&text).map_err(|e| format!("{policy_path}: {e}"))?)?;
    let engine_url = policy.raw["engine"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    require_safe_engine(&engine_url)?;
    let owner = policy.raw["owner_bao"]
        .as_str()
        .ok_or("policy has no owner_bao")?
        .to_string();
    let mut sessions = Sessions {
        engine_url,
        bao: bao.to_string(),
        open: BTreeMap::new(),
    };
    let main = sessions.get(&owner).await?;
    let groups = main.must("GET", "/auth/groups", None, &[200]).await?;
    let grants = main.must("GET", "/auth/grants", None, &[200]).await?;
    let total_grants = plan_grants_have(&grants, &policy).len();
    let (group_add, group_del) = plan_groups(&groups, &policy, &owner)?;
    let (grant_add, grant_del) = plan_grants(&grants, &policy, &owner)?;
    // Additions first, so a message never meets a gap.
    let revoking = grant_del.len();
    if !allow_mass_revoke && revoking > 0 && (revoking * 2 > total_grants || revoking > 5) {
        return Err(format!(
            "the policy would revoke {revoking} of {total_grants} message_send grants; pass --allow-mass-revoke if that is intended"
        ));
    }
    let mut steps: Vec<Step> = [group_add, grant_add, grant_del, group_del].concat();
    steps.extend(plan_profiles(&mut sessions, &policy).await?);
    steps.extend(plan_endpoints(&mut sessions, &policy, &owner).await?);
    for step in &steps {
        println!("{}", step.label);
        if dry_run {
            continue;
        }
        let ok: &[u16] = if step.method == "DELETE" {
            &[200, 201, 204, 404]
        } else {
            &[200, 201, 204]
        };
        let body = (step.method != "DELETE" || !step.body.is_null()).then_some(&step.body);
        let resp = sessions
            .get(&step.owner)
            .await?
            .must(step.method, &step.path, body, ok)
            .await?;
        if let Some(file) = &step.secret_file {
            let secret = resp["secret"]
                .as_str()
                .ok_or_else(|| format!("{}: the engine returned no signing secret", step.label))?;
            write_secret(file, secret)?;
        }
    }
    let verb = if dry_run { "plan" } else { "applied" };
    println!(
        "{}",
        if steps.is_empty() {
            format!("{verb}: converged, no changes")
        } else {
            format!("{verb}: {} change(s)", steps.len())
        }
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> Policy {
        Policy::new(json!({
            "tenant": "usr_T", "engine": "https://e", "owner_bao": "o",
            "agents": {"a": "slugA", "b": "slugB"}, "aliases": {"alias": "a"},
            "groups": {"lab": ["a", "b"]},
            "grants": [{"objects": ["a"], "subjects": ["@lab", "b"]}],
        }))
        .unwrap()
    }

    #[test]
    fn a_misshaped_policy_is_rejected_instead_of_planning_mass_revocation() {
        let base = json!({"tenant": "t", "engine": "https://e", "owner_bao": "o",
            "agents": {"a": "s"}, "groups": {}, "grants": []});
        assert!(Policy::new(base.clone()).is_ok());
        for broken in [
            ("grants", json!(null)),
            ("grants", json!([{"objects": "a", "subjects": ["@lab"]}])),
            ("grants", json!([{"objects": ["a"]}])),
            ("groups", json!({"lab": "a"})),
            ("engine", json!(null)),
        ] {
            let mut raw = base.clone();
            raw[broken.0] = broken.1.clone();
            assert!(Policy::new(raw).is_err(), "{broken:?}");
        }
    }

    #[test]
    fn credentials_go_only_over_https_or_loopback() {
        assert!(require_safe_engine("https://auth.neutronid.ai").is_ok());
        assert!(require_safe_engine("http://127.0.0.1:8084").is_ok());
        assert!(require_safe_engine("http://192.0.2.10:8084").is_err());
        assert!(require_safe_engine("http://127.0.0.1.evil.test").is_err());
        assert!(require_safe_engine("http://localhost:80@evil.test/").is_err());
        assert!(require_safe_engine("https://user:pw@auth.neutronid.ai").is_err());
    }

    #[test]
    fn alias_resolves_to_the_same_did() {
        assert_eq!(policy().did("alias").unwrap(), policy().did("a").unwrap());
    }

    #[test]
    fn grants_across_tenants_are_left_alone() {
        let p = policy();
        let listed = json!({"grants": [{"object": "agentid_agent:did:web:neutronid.ai:usr_OTHER:x",
            "relation": "message_send", "subject": "agentid_agent:did:web:neutronid.ai:usr_T:slugA"}]});
        let (add, del) = plan_grants(&listed, &p, "o").unwrap();
        assert!(del.is_empty());
        assert_eq!(add.len(), 2);
    }

    #[test]
    fn a_foreign_did_subject_is_rejected_and_a_same_tenant_one_allowed() {
        let mk = |subject: &str| {
            Policy::new(
                json!({"tenant": "t", "engine": "https://e", "owner_bao": "o",
                "agents": {"a": "s"}, "groups": {},
                "grants": [{"objects": ["a"], "subjects": [subject]}]}),
            )
        };
        assert!(mk("did:web:neutronid.ai:other:peg").is_err());
        let ok = mk("did:web:neutronid.ai:t:peg").unwrap();
        assert!(
            ok.desired_grants()
                .unwrap()
                .iter()
                .any(|t| t.2 == "agentid_agent:did:web:neutronid.ai:t:peg")
        );
    }

    #[test]
    fn grants_and_missing_group_are_planned_and_stale_ones_removed() {
        let p = policy();
        let listed = json!({"grants": [
            {"object": "agentid_agent:did:web:neutronid.ai:usr_T:slugA", "relation": "message_send", "subject": "agentid_agent:old"},
            {"object": "x", "relation": "other", "subject": "y"},
        ]});
        let (add, del) = plan_grants(&listed, &p, "o").unwrap();
        assert_eq!(add.len(), 2);
        assert_eq!(del.len(), 1);
        assert!(del[0].label.contains("agentid_agent:old"));
        let (gadd, gdel) = plan_groups(&json!({"groups": []}), &p, "o").unwrap();
        assert_eq!(gadd.len(), 3);
        assert!(gdel.is_empty());
        let have = json!({"groups": [{"slug": "lab", "members": ["agentid_agent:did:web:neutronid.ai:usr_T:slugA", "agentid_agent:gone"]}]});
        let (gadd, gdel) = plan_groups(&have, &p, "o").unwrap();
        assert_eq!((gadd.len(), gdel.len()), (1, 1));
    }

    #[test]
    fn profile_patch_only_names_what_differs() {
        let profile = json!({"description": "d", "kind": "service"});
        assert_eq!(
            profile_patch(&profile, &json!({"description": "d", "kind": "service"})),
            json!({})
        );
        assert_eq!(
            profile_patch(&profile, &json!({"description": "x", "kind": "service"})),
            json!({"description": "d"})
        );
    }

    #[test]
    fn endpoint_secret_is_rotated_when_its_file_is_missing_and_not_otherwise() {
        let dir = std::env::temp_dir().join(format!("assay-apply-{}", std::process::id()));
        let file = dir.join("s/codex.secret");
        let entry = json!({"agent": "codex", "kind": "a2a"});
        let current = json!({"kind": "a2a", "url": "http://127.0.0.1:1"});
        let step = endpoint_step(
            &entry,
            "did:x",
            "http://127.0.0.1:1",
            Some(&current),
            "o",
            Some(file.clone()),
        )
        .unwrap();
        assert_eq!(step.method, "POST");
        assert!(step.path.ends_with("/rotate"));
        write_secret(&file, "whsec_x").unwrap();
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(
            endpoint_step(
                &entry,
                "did:x",
                "http://127.0.0.1:1",
                Some(&current),
                "o",
                Some(file)
            )
            .is_none()
        );
        let put = endpoint_step(
            &entry,
            "did:x",
            "http://127.0.0.1:2",
            Some(&current),
            "o",
            None,
        )
        .unwrap();
        assert_eq!(put.method, "PUT");
        let _ = std::fs::remove_dir_all(dir);
    }
}
