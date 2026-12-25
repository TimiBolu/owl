//! The map from each row to the rows that refer to it gives what searching
//! the reverse index gives, through writes, checkpoints and a reopen.

use owl_db::storage::{DocumentStore, RustStore};
use owl_db::storage_engine::{referrer_maps_built, set_referrer_maps, ObjRef};
use owl_db::{execute_oql_file, parse_oql_file, QueryExecutor};
use std::sync::Arc;
use tempfile::TempDir;

const PEOPLE: usize = 60;
const TASKS: usize = 300;

fn script(store: &Arc<RustStore>, source: &str) {
    let file = parse_oql_file(source).unwrap_or_else(|error| panic!("{error}\n{source}"));
    let report =
        execute_oql_file(&file, &QueryExecutor::new_with_real_clock(store.clone())).unwrap();
    assert!(report.errors.is_empty(), "{:?}\n{source}", report.errors);
}

/// A write that may name a row an earlier one deleted, and is then refused.
fn attempt(store: &Arc<RustStore>, source: &str) {
    let file = parse_oql_file(source).unwrap();
    let executor = QueryExecutor::new_with_real_clock(store.clone());
    let _ = execute_oql_file(&file, &executor);
}

/// What refers to every person, asked all at once, one at a time, and as
/// documents.
fn referrers(store: &RustStore) -> (Vec<Vec<ObjRef>>, Vec<Vec<String>>) {
    let ids: Vec<_> = (0..PEOPLE).map(|person| format!("p{person}")).collect();
    let targets: Vec<ObjRef> = ids
        .iter()
        .filter_map(|id| store.object_ref_of("people", &id.as_str().into()).unwrap())
        .collect();
    let mut walked = Vec::new();
    for field in ["owner", "reviewer"] {
        walked.extend(store.walk_referrers(&targets, "tasks", Some(field)).unwrap().unwrap());
        for target in &targets {
            walked.extend(
                store
                    .walk_referrers(std::slice::from_ref(target), "tasks", Some(field))
                    .unwrap()
                    .unwrap(),
            );
        }
    }
    // Another collection refers through a field of the same name.
    walked.extend(store.walk_referrers(&targets, "notes", Some("owner")).unwrap().unwrap());
    let documents = ids
        .iter()
        .map(|id| {
            store
                .scan_referencing_documents_shared("people", &id.as_str().into(), Some("tasks"), Some("owner"))
                .unwrap()
                .iter()
                .map(|document| document.id.to_string())
                .collect()
        })
        .collect();
    (walked, documents)
}

fn agree(store: &RustStore, when: &str) {
    let mapped = referrers(store);
    set_referrer_maps(false);
    let searched = referrers(store);
    set_referrer_maps(true);
    assert_eq!(mapped, searched, "{when}");
}

/// Inserts, moves and deletes that depend only on `round`.
fn write(store: &Arc<RustStore>, round: usize) {
    for step in 0..25 {
        let at = round * 25 + step;
        let person = |salt: usize| (at * 7 + salt) % PEOPLE;
        let task = (at * 13) % (TASKS + at);
        match step % 4 {
            0 => attempt(
                store,
                &format!(
                    r#"tasks.insert {{ id: "n{at}", owner: "p{}", reviewer: "p{}" }}"#,
                    person(1),
                    person(2)
                ),
            ),
            1 => attempt(store, &format!(r#"tasks.where {{ .id == "t{task}" }}.update {{ owner: "p{}" }}"#, person(3))),
            2 => attempt(store, &format!(r#"tasks.where {{ .id == "t{task}" }}.delete"#)),
            _ if step == 23 => attempt(store, &format!(r#"people.where {{ .id == "p{}" }}.delete"#, person(4))),
            _ => attempt(store, &format!(r#"notes.insert {{ id: "m{at}", owner: "p{}" }}"#, person(5))),
        }
    }
}

#[test]
fn mapped_referrers_agree_with_searched_ones() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("referrers.owl");
    let store = Arc::new(RustStore::new(&path, 64 << 20).unwrap());
    let people = (0..PEOPLE).map(|person| format!("{{ id: \"p{person}\" }}")).collect::<Vec<_>>().join(",");
    let tasks = (0..TASKS)
        .map(|task| format!("{{ id: \"t{task}\", owner: \"p{}\", reviewer: \"p{}\" }}", task % 41, task % PEOPLE))
        .collect::<Vec<_>>()
        .join(",");
    script(
        &store,
        &format!(
            r#"
            schema people {{ id: String }}
            schema tasks {{ id: String, owner: Ref(people)? on delete nullify, reviewer: Ref(people)? on delete nullify }}
            schema notes {{ id: String, owner: Ref(people)? on delete nullify }}
            people.insert [{people}]
            tasks.insert [{tasks}]
            "#
        ),
    );
    let before = referrer_maps_built();
    agree(&store, "as loaded");
    assert_eq!(referrer_maps_built(), before + 2, "one map for each field");
    // The maps are kept in step with writes rather than built again.
    write(&store, 0);
    agree(&store, "after writes");
    assert_eq!(referrer_maps_built(), before + 2);
    store.checkpoint().unwrap();
    agree(&store, "after a checkpoint");
    write(&store, 1);
    agree(&store, "writes over a checkpoint");
    drop(store);
    let store = Arc::new(RustStore::new(&path, 64 << 20).unwrap());
    agree(&store, "reopened");
    write(&store, 2);
    agree(&store, "written after reopening");

    // Under a budget that holds no map, the answers are still given.
    drop(store);
    let store = Arc::new(RustStore::new(&path, 64 << 20).unwrap());
    store.set_decoded_bytes_budget(Some(64)).unwrap();
    let built = referrer_maps_built();
    agree(&store, "with no room for a map");
    assert_eq!(referrer_maps_built(), built);
}
