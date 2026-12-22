//! A filter on a field of an object a row holds gives the same rows with an
//! index on that field and without one, and beside other filters.

use owl_db::storage::RustStore;
use owl_db::{execute_oql_file, parse_oql, parse_oql_file, QueryExecutor, Value};
use std::sync::Arc;
use tempfile::TempDir;

fn check(indexes: &str) {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("test.owl");
    let store = Arc::new(RustStore::new(path.to_str().unwrap(), 10 * 1024 * 1024).unwrap());
    let executor = QueryExecutor::new_with_real_clock(store);
    let script = format!(
        r#"
        schema teams {{ id: String, region: String }}
        schema people {{ id: String, team: Ref(teams), level: Integer, meta: Object{indexes} }}
        teams.insert [ {{ id: "north", region: "n" }}, {{ id: "south", region: "s" }} ]
        people.insert [
            {{ id: "a", team: "north", level: 1, meta: {{ country: "NG" }} }},
            {{ id: "b", team: "south", level: 2, meta: {{ country: "NG" }} }},
            {{ id: "c", team: "north", level: 2, meta: {{ country: "GH" }} }}
        ]
        "#
    );
    let loaded = execute_oql_file(&parse_oql_file(&script).unwrap(), &executor).unwrap();
    assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
    let rows = |query: &str| {
        executor
            .execute_query(&parse_oql(query).unwrap())
            .unwrap_or_else(|error| panic!("[{indexes}] {query}: {error}"))
    };

    for (filter, expected) in [
        (".meta.country == \"NG\"", vec!["a", "b"]),
        (".team.region == \"n\" && .meta.country == \"NG\"", vec!["a"]),
        (".level == 2 && .meta.country == \"NG\"", vec!["b"]),
        (".level == 2 || .meta.country == \"NG\"", vec!["a", "b", "c"]),
        (".meta.country > \"GH\"", vec!["a", "b"]),
    ] {
        for (tail, wanted) in [
            ("", expected.clone()),
            (".sort { .level.desc, .id.asc }.limit(1)", vec![*["b", "c", "a"].iter().find(|id| expected.contains(id)).unwrap()]),
            (".limit(1)", expected[..1].to_vec()),
        ] {
            let query = format!("people.where {{ {filter} }}{tail}");
            let found = rows(&query).iter().map(|row| row.id.clone()).collect::<Vec<_>>();
            assert_eq!(found, wanted, "[{indexes}] {query}");
        }
        rows(&format!("people.where {{ {filter} }}.explain()"));
    }
    if indexes.contains("meta.country") {
        let explained = rows("people.where { .meta.country == \"NG\" }.explain()");
        assert_eq!(explained[0].get_field("uses_index"), Some(&Value::Boolean(true)));
    }
}

#[test]
fn a_filter_on_a_field_of_an_object_needs_no_index() {
    check("");
    check(", index(.level)");
}

#[test]
fn an_index_on_a_field_of_an_object_serves_its_filter() {
    check(", index(.meta.country)");
    check(", index(.meta.country), index(.level)");
}
