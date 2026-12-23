//! A filter that requires `.id` to equal a literal reads that one row, and
//! answers as a filter over every row would.

use owl_db::storage::RustStore;
use owl_db::{execute_oql_file_quietly, parse_oql, parse_oql_file, QueryExecutor};
use std::sync::Arc;
use tempfile::TempDir;

fn people() -> (TempDir, Arc<RustStore>, QueryExecutor<RustStore>) {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("t.owl");
    let store = Arc::new(RustStore::new(path.to_str().unwrap(), 10 << 20).unwrap());
    let executor = QueryExecutor::new_with_real_clock(store.clone());
    let script = r#"
        schema p { id: String, level: Integer, team: String, index(.level) }
        p.insert [
          { id: "a", level: 1, team: "x" },
          { id: "b", level: 2, team: "y" },
          { id: "c", level: 3, team: "x" }
        ]
    "#;
    let report = execute_oql_file_quietly(&parse_oql_file(script).unwrap(), &executor).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    (directory, store, executor)
}

fn ids(executor: &QueryExecutor<RustStore>, query: &str) -> Vec<String> {
    executor
        .execute_query(&parse_oql(query).unwrap())
        .unwrap()
        .iter()
        .map(|row| row.id.clone())
        .collect()
}

#[test]
fn a_filter_on_the_id_answers_as_a_scan_would() {
    let (_directory, store, executor) = people();
    for checkpointed in [false, true] {
        if checkpointed {
            store.checkpoint().unwrap();
        }
        for (query, wanted) in [
            (r#"p.where { .id == "b" }"#, vec!["b"]),
            (r#"p.where { "b" == .id }"#, vec!["b"]),
            (r#"p.where { .id == "nobody" }"#, vec![]),
            (r#"p.where { .id == "b" && .team == "y" }"#, vec!["b"]),
            (r#"p.where { .id == "b" && .team == "x" }"#, vec![]),
            (r#"p.where { .level > 1 }.where { .id == "c" }"#, vec!["c"]),
            (r#"p.where { .level > 1 }.where { .id == "a" }"#, vec![]),
            (r#"p.where { .id == "a" && .id == "b" }"#, vec![]),
            (r#"p.where { .id == "b" }.limit(1)"#, vec!["b"]),
            (r#"p.where { .id == "b" }.sort { .level.desc }.limit(5)"#, vec!["b"]),
            (r#"p.where { .id == "b" || .level == 3 }"#, vec!["b", "c"]),
        ] {
            assert_eq!(ids(&executor, query), wanted, "{query}, checkpointed {checkpointed}");
        }
        let count = executor
            .execute_query(&parse_oql(r#"p.where { .id == "b" }.count()"#).unwrap())
            .unwrap();
        assert!(format!("{:?}", count[0].fields).contains("Integer(1)"), "{:?}", count[0].fields);
    }
}

#[test]
fn explain_says_the_row_is_read_by_its_id() {
    let (_directory, _store, executor) = people();
    let explain = |query: &str| {
        let rows = executor.execute_query(&parse_oql(query).unwrap()).unwrap();
        format!("{:?}", rows[0].fields)
    };
    let by_id = explain(r#"p.where { .id == "b" && .level == 2 }.explain()"#);
    assert!(by_id.contains("by its id"), "{by_id}");
    let either = explain(r#"p.where { .id == "b" || .level == 3 }.explain()"#);
    assert!(!either.contains("by its id"), "{either}");
}
