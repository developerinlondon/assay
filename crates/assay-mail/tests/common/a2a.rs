//! A2A JSON-RPC calls against `/{tenant}/{slug}/a2a`.

use serde_json::{Value, json};

use super::{Reply, Who, World};

pub fn path_for(did: &str) -> String {
    let rest = did
        .strip_prefix("did:web:neutronid.ai:")
        .expect("agentid DID");
    let (tenant, slug) = rest.split_once(':').expect("tenant:slug");
    format!("/{tenant}/{slug}/a2a")
}

impl World {
    /// One JSON-RPC call with `A2A-Version: 1.0`.
    pub async fn a2a(&self, who: Who<'_>, to: &str, method: &str, params: Value) -> Reply {
        let body = json!({ "jsonrpc": "2.0", "id": 7, "method": method, "params": params });
        self.request(
            who,
            "POST",
            &path_for(to),
            &[("a2a-version", "1.0")],
            Some(body),
        )
        .await
    }

    /// `SendMessage` with `message` (an A2A Message object), returning at once.
    pub async fn a2a_message(&self, who: Who<'_>, to: &str, message: Value) -> Reply {
        let params = json!({ "message": message, "configuration": { "returnImmediately": true } });
        self.a2a(who, to, "SendMessage", params).await
    }

    /// `SendMessage` with one text part, returning at once.
    pub async fn a2a_send(&self, who: Who<'_>, to: &str, message_id: &str, text: &str) -> Reply {
        self.a2a(
            who,
            to,
            "SendMessage",
            json!({
                "message": { "messageId": message_id, "role": "ROLE_USER", "parts": [{ "text": text }] },
                "configuration": { "returnImmediately": true },
            }),
        )
        .await
    }
}

/// The `ErrorInfo.reason` of a JSON-RPC error reply.
pub fn reason(reply: &Reply) -> &str {
    reply.body["error"]["data"][0]["reason"]
        .as_str()
        .unwrap_or("")
}

pub fn code(reply: &Reply) -> i64 {
    reply.body["error"]["code"].as_i64().unwrap_or(0)
}
