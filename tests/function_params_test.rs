//! A function body may read the query's `$name` parameters.

use owl_db::storage::RustStore;
use owl_db::{bind_parameters, execute_oql_file, parse_oql, parse_oql_file, QueryExecutor, Value};
use std::collections::HashMap;
use std::sync::Arc;
use tempfile::TempDir;

const SETUP: &str = r#"
    schema things { id: String, name: String, org: String }
    things.insert [ { id: "1", name: "x", org: "a" }, { id: "2", name: "y", org: "b" } ]
    fn mine(t: things) { t.org == $org }
"#;

#[test]
fn a_function_reads_a_query_parameter() {
    let directory = TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(directory.path().join("db.owl"), 16 << 20).unwrap());
    let executor = QueryExecutor::new_with_real_clock(store);
    let report = execute_oql_file(&parse_oql_file(SETUP).unwrap(), &executor).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let query = parse_oql(r#"things.where { .mine() }"#).unwrap();
    let bound = bind_parameters(
        &query,
        &HashMap::from([("org".to_string(), Value::String("a".into()))]),
    )
    .unwrap();
    let rows = executor.execute_query(&bound).unwrap();
    assert_eq!(rows.len(), 1);
}
