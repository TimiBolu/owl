//! Following references and counting a list's items give the same answers
//! once rows are kept as columns and read from them.

use owl_db::storage::RustStore;
use owl_db::{execute_oql_file, parse_oql, parse_oql_file, Document, QueryExecutor};
use std::path::Path;
use std::sync::Arc;
use tempfile::TempDir;

const SCHEMA: &str = r#"
schema teams { id: String, plan: String, lead: Ref(people)? }
schema people { id: String, team: Ref(teams), boss: Ref(people)?, level: Integer }
schema tasks {
  id: String,
  assignee: Ref(people)?,
  parent: Ref(tasks)?,
  state: String,
  log: List({ by: Ref(people), minutes: Integer, note: String }),
  index(.state)
}
"#;

const QUERIES: &[&str] = &[
    "tasks.where { .assignee.team.plan == \"big\" && .parent.state == \"done\" }.sort { .id.asc }.select { id }",
    "tasks.where { .state == \"open\" && .assignee.boss.level >= 3 }.sort { .id.asc }.select { id, who: .assignee.id }",
    "tasks.sort { .id.asc }.select { id, plan: .assignee.team.plan, up: .parent.parent.state, at: .assignee.created_at }",
    "tasks.where { .log.where { .minutes > 40 }.count() >= 2 }.sort { .id.asc }.select { id }",
    "tasks.sort { .id.asc }.select { id, long: .log.where { .minutes > 40 }.count(), any: .log.where { .note == \"n1\" }.exists() }",
    "tasks.sort { .id.asc }.select { id, mine: .log.where { .by == \"p1\" && .minutes > 0 }.count() }",
];

fn open(path: &Path) -> QueryExecutor<RustStore> {
    let store = Arc::new(RustStore::new(path, 64 << 20).unwrap());
    QueryExecutor::new_with_real_clock(store)
}

fn run(executor: &QueryExecutor<RustStore>, text: &str) -> Vec<Document> {
    executor
        .execute_query(&parse_oql(text).unwrap())
        .unwrap_or_else(|error| panic!("{text}: {error}"))
}

fn answers(executor: &QueryExecutor<RustStore>) -> Vec<Vec<String>> {
    QUERIES
        .iter()
        .map(|text| {
            run(executor, text)
                .iter()
                .map(|row| {
                    let mut fields: Vec<String> = row
                        .fields
                        .iter()
                        .map(|(name, value)| format!("{name}={value:?}"))
                        .collect();
                    fields.sort();
                    fields.join(" ")
                })
                .collect()
        })
        .collect()
}

#[test]
fn rows_kept_as_columns_answer_as_records_do() {
    let home = TempDir::new().unwrap();
    let path = home.path().join("db.owl");
    let executor = open(&path);
    execute_oql_file(&parse_oql_file(SCHEMA).unwrap(), &executor).unwrap();
    for team in 0..3 {
        let plan = ["big", "small", "big"][team];
        run(
            &executor,
            &format!(r#"teams.insert {{ id: "t{team}", plan: "{plan}" }}"#),
        );
    }
    for person in 0..8 {
        let boss = match person {
            0 => "null".to_string(),
            _ => format!("\"p{}\"", person / 2),
        };
        run(
            &executor,
            &format!(
                r#"people.insert {{ id: "p{person}", team: "t{}", boss: {boss}, level: {} }}"#,
                person % 3,
                person % 5
            ),
        );
    }
    for task in 0..60 {
        let assignee = if task % 7 == 0 {
            "null".to_string()
        } else {
            format!("\"p{}\"", task % 8)
        };
        let parent = if task % 4 == 0 {
            "null".to_string()
        } else {
            format!("\"k{:02}\"", task / 2)
        };
        let state = if task % 3 == 0 { "done" } else { "open" };
        let log: Vec<String> = (0..task % 5)
            .map(|entry| {
                format!(
                    r#"{{ by: "p{}", minutes: {}, note: "n{entry}" }}"#,
                    entry % 8,
                    (task * 13 + entry * 29) % 90
                )
            })
            .collect();
        run(
            &executor,
            &format!(
                r#"tasks.insert {{ id: "k{task:02}", assignee: {assignee}, parent: {parent}, state: "{state}", log: [{}] }}"#,
                log.join(", ")
            ),
        );
    }
    let written = answers(&executor);
    assert!(written.iter().all(|rows| !rows.is_empty()), "{written:?}");

    executor.store().checkpoint().unwrap();
    assert_eq!(answers(&executor), written, "checkpointed");
    drop(executor);
    assert_eq!(answers(&open(&path)), written, "reopened");
}
