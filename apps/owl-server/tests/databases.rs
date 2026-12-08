//! A server with more databases than one: each its own, opened when
//! first asked for and closed when left quiet.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use owl_db::storage::RustStore;
use owl_server::databases::{Databases, DatabasesOptions};
use owl_server::{router_with_databases, Options};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tower::ServiceExt;

struct Service {
    _directory: TempDir,
    app: Router,
    databases: Databases,
}

impl Service {
    fn start(options: Options, change: impl FnOnce(&mut DatabasesOptions)) -> Self {
        let directory = TempDir::new().unwrap();
        let store = Arc::new(RustStore::new(directory.path().join("main.owl"), 64 << 20).unwrap());
        let mut more = DatabasesOptions::in_directory(directory.path().join("more"));
        more.max_size_bytes = 64 << 20;
        change(&mut more);
        let (app, _, databases) = router_with_databases(store, options, more);
        Self { _directory: directory, app, databases }
    }

    async fn send(&self, method: &str, path: &str, token: Option<&str>, body: Option<Value>) -> (StatusCode, Value) {
        let mut request = Request::builder().method(method).uri(path).header("content-type", "application/json");
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let body = body.map_or_else(Body::empty, |body| Body::from(body.to_string()));
        let response = self.app.clone().oneshot(request.body(body).unwrap()).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    async fn post(&self, path: &str, body: Value) -> (StatusCode, Value) {
        self.send("POST", path, None, Some(body)).await
    }

    /// Make a database, with the collection these tests write.
    async fn make(&self, name: &str) {
        self.make_as(name, None).await;
    }

    async fn make_as(&self, name: &str, token: Option<&str>) {
        let (status, body) = self.send("PUT", &format!("/v1/db/{name}"), token, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let schema = json!({ "source": "schema notes { id: String, n: Integer }" });
        let (status, body) = self.send("POST", &format!("/v1/db/{name}/script"), token, Some(schema)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    async fn insert(&self, database: &str, ids: std::ops::Range<u32>) {
        let documents: Vec<Value> = ids.map(|n| json!({ "id": format!("n{n:04}"), "n": n })).collect();
        let (status, body) = self
            .post(&format!("{database}/insert"), json!({ "collection": "notes", "documents": documents }))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    async fn count(&self, database: &str) -> u64 {
        let (status, body) = self.post(&format!("{database}/query"), json!({ "query": "notes.count()" })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["rows"][0]["count"].as_u64().unwrap_or_else(|| panic!("no count in {body}"))
    }
}

#[tokio::test]
async fn each_database_has_its_own_rows_and_the_first_is_where_it_was() {
    let service = Service::start(Options::default(), |_| {});
    // One that was never made is not made by asking for it.
    let (status, body) = service.post("/v1/db/acme/query", json!({ "query": "notes.count()" })).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"]["code"], "no_such_database", "{body}");

    service.make("acme").await;
    service.make("globex").await;
    service.insert("/v1", 0..5).await;
    service.insert("/v1/db/acme", 0..30).await;
    service.insert("/v1/db/globex", 0..7).await;
    assert_eq!(service.count("/v1").await, 5);
    assert_eq!(service.count("/v1/db/acme").await, 30);
    assert_eq!(service.count("/v1/db/globex").await, 7);

    // Every request the first database takes, the others take: a
    // catalogue, a check, a script, a transaction.
    let (status, body) = service.send("GET", "/v1/db/acme/health", None, None).await;
    assert_eq!((status, body["status"].as_str()), (StatusCode::OK, Some("ok")), "{body}");
    let (status, body) = service.send("GET", "/v1/db/acme/catalogue", None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["text"].as_str().is_some_and(|text| text.contains("notes")), "{body}");
    let (status, body) = service.post("/v1/db/acme/check", json!({ "query": "notes.where { .n > 3 }" })).await;
    assert_eq!((status, body["ok"].as_bool()), (StatusCode::OK, Some(true)), "{body}");
    let (status, body) = service.post("/v1/db/globex/transactions", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let transaction = body["transaction"].as_u64().unwrap();
    let (status, body) = service
        .post(
            "/v1/db/globex/insert",
            json!({ "collection": "notes", "documents": [{ "id": "t", "n": 1 }], "transaction": transaction }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // A transaction is one database's: another has none of that number.
    let (status, _) = service.post(&format!("/v1/db/acme/transactions/{transaction}/commit"), json!({})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, body) = service.post(&format!("/v1/db/globex/transactions/{transaction}/commit"), json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(service.count("/v1/db/globex").await, 8);

    let (status, body) = service.send("GET", "/v1/db", None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["databases"], json!([{ "name": "acme", "open": true }, { "name": "globex", "open": true }]));

    // A name that could be a path elsewhere is not a name.
    for bad in ["..", "A", "a.b", "-a", "a%2Fb"] {
        let (status, body) = service.send("PUT", &format!("/v1/db/{bad}"), None, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {body}");
    }
}

#[tokio::test]
async fn a_database_left_quiet_is_closed_and_opened_again_with_what_it_had() {
    let service = Service::start(Options::default(), |more| more.idle = Duration::from_secs(60));
    service.make("acme").await;
    service.make("globex").await;
    service.insert("/v1/db/acme", 0..40).await;
    service.insert("/v1/db/globex", 0..3).await;
    assert_eq!(service.databases.open_now(), 2);

    // Not yet quiet for long enough: nothing is closed.
    assert_eq!(service.databases.tend(Instant::now() + Duration::from_secs(30)).await, 0);
    // A transaction left open keeps its database open, whatever the time.
    let (_, body) = service.post("/v1/db/globex/transactions", json!({})).await;
    let transaction = body["transaction"].as_u64().unwrap();
    assert_eq!(service.databases.tend(Instant::now() + Duration::from_secs(90)).await, 1);
    assert_eq!(service.databases.open_now(), 1);
    let (_, body) = service.send("GET", "/v1/db", None, None).await;
    assert_eq!(body["databases"], json!([{ "name": "acme", "open": false }, { "name": "globex", "open": true }]));
    let (status, _) = service.post(&format!("/v1/db/globex/transactions/{transaction}/rollback"), json!({})).await;
    assert_eq!(status, StatusCode::OK);

    // The next request opens it, and every row is there.
    assert_eq!(service.count("/v1/db/acme").await, 40);
    service.insert("/v1/db/acme", 40..45).await;
    assert_eq!(service.databases.opened_and_closed(), (3, 1));

    // Closed and opened many times over, nothing is lost.
    for round in 0..5u32 {
        assert!(service.databases.tend(Instant::now() + Duration::from_secs(600)).await >= 1);
        assert_eq!(service.databases.open_now(), 0);
        service.insert("/v1/db/acme", 45 + round..46 + round).await;
    }
    assert_eq!(service.count("/v1/db/acme").await, 50);
    assert_eq!(service.count("/v1/db/globex").await, 3);
}

#[tokio::test]
async fn only_so_many_are_open_at_once_and_the_quietest_makes_room() {
    let service = Service::start(Options::default(), |more| more.most_open = 2);
    for name in ["a", "b", "c"] {
        service.make(name).await;
        service.insert(&format!("/v1/db/{name}"), 0..4).await;
        assert!(service.databases.open_now() <= 2);
    }
    // Making c closed a, the one left quiet longest. Asking for a closes b.
    let (_, body) = service.send("GET", "/v1/db", None, None).await;
    assert_eq!(body["databases"][0], json!({ "name": "a", "open": false }), "{body}");
    assert_eq!(service.count("/v1/db/a").await, 4);
    let (_, body) = service.send("GET", "/v1/db", None, None).await;
    assert_eq!(body["databases"][1], json!({ "name": "b", "open": false }), "{body}");
    for name in ["a", "b", "c", "a", "c", "b"] {
        assert_eq!(service.count(&format!("/v1/db/{name}")).await, 4);
        assert_eq!(service.databases.open_now(), 2);
    }

    // With both of the two in use, a third is refused and not waited for.
    let mut held = Vec::new();
    for name in ["b", "c"] {
        let (_, body) = service.post(&format!("/v1/db/{name}/transactions"), json!({})).await;
        held.push((name, body["transaction"].as_u64().unwrap()));
    }
    let (status, body) = service.post("/v1/db/a/query", json!({ "query": "notes.count()" })).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"]["code"], "too_many_open", "{body}");
    for (name, transaction) in held {
        service.post(&format!("/v1/db/{name}/transactions/{transaction}/rollback"), json!({})).await;
    }
    assert_eq!(service.count("/v1/db/a").await, 4);
}

#[tokio::test]
async fn a_token_for_one_database_opens_that_one_only() {
    let options = Options { token: Some("all".to_string()), ..Options::default() };
    let service = Service::start(options, |more| {
        more.tokens.insert("acme".to_string(), "acme-only".to_string());
    });
    let ask = json!({ "query": "notes.count()" });
    let (status, _) = service.send("PUT", "/v1/db/acme", Some("acme-only"), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "making a database is the server's to allow");
    for name in ["acme", "globex"] {
        service.make_as(name, Some("all")).await;
    }
    let tried = |path: &'static str, token: Option<&'static str>| {
        let (service, ask) = (&service, ask.clone());
        async move { service.send("POST", path, token, Some(ask)).await.0 }
    };
    assert_eq!(tried("/v1/db/acme/query", Some("acme-only")).await, StatusCode::OK);
    assert_eq!(tried("/v1/db/acme/query", Some("all")).await, StatusCode::OK);
    assert_eq!(tried("/v1/db/acme/query", None).await, StatusCode::UNAUTHORIZED);
    assert_eq!(tried("/v1/db/acme/query", Some("wrong")).await, StatusCode::UNAUTHORIZED);
    // Not another database, not the server's own, not the list of them.
    assert_eq!(tried("/v1/db/globex/query", Some("acme-only")).await, StatusCode::UNAUTHORIZED);
    assert_eq!(tried("/v1/query", Some("acme-only")).await, StatusCode::UNAUTHORIZED);
    assert_eq!(service.send("GET", "/v1/db", Some("acme-only"), None).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(service.send("GET", "/v1/db", Some("all"), None).await.0, StatusCode::OK);
    // Whether a database is there is not told to one who may not use it.
    assert_eq!(tried("/v1/db/nothing/query", Some("acme-only")).await, StatusCode::UNAUTHORIZED);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_database_does_only_so_many_requests_at_a_time_and_writers_of_two_do_not_wait_on_each_other() {
    let service = Arc::new(Service::start(Options::default(), |more| more.most_requests = Some(2)));
    service.make("acme").await;
    service.make("globex").await;
    service.insert("/v1/db/acme", 0..2000).await;

    // Many at once at one database: some are done, the rest are told it
    // is busy, and none is lost or half done.
    let mut asked = Vec::new();
    for _ in 0..24 {
        let service = service.clone();
        asked.push(tokio::spawn(async move {
            let query = "notes.group_by { k: .n % 7 }.select { k, c: count() }.sort { .k }";
            service.post("/v1/db/acme/query", json!({ "query": query })).await
        }));
    }
    let (mut done, mut busy) = (0, 0);
    for one in asked {
        let (status, body) = one.await.unwrap();
        match status {
            StatusCode::OK => done += 1,
            StatusCode::TOO_MANY_REQUESTS => {
                assert_eq!(body["error"]["code"], "busy", "{body}");
                busy += 1;
            }
            other => panic!("{other}: {body}"),
        }
    }
    assert!(done >= 2 && done + busy == 24, "{done} done, {busy} busy");
    // The cap is one database's. Another is not busy for it.
    assert_eq!(service.count("/v1/db/globex").await, 0);

    // Writers of two databases at once: every write of each is there.
    let mut writers = Vec::new();
    for (name, from) in [("acme", 5000u32), ("globex", 0)] {
        let service = service.clone();
        writers.push(tokio::spawn(async move {
            for n in 0..40 {
                service.insert(&format!("/v1/db/{name}"), from + n..from + n + 1).await;
            }
        }));
    }
    for writer in writers {
        writer.await.unwrap();
    }
    assert_eq!(service.count("/v1/db/acme").await, 2040);
    assert_eq!(service.count("/v1/db/globex").await, 40);
}

#[tokio::test]
async fn a_database_is_removed_with_its_files_unless_it_is_in_use() {
    let service = Service::start(Options::default(), |_| {});
    let (status, body) = service.send("DELETE", "/v1/db/acme", None, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"]["code"], "no_such_database", "{body}");

    service.make("acme").await;
    service.make("acme-2").await;
    service.insert("/v1/db/acme", 0..30).await;
    service.insert("/v1/db/acme-2", 0..4).await;

    // A transaction left open is someone's to come back to.
    let (_, body) = service.post("/v1/db/acme/transactions", json!({})).await;
    let transaction = body["transaction"].as_u64().unwrap();
    let (status, body) = service.send("DELETE", "/v1/db/acme", None, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "in_use", "{body}");
    assert_eq!(service.count("/v1/db/acme").await, 30);
    let (status, _) = service.post(&format!("/v1/db/acme/transactions/{transaction}/rollback"), json!({})).await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = service.send("DELETE", "/v1/db/acme", None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({ "name": "acme", "deleted": true }));
    let (status, body) = service.post("/v1/db/acme/query", json!({ "query": "notes.count()" })).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let left: Vec<String> = std::fs::read_dir(service._directory.path().join("more"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("acme.owl"))
        .collect();
    assert!(left.is_empty(), "{left:?}");

    // The one whose name begins the same is as it was, and the name is
    // free for a new database with nothing in it.
    assert_eq!(service.count("/v1/db/acme-2").await, 4);
    service.make("acme").await;
    assert_eq!(service.count("/v1/db/acme").await, 0);
}

#[tokio::test]
async fn together_they_hold_only_so_much_and_the_quietest_is_closed_for_it() {
    let most = 48 << 10;
    let service = Service::start(Options::default(), |more| more.shared_decoded_bytes = Some(most));
    let names = ["acme", "globex", "initech"];
    for name in names {
        service.make(name).await;
        service.insert(&format!("/v1/db/{name}"), 0..2000).await;
    }
    // Reading the rows is what holds them decoded. No one database
    // holds more than all may, and the three hold more between them.
    tokio::time::sleep(Duration::from_millis(150)).await;
    for name in names {
        let (status, body) = service.post(&format!("/v1/db/{name}/query"), json!({ "query": "notes" })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["rows"].as_array().map(Vec::len), Some(2000));
    }

    // A request that looks finds it so, and the one left quiet longest
    // is closed. It is opened again with what it had.
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(service.count("/v1/db/initech").await, 2000);
    assert!(service.databases.decoded_bytes() <= most, "{}", service.databases.decoded_bytes());
    assert!(service.databases.opened_and_closed().1 >= 1);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(service.count("/v1/db/acme").await, 2000);
}

/// A server whose other databases are in the object store at `bucket`.
fn in_objects(bucket: &std::path::Path, role: owl_server::Role) -> impl FnOnce(&mut DatabasesOptions) {
    let bucket = bucket.to_path_buf();
    move |more| {
        more.objects = Some(owl_server::databases::InObjects {
            options: owl_server::ObjectOptions {
                objects: owl_server::Objects::Directory(bucket),
                role,
                cache_bytes: 8 << 20,
            },
            replicate_wal: true,
            taken: Some("main.owl".to_string()),
        });
    }
}

#[tokio::test]
async fn in_an_object_store_another_machine_takes_them_over_with_every_row() {
    use owl_server::Role;
    let bucket = TempDir::new().unwrap();
    let first = Service::start(Options::default(), in_objects(bucket.path(), Role::Writer));
    first.make("acme").await;
    first.insert("/v1/db/acme", 0..20).await;
    // Closed and opened again on the machine that wrote it: claimed again.
    first.databases.close_all().await;
    first.insert("/v1/db/acme", 20..25).await;

    // The server's own database has that name in the object store.
    let (status, body) = first.send("PUT", "/v1/db/main", None, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "name_taken", "{body}");

    // A second writer that was not told to take over is refused.
    let second = Service::start(Options::default(), in_objects(bucket.path(), Role::Writer));
    let (status, body) = second.post("/v1/db/acme/query", json!({ "query": "notes.count()" })).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");

    // One that takes over finds the database though it has no file of
    // it, and has what was acknowledged, checkpointed or only shipped.
    let next = Service::start(Options::default(), in_objects(bucket.path(), Role::TakeOver));
    let (status, body) = next.send("GET", "/v1/db", None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["databases"], json!([{ "name": "acme", "open": false }]));
    assert_eq!(next.count("/v1/db/acme").await, 25);
    next.insert("/v1/db/acme", 25..30).await;

    // The machine it was taken from can no longer commit to it.
    let documents = json!({ "collection": "notes", "documents": [{ "id": "late", "n": 1 }] });
    let (status, body) = first.post("/v1/db/acme/insert", documents).await;
    assert_ne!(status, StatusCode::OK, "{body}");
    assert_eq!(next.count("/v1/db/acme").await, 30);

    // Removed, it is gone from the object store too.
    let (status, body) = next.send("DELETE", "/v1/db/acme", None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let left: Vec<String> = std::fs::read_dir(bucket.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("acme.owl"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
    let (_, body) = next.send("GET", "/v1/db", None, None).await;
    assert_eq!(body["databases"], json!([]));
}

#[tokio::test]
async fn a_reader_serves_them_from_what_was_published_and_keeps_up_with_the_writer() {
    use owl_server::Role;
    let bucket = TempDir::new().unwrap();
    let writer = Service::start(Options::default(), in_objects(bucket.path(), Role::Writer));
    writer.make("acme").await;
    writer.insert("/v1/db/acme", 0..20).await;

    // A reader has no file of the database. It finds it in the object
    // store, with what was published and what was shipped since.
    let reader = Service::start(Options::default(), |more| {
        in_objects(bucket.path(), Role::Reader)(more);
        more.refresh = Some(Duration::from_millis(10));
    });
    let (_, body) = reader.send("GET", "/v1/db", None, None).await;
    assert_eq!(body["databases"], json!([{ "name": "acme", "open": false }]));
    assert_eq!(reader.count("/v1/db/acme").await, 20);
    let (status, body) = reader.send("GET", "/v1/db/acme/health", None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // It writes nothing: not a row, not a database, not the end of one.
    let documents = json!({ "collection": "notes", "documents": [{ "id": "mine", "n": 1 }] });
    let (status, body) = reader.post("/v1/db/acme/insert", documents).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"]["code"], "read_only", "{body}");
    for (method, path) in [("PUT", "/v1/db/other"), ("DELETE", "/v1/db/acme")] {
        let (status, body) = reader.send(method, path, None, None).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{method}: {body}");
        assert_eq!(body["error"]["code"], "not_the_writer", "{method}: {body}");
    }
    let (status, body) = reader.post("/v1/db/none/query", json!({ "query": "notes.count()" })).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // What the writer commits next is here after the reader has looked,
    // shipped only and then checkpointed.
    writer.insert("/v1/db/acme", 20..30).await;
    reader.databases.tend(Instant::now() + Duration::from_secs(1)).await;
    assert_eq!(reader.count("/v1/db/acme").await, 30);
    writer.insert("/v1/db/acme", 30..35).await;
    writer.databases.close_all().await;
    reader.databases.tend(Instant::now() + Duration::from_secs(2)).await;
    assert_eq!(reader.count("/v1/db/acme").await, 35);

    // A database made after the reader started is found as well, before
    // anything is written to it.
    let (status, body) = writer.send("PUT", "/v1/db/later", None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = reader.send("GET", "/v1/db/later/catalogue", None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Once this server has taken over, the database it was reading is
    // its own to write, with every row.
    reader.databases.take_over();
    assert_eq!(reader.count("/v1/db/acme").await, 35);
    reader.insert("/v1/db/acme", 35..40).await;
    assert_eq!(reader.count("/v1/db/acme").await, 40);
}

#[tokio::test]
async fn a_reader_lets_go_of_a_database_its_writer_removed() {
    use owl_server::Role;
    let bucket = TempDir::new().unwrap();
    let writer = Service::start(Options::default(), in_objects(bucket.path(), Role::Writer));
    writer.make("acme").await;
    let reader = Service::start(Options::default(), |more| {
        in_objects(bucket.path(), Role::Reader)(more);
        more.refresh = Some(Duration::from_millis(10));
    });
    assert_eq!(reader.count("/v1/db/acme").await, 0);
    assert_eq!(reader.databases.open_now(), 1);

    let (status, body) = writer.send("DELETE", "/v1/db/acme", None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    reader.databases.tend(Instant::now() + Duration::from_secs(1)).await;
    assert_eq!(reader.databases.open_now(), 0);
    let (status, body) = reader.post("/v1/db/acme/query", json!({ "query": "notes.count()" })).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"]["code"], "no_such_database", "{body}");
}
