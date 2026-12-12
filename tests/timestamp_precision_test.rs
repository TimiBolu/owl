//! A timestamp is the same before it is stored and after it is read back.
//!
//! A stored record keeps microseconds. Some clocks are finer than that, and
//! so can a timestamp written as text be, so both are cut to microseconds
//! where they enter.

use owl_db::storage::RustStore;
use owl_db::{execute_oql_file, parse_oql, parse_oql_file, Document, QueryExecutor, Value};
use std::path::Path;
use std::sync::Arc;
use tempfile::TempDir;

fn open(directory: &Path) -> Arc<RustStore> {
    Arc::new(RustStore::new(directory.join("events.owl"), 64 << 20).unwrap())
}

fn run(store: &Arc<RustStore>, query: &str) -> Vec<Document> {
    QueryExecutor::new_with_real_clock(store.clone())
        .execute_query(&parse_oql(query).unwrap())
        .unwrap_or_else(|error| panic!("{error}\n{query}"))
}

/// The timestamps of the one event: created, updated, written and stamped.
fn times(rows: &[Document]) -> [Value; 4] {
    assert_eq!(rows.len(), 1, "{rows:?}");
    let row = &rows[0];
    [
        Value::DateTime(row.created_at),
        Value::DateTime(row.updated_at),
        row.fields.get("written").unwrap().clone(),
        row.fields.get("stamped").unwrap().clone(),
    ]
}

#[test]
fn a_write_returns_the_timestamps_that_are_read_back() {
    let directory = TempDir::new().unwrap();
    let store = open(directory.path());
    let file = parse_oql_file("schema events { id: String, written: DateTime, stamped: DateTime }")
        .unwrap();
    let report =
        execute_oql_file(&file, &QueryExecutor::new_with_real_clock(store.clone())).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);

    let inserted = times(&run(
        &store,
        r#"events.insert { id: "e1", written: "2026-01-05T10:00:00.123456789Z", stamped: now() }"#,
    ));
    for time in &inserted {
        let Value::DateTime(instant) = time else {
            panic!("not a timestamp: {time:?}");
        };
        assert_eq!(instant.timestamp_subsec_nanos() % 1_000, 0, "{instant}");
    }

    // Before any checkpoint, from the log, and from a checkpoint.
    let query = r#"events.where { .written == "2026-01-05T10:00:00.123456789Z" }"#;
    assert_eq!(times(&run(&store, query)), inserted);
    drop(store);
    let store = open(directory.path());
    assert_eq!(times(&run(&store, query)), inserted);
    store.checkpoint().unwrap();
    drop(store);
    let store = open(directory.path());
    assert_eq!(times(&run(&store, query)), inserted);
}
