//! `select { name }` projects the row's field `name`. A script binding of the same name must not
//! replace it, though inside a block a local of that name is what the shorthand means.

use owl_db::storage::RustStore;
use owl_db::{execute_oql_file, parse_oql_file, QueryExecutor};
use std::sync::Arc;
use tempfile::TempDir;

fn run(source: &str) -> String {
    let directory = TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(directory.path().join("db.owl"), 16 << 20).unwrap());
    let executor = QueryExecutor::new_with_real_clock(store);
    let file = parse_oql_file(source).unwrap();
    let report = execute_oql_file(&file, &executor).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    format!("{:?}", report.results)
}

const THINGS: &str = r#"
    schema things { id: String, name: String }
    things.insert [ { id: "1", name: "x" }, { id: "2", name: "y" } ]
"#;

#[test]
fn a_script_binding_does_not_replace_a_selected_field() {
    let out = run(&format!(r#"{THINGS}
        name = "bound"
        things.select {{ name }}.where {{ .name == "x" }}
    "#));
    assert!(out.ends_with("Query(1)]"), "{out}");
}
