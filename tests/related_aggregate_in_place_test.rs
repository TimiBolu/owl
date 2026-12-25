//! An aggregate of one field of the rows that refer to a row is taken where
//! the store holds them, without listing or copying them. It has to give
//! what the general route gives, on written, checkpointed and compacted
//! rows.

use owl_db::executor::{reductions_in_place_run, set_column_aggregation};
use owl_db::storage::RustStore;
use owl_db::{execute_oql_file, parse_oql, parse_oql_file, QueryExecutor};
use std::sync::Arc;
use tempfile::TempDir;

fn run(executor: &QueryExecutor<RustStore>, text: &str) -> String {
    let rows = executor.execute_query(&parse_oql(text).unwrap()).unwrap();
    rows.iter()
        .map(|row| {
            let mut fields: Vec<_> = row
                .fields
                .iter()
                .filter(|(name, _)| !name.starts_with('_'))
                .map(|(name, value)| format!("{name}={value:?}"))
                .collect();
            fields.sort();
            fields.join(" ")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn aggregates_in_place_agree_with_the_general_route() {
    let home = TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(home.path().join("in_place.owl"), 64 << 20).unwrap());
    let executor = QueryExecutor::new_with_real_clock(store.clone());
    let schema = parse_oql_file(
        "schema owners { id: String }\n\
         schema pets { id: String, owner: Optional(Ref(owners)) as pets, \
         age: Optional(Integer), weight: Optional(Float), name: Optional(String) }",
    )
    .unwrap();
    let report = execute_oql_file(&schema, &executor).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    for number in 0..40 {
        run(&executor, &format!(r#"owners.insert {{ id: "o{number:02}" }}"#));
    }
    // Owners 0 to 4 have no pet; some values are null and some absent.
    for number in 0..300 {
        let owner = 5 + number % 35;
        let age = match number % 7 {
            0 => "age: null,".to_string(),
            1 => String::new(),
            _ => format!("age: {},", number % 23),
        };
        run(
            &executor,
            &format!(
                r#"pets.insert {{ id: "p{number:03}", owner: "o{owner:02}", {age} weight: {}.1, name: "n{}" }}"#,
                number % 13,
                number * 37 % 101,
            ),
        );
    }

    let queries: Vec<String> = [
        "sum(.age)", "avg(.age)", "min(.age)", "max(.age)", "sum(.weight)", "avg(.weight)",
        "min(.name)", "max(.name)",
    ]
    .iter()
    .map(|of| format!("owners.sort {{ .id.asc }}.select {{ id, value: .pets.{of} }}"))
    .collect();
    let check = |executor: &QueryExecutor<RustStore>| {
        for query in &queries {
            let before = reductions_in_place_run();
            let in_place = run(executor, query);
            assert!(reductions_in_place_run() > before, "not taken in place: {query}");
            set_column_aggregation(false);
            let general = run(executor, query);
            set_column_aggregation(true);
            assert_eq!(in_place, general, "{query}");
        }
    };
    check(&executor);
    store.checkpoint().unwrap();
    check(&executor);
    run(&executor, r#"pets.where { .age > 15 }.delete"#);
    run(&executor, r#"pets.where { .id == "p002" }.update { owner: "o01", age: 99 }"#);
    check(&executor);
    store.compact().unwrap();
    check(&executor);
}
