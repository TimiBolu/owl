//! A transaction reads each document as it last wrote it, however many
//! writes it has pending.

use owl_db::storage::{DocumentStore, RustStore};
use owl_db::{execute_oql_file, parse_oql_file, QueryExecutor, Value};
use std::sync::Arc;
use tempfile::TempDir;

fn script(store: &Arc<RustStore>, source: &str) {
    let file = parse_oql_file(source).unwrap_or_else(|error| panic!("{error}\n{source}"));
    let report =
        execute_oql_file(&file, &QueryExecutor::new_with_real_clock(store.clone())).unwrap();
    assert!(report.errors.is_empty(), "{:?}\n{source}", report.errors);
}

fn size(store: &RustStore, id: &str) -> Option<Value> {
    let document = store.get_document("boxes", &id.into()).unwrap()?;
    document.fields.get("size").cloned()
}

#[test]
fn a_transaction_reads_its_last_write_of_each_document() {
    let directory = TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(directory.path().join("pending.owl"), 64 << 20).unwrap());
    script(
        &store,
        r#"
        schema boxes { id: String, size: Integer }
        boxes.insert [{ id: "kept", size: 1 }, { id: "gone", size: 2 }]
        "#,
    );
    store
        .in_transaction(1, || {
            script(&store, r#"boxes.insert { id: "new", size: 3 }"#);
            assert_eq!(size(&store, "new"), Some(Value::Integer(3)));
            assert_eq!(size(&store, "kept"), Some(Value::Integer(1)));
            script(&store, r#"boxes.where { .id == "new" }.update { size: 4 }"#);
            assert_eq!(size(&store, "new"), Some(Value::Integer(4)));
            assert!(store.delete_document("boxes", &"gone".into()).unwrap());
            assert!(!store.delete_document("boxes", &"gone".into()).unwrap());
            assert_eq!(size(&store, "gone"), None);
            script(&store, r#"boxes.insert { id: "gone", size: 5 }"#);
            assert_eq!(size(&store, "gone"), Some(Value::Integer(5)));
            assert!(store.delete_document("boxes", &"new".into()).unwrap());
            assert_eq!(size(&store, "new"), None);
            Ok(())
        })
        .unwrap();
    assert_eq!(size(&store, "kept"), Some(Value::Integer(1)));
    assert_eq!(size(&store, "gone"), Some(Value::Integer(5)));
    assert_eq!(size(&store, "new"), None);
}
