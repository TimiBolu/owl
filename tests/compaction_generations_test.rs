//! A full checkpoint applies the flush generations and the newest log to the
//! base through one overlay on disk. Whatever the generations did to a row,
//! an index or a schema, the result must be the database as it was.

use owl_db::document::Fields;
use owl_db::schema::{FieldType, Schema};
use owl_db::storage::{DocumentStore, ScalarIndexDefinition};
use owl_db::storage_engine::{AutoCheckpointPolicy, RustStore, WriteOperation};
use owl_db::{Document, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

/// Enough rows, each with a wide `text`, that a few generations stay under
/// half the base. With the newest log, which may be any size when the full
/// checkpoint is asked for, they come to more than the overlay holds in
/// memory, so it spills to disk and merges what it spilled.
const LOADED: usize = 48_000;

type Model = BTreeMap<String, i64>;

fn open(path: &Path) -> RustStore {
    let store = RustStore::new(path, 1 << 30).unwrap();
    store.configure_auto_checkpoint(AutoCheckpointPolicy::disabled()).unwrap();
    store
}

fn id(row: usize) -> String {
    format!("{row:07}")
}

fn item(schema: &str, row: usize, n: i64) -> WriteOperation {
    // Different for every row and value, so that it takes its full width.
    let mut text = String::with_capacity(1_024);
    let mut seed = (row as u64) << 20 ^ n as u64;
    while text.len() < 1_000 {
        seed = seed.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(1);
        text.push_str(&format!("{seed:016x}"));
    }
    WriteOperation::PutDocument(Document::with_id(
        id(row),
        schema.to_string(),
        Fields::from_iter([
            ("n".to_string(), Value::Integer(n)),
            ("text".to_string(), Value::String(text.into())),
        ]),
    ))
}

fn schema(name: &str) -> WriteOperation {
    WriteOperation::PutSchema(Schema::new(
        name.to_string(),
        HashMap::from([("n".to_string(), FieldType::Integer), ("text".to_string(), FieldType::String)]),
    ))
}

fn by_n(schema: &str) -> WriteOperation {
    WriteOperation::PutScalarIndex(ScalarIndexDefinition {
        name: "by_n".to_string(),
        schema: schema.to_string(),
        fields: vec!["n".to_string()],
        unique: false,
    })
}

fn put(store: &RustStore, model: &mut Model, rows: impl IntoIterator<Item = usize>, n: i64) {
    let rows = rows.into_iter().collect::<Vec<_>>();
    for chunk in rows.chunks(1_000) {
        store.write_batch(chunk.iter().map(|row| item("items", *row, n)).collect()).unwrap();
    }
    model.extend(rows.into_iter().map(|row| (id(row), n)));
}

fn delete(store: &RustStore, model: &mut Model, rows: impl IntoIterator<Item = usize>) {
    for row in rows {
        assert!(store.delete_document("items", &id(row)).unwrap(), "{row} to delete");
        model.remove(&id(row));
    }
}

fn agrees(store: &RustStore, schema: &str, model: &Model, when: &str) {
    let rows = store.scan_documents(schema).unwrap();
    assert_eq!(rows.len(), model.len(), "{schema} row count {when}");
    let found = rows
        .iter()
        .map(|row| match row.fields.get("n") {
            Some(Value::Integer(n)) => (row.id.to_string(), *n),
            other => panic!("{schema} row {} has n {other:?} {when}", row.id),
        })
        .collect::<Model>();
    assert!(&found == model, "{schema} rows differ {when}");
    for (row, n) in model.iter().step_by(101) {
        let document = store.get_document(schema, row).unwrap();
        let document = document.unwrap_or_else(|| panic!("{schema} {row} is missing {when}"));
        assert_eq!(document.fields.get("n"), Some(&Value::Integer(*n)), "{schema} {row} {when}");
    }
    let mut by_value = HashMap::<i64, usize>::new();
    for n in model.values() {
        *by_value.entry(*n).or_default() += 1;
    }
    for n in 0..20 {
        let found = store.lookup_scalar_index(schema, "by_n", &[Value::Integer(n)]).unwrap().len();
        assert_eq!(found, by_value.get(&n).copied().unwrap_or(0), "{schema} under n = {n} {when}");
    }
}

/// A checkpoint that publishes a flush generation and leaves the base be.
fn flush(store: &RustStore, base: u64, round: usize) {
    let info = store.checkpoint().unwrap();
    // A small checkpoint reports the generation's size; a full one, the base's.
    assert!(info.segment_bytes < base / 2, "generation {round} rewrote the base: {}", info.segment_bytes);
}

/// Rows of a collection with no schema are kept by a checkpoint as whole
/// records, not in column segments.
fn loose(store: &RustStore, model: &mut Model, rows: impl IntoIterator<Item = usize>, n: i64) {
    let rows = rows.into_iter().collect::<Vec<_>>();
    store.write_batch(rows.iter().map(|row| item("loose", *row, n)).collect()).unwrap();
    model.extend(rows.into_iter().map(|row| (id(row), n)));
}

#[test]
fn a_full_checkpoint_over_generations_leaves_the_same_database() {
    let directory = tempfile::TempDir::new().unwrap();
    let path = directory.path().join("generations.owl");
    let store = open(&path);
    let (mut items, mut others, mut records) = (Model::new(), Model::new(), Model::new());
    store.write_batch(vec![schema("items"), by_n("items"), by_n("others"), by_n("loose")]).unwrap();
    loose(&store, &mut records, 0..400, 1);
    put(&store, &mut items, 0..LOADED, 1);
    let base = store.compact().unwrap().segment_bytes;

    // Rows changed, deleted and added.
    put(&store, &mut items, (0..LOADED).step_by(16), 2);
    delete(&store, &mut items, (1..LOADED).step_by(400));
    put(&store, &mut items, LOADED..LOADED + 500, 3);
    loose(&store, &mut records, (0..400).step_by(2), 2);
    flush(&store, base, 1);

    // The same rows again; deleted ids used again; new rows changed and
    // deleted; a schema that the base does not have.
    put(&store, &mut items, (0..LOADED).step_by(32), 4);
    put(&store, &mut items, (1..LOADED).step_by(800), 5);
    put(&store, &mut items, LOADED..LOADED + 100, 6);
    delete(&store, &mut items, LOADED + 100..LOADED + 200);
    store.write_batch(vec![schema("others")]).unwrap();
    store.write_batch((0..300).map(|row| item("others", row, 7)).collect()).unwrap();
    others.extend((0..300).map(|row| (id(row), 7)));
    loose(&store, &mut records, (0..400).step_by(4), 3);
    assert!(store.delete_document("loose", &id(1)).unwrap());
    records.remove(&id(1));
    flush(&store, base, 2);

    put(&store, &mut items, (2..LOADED).step_by(32), 8);
    delete(&store, &mut items, (0..LOADED).step_by(500));
    assert!(store.delete_document("others", &id(0)).unwrap());
    others.remove(&id(0));
    flush(&store, base, 3);

    // And many in the newest log alone, some over rows the generations wrote.
    put(&store, &mut items, (0..LOADED).step_by(3), 9);
    delete(&store, &mut items, LOADED + 200..LOADED + 250);

    loose(&store, &mut records, (0..400).step_by(5), 4);

    agrees(&store, "loose", &records, "before compaction");
    agrees(&store, "items", &items, "before compaction");
    agrees(&store, "others", &others, "before compaction");
    let (carried, refused) = RustStore::index_page_carries();
    let info = store.compact().unwrap();
    // What each index held is taken out of the base's pages as the base had
    // it, not as a generation left it: otherwise the pages are refused.
    assert_eq!(RustStore::index_page_carries(), (carried + 1, refused), "indexes carried over");
    assert!(info.segment_bytes > base / 2);
    assert_eq!(info.live_objects, items.len() + others.len() + records.len());
    for (store, when) in [(store, "after compaction"), (open(&path), "after reopening")] {
        agrees(&store, "items", &items, when);
        agrees(&store, "others", &others, when);
        agrees(&store, "loose", &records, when);
        store.verify_integrity().unwrap_or_else(|error| panic!("integrity {when}: {error}"));
        drop(store);
    }
}
