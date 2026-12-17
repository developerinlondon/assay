//! A local HTTP receiver that records every request and answers with a
//! scripted sequence of statuses (then 200).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::any;

#[derive(Clone, Debug)]
pub struct Hit {
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

impl Hit {
    pub fn header(&self, name: &str) -> String {
        self.headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string()
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).expect("json body")
    }
}

#[derive(Clone, Default)]
struct Script {
    hits: Arc<Mutex<Vec<Hit>>>,
    statuses: Arc<Mutex<VecDeque<u16>>>,
    redirect_to: Arc<Mutex<Option<String>>>,
}

pub struct Receiver {
    pub url: String,
    pub origin: String,
    script: Script,
}

async fn record(State(s): State<Script>, headers: HeaderMap, body: Bytes) -> Response {
    s.hits.lock().unwrap().push(Hit {
        headers,
        body: body.to_vec(),
    });
    if let Some(to) = s.redirect_to.lock().unwrap().clone() {
        let mut r = StatusCode::FOUND.into_response();
        r.headers_mut()
            .insert(header::LOCATION, HeaderValue::from_str(&to).unwrap());
        return r;
    }
    let status = s.statuses.lock().unwrap().pop_front().unwrap_or(200);
    (
        StatusCode::from_u16(status).unwrap(),
        [(header::CONTENT_TYPE, "application/json")],
        r#"{"jsonrpc":"2.0","id":1,"result":{}}"#,
    )
        .into_response()
}

impl Receiver {
    pub async fn start() -> Self {
        let script = Script::default();
        let app = Router::new()
            .route("/hook", any(record))
            .with_state(script.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            url: format!("http://{addr}/hook"),
            origin: format!("http://{addr}"),
            script,
        }
    }

    pub fn answer(&self, statuses: &[u16]) {
        self.script.statuses.lock().unwrap().extend(statuses);
    }

    pub fn redirect(&self, to: &str) {
        *self.script.redirect_to.lock().unwrap() = Some(to.to_string());
    }

    pub fn hits(&self) -> Vec<Hit> {
        self.script.hits.lock().unwrap().clone()
    }
}
