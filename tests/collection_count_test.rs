//! How many rows a collection holds is kept from one write to the next and
//! moved by what each write adds or removes. It has to stay what counting
//! again would find.

use owl_db::storage::{DocumentStore, RustStore};
use owl_db::{execute_oql_file, parse_oql_file, QueryExecutor};
use std::path::Path;
use std::sync::Arc;
use tempfile::TempDir;

const SIZE: usize = 64 << 20;

fn script(store: &Arc<RustStore>, source: &str) {
    let file = parse_oql_file(source).unwrap_or_else(|error| panic!("{error}\n{source}"));
    let report = execute_oql_file(&file, &QueryExecutor::new_with_real_clock(store.clone())).unwrap();
    assert!(report.errors.is_empty(), "{:?}\n{source}", report.errors);
}

fn counted(store: &Arc<RustStore>) -> usize {
    store.storage_layout_stats("things").unwrap().live_rows
}

fn open(path: &Path) -> Arc<RustStore> {
    Arc::new(RustStore::new(path, SIZE).unwrap())
}

/// Writes that add, rewrite, remove and put back rows, each with the rows
/// there are after it, of the 100 loaded first.
const WRITES: [(&str, usize); 7] = [
    (r#"things.insert [{ id: "new1", n: 1, tags: [] }]"#, 101),
    (r#"things.where { .id == "t010" }.update { n: 5 }"#, 101),
    (r#"things.where { .id == "t011" }.delete"#, 100),
    (r#"things.insert [{ id: "t011", n: 2, tags: [] }]"#, 101),
    (r#"things.where { .id == "new1" }.update { n: 7 }"#, 101),
    (r#"things.where { .id == "new1" }.delete"#, 100),
    (r#"things.where { .id == "t012" }.delete"#, 99),
];

/// Rows of a plain collection are moved into column segments by a
/// compaction, and rows holding a list are not: both are counted.
#[test]
fn a_kept_count_follows_every_write() {
    for tags in ["[]", r#"["a", "b"]"#] {
        let home = TempDir::new().unwrap();
        let path = home.path().join("counted.owl");
        let store = open(&path);
        script(&store, "schema things { id: String, n: Integer, tags: List(String) }");
        let rows: Vec<String> = (0..100)
            .map(|at| format!("{{ id: \"t{at:03}\", n: {at}, tags: {tags} }}"))
            .collect();
        script(&store, &format!("things.insert [{}]", rows.join(", ")));
        store.checkpoint().unwrap();
        store.compact().unwrap();
        drop(store);

        let store = open(&path);
        // Asked for first, so that each write has a kept count to move.
        assert_eq!(counted(&store), 100);
        for (write, expected) in WRITES {
            script(&store, write);
            assert_eq!(counted(&store), expected, "{write}, tags {tags}");
        }
        drop(store);
        // And counted from nothing it comes to the same.
        assert_eq!(counted(&open(&path)), 99, "reopened, tags {tags}");
    }
}
