//! A walk over stored rows goes from reference to reference and reads the
//! rows afterwards. It has to give what reading each row as it goes gives:
//! the same rows in the same order, with the same depths, paths and fields,
//! over graphs with cycles, after deletes and updates, and before and after
//! a checkpoint.

use owl_db::executor::{
    set_walk_by_reference, walks_answered_run, walks_by_reference_run, walks_narrowed_run,
};
use owl_db::storage::RustStore;
use owl_db::{execute_oql_file, parse_oql, parse_oql_file, Document, QueryExecutor};
use std::path::Path;
use std::sync::Arc;
use tempfile::TempDir;

const SCHEMA: &str = r#"
schema nodes { id: String, parent: Ref(nodes)?, name: String }
schema links { id: String, from: Ref(nodes), to: Ref(nodes), index(.from), index(.to) }
"#;

const QUERIES: &[&str] = &[
    "nodes.sort { .id.asc }.walk(.parent).select { id, d: ._depth }",
    "nodes.where { .parent == null }.walk(.nodes).select { id, name, d: ._depth }",
    "nodes.where { .parent == null }.walk(.nodes)",
    "nodes.sort { .id.asc }.walk(.links.to).select { id, d: ._depth }",
    "nodes.sort { .id.asc }.limit(8).routes(.links.to, 4).select { id, d: ._depth }",
    "nodes.sort { .id.asc }.limit(5).walk(.nodes, 2).select { id, d: ._depth }",
    "nodes.sort { .id.asc }.limit(5).walk(.parent).select { id, way: ._path.name }",
    "nodes.sort { .id.asc }.limit(5).routes(.parent).select { id, way: ._path.id }",
    "nodes.sort { .id.asc }.select { id, n: .walk(.parent).count(), c: .walk(.nodes).count() }",
    "nodes.sort { .id.asc }.select { id, parent: .parent }.walk(.parent).select { id }",
    // Another row put where the walked reference was.
    "nodes.sort { .id.asc }.select { id, parent: null }.walk(.parent).select { id }",
];

fn open(path: &Path) -> QueryExecutor<RustStore> {
    let store = Arc::new(RustStore::new(path, 64 << 20).unwrap());
    QueryExecutor::new_with_real_clock(store)
}

fn run(executor: &QueryExecutor<RustStore>, text: &str) -> Vec<Document> {
    executor
        .execute_query(&parse_oql(text).unwrap())
        .unwrap_or_else(|error| panic!("{text}: {error}"))
}

fn shown(rows: &[Document]) -> Vec<String> {
    rows.iter()
        .map(|row| {
            let mut fields: Vec<String> = row
                .fields
                .iter()
                .map(|(name, value)| format!("{name}={value:?}"))
                .collect();
            fields.sort();
            fields.join(" ")
        })
        .collect()
}

fn compare(executor: &QueryExecutor<RustStore>, when: &str) {
    compare_asked(executor, when);
    compare_read(executor, when);
    // Every query but the last goes by reference; a walk that quietly took
    // the other route would compare that route with itself.
    for (number, text) in QUERIES.iter().enumerate() {
        set_walk_by_reference(false);
        let reference = shown(&run(executor, text));
        set_walk_by_reference(true);
        let before = walks_by_reference_run();
        assert_eq!(shown(&run(executor, text)), reference, "{when}: {text}");
        assert_eq!(
            walks_by_reference_run() > before,
            number + 1 < QUERIES.len(),
            "{when}: {text}"
        );
    }
}

/// A repeatable run of numbers.
struct Numbers(u64);

impl Numbers {
    fn below(&mut self, most: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % most as u64) as usize
    }
}

/// Questions about how many rows a walk reaches, or how deep it goes, with
/// whether each is answered without reading the rows.
const ASKED: &[(&str, bool)] = &[
    ("nodes.sort { .id.asc }.select { id, n: .walk(.nodes).count(), e: .walk(.parent).exists() }", true),
    ("nodes.sort { .id.asc }.select { id, hi: .walk(.nodes).max(._depth), lo: .walk(.nodes).min(._depth) }", true),
    ("nodes.sort { .id.asc }.select { id, n: .walk(.nodes, 2).count(), up: .walk(.parent).max(._depth) }", true),
    ("nodes.sort { .id.asc }.select { id, n: .walk(.links.to, 3).count() }", true),
    ("nodes.sort { .id.asc }.limit(8).select { id, n: .routes(.links.to, 4).count() }", true),
    ("nodes.walk(.parent).count()", true),
    ("nodes.where { .parent == null }.walk(.nodes).max(._depth)", true),
    ("nodes.sort { .id.asc }.walk(.links.to).exists()", true),
    // Rows related to those reached, counted without reading either.
    ("nodes.sort { .id.asc }.select { id, n: .walk(.nodes).links.count(), e: .walk(.parent).nodes.exists() }", true),
    ("nodes.sort { .id.asc }.select { id, n: .walk(.nodes, 2).nodes.count(), up: .walk(.links.to, 2).parent.count() }", true),
    ("nodes.sort { .id.asc }.limit(8).select { id, n: .routes(.links.to, 3).links.count() }", true),
    ("nodes.walk(.parent).nodes.count()", true),
    ("nodes.sort { .id.asc }.walk(.links.to).links.exists()", true),
    // Anything that reads the rows reads them.
    ("nodes.sort { .id.asc }.select { id, names: .walk(.parent).name.count() }", false),
    ("nodes.walk(.parent).max(.name)", false),
];

fn compare_asked(executor: &QueryExecutor<RustStore>, when: &str) {
    for (text, answered) in ASKED {
        set_walk_by_reference(false);
        let reference = shown(&run(executor, text));
        set_walk_by_reference(true);
        let before = walks_answered_run();
        assert_eq!(shown(&run(executor, text)), reference, "{when}: {text}");
        assert_eq!(walks_answered_run() > before, *answered, "{when}: {text}");
    }
}

/// Walks after which only some fields are read, with whether the rows and
/// the entries of their paths are cut to those.
const READ: &[(&str, bool)] = &[
    ("nodes.where { .parent == null }.walk(.nodes).select { id, way: ._path.name, n: ._path.name.count() }", true),
    ("nodes.sort { .id.asc }.walk(.nodes).select { id, up: ._path.parent.name, d: ._path._depth }", true),
    ("nodes.walk(.parent).where { .name != \"N3\" }.select { id, way: ._path.id }.sort { .id.asc }.limit(9)", true),
    ("nodes.sort { .id.asc }.limit(5).routes(.parent).select { name, way: ._path.name }", true),
    ("nodes.sort { .id.asc }.walk(.parent).select { id, parent, d: ._depth }", true),
    ("nodes.sort { .id.asc }.select { id, far: .walk(.parent).select { way: ._path.name } }", true),
    ("nodes.where { .parent == null }.walk(.nodes).select { id, chain: ._path.name.count(), all: ._path._depth.sum(), top: ._path.name.max() }.sort { .chain.desc, .id.asc }.limit(20)", true),
    // A whole entry of the path, or a whole row, is read.
    ("nodes.sort { .id.asc }.walk(.parent).select { id, way: ._path }", false),
    ("nodes.sort { .id.asc }.walk(.parent).select { id, first: ._path.first() }", false),
    ("nodes.sort { .id.asc }.walk(.parent)", false),
];

fn compare_read(executor: &QueryExecutor<RustStore>, when: &str) {
    for (text, narrowed) in READ {
        set_walk_by_reference(false);
        let reference = shown(&run(executor, text));
        set_walk_by_reference(true);
        let before = walks_narrowed_run();
        assert_eq!(shown(&run(executor, text)), reference, "{when}: {text}");
        assert_eq!(walks_narrowed_run() > before, *narrowed, "{when}: {text}");
    }
}

#[test]
fn walking_by_reference_answers_as_reading_each_row_does() {
    for seed in 1..=6u64 {
        let mut numbers = Numbers(seed);
        let home = TempDir::new().unwrap();
        let path = home.path().join("graph.owl");
        let mut executor = open(&path);
        execute_oql_file(&parse_oql_file(SCHEMA).unwrap(), &executor).unwrap();
        for node in 0..30 {
            run(
                &executor,
                &format!(r#"nodes.insert {{ id: "n{node:02}", name: "N{node}" }}"#),
            );
        }
        for node in 1..30 {
            if numbers.below(4) != 0 {
                let parent = numbers.below(30);
                run(
                    &executor,
                    &format!(
                        r#"nodes.where {{ .id == "n{node:02}" }}.update {{ parent: "n{parent:02}" }}"#
                    ),
                );
            }
        }
        for link in 0..45 {
            let (from, to) = (numbers.below(30), numbers.below(30));
            run(
                &executor,
                &format!(
                    r#"links.insert {{ id: "l{link:02}", from: "n{from:02}", to: "n{to:02}" }}"#
                ),
            );
        }
        compare(&executor, &format!("seed {seed}, written"));

        executor.store().checkpoint().unwrap();
        compare(&executor, &format!("seed {seed}, checkpointed"));
        drop(executor);
        executor = open(&path);
        compare(&executor, &format!("seed {seed}, reopened"));

        for _ in 0..5 {
            let node = numbers.below(30);
            let to = numbers.below(30);
            run(
                &executor,
                &format!(
                    r#"nodes.where {{ .id == "n{node:02}" }}.update {{ parent: "n{to:02}" }}"#
                ),
            );
        }
        for _ in 0..5 {
            let link = numbers.below(45);
            run(
                &executor,
                &format!(r#"links.where {{ .id == "l{link:02}" }}.delete"#),
            );
        }
        // A deleted node leaves those that referred to it referring to
        // nothing.
        let gone = numbers.below(30);
        let _ = executor.execute_query(
            &parse_oql(&format!(r#"nodes.where {{ .id == "n{gone:02}" }}.delete"#)).unwrap(),
        );
        compare(&executor, &format!("seed {seed}, changed"));
        executor.store().checkpoint().unwrap();
        drop(executor);
        executor = open(&path);
        compare(&executor, &format!("seed {seed}, changed and reopened"));
    }
}

/// A transaction with writes of its own is left to the route that lays
/// them over what is committed.
#[test]
fn a_walk_in_a_transaction_that_has_written_takes_the_other_route() {
    let home = TempDir::new().unwrap();
    let executor = open(&home.path().join("own.owl"));
    execute_oql_file(&parse_oql_file(SCHEMA).unwrap(), &executor).unwrap();
    run(&executor, r#"nodes.insert { id: "a", name: "A" }"#);
    executor
        .store()
        .in_transaction(1_000, || {
            run(
                &executor,
                r#"nodes.insert { id: "b", name: "B", parent: "a" }"#,
            );
            let text = r#"nodes.walk(.parent).select { id, name }"#;
            set_walk_by_reference(false);
            let reference = shown(&run(&executor, text));
            set_walk_by_reference(true);
            let before = walks_by_reference_run();
            assert_eq!(shown(&run(&executor, text)), reference);
            assert_eq!(walks_by_reference_run(), before);
            Ok(())
        })
        .unwrap();
}
