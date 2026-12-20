//! `assay agent send`: one A2A v1.0 `SendMessage` as this agent, optionally
//! inside an existing task or conversation and bound to a harness thread.

use serde_json::{Value, json};

use crate::agent_bindings::BindingStore;
use crate::neutronid::NeutronIdClient;

pub struct SendArgs {
    pub engine_url: String,
    pub publisher_url: String,
    pub did: String,
    pub private_key: String,
    /// Recipient DID: `did:web:<host>:<tenant>:<slug>`.
    pub to_did: String,
    pub text: String,
    /// Reply inside this task (A2A `taskId`).
    pub task_id: Option<String>,
    /// Join this conversation (A2A `contextId`).
    pub context_id: Option<String>,
    /// The message this send answers: completes it when `assay agent serve`
    /// handed it to a live harness.
    pub answers: Option<String>,
    /// `(adapter, harness ref)` to bind the conversation to once it exists.
    pub bind: Option<(String, String)>,
    pub bindings: Option<BindingStore>,
}

fn a2a_url(publisher: &str, did: &str) -> Result<String, String> {
    let mut parts = did
        .strip_prefix("did:web:")
        .ok_or_else(|| format!("not a did:web identifier: {did}"))?
        .split(':');
    let (_host, tenant, slug) = (parts.next(), parts.next(), parts.next());
    match (tenant, slug) {
        (Some(t), Some(s)) if !t.is_empty() && !s.is_empty() => {
            Ok(format!("{}/{t}/{s}/a2a", publisher.trim_end_matches('/')))
        }
        _ => Err(format!("{did} has no tenant and slug")),
    }
}

/// The `SendMessage` request body.
pub fn request_body(args: &SendArgs) -> Value {
    let mut message = json!({
        "messageId": crate::agent_harness::new_uuid(),
        "role": "ROLE_USER",
        "parts": [{ "text": args.text }],
    });
    if let Some(task) = &args.task_id {
        message["taskId"] = json!(task);
    }
    if let Some(context) = &args.context_id {
        message["contextId"] = json!(context);
    }
    json!({
        "jsonrpc": "2.0", "id": 1, "method": "SendMessage",
        "params": { "message": message, "configuration": { "returnImmediately": true } },
    })
}

/// A send that answers a message `assay agent serve` handed to this harness
/// completes that message, which completes the sender's task.
async fn complete_handed_over(
    args: &SendArgs,
    store: &BindingStore,
    message_id: &str,
    token: &str,
) {
    let pending = crate::agent_pending::PendingStore::new(store.state_dir());
    let Some(claim) = pending.claim_message(message_id) else {
        return;
    };
    let url = format!(
        "{}/api/v1/engine/messages/messages/{message_id}/ack",
        args.engine_url.trim_end_matches('/'),
    );
    let sent = reqwest::Client::new()
        .post(&url)
        .bearer_auth(token)
        .json(&json!({}))
        .timeout(std::time::Duration::from_secs(30))
        .send()
        .await;
    if matches!(&sent, Ok(r) if r.status().is_success()) {
        claim.finish();
    } else {
        eprintln!("assay agent send: could not complete {message_id}; the timeout will fail it");
        claim.release();
    }
}

/// Sends and returns `{taskId, contextId, state}`.
pub async fn send(args: SendArgs) -> Result<Value, String> {
    let url = a2a_url(&args.publisher_url, &args.to_did)?;
    let token = NeutronIdClient::new(args.engine_url.clone())
        .exchange_token(&args.did, &args.private_key)
        .await?["access_token"]
        .as_str()
        .ok_or("the engine returned no access token")?
        .to_string();
    let token = token.as_str();
    let resp: Value = reqwest::Client::new()
        .post(&url)
        .bearer_auth(token)
        .header("A2A-Version", "1.0")
        .json(&request_body(&args))
        .timeout(std::time::Duration::from_secs(60))
        .send()
        .await
        .map_err(|e| format!("SendMessage: {e}"))?
        .json()
        .await
        .map_err(|e| format!("SendMessage reply: {e}"))?;
    if let Some(error) = resp.get("error") {
        return Err(format!("SendMessage refused: {error}"));
    }
    let task = &resp["result"]["task"];
    let context = task["contextId"].as_str().unwrap_or_default();
    if let (Some((adapter, reference)), Some(store)) = (&args.bind, &args.bindings) {
        if context.is_empty() {
            return Err("the engine returned no contextId; nothing to bind".into());
        }
        store.put_for(
            context,
            adapter,
            reference,
            crate::neutronid::now_secs(),
            Some(&args.to_did),
        )?;
    }
    if let (Some(message_id), Some(store)) = (&args.answers, &args.bindings) {
        complete_handed_over(&args, store, message_id, token).await;
    }
    Ok(json!({
        "taskId": task["id"],
        "contextId": task["contextId"],
        "state": task["status"]["state"],
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args() -> SendArgs {
        SendArgs {
            engine_url: String::new(),
            publisher_url: "https://neutronid.ai/".into(),
            did: String::new(),
            private_key: String::new(),
            to_did: "did:web:neutronid.ai:usr_a:abc".into(),
            text: "hi".into(),
            task_id: None,
            context_id: None,
            answers: None,
            bind: None,
            bindings: None,
        }
    }

    #[test]
    fn the_endpoint_comes_from_the_recipient_did() {
        assert_eq!(
            a2a_url("https://neutronid.ai/", "did:web:neutronid.ai:usr_a:abc").unwrap(),
            "https://neutronid.ai/usr_a/abc/a2a"
        );
        assert!(a2a_url("https://x", "did:web:neutronid.ai").is_err());
        assert!(a2a_url("https://x", "colossus").is_err());
    }

    #[test]
    fn a_reply_names_its_task_and_conversation() {
        let mut a = args();
        a.task_id = Some("T1".into());
        a.context_id = Some("C1".into());
        let m = &request_body(&a)["params"]["message"];
        assert_eq!(
            (m["taskId"].as_str(), m["contextId"].as_str()),
            (Some("T1"), Some("C1"))
        );
        assert!(
            request_body(&args())["params"]["message"]
                .get("taskId")
                .is_none()
        );
    }
}
