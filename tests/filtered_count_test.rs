//! A filtered count is answered from the columns its filters name, as a
//! filtered sum is, and gives what reading the rows gives.
//!
//! The rows hold a list, so they are kept whole and not as column segments.

use owl_db::executor::{column_scans_run, set_column_aggregation};
use owl_db::storage::RustStore;
use owl_db::{execute_oql_file, parse_oql, parse_oql_file, QueryExecutor, Value};
use std::sync::Arc;
use tempfile::TempDir;

const COUNTS: &[&str] = &[
    r#"orders.where { .status == "paid" }.count()"#,
    r#"orders.where { .status == "paid" && .placed >= "2026-01-05" && .placed < "2026-01-09" }.count()"#,
    r#"orders.where { .placed > "2026-01-27" }.count()"#,
    r#"orders.where { .status != "paid" }.where { .total <= 40.0 }.count()"#,
    r#"orders.where { .status == "lost" }.count()"#,
];

fn script(store: &Arc<RustStore>, source: &str) {
    let file = parse_oql_file(source).unwrap_or_else(|error| panic!("{error}\n{source}"));
    let report =
        execute_oql_file(&file, &QueryExecutor::new_with_real_clock(store.clone())).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
}

fn count(store: &Arc<RustStore>, query: &str) -> i64 {
    let rows = QueryExecutor::new_with_real_clock(store.clone())
        .execute_query(&parse_oql(query).unwrap())
        .unwrap_or_else(|error| panic!("{error}\n{query}"));
    match rows[0].fields.get("count") {
        Some(Value::Integer(count)) => *count,
        other => panic!("not a count: {other:?}"),
    }
}

#[test]
fn a_filtered_count_reads_columns_and_agrees_with_the_rows() {
    let directory = TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(directory.path().join("orders.owl"), 64 << 20).unwrap());
    let rows = (0..300)
        .map(|row| {
            format!(
                "{{ id: \"o{row:03}\", status: \"{}\", placed: \"2026-01-{:02}\", total: {row}.0, items: [{row}] }}",
                ["paid", "open", "void"][row % 3],
                1 + row % 28,
            )
        })
        .collect::<Vec<_>>()
        .join(",\n");
    script(
        &store,
        &format!(
            "schema orders {{ id: String, status: String, placed: DateTime, total: Float, items: List(Integer) }}\norders.insert [\n{rows}\n]"
        ),
    );

    let agree = |when: &str| {
        for query in COUNTS {
            // The store makes a column once a second statement asks for it.
            count(&store, query);
            let before = column_scans_run();
            let from_columns = count(&store, query);
            assert!(
                column_scans_run() > before,
                "{when}: read the rows for {query}"
            );
            set_column_aggregation(false);
            let from_rows = count(&store, query);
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
        orders.where { .id == "o001" }.update { status: "paid" }
        orders.where { .id == "o000" }.delete
        orders.insert { id: "a000", status: "paid", placed: "2026-01-06", total: 1.0, items: [] }
        "#,
    );
    agree("after later writes");
}
