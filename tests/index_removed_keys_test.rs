//! An index reads the rows a checkpoint holds with the changes since laid
//! over them. Keys removed since are passed over as a read reaches them,
//! and a page stays full and in order however many of them lie in its way.

use owl_db::storage::{AutoCheckpointPolicy, RustStore};
use owl_db::{execute_oql_file, parse_oql, parse_oql_file, QueryExecutor, Value};
use std::sync::Arc;
use tempfile::TempDir;

const ROWS: usize = 2_000;

fn script(store: &Arc<RustStore>, source: &str) {
    let file = parse_oql_file(source).unwrap_or_else(|error| panic!("{error}\n{source}"));
    let report = execute_oql_file(&file, &QueryExecutor::new_with_real_clock(store.clone())).unwrap();
    assert!(report.errors.is_empty(), "{:?}\n{source}", report.errors);
}

fn ids(store: &Arc<RustStore>, query: &str) -> Vec<String> {
    QueryExecutor::new_with_real_clock(store.clone())
        .execute_query(&parse_oql(query).unwrap())
        .unwrap()
        .iter()
        .map(|row| match row.fields.get("id") {
            Some(Value::String(id)) => id.to_string(),
            _ => row.id.clone(),
        })
        .collect()
}

#[test]
fn pages_stay_full_when_keys_have_been_removed() {
    let home = TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(home.path().join("keys.owl"), 256 << 20).unwrap());
    store.configure_auto_checkpoint(AutoCheckpointPolicy::disabled()).unwrap();
    script(
        &store,
        "schema rows { id: String, state: String, at: Integer, bucket: Integer, \
         index(.state, .at), index(.bucket) }",
    );
    // `bucket` has few values, so each of its keys lists many rows.
    let inserted: Vec<String> = (0..ROWS)
        .map(|n| format!("{{ id: \"r{n:05}\", state: \"live\", at: {n}, bucket: {} }}", n / 50))
        .collect();
    script(&store, &format!("rows.insert [{}]", inserted.join(", ")));
    store.checkpoint().unwrap();

    // What is left in "live" and in which bucket, kept beside the database.
    let mut left: Vec<(usize, usize)> = (0..ROWS).map(|n| (n, n / 50)).collect();
    // From the newest end, then the oldest, then the middle, then whole
    // buckets, so that removed keys stand at both ends of a read.
    let removals: [(usize, usize); 5] =
        [(1_999, 1_700), (0, 120), (900, 1_100), (1_600, 1_699), (150, 151)];
    for (from, to) in removals {
        let (low, high) = (from.min(to), from.max(to));
        for n in low..=high {
            script(
                &store,
                &format!("rows.where {{ .id == \"r{n:05}\" }}.update {{ state: \"gone\", bucket: -1 }}"),
            );
        }
        left.retain(|(n, _)| !(low..=high).contains(n));
        let name = |rows: &mut dyn Iterator<Item = &(usize, usize)>| -> Vec<String> {
            rows.map(|(n, _)| format!("r{n:05}")).collect()
        };
        for limit in [1, 7, 60, 400] {
            let newest = format!(
                "rows.where {{ .state == \"live\" }}.sort {{ .at.desc, .id.asc }}.limit({limit})"
            );
            assert_eq!(ids(&store, &newest), name(&mut left.iter().rev().take(limit)), "{newest}");
            let oldest = format!(
                "rows.where {{ .state == \"live\" }}.sort {{ .at.asc, .id.asc }}.limit({limit})"
            );
            assert_eq!(ids(&store, &oldest), name(&mut left.iter().take(limit)), "{oldest}");
        }
        for bucket in [0, 2, 3, 22, 33, 39] {
            let query = format!("rows.where {{ .bucket == {bucket} }}.sort {{ .id.asc }}");
            let expected = name(&mut left.iter().filter(|(_, held)| *held == bucket));
            assert_eq!(ids(&store, &query), expected, "{query}");
        }
        let ranged = "rows.where { .bucket >= 0 && .bucket < 5 }.sort { .id.asc }";
        assert_eq!(ids(&store, ranged), name(&mut left.iter().filter(|(_, b)| *b < 5)), "{ranged}");
    }
}
