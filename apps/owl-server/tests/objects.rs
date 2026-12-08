//! Servers that keep a database in an object store: one that writes it,
//! one that reads it, and one that takes it over.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use owl_db::storage::RustStore;
use owl_server::{checkpoint_if_written, open_in_objects, router, ObjectOptions, Objects, Options, Reader, Role};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;
use tempfile::TempDir;
use tower::ServiceExt;

/// A server over the database at `directory`, with its parts in `bucket`.
struct Service {
    store: Arc<RustStore>,
    app: Router,
}

impl Service {
    fn open(directory: &Path, bucket: &Path, role: Role) -> Result<Self, String> {
        let store = open_in_objects(
            &directory.join("shop.owl"),
            64 << 20,
            &ObjectOptions {
                objects: Objects::Directory(bucket.to_path_buf()),
                role,
                cache_bytes: 8 << 20,
            },
        )?;
        let (app, _) = router(store.clone(), Options::default());
        Ok(Self { store, app })
    }

    async fn post(&self, path: &str, body: Value) -> (StatusCode, Value) {
        let request = Request::builder()
            .method("POST")
            .uri(path)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!({ "text": String::from_utf8_lossy(&bytes).to_string() }));
        (status, body)
    }

    async fn insert(&self, ids: std::ops::Range<u32>) {
        let documents: Vec<Value> = ids.map(|n| json!({ "id": format!("n{n:04}"), "n": n })).collect();
        let (status, body) = self.post("/v1/insert", json!({ "collection": "notes", "documents": documents })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    async fn count(&self) -> u64 {
        let (status, body) = self.post("/v1/query", json!({ "query": "notes.count()" })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["rows"][0]["count"].as_u64().unwrap_or_else(|| panic!("no count in {body}"))
    }
}

#[tokio::test]
async fn a_reader_serves_what_the_writer_checkpointed_and_takes_no_writes() {
    let (bucket, here, there) = (TempDir::new().unwrap(), TempDir::new().unwrap(), TempDir::new().unwrap());
    let writer = Service::open(here.path(), bucket.path(), Role::Writer).unwrap();
    writer.insert(0..300).await;

    // The database was published when it was claimed, with nothing in
    // it: a reader started beside a new writer has that to open, and
    // none of what was written since.
    let beside = TempDir::new().unwrap();
    let early = Service::open(beside.path(), bucket.path(), Role::Reader).unwrap();
    assert_eq!(early.store.committed_lsn(), 0);

    // A checkpoint publishes, without being asked to.
    writer.store.checkpoint().unwrap();
    writer.insert(300..320).await;

    let reader = Service::open(there.path(), bucket.path(), Role::Reader).unwrap();
    assert_eq!(reader.count().await, 300, "a reader sees the last checkpoint");
    assert_eq!(writer.count().await, 320);

    // A reader's copy is to be read.
    let (status, body) = reader
        .post("/v1/insert", json!({ "collection": "notes", "documents": [{ "id": "mine", "n": 1 }] }))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"]["code"], "read_only", "{body}");
    let (status, body) = reader.post("/v1/query", json!({ "query": "notes.delete()" })).await;
    assert_ne!(status, StatusCode::OK, "{body}");
    assert_eq!(reader.count().await, 300);
    // A read marked read-only, and a model's tools, work on a copy too.
    let (status, body) = reader
        .post("/v1/query", json!({ "query": "notes.limit(2)", "read_only": true }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["rows"].as_array().unwrap().len(), 2);
    let (status, body) = reader
        .post(
            "/mcp",
            json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                    "params": { "name": "query", "arguments": { "query": "notes.limit(1)" } } }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["result"]["isError"], false, "{body}");

    // Opened again after the next checkpoint, it sees more.
    writer.store.checkpoint().unwrap();
    drop(reader);
    let reader = Service::open(there.path(), bucket.path(), Role::Reader).unwrap();
    assert_eq!(reader.count().await, 320);
}

#[tokio::test]
async fn a_second_server_cannot_write_the_database_unless_it_takes_it_over() {
    let (bucket, here, there) = (TempDir::new().unwrap(), TempDir::new().unwrap(), TempDir::new().unwrap());
    let first = Service::open(here.path(), bucket.path(), Role::Writer).unwrap();
    first.insert(0..100).await;
    first.store.checkpoint().unwrap();
    first.insert(100..110).await;

    let refused = Service::open(there.path(), bucket.path(), Role::Writer).err().unwrap();
    assert!(refused.contains("claimed by another writer"), "{refused}");

    // Taking over starts from the publication: the ten rows the first
    // server had not checkpointed do not cross.
    let second = Service::open(there.path(), bucket.path(), Role::TakeOver).unwrap();
    assert_eq!(second.count().await, 100);
    second.insert(200..250).await;
    second.store.checkpoint().unwrap();

    // The first server still answers from its own disk, and its next
    // publication is refused. The second's database is what readers get.
    first.insert(110..120).await;
    first.store.checkpoint().unwrap();
    let status = first.store.maintenance_status().unwrap();
    assert!(status.last_error.is_some_and(|error| error.contains("taken over")));

    let reading = TempDir::new().unwrap();
    let reader = Service::open(reading.path(), bucket.path(), Role::Reader).unwrap();
    assert_eq!(reader.count().await, 150);

    // And the first server cannot come back as the writer.
    drop(first);
    let refused = Service::open(here.path(), bucket.path(), Role::Writer).err().unwrap();
    assert!(refused.contains("claimed by another writer"), "{refused}");
}

#[tokio::test]
async fn a_reader_that_is_refreshed_serves_the_newer_publication_without_restarting() {
    let (bucket, here, there) = (TempDir::new().unwrap(), TempDir::new().unwrap(), TempDir::new().unwrap());
    let writer = Service::open(here.path(), bucket.path(), Role::Writer).unwrap();
    writer.insert(0..100).await;

    // A checkpoint is made when something has been written, and only then.
    assert!(checkpoint_if_written(&writer.store).unwrap());
    assert!(!checkpoint_if_written(&writer.store).unwrap());

    let options = ObjectOptions {
        objects: Objects::Directory(bucket.path().to_path_buf()),
        role: Role::Reader,
        cache_bytes: 8 << 20,
    };
    let data = there.path().join("shop.owl");
    let (mut reader, store) = Reader::open(&data, 64 << 20, &options).unwrap();
    let (app, janitor) = router(store.clone(), Options::default());
    let slot = janitor.store();
    let serving = Service { store, app };
    assert_eq!(serving.count().await, 100);
    let first = reader.published();

    // Nothing newer: nothing to do.
    assert!(reader.refresh().unwrap().is_none());

    // The writer writes and checkpoints. The same server, asked again,
    // answers with the new rows.
    for round in 1..=3u32 {
        writer.insert(round * 100..round * 100 + 100).await;
        assert_eq!(serving.count().await, u64::from(round) * 100, "not before it is refreshed");
        assert!(checkpoint_if_written(&writer.store).unwrap());
        let newer = reader.refresh().unwrap().expect("a newer publication was made");
        slot.replace(newer);
        assert_eq!(serving.count().await, u64::from(round) * 100 + 100);
        assert!(reader.refresh().unwrap().is_none());
    }
    assert!(reader.published() > first);

    // It is still a reader.
    let (status, body) = serving
        .post("/v1/insert", json!({ "collection": "notes", "documents": [{ "id": "mine", "n": 1 }] }))
        .await;
    assert_ne!(status, StatusCode::OK, "{body}");

    // Copies it no longer needs are removed: the last two are kept.
    let copies = there.path().join("shop.owl.copies");
    let mut kept: Vec<String> = std::fs::read_dir(&copies)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    kept.sort();
    assert_eq!(kept, ["2", "3", "cache"]);
}

#[tokio::test]
async fn replicated_wal_keeps_live_reader_fresh_between_checkpoints_and_survives_take_over() {
    let (bucket, here, there, standby) = (
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    );
    let writer_options = ObjectOptions {
        objects: Objects::Directory(bucket.path().to_path_buf()),
        role: Role::Writer,
        cache_bytes: 8 << 20,
    };
    let writer_store = owl_server::open_in_objects_with_wal_replication(
        &here.path().join("shop.owl"),
        64 << 20,
        &writer_options,
        true,
    )
    .unwrap();
    let (writer_app, _writer_janitor) = router(writer_store.clone(), Options::default());
    let writer = Service {
        store: writer_store.clone(),
        app: writer_app,
    };
    writer.insert(0..50).await;
    assert!(checkpoint_if_written(&writer.store).unwrap());

    let reader_options = ObjectOptions {
        objects: Objects::Directory(bucket.path().to_path_buf()),
        role: Role::Reader,
        cache_bytes: 8 << 20,
    };
    let (mut reader, reader_store) =
        Reader::open(&there.path().join("shop.owl"), 64 << 20, &reader_options).unwrap();
    let (reader_app, reader_janitor) = router(reader_store.clone(), Options::default());
    let reader_slot = reader_janitor.store();
    let serving = Service {
        store: reader_store,
        app: reader_app,
    };
    assert_eq!(serving.count().await, 50);

    // Writer commits more rows without checkpointing or publishing.
    writer.insert(50..90).await;
    assert_eq!(serving.count().await, 50);

    // Asking the stale replica for a read-your-writes min_lsn is rejected
    // with 503 stale_replica until it catches up.
    let writer_lsn = writer.store.committed_lsn();
    let (status, body) = serving
        .post("/v1/query", json!({ "query": "notes.count()", "min_lsn": writer_lsn }))
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"]["code"], "stale_replica", "{body}");

    // Live refresh catches up in place without opening a new publication.
    assert!(reader.refresh_live(&reader_slot.get()).unwrap().is_none());
    let (status, body) = serving
        .post("/v1/query", json!({ "query": "notes.count()", "min_lsn": writer_lsn }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(serving.count().await, 90);

    // Take over on a standby node without a checkpoint: all 90 rows survive.
    drop(writer);
    drop(writer_store);
    let takeover_options = ObjectOptions {
        objects: Objects::Directory(bucket.path().to_path_buf()),
        role: Role::TakeOver,
        cache_bytes: 8 << 20,
    };
    let standby_store = owl_server::open_in_objects_with_wal_replication(
        &standby.path().join("shop.owl"),
        64 << 20,
        &takeover_options,
        true,
    )
    .unwrap();
    let (standby_app, _standby_janitor) = router(standby_store.clone(), Options::default());
    let standby_service = Service {
        store: standby_store,
        app: standby_app,
    };
    assert_eq!(standby_service.count().await, 90);
}

#[tokio::test]
async fn a_reader_started_again_still_has_the_parts_it_fetched() {
    let (bucket, here, there) = (TempDir::new().unwrap(), TempDir::new().unwrap(), TempDir::new().unwrap());
    let writer_options = ObjectOptions {
        objects: Objects::Directory(bucket.path().to_path_buf()),
        role: Role::Writer,
        cache_bytes: 8 << 20,
    };
    let writer_store =
        owl_server::open_in_objects(&here.path().join("shop.owl"), 64 << 20, &writer_options).unwrap();
    let (writer_app, _writer_janitor) = router(writer_store.clone(), Options::default());
    let writer = Service {
        store: writer_store,
        app: writer_app,
    };
    writer.insert(0..200).await;
    assert!(checkpoint_if_written(&writer.store).unwrap());

    let reader_options = ObjectOptions {
        objects: Objects::Directory(bucket.path().to_path_buf()),
        role: Role::Reader,
        cache_bytes: 8 << 20,
    };
    let data = there.path().join("shop.owl");
    let held = {
        let (reader, store) = Reader::open(&data, 64 << 20, &reader_options).unwrap();
        let (app, _janitor) = router(store.clone(), Options::default());
        assert_eq!(Service { store, app }.count().await, 200);
        reader.cached_bytes()
    };
    assert!(held > 0, "the rows came through the cache");

    // The reader stops and is started again on the same directory. The
    // copy it had made is gone; the parts it had fetched are not.
    let (reader, store) = Reader::open(&data, 64 << 20, &reader_options).unwrap();
    assert_eq!(reader.cached_bytes(), held, "what it had fetched is still there");
    let (app, _janitor) = router(store.clone(), Options::default());
    assert_eq!(Service { store, app }.count().await, 200);
    assert_eq!(reader.cached_bytes(), held, "and nothing more had to be fetched");
}

#[cfg(unix)]
#[tokio::test]
async fn a_read_is_not_answered_from_a_commit_that_could_not_be_shipped() {
    use std::os::unix::fs::PermissionsExt;
    let (bucket, here) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let store = owl_server::open_in_objects_with_wal_replication(
        &here.path().join("shop.owl"),
        64 << 20,
        &ObjectOptions {
            objects: Objects::Directory(bucket.path().to_path_buf()),
            role: Role::Writer,
            cache_bytes: 8 << 20,
        },
        true,
    )
    .unwrap();
    let (app, _janitor) = router(store.clone(), Options::default());
    let writer = Service { store, app };
    writer.insert(0..10).await;
    assert_eq!(writer.count().await, 10);

    // Nothing more can be put in the bucket, so the next write is refused.
    // Its rows are in memory all the same, where a read would find them.
    std::fs::set_permissions(bucket.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
    let documents: Vec<Value> = (10..20).map(|n| json!({ "id": format!("n{n:04}"), "n": n })).collect();
    let (status, body) = writer.post("/v1/insert", json!({ "collection": "notes", "documents": documents })).await;
    assert_ne!(status, StatusCode::OK, "a write that was not shipped was acknowledged: {body}");

    // A read is refused rather than answered with rows that were never
    // acknowledged and that a restart would not have.
    let (status, body) = writer.post("/v1/query", json!({ "query": "notes.count()" })).await;
    std::fs::set_permissions(bucket.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_ne!(status, StatusCode::OK, "{body}");
    assert!(body.to_string().contains("could not be made durable"), "{body}");
}

/// A server that writes the database with a lease, or one that took it
/// over, and its lease.
fn with_lease(
    directory: &Path,
    bucket: &Path,
    role: Role,
    address: &str,
    lease: std::time::Duration,
) -> (Service, owl_server::WriterLease, owl_server::LeaseGate) {
    let options = ObjectOptions { objects: Objects::Directory(bucket.to_path_buf()), role, cache_bytes: 8 << 20 };
    let data = directory.join("shop.owl");
    let (store, filesystem) = owl_server::open_writer(&data, 64 << 20, &options, true).unwrap();
    let gate = owl_server::LeaseGate::default();
    let held = owl_server::WriterLease::new(filesystem, address, lease, gate.clone());
    held.renew().unwrap();
    let (app, _) = router(
        store.clone(),
        Options {
            lease: gate.clone(),
            pointer: Some(owl_server::PointerSource::new(&data, &options).unwrap()),
            ..Options::default()
        },
    );
    (Service { store, app }, held, gate)
}

async fn get(service: &Service, path: &str) -> (StatusCode, Value) {
    let request = Request::builder().method("GET").uri(path).body(Body::empty()).unwrap();
    let response = service.app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[tokio::test]
async fn a_standby_takes_over_from_a_writer_that_has_gone_silent_and_the_writer_then_answers_nothing() {
    use std::time::{Duration, Instant};
    let (bucket, here, there) = (TempDir::new().unwrap(), TempDir::new().unwrap(), TempDir::new().unwrap());
    let lease = Duration::from_secs(30);
    let (writer, held, gate) = with_lease(here.path(), bucket.path(), Role::Writer, "http://one:7878", lease);
    writer.insert(0..100).await;
    writer.store.checkpoint().unwrap();
    // Acknowledged and not yet in a publication: only in the shipped log.
    writer.insert(100..120).await;

    // The standby serves what was published, as a reader does, and
    // watches the pointer. Any server says who the writer is.
    let reading = ObjectOptions {
        objects: Objects::Directory(bucket.path().to_path_buf()),
        role: Role::Reader,
        cache_bytes: 8 << 20,
    };
    let data = there.path().join("shop.owl");
    let (_reader, copy) = Reader::open(&data, 64 << 20, &reading).unwrap();
    let (app, _) = router(
        copy.clone(),
        Options { pointer: Some(owl_server::PointerSource::new(&data, &reading).unwrap()), ..Options::default() },
    );
    let standing = Service { store: copy, app };
    assert_eq!(standing.count().await, 100);
    let (status, said) = get(&standing, "/v1/writer").await;
    assert_eq!(status, StatusCode::OK, "{said}");
    assert_eq!((said["address"].as_str(), said["lease_ms"].as_u64()), (Some("http://one:7878"), Some(30_000)));

    // While the writer renews, it has not stopped, however long passes
    // on the standby's clock.
    let mut standby = owl_server::Standby::new(&data, &reading, Duration::from_secs(1)).unwrap();
    let began = Instant::now();
    assert!(!standby.writer_stopped(began).unwrap());
    for turn in 1..=4 {
        held.renew().unwrap();
        assert!(!standby.writer_stopped(began + Duration::from_secs(50 * turn)).unwrap());
    }
    // Silent for less than twice its lease: not yet. For more: stopped.
    let last = began + Duration::from_secs(200);
    assert!(!standby.writer_stopped(last + Duration::from_secs(59)).unwrap());
    assert!(standby.writer_stopped(last + Duration::from_secs(61)).unwrap());

    // It takes over where it stands, beside the copies it read from,
    // with every row the writer acknowledged.
    let (taken, new_lease, _) = with_lease(there.path(), bucket.path(), Role::TakeOver, "http://two:7878", lease);
    assert_eq!(taken.count().await, 120);
    taken.insert(120..130).await;
    let (_, said) = get(&standing, "/v1/writer").await;
    assert_eq!(said["address"], "http://two:7878", "{said}");
    assert_eq!(said["writer"].as_u64(), Some(2), "{said}");
    new_lease.renew().unwrap();

    // The old writer was only slow. Its next renewal tells it, and from
    // then it answers nothing: not a write, not a read.
    assert_eq!(writer.count().await, 120, "until it asks, it does not know");
    assert!(held.renew().is_err());
    assert!(gate.lost());
    let (status, body) = writer.post("/v1/query", json!({ "query": "notes.count()" })).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"]["code"], "lease_lapsed", "{body}");
    let (status, body) = writer
        .post("/v1/insert", json!({ "collection": "notes", "documents": [{ "id": "late", "n": 1 }] }))
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(taken.count().await, 130);
}

#[tokio::test]
async fn a_writer_whose_lease_has_run_out_answers_nothing_until_it_is_renewed() {
    use std::time::Duration;
    let (bucket, here) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (writer, held, gate) =
        with_lease(here.path(), bucket.path(), Role::Writer, "http://one:7878", Duration::from_millis(150));
    writer.insert(0..10).await;
    assert_eq!(writer.count().await, 10);

    std::thread::sleep(Duration::from_millis(200));
    let (status, body) = writer.post("/v1/query", json!({ "query": "notes.count()" })).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"]["code"], "lease_lapsed", "{body}");
    assert!(!gate.lost());

    // A longer lease this time, so the test is not a race.
    let longer = owl_server::WriterLease::new(
        owl_server::open_writer(
            &here.path().join("other.owl"),
            64 << 20,
            &ObjectOptions {
                objects: Objects::Directory(bucket.path().to_path_buf()),
                role: Role::Writer,
                cache_bytes: 8 << 20,
            },
            false,
        )
        .unwrap()
        .1,
        "",
        Duration::from_secs(30),
        owl_server::LeaseGate::default(),
    );
    longer.renew().unwrap();
    drop(longer);
    drop(held);
}
