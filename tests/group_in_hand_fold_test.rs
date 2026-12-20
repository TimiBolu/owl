//! `group_by { .. }.select { .. }` over rows an earlier step has shaped is
//! folded in one pass, and gives what grouping the rows and then selecting
//! gives: the same groups in the same order, the same values, the same
//! errors.

use owl_db::executor::{column_folds_run, set_column_aggregation};
use owl_db::storage::RustStore;
use owl_db::{execute_oql_file, parse_oql, parse_oql_file, QueryExecutor};
use std::sync::Arc;
use tempfile::TempDir;

const QUERIES: &[&str] = &[
    r#"events.select { p: .person, k: .kind, n: .n }.group_by { .p }.select { p, c: count(), s: sum(.n), a: avg(.n), lo: min(.n), hi: max(.n) }"#,
    r#"events.select { p: .person, k: .kind, n: .n }.group_by { .p, .k }.select { p, k, c: count() }"#,
    r#"events.select { p: .person, k: .kind, n: .n }.group_by { .p, .k }.having { count() > 5 }.select { p, k, c: count() }"#,
    r#"events.select { p: .person, n: .n }.group_by { .p }.having { sum(.n) > 40 && count() >= 5 }.select { p, total: sum(.n) }"#,
    r#"events.select { v: .score, n: .n }.group_by { .v }.select { v, c: count(), top: max(.n) }"#,
    r#"events.select { note: .note, n: .n }.group_by { .note }.select { note, c: count(), lo: min(.n) }"#,
    r#"events.select { missing: .nothing, n: .n }.group_by { .missing }.select { missing, c: count() }"#,
    r#"events.select { p: .person, n: .n }.group_by { half: .n / 2 }.select { half, c: count(), who: count(.p) }"#,
    r#"events.select { p: .person, n: .n }.group_by { .p }.select { p, big: where { .n > 5 }.count(), odd: where { .n != 4 }.sum(.n), none: where { .n > 1000 }.count() }"#,
    r#"events.select { p: .person, n: .n, s: .score }.group_by { .p }.select { p, a: sum(.s), b: avg(.s), c: max(.s), d: min(.s) }"#,
    r#"events.select { p: .person, n: .n }.group_by { .p }.select { p, c: count() }.sort { .c.desc, .p.asc }.limit(3)"#,
    r#"events.where { .n > 100 }.select { p: .person, n: .n }.group_by { .p }.select { p, c: count(), s: sum(.n) }"#,
    r#"events.select { p: .person, tags: .tags }.group_by { .tags }.select { tags, c: count() }"#,
    r#"events.select { p: .person, k: .kind }.group_by { .p }.select { p, bad: sum(.k) }"#,
    r#"events.select { p: .person, n: .n }.group_by { .p }.select { p, c: count(), s: sum(.n) }.group_by { .c }.select { c, people: count(), most: max(.s) }"#,
    r#"events.sort { .person.asc, .at.asc, .id.asc }.partition_by { .person }.select { person: .person, k: row_number() }.group_by { .person }.select { person, c: count(), last: max(.k) }"#,
    r#"events.sort { .person.asc, .at.asc, .id.asc }.partition_by { .person }.select { person: .person, gap: seconds_until(prev(.at), .at) }.where { .gap != null }.group_by { .person }.select { person, longest: max(.gap), many: where { .gap > 3000 }.count() }"#,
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
fn grouping_rows_in_hand_agrees_with_gathering_each_group() {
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
            let before = column_folds_run();
            let folded = outcome(&store, query);
            // A list is no key, a sum of text is an error, and a field no
            // row has leaves nothing to group: those are for the general
            // way to answer, and must still agree.
            if !query.contains(".tags") && !query.contains("bad:") && !query.contains(".nothing") {
                assert!(column_folds_run() > before, "{when}: not folded: {query}");
            }
            set_column_aggregation(false);
            let gathered = outcome(&store, query);
            set_column_aggregation(true);
            assert_eq!(folded, gathered, "{when}: {query}");
        }
    };
    agree("as loaded");
    store.checkpoint().unwrap();
    agree("after a checkpoint");
}
