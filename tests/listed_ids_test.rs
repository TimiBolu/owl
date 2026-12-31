//! A filter that lists the ids of its rows looks them up, and answers as a
//! filter over every row would.

use owl_db::storage::RustStore;
use owl_db::{bind_parameters, execute_oql_file_quietly, parse_oql, parse_oql_file, QueryExecutor, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tempfile::TempDir;

type Executor = QueryExecutor<RustStore>;

fn script(executor: &Executor, source: &str) {
    let report = execute_oql_file_quietly(&parse_oql_file(source).unwrap(), executor).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
}

fn store() -> (TempDir, Arc<RustStore>, Executor) {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("t.owl");
    let store = Arc::new(RustStore::new(path.to_str().unwrap(), 10 << 20).unwrap());
    let executor = QueryExecutor::new_with_real_clock(store.clone());
    script(
        &executor,
        r#"
        schema teams { id: String, name: String }
        schema p { id: String, level: Integer, team: Ref(teams) as members, boss: Ref(p)? as led, index(.level) }
        teams.insert [{ id: "x", name: "X" }, { id: "y", name: "Y" }]
        "#,
    );
    let rows: Vec<String> = (0..60)
        .map(|at| {
            format!(r#"{{ id: "{at:02}", level: {}, team: "{}" }}"#, at % 7, if at % 3 == 0 { "x" } else { "y" })
        })
        .collect();
    script(&executor, &format!("p.insert [{}]", rows.join(", ")));
    // Some have a boss and most have none.
    for (boss, led) in [("07", "08"), ("07", "11"), ("04", "12"), ("04", "55"), ("20", "03")] {
        script(&executor, &format!(r#"p.where {{ .id == "{led}" }}.update {{ boss: "{boss}" }}"#));
    }
    (directory, store, executor)
}

/// The rows of an answer with their fields, in order, or the error.
fn answer(executor: &Executor, query: &str) -> Result<Vec<String>, String> {
    let query = parse_oql(query).unwrap_or_else(|error| panic!("{query}: {error}"));
    let rows = executor.execute_query(&query).map_err(|error| error.to_string())?;
    Ok(rows
        .iter()
        .map(|row| {
            let mut fields: Vec<_> = row.fields.iter().map(|(name, value)| format!("{name}={value:?}")).collect();
            fields.sort();
            format!("{} {}", row.id, fields.join(" "))
        })
        .collect())
}

const LISTS: &[&str] = &[
    r#".id in ["07", "03", "55"]"#,
    r#".id in ["07", "07", "nobody", "03"]"#,
    r#".id in []"#,
    r#".id in ["nobody"]"#,
    r#".id in [null, "07", true]"#,
    r#".id in [7, "08"]"#,
    r#".id in [7.0, "08"]"#,
    r#".id == "07" || .id == "03""#,
    r#""07" == .id || .id in ["11", "12"]"#,
    r#".id == "07" || .level == 3"#,
    // Ids that a query gives.
    r#".id in p.where { .level == 3 }.id"#,
    r#".id in p.where { .level == 99 }.id"#,
    r#".id in p.where { .level == 3 }"#,
    r#".id in p.where { .level == 3 }.level"#,
    r#".id in p.where { .team == "x" }.boss"#,
    r#".id in p.where { .boss == "07" || .boss == "04" }.boss"#,
    r#".id in p.boss"#,
    r#".id in p.where { .level == 3 }.sort { .id desc }.limit(3).id"#,
    r#".id in p.where { .level == 3 }.id || .id == "07""#,
    r#".id in teams.id"#,
    // Lists on a reference, and rows of a query.
    r#".team in ["x"]"#,
    r#".team in ["y", "x", "nobody"]"#,
    r#".team in []"#,
    r#".team in ["x", 7]"#,
    r#".team.id in ["x"]"#,
    r#".team == "x" || .team == "y""#,
    r#""x" == .team || .team in ["nobody"]"#,
    r#".team in teams.where { .name == "X" }"#,
    r#".team in teams.where { .name == "X" }.id"#,
    r#".team in teams.where { .name == "Z" }"#,
    r#".boss in ["07", "04"]"#,
    r#".boss in ["07", null]"#,
    r#".boss == "07" || .boss == null"#,
    r#".boss in p.boss"#,
    r#".boss in p.where { .level == 0 }"#,
    r#".boss in p.where { .boss == "20" }"#,
    r#".boss.id in ["07", "20"]"#,
    r#".boss in ["07"] && .id in ["08", "12"]"#,
    r#".boss in ["07"] || .level == 3"#,
    r#".boss.boss in ["20"]"#,
];

/// `query`, with `LIST` for each list, must answer as it does when the list
/// is written so that it cannot be looked up.
fn same_as_a_scan(executor: &Executor, when: &str) {
    for list in LISTS {
        for query in [
            "p.where { LIST }",
            "p.where { LIST }.count()",
            "p.where { LIST }.limit(2)",
            "p.where { LIST }.offset(1).limit(1).select { id }",
            "p.where { LIST }.first()",
            "p.where { LIST }.sort { .level desc }.select { id, level }",
            "p.where { LIST }.sort { .id desc }.limit(2)",
            "p.where { LIST }.select { id, team: .team.name }",
            "p.where { LIST }.sum(.level)",
            "p.where { LIST }.group_by { .team }.select { team, n: count() }.sort { .n }",
            "p.where { (LIST) && .level > 2 }",
            "p.where { .level > 2 && (LIST) }",
            "p.where { .level > 2 }.where { LIST }",
            r#"p.where { .team == "x" && (LIST) }"#,
            r#"p.where { (LIST) && .id in ["03", "11"] }"#,
            r#"p.where { (LIST) && .id == "07" }"#,
            r#"p.where { LIST }.team.name"#,
            r#"teams.where { .id == "x" }.members.where { LIST }.select { id }"#,
            r#"teams.select { id, n: .members.where { LIST }.count() }"#,
        ] {
            let looked_up = query.replace("LIST", list);
            let scanned = query.replace("LIST", &format!("!(!({list}))"));
            assert_eq!(answer(executor, &looked_up), answer(executor, &scanned), "{looked_up}, {when}");
        }
    }
}

#[test]
fn listed_ids_answer_as_a_scan_would() {
    let (_directory, store, executor) = store();
    same_as_a_scan(&executor, "just written");
    store.checkpoint().unwrap();
    same_as_a_scan(&executor, "after a checkpoint");
    script(&executor, r#"p.where { .id == "07" }.update { level: 5 }
p.where { .id == "03" }.delete()"#);
    same_as_a_scan(&executor, "changed since the checkpoint");
    assert_eq!(answer(&executor, r#"p.where { .id in ["07", "03", "07"] }.select { id }"#).unwrap().len(), 1);
}

#[test]
fn whole_numbers_as_ids_are_looked_up_as_numbers() {
    let (_directory, _store, executor) = store();
    script(&executor, "schema n {\n id: Integer,\n v: String\n}\nn.insert [{ id: 1, v: \"a\" }, { id: 5, v: \"b\" }, { id: 12, v: \"c\" }]");
    for list in [".id in [5, 1]", ".id in [\"5\", 1]", ".id in [\"5\", 5]", ".id in [5.0, 12]", ".id == 5 || .id == 12"] {
        assert_eq!(
            answer(&executor, &format!("n.where {{ {list} }}")),
            answer(&executor, &format!("n.where {{ !(!({list})) }}")),
            "{list}"
        );
    }
}

#[test]
fn a_transaction_sees_what_it_has_written() {
    let (_directory, store, executor) = store();
    store.checkpoint().unwrap();
    let transaction = store.begin_transaction().unwrap();
    {
        let _bound = store.bind_transaction(transaction).unwrap();
        for change in [
            r#"p.insert { id: "99", level: 9, team: "x" }"#,
            r#"p.where { .id == "07" }.update { level: 8 }"#,
            r#"p.where { .id == "11" }.delete()"#,
        ] {
            executor.execute_query(&parse_oql(change).unwrap()).unwrap();
        }
        same_as_a_scan(&executor, "in a transaction");
        let own = answer(&executor, r#"p.where { .id in ["99", "11", "07"] }.select { level }"#).unwrap();
        assert_eq!(own, answer(&executor, "p.where { .level > 7 }.sort { .id }.select { level }").unwrap());
        assert_eq!(own.len(), 2);
    }
    store.rollback_transaction(transaction).unwrap();
    assert_eq!(answer(&executor, r#"p.where { .id in ["99", "11", "07"] }"#).unwrap().len(), 2);
}

#[test]
fn listed_rows_and_only_they_are_changed() {
    let (_directory, _store, executor) = store();
    script(&executor, r#"p.where { .id in ["01", "02", "gone"] }.update { level: 77 }"#);
    assert_eq!(answer(&executor, "p.where { .level == 77 }.select { id }").unwrap().len(), 2);
    script(&executor, r#"p.where { .id in ["01", "05", "05"] && .level < 50 }.delete()"#);
    assert_eq!(answer(&executor, "p.select { id }").unwrap().len(), 59);
    assert!(answer(&executor, r#"p.where { .id == "05" }"#).unwrap().is_empty());
}

#[test]
fn a_bound_or_named_list_is_looked_up() {
    let (_directory, _store, executor) = store();
    let wanted = answer(&executor, r#"p.where { .id in ["07", "03"] }"#).unwrap();
    assert_eq!(wanted.len(), 2);
    let text = |id: &str| Value::String(id.to_string().into());
    let list = [("ids".to_string(), Value::List(vec![text("07"), text("03")]))].into();
    let query = bind_parameters(&parse_oql("p.where { .id in $ids }").unwrap(), &list).unwrap();
    let rows = executor.execute_query(&query).unwrap();
    assert_eq!(rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(), ["03", "07"]);
    let explained = bind_parameters(&parse_oql("p.where { .id in $ids }.explain()").unwrap(), &list).unwrap();
    let plan = format!("{:?}", executor.execute_query(&explained).unwrap()[0].fields);
    assert!(plan.contains("by the 2 ids listed"), "{plan}");
    let scanned = executor.execute_query(&parse_oql(r#"p.where { .id == "07" || .level == 3 }.explain()"#).unwrap());
    let plan = format!("{:?}", scanned.unwrap()[0].fields);
    assert!(!plan.contains("ids listed"), "{plan}");
}

#[test]
fn ids_a_query_gives_are_looked_up() {
    let (_directory, _store, executor) = store();
    let plan = |query: &str| format!("{:?}", executor.execute_query(&parse_oql(query).unwrap()).unwrap()[0].fields);
    let looked_up = plan(r#"p.where { .id in p.where { .level == 3 }.boss }.explain()"#);
    assert!(looked_up.contains("by the ids a query gives"), "{looked_up}");
    // This one asks something else for each row.
    let correlated = plan(r#"p.where { .id in teams.where { .name == p.level }.id }.explain()"#);
    assert!(!correlated.contains("by the ids a query gives"), "{correlated}");
}

#[test]
fn rows_found_by_a_query_or_a_reference_are_changed() {
    let (_directory, _store, executor) = store();
    script(&executor, r#"p.where { .boss in ["07", "20"] }.update { level: 77 }"#);
    assert_eq!(answer(&executor, "p.where { .level == 77 }.select { id }").unwrap().len(), 3);
    script(&executor, r#"p.where { .id in p.where { .level == 77 }.id }.delete()"#);
    assert_eq!(answer(&executor, "p.select { id }").unwrap().len(), 57);
}

/// One row goes back and forth between two teams. A reader that looked the
/// teams up one after the other could see it in both, or in neither.
#[test]
fn a_row_that_moves_between_listed_references_is_seen_once() {
    let (_directory, store, executor) = store();
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let readers: Vec<_> = (0..3)
            .map(|_| {
                scope.spawn(|| {
                    let reader = QueryExecutor::new_with_real_clock(store.clone());
                    let query = parse_oql(r#"p.where { .team in ["x", "y"] }"#).unwrap();
                    let mut seen = 0;
                    while !done.load(Ordering::Relaxed) || seen == 0 {
                        assert_eq!(reader.execute_query(&query).unwrap().len(), 60);
                        seen += 1;
                    }
                })
            })
            .collect();
        for turn in 0..400 {
            let team = if turn % 2 == 0 { "x" } else { "y" };
            let query = format!(r#"p.where {{ .id == "01" }}.update {{ team: "{team}" }}"#);
            executor.execute_query(&parse_oql(&query).unwrap()).unwrap();
        }
        done.store(true, Ordering::Relaxed);
        for reader in readers {
            reader.join().unwrap();
        }
    });
}

/// Two rows are always changed by one commit, to the same level. A reader
/// that looked each up on its own could see one changed and not the other.
#[test]
fn a_commit_is_seen_in_every_listed_row_or_in_none() {
    let (_directory, store, executor) = store();
    script(&executor, r#"p.where { .id in ["01", "58"] }.update { level: 0 }"#);
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let readers: Vec<_> = (0..3)
            .map(|_| {
                scope.spawn(|| {
                    let reader = QueryExecutor::new_with_real_clock(store.clone());
                    let query = parse_oql(r#"p.where { .id in ["01", "58"] }"#).unwrap();
                    let mut seen = 0;
                    while !done.load(Ordering::Relaxed) || seen == 0 {
                        let rows = reader.execute_query(&query).unwrap();
                        assert_eq!(rows.len(), 2);
                        assert_eq!(rows[0].fields.get("level"), rows[1].fields.get("level"));
                        seen += 1;
                    }
                })
            })
            .collect();
        for level in 1..400 {
            let query = format!(r#"p.where {{ .id in ["01", "58"] }}.update {{ level: {level} }}"#);
            executor.execute_query(&parse_oql(&query).unwrap()).unwrap();
        }
        done.store(true, Ordering::Relaxed);
        for reader in readers {
            reader.join().unwrap();
        }
    });
}
