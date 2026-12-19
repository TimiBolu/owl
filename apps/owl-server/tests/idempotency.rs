//! A write sent with an `Idempotency-Key` is made once however many times
//! it is sent: a client that did not hear the answer sends it again.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use owl_db::storage::RustStore;
use owl_server::{router, Janitor, Options};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tower::ServiceExt;

struct Service {
    directory: TempDir,
    app: Router,
    janitor: Janitor,
}

/// An answer: its status, whether it was one kept from before, and its body.
type Answer = (StatusCode, bool, Value);

impl Service {
    async fn start() -> Self {
        Self::open(TempDir::new().unwrap(), Options::default(), true).await
    }

    async fn open(directory: TempDir, options: Options, new: bool) -> Self {
        let store = Arc::new(RustStore::new(directory.path().join("db.owl"), 16 << 20).unwrap());
        let (app, janitor) = router(store, options);
        let service = Self { directory, app, janitor };
        if new {
            let source = "schema counters { id: String, n: Integer }\n counters.insert [ { id: \"a\", n: 0 } ]\n schema notes { id: String, text: String }";
            let (status, _, answer) = service.post("/v1/script", json!({ "source": source }), None).await;
            assert_eq!(status, StatusCode::OK, "{answer}");
        }
        service
    }

    async fn post(&self, path: &str, body: Value, key: Option<&str>) -> Answer {
        let mut request = Request::builder().method("POST").uri(path).header("content-type", "application/json");
        if let Some(key) = key {
            request = request.header("Idempotency-Key", key);
        }
        let response = self.app.clone().oneshot(request.body(Body::from(body.to_string())).unwrap()).await.unwrap();
        let status = response.status();
        let replayed = response.headers().get("idempotent-replayed").is_some();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, replayed, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    async fn query(&self, text: &str, key: Option<&str>) -> Answer {
        self.post("/v1/query", json!({ "query": text }), key).await
    }

    async fn n(&self) -> i64 {
        let (_, _, answer) = self.query(r#"counters.where { .id == "a" }.select { n }"#, None).await;
        answer["rows"][0]["n"].as_i64().unwrap()
    }

    async fn notes(&self) -> usize {
        let (_, _, answer) = self.query("notes.select { id }", None).await;
        answer["rows"].as_array().unwrap().len()
    }
}

const ADD_ONE: &str = r#"counters.where { .id == "a" }.update { n: .n + 1 }"#;

#[tokio::test]
async fn a_statement_sent_twice_with_one_key_is_run_once() {
    let service = Service::start().await;
    let (status, replayed, first) = service.query(ADD_ONE, Some("k1")).await;
    assert_eq!((status, replayed), (StatusCode::OK, false), "{first}");
    let (status, replayed, second) = service.query(ADD_ONE, Some("k1")).await;
    assert_eq!((status, replayed), (StatusCode::OK, true), "{second}");
    assert_eq!(first, second);
    assert_eq!(service.n().await, 1);

    // Another key is another write, and no key is a write every time.
    service.query(ADD_ONE, Some("k2")).await;
    service.query(ADD_ONE, None).await;
    service.query(ADD_ONE, None).await;
    assert_eq!(service.n().await, 4);
}

#[tokio::test]
async fn an_insert_sent_twice_with_one_key_is_made_once_and_gives_the_same_ids() {
    let service = Service::start().await;
    let body = json!({ "collection": "notes", "documents": [{ "id": "n1", "text": "one" }, { "id": "n2", "text": "two" }] });
    let (status, _, first) = service.post("/v1/insert", body.clone(), Some("ins")).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let (status, replayed, second) = service.post("/v1/insert", body, Some("ins")).await;
    assert_eq!((status, replayed), (StatusCode::OK, true));
    assert_eq!(first["ids"], second["ids"]);
    assert_eq!(service.notes().await, 2);
}

#[tokio::test]
async fn a_key_names_one_request() {
    let service = Service::start().await;
    service.query(ADD_ONE, Some("k")).await;
    let (status, _, answer) = service.query(r#"counters.where { .id == "a" }.update { n: .n + 5 }"#, Some("k")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(answer["error"]["code"], "key_reused");
    assert_eq!(service.n().await, 1);
}

#[tokio::test]
async fn a_write_that_failed_keeps_nothing_and_may_be_sent_again() {
    let service = Service::start().await;
    let bad = json!({ "collection": "notes", "documents": [{ "id": "n1", "text": 7 }] });
    let (status, _, _) = service.post("/v1/insert", bad.clone(), Some("k")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, replayed, _) = service.post("/v1/insert", bad, Some("k")).await;
    assert_eq!((status, replayed), (StatusCode::UNPROCESSABLE_ENTITY, false));
    assert_eq!(service.notes().await, 0);
}

#[tokio::test]
async fn a_read_with_a_key_is_a_read_each_time() {
    let service = Service::start().await;
    let read = r#"counters.where { .id == "a" }.select { n }"#;
    let (_, _, before) = service.query(read, Some("r")).await;
    service.query(ADD_ONE, None).await;
    let (_, replayed, after) = service.query(read, Some("r")).await;
    assert!(!replayed);
    assert_eq!(before["rows"][0]["n"], 0);
    assert_eq!(after["rows"][0]["n"], 1);
}

#[tokio::test]
async fn a_commit_sent_again_is_told_whether_it_was_made() {
    let service = Service::start().await;
    let (_, _, begun) = service.post("/v1/transactions", json!({}), None).await;
    let id = begun["transaction"].as_u64().unwrap();
    let body = json!({ "query": ADD_ONE, "transaction": id });
    assert_eq!(service.post("/v1/query", body, None).await.0, StatusCode::OK);
    let commit = format!("/v1/transactions/{id}/commit");
    let (status, replayed, first) = service.post(&commit, json!({}), Some("c1")).await;
    assert_eq!((status, replayed), (StatusCode::OK, false), "{first}");
    let (status, replayed, second) = service.post(&commit, json!({}), Some("c1")).await;
    assert_eq!((status, replayed), (StatusCode::OK, true));
    assert_eq!(second["committed"], true);
    assert_eq!(first, second);
    assert_eq!(service.n().await, 1);

    // A commit that was never made: the transaction was rolled back, and
    // the same commit sent again is told there is no such transaction.
    let (_, _, begun) = service.post("/v1/transactions", json!({}), None).await;
    let id = begun["transaction"].as_u64().unwrap();
    service.post("/v1/query", json!({ "query": ADD_ONE, "transaction": id }), None).await;
    service.post(&format!("/v1/transactions/{id}/rollback"), json!({}), None).await;
    let (status, _, answer) = service.post(&format!("/v1/transactions/{id}/commit"), json!({}), Some("c2")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(answer["error"]["code"], "no_such_transaction");
    assert_eq!(service.n().await, 1);
}

#[tokio::test]
async fn a_commit_that_lost_keeps_no_answer() {
    let service = Service::start().await;
    let (_, _, begun) = service.post("/v1/transactions", json!({}), None).await;
    let id = begun["transaction"].as_u64().unwrap();
    service.post("/v1/query", json!({ "query": ADD_ONE, "transaction": id }), None).await;
    service.query(ADD_ONE, None).await;
    let commit = format!("/v1/transactions/{id}/commit");
    let (status, _, answer) = service.post(&commit, json!({}), Some("lost")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    let (status, _, _) = service.post(&commit, json!({}), Some("lost")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(service.n().await, 1);
}

#[tokio::test]
async fn where_a_key_means_nothing_it_is_refused() {
    let service = Service::start().await;
    let (_, _, begun) = service.post("/v1/transactions", json!({}), None).await;
    let id = begun["transaction"].as_u64().unwrap();
    let (status, _, answer) = service.post("/v1/query", json!({ "query": ADD_ONE, "transaction": id }), Some("k")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    let (status, _, _) = service.post("/v1/script", json!({ "source": "counters.select { n }" }), Some("k")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _, _) = service.query(ADD_ONE, Some("two words")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let long = "k".repeat(129);
    assert_eq!(service.query(ADD_ONE, Some(&long)).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(service.n().await, 0);
}

#[tokio::test]
async fn the_answer_is_kept_across_a_restart() {
    let service = Service::start().await;
    let (_, _, first) = service.query(ADD_ONE, Some("k")).await;
    let Service { directory, app, janitor } = service;
    drop((app, janitor));
    let service = Service::open(directory, Options::default(), false).await;
    let (status, replayed, second) = service.query(ADD_ONE, Some("k")).await;
    assert_eq!((status, replayed), (StatusCode::OK, true), "{second}");
    assert_eq!(first, second);
    assert_eq!(service.n().await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_same_key_sent_many_times_at_once_is_one_write() {
    let service = Arc::new(Service::start().await);
    let mut sent = Vec::new();
    for _ in 0..12 {
        let service = service.clone();
        sent.push(tokio::spawn(async move { service.query(ADD_ONE, Some("same")).await }));
    }
    let mut made = 0;
    for answer in sent {
        let (status, replayed, _) = answer.await.unwrap();
        assert_eq!(status, StatusCode::OK);
        made += usize::from(!replayed);
    }
    assert_eq!(made, 1);
    assert_eq!(service.n().await, 1);
}

#[tokio::test]
async fn old_answers_are_forgotten_and_are_not_in_the_catalogue() {
    let options = Options { request_memory: Duration::from_secs(0), ..Options::default() };
    let service = Service::open(TempDir::new().unwrap(), options, true).await;
    service.query(ADD_ONE, Some("k")).await;
    let request = Request::builder().uri("/v1/catalogue").body(Body::empty()).unwrap();
    let response = service.app.clone().oneshot(request).await.unwrap();
    let text = String::from_utf8(response.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    assert!(!text.contains("_owl_requests"), "{text}");

    assert_eq!(service.janitor.forget_old_requests(), 1);
    assert_eq!(service.janitor.forget_old_requests(), 0);
    // Forgotten, the key is new again.
    let (_, replayed, _) = service.query(ADD_ONE, Some("k")).await;
    assert!(!replayed);
    assert_eq!(service.n().await, 2);
    let _ = &service.directory;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_keyed_statement_sent_alone_is_never_a_conflict() {
    let service = Arc::new(Service::start().await);
    let mut sent = Vec::new();
    for writer in 0..24 {
        let service = service.clone();
        sent.push(tokio::spawn(async move {
            for write in 0..5 {
                let key = format!("w{writer}-{write}");
                let (status, _, answer) = service.query(ADD_ONE, Some(&key)).await;
                assert_eq!(status, StatusCode::OK, "{answer}");
            }
        }));
    }
    for writer in sent {
        writer.await.unwrap();
    }
    assert_eq!(service.n().await, 120);
}

#[tokio::test]
async fn an_answer_outside_a_transaction_carries_the_commit_number() {
    let service = Service::start().await;
    let (_, _, read) = service.query(r#"counters.where { .id == "a" }.select { n }"#, None).await;
    let before = read["lsn"].as_u64().unwrap();

    let (_, _, written) = service.query(ADD_ONE, Some("k")).await;
    let after = written["lsn"].as_u64().unwrap();
    assert!(after > before, "{before} then {after}");
    let body = json!({ "collection": "notes", "documents": [{ "id": "n1", "text": "one" }] });
    let (_, _, inserted) = service.post("/v1/insert", body, None).await;
    assert!(inserted["lsn"].as_u64().unwrap() > after);

    // In a transaction nothing is committed, so only the commit says.
    let (_, _, begun) = service.post("/v1/transactions", json!({}), None).await;
    let id = begun["transaction"].as_u64().unwrap();
    let (_, _, inside) = service.post("/v1/query", json!({ "query": ADD_ONE, "transaction": id }), None).await;
    assert!(inside.get("lsn").is_none(), "{inside}");
    let (_, _, committed) = service.post(&format!("/v1/transactions/{id}/commit"), json!({}), None).await;
    let last = committed["lsn"].as_u64().unwrap();
    assert!(last > inserted["lsn"].as_u64().unwrap());

    // The number a write gave is one this server has reached, and the
    // next is one it has not.
    let ask = |min: u64| json!({ "query": "counters.select { n }", "min_lsn": min });
    assert_eq!(service.post("/v1/query", ask(last), None).await.0, StatusCode::OK);
    let (status, _, refused) = service.post("/v1/query", ask(last + 1), None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(refused["error"]["code"], "stale_replica");
}

#[tokio::test]
async fn many_old_answers_are_forgotten_and_the_new_ones_kept() {
    use owl_db::{Document, DocumentStore, Fields, Value as Owl};
    let service = Service::start().await;
    let store = service.janitor.store().get();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
    let record = |key: String, at: i64| {
        let mut fields = Fields::default();
        fields.insert("asked".to_string(), Owl::String("0".repeat(64).into()));
        fields.insert("answer".to_string(), Owl::String(r#"{"rows":[]}"#.to_string().into()));
        fields.insert("at".to_string(), Owl::Integer(at));
        let mut record = Document::new("_owl_requests".to_string(), fields);
        record.id = key;
        record
    };
    // Kept two days ago, and kept a minute ago.
    let old: Vec<Document> = (0..30_000).map(|n| record(format!("old-{n}"), now - 2 * 24 * 60 * 60)).collect();
    let new: Vec<Document> = (0..100).map(|n| record(format!("new-{n}"), now - 60)).collect();
    for chunk in old.chunks(5_000) {
        store.put_documents(chunk).unwrap();
    }
    store.put_documents(&new).unwrap();

    let began = std::time::Instant::now();
    assert_eq!(service.janitor.forget_old_requests(), 30_000);
    println!("forgot 30,000 old answers in {:?}", began.elapsed());
    assert_eq!(store.scan_documents("_owl_requests").unwrap().len(), 100);
    assert_eq!(service.janitor.forget_old_requests(), 0);
}

#[tokio::test]
async fn a_keyed_write_refused_at_its_commit_says_why_as_data() {
    let service = Service::start().await;
    let source = "schema people { id: String, email: String unique }\n people.insert [ { id: \"a\", email: \"a@x.org\" } ]";
    assert_eq!(service.post("/v1/script", json!({ "source": source }), None).await.0, StatusCode::OK);
    let again = r#"people.insert { id: "b", email: "a@x.org" }"#;
    for key in [None, Some("k")] {
        let (status, _, answer) = service.query(again, key).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
        assert_eq!(answer["error"]["problem"]["code"], "not_unique", "with key {key:?}: {answer}");
    }
    // The same refusal of an insert sent to /v1/insert.
    let body = json!({ "collection": "people", "documents": [{ "id": "b", "email": "a@x.org" }] });
    for key in [None, Some("i")] {
        let (status, _, answer) = service.post("/v1/insert", body.clone(), key).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
        assert_eq!(answer["error"]["problem"]["code"], "not_unique", "insert with key {key:?}: {answer}");
    }
    // And in a transaction of the client's own, at its commit.
    let (_, _, begun) = service.post("/v1/transactions", json!({}), None).await;
    let id = begun["transaction"].as_u64().unwrap();
    service.post("/v1/query", json!({ "query": again, "transaction": id }), None).await;
    let (status, _, answer) = service.post(&format!("/v1/transactions/{id}/commit"), json!({}), Some("c")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert_eq!(answer["error"]["problem"]["code"], "not_unique", "{answer}");
}
