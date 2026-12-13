//! A count whose filter asks about related rows, alone or with tests of a
//! row's own fields, is answered from tallies of those rows, the fields'
//! columns and the references of the rows counted, and agrees with asking
//! each row.

use owl_db::executor::{related_counts_run, set_column_aggregation};
use owl_db::storage::RustStore;
use owl_db::{execute_oql_file, parse_oql, parse_oql_file, QueryExecutor};
use std::sync::Arc;
use tempfile::TempDir;

const QUERIES: &[&str] = &[
    r#"customers.where { .orders.where { .state == "paid" }.exists() && !.tickets.exists() }.count()"#,
    r#"customers.where { !.orders.exists() }.count()"#,
    r#"customers.where { .orders.exists() || .tickets.exists() }.count()"#,
    r#"customers.where { .orders.count() > 2 }.count()"#,
    r#"customers.where { .orders.count() == 0 }.where { !(.tickets.count() >= 1) }.count()"#,
    // A filter only the evaluator can apply.
    r#"customers.where { .orders.where { .state != "paid" }.exists() }.count()"#,
    // The row's own fields as well, some of them null.
    r#"customers.where { .name != "n1" && !.tickets.exists() }.count()"#,
    r#"customers.where { .tier != "gold" && .orders.where { .state == "paid" }.exists() }.count()"#,
    r#"customers.where { .age < 40 || .tickets.exists() }.count()"#,
    r#"customers.where { (.tier == null || .age < 60) && .orders.count() > 2 }.count()"#,
    r#"customers.where { !(.tier < "silver" || .orders.exists()) || .age >= 90 && .tickets.exists() }.count()"#,
    r#"customers.where { .age > 10 }.where { .orders.exists() }.where { .name >= "n1" }.count()"#,
];

/// Counts left to the other routes.
const OTHERS: &[&str] = &[
    // The fields leave too few rows asking for a tally to be worth it.
    r#"customers.where { .age == 5 && .orders.exists() }.count()"#,
    // More than a field against a constant.
    r#"customers.where { .name.length() > 1 && .orders.exists() }.count()"#,
    r#"customers.where { .id != "c001" && .orders.exists() }.count()"#,
];

fn script(store: &Arc<RustStore>, source: &str) {
    let file = parse_oql_file(source).unwrap_or_else(|error| panic!("{error}\n{source}"));
    let report =
        execute_oql_file(&file, &QueryExecutor::new_with_real_clock(store.clone())).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
}

fn count(store: &Arc<RustStore>, query: &str) -> String {
    let rows = QueryExecutor::new_with_real_clock(store.clone())
        .execute_query(&parse_oql(query).unwrap())
        .unwrap_or_else(|error| panic!("{error}\n{query}"));
    format!("{:?}", rows[0].fields.get("count"))
}

#[test]
fn counting_by_tallies_agrees_with_asking_each_row() {
    let directory = TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(directory.path().join("shop.owl"), 64 << 20).unwrap());
    let customers = (0..200)
        .map(|n| {
            let tier = match n % 4 {
                0 => String::new(),
                kind => format!(", tier: \"{}\"", ["gold", "silver", "none"][kind - 1]),
            };
            format!(
                "{{ id: \"c{n:03}\", name: \"n{}\", age: {}{tier} }}",
                n % 3,
                n % 100
            )
        })
        .collect::<Vec<_>>()
        .join(",\n");
    // Some customers have many orders, some none; some orders name nobody.
    let orders = (0..600)
        .map(|n| {
            let customer = match n % 13 {
                0 => String::new(),
                _ => format!(", customer: \"c{:03}\"", (n * 7) % 150),
            };
            format!(
                "{{ id: \"o{n:04}\", state: \"{}\", items: [{n}]{customer} }}",
                ["paid", "open", "void"][n % 3 * usize::from(n % 4 != 0)]
            )
        })
        .collect::<Vec<_>>()
        .join(",\n");
    let tickets = (0..80)
        .map(|n| format!("{{ id: \"t{n:03}\", customer: \"c{:03}\" }}", (n * 3) % 200))
        .collect::<Vec<_>>()
        .join(",\n");
    script(
        &store,
        &format!(
            r#"
            schema customers {{ id: String, name: String, age: Integer, tier: Optional(String) }}
            schema orders {{ id: String, customer: Optional(Ref(customers)), state: String, items: List(Integer), index(.state, .customer) }}
            schema tickets {{ id: String, customer: Ref(customers), index(.customer) }}
            customers.insert [
            {customers}
            ]
            orders.insert [
            {orders}
            ]
            tickets.insert [
            {tickets}
            ]
            "#
        ),
    );

    let agree = |when: &str| {
        for query in QUERIES {
            // Columns are made once a second statement asks for them.
            count(&store, query);
            let before = related_counts_run();
            let tallied = count(&store, query);
            assert!(
                related_counts_run() > before,
                "{when}: asked each row for {query}"
            );
            set_column_aggregation(false);
            let asked = count(&store, query);
            set_column_aggregation(true);
            assert_eq!(tallied, asked, "{when}: {query}");
        }
        for query in OTHERS {
            count(&store, query);
            let before = related_counts_run();
            count(&store, query);
            assert_eq!(related_counts_run(), before, "{when}: {query}");
        }
    };
    agree("as loaded");
    store.checkpoint().unwrap();
    agree("after a checkpoint");
    script(
        &store,
        r#"
        orders.where { .id == "o0001" }.update { customer: "c199", state: "paid" }
        customers.insert [{ id: "c900", name: "n1", age: 3 }]
        customers.where { .id == "c004" }.update { tier: "gold", age: 95 }
        customers.where { .id == "c197" }.delete
        tickets.where { .id == "t000" }.delete
        "#,
    );
    agree("after later writes");
    store.checkpoint().unwrap();
    agree("after a second checkpoint");
}
