//! What building the notes app found in the engine, each held here so that
//! it stays fixed: one clock for a statement, a search with no vector or
//! on a field that is not there, a type error that names its field, and an
//! `explain()` that says what a query's steps are.

use owl_db::storage::RustStore;
use owl_db::{bind_parameters, execute_oql_file, parse_oql, parse_oql_file, Document, QueryExecutor, Value};
use std::collections::HashMap;
use std::sync::Arc;
use tempfile::TempDir;

struct Db {
    _directory: TempDir,
    executor: QueryExecutor<RustStore>,
}

impl Db {
    fn with(source: &str) -> Self {
        let directory = TempDir::new().unwrap();
        let store = Arc::new(RustStore::new(directory.path().join("db.owl"), 16 << 20).unwrap());
        let executor = QueryExecutor::new_with_real_clock(store);
        let report = execute_oql_file(&parse_oql_file(source).unwrap(), &executor).unwrap();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        Self { _directory: directory, executor }
    }

    fn try_rows(&self, query: &str, params: &[(&str, Value)]) -> Result<Vec<Document>, String> {
        let parsed = parse_oql(query).map_err(|error| error.to_string())?;
        let params: HashMap<String, Value> = params.iter().map(|(name, value)| (name.to_string(), value.clone())).collect();
        let bound = if params.is_empty() { parsed } else { bind_parameters(&parsed, &params)? };
        self.executor.execute_query(&bound).map_err(|error| error.to_string())
    }

    fn rows(&self, query: &str) -> Vec<Document> {
        self.try_rows(query, &[]).unwrap_or_else(|error| panic!("{error}\n{query}"))
    }
}

const NOTES: &str = r#"
    schema folders { id: String, name: String, parent: Optional(Ref(folders)) as children }
    schema notes {
      id: String, title: String, folder: Ref(folders), words: Integer = 0,
      created: DateTime = now(), updated: DateTime = now(),
      embedding: Optional(Vector(3)), index(.embedding, metric: "cosine")
    }
    folders.insert [ { id: "top", name: "Top" }, { id: "low", name: "Low", parent: "top" } ]
    notes.insert [
      { id: "a", title: "A", folder: "top", embedding: [1.0, 0.0, 0.0] },
      { id: "b", title: "B", folder: "low", embedding: [0.0, 1.0, 0.0] },
      { id: "c", title: "C", folder: "low" }
    ]
"#;

#[test]
fn a_statement_reads_the_clock_once() {
    let db = Db::with(NOTES);
    // Two defaults in one insert are the same moment, and so are the rows
    // of one insert.
    let made = db.rows("notes.select { id, created, updated }");
    assert_eq!(made.len(), 3);
    for row in &made {
        assert_eq!(row.get_field("created"), row.get_field("updated"), "{row:?}");
    }
    assert_eq!(made[0].get_field("created"), made[2].get_field("created"));

    // An update stamps every row alike, and `now()` twice in one statement
    // is one time.
    db.rows("notes.update { updated: now() }");
    let stamped = db.rows("notes.select { updated, same: now() == now() }");
    assert!(stamped.iter().all(|row| row.get_field("updated") == stamped[0].get_field("updated")));
    assert!(stamped.iter().all(|row| row.get_field("same") == Some(&Value::Boolean(true))));

    // The next statement has a later time of its own.
    assert_ne!(stamped[0].get_field("updated"), made[0].get_field("created"));
    std::thread::sleep(std::time::Duration::from_millis(2));
    db.rows(r#"notes.where { .id == "a" }.update { updated: now() }"#);
    let after = db.rows(r#"notes.where { .id == "a" }.select { updated }"#);
    assert_ne!(after[0].get_field("updated"), stamped[0].get_field("updated"));
}

#[test]
fn a_search_with_no_vector_finds_nothing_and_one_on_a_missing_field_is_a_mistake() {
    let db = Db::with(NOTES);
    let search = r#"notes.nearest { field: .embedding, query: $q, metric: "cosine", k: 2 }"#;
    let along_first = Value::List(vec![Value::Float(1.0), Value::Float(0.0), Value::Float(0.0)]);
    let found = db.try_rows(search, &[("q", along_first.clone())]).unwrap();
    assert_eq!(found[0].get_field("id"), Some(&Value::String("a".to_string())));

    // No vector to compare with: nothing is near it. With a filter first,
    // and as a nested query, the same.
    assert_eq!(db.try_rows(search, &[("q", Value::Null)]).unwrap().len(), 0);
    let filtered = r#"notes.where { .words == 0 }.nearest { field: .embedding, query: $q, metric: "cosine", k: 2 }"#;
    assert_eq!(db.try_rows(filtered, &[("q", Value::Null)]).unwrap().len(), 0);
    let own = r#"notes.where { .id == "c" }.select { like: notes.nearest { field: .embedding, query: notes.embedding, metric: "cosine", k: 2 }.id }"#;
    assert_eq!(db.rows(own)[0].get_field("like"), Some(&Value::List(Vec::new())));

    // What is not a vector at all is still refused, and the message says
    // which part of the search it was.
    let refused = db.try_rows(search, &[("q", Value::String("near".to_string()))]).unwrap_err();
    assert!(refused.contains("nearest.query"), "{refused}");

    // A field that is not there used to be a search of nothing.
    let missing = r#"notes.nearest { field: .embeding, query: $q, metric: "cosine", k: 2 }"#;
    let refused = db.try_rows(missing, &[("q", along_first)]).unwrap_err();
    assert!(refused.contains("'notes' has no field or relationship 'embeding'. Did you mean 'embedding'?"), "{refused}");
}

#[test]
fn a_value_of_the_wrong_kind_is_refused_by_the_name_of_its_field() {
    let db = Db::with(NOTES);
    let refused = db.try_rows(r#"notes.where { .id == "a" }.update { folder: $f }"#, &[("f", Value::Integer(5))]).unwrap_err();
    assert!(refused.contains("Expected Reference for 'folder' of 'notes', got Integer"), "{refused}");
    let refused = db.try_rows(r#"notes.insert { id: "d", title: 7, folder: "top" }"#, &[]).unwrap_err();
    assert!(refused.contains("for 'title' of 'notes'"), "{refused}");
}

#[test]
fn explain_names_the_steps_and_what_they_do_for_each_row() {
    let db = Db::with(NOTES);
    let plan = |query: &str| match db.rows(query)[0].get_field("plan") {
        Some(Value::String(plan)) => plan.clone(),
        other => panic!("no plan: {other:?}"),
    };
    let walked = plan("folders.select { name, below: .walk(.children).name }.explain()");
    assert_eq!(walked, "scan folders and apply 1 operation(s) in order: select (1 walk(s) for each row)");
    let nested = plan("folders.sort { .name }.select { name, n: notes.where { .folder == folders.id }.count() }.limit(1).explain()");
    assert!(nested.contains("sort, select (1 nested query for each row), limit"), "{nested}");
}
