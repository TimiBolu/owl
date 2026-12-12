//! Related rows counted from an index, where many are filed under one key
//! and a key's rows are part in a checkpoint and part written since.

use owl_db::executor::{index_tallies_run, set_column_aggregation};
use owl_db::storage::RustStore;
use owl_db::{execute_oql_file, parse_oql, parse_oql_file, QueryExecutor};
use std::sync::Arc;
use tempfile::TempDir;

const QUERIES: &[&str] = &[
    r#"people.select { id, n: .tasks.where { .state == "done" }.count() }"#,
    r#"people.where { .tasks.where { .state == "open" }.exists() }.select { id }"#,
    r#"people.where { !.tasks.where { .state == "done" }.exists() }.count()"#,
    r#"people.select { id, n: .tasks.count() }"#,
];

fn script(store: &Arc<RustStore>, source: &str) {
    let file = parse_oql_file(source).unwrap_or_else(|error| panic!("{error}\n{source}"));
    let report =
        execute_oql_file(&file, &QueryExecutor::new_with_real_clock(store.clone())).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
}

fn rows(store: &Arc<RustStore>, query: &str) -> Vec<String> {
    let mut rows: Vec<String> = QueryExecutor::new_with_real_clock(store.clone())
        .execute_query(&parse_oql(query).unwrap())
        .unwrap_or_else(|error| panic!("{error}\n{query}"))
        .iter()
        .map(|row| serde_json::to_value(&row.fields).unwrap().to_string())
        .collect();
    rows.sort();
    rows
}

fn tasks(from: usize, to: usize) -> String {
    let rows = (from..to)
        .map(|task| {
            // The first rows that ask are each looked up and the tally
            // answers the later ones, so the rows are mostly theirs: many
            // under one person, a few under each of the rest.
            let person = if task % 3 == 0 { task % 97 } else { 90 };
            let state = if task % 4 == 0 { "open" } else { "done" };
            format!("{{ id: \"t{task:04}\", person: \"p{person:02}\", state: \"{state}\" }}")
        })
        .collect::<Vec<_>>()
        .join(",\n");
    format!("tasks.insert [\n{rows}\n]")
}

#[test]
fn a_tally_from_an_index_agrees_with_counting_the_rows() {
    let directory = TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(directory.path().join("tasks.owl"), 64 << 20).unwrap());
    let people = (0..100)
        .map(|person| format!("{{ id: \"p{person:02}\" }}"))
        .collect::<Vec<_>>()
        .join(",\n");
    script(
        &store,
        &format!(
            "schema people {{ id: String }}\n\
             schema tasks {{ id: String, person: Ref(people) as tasks, state: String, index(.state, .person), index(.person) }}\n\
             people.insert [\n{people}\n]\n{}",
            tasks(0, 600)
        ),
    );

    let agree = |when: &str| {
        for query in QUERIES {
            set_column_aggregation(false);
            let counted = rows(&store, query);
            set_column_aggregation(true);
            let before = index_tallies_run();
            let tallied = rows(&store, query);
            assert!(
                index_tallies_run() > before,
                "{when}: not from an index: {query}"
            );
            assert_eq!(tallied, counted, "{when}: {query}");
        }
    };
    agree("as loaded");
    store.checkpoint().unwrap();
    agree("after a checkpoint");
    // More rows under keys the checkpoint holds, one of them emptied, and
    // a key it does not hold.
    script(&store, &tasks(600, 700));
    script(
        &store,
        r#"
        tasks.where { .person == "p75" }.delete
        tasks.where { .id == "t0001" }.update { state: "open" }
        tasks.insert { id: "new", person: "p99", state: "done" }
        "#,
    );
    agree("after later writes");
}
