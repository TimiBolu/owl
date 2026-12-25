//! `sort { .id.asc }.limit(n)` reads rows in order of id and stops once it
//! has enough, listing only as many ids as it turns out to need. It has to
//! give the same rows whether they are in a column segment, deleted from
//! one or written since.

use owl_db::storage::RustStore;
use owl_db::{execute_oql_file, parse_oql, parse_oql_file, Document, QueryExecutor, Value};
use std::sync::Arc;
use tempfile::TempDir;

fn run(executor: &QueryExecutor<RustStore>, text: &str) -> Vec<Document> {
    executor.execute_query(&parse_oql(text).unwrap()).unwrap()
}

fn ids(rows: &[Document]) -> Vec<String> {
    rows.iter()
        .map(|row| match row.fields.get("id") {
            Some(Value::String(id)) => id.to_string(),
            _ => row.id.clone(),
        })
        .collect()
}

#[test]
fn the_first_rows_are_found_however_far_in_they_lie() {
    let home = TempDir::new().unwrap();
    let path = home.path().join("first.owl");
    let store = Arc::new(RustStore::new(&path, 64 << 20).unwrap());
    let executor = QueryExecutor::new_with_real_clock(store.clone());
    for number in 0..3_000 {
        run(
            &executor,
            &format!(r#"t.insert {{ id: "r{number:05}", n: {number} }}"#),
        );
    }
    store.checkpoint().unwrap();
    drop(executor);
    drop(store);
    let store = Arc::new(RustStore::new(&path, 64 << 20).unwrap());
    let executor = QueryExecutor::new_with_real_clock(store);

    let expected = |from: std::ops::Range<usize>| -> Vec<String> {
        from.map(|number| format!("r{number:05}")).collect()
    };
    let first = |text: &str| ids(&run(&executor, text));
    assert_eq!(first("t.sort { .id.asc }.limit(5)"), expected(0..5));
    // The rows that pass lie far past the first ids listed.
    assert_eq!(
        first("t.where { .n >= 2500 }.sort { .id.asc }.limit(3)"),
        expected(2500..2503)
    );
    assert_eq!(
        first("t.where { .n >= 2999 }.sort { .id.asc }.limit(10)"),
        expected(2999..3000)
    );

    run(&executor, r#"t.where { .n < 100 }.delete"#);
    run(&executor, r#"t.insert { id: "r00000a", n: -1 }"#);
    let mut with_newer = vec!["r00000a".to_string()];
    with_newer.extend(expected(100..104));
    assert_eq!(first("t.sort { .id.asc }.limit(5)"), with_newer);
}

/// A related row cut down to the fields read is still that row: its times are
/// when it was written, not when it was read.
#[test]
fn a_related_row_keeps_its_own_times() {
    let home = TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(home.path().join("times.owl"), 64 << 20).unwrap());
    let executor = QueryExecutor::new_with_real_clock(store);
    run(&executor, r#"owners.insert { id: "o" }"#);
    run(&executor, r#"pets.insert { id: "p", owners: "o" }"#);
    let written = run(&executor, r#"pets.select { at: ._created_at }"#)[0]
        .fields
        .get("at")
        .cloned()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(5));
    let related = run(&executor, r#"owners.select { at: .pets._created_at }"#)[0]
        .fields
        .get("at")
        .cloned()
        .unwrap();
    assert!(
        format!("{related:?}").contains(&format!("{written:?}")),
        "written {written:?}, read through the relationship {related:?}"
    );
}

/// A filter that asks about related rows is read the same way, even with
/// every row held: in order of id, until enough have passed.
#[test]
fn a_costly_filter_stops_once_enough_rows_pass() {
    let home = TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(home.path().join("nested.owl"), 64 << 20).unwrap());
    let executor = QueryExecutor::new_with_real_clock(store.clone());
    let schema = parse_oql_file(
        "schema owners { id: String, n: Integer }\nschema pets { owner: Ref(owners) as pets, age: Integer }",
    )
    .unwrap();
    let report = execute_oql_file(&schema, &executor).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    for number in 0..1_500 {
        run(&executor, &format!(r#"owners.insert {{ id: "o{number:05}", n: {number} }}"#));
    }
    // Owners 3, 10 and every one from 1200 have a pet older than themselves.
    for number in (0..1_500).filter(|number| [3, 10].contains(number) || *number >= 1_200) {
        run(
            &executor,
            &format!(r#"pets.insert {{ owner: "o{number:05}", age: {} }}"#, number + 1),
        );
    }
    let query = "owners.where { .pets.max(.age) > .n }.sort { .id.asc }";
    let named = |numbers: &[usize]| -> Vec<String> {
        numbers.iter().map(|number| format!("o{number:05}")).collect()
    };
    let check = || {
        assert_eq!(ids(&run(&executor, &format!("{query}.limit(4)"))), named(&[3, 10, 1200, 1201]));
        assert_eq!(ids(&run(&executor, &format!("{query}.offset(2).limit(2)"))), named(&[1200, 1201]));
        assert_eq!(ids(&run(&executor, &format!("{query}.limit(5000)"))).len(), 302);
    };
    check();
    store.checkpoint().unwrap();
    check();
    store.compact().unwrap();
    check();
}
