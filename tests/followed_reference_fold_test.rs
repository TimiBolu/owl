//! A grouped or counted query that follows a reference, or computes from
//! stored values, reads those fields from their columns, and gives what
//! reading the rows gives.
//!
//! The rows hold a list, so they are kept whole and not as column segments.

use owl_db::executor::{column_scans_run, set_column_aggregation};
use owl_db::storage::RustStore;
use owl_db::{execute_oql_file, parse_oql, parse_oql_file, QueryExecutor};
use std::sync::Arc;
use tempfile::TempDir;

const QUERIES: &[&str] = &[
    r#"orders.where { .state == "paid" }.group_by { .customer.country }.select { country, n: count(), total: sum(.total) }"#,
    r#"orders.group_by { .customer.country }.select { country, n: count() }"#,
    r#"orders.where { .total < 50.0 }.group_by { .customer.country, .state }.select { country, state, n: count() }"#,
    r#"orders.where { .state == "paid" }.select { c: .customer.country }.distinct().count()"#,
    r#"orders.select { c: .customer.country }.distinct().count()"#,
    r#"orders.where { .state == "lost" }.select { c: .customer.country }.distinct().count()"#,
    r#"orders.where { .state == "paid" }.group_by { month: format_date(.placed, "%Y-%m") }.select { month, total: sum(.total) }"#,
    r#"orders.group_by { day: day(.placed), .state }.select { day, state, n: count() }"#,
    r#"orders.group_by { code: upper(coalesce(.note, "none")) }.select { code, n: count() }"#,
    r#"orders.group_by { .state }.select { state, spent: sum(.total * .qty), units: avg(.qty + 1) }"#,
    r#"orders.group_by { band: round(.total / 30.0), .customer.country }.select { band, country, n: count() }"#,
    r#"orders.group_by { .state }.select { state, small: where { .total < 30.0 }.count(), all: count() }"#,
    r#"orders.group_by { .state }.select { state, noted: where { .note == "n3" || .note == null }.count() }"#,
    r#"orders.group_by { .state }.select { state, late: where { .placed >= "2026-03-01" && .qty > 1 }.sum(.total) }"#,
    r#"orders.group_by { .customer.country }.select { country, few: where { .qty <= 2 }.count(), top: where { .note > "n4" }.max(.total) }"#,
];

fn script(store: &Arc<RustStore>, source: &str) {
    let file = parse_oql_file(source).unwrap_or_else(|error| panic!("{error}\n{source}"));
    let report =
        execute_oql_file(&file, &QueryExecutor::new_with_real_clock(store.clone())).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
}

fn rows(store: &Arc<RustStore>, query: &str) -> Vec<String> {
    QueryExecutor::new_with_real_clock(store.clone())
        .execute_query(&parse_oql(query).unwrap())
        .unwrap_or_else(|error| panic!("{error}\n{query}"))
        .iter()
        .map(|row| {
            let mut fields: Vec<_> = row.fields.iter().collect();
            fields.sort_by(|left, right| left.0.cmp(right.0));
            format!("{fields:?}")
        })
        .collect()
}

#[test]
fn following_a_reference_from_a_column_agrees_with_reading_rows() {
    let directory = TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(directory.path().join("shop.owl"), 64 << 20).unwrap());
    // Two countries, one customer with none, and one with no orders.
    let orders = (0..300)
        .map(|row| {
            let customer = match row % 11 {
                0 => String::new(),
                n => format!(", customer: \"c{}\"", n % 5),
            };
            let note = match row % 7 {
                0 => String::new(),
                1 => ", note: null".to_string(),
                n => format!(", note: \"n{n}\""),
            };
            format!(
                "{{ id: \"o{row:03}\", state: \"{}\", total: {}.0, qty: {}, placed: \"2026-{:02}-{:02}T10:00:00Z\", items: [{row}]{customer}{note} }}",
                ["paid", "open", "void"][row % 3],
                row % 90,
                row % 4,
                1 + row % 5,
                1 + row % 27,
            )
        })
        .collect::<Vec<_>>()
        .join(",\n");
    script(
        &store,
        &format!(
            r#"
            schema customers {{ id: String, country: Optional(String) }}
            schema orders {{ id: String, customer: Optional(Ref(customers)), state: String, total: Float, qty: Integer, placed: DateTime, note: Optional(String), items: List(Integer) }}
            customers.insert [
              {{ id: "c0", country: "NG" }}, {{ id: "c1", country: "GH" }}, {{ id: "c2", country: "NG" }},
              {{ id: "c3" }}, {{ id: "c4", country: "KE" }}, {{ id: "c5", country: "ZA" }}
            ]
            orders.insert [
            {orders}
            ]
            "#
        ),
    );

    let agree = |when: &str| {
        for query in QUERIES {
            // The store makes a column once a second statement asks for it.
            rows(&store, query);
            let before = column_scans_run();
            let from_columns = rows(&store, query);
            assert!(
                column_scans_run() > before,
                "{when}: read the rows for {query}"
            );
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
        orders.where { .id == "o001" }.update { customer: "c3", state: "paid" }
        customers.where { .id == "c5" }.delete
        customers.where { .id == "c0" }.update { country: "BJ" }
        "#,
    );
    agree("after later writes");
}
