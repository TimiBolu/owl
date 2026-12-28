//! A plan for a read, or the planner's refusal to make one, is found once and
//! used again while the query, the schema and the indexes are as they were,
//! and the answers are those of an executor with nothing remembered.

use owl_db::executor::index_order_plans_made;
use owl_db::storage::{DocumentStore, RustStore};
use owl_db::{execute_oql_file, parse_oql, parse_oql_file, PlanCache, QueryExecutor};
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

    // Writes change no plan, though one can leave a tie at the edge of a
    // page where there was none, and reading the tied rows is a query of its
    // own, planned the first time it is needed.
    script(
        &store,
        r#"orders.where { .id == "o0003" }.update { placed: 500, status: "paid" }"#,
    );
    let (_, made) = lasting_plans("after the write, first");
    assert!(made <= 1, "{made} plans made after a write");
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

/// Executors given one cache, as a server gives the one it makes for each
/// request: a plan made by one serves the rest, and is left when the schema
/// or the indexes it was made for are not those of the database asking.
#[test]
fn executors_that_share_a_cache_share_their_plans() {
    let directory = TempDir::new().unwrap();
    let open = |name: &str, schema: &str| {
        let store = Arc::new(RustStore::new(directory.path().join(name), 64 << 20).unwrap());
        let orders = (0..90)
            .map(|n| format!("{{ id: \"o{n:03}\", status: \"paid\", placed: {n} }}"))
            .collect::<Vec<_>>()
            .join(",\n");
        script(
            &store,
            &format!("{schema}\norders.insert [\n{orders}\n]"),
        );
        store
    };
    let indexed = open(
        "indexed.owl",
        "schema orders { id: String, status: String, placed: Integer, index(.status, .placed) }",
    );
    let plain = open(
        "plain.owl",
        "schema orders { id: String, status: String, placed: Integer }",
    );

    let plans = PlanCache::default();
    let ask = |store: &Arc<RustStore>, query: &str| {
        let shared =
            QueryExecutor::new_with_real_clock(store.clone()).with_plan_cache(plans.clone());
        let before = index_order_plans_made();
        let answer = rows(&shared, query);
        let made = index_order_plans_made() - before;
        let fresh = QueryExecutor::new_with_real_clock(store.clone());
        assert_eq!(answer, rows(&fresh, query), "{query}");
        made
    };
    let paid = r#"orders.where { .status == "paid" }.sort { .placed.desc, .id.asc }.limit(5)"#;

    assert_eq!(ask(&indexed, paid), 1);
    assert_eq!(ask(&indexed, paid), 0, "the next executor planned again");

    // Many queries asked once each do not push out one asked between them.
    // Each has a limit of its own, so that no plan serves two of them.
    for n in 0..60 {
        ask(
            &indexed,
            &format!(
                r#"orders.where {{ .status == "paid" }}.sort {{ .placed.desc, .id.asc }}.limit({})"#,
                n + 10
            ),
        );
        if n % 4 == 0 {
            assert_eq!(ask(&indexed, paid), 0, "pushed out after {n} others");
        }
    }

    // Another database with other indexes must not be given this plan. It
    // has no index to read in order, so it is planned twice: for the first
    // rows alone, which is of no use, and then whole.
    assert_eq!(ask(&plain, paid), 2);
    assert_eq!(ask(&indexed, paid), 0);
}

/// Queries that differ only in their values are answered from one plan, and
/// answered as an executor with no plan would.
#[test]
fn one_plan_serves_a_query_asked_with_other_values() {
    let directory = TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(directory.path().join("shop.owl"), 64 << 20).unwrap());
    let customers = (0..12)
        .map(|n| format!("{{ id: \"c{n}\" }}"))
        .collect::<Vec<_>>()
        .join(",\n");
    let orders = (0..600)
        .map(|n| {
            format!(
                "{{ id: \"o{n:04}\", customer: \"c{}\", status: \"{}\", placed: {}, total: {}.5, \
                 at: \"2026-01-{:02}T00:00:00Z\" }}",
                n % 11,
                ["paid", "open", "void"][n % 3],
                n / 4,
                n % 50,
                1 + n % 28
            )
        })
        .collect::<Vec<_>>()
        .join(",\n");
    script(
        &store,
        &format!(
            r#"
            schema customers {{ id: String }}
            schema orders {{ id: String, customer: Ref(customers), status: String, placed: Integer,
                total: Float, at: DateTime,
                index(.customer, .placed), index(.status, .placed), index(.placed), index(.at) }}
            customers.insert [
            {customers}
            ]
            orders.insert [
            {orders}
            ]
            "#
        ),
    );

    let plans = PlanCache::default();
    let shared = || QueryExecutor::new_with_real_clock(store.clone()).with_plan_cache(plans.clone());
    // Each shape asked with many values, some of them the same twice over
    // and some matching nothing.
    let shapes: &[fn(u64) -> String] = &[
        |n| format!(r#".customer == "c{}""#, n % 13),
        |n| format!(r#".status == "{}""#, ["paid", "open", "void", "lost"][n as usize % 4]),
        |n| format!(r#".status == "paid" and .placed >= {}"#, n % 160),
        |n| format!(r#".placed >= {} and .placed <= {}"#, n % 7 * 20, n % 5 * 20 + 40),
        |n| format!(r#".customer == "c{}" or .customer == "c{}""#, n % 5, n % 3),
        |n| format!(r#".placed > {} and .total < {}"#, n % 100, n % 40 + 1),
        |n| format!(r#".at >= "2026-01-{:02}T00:00:00Z""#, 1 + n % 28),
        |n| format!(r#".placed > {}.0"#, n % 90),
    ];
    let mut made = 0;
    let mut asked = 0;
    for (shape, condition) in shapes.iter().enumerate() {
        for round in 0..40 {
            let n = (round * 7919 + shape as u64 * 31) % 1009;
            let query = format!(
                "orders.where {{ {} }}.sort {{ .placed.desc, .id.asc }}.limit(9).select {{ id, placed }}",
                condition(n)
            );
            let before = index_order_plans_made();
            let answer = rows(&shared(), &query);
            made += index_order_plans_made() - before;
            asked += 1;
            let fresh = QueryExecutor::new_with_real_clock(store.clone());
            assert_eq!(answer, rows(&fresh, &query), "{query}");
        }
    }
    // A shape is planned for its first rows, and at times again for its
    // whole or for the rows tied at the edge of a page, and twice over where
    // its two values are sometimes equal and sometimes not.
    assert!(
        made >= shapes.len() as u64,
        "{made} plans made: some shape is not read by a plan"
    );
    assert!(
        made <= 3 * shapes.len() as u64,
        "{made} plans made for {asked} queries of {} shapes",
        shapes.len()
    );
}

/// Reads that do not sort are planned through the same memory. A filter on a
/// reference is never planned at all, since the planner would refuse it.
#[test]
fn unsorted_reads_are_remembered_and_reference_filters_not_planned() {
    let directory = TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(directory.path().join("shop.owl"), 64 << 20).unwrap());
    let customers = (0..9)
        .map(|n| format!("{{ id: \"c{n}\" }}"))
        .collect::<Vec<_>>()
        .join(",\n");
    let orders = (0..300)
        .map(|n| {
            format!(
                "{{ id: \"o{n:04}\", customer: \"c{}\", status: \"{}\", placed: {}, total: {n} }}",
                n % 8,
                ["paid", "open", "void"][n % 3],
                n / 3
            )
        })
        .collect::<Vec<_>>()
        .join(",\n");
    script(
        &store,
        &format!(
            r#"
            schema customers {{ id: String }}
            schema orders {{ id: String, customer: Ref(customers), status: String, placed: Integer,
                total: Integer, index(.status, .placed), index(.placed) }}
            customers.insert [
            {customers}
            ]
            orders.insert [
            {orders}
            ]
            "#
        ),
    );

    let plans = PlanCache::default();
    let shared = || QueryExecutor::new_with_real_clock(store.clone()).with_plan_cache(plans.clone());
    let shapes: &[fn(u64) -> String] = &[
        |n| format!(r#"where {{ .customer == "c{}" }}.sort {{ .placed.desc, .id.asc }}.limit(4)"#, n % 11),
        |n| format!(r#"where {{ .customer == "c{}" }}.select {{ id, total }}"#, n % 11),
        |n| format!(r#"where {{ .status == "{}" }}"#, ["paid", "open", "lost"][n as usize % 3]),
        |n| format!(r#"where {{ .placed >= {} and .placed >= {} }}.select {{ id }}"#, n % 90, n % 70),
        |n| format!(r#"where {{ .placed <= {} and .placed < {} }}.limit(5)"#, n % 60, n % 80),
        |n| format!(r#"where {{ .total > {} }}.where {{ .status == "paid" }}.first()"#, n % 310),
    ];
    let mut made = 0;
    for round in 0..40 {
        for (shape, rest) in shapes.iter().enumerate() {
            let n = (round * 7919 + shape as u64 * 31) % 1009;
            let query = format!("orders.{}", rest(n));
            let before = index_order_plans_made();
            let answer = rows(&shared(), &query);
            made += index_order_plans_made() - before;
            let fresh = QueryExecutor::new_with_real_clock(store.clone());
            assert_eq!(answer, rows(&fresh, &query), "{query}");
        }
    }
    // Each shape twice at most, its two values alike or not, and a sorted one
    // is also asked about without its ties.
    assert!(made <= 3 * shapes.len() as u64, "{made} plans made of {} shapes", shapes.len());

    // What the planner refuses whatever the values: asked of no planner.
    let before = index_order_plans_made();
    rows(&shared(), r#"orders.where { .customer == "c1" }.sort { .placed.desc, .id.asc }.limit(4)"#);
    rows(&shared(), r#"orders.where { .customer == "c2" and .total > 3 }.select { id }"#);
    assert_eq!(index_order_plans_made() - before, 0, "a filter on a reference was planned");
}
