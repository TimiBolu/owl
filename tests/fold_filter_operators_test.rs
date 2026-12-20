//! A conditional aggregate such as `where { .closed != null }.count()` or
//! `where { .tags contains "urgent" }.count()` is folded over columns, and
//! gives what reading the rows gives, for every operator a filter may use.

use owl_db::executor::{column_scans_run, set_column_aggregation};
use owl_db::storage::RustStore;
use owl_db::{execute_oql_file, parse_oql, parse_oql_file, QueryExecutor};
use std::sync::Arc;
use tempfile::TempDir;

const QUERIES: &[&str] = &[
    r#"tasks.group_by { .state }.select { state, n: count(), closed: where { .closed != null }.count() }"#,
    r#"tasks.group_by { .state }.select { state, open: where { .closed == null }.count() }"#,
    r#"tasks.group_by { .state }.select { state, other: where { .owner != "ann" }.count() }"#,
    r#"tasks.group_by { .state }.select { state, hot: where { .tags contains "urgent" }.count() }"#,
    r#"tasks.group_by { .state }.select { state, titled: where { .title contains "fix" }.count() }"#,
    r#"tasks.group_by { .state }.select { state, a: where { .title starts_with "fix" }.count(), b: where { .title ends_with "api" }.count() }"#,
    r#"tasks.group_by { .state }.select { state, calm: where { not (.owner == "ann") }.count() }"#,
    r#"tasks.group_by { .state }.select { state, mixed: where { .owner != null && .points > 2 }.sum(.points) }"#,
    r#"tasks.group_by { .state }.select { state, either: where { .owner == "bob" || .closed != null }.max(.points) }"#,
    r#"tasks.group_by { month: format_date(.opened, "%Y-%m") }.select { month, n: count(), closed: where { .closed != null }.count(), hot: where { .tags contains "urgent" }.count(), pts: sum(.points) }"#,
    r#"tasks.group_by { month: format_date(.opened, "%Y-%m") }.select { month, unowned: where { .owner == null }.count() }"#,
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
fn conditional_aggregates_of_every_operator_agree_with_reading_rows() {
    let directory = TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(directory.path().join("tasks.owl"), 64 << 20).unwrap());
    let tasks = (0..400)
        .map(|row| {
            let owner = match row % 6 {
                0 => String::new(),
                1 => ", owner: null".to_string(),
                n => format!(", owner: \"{}\"", ["ann", "bob", "cy", "di"][n % 4]),
            };
            let closed = match row % 5 {
                0 | 1 => format!(", closed: \"2026-{:02}-20T10:00:00Z\"", 1 + row % 12),
                2 => ", closed: null".to_string(),
                _ => String::new(),
            };
            let tags = match row % 4 {
                0 => "[\"urgent\", \"api\"]",
                1 => "[\"api\"]",
                2 => "[]",
                _ => "[\"urgent\"]",
            };
            format!(
                "{{ id: \"t{row:03}\", state: \"{}\", title: \"{}\", points: {}, opened: \"2026-{:02}-{:02}T09:00:00Z\", tags: {tags}{owner}{closed} }}",
                ["new", "doing", "done"][row % 3],
                ["fix the api", "write docs", "fix login", "plan api"][row % 4],
                row % 9,
                1 + row % 12,
                1 + row % 27,
            )
        })
        .collect::<Vec<_>>()
        .join(",\n");
    script(
        &store,
        &format!(
            r#"
            schema tasks {{ id: String, state: String, title: String, points: Integer, opened: DateTime, owner: Optional(String), closed: Optional(DateTime), tags: List(String) }}
            tasks.insert [
            {tasks}
            ]
            "#
        ),
    );

    let agree = |when: &str| {
        for query in QUERIES {
            // The store makes a column once a second statement asks for it.
            rows(&store, query);
            let scans = column_scans_run();
            let from_columns = rows(&store, query);
            // A list is not held in a column, so a query that reads one is
            // answered from rows: it must still agree, but is not asserted
            // to fold.
            if !query.contains(".tags") {
                assert!(column_scans_run() > scans, "{when}: read the rows for {query}");
            }
            set_column_aggregation(false);
            let from_rows = rows(&store, query);
            set_column_aggregation(true);
            assert_eq!(from_columns, from_rows, "{when}: {query}");
        }
    };
    agree("as loaded");
    store.checkpoint().unwrap();
    agree("after a checkpoint");
    script(
        &store,
        r#"
        tasks.where { .id == "t001" }.update { owner: "zed", closed: null }
        tasks.where { .id == "t002" }.delete
        "#,
    );
    agree("after later writes");
}
