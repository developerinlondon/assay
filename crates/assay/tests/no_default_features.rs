//! What a build without default features still does, and what it says about
//! the parts it leaves out.

#![cfg(not(feature = "server"))]

mod common;

use common::run_lua;
use futures_util::{SinkExt, StreamExt};

#[tokio::test]
async fn server_functions_say_why_they_are_unavailable() {
    for name in ["serve", "serve_with_extra"] {
        let text = run_lua(&format!("http.{name}(0, {{}})"))
            .await
            .unwrap_err()
            .to_string();
        assert!(text.contains(&format!("http.{name}: this build")), "{text}");
        assert!(text.contains("cargo feature `server`"), "{text}");
    }
}

#[tokio::test]
async fn the_websocket_client_still_works() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let echo = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut peer = tokio_tungstenite::accept_async(socket).await.unwrap();
        let message = peer.next().await.unwrap().unwrap();
        peer.send(message).await.unwrap();
    });
    run_lua(&format!(
        r#"local conn = ws.connect("ws://{address}")
        ws.send(conn, "ping")
        assert.eq(ws.recv(conn), "ping")
        ws.close(conn)"#
    ))
    .await
    .unwrap();
    echo.await.unwrap();
}
