//! A value carried down a walk, `._path.budget.sum()`, is added to row by
//! row without any row holding the way to it. It has to give what keeping
//! the way gives.

use owl_db::executor::{set_walk_by_reference, walks_carried_run};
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
                .map(|(name, value)| format!("{name}={value:?}"))
                .collect();
            fields.sort();
            format!("{} {}", row.id, fields.join(" "))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn carried_values_agree_with_the_way_kept() {
    let home = TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(home.path().join("carried.owl"), 64 << 20).unwrap());
    let executor = QueryExecutor::new_with_real_clock(store.clone());
    let schema = parse_oql_file(
        "schema units { id: String, parent: Optional(Ref(units)) as children, \
         budget: Optional(Integer), share: Optional(Float), name: Optional(String) }",
    )
    .unwrap();
    let report = execute_oql_file(&schema, &executor).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    // Three trees of different depths; some values are null and some absent.
    for number in 0..120 {
        let parent = match number {
            0..3 => String::new(),
            _ => format!(r#"parent: "u{:03}","#, (number - 3) / 2 + number % 2),
        };
        let budget = match number % 11 {
            0 => "budget: null,".to_string(),
            1 => String::new(),
            _ => format!("budget: {},", number * 7 % 53),
        };
        run(
            &executor,
            &format!(
                r#"units.insert {{ id: "u{number:03}", {parent} {budget} share: {}.1, name: "n{}" }}"#,
                number % 9,
                number * 37 % 101,
            ),
        );
    }

    let asked = "select { id, name, depth: ._depth, n: ._path.count(), \
                 total: ._path.budget.sum(), mean: ._path.budget.avg(), \
                 least: ._path.budget.min(), most: ._path.budget.max(), \
                 parts: ._path.share.sum(), first: ._path.name.min() }";
    let queries = [
        format!("units.where {{ .parent == null }}.walk(.children).{asked}"),
        format!("units.where {{ .parent == null }}.walk(.children, 3).{asked}.sort {{ .total.desc, .id.asc }}.limit(7)"),
        format!(r#"units.where {{ .id == "u050" }}.walk(.parent).{asked}"#),
        format!("units.where {{ .budget > 40 }}.walk(.children).{asked}"),
    ];
    let check = || {
        for query in &queries {
            let before = walks_carried_run();
            let carried = run(&executor, query);
            assert!(walks_carried_run() > before, "not carried: {query}");
            assert!(!carried.is_empty(), "{query}");
            set_walk_by_reference(false);
            let kept = run(&executor, query);
            set_walk_by_reference(true);
            assert_eq!(carried, kept, "{query}");
        }
    };
    check();
    store.checkpoint().unwrap();
    check();
    run(&executor, r#"units.where { .id == "u007" }.update { budget: 1000 }"#);
    store.compact().unwrap();
    check();

    // What is not carried still answers: the way itself is asked for.
    let before = walks_carried_run();
    run(&executor, "units.where { .parent == null }.walk(.children).select { id, way: ._path.id }");
    run(&executor, "units.where { .parent == null }.walk(.children).select { id, parent }");
    assert_eq!(walks_carried_run(), before);
}
