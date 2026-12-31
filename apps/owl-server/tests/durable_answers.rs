//! An answer is held until what it was made from is on disk, and no longer.
//!
//! A commit is held on its way to disk by a sink for the log that does not
//! return: it is applied, and is seen by whoever looks, and may yet be lost.

use owl_db::storage::RustStore;
use owl_db::storage_engine::WalSink;
use owl_db::OQLResult;
use owl_server::{router, Options};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;

/// Holds the next shipment until told to let it go.
#[derive(Default)]
struct Held(Mutex<Option<(Sender<()>, Receiver<()>)>>);

impl WalSink for Held {
    fn ship_wal(&self, _first: u64, _last: u64, _bytes: &[u8]) -> OQLResult<()> {
        let armed = self.0.lock().unwrap().take();
        if let Some((entered, release)) = armed {
            entered.send(()).unwrap();
            release.recv().unwrap();
        }
        Ok(())
    }
}

struct Served {
    store: Arc<RustStore>,
    held: Arc<Held>,
    http: SocketAddr,
    binary: SocketAddr,
    _runtime: tokio::runtime::Runtime,
    _directory: TempDir,
}

fn served() -> Served {
    let directory = TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(directory.path().join("db.owl"), 16 << 20).unwrap());
    let held = Arc::new(Held::default());
    store.replicate_wal(held.clone()).unwrap();
    let (app, janitor) = router(store.clone(), Options::default());
    let binary = janitor.spawn_binary_listener("127.0.0.1:0".parse().unwrap()).unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let listener = runtime.block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
    let http = listener.local_addr().unwrap();
    runtime.spawn(async move { axum::serve(listener, app).await.unwrap() });
    let served = Served { store, held, http, binary, _runtime: runtime, _directory: directory };
    let source = r#"
        schema orders { id: String, status: String }
        orders.insert [ { id: "o1", status: "new" }, { id: "o2", status: "new" } ]
    "#;
    ask(served.http, "/v1/script", &json!({ "source": source }), None);
    served
}

fn ask(http: SocketAddr, path: &str, body: &Value, key: Option<&str>) -> Value {
    let mut stream = TcpStream::connect(http).unwrap();
    let body = body.to_string();
    let key = key.map(|key| format!("idempotency-key: {key}\r\n")).unwrap_or_default();
    write!(
        stream,
        "POST {path} HTTP/1.1\r\nhost: owl\r\nconnection: close\r\ncontent-type: application/json\r\n{key}content-length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    let (head, body) = answer.split_once("\r\n\r\n").unwrap();
    assert!(head.starts_with("HTTP/1.1 200"), "{answer}");
    serde_json::from_str(body).unwrap()
}

fn frame(stream: &mut TcpStream, op: u8, body: &[u8]) -> Vec<u8> {
    stream.write_all(&(1 + body.len() as u32).to_le_bytes()).unwrap();
    stream.write_all(&[op]).unwrap();
    stream.write_all(body).unwrap();
    let mut length = [0; 4];
    stream.read_exact(&mut length).unwrap();
    let mut answer = vec![0; u32::from_le_bytes(length) as usize];
    stream.read_exact(&mut answer).unwrap();
    assert_ne!(answer[0], 0x81, "{}", String::from_utf8_lossy(&answer));
    answer.split_off(1)
}

/// Send a statement as a binary write, and give its rows.
fn binary_write(binary: SocketAddr, oql: &str) -> Value {
    let mut stream = TcpStream::connect(binary).unwrap();
    let mut body = frame(&mut stream, 0x02, oql.as_bytes());
    body.extend_from_slice(&0u16.to_le_bytes());
    serde_json::from_slice(&frame(&mut stream, 0x05, &body)).unwrap()
}

/// What `work` gives, and whether it gave it while a change of order o1 was
/// held on its way to disk.
fn beside_a_held_write<T: Send>(served: &Served, to: &str, work: impl FnOnce() -> T + Send) -> (T, bool) {
    let (entered, has_entered) = channel();
    let (release, released) = channel();
    *served.held.0.lock().unwrap() = Some((entered, released));
    std::thread::scope(|threads| {
        let change = format!("orders.where {{ .id == \"o1\" }}.update {{ status: \"{to}\" }}");
        let http = served.http;
        let writer = threads.spawn(move || ask(http, "/v1/query", &json!({ "query": change }), None));
        has_entered.recv_timeout(Duration::from_secs(20)).unwrap();
        assert!(served.store.durable_lsn() < served.store.committed_lsn());
        let (gave, given) = channel();
        threads.spawn(move || gave.send(work()).unwrap());
        let early = given.recv_timeout(Duration::from_millis(400)).ok();
        let at_once = early.is_some();
        release.send(()).unwrap();
        let answer = early.unwrap_or_else(|| given.recv_timeout(Duration::from_secs(20)).unwrap());
        let written = writer.join().unwrap();
        assert!(written["lsn"].as_u64().unwrap() >= served.store.committed_lsn());
        (answer, at_once)
    })
}

/// A write that changes nothing makes no commit of its own to wait for, so
/// what it read is all that can hold it back.
fn changing_nothing(id: &str, status: &str) -> String {
    format!("orders.where {{ .id == \"{id}\" && .status == \"{status}\" }}.update {{ status: \"never\" }}")
}

#[test]
fn a_write_waits_for_what_it_read_and_for_nothing_else() {
    let served = served();
    let query = |oql: String| ask(served.http, "/v1/query", &json!({ "query": oql }), None);

    // Order o1 is no longer new, which only the held commit says.
    let (answer, at_once) = beside_a_held_write(&served, "paid", || query(changing_nothing("o1", "new")));
    assert_eq!((answer["rows"].as_array().unwrap().len(), at_once), (0, false), "{answer}");
    // Order o2 is another order.
    let before = served.store.durable_lsn();
    let (answer, at_once) = beside_a_held_write(&served, "sent", || query(changing_nothing("o2", "paid")));
    assert_eq!((answer["rows"].as_array().unwrap().len(), at_once), (0, true), "{answer}");
    // Its number is of a commit that is safe, and not of the one held.
    assert_eq!(answer["lsn"], json!(before));

    // The same over the binary protocol.
    let (rows, at_once) =
        beside_a_held_write(&served, "back", || binary_write(served.binary, &changing_nothing("o1", "sent")));
    assert_eq!((rows, at_once), (json!([]), false));
    let (rows, at_once) =
        beside_a_held_write(&served, "lost", || binary_write(served.binary, &changing_nothing("o2", "paid")));
    assert_eq!((rows, at_once), (json!([]), true));
}

#[test]
fn a_script_and_a_transactions_statement_wait_for_what_they_read() {
    let served = served();
    let order = |id: &str| format!("orders.where {{ .id == \"{id}\" }}.select {{ status }}");
    let script = |id: &str| ask(served.http, "/v1/script", &json!({ "source": order(id) }), None);
    let (answer, at_once) = beside_a_held_write(&served, "paid", || script("o1"));
    assert_eq!((&answer["rows"][0]["status"], at_once), (&json!("paid"), false), "{answer}");

    let begun = ask(served.http, "/v1/transactions", &json!({}), None)["transaction"].clone();
    let within = |oql: String| ask(served.http, "/v1/query", &json!({ "query": oql, "transaction": begun }), None);
    // With a write of its own pending, which is on its way to no disk.
    within("orders.insert { id: \"o3\", status: \"new\" }".to_string());
    let (answer, at_once) = beside_a_held_write(&served, "sent", || within(order("o1")));
    assert_eq!((&answer["rows"][0]["status"], at_once), (&json!("sent"), false), "{answer}");
    let (answer, at_once) = beside_a_held_write(&served, "back", || within(order("o2")));
    assert_eq!((&answer["rows"][0]["status"], at_once), (&json!("new"), true), "{answer}");
    assert_eq!(answer.get("lsn"), None);
}

#[test]
fn every_kind_of_write_carries_a_number_no_earlier_than_its_commit() {
    let served = served();
    let is_current = |answer: &Value| {
        assert_eq!(answer["lsn"], json!(served.store.committed_lsn()), "{answer}");
    };
    let update = json!({ "query": "orders.where { .id == \"o1\" }.update { status: \"paid\" }" });
    is_current(&ask(served.http, "/v1/query", &update, None));
    is_current(&ask(served.http, "/v1/query", &update, Some("a")));
    let insert = |id: &str| json!({ "collection": "orders", "documents": [{ "id": id, "status": "new" }] });
    is_current(&ask(served.http, "/v1/insert", &insert("o4"), None));
    let first = ask(served.http, "/v1/insert", &insert("o5"), Some("b"));
    is_current(&first);
    // Sent again it is given its answer, with the number as it is now.
    is_current(&ask(served.http, "/v1/insert", &insert("o6"), None));
    let again = ask(served.http, "/v1/insert", &insert("o5"), Some("b"));
    is_current(&again);
    assert_eq!(again["ids"], first["ids"]);

    let begun = ask(served.http, "/v1/transactions", &json!({}), None)["transaction"].clone();
    ask(served.http, "/v1/query", &json!({ "query": update["query"], "transaction": begun }), None);
    is_current(&ask(served.http, &format!("/v1/transactions/{begun}/commit"), &json!({}), None));
}
