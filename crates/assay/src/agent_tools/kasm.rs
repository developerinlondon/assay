//! `assay agent kasm`: get a fresh Kasm workspace through NeutronID. The service
//! is found from its DID; each call proves the caller with its instance key (a
//! machine token plus an audience signature naming the service DID).

use serde_json::{Value, json};

use super::apply::expand_home;
use crate::neutronid::{NeutronIdClient, now_secs, sign_statement};

const AUD_PREFIX: &str = "agentid-aud/v1";
const HTTP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// Where the caller's key and the service live.
pub struct Target {
    pub service_did: String,
    pub engine_url: String,
    pub publisher_url: String,
    pub endpoint: Option<String>,
    pub key: Value,
}

/// An instance key from a file, from OpenBao (`path:field`), or from the lab
/// key directory by agent name through the policy file.
pub fn load_key(
    key_file: Option<&str>,
    key_bao: Option<&str>,
    agent: Option<&str>,
    policy: &str,
    key_dir: &str,
) -> Result<Value, String> {
    let text = match (key_file, key_bao, agent) {
        (Some(file), _, _) => {
            std::fs::read_to_string(expand_home(file)).map_err(|e| format!("{file}: {e}"))?
        }
        (None, Some(reference), _) => {
            let (path, field) = reference
                .split_once(':')
                .ok_or("--key-bao expects <path>:<field>")?;
            let out = std::process::Command::new("bao-kv")
                .args(["get", path, field])
                .output()
                .map_err(|e| format!("bao-kv: {e}"))?;
            if !out.status.success() {
                return Err(format!(
                    "cannot read the key from OpenBao {path} field {field}"
                ));
            }
            String::from_utf8_lossy(&out.stdout).into_owned()
        }
        (None, None, Some(name)) => {
            let raw = std::fs::read_to_string(expand_home(policy))
                .map_err(|e| format!("{policy}: {e}"))?;
            let policy: Value = serde_json::from_str(&raw).map_err(|e| format!("{policy}: {e}"))?;
            let name = policy["aliases"][name].as_str().unwrap_or(name);
            let slug = policy["agents"][name]
                .as_str()
                .ok_or_else(|| format!("policy has no agent {name}"))?;
            let path = expand_home(&format!("{key_dir}/{slug}.json"));
            std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?
        }
        _ => return Err("give --key-file, --key-bao or --as".into()),
    };
    serde_json::from_str(&text).map_err(|e| format!("key file: {e}"))
}

fn tenant_slug(did: &str) -> Result<(String, String), String> {
    match did.split(':').collect::<Vec<_>>().as_slice() {
        ["did", "web", _, tenant, slug] => Ok((tenant.to_string(), slug.to_string())),
        _ => Err(format!("not a did:web:<host>:<tenant>:<slug>: {did}")),
    }
}

fn client(timeout: std::time::Duration) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|e| e.to_string())
}

async fn get_json(
    http: &reqwest::Client,
    url: &str,
    bearer: Option<&str>,
) -> Result<(u16, Value), String> {
    let mut req = http.get(url);
    if let Some(token) = bearer {
        req = req.bearer_auth(token);
    }
    let resp = req.send().await.map_err(|e| format!("{url}: {e}"))?;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    Ok((
        status,
        serde_json::from_str(&text).unwrap_or_else(|_| json!({"error": text})),
    ))
}

async fn token(t: &Target) -> Result<String, String> {
    let did = t.key["did"].as_str().ok_or("the key has no did")?;
    let seed = t.key["private_key"]
        .as_str()
        .ok_or("the key has no private_key")?;
    let resp = NeutronIdClient::new(t.engine_url.clone())
        .exchange_token(did, seed)
        .await?;
    resp["access_token"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| "token exchange returned no access_token".to_string())
}

/// The broker URL the engine entitles this caller to; `None` on an engine
/// that predates the route.
async fn entitled_endpoint(http: &reqwest::Client, t: &Target) -> Result<Option<String>, String> {
    let (tenant, slug) = tenant_slug(&t.service_did)?;
    let url = format!(
        "{}/api/v1/engine/auth/services/{tenant}/{slug}/endpoints",
        t.engine_url.trim_end_matches('/')
    );
    let (status, body) = get_json(http, &url, Some(&token(t).await?)).await?;
    if status == 404 && !body["error"].to_string().contains("service not found") {
        return Ok(None);
    }
    if status != 200 {
        let detail: String = body["error"].to_string().chars().take(300).collect();
        return Err(format!("service endpoints refused http={status}: {detail}"));
    }
    let endpoints = body["endpoints"].as_array().cloned().unwrap_or_default();
    let chosen = endpoints
        .iter()
        .find(|e| e["name"] == "broker")
        .or(endpoints.first())
        .ok_or("service publishes no endpoint for this caller")?;
    Ok(chosen["url"].as_str().map(str::to_string))
}

/// Older engines carried the broker URL in the card description, as
/// `Endpoint...: <url>/v1`.
fn card_endpoint(card: &Value) -> Option<String> {
    let description = card["description"].as_str()?;
    let after = &description[description.find("Endpoint")?..];
    let url = after[after.find(':')? + 1..].split_whitespace().next()?;
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return None;
    }
    url.split_once("/v1").map(|(base, _)| base.to_string())
}

pub async fn discover(t: &Target) -> Result<Value, String> {
    let http = client(HTTP_TIMEOUT)?;
    let (tenant, slug) = tenant_slug(&t.service_did)?;
    let card_url = format!(
        "{}/{tenant}/{slug}/agent-card.json",
        t.publisher_url.trim_end_matches('/')
    );
    let (status, card) = get_json(&http, &card_url, None).await?;
    if status != 200 || card["extensions"]["did"] != t.service_did.as_str() {
        return Err(format!(
            "service card not found for {} (http={status})",
            t.service_did
        ));
    }
    let endpoint = match &t.endpoint {
        Some(e) => e.clone(),
        None => match entitled_endpoint(&http, t).await? {
            Some(e) => e,
            None => card_endpoint(&card)
                .ok_or("no endpoint: the engine returned none and the card names none")?,
        },
    };
    let (status, desc) = get_json(
        &http,
        &format!("{}/v1/service", endpoint.trim_end_matches('/')),
        None,
    )
    .await?;
    if status != 200 {
        return Err(format!(
            "broker at {endpoint} not reachable (http={status}); it is lab-only"
        ));
    }
    if desc["service_did"] != t.service_did.as_str() {
        return Err("broker serves a different service DID than the card".into());
    }
    let operations: Vec<&Value> = card["skills"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|s| &s["id"])
        .collect();
    Ok(json!({
        "name": card["name"], "service_did": t.service_did,
        "signed": card["signatures"].as_array().is_some_and(|s| !s.is_empty()),
        "endpoint": endpoint, "operations": operations,
        "images": desc["images"], "caps": desc["caps"],
    }))
}

/// One authenticated call to the broker: `open`, `list`, `status` or `release`.
pub async fn call(
    t: &Target,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> Result<Value, String> {
    let endpoint = discover(t).await?["endpoint"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let did = t.key["did"].as_str().ok_or("the key has no did")?;
    let exp = now_secs() + 300;
    let statement = format!("{AUD_PREFIX}\n{did}\n{}\n{exp}", t.service_did);
    let seed = t.key["private_key"]
        .as_str()
        .ok_or("the key has no private_key")?;
    let aud = format!("{exp}.{}", sign_statement(seed, &statement)?);
    let http = client(std::time::Duration::from_secs(180))?;
    let method = reqwest::Method::from_bytes(method.as_bytes()).map_err(|e| e.to_string())?;
    let mut req = http
        .request(
            method.clone(),
            format!("{}{path}", endpoint.trim_end_matches('/')),
        )
        .bearer_auth(token(t).await?)
        .header("X-AgentID-Aud", aud);
    if let Some(body) = body {
        req = req.json(&body);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("{method} {path}: {e}"))?;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    let value: Value = serde_json::from_str(&text).unwrap_or_else(|_| json!({"error": text}));
    if status >= 400 {
        let detail: String = value["error"].to_string().chars().take(300).collect();
        return Err(format!("{method} {path} refused http={status}: {detail}"));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn did_splits_into_tenant_and_slug() {
        assert_eq!(
            tenant_slug("did:web:neutronid.ai:usr_T:svc").unwrap().1,
            "svc"
        );
        assert!(tenant_slug("did:web:neutronid.ai:only").is_err());
    }

    #[test]
    fn broker_url_is_read_from_an_older_card_description() {
        let card = json!({"description": "Kasm broker. Endpoint (private): http://192.0.2.10:8790/v1 sessions"});
        assert_eq!(
            card_endpoint(&card).as_deref(),
            Some("http://192.0.2.10:8790")
        );
        assert_eq!(card_endpoint(&json!({"description": "none"})), None);
        let other = json!({"description": "See http://example.invalid/v1 docs. Endpoint: http://192.0.2.10:8790/v1"});
        assert_eq!(
            card_endpoint(&other).as_deref(),
            Some("http://192.0.2.10:8790")
        );
    }

    #[test]
    fn a_key_needs_a_source() {
        assert!(load_key(None, None, None, "x", "d").is_err());
        assert!(load_key(None, Some("nopath"), None, "x", "d").is_err());
    }
}
