//! Rows filtered on one field and sorted on an indexed one, cut to a few, are
//! the rows a database with no index gives.

use owl_db::storage::RustStore;
use owl_db::{execute_oql_file, parse_oql, parse_oql_file, QueryExecutor};
use std::sync::Arc;
use tempfile::TempDir;

fn answers(indexes: &str, queries: &[String]) -> Vec<Vec<String>> {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("test.owl");
    let store = Arc::new(RustStore::new(path.to_str().unwrap(), 10 * 1024 * 1024).unwrap());
    let executor = QueryExecutor::new_with_real_clock(store);
    let rows = (0..60)
        .map(|n| {
            let level = if n % 11 == 0 { "null".to_string() } else { (n % 7).to_string() };
            format!(
                "{{ id: \"p{n:02}\", level: {level}, kind: \"{}\", team: {}, meta: {{ country: \"{}\" }} }}",
                ["x", "y", "z"][n % 3],
                n % 4,
                ["NG", "GH"][n % 2],
            )
        })
        .collect::<Vec<_>>()
        .join(",\n");
    let script = format!(
        "schema p {{ id: String, level: Optional(Integer), kind: String, team: Integer, meta: Object{indexes} }}\n\
         p.insert [ {rows} ]"
    );
    let loaded = execute_oql_file(&parse_oql_file(&script).unwrap(), &executor).unwrap();
    assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
    queries
        .iter()
        .map(|query| {
            executor
                .execute_query(&parse_oql(query).unwrap())
                .unwrap_or_else(|error| panic!("[{indexes}] {query}: {error}"))
                .iter()
                .map(|row| row.id.clone())
                .collect()
        })
        .collect()
}

#[test]
fn a_filter_beside_a_sort_an_index_serves_gives_the_same_rows() {
    let filters = [
        ".kind == \"x\"",
        ".team == 2",
        ".kind == \"y\" && .team > 1",
        ".meta.country == \"NG\"",
        ".meta.country == \"GH\" && .kind == \"z\"",
        ".level > 2",
        ".level == 3 && .kind == \"x\"",
        ".kind == \"none\"",
        // Either of two, which reads a union of indexes, and a second filter
        // above it.
        ".level > 3 || .kind == \"x\"",
        ".team == 2 || .kind >= \"y\"",
        ".level > 3 || .kind == \"x\" }.where { .team > 1",
    ];
    let sorts = [
        ".level.desc, .id.asc",
        ".level.asc, .id.asc",
        ".level.desc",
        ".team.asc, .id.desc",
        ".kind.asc, .level.desc",
    ];
    let mut queries = Vec::new();
    for filter in filters {
        for sort in sorts {
            for limit in [1, 5, 100] {
                queries.push(format!("p.where {{ {filter} }}.sort {{ {sort} }}.limit({limit})"));
            }
        }
    }
    let plain = answers("", &queries);
    for indexes in [
        ", index(.level)",
        ", index(.level), index(.kind), index(.team)",
        ", index(.level, .team), index(.kind, .level), index(.team)",
        ", index(.level), index(.meta.country)",
    ] {
        for (query, (found, wanted)) in queries.iter().zip(answers(indexes, &queries).iter().zip(&plain)) {
            assert_eq!(found, wanted, "[{indexes}] {query}");
        }
    }
}
