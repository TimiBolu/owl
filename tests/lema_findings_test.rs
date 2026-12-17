//! Wrong answers found by writing a real application's queries in OQL. Each of these once gave a
//! result with no error.

use owl_db::storage::RustStore;
use owl_db::{execute_oql_file, parse_oql, parse_oql_file, QueryExecutor};
use std::sync::Arc;
use tempfile::TempDir;

fn store() -> (TempDir, Arc<RustStore>) {
    let directory = TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(directory.path().join("db.owl"), 16 << 20).unwrap());
    (directory, store)
}

/// Run a script and give back its errors.
fn script(store: &Arc<RustStore>, source: &str) -> Vec<String> {
    let file = parse_oql_file(source).unwrap_or_else(|error| panic!("{error}\n{source}"));
    let report =
        execute_oql_file(&file, &QueryExecutor::new_with_real_clock(store.clone())).unwrap();
    report.errors.iter().map(|error| format!("{error:?}")).collect()
}

/// The rows of a query, each as `name=value` pairs in name order.
fn rows(store: &Arc<RustStore>, query: &str) -> Vec<String> {
    QueryExecutor::new_with_real_clock(store.clone())
        .execute_query(&parse_oql(query).unwrap())
        .unwrap_or_else(|error| panic!("{error}\n{query}"))
        .iter()
        .map(|row| {
            let mut fields: Vec<_> = row.fields.iter().collect();
            fields.sort_by(|left, right| left.0.cmp(right.0));
            fields
                .iter()
                .map(|(name, value)| format!("{name}={value:?}"))
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect()
}

const PETS: &str = r#"
    schema owners { id: String, name: String }
    schema pets { id: String, owner: Ref(owners) as pets, kind: String }
    schema nicknames { id: String, pet: Ref(pets) as nicknames, nick: String }
    owners.insert [{ id: "o", name: "Olu" }]
    pets.insert [{ id: "p1", owner: "o", kind: "cat" }, { id: "p2", owner: "o", kind: "cat" }]
    nicknames.insert [{ id: "n1", pet: "p1", nick: "Tom" }]
"#;

#[test]
fn a_method_in_a_grouped_select_follows_relations() {
    let (_directory, store) = store();
    let errors = script(
        &store,
        r#"
        schema owners { id: String, name: String }
        schema pets { id: String, owner: Ref(owners) as pets, kind: String }
        schema nicknames { id: String, pet: Ref(pets) as nicknames, nick: String }
        owners.insert [{ id: "o", name: "Olu" }]
        pets.insert [{ id: "p1", owner: "o", kind: "cat" }, { id: "p2", owner: "o", kind: "dog" }]
        nicknames.insert [{ id: "n1", pet: "p1", nick: "Tom" }]
        fn label(p: pets) { coalesce(p.nicknames.first().nick, p.kind) }
        "#,
    );
    assert!(errors.is_empty(), "{errors:?}");
    let got = rows(
        &store,
        "pets.group_by { kind }.select { kind, plain: select { l: .label() }.l, method: .label(), call: label(*) }.sort { .kind }",
    );
    // The cat has a nickname and the dog does not, whichever way the label is asked for.
    assert_eq!(got.len(), 2, "{got:?}");
    for row in &got[..1] {
        assert!(row.contains("method=String(\"Tom\")") && row.contains("call=String(\"Tom\")"), "{got:?}");
    }
    assert!(got[1].contains("method=String(\"dog\")") && got[1].contains("call=String(\"dog\")"), "{got:?}");
}

#[test]
fn a_local_from_first_keeps_its_row_inside_a_function() {
    let (_directory, store) = store();
    let errors = script(
        &store,
        r#"
        schema owners { id: String, name: String }
        schema pets { id: String, owner: Ref(owners) as pets, kind: String }
        schema nicknames { id: String, pet: Ref(pets) as nicknames, nick: String }
        owners.insert [{ id: "o", name: "Olu" }]
        pets.insert [{ id: "p1", owner: "o", kind: "cat" }, { id: "p2", owner: "o", kind: "dog" }]
        nicknames.insert [{ id: "n1", pet: "p1", nick: "Tom" }, { id: "n2", pet: "p1", nick: "Tim" }]
        fn count_of(o: owners) {
            base = pets.where { .id == "p1" }.first()
            base.nicknames.count()
        }
        fn first_of(o: owners) {
            base = pets.where { .id == "p1" }.first()
            base.nicknames.where { .nick == "Tom" }.first().nick
        }
        fn id_of(o: owners) {
            base = pets.where { .id == "p1" }.first()
            base.id
        }
        "#,
    );
    assert!(errors.is_empty(), "{errors:?}");
    let got = rows(&store, "owners.select { id: .id, n: .count_of(), nick: .first_of(), pet: .id_of() }");
    assert!(got[0].contains("n=Integer(2)"), "{got:?}");
    assert!(got[0].contains("nick=String(\"Tom\")"), "{got:?}");
    assert!(got[0].contains("pet=String(\"p1\")"), "{got:?}");
}

#[test]
fn a_declared_created_at_refuses_a_written_value() {
    let (_directory, store) = store();
    let errors = script(
        &store,
        r#"schema events { id: String, created_at: DateTime }
           events.insert [{ id: "e1", created_at: "2020-01-01T00:00:00Z" }]"#,
    );
    assert!(!errors.is_empty(), "a written created_at was accepted");
}

#[test]
fn updated_at_and_updates_refuse_a_written_time_too() {
    let (_directory, store) = store();
    let errors = script(&store, r#"schema events { id: String, note: String }
                                   events.insert [{ id: "e1", note: "a" }]"#);
    assert!(errors.is_empty(), "{errors:?}");
    for statement in [
        r#"events.insert [{ id: "e2", note: "b", updated_at: "2020-01-01T00:00:00Z" }]"#,
        r#"events.where { .id == "e1" }.update { created_at: "2020-01-01T00:00:00Z" }"#,
        r#"events.where { .id == "e1" }.update { updated_at: "2020-01-01T00:00:00Z" }"#,
    ] {
        let errors = script(&store, statement);
        assert!(
            errors.iter().any(|error| error.contains("cannot be written")),
            "{statement}: {errors:?}"
        );
    }
    // Reading them, and writing everything else, is as before.
    let errors = script(&store, r#"events.where { .id == "e1" }.update { note: "c" }"#);
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(rows(&store, "events.select { id, note }").len(), 1);
}

#[test]
fn a_local_bound_with_sort_first_keeps_its_row() {
    let (_directory, store) = store();
    let errors = script(
        &store,
        r#"
        schema owners { id: String, name: String }
        schema pets { id: String, owner: Ref(owners) as pets, kind: String }
        schema nicknames { id: String, pet: Ref(pets) as nicknames, nick: String }
        owners.insert [{ id: "o", name: "Olu" }]
        pets.insert [{ id: "p1", owner: "o", kind: "cat" }, { id: "p2", owner: "o", kind: "dog" }]
        nicknames.insert [{ id: "n1", pet: "p2", nick: "Rex" }]
        fn last_pet_nicks(o: owners) {
            top = o.pets.sort { .id.desc }.first()
            top.nicknames.count()
        }
        "#,
    );
    assert!(errors.is_empty(), "{errors:?}");
    let got = rows(&store, "owners.select { n: .last_pet_nicks() }");
    assert!(got[0].contains("n=Integer(1)"), "{got:?}");
}
