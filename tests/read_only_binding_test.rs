//! While a thread is bound to read only, as the server is for a statement
//! that must change nothing, no write it tries takes effect.

use owl_db::storage::{DocumentStore, RustStore};
use owl_db::{execute_oql_file, parse_oql_file, QueryExecutor};
use std::sync::Arc;
use tempfile::TempDir;

fn run(store: &Arc<RustStore>, source: &str) -> Result<(), String> {
    let file = parse_oql_file(source).unwrap_or_else(|error| panic!("{error}\n{source}"));
    let report = execute_oql_file(&file, &QueryExecutor::new_with_real_clock(store.clone()))
        .map_err(|error| error.to_string())?;
    match report.errors.is_empty() {
        true => Ok(()),
        false => Err(format!("{:?}", report.errors)),
    }
}

fn held(store: &Arc<RustStore>) -> String {
    let mut rows = store.scan_documents("accounts").unwrap();
    rows.sort_by(|a, b| a.id.cmp(&b.id));
    format!(
        "{rows:?} {:?}",
        store.list_scalar_indexes(None).unwrap()
    )
}

#[test]
fn no_write_takes_effect_while_a_thread_only_reads() {
    let directory = TempDir::new().unwrap();
    let open = |name: &str| {
        let store = Arc::new(RustStore::new(directory.path().join(name), 64 << 20).unwrap());
        run(
            &store,
            r#"schema accounts { id: String, balance: Integer, index(.balance) }
               accounts.insert [{ id: "a", balance: 1 }, { id: "b", balance: 2 }]"#,
        )
        .unwrap();
        store
    };
    let store = open("one.owl");
    let other = open("two.owl");
    let before = held(&store);
    let writes = [
        r#"accounts.insert [{ id: "c", balance: 3 }]"#,
        r#"accounts.where { .id == "a" }.update { balance: 9 }"#,
        r#"accounts.update { balance: .balance + 1 }"#,
        r#"accounts.where { .id == "b" }.delete"#,
        r#"schema notes { id: String }"#,
        r#"transaction { accounts.where { .id == "a" }.update { balance: 9 } }"#,
    ];

    let reading = store.bind_read_only();
    for write in writes {
        let refused = run(&store, write).expect_err(write);
        assert!(refused.contains("cannot write"), "{write}: {refused}");
        assert_eq!(held(&store), before, "{write}");
    }
    let definition = store.list_scalar_indexes(Some("accounts")).unwrap().remove(0);
    assert!(store
        .delete_scalar_index("accounts", &definition.name)
        .is_err());
    assert_eq!(held(&store), before);
    // Reading goes on, and another database takes writes as before.
    run(&store, "accounts.count()").unwrap();
    run(&other, r#"accounts.insert [{ id: "c", balance: 3 }]"#).unwrap();
    drop(reading);

    run(&store, r#"accounts.insert [{ id: "c", balance: 3 }]"#).unwrap();
    assert_eq!(store.scan_documents("accounts").unwrap().len(), 3);
}
