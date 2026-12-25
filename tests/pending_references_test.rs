//! What refers to a row, asked inside a transaction, counts what the
//! transaction has written: the same rows as reading every row and looking.

use owl_db::storage::{DocumentStore, RustStore};
use owl_db::{execute_oql_file, parse_oql_file, QueryExecutor, Value};
use std::collections::BTreeSet;
use std::sync::Arc;
use tempfile::TempDir;

const PEOPLE: usize = 12;

/// A write, which may name a row an earlier one deleted and be refused.
fn attempt(store: &Arc<RustStore>, source: &str) {
    let file = parse_oql_file(source).unwrap_or_else(|error| panic!("{error}\n{source}"));
    let executor = QueryExecutor::new_with_real_clock(store.clone());
    let _ = execute_oql_file(&file, &executor);
}

fn refers(value: &Value, target: owl_db::storage_engine::ObjRef) -> bool {
    match value {
        Value::Reference(found) => *found == target,
        Value::List(items) => items.iter().any(|item| refers(item, target)),
        _ => false,
    }
}

/// Every answer, in the order given.
fn check(store: &RustStore, when: &str, seen: &mut Vec<String>) {
    for person in 0..PEOPLE + 4 {
        let id = format!("p{person}");
        for field in [None, Some("owner"), Some("watchers")] {
            let entries = store
                .list_references_to("people", &id.as_str().into(), Some("tasks"), field)
                .unwrap();
            let listed: Vec<String> = entries
                .iter()
                .map(|entry| format!("{}:{}", entry.source_id, entry.field_path))
                .collect();
            seen.push(listed.join(","));
            let found: BTreeSet<String> = listed.iter().cloned().collect();
            assert_eq!(found.len(), listed.len(), "{when}: {id} listed twice");
            let mut expected = BTreeSet::new();
            let target = store.get_document("people", &id.as_str().into()).unwrap();
            if target.is_some() {
                // A row written here and not committed has a reference too.
                let target = store.get_objref("people", &id.as_str().into()).unwrap();
                for task in store.scan_documents("tasks").unwrap() {
                    for name in ["owner", "watchers"] {
                        if field.is_none_or(|field| field == name)
                            && task.fields.get(name).zip(target).is_some_and(|(value, target)| refers(value, target))
                        {
                            expected.insert(format!("{}:{name}", task.id));
                        }
                    }
                }
            }
            assert_eq!(found, expected, "{when}: {id} through {field:?}");
        }
    }
}

#[test]
fn pending_references_are_found() {
    let directory = TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(directory.path().join("refs.owl"), 64 << 20).unwrap());
    let people = (0..PEOPLE).map(|n| format!("{{ id: \"p{n}\" }}")).collect::<Vec<_>>().join(",");
    let tasks = (0..40)
        .map(|n| format!("{{ id: \"t{n}\", owner: \"p{}\", watchers: [\"p{}\", \"p{}\"] }}", n % PEOPLE, n % 5, n % 7))
        .collect::<Vec<_>>()
        .join(",");
    attempt(
        &store,
        &format!(
            "schema people {{ id: String }}\n\
             schema tasks {{ id: String, owner: Ref(people)? on delete nullify, watchers: List(Ref(people)) on delete nullify }}\n\
             people.insert [{people}]\ntasks.insert [{tasks}]"
        ),
    );
    let mut seen = Vec::new();
    store
        .in_transaction(1, || {
            check(&store, "nothing written", &mut seen);
            for round in 0..24 {
                let person = |salt: usize| (round * 5 + salt) % (PEOPLE + 4);
                let task = (round * 11) % (40 + round);
                let write = match round % 6 {
                    0 => format!("people.insert {{ id: \"p{}\" }}", PEOPLE + round / 6),
                    1 => format!("tasks.insert {{ id: \"n{round}\", owner: \"p{}\", watchers: [\"p{}\"] }}", person(1), person(2)),
                    2 => format!("tasks.where {{ .id == \"t{task}\" }}.update {{ owner: \"p{}\" }}", person(3)),
                    3 => format!("tasks.where {{ .id == \"t{task}\" }}.delete"),
                    4 => format!("people.where {{ .id == \"p{}\" }}.delete", person(4)),
                    _ => format!("tasks.insert {{ id: \"t{task}\", owner: \"p{}\", watchers: [] }}", person(5)),
                };
                attempt(&store, &write);
                check(&store, &write, &mut seen);
            }
            Ok(())
        })
        .unwrap();
    check(&store, "committed", &mut seen);
    if let Ok(path) = std::env::var("ANSWERS_TO") {
        std::fs::write(path, seen.join("\n")).unwrap();
    }
}
