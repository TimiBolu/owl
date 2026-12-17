//! A script binding is a name for a value. It must not stand in for a row's
//! field of the same name: `.name` always reads the row, and only a bare
//! `name` can mean the binding.

use owl_db::storage::RustStore;
use owl_db::{execute_oql_file, parse_oql_file, QueryExecutor, StatementResult};
use std::sync::Arc;
use tempfile::TempDir;

/// How many rows each query in the script returned.
fn counts(source: &str) -> Vec<usize> {
    let directory = TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(directory.path().join("db.owl"), 16 << 20).unwrap());
    let executor = QueryExecutor::new_with_real_clock(store);
    let file = parse_oql_file(source).unwrap();
    let report = execute_oql_file(&file, &executor).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    report
        .results
        .iter()
        .filter_map(|result| match result {
            StatementResult::Query(rows) => Some(*rows),
            _ => None,
        })
        .skip(1) // the insert
        .collect()
}

const THINGS: &str = r#"
    schema things { id: String, name: String }
    things.insert [ { id: "1", name: "x" }, { id: "2", name: "y" } ]
"#;

#[test]
fn a_binding_named_like_a_field_does_not_replace_the_dotted_field() {
    let source = format!(
        r#"{THINGS}
        name = "x"
        things.where {{ .name == "x" }}
        things.where {{ .name == "y" }}
        things.where {{ .name == name }}
        "#
    );
    assert_eq!(counts(&source), vec![1, 1, 1]);
}

#[test]
fn a_parameter_style_use_of_the_binding_still_works() {
    let source = format!(
        r#"{THINGS}
        name = "x"
        things.where {{ .name == $name }}
        "#
    );
    assert_eq!(counts(&source), vec![1]);
}
