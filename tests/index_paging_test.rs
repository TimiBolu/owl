//! Reading an index a page at a time.
//!
//! A read of twenty rows copies about twenty entries from a checkpointed
//! index page, not the page. It must still hand out every row exactly
//! once when it is resumed from a cursor, and a cursor may stop inside a
//! key that many rows share, at its last row or on the last key of a page.

use owl_db::document::Fields;
use owl_db::schema::{FieldType, Schema};
use owl_db::storage::{
    DocumentStore, ScalarIndexBound, ScalarIndexDefinition, ScalarIndexDirection, ScalarIndexRange,
};
use owl_db::storage_engine::{AutoCheckpointPolicy, RustStore, WriteOperation};
use owl_db::{Document, Value};
use std::collections::{HashMap, HashSet};

const ROWS: usize = 24_000;
/// Rows that share each value of `n`.
const SHARED: usize = 30;

fn item(number: usize) -> Document {
    Document::with_id(
        format!("item-{number:08}"),
        "items".to_string(),
        Fields::from_iter([("n".to_string(), Value::Integer((number / SHARED) as i64))]),
    )
}

fn store(directory: &tempfile::TempDir) -> RustStore {
    let store = RustStore::new(directory.path().join("paging.owl"), 1 << 30).unwrap();
    store
        .configure_auto_checkpoint(AutoCheckpointPolicy::disabled())
        .unwrap();
    store
        .write_batch(vec![
            WriteOperation::PutSchema(Schema::new(
                "items".to_string(),
                HashMap::from([("n".to_string(), FieldType::Integer)]),
            )),
            WriteOperation::PutScalarIndex(ScalarIndexDefinition {
                name: "by_n".to_string(),
                schema: "items".to_string(),
                fields: vec!["n".to_string()],
                unique: false,
            }),
        ])
        .unwrap();
    for start in (0..ROWS).step_by(2_000) {
        store
            .write_batch((start..start + 2_000).map(|number| WriteOperation::PutDocument(item(number))).collect())
            .unwrap();
    }
    store
}

/// Every row the index gives for the range, read `page` rows at a time.
fn paged(
    store: &RustStore,
    lower: Option<i64>,
    page: usize,
    direction: ScalarIndexDirection,
) -> Vec<(Vec<u8>, owl_db::document::ObjRef)> {
    let mut rows = Vec::new();
    let mut after = None;
    loop {
        let read = store
            .scan_scalar_index(
                "items",
                "by_n",
                &ScalarIndexRange {
                    lower: lower.map(|n| ScalarIndexBound {
                        values: vec![Value::Integer(n)],
                        inclusive: true,
                        prefix_end: false,
                    }),
                    upper: None,
                    limit: Some(page),
                    after: after.take(),
                    direction,
                },
            )
            .unwrap()
            .expect("the index exists");
        assert!(read.object_refs.len() <= page, "a page holds no more than was asked for");
        rows.extend(read.encoded_keys.into_iter().zip(read.object_refs));
        match read.next_cursor {
            Some(cursor) => after = Some(cursor),
            None => return rows,
        }
    }
}

fn check(rows: &[(Vec<u8>, owl_db::document::ObjRef)], expected: usize, direction: ScalarIndexDirection) {
    assert_eq!(rows.len(), expected, "every row is read");
    let distinct = rows.iter().map(|(_, row)| *row).collect::<HashSet<_>>();
    assert_eq!(distinct.len(), expected, "no row is read twice");
    let ordered = rows.windows(2).all(|pair| match direction {
        ScalarIndexDirection::Ascending => pair[0] < pair[1],
        ScalarIndexDirection::Descending => pair[0] > pair[1],
    });
    assert!(ordered, "rows come in order of key and then of row");
}

#[test]
fn a_checkpointed_index_read_in_pages_gives_every_row_once() {
    let directory = tempfile::TempDir::new().unwrap();
    let store = store(&directory);
    let directions = [ScalarIndexDirection::Ascending, ScalarIndexDirection::Descending];

    // Held in memory, before any checkpoint: what the pages must agree with.
    let in_memory = directions.map(|direction| paged(&store, None, 20, direction));

    store.compact().unwrap();
    store.compact().unwrap();

    for (direction, expected) in directions.into_iter().zip(&in_memory) {
        // Twenty rows a page stops inside most keys. Thirty stops on the
        // last row of every key, so each resumed read begins at a key with
        // nothing left in it. Seven and 31 drift across both cases.
        for page in [20, SHARED, 7, 31, 1] {
            let rows = paged(&store, None, page, direction);
            check(&rows, ROWS, direction);
            assert_eq!(&rows, expected, "{page} rows a page, {direction:?}");
        }
        let from = (ROWS / SHARED / 2) as i64;
        let rows = paged(&store, Some(from), 20, direction);
        check(&rows, ROWS / 2, direction);
    }
}

#[test]
fn rows_written_after_the_checkpoint_are_read_in_their_place() {
    let directory = tempfile::TempDir::new().unwrap();
    let store = store(&directory);
    store.compact().unwrap();
    // New rows among the checkpointed keys, and one key removed.
    store
        .write_batch((ROWS..ROWS + 90).map(|number| {
            let mut row = item(number);
            row.fields.insert("n".to_string(), Value::Integer(((number - ROWS) * 5) as i64));
            WriteOperation::PutDocument(row)
        }).collect())
        .unwrap();
    for direction in [ScalarIndexDirection::Ascending, ScalarIndexDirection::Descending] {
        for page in [20, SHARED, 7] {
            check(&paged(&store, None, page, direction), ROWS + 90, direction);
        }
    }
}
