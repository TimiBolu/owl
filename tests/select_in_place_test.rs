//! `sort`, `partition_by` and `select` shaped straight from the stored rows
//! give what copying and marking the rows first gives.

use owl_db::executor::{selects_in_place_run, set_column_aggregation};
use owl_db::storage::RustStore;
use owl_db::{execute_oql_file, parse_oql, parse_oql_file, QueryExecutor};
use std::sync::Arc;
use tempfile::TempDir;

const QUERIES: &[&str] = &[
    r#"events.sort { .person.asc, .at.asc, .id.asc }.partition_by { .person }.select { id: .id, k: row_number(), gap: seconds_until(prev(.at), .at), after: next(.n) }"#,
    r#"events.sort { .person.asc, .at.asc, .id.asc }.partition_by { .person }.select { person: .person, session: so_far().where { prev(.at) == null || seconds_until(prev(.at), .at) >= 21600 }.count() }"#,
    r#"events.sort { .n.desc, .id.asc }.partition_by { .kind }.select { k: .kind, r: rank(.n), d: dense_rank(.n), pct: percent_rank(.n) }"#,
    r#"events.sort { .n.asc, .id.asc }.partition_by { .person }.select { id: .id, p: .person, k: row_number(), before: prev(.id) }"#,
    r#"events.sort { .at.asc, .id.asc }.partition_by { .person, .kind }.select { id: .id, k: row_number() }"#,
    r#"events.sort { .id.asc }.partition_by { .note }.select { note: .note, k: row_number() }"#,
    r#"events.sort { .id.asc }.partition_by { .score }.select { v: .score, k: row_number() }"#,
    r#"events.sort { .id.asc }.partition_by { half: .n / 2 }.select { id: .id, k: row_number() }"#,
    r#"events.sort { .person.asc, .at.asc, .id.asc }.partition_by { .person }.select { id: .id, s: so_far().n.sum(), m: so_far().score.max() }"#,
    r#"events.sort { .person.asc, .at.asc, .id.asc }.partition_by { .person }.select { id: .id, last3: so_far().last(3).n.sum(), seen: so_far().where { .n > 5 }.id }"#,
    r#"events.sort { .score.desc }.partition_by { .person }.select { id: .id, tags: .tags, note: .note, k: row_number() }"#,
    r#"events.sort { .id.asc }.partition_by { .person }.select { id: .id, bad: so_far().kind.sum() }"#,
];

fn script(store: &Arc<RustStore>, source: &str) {
    let file = parse_oql_file(source).unwrap_or_else(|error| panic!("{error}\n{source}"));
    let report =
        execute_oql_file(&file, &QueryExecutor::new_with_real_clock(store.clone())).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
}

/// The rows in order, each as its fields sorted by name, or the error.
fn outcome(store: &Arc<RustStore>, query: &str) -> Result<Vec<String>, String> {
    let rows = QueryExecutor::new_with_real_clock(store.clone())
        .execute_query(&parse_oql(query).unwrap())
        .map_err(|error| error.to_string())?;
    Ok(rows
        .iter()
        .map(|row| {
            let mut fields: Vec<_> = row.fields.iter().collect();
            fields.sort_by(|left, right| left.0.cmp(right.0));
            format!("{}/{} {fields:?}", row.id, row.schema)
        })
        .collect())
}

#[test]
fn shaping_stored_rows_in_place_agrees_with_copying_them() {
    let directory = TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(directory.path().join("events.owl"), 64 << 20).unwrap());
    let events = (0..240)
        .map(|row| {
            let note = match row % 5 {
                0 => String::new(),
                1 => ", note: null".to_string(),
                n => format!(", note: \"n{}\"", n % 3),
            };
            let score = match row % 4 {
                0 => format!("{}", row % 6),
                1 => format!("{}.0", row % 6),
                2 => format!("{}.5", row % 6),
                _ => format!("{}.25", row % 3),
            };
            format!(
                "{{ id: \"e{row:03}\", person: \"p{}\", kind: \"{}\", n: {}, score: {score}, at: \"2026-03-{:02}T{:02}:{:02}:00Z\", tags: [\"t{}\"]{note} }}",
                row % 7,
                ["open", "close", "view"][row % 3],
                row % 11,
                1 + row % 27,
                row % 24,
                (row * 7) % 60,
                row % 2,
            )
        })
        .collect::<Vec<_>>()
        .join(",\n");
    script(
        &store,
        &format!(
            r#"
            schema events {{ id: String, person: String, kind: String, n: Integer, score: Float, at: DateTime, tags: List(String), note: Optional(String) }}
            events.insert [
            {events}
            ]
            "#
        ),
    );
    let agree = |when: &str| {
        for query in QUERIES {
            let before = selects_in_place_run();
            let in_place = outcome(&store, query);
            assert!(
                in_place.is_err() || selects_in_place_run() > before,
                "{when}: rows were copied: {query}"
            );
            set_column_aggregation(false);
            let copied = outcome(&store, query);
            set_column_aggregation(true);
            assert_eq!(in_place, copied, "{when}: {query}");
        }
    };
    agree("as loaded");
    store.checkpoint().unwrap();
    agree("after a checkpoint");
    script(
        &store,
        r#"events.insert [{ id: "late", person: "p1", kind: "open", n: 3, score: 1.5, at: "2026-03-02T00:00:00Z", tags: [] }]"#,
    );
    agree("after a later write");
}
