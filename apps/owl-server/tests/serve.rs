//! The server over a real socket: with a thread to each connection, and
//! with connections past that many.

use std::sync::Arc;
use std::time::{Duration, Instant};

use owl_db::storage::RustStore;
use owl_server::{router, serve::serve, Options};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

struct Served {
    address: std::net::SocketAddr,
    stop: oneshot::Sender<()>,
    done: tokio::task::JoinHandle<std::io::Result<()>>,
    _dir: tempfile::TempDir,
}

async fn served(threads: usize) -> Served {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(RustStore::new(dir.path().join("db.owl"), 16 << 20).unwrap());
    let (app, _) = router(store, Options::default());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let done = tokio::spawn(serve(listener, app, threads, async {
        let _ = stopped.await;
    }));
    Served { address, stop, done, _dir: dir }
}

/// Ask on a connection that stays open, and give the status and body.
async fn post(stream: &mut TcpStream, path: &str, body: &str) -> (u16, String) {
    let request = format!(
        "POST {path} HTTP/1.1\r\nhost: owl\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut read = Vec::new();
    loop {
        let mut chunk = [0; 4096];
        let got = stream.read(&mut chunk).await.unwrap();
        assert!(got > 0, "the connection closed early");
        read.extend_from_slice(&chunk[..got]);
        let text = String::from_utf8_lossy(&read);
        let Some((head, rest)) = text.split_once("\r\n\r\n") else {
            continue;
        };
        let length: usize = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length: "))
            .expect("a length")
            .parse()
            .unwrap();
        if rest.len() >= length {
            return (head[9..12].parse().unwrap(), rest.to_string());
        }
    }
}

/// Connections with threads of their own and without one are answered alike,
/// several requests to each, and stopping closes them all.
#[tokio::test]
async fn serves_with_and_without_own_threads() {
    for threads in [0, 1, 8] {
        let served = served(threads).await;
        let mut connections = Vec::new();
        for _ in 0..3 {
            connections.push(TcpStream::connect(served.address).await.unwrap());
        }
        let script = r#"{"source": "schema notes { id: String, n: Integer }"}"#;
        let (status, body) = post(&mut connections[0], "/v1/script", script).await;
        assert_eq!(status, 200, "{body}");
        for (number, stream) in connections.iter_mut().enumerate() {
            let insert = format!(r#"{{"collection": "notes", "documents": [{{"id": "{number}", "n": {number}}}]}}"#);
            let (status, body) = post(stream, "/v1/insert", &insert).await;
            assert_eq!(status, 200, "{body}");
        }
        for stream in &mut connections {
            let (status, body) = post(stream, "/v1/query", r#"{"query": "notes.where { .n >= 0 }.count()"}"#).await;
            assert_eq!(status, 200, "{body}");
            assert!(body.contains('3'), "{body}");
        }

        served.stop.send(()).unwrap();
        served.done.await.unwrap().unwrap();
        let mut rest = Vec::new();
        for stream in &mut connections {
            assert_eq!(stream.read_to_end(&mut rest).await.unwrap(), 0);
        }
        assert!(TcpStream::connect(served.address).await.is_err());
    }
}

/// A statement that takes a while keeps nobody else waiting: not another
/// connection with a thread of its own, and not one without.
#[tokio::test]
async fn a_long_statement_stalls_only_its_own_connection() {
    let served = served(1).await;
    let mut long = TcpStream::connect(served.address).await.unwrap();
    let script = r#"{"source": "schema notes { id: String, n: Integer }"}"#;
    assert_eq!(post(&mut long, "/v1/script", script).await.0, 200);
    let documents: Vec<String> = (0..3000).map(|n| format!(r#"{{"id": "{n}", "n": {n}}}"#)).collect();
    let insert = format!(r#"{{"collection": "notes", "documents": [{}]}}"#, documents.join(","));
    assert_eq!(post(&mut long, "/v1/insert", &insert).await.0, 200);

    // Every note for every note for every note, until its time runs out.
    let slow = r#"{"query": "notes.select { n, all: notes.select { n, all: notes.select { n } } }", "max_ms": 1000}"#;
    let asked = tokio::spawn(async move {
        let (_, body) = post(&mut long, "/v1/query", slow).await;
        assert!(body.contains("over_budget"), "it was not long: {}", &body[..body.len().min(200)]);
        Instant::now()
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    for _ in 0..2 {
        let mut other = TcpStream::connect(served.address).await.unwrap();
        let (status, body) = post(&mut other, "/v1/query", r#"{"query": "notes.count()"}"#).await;
        assert_eq!(status, 200, "{body}");
    }
    let others = Instant::now();
    let long_done = asked.await.unwrap();
    assert!(others < long_done, "the others waited for the long statement");

    served.stop.send(()).unwrap();
    served.done.await.unwrap().unwrap();
}
