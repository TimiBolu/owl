//! A `select` followed by a `sort` and a `limit` may work out the entries the
//! sort does not read only for the rows it keeps. What it gives is what
//! working out every entry for every row gives.

use owl_db::executor::{entries_deferred_run, set_column_aggregation};
use owl_db::storage::RustStore;
use owl_db::{execute_oql_file, parse_oql, parse_oql_file, QueryExecutor};
use std::sync::Arc;
use tempfile::TempDir;

/// Queries that defer, at the top and inside a select.
const DEFERRED: &[&str] = &[
    r#"teams.select { id, n: .tasks.count(), who: .tasks.select { id, points }.sort { .id.asc } }.sort { .n.desc, .id.asc }.limit(3)"#,
    r#"teams.select { name, total: .tasks.sum(.points), top: .tasks.sort { .points.desc, .id.asc }.limit(2).select { id, points } }.sort { .total.desc }.limit(4)"#,
    r#"teams.select { id, open: .tasks.where { .done == false }.ids, total: .tasks.sum(.points) }.sort { .total.asc, .id.desc }.offset(2).limit(3)"#,
    r#"teams.select { key: .id, all: .tasks.select { id } }.sort { .id.desc }.limit(2)"#,
    r#"teams.select { id, rank: .rank, all: .tasks.select { id } }.sort { .rank.desc }.limit(5)"#,
    r#"orgs.sort { .id.asc }.select { id, best: .teams.select { id, n: .tasks.count(), all: .tasks.select { id } }.sort { .n.desc, .id.asc }.limit(2) }"#,
    r#"orgs.sort { .id.asc }.select { id, best: .teams.where { .rank > 0 }.select { name, total: .tasks.sum(.points), all: .tasks.select { id } }.sort { .total.desc }.offset(1).limit(1).select { name, all } }"#,
];

/// Queries that must work out every entry for every row.
const NOT_DEFERRED: &[&str] = &[
    // Nothing to leave for later.
    r#"teams.select { id, name }.sort { .name.asc, .id.asc }.limit(3)"#,
    // The limit drops no row.
    r#"teams.select { id, all: .tasks.select { id } }.sort { .id.asc }.limit(100)"#,
    // An entry that depends on where its row stands.
    r#"teams.select { id, k: row_number(), all: .tasks.select { id } }.sort { .id.desc }.limit(3)"#,
    // Sorted by the row's own fields, so the rows are cut before the select.
    r#"teams.select { id, name, open: .tasks.where { .done == false }.count() }.sort { .name.asc, .id.asc }.limit(3)"#,
    // The sort reads the entry that would have been left.
    r#"teams.select { id, n: .tasks.count() }.sort { .n.desc, .id.asc }.limit(3)"#,
];

fn script(store: &Arc<RustStore>, source: &str) {
    let file = parse_oql_file(source).unwrap_or_else(|error| panic!("{error}\n{source}"));
    let report =
        execute_oql_file(&file, &QueryExecutor::new_with_real_clock(store.clone())).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
}

/// The rows in order, each as its fields in order, or the error.
fn outcome(store: &Arc<RustStore>, query: &str) -> Result<Vec<String>, String> {
    let rows = QueryExecutor::new_with_real_clock(store.clone())
        .execute_query(&parse_oql(query).unwrap())
        .map_err(|error| error.to_string())?;
    Ok(rows
        .iter()
        .map(|row| format!("{}/{} {:?}", row.id, row.schema, row.fields.iter().collect::<Vec<_>>()))
        .collect())
}

#[test]
fn deferring_entries_agrees_with_working_them_all_out() {
    let directory = TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(directory.path().join("teams.owl"), 64 << 20).unwrap());
    let teams = (0..12)
        .map(|team| {
            let rank = match team % 4 {
                0 => String::new(),
                1 => ", rank: null".to_string(),
                n => format!(", rank: {}", n + team % 3),
            };
            format!(
                "{{ id: \"t{team:02}\", org: \"o{}\", name: \"n{}\"{rank} }}",
                team % 2,
                team % 5
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    let tasks = (0..90)
        .map(|task| {
            format!(
                "{{ id: \"k{task:02}\", team: \"t{:02}\", points: {}, done: {} }}",
                (task * task) % 12,
                task % 7,
                task % 3 == 0
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    script(
        &store,
        &format!(
            r#"
            schema orgs {{ id: String }}
            schema teams {{ id: String, org: Ref(orgs), name: String, rank: Optional(Integer) }}
            schema tasks {{ id: String, team: Ref(teams), points: Integer, done: Boolean }}
            orgs.insert [{{ id: "o0" }}, {{ id: "o1" }}]
            teams.insert [{teams}]
            tasks.insert [{tasks}]
            "#
        ),
    );
    let agree = |query: &str, deferred: bool| {
        let before = entries_deferred_run();
        let quick = outcome(&store, query);
        assert_eq!(entries_deferred_run() > before, deferred, "{query}");
        set_column_aggregation(false);
        let slow = outcome(&store, query);
        set_column_aggregation(true);
        assert!(slow.is_ok(), "{query}: {slow:?}");
        assert_eq!(quick, slow, "{query}");
    };
    for query in DEFERRED {
        agree(query, true);
    }
    for query in NOT_DEFERRED {
        agree(query, false);
    }
}
