//! Following the writer of a database kept in an object store.
//!
//! The servers here are stand-ins that answer as an owl-server does: one
//! that was the writer and refuses, one that only knows who the writer is,
//! and the writer itself.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use owl_client::{Builder, Client, Error, QueryOptions, Row};
use serde_json::{json, Value};

type Answers = HashMap<(&'static str, &'static str), (u16, Value)>;

/// Answers each request with what `answers` holds for its method and path,
/// as (status, body), and keeps the requests it saw.
struct StandIn {
    url: String,
    answers: Arc<Mutex<Answers>>,
    requests: Arc<Mutex<Vec<(String, String)>>>,
    /// The `Idempotency-Key` of each request that carried one.
    keys: Arc<Mutex<Vec<String>>>,
}

impl StandIn {
    fn new(answers: impl IntoIterator<Item = ((&'static str, &'static str), (u16, Value))>) -> StandIn {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
        let url = format!("http://{}", listener.local_addr().expect("its address"));
        let answers = Arc::new(Mutex::new(answers.into_iter().collect::<Answers>()));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let keys = Arc::new(Mutex::new(Vec::new()));
        let (its_answers, its_requests, its_keys) = (answers.clone(), requests.clone(), keys.clone());
        std::thread::spawn(move || {
            for connection in listener.incoming().flatten() {
                let (answers, requests, keys) = (its_answers.clone(), its_requests.clone(), its_keys.clone());
                std::thread::spawn(move || serve(connection, &answers, &requests, &keys));
            }
        });
        StandIn { url, answers, requests, keys }
    }

    fn keys(&self) -> Vec<String> {
        self.keys.lock().unwrap().clone()
    }

    fn requests(&self) -> Vec<(String, String)> {
        self.requests.lock().unwrap().clone()
    }
}

/// Answer the requests of one connection until the client closes it.
fn serve(
    connection: TcpStream,
    answers: &Mutex<Answers>,
    requests: &Mutex<Vec<(String, String)>>,
    keys: &Mutex<Vec<String>>,
) {
    let mut reader = BufReader::new(connection);
    loop {
        let mut first = String::new();
        if reader.read_line(&mut first).unwrap_or(0) == 0 {
            return;
        }
        let mut words = first.split_whitespace();
        let (method, path) = (words.next().unwrap_or("").to_string(), words.next().unwrap_or("").to_string());
        let mut length = 0;
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header).unwrap_or(0) == 0 {
                return;
            }
            let Some((name, value)) = header.trim_end().split_once(':') else { break };
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap_or(0);
            }
            if name.eq_ignore_ascii_case("idempotency-key") {
                keys.lock().unwrap().push(value.trim().to_string());
            }
        }
        let mut body = vec![0; length];
        if reader.read_exact(&mut body).is_err() {
            return;
        }
        let (status, answer) = answers
            .lock()
            .unwrap()
            .iter()
            .find(|((its_method, its_path), _)| *its_method == method && *its_path == path)
            .map(|(_, answer)| answer.clone())
            .unwrap_or((404, json!({ "error": { "code": "not_found", "message": "nothing here" } })));
        requests.lock().unwrap().push((method, path));
        let content = answer.to_string();
        let head = format!(
            "HTTP/1.1 {status} Answer\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            content.len()
        );
        if reader.get_mut().write_all((head + &content).as_bytes()).is_err() {
            return;
        }
    }
}

fn lapsed() -> (u16, Value) {
    (503, json!({ "error": { "code": "lease_lapsed", "message": "this server is no longer the writer" } }))
}

fn names(address: &str) -> (u16, Value) {
    (200, json!({ "writer": 2, "address": address, "lease_ms": 10000, "beat": 1, "publication": 3, "commit": 7 }))
}

fn inserted() -> (u16, Value) {
    (200, json!({ "ids": ["a"], "lsn": 8 }))
}

fn client(url: &str) -> Builder {
    Client::builder(url).token("token").timeout(Duration::from_secs(5))
}

/// An address nothing listens at.
fn free_address() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
    format!("http://{}", listener.local_addr().expect("its address"))
}

fn seen(requests: &[(&str, &str)]) -> Vec<(String, String)> {
    requests.iter().map(|(method, path)| (method.to_string(), path.to_string())).collect()
}

#[tokio::test]
async fn a_write_refused_by_the_old_writer_goes_to_the_new_one() {
    let new = StandIn::new([(("POST", "/v1/insert"), inserted())]);
    let old = StandIn::new([(("POST", "/v1/insert"), lapsed()), (("GET", "/v1/writer"), names(&new.url))]);
    let db = client(&old.url).build();
    assert_eq!(db.insert("notes", [json!({ "id": "a" })]).await.unwrap(), ["a"]);
    assert_eq!(db.url(), new.url);
    assert_eq!(db.last_lsn(), 8);
    // It went with the key it had.
    assert_eq!(old.keys().len(), 1);
    assert_eq!(new.keys(), old.keys());
    // From here on the old server is not asked at all, by a clone either.
    let before = old.requests().len();
    db.clone().insert("notes", [json!({ "id": "a" })]).await.unwrap();
    assert_eq!(old.requests().len(), before);
}

#[tokio::test]
async fn the_refusal_is_returned_when_nobody_names_another_writer() {
    let old = StandIn::new([(("POST", "/v1/insert"), lapsed())]);
    old.answers.lock().unwrap().insert(("GET", "/v1/writer"), names(&old.url));
    let db = client(&old.url).build();
    let error = db.insert("notes", [json!({ "id": "a" })]).await.unwrap_err();
    assert_eq!(error.code(), "lease_lapsed");
    assert_eq!(error.status(), Some(503));
    assert_eq!(db.url(), old.url);
    assert!(!db.find_writer().await);
}

#[tokio::test]
async fn following_can_be_turned_off() {
    let new = StandIn::new([(("POST", "/v1/insert"), inserted())]);
    let old = StandIn::new([(("POST", "/v1/insert"), lapsed()), (("GET", "/v1/writer"), names(&new.url))]);
    let db = client(&old.url).follow_writer(false).build();
    let error = db.insert("notes", [json!({ "id": "a" })]).await.unwrap_err();
    assert_eq!(error.code(), "lease_lapsed");
    assert_eq!(new.requests(), []);
    // Asked to, the client still finds the writer.
    assert!(db.find_writer().await);
    assert_eq!(db.url(), new.url);
}

#[tokio::test]
async fn a_statement_in_a_transaction_does_not_move() {
    let new = StandIn::new([]);
    let old = StandIn::new([
        (("POST", "/v1/transactions"), (200, json!({ "transaction": 4 }))),
        (("POST", "/v1/query"), lapsed()),
        (("POST", "/v1/transactions/4/commit"), lapsed()),
        (("GET", "/v1/writer"), names(&new.url)),
    ]);
    let db = client(&old.url).build();
    let tx = db.begin().await.unwrap();
    let error = tx.query::<Row>("notes", ()).await.unwrap_err();
    assert_eq!(error.code(), "lease_lapsed");
    assert_eq!(tx.commit().await.unwrap_err().code(), "lease_lapsed");
    assert_eq!(new.requests(), []);
    assert_eq!(db.url(), old.url);
}

#[tokio::test]
async fn when_the_writer_is_gone_another_server_says_who_is() {
    let new = StandIn::new([
        (("POST", "/v1/insert"), inserted()),
        (("POST", "/v1/query"), (200, json!({ "rows": [{ "id": "a" }] }))),
    ]);
    let reader = StandIn::new([(("GET", "/v1/writer"), names(&new.url))]);
    let gone = free_address();
    let db = client(&gone).servers([&reader.url]).write_retries(0).build();
    // A read writes nothing, so it is asked of the new writer at once.
    let rows: Vec<Value> = db.query_with("notes", (), QueryOptions::new().read_only(true)).await.unwrap();
    assert_eq!(rows, [json!({ "id": "a" })]);
    assert_eq!(db.url(), new.url);

    // A write with a key goes there too: the key is kept with the write,
    // so the new writer makes it once whether or not the old one did.
    let db = client(&gone).servers([&reader.url]).write_retries(0).build();
    assert_eq!(db.insert("notes", [json!({ "id": "a" })]).await.unwrap(), ["a"]);
    assert_eq!(new.requests(), seen(&[("POST", "/v1/query"), ("POST", "/v1/insert")]));
    assert_eq!(new.keys().len(), 1);

    // A script has no key, and may have been run: it is not sent again.
    // The client has moved, so the next request is.
    let db = client(&gone).servers([&reader.url]).write_retries(0).build();
    let error = db.script("schema notes { id: String }").await.unwrap_err();
    assert!(matches!(&error, Error::Unreachable { url, .. } if *url == gone), "{error}");
    assert_eq!(db.url(), new.url);
    assert_eq!(new.requests().len(), 2);
}

#[tokio::test]
async fn a_named_database_is_asked_for_under_its_name() {
    let new = StandIn::new([(("POST", "/v1/db/shop%201/insert"), inserted())]);
    let old = StandIn::new([
        (("POST", "/v1/db/shop%201/insert"), lapsed()),
        (("GET", "/v1/db/shop%201/writer"), names(&new.url)),
        (("GET", "/v1/db"), (200, json!({ "databases": [{ "name": "shop 1", "open": true }] }))),
        (("PUT", "/v1/db/shop%202"), (200, json!({ "name": "shop 2", "created": true }))),
        (("DELETE", "/v1/db/shop%202"), (200, json!({ "name": "shop 2" }))),
    ]);
    // The server's databases are asked for at the server, whatever the
    // database of the client.
    let db = client(&old.url).database("shop 1").build();
    let databases = db.databases().await.unwrap();
    assert_eq!((databases[0].name.as_str(), databases[0].open), ("shop 1", true));
    assert!(db.create_database("shop 2").await.unwrap());
    db.delete_database("shop 2").await.unwrap();

    assert_eq!(db.insert("notes", [json!({ "id": "a" })]).await.unwrap(), ["a"]);
    assert_eq!(new.requests(), seen(&[("POST", "/v1/db/shop%201/insert")]));
}
