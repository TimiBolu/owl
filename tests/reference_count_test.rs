//! `.relationship.count()` and `.exists()` with nothing asked of the rows are
//! counted from references, and give what reading the rows gives.

use owl_db::executor::{reference_counts_run, set_column_aggregation};
use owl_db::storage::RustStore;
use owl_db::{execute_oql_file, parse_oql, parse_oql_file, QueryExecutor};
use std::sync::Arc;
use tempfile::TempDir;

const QUERIES: &[&str] = &[
    // A relationship named with `as`, and one reached by the collection's
    // name, through any field: a row that refers twice counts once.
    r#"units.sort { .id.asc }.select { id: .id, a: .people.count(), b: .reviewing.count(), c: .tasks.count(), any: .tasks.exists() }"#,
    r#"people.sort { .id.asc }.select { id: .id, own: .owned.count(), reviews: .reviewing.count(), any: .tasks.count(), some: .owned.exists() }"#,
    // Through several steps.
    r#"units.where { .parent == null }.sort { .id.asc }.select { id: .id, one: .children.people.count(), two: .children.children.people.count(), tasks: .children.people.owned.count(), some: .children.people.owned.exists() }"#,
    r#"people.where { .owned.count() > 2 }.sort { .id.asc }.select { id: .id }"#,
    // A step that is a field, or nothing at all, is left as it was.
    r#"people.sort { .id.asc }.select { id: .id, n: .unit.people.count() }"#,
];

fn script(store: &Arc<RustStore>, source: &str) {
    let file = parse_oql_file(source).unwrap_or_else(|error| panic!("{error}\n{source}"));
    let report =
        execute_oql_file(&file, &QueryExecutor::new_with_real_clock(store.clone())).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
}

fn outcome(store: &Arc<RustStore>, query: &str) -> Result<Vec<String>, String> {
    let rows = QueryExecutor::new_with_real_clock(store.clone())
        .execute_query(&parse_oql(query).unwrap())
        .map_err(|error| error.to_string())?;
    Ok(rows
        .iter()
        .map(|row| {
            let mut fields: Vec<_> = row.fields.iter().collect();
            fields.sort_by(|left, right| left.0.cmp(right.0));
            format!("{fields:?}")
        })
        .collect())
}

fn agree(store: &Arc<RustStore>, when: &str) {
    let before = reference_counts_run();
    for query in QUERIES {
        let counted = outcome(store, query);
        set_column_aggregation(false);
        let read = outcome(store, query);
        set_column_aggregation(true);
        assert_eq!(counted, read, "{when}: {query}");
    }
    assert!(reference_counts_run() > before, "{when}: nothing was counted from references");
}

#[test]
fn counting_references_agrees_with_reading_rows() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("counts.owl");
    let store = Arc::new(RustStore::new(&path, 64 << 20).unwrap());
    let units = (0..12)
        .map(|unit| match unit {
            0..=2 => format!("{{ id: \"u{unit:02}\" }}"),
            _ => format!("{{ id: \"u{unit:02}\", parent: \"u{:02}\" }}", (unit - 3) / 2),
        })
        .collect::<Vec<_>>()
        .join(",");
    let people = (0..40)
        .map(|person| format!("{{ id: \"p{person:02}\", unit: \"u{:02}\" }}", person % 11))
        .collect::<Vec<_>>()
        .join(",");
    let tasks = (0..90)
        .map(|task| {
            let owner = (task * 7) % 40;
            // Some tasks are reviewed by their owner.
            let reviewer = if task % 4 == 0 { owner } else { (task * 11) % 40 };
            format!("{{ id: \"t{task:02}\", owner: \"p{owner:02}\", reviewer: \"p{reviewer:02}\" }}")
        })
        .collect::<Vec<_>>()
        .join(",");
    script(
        &store,
        &format!(
            r#"
            schema units {{ id: String, parent: Ref(units)? as children on delete nullify }}
            schema people {{ id: String, unit: Ref(units)? as people on delete nullify }}
            schema tasks {{ id: String, owner: Ref(people)? as owned on delete nullify, reviewer: Ref(people)? as reviewing on delete nullify }}
            units.insert [{units}]
            people.insert [{people}]
            tasks.insert [{tasks}]
            "#
        ),
    );
    agree(&store, "as loaded");
    store.checkpoint().unwrap();
    agree(&store, "after a checkpoint");
    script(&store, r#"tasks.where { .id == "t01" }.update { owner: "p00" }"#);
    script(&store, r#"tasks.where { .id == "t02" }.delete"#);
    script(&store, r#"people.where { .id == "p03" }.delete"#);
    agree(&store, "after writes");
    // A transaction's own writes are counted too.
    store
        .in_transaction(1, || {
            script(&store, r#"tasks.insert { id: "new", owner: "p01", reviewer: "p01" }"#);
            for query in QUERIES {
                let counted = outcome(&store, query);
                set_column_aggregation(false);
                let read = outcome(&store, query);
                set_column_aggregation(true);
                assert_eq!(counted, read, "in a transaction: {query}");
            }
            Ok(())
        })
        .unwrap();
    drop(store);
    let store = Arc::new(RustStore::new(&path, 64 << 20).unwrap());
    agree(&store, "reopened");
}
