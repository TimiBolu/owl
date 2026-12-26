//! A sort with a limit over a whole collection may be read from the end of an
//! index. What it gives is what sorting every row gives.

use owl_db::executor::index_tops_read;
use owl_db::storage::RustStore;
use owl_db::{execute_oql_file, parse_oql, parse_oql_file, QueryExecutor};
use std::sync::Arc;
use tempfile::TempDir;

const SCHEMA: &str = "id: String, level: Optional(Integer), score: Optional(Float), \
    name: Optional(String), at: Optional(DateTime), flag: Boolean, team: Integer";

const INDEXES: &str = ", index(.level), index(.score), index(.name), index(.at), \
    index(.flag), index(.team, .level)";

fn rows() -> String {
    (0..80)
        .map(|n| {
            let or_null = |skip: usize, value: String| {
                if n % skip == 0 { "null".to_string() } else { value }
            };
            format!(
                "{{ id: \"p{:02}\", level: {}, score: {}, name: {}, at: {}, flag: {}, team: {} }}",
                (n * 37) % 80,
                or_null(11, (n % 7).to_string()),
                or_null(9, format!("{}.5", (n * 13) % 23)),
                or_null(8, format!("\"n{}\"", (n * 7) % 31)),
                or_null(13, format!("\"2026-01-{:02}T0{}:00:00Z\"", 1 + n % 28, n % 3)),
                n % 3 == 0,
                n % 4,
            )
        })
        .collect::<Vec<_>>()
        .join(",\n")
}

fn queries() -> Vec<String> {
    let sorts = [
        ".level.asc",
        ".level.desc, .id.asc",
        ".level.asc, .name.desc",
        ".score.asc, .id.asc",
        ".score.desc",
        ".name.asc, .id.asc",
        ".name.desc, .level.asc",
        ".at.asc, .id.asc",
        ".at.desc",
        ".flag.asc, .id.desc",
        ".team.desc, .id.asc",
        ".id.desc",
    ];
    let pages = [
        ".limit(1)",
        ".limit(7)",
        ".limit(200)",
        ".offset(0).limit(3)",
        ".offset(5).limit(10)",
        ".offset(41).limit(9)",
        ".offset(78).limit(5)",
        ".offset(80).limit(5)",
        ".offset(500).limit(5)",
    ];
    let mut queries = Vec::new();
    for sort in sorts {
        for page in pages {
            queries.push(format!("p.sort {{ {sort} }}{page}"));
        }
        queries.push(format!("p.sort {{ {sort} }}.limit(5).select {{ id, level }}"));
        queries.push(format!("p.sort {{ {sort} }}.offset(3).limit(5).select {{ name }}"));
    }
    queries
}

/// The rows of each query, and how many were read from an index.
fn answers(indexes: &str, extra: &str) -> (Vec<Vec<String>>, u64) {
    let directory = TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(directory.path().join("test.owl"), 16 << 20).unwrap());
    let executor = QueryExecutor::new_with_real_clock(store);
    let script = format!(
        "schema p {{ {SCHEMA}{indexes} }}\np.insert [ {} ]\n{extra}",
        rows()
    );
    let loaded = execute_oql_file(&parse_oql_file(&script).unwrap(), &executor).unwrap();
    assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
    let before = index_tops_read();
    let answers = queries()
        .iter()
        .map(|query| {
            executor
                .execute_query(&parse_oql(query).unwrap())
                .unwrap_or_else(|error| panic!("[{indexes}] {query}: {error}"))
                .iter()
                .map(|row| format!("{:?}", row.fields.iter().collect::<Vec<_>>()))
                .collect()
        })
        .collect();
    (answers, index_tops_read() - before)
}

#[test]
fn a_page_read_from_an_index_is_the_page_of_a_full_sort() {
    for extra in [
        "",
        r#"p.where { .team == 1 }.delete()"#,
        r#"p.where { .team == 2 }.update { level: 3, name: null }"#,
    ] {
        let (plain, none) = answers("", extra);
        let (indexed, read) = answers(INDEXES, extra);
        assert_eq!(none, 0);
        assert!(read > 100, "only {read} pages were read from an index");
        for ((query, plain), indexed) in queries().iter().zip(plain).zip(indexed) {
            assert_eq!(indexed, plain, "{query} after `{extra}`");
        }
    }
}
