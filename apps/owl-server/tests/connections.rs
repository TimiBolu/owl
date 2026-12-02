//! A connection a client keeps open is still good for its next request,
//! however the client sent the last one.

use owl_db::storage::RustStore;
use owl_server::{router, Options};
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Read one HTTP answer: its status line, and its body by Content-Length.
async fn answer(stream: &mut TcpStream) -> (String, String) {
    let mut seen = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        let text = String::from_utf8_lossy(&seen).to_string();
        if let Some((head, body)) = text.split_once("\r\n\r\n") {
            let length = head
                .lines()
                .find_map(|line| line.to_ascii_lowercase().strip_prefix("content-length:").map(|n| n.trim().parse::<usize>().unwrap()))
                .unwrap_or(0);
            if body.len() >= length {
                return (head.lines().next().unwrap_or("").to_string(), body[..length].to_string());
            }
        }
        let read = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buffer))
            .await
            .expect("the server answers within five seconds")
            .expect("the connection can be read");
        assert!(read > 0, "the server closed the connection; it had sent: {text:?}");
        seen.extend_from_slice(&buffer[..read]);
    }
}

/// A request whose body goes in a packet of its own, a moment after its
/// headers, as Python's http.client sends one.
async fn in_two_packets(stream: &mut TcpStream, path: &str) -> (String, String) {
    let head = format!("POST {path} HTTP/1.1\r\nHost: owl\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n");
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    stream.write_all(b"{}").await.unwrap();
    stream.flush().await.unwrap();
    answer(stream).await
}

#[tokio::test]
async fn a_body_sent_after_its_headers_does_not_cost_the_connection() {
    let directory = TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(directory.path().join("db.owl"), 16 << 20).unwrap());
    let options = Options { backup_directory: Some(directory.path().join("backups")), ..Options::default() };
    let (app, _janitor) = router(store, options);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    // Every request that takes a body it has no use for, each followed on
    // the same connection by the next. One that left its body unread would
    // have the connection closed under the request after it.
    let mut stream = TcpStream::connect(address).await.unwrap();
    let (status, begun) = in_two_packets(&mut stream, "/v1/transactions").await;
    assert!(status.contains("200"), "{status} {begun}");
    let id = serde_json::from_str::<serde_json::Value>(&begun).unwrap()["transaction"].as_u64().unwrap();
    let (status, body) = in_two_packets(&mut stream, &format!("/v1/transactions/{id}/commit")).await;
    assert!(status.contains("200"), "{status} {body}");

    let (_, begun) = in_two_packets(&mut stream, "/v1/transactions").await;
    let id = serde_json::from_str::<serde_json::Value>(&begun).unwrap()["transaction"].as_u64().unwrap();
    let (status, body) = in_two_packets(&mut stream, &format!("/v1/transactions/{id}/rollback")).await;
    assert!(status.contains("200"), "{status} {body}");

    let (status, body) = in_two_packets(&mut stream, "/v1/backups").await;
    assert!(status.contains("200"), "{status} {body}");

    // And the connection is still there for one more.
    let (status, body) = in_two_packets(&mut stream, "/v1/transactions").await;
    assert!(status.contains("200"), "{status} {body}");
}
