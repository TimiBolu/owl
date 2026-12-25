//! Rows of one batch that name their fields differently each keep their own.

use owl_db::storage::RustStore;
use owl_db::{execute_oql_file, parse_oql, parse_oql_file, QueryExecutor};
use std::sync::Arc;
use tempfile::TempDir;

#[test]
fn rows_of_a_batch_keep_their_own_fields() {
    let directory = TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(directory.path().join("layout.owl"), 64 << 20).unwrap());
    let file = parse_oql_file(
        "items.insert [\
         { id: \"a\", first: 1, second: 2 },\
         { id: \"b\", first: 3, second: 4 },\
         { id: \"c\", second: 5, first: 6 },\
         { id: \"d\", first: 7 },\
         { id: \"e\", first: 8, second: 9 },\
         { id: \"f\", third: 10, second: 11 }]",
    )
    .unwrap();
    let executor = QueryExecutor::new_with_real_clock(store);
    let report = execute_oql_file(&file, &executor).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let rows = executor
        .execute_query(&parse_oql("items.sort { .id.asc }").unwrap())
        .unwrap();
    let found: Vec<_> = rows
        .iter()
        .map(|row| {
            let mut fields: Vec<_> = row
                .fields
                .iter()
                .filter(|(name, _)| ["first", "second", "third"].contains(&name.as_str()))
                .map(|(name, value)| format!("{name}={value:?}"))
                .collect();
            fields.sort();
            (row.id.to_string(), fields.join(" ").replace("Integer(", "").replace(')', ""))
        })
        .collect();
    let expected = [
        ("a", "first=1 second=2"),
        ("b", "first=3 second=4"),
        ("c", "first=6 second=5"),
        ("d", "first=7"),
        ("e", "first=8 second=9"),
        ("f", "second=11 third=10"),
    ];
    assert_eq!(
        found,
        expected.map(|(id, fields)| (id.to_string(), fields.to_string()))
    );
}
