//! Grouping the elements of a list a row holds by a field of the element
//! (named or not), a reference it holds, or a field of the row it is in,
//! gives what reading the rows gives.

use owl_db::executor::{column_scans_run, set_column_aggregation};
use owl_db::storage::RustStore;
use owl_db::{execute_oql_file, parse_oql, parse_oql_file, QueryExecutor};
use std::sync::Arc;
use tempfile::TempDir;

const QUERIES: &[&str] = &[
    r#"tasks.worklog.group_by { .state }.select { state, n: count(), m: sum(.minutes) }"#,
    r#"tasks.worklog.group_by { entry_state: .state }.select { entry_state, n: count(), m: sum(.minutes) }"#,
    r#"tasks.worklog.group_by { task_state: tasks.state, entry_state: .state }.select { task_state, entry_state, n: count(), m: sum(.minutes) }"#,
    r#"tasks.worklog.group_by { .author.id }.select { author_id, n: count(), m: sum(.minutes) }"#,
    r#"tasks.worklog.group_by { who: .author.id, note: .note }.select { who, note, n: count() }"#,
    r#"tasks.worklog.group_by { .note }.select { note, n: count(), top: max(.minutes) }"#,
    r#"tasks.worklog.group_by { m: .minutes }.select { m, n: count() }"#,
    r#"tasks.worklog.group_by { gap: .missing }.select { gap, n: count() }"#,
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
        .map(|row| {
            let mut fields: Vec<_> = row.fields.iter().collect();
            fields.sort_by(|left, right| left.0.cmp(right.0));
            format!("{fields:?}")
        })
        .collect();
    rows.sort();
    rows
}

#[test]
fn grouping_list_elements_agrees_with_reading_rows() {
    let directory = TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(directory.path().join("work.owl"), 64 << 20).unwrap());
    let tasks = (0..120)
        .map(|row| {
            let entries = (0..(row % 5))
                .map(|entry| {
                    // Elements of different shapes: a note on some, a state
                    // on some, an author on most.
                    let author = match (row + entry) % 4 {
                        0 => String::new(),
                        n => format!(", author: \"p{n}\""),
                    };
                    let note = match (row * 3 + entry) % 3 {
                        0 => ", note: \"late\"".to_string(),
                        1 => ", note: null".to_string(),
                        _ => String::new(),
                    };
                    let state = match entry % 3 {
                        0 => String::new(),
                        n => format!(", state: \"{}\"", ["a", "b", "c"][n]),
                    };
                    format!("{{ minutes: {}{author}{note}{state} }}", 5 + (row + entry) % 7)
                })
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "{{ id: \"t{row:03}\", state: \"{}\", worklog: [{entries}] }}",
                ["new", "doing", "done"][row % 3]
            )
        })
        .collect::<Vec<_>>()
        .join(",\n");
    script(
        &store,
        &format!(
            r#"
            schema people {{ id: String }}
            schema tasks {{ id: String, state: String, worklog: List(Object) }}
            people.insert [ {{ id: "p1" }}, {{ id: "p2" }}, {{ id: "p3" }} ]
            tasks.insert [
            {tasks}
            ]
            "#
        ),
    );
    let agree = |when: &str| {
        for query in QUERIES {
            rows(&store, query);
            let from_columns = rows(&store, query);
            set_column_aggregation(false);
            let from_rows = rows(&store, query);
            set_column_aggregation(true);
            assert_eq!(from_columns, from_rows, "{when}: {query}");
        }
    };
    let before = column_scans_run();
    agree("as loaded");
    assert!(column_scans_run() > before, "no query was folded");
    store.checkpoint().unwrap();
    agree("after a checkpoint");
    script(
        &store,
        r#"tasks.where { .id == "t004" }.update { state: "done" }
           tasks.where { .id == "t005" }.delete"#,
    );
    agree("after later writes");
}
