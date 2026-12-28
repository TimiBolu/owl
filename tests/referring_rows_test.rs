//! Reading the rows that refer to one row, where the store holds them, gives
//! what the general executor gives: the same rows, fields, order and errors.

use owl_db::executor::{referring_rows_read, set_referring_rows};
use owl_db::storage::RustStore;
use owl_db::{execute_oql_file, parse_oql, parse_oql_file, QueryExecutor};
use std::sync::Arc;
use tempfile::TempDir;

fn script(store: &Arc<RustStore>, source: &str) {
    let file = parse_oql_file(source).unwrap_or_else(|error| panic!("{error}\n{source}"));
    let report =
        execute_oql_file(&file, &QueryExecutor::new_with_real_clock(store.clone())).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
}

/// A shop whose orders leave out optional fields now and then, and often tie.
fn shop(directory: &TempDir) -> Arc<RustStore> {
    let store = Arc::new(RustStore::new(directory.path().join("shop.owl"), 64 << 20).unwrap());
    let customers = (0..6)
        .map(|n| format!("{{ id: \"c{n}\", name: \"n{n}\" }}"))
        .collect::<Vec<_>>()
        .join(",\n");
    let orders = (0..180)
        .map(|n| {
            let mut fields = vec![
                format!("id: \"o{:03}\"", (n * 67) % 180),
                format!("status: \"{}\"", ["paid", "open", "void"][n % 3]),
                format!("total: {}.5", n % 7),
                format!("at: \"2026-01-{:02}T00:00:00Z\"", 1 + n % 9),
            ];
            if n % 11 != 0 {
                fields.push(format!("customer: \"c{}\"", n % 5));
            }
            if n % 4 != 0 {
                fields.push(format!("placed: {}", n % 9));
            }
            if n % 6 != 0 {
                fields.push(format!("agent: \"c{}\"", (n / 5) % 6));
            }
            format!("{{ {} }}", fields.join(", "))
        })
        .collect::<Vec<_>>()
        .join(",\n");
    script(
        &store,
        &format!(
            r#"
            schema customers {{ id: String, name: String }}
            schema orders {{ id: String, customer: Optional(Ref(customers)), agent: Optional(Ref(customers)),
                status: String, total: Float, at: DateTime, placed: Optional(Integer) }}
            customers.insert [
            {customers}
            ]
            orders.insert [
            {orders}
            ]
            "#
        ),
    );
    store
}

fn answer(store: &Arc<RustStore>, query: &str) -> Result<String, String> {
    let parsed = parse_oql(query).map_err(|error| error.to_string())?;
    QueryExecutor::new_with_real_clock(store.clone())
        .execute_query(&parsed)
        .map(|mut rows| {
            // A count is stamped with the time it was made.
            for row in rows.iter_mut().filter(|row| row.schema == "aggregate") {
                row.created_at = Default::default();
                row.updated_at = Default::default();
            }
            format!("{rows:?}")
        })
        .map_err(|error| error.to_string())
}

/// The answer both ways, required to be the same. Whether it was read where
/// the rows are.
fn agree(store: &Arc<RustStore>, query: &str) -> bool {
    let before = referring_rows_read();
    let direct = answer(store, query);
    let taken = referring_rows_read() > before;
    set_referring_rows(false);
    let general = answer(store, query);
    set_referring_rows(true);
    assert_eq!(direct, general, "{query}");
    taken
}

const FILTERS: &[&str] = &[
    r#".customer == "c1""#,
    r#".customer == "c4""#,
    r#".customer == "nobody""#,
    r#""c2" == .customer"#,
    r#".customer.id == "c3""#,
    r#".agent == "c5""#,
    r#".customer == "c1" and .status == "paid""#,
    r#".status != "void" and .customer == "c0" and .total > 2"#,
    r#".customer == "c2" and (.status == "paid" or .placed > 4)"#,
    r#".customer == "c2" and .placed >= 3"#,
    r#".customer == "c1" and .agent == "c1""#,
    r#".customer == "c1" and .customer.name == "n1""#,
    r#".customer == "c1" or .customer == "c2""#,
    r#".status == "paid""#,
];

const SHAPES: &[&str] = &[
    "",
    ".sort { .placed.desc, .id.asc }",
    ".sort { .placed.asc }",
    ".sort { .total.desc, .at.asc }.limit(4)",
    ".sort { .status.asc }.offset(2).limit(5)",
    ".sort { .agent.asc }.limit(9)",
    ".sort { .id.desc }.offset(3)",
    ".limit(3)",
    ".offset(4).limit(2)",
    ".limit(0)",
    ".select { id, total }",
    ".select { total }",
    ".select { placed }",
    ".sort { .placed.desc, .id.asc }.limit(10).select { id, placed, status, total }",
    ".sort { .at.desc }.limit(3).select { who: customer, placed, agent }",
    ".sort { .placed.desc }.offset(1).limit(2).select { created: created_at, id }",
    ".sort { .nothing.desc }.limit(2)",
    ".limit(3).select { nothing }",
    ".sort { .total.asc }.select { id }.limit(3)",
    ".select { named: .customer.name }",
    ".count()",
];

#[test]
fn referring_rows_are_read_as_the_general_route_reads_them() {
    let directory = TempDir::new().unwrap();
    let store = shop(&directory);
    let mut taken = 0;
    for filter in FILTERS {
        for shape in SHAPES {
            taken += agree(&store, &format!("orders.where {{ {filter} }}{shape}")) as usize;
        }
    }
    // Most of these are for the direct route: it must have been taken.
    assert!(taken > 150, "only {taken} reads were made where the rows are");
    assert!(agree(
        &store,
        r#"orders.where { .customer == "c1" }.sort { .placed.desc, .id.asc }.limit(10).select { id }"#
    ));
}

/// Rows written by a transaction that has not committed are seen by it, the
/// same both ways.
#[test]
fn a_transaction_reads_its_own_referring_rows() {
    let directory = TempDir::new().unwrap();
    let store = shop(&directory);
    let id = store.begin_transaction().unwrap();
    let bound = store.bind_transaction(id).unwrap();
    for write in [
        r#"orders.insert { id: "new", customer: "c1", status: "paid", total: 9.5, at: "2026-02-01T00:00:00Z", placed: 99 }"#,
        r#"orders.where { .customer == "c1" and .placed == 1 }.update { customer: "c2" }"#,
        r#"orders.where { .customer == "c1" and .placed == 2 }.delete()"#,
    ] {
        answer(&store, write).unwrap_or_else(|error| panic!("{error}\n{write}"));
    }
    for filter in [r#".customer == "c1""#, r#".customer == "c2""#] {
        for shape in SHAPES {
            agree(&store, &format!("orders.where {{ {filter} }}{shape}"));
        }
    }
    drop(bound);
    store.rollback_transaction(id).unwrap();
}
