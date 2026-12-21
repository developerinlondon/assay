//! Persona, icon and the JWS-signed card. Each test pins who may see the
//! private voice and what may be published.

use super::lab::*;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use tower::ServiceExt;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";

fn persona() -> Value {
    json!({ "persona": {
        "public": { "pronouns": "she/her", "voice": { "language": "en", "locale": "en-GB", "accent": "Scottish", "style": "warm" } },
        "private": { "voice": { "provider": "elevenlabs", "voice_id": "v-123", "rate": 1.1, "pitch": -2.0 } },
    }})
}

async fn put_icon(l: &Lab, token: &str, bytes: &[u8]) -> StatusCode {
    let req = Request::builder()
        .method("PUT")
        .uri("/api/agent-self/icon")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .body(Body::from(bytes.to_vec()))
        .unwrap();
    let resp = l.app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let _ = to_bytes(resp.into_body(), 1 << 20).await;
    status
}

async fn card(l: &Lab, did: &str) -> Value {
    let (tenant, slug) = did_parts(did);
    let path = format!("/pub/{tenant}/{slug}/agent-card.json");
    l.call("GET", &path, Auth::None, None).await.body
}

#[tokio::test]
async fn private_voice_reaches_only_owner_self_and_approved_subscribers() {
    let l = lab().await;
    let a = l.agent(OWNER, "Ada", 1).await;
    let token = l.token(&a.did, &a.key).await;
    let r = l
        .call(
            "PATCH",
            "/api/agent-self",
            Auth::Bearer(&token),
            Some(persona()),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(
        r.body["persona"]["private"]["voice"]["voice_id"],
        json!("v-123")
    );

    let public = card(&l, &a.did).await;
    let ext = &public["capabilities"]["extensions"][2];
    assert_eq!(
        ext["uri"],
        json!("https://identity.example.test/ext/persona/v1")
    );
    assert_eq!(ext["params"]["pronouns"], json!("she/her"));
    assert_eq!(ext["params"]["voice"]["accent"], json!("Scottish"));
    assert!(
        !public.to_string().contains("v-123"),
        "private voice on card"
    );

    let path = format!("/api/agents/{}/persona", a.did);
    let owner = l.call("GET", &path, Auth::Session(OWNER), None).await;
    assert_eq!(owner.body["private"]["voice"]["voice_id"], json!("v-123"));

    let outsider = l.agent(STRANGER, "Out", 3).await;
    let out_token = l.token(&outsider.did, &outsider.key).await;
    let other = l.call("GET", &path, Auth::Bearer(&out_token), None).await;
    assert_eq!(other.status, StatusCode::OK);
    assert_eq!(other.body["public"]["pronouns"], json!("she/her"));
    assert!(other.body.get("private").is_none(), "{:?}", other.body);

    let (tenant, slug) = did_parts(&a.did);
    let not_service = l
        .call(
            "POST",
            &format!("/api/services/{tenant}/{slug}/install"),
            Auth::Session(STRANGER),
            Some(json!({})),
        )
        .await;
    assert_eq!(
        not_service.status,
        StatusCode::NOT_FOUND,
        "only services take subscriptions"
    );
    let kind = l
        .call(
            "PATCH",
            &format!("/api/agent-instances/{}", a.id),
            Auth::Session(OWNER),
            Some(json!({ "kind": "service" })),
        )
        .await;
    assert_eq!(kind.status, StatusCode::OK);
    let install = l
        .call(
            "POST",
            &format!("/api/services/{tenant}/{slug}/install"),
            Auth::Session(STRANGER),
            Some(json!({})),
        )
        .await;
    let sub = install.body["id"].as_str().unwrap().to_string();
    let pending = l.call("GET", &path, Auth::Bearer(&out_token), None).await;
    assert!(
        pending.body.get("private").is_none(),
        "unapproved subscription"
    );
    let approve = l
        .call(
            "POST",
            &format!("/api/service-subscriptions/{sub}/approval"),
            Auth::Session(OWNER),
            Some(json!({ "approved": true })),
        )
        .await;
    assert_eq!(approve.status, StatusCode::OK, "{:?}", approve.body);
    let approved = l.call("GET", &path, Auth::Bearer(&out_token), None).await;
    assert_eq!(
        approved.body["private"]["voice"]["voice_id"],
        json!("v-123")
    );

    let (_, _) = (tenant, slug);
    let id = r.body["id"].as_str().unwrap();
    let events = l
        .call(
            "GET",
            &format!("/api/agent-instances/{id}/events"),
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(events.status, StatusCode::OK);
    assert!(
        !events.body.to_string().contains("v-123"),
        "private voice stays out of the audit trail"
    );
}

#[tokio::test]
async fn persona_values_are_validated() {
    let l = lab().await;
    let a = l.agent(OWNER, "Ada", 1).await;
    let token = l.token(&a.did, &a.key).await;
    for bad in [
        json!({ "persona": { "public": { "pronouns": "xe/xem" } } }),
        json!({ "persona": { "public": { "voice": { "language": "English" } } } }),
        json!({ "persona": { "public": { "voice": { "locale": "en_GB" } } } }),
        json!({ "persona": { "public": { "voice": { "accent": "a\u{7}" } } } }),
        json!({ "persona": { "private": { "voice": { "rate": 9.0 } } } }),
        json!({ "persona": { "private": { "voice": { "pitch": -21.0 } } } }),
        json!({ "persona": { "private": { "voice": { "audio": "x" } } } }),
    ] {
        let r = l
            .call(
                "PATCH",
                "/api/agent-self",
                Auth::Bearer(&token),
                Some(bad.clone()),
            )
            .await;
        assert!(r.status.is_client_error(), "{bad} -> {}", r.status);
    }
    let r = l
        .call(
            "PATCH",
            "/api/agent-self",
            Auth::Bearer(&token),
            Some(json!({ "persona": { "public": { "pronouns": "they/them" } } })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
}

#[tokio::test]
async fn icon_is_raster_only_and_published_inline() {
    let l = lab().await;
    let a = l.agent(OWNER, "Ada", 1).await;
    let token = l.token(&a.did, &a.key).await;
    let svg = b"<svg xmlns='http://www.w3.org/2000/svg'><script>alert(1)</script></svg>";
    assert_eq!(put_icon(&l, &token, svg).await, StatusCode::BAD_REQUEST);
    assert_eq!(
        put_icon(&l, &token, &vec![0x89; 16 * 1024 + 1]).await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(put_icon(&l, &token, PNG).await, StatusCode::OK);
    let icon = card(&l, &a.did).await["iconUrl"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(icon.starts_with("data:image/png;base64,"), "{icon}");
}

#[tokio::test]
async fn any_persona_change_drops_the_card_signature() {
    use ed25519_dalek::Signer;
    let l = lab().await;
    let a = l.agent(OWNER, "Ada", 1).await;
    let token = l.token(&a.did, &a.key).await;
    let before = card(&l, &a.did).await;
    let protected = b64(json!({ "alg": "EdDSA", "kid": format!("{}#key-1", a.did) })
        .to_string()
        .as_bytes());
    let input = format!("{protected}.{}", b64(canonical(&before).as_bytes()));
    let signature = b64(&a.key.sign(input.as_bytes()).to_bytes());
    let r = l
        .call(
            "POST",
            "/api/agent-card-signature",
            Auth::None,
            Some(json!({ "did": a.did, "protected": protected, "signature": signature })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(
        card(&l, &a.did).await["signatures"][0]["signature"],
        json!(signature)
    );

    l.call(
        "PATCH",
        "/api/agent-self",
        Auth::Bearer(&token),
        Some(json!({ "persona": { "public": { "pronouns": "it/its" } } })),
    )
    .await;
    assert!(card(&l, &a.did).await.get("signatures").is_none());
}

fn canonical(v: &Value) -> String {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            let f: Vec<String> = keys
                .into_iter()
                .map(|k| format!("{}:{}", Value::String(k.clone()), canonical(&m[k])))
                .collect();
            format!("{{{}}}", f.join(","))
        }
        Value::Array(a) => format!(
            "[{}]",
            a.iter().map(canonical).collect::<Vec<_>>().join(",")
        ),
        o => o.to_string(),
    }
}
