//! A plan for reading rows in index order is made once and used again while
//! the query, the schema and the indexes are as they were, and the answers
//! are those of an executor with no plan remembered.

use owl_db::executor::index_order_plans_made;
use owl_db::storage::{DocumentStore, RustStore};
use owl_db::{execute_oql_file, parse_oql, parse_oql_file, QueryExecutor};
use std::sync::Arc;
use tempfile::TempDir;

const QUERIES: &[&str] = &[
    r#"orders.where { .status == "paid" }.sort { .placed.desc, .id.asc }.limit(20).select { id, placed, total }"#,
    r#"orders.where { .status == "paid" }.sort { .placed.asc, .id.desc }.limit(7).select { id, placed }"#,
    r#"orders.where { .status == "open" }.sort { .placed.desc, .id.asc }.limit(3).select { id, placed }"#,
];

fn script(store: &Arc<RustStore>, source: &str) {
    let file = parse_oql_file(source).unwrap_or_else(|error| panic!("{error}\n{source}"));
    let report =
        execute_oql_file(&file, &QueryExecutor::new_with_real_clock(store.clone())).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
}

fn rows(executor: &QueryExecutor<RustStore>, query: &str) -> String {
    let rows = executor
        .execute_query(&parse_oql(query).unwrap())
        .unwrap_or_else(|error| panic!("{error}\n{query}"));
    format!("{rows:?}")
}

#[test]
fn a_remembered_plan_is_used_while_nothing_it_was_made_from_changes() {
    let directory = TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(directory.path().join("shop.owl"), 64 << 20).unwrap());
    // Many orders share a time, so that the rows tied at the edge of the
    // page decide which are returned.
    let orders = (0..400)
        .map(|n| {
            format!(
                "{{ id: \"o{n:04}\", status: \"{}\", placed: {}, total: {n} }}",
                ["paid", "open", "void"][n % 3],
                n / 5
            )
        })
        .collect::<Vec<_>>()
        .join(",\n");
    script(
        &store,
        &format!(
            r#"
            schema orders {{ id: String, status: String, placed: Integer, total: Integer, index(.status, .placed) }}
            orders.insert [
            {orders}
            ]
            "#
        ),
    );
    // One that lives through everything below, against ones that remember
    // nothing.
    let lasting = QueryExecutor::new_with_real_clock(store.clone());
    let agree = |when: &str| {
        for query in QUERIES {
            let fresh = QueryExecutor::new_with_real_clock(store.clone());
            assert_eq!(
                rows(&lasting, query),
                rows(&fresh, query),
                "{when}: {query}"
            );
        }
    };

    let before = index_order_plans_made();
    agree("first");
    let first = index_order_plans_made() - before;
    assert!(
        first >= QUERIES.len() as u64,
        "{first} plans made for the first of each"
    );

    // The same again: the lasting executor takes its plans from memory.
    let lasting_plans = |when: &str| {
        let before = index_order_plans_made();
        for query in QUERIES {
            rows(&lasting, query);
        }
        let made = index_order_plans_made() - before;
        (when.to_string(), made)
    };
    assert_eq!(lasting_plans("again"), ("again".to_string(), 0));
    agree("again");

    // Writes change no plan.
    script(
        &store,
        r#"orders.where { .id == "o0003" }.update { placed: 500, status: "paid" }"#,
    );
    assert_eq!(
        lasting_plans("after a write"),
        ("after a write".to_string(), 0)
    );
    agree("after a write");

    // An index taken away changes the plan, and the answers stay the same.
    let definitions = store.list_scalar_indexes(Some("orders")).unwrap();
    assert!(!definitions.is_empty());
    for definition in &definitions {
        assert!(store
            .delete_scalar_index("orders", &definition.name)
            .unwrap());
    }
    let (_, made) = lasting_plans("without the index");
    assert!(made > 0, "the plan made for an index that is gone was used");
    agree("without the index");

    // And brought back: the indexes are as they were at first, so the plan
    // made then may be used again, and must give the same answers.
    for definition in definitions {
        store.upsert_scalar_index(definition).unwrap();
    }
    agree("with the index again");
    assert_eq!(lasting_plans("settled"), ("settled".to_string(), 0));
}
