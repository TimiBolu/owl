//! `variance` and `stddev` of a group's field, folded from columns, give
//! what evaluating their definitions gives, to the last bit.

use owl_db::executor::{column_folds_run, set_column_aggregation};
use owl_db::storage::RustStore;
use owl_db::{execute_oql_file, parse_oql, parse_oql_file, QueryExecutor};
use std::sync::Arc;
use tempfile::TempDir;

fn run(executor: &QueryExecutor<RustStore>, source: &str) {
    let report = execute_oql_file(&parse_oql_file(source).unwrap(), executor).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
}

#[test]
fn folded_statistics_agree_with_their_definitions() {
    let directory = TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(directory.path().join("stats.owl"), 64 << 20).unwrap());
    let executor = QueryExecutor::new_with_real_clock(store);
    let rows: Vec<String> = (0..400u64)
        .map(|n| {
            // Some groups of one row and of two; some values null or left out.
            let group = if n < 3 { n } else { 3 + n % 7 };
            let score = match n % 11 {
                0 => ", score: null".to_string(),
                1 => String::new(),
                _ => format!(", score: {}.{:03}", (n * 7919) % 1000, (n * 31) % 997),
            };
            format!("{{ id: \"r{n:03}\", team: {group}, age: {}{score} }}", (n * 37) % 90)
        })
        .collect();
    run(
        &executor,
        &format!(
            "schema rows {{ id: String, team: Integer, age: Integer, score: Float? }}\nrows.insert [{}]",
            rows.join(",")
        ),
    );
    let answer = |query: &str| format!("{:?}", executor.execute_query(&parse_oql(query).unwrap()).unwrap().iter().map(|row| {
        let mut fields: Vec<_> = row.fields.iter().filter(|(name, _)| !name.starts_with('_')).collect();
        fields.sort_by(|left, right| left.0.cmp(right.0));
        format!("{fields:?}")
    }).collect::<Vec<_>>());
    let compare = |query: &str, folded: bool| {
        set_column_aggregation(false);
        let evaluated = answer(query);
        set_column_aggregation(true);
        let before = column_folds_run();
        assert_eq!(answer(query), evaluated, "{query}");
        assert_eq!(column_folds_run() > before, folded, "{query}");
    };
    let queries = [
        "rows.group_by { .team }.select { team, a: variance(.score), b: stddev(.score), c: .score.variance_pop(), d: .score.stddev_pop(), n: count() }.sort { .team.asc }",
        "rows.group_by { .team }.select { team, a: variance(.age), b: stddev_pop(.age) }",
        "rows.where { .age > 20 }.group_by { .team }.having { variance(.age) > 500 }.select { team, m: avg(.age) }",
        "rows.where { .age > 500 }.group_by { .team }.select { team, a: variance(.age) }",
    ];
    for query in queries {
        compare(query, true);
    }
    // A `variance` of the user's own is theirs.
    run(&executor, "fn variance(values) { values.count() }");
    compare("rows.group_by { .team }.select { team, a: variance(.age) }", false);
}
