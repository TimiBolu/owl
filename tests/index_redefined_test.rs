//! An index dropped and defined again under the same name, on another
//! field, means something else than the pages a checkpoint holds for it. A
//! compaction must not carry those pages into the new checkpoint.

use owl_db::document::Fields;
use owl_db::schema::{FieldType, Schema};
use owl_db::storage::{DocumentStore, ScalarIndexDefinition};
use owl_db::storage_engine::{AutoCheckpointPolicy, RustStore, WriteOperation};
use owl_db::{Document, Value};
use std::collections::HashMap;
use std::path::Path;

const ROWS: i64 = 20_000;

fn open(path: &Path) -> RustStore {
    let store = RustStore::new(path, 1 << 30).unwrap();
    store.configure_auto_checkpoint(AutoCheckpointPolicy::disabled()).unwrap();
    store
}

fn index_on(field: &str) -> WriteOperation {
    WriteOperation::PutScalarIndex(ScalarIndexDefinition {
        name: "the_index".to_string(),
        schema: "items".to_string(),
        fields: vec![field.to_string()],
        unique: false,
    })
}

/// `n` is 0..10 and `m` is 100..107, so no value of one is a value of the other.
fn assert_indexes_m(store: &RustStore, when: &str) {
    let found = |value: i64| {
        store.lookup_scalar_index("items", "the_index", &[Value::Integer(value)]).unwrap().len()
    };
    for value in 100..107 {
        let expected = (0..ROWS).filter(|row| 100 + row % 7 == value).count();
        assert_eq!(found(value), expected, "rows under m = {value} {when}");
    }
    for value in 0..10 {
        assert_eq!(found(value), 0, "rows still under the old field's {value} {when}");
    }
    store.verify_integrity().unwrap_or_else(|error| panic!("integrity {when}: {error}"));
}

/// `between` runs after the index is redefined and before the compaction.
fn redefine_then_compact(between: impl Fn(&RustStore)) {
    let directory = tempfile::TempDir::new().unwrap();
    let path = directory.path().join("redefined.owl");
    let store = open(&path);
    store
        .write_batch(vec![
            WriteOperation::PutSchema(Schema::new(
                "items".to_string(),
                HashMap::from([
                    ("n".to_string(), FieldType::Integer),
                    ("m".to_string(), FieldType::Integer),
                ]),
            )),
            index_on("n"),
        ])
        .unwrap();
    let rows = (0..ROWS)
        .map(|row| {
            WriteOperation::PutDocument(Document::with_id(
                format!("{row:06}"),
                "items".to_string(),
                Fields::from_iter([
                    ("n".to_string(), Value::Integer(row % 10)),
                    ("m".to_string(), Value::Integer(100 + row % 7)),
                ]),
            ))
        })
        .collect::<Vec<_>>();
    store.write_batch(rows).unwrap();
    store.compact().unwrap();

    assert!(store.delete_scalar_index("items", "the_index").unwrap());
    store.write_batch(vec![index_on("m")]).unwrap();
    assert_indexes_m(&store, "after redefining");
    between(&store);

    store.compact().unwrap();
    assert_indexes_m(&store, "after compaction");
    drop(store);
    assert_indexes_m(&open(&path), "after reopening");
}

#[test]
fn redefined_in_the_newest_log() {
    redefine_then_compact(|_| {});
}

#[test]
fn redefined_in_an_earlier_generation() {
    redefine_then_compact(|store| {
        store.checkpoint().unwrap();
    });
}

#[test]
fn redefined_and_reopened_before_the_compaction() {
    redefine_then_compact(|store| {
        store.checkpoint().unwrap();
        store.checkpoint().unwrap();
    });
}
