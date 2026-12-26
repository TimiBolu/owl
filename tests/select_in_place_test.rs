//! `sort`, `partition_by` and `select` shaped straight from the stored rows
//! give what copying and marking the rows first gives.

use owl_db::executor::{compiled_rows, selects_in_place_run, set_column_aggregation};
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
    // What a window's select is compiled from, and what it leaves alone.
    r#"events.sort { .person.asc, .at.asc, .id.asc }.partition_by { .person }.select { who: .by.id, gap: prev(.at).seconds_until(.at), ahead: next(.at), k: row_number() }"#,
    r#"events.sort { .person.asc, .at.asc, .id.asc }.partition_by { .person }.select { id: .id, note: prev(.note), up: prev(.score) < .score, same: prev(.kind) == .kind, m: so_far().where { !(prev(.n) == null) && prev(.n) < .n }.count() }"#,
    r#"events.sort { .person.asc, .at.asc, .id.asc }.partition_by { .person }.select { id: .id, noted: so_far().where { .note != null }.count(), two: prev(prev(.n)), by: next(.by.id) }"#,
    r#"events.sort { .n.asc, .id.asc }.partition_by { .person }.select { id: .id, closes: so_far().where { .kind == "close" || .score >= 3 }.count() }"#,
    r#"events.sort { .kind.asc, .id.asc }.partition_by { .id }.select { id: .id, all: so_far().count(), some: so_far().where { .n > 5 }.count() }"#,
    r#"events.sort { .person.asc, .at.asc, .id.asc }.partition_by { .person }.select { id: .id, bad: prev(.kind).seconds_until(.at) }"#,
    r#"events.sort { .person.asc, .at.asc, .id.asc }.partition_by { .person }.select { id: .id, late: so_far().where { seconds_until(.at, .n) > 0 }.count() }"#,
    // Totals of the partition beside each row's own values.
    r#"events.sort { .id.asc }.partition_by { .person }.select { id: .id, c: count(), s: sum(.n), a: avg(.score), lo: min(.at), hi: max(.score), noted: count(.note), k: row_number() }"#,
    r#"events.sort { .person.asc, .id.asc }.partition_by { .person }.select { id: .id, twice: sum(.n * 2), share: .n / sum(.n), many: where { .n > 5 }.count() + 1 }"#,
    r#"events.sort { .id.asc }.partition_by { .kind }.select { id: .id, some: where { .n > 5 }.where { .score >= 1 || .note == "n1" }.count(), none: where { .n > 99 }.count(), total: where { !(.n <= 5) }.n.sum(), top: where { .score < .n }.score.max() }"#,
    r#"events.sort { .id.asc }.partition_by { .person }.select { id: .id, bad: sum(.kind) }"#,
    r#"events.sort { .id.asc }.partition_by { .person }.select { id: .id, bad: where { .kind > 3 }.count() }"#,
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
            let by = match row % 6 {
                0 => String::new(),
                1 => ", by: null".to_string(),
                n => format!(", by: \"f{n}\""),
            };
            format!(
                "{{ id: \"e{row:03}\", person: \"p{}\", kind: \"{}\", n: {}, score: {score}, at: \"2026-03-{:02}T{:02}:{:02}:00Z\", tags: [\"t{}\"]{note}{by} }}",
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
            schema folk {{ id: String }}
            folk.insert [{{ id: "f2" }}, {{ id: "f3" }}, {{ id: "f4" }}, {{ id: "f5" }}]
            schema events {{ by: Ref(folk)? on delete nullify, id: String, person: String, kind: String, n: Integer, score: Float, at: DateTime, tags: List(String), note: Optional(String) }}
            events.insert [
            {events}
            ]
            "#
        ),
    );
    let agree = |when: &str| {
        let compiled = compiled_rows();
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
        assert!(compiled_rows() > compiled, "{when}: nothing was compiled");
    };
    agree("as loaded");
    totals_are_each_partitions_own(&store);
    store.checkpoint().unwrap();
    agree("after a checkpoint");
    script(
        &store,
        r#"events.insert [{ id: "late", person: "p1", kind: "open", n: 3, score: 1.5, at: "2026-03-02T00:00:00Z", tags: [] }]"#,
    );
    agree("after a later write");
    script(&store, r#"folk.where { .id == "f3" }.delete"#);
    agree("after a row referred to is gone");
}

/// A filtered total is worked out once for a partition: what each row is
/// given is what grouping the rows gives for its partition, and two totals
/// written side by side are not taken for one another.
fn totals_are_each_partitions_own(store: &Arc<RustStore>) {
    let entries = "c: count(), big: where { .n > 5 }.count(), open: where { .kind == \"open\" }.count(), sum: where { .n > 5 }.n.sum()";
    let run = |query: String| {
        QueryExecutor::new_with_real_clock(store.clone())
            .execute_query(&parse_oql(&query).unwrap())
            .unwrap()
    };
    let grouped = run(format!("events.group_by {{ .person }}.select {{ person, {entries} }}"));
    let rows = run(format!(
        "events.sort {{ .id.asc }}.partition_by {{ .person }}.select {{ person: .person, {entries} }}"
    ));
    assert_eq!(rows.len(), 240);
    for row in &rows {
        let group = grouped
            .iter()
            .find(|group| group.fields.get("person") == row.fields.get("person"))
            .unwrap();
        for name in ["c", "big", "open", "sum"] {
            assert_eq!(row.fields.get(name), group.fields.get(name), "{name}");
        }
    }
}
