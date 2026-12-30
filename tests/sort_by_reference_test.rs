//! A sort by a reference orders by the id of the row referred to, however
//! the rows are read: the same as a sort by that id, written out.

use owl_db::storage::RustStore;
use owl_db::{execute_oql_file, parse_oql, parse_oql_file, QueryExecutor};
use std::sync::Arc;
use tempfile::TempDir;

/// People are written in an order that is not that of their ids, so that
/// where a row is stored says nothing of where it sorts.
const PEOPLE: [&str; 7] = ["d", "b", "g", "e", "c", "a", "f"];

fn database(indexes: &str) -> (TempDir, QueryExecutor<RustStore>) {
    let folder = TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(&folder.path().join("sorted.owl"), 1 << 30).unwrap());
    let executor = QueryExecutor::new_with_real_clock(store);
    let mut script = format!(
        "schema people {{ id: String, name: String, best: Optional(Ref(people)) as admirers }}\n\
         schema follows {{ id: String, follower: Ref(people) as following, \
         followed: Ref(people) as followers, seen: Optional(Ref(people)) as seen_in, n: Integer{indexes} }}\n"
    );
    for id in PEOPLE {
        script += &format!("people.insert {{ id: \"{id}\", name: \"{}\" }}\n", id.to_uppercase());
    }
    for (id, best) in [("a", "f"), ("b", "c"), ("d", "c"), ("g", "a")] {
        script += &format!("people.where {{ .id == \"{id}\" }}.update {{ best: \"{best}\" }}\n");
    }
    for n in 0..60 {
        let seen = if n % 4 == 0 { "null".to_string() } else { format!("\"{}\"", PEOPLE[(n * 5 + 2) % 7]) };
        script += &format!(
            "follows.insert {{ id: \"{:02}\", follower: \"{}\", followed: \"{}\", seen: {seen}, n: {} }}\n",
            (n * 37) % 60,
            PEOPLE[n % 7],
            PEOPLE[(n * 3 + n / 7) % 7],
            n % 11,
        );
    }
    let report = execute_oql_file(&parse_oql_file(&script).unwrap(), &executor).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    (folder, executor)
}

fn answer(executor: &QueryExecutor<RustStore>, source: &str) -> Vec<String> {
    let query = parse_oql(source).unwrap_or_else(|error| panic!("{source}: {error}"));
    let rows = executor.execute_query(&query).unwrap_or_else(|error| panic!("{source}: {error}"));
    rows.iter()
        .map(|row| {
            let mut fields: Vec<_> = row
                .fields
                .iter()
                .filter(|(name, _)| !name.starts_with('_'))
                .map(|(name, value)| format!("{name}={:?}", executor.with_reference_ids(value).unwrap()))
                .collect();
            fields.sort();
            fields.join(" ")
        })
        .collect()
}

/// Queries with `BY` where the reference is sorted by, as `.name` or as
/// `.name.id`.
const STORED: [&str; 22] = [
    "follows.sort { BY }.select { id, follower, followed, seen, n }",
    "follows.sort { BY desc }.select { id, follower, followed, seen, n }",
    "follows.sort { BY }.limit(9).select { id, n }",
    "follows.sort { BY desc }.limit(9).select { id, n }",
    "follows.sort { BY desc }.offset(4).limit(9).select { id, n }",
    "follows.sort { BY, .n desc }.limit(9).select { id, n }",
    "follows.sort { .n, BY desc }.limit(9).select { id, n }",
    "follows.sort { .n desc, BY }.select { id, n }",
    "follows.sort { BY, .id desc }.limit(20)",
    "follows.where { .n > 3 }.sort { BY }.limit(6).select { id, n }",
    "follows.where { .n == 3 }.sort { BY desc }.select { id, n }",
    "follows.where { .n > 3 }.sort { BY desc, .n }.select { id, n }",
    "follows.where { .follower == \"a\" }.sort { BY desc }.select { id, n }",
    "follows.where { .follower == \"a\" }.sort { BY, .n desc }.limit(3).select { id, n }",
    "follows.where { .follower in [\"a\", \"g\"] }.sort { BY, .n }.limit(8).select { id, n }",
    "follows.where { .follower == \"a\" || .follower == \"d\" }.sort { BY desc, .n }.limit(8).select { id, n }",
    "people.sort { .id }.select { id, first: .following.sort { BY }.limit(3).select { id } }",
    "people.where { .id == \"c\" }.following.sort { BY desc }.select { id, n }",
    "people.where { .id == \"c\" }.following.sort { BY desc }.limit(4).select { id, n }",
    "follows.group_by { .n }.select { n, top: sort { BY desc }.limit(2).select { id } }.sort { .n }",
    "follows.sort { BY, .n }.partition_by { .follower }.select { id, place: row_number() }",
    "follows { p in .followed  where { p.name != \"A\" }  select { id, follower, followed, seen } }.sort { .id }",
];

#[test]
fn a_sort_by_a_reference_is_a_sort_by_the_id_it_leads_to() {
    for indexes in ["", ", index(.follower, .n), index(.followed), index(.seen, .n), index(.n)"] {
        let (_folder, executor) = database(indexes);
        for query in STORED {
            for field in [".follower", ".followed", ".seen"] {
                let by_reference = query.replace("BY", field);
                let by_id = query.replace("BY", &format!("{field}.id"));
                assert_eq!(
                    answer(&executor, &by_reference),
                    answer(&executor, &by_id),
                    "{by_reference} (indexes: {indexes:?})"
                );
            }
        }
    }
}

/// What the order is, not only that two ways of asking agree.
#[test]
fn the_order_is_that_of_the_ids_with_no_reference_first() {
    let (_folder, executor) = database("");
    let ids = |source: &str, field: &str| -> Vec<String> {
        let query = parse_oql(source).unwrap();
        executor
            .execute_query(&query)
            .unwrap()
            .iter()
            .map(|row| match executor.with_reference_ids(&row.fields[field]).unwrap() {
                owl_db::Value::String(id) => id.to_string(),
                owl_db::Value::Null => "-".to_string(),
                other => panic!("{other:?}"),
            })
            .collect()
    };
    assert_eq!(ids("people.sort { .best }.select { best }", "best"), ["-", "-", "-", "a", "c", "c", "f"]);
    assert_eq!(ids("people.sort { .best desc }.select { best }", "best"), ["f", "c", "c", "a", "-", "-", "-"]);
    // Rows a sort finds equal stay in the order of a scan.
    assert_eq!(ids("people.sort { .best }.select { id }", "id"), ["c", "e", "f", "g", "b", "d", "a"]);
    let grouped = "follows.group_by { .followed }.select { followed, by: count() }.sort { .followed desc }";
    assert_eq!(ids(grouped, "followed"), ["g", "f", "e", "d", "c", "b", "a"]);
}

/// After a `select` or a `group_by` the reference is a field of the row made.
#[test]
fn a_reference_a_select_named_sorts_by_its_id() {
    let (_folder, executor) = database("");
    for (by_reference, by_id) in [
        (
            "follows.select { id, to: .followed }.sort { .to desc }",
            "follows.sort { .followed.id desc }.select { id, to: .followed }",
        ),
        (
            "follows.select { id, to: .followed }.sort { .to }.limit(8)",
            "follows.sort { .followed.id }.limit(8).select { id, to: .followed }",
        ),
        (
            "follows.group_by { .followed }.select { followed, by: count() }.sort { .by desc, .followed }.limit(4)",
            "follows.group_by { followed: .followed.id }.select { followed, by: count() }.sort { .by desc, .followed }.limit(4)",
        ),
        (
            "follows.sort { .followed.best, .id }.select { id }",
            "follows.sort { .followed.best.id, .id }.select { id }",
        ),
        (
            "follows.sort { .followed.best desc }.limit(5).select { id }",
            "follows.sort { .followed.best.id desc }.limit(5).select { id }",
        ),
        (
            "people.followers.sort { .follower desc, .id }.limit(12).select { id }",
            "people.followers.sort { .follower.id desc, .id }.limit(12).select { id }",
        ),
    ] {
        assert_eq!(answer(&executor, by_reference), answer(&executor, by_id), "{by_reference}");
    }
}

/// Rows not yet committed sort with the others.
#[test]
fn a_reference_written_in_the_same_transaction_sorts_too() {
    let (_folder, executor) = database(", index(.followed)");
    executor
        .store()
        .in_transaction(1, || {
            for insert in [
                "people.insert { id: \"aa\", name: \"new\" }",
                "follows.insert { id: \"new\", follower: \"aa\", followed: \"aa\", n: 1 }",
            ] {
                executor.execute_query(&parse_oql(insert).unwrap())?;
            }
            for sort in [".followed", ".followed desc", ".followed, .n desc"] {
                let by_id = sort.replace(".followed", ".followed.id");
                for rest in ["", ".limit(12)"] {
                    assert_eq!(
                        answer(&executor, &format!("follows.sort {{ {sort} }}{rest}.select {{ id }}")),
                        answer(&executor, &format!("follows.sort {{ {by_id} }}{rest}.select {{ id }}")),
                        "{sort}{rest}"
                    );
                }
            }
            let first = answer(&executor, "follows.sort { .followed }.select { id }");
            assert_eq!(first[8], "id=String(\"new\")", "after the eight that follow a");
            Ok(())
        })
        .unwrap();
}

/// Queries that reduce the reference `BY`, as `.name` or as `.name.id`, to
/// the least and the greatest.
const REDUCED: [&str; 18] = [
    "follows.min(BY)",
    "follows.max(BY)",
    "follows.where { .n > 3 }.min(BY)",
    "follows.where { .n > 3 }.max(BY)",
    "follows.where { .n > 90 }.max(BY)",
    "follows.where { .follower == \"c\" }.max(BY)",
    "follows.select { least: min(BY), most: max(BY), rows: count() }",
    "follows.group_by { .n }.select { n, least: min(BY), most: max(BY) }.sort { .n }",
    "follows.group_by { .n }.select { n, most: max(BY) }.sort { .most desc, .n }.limit(4)",
    "follows.group_by { .n }.having { count() > 5 }.select { n, most: max(BY) }.sort { .n }",
    "follows.group_by { .n }.select { n, most: where { .id > \"20\" }.max(BY) }.sort { .n }",
    "follows.sort { .n, .id }.limit(9).select { least: min(BY), most: max(BY) }",
    "people.sort { .id }.select { id, least: .following.min(BY), most: .following.max(BY) }",
    "people.sort { .id }.select { id, most: .followers.where { .n > 4 }.max(BY) }",
    "people.where { .followers.max(BY) == \"f\" }.sort { .id }.select { id }",
    "follows.partition_by { .follower }.select { id, most: max(BY) }.sort { .id }",
    "follows.sort { .id }.partition_by { .follower }.select { id, so_far: so_far().max(BY) }",
    "people.sort { .id }.limit(3).followers.max(BY)",
];

#[test]
fn the_least_and_greatest_reference_go_by_the_id_they_lead_to() {
    for indexes in ["", ", index(.follower, .n), index(.followed), index(.n)"] {
        let (_folder, executor) = database(indexes);
        for query in REDUCED {
            for field in [".follower", ".followed", ".seen"] {
                let by_reference = query.replace("BY", field);
                let by_id = query.replace("BY", &format!("{field}.id"));
                assert_eq!(
                    answer(&executor, &by_reference),
                    answer(&executor, &by_id),
                    "{by_reference} (indexes: {indexes:?})"
                );
            }
        }
        assert_eq!(answer(&executor, "follows.min(.followed)"), ["min=String(\"a\")"]);
        assert_eq!(answer(&executor, "follows.max(.followed)"), ["max=String(\"g\")"]);
        assert_eq!(answer(&executor, "people.min(.best)"), ["min=String(\"a\")"]);
    }
}

#[test]
fn two_references_compare_by_the_ids_they_lead_to() {
    let (_folder, executor) = database(", index(.followed)");
    for operator in ["<", "<=", ">", ">=", "==", "!="] {
        for (left, right) in [(".followed", ".follower"), (".seen", ".followed"), (".followed.best", ".follower")] {
            for query in [
                "follows.where { L OP R }.select { id }",
                "follows.where { .n > 2 && L OP R }.select { id }",
                "follows.where { !(L OP R) }.select { id }",
                "follows.where { L OP R }.count()",
                "follows.select { id, so: L OP R }",
                "people.sort { .id }.select { id, n: .following.where { L OP R }.count() }",
            ] {
                let ask = |left: &str, right: &str| {
                    answer(&executor, &query.replace('L', left).replace('R', right).replace("OP", operator))
                };
                assert_eq!(
                    ask(left, right),
                    ask(&format!("{left}.id"), &format!("{right}.id")),
                    "{query}: {left} {operator} {right}"
                );
            }
        }
    }
    assert!(answer(&executor, "follows.where { .followed > .follower }.select { id }").len() > 10);
}

/// A reference to a row that is gone has no id: it sorts as null does, and
/// is neither the least nor the greatest.
#[test]
fn a_reference_that_leads_nowhere_is_taken_for_null() {
    use owl_db::{document::ObjRef, storage::DocumentStore, Document, Fields, Value};
    let folder = TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(&folder.path().join("broken.owl"), 1 << 30).unwrap());
    let executor = QueryExecutor::new_with_real_clock(store.clone());
    let put = |schema: &str, id: &str, fields: Vec<(String, Value)>| {
        store.put_document(&Document::with_id(id.into(), schema.into(), Fields::from_iter(fields))).unwrap()
    };
    let teams = ["b", "a"].map(|id| {
        put("teams", id, vec![]);
        store.get_objref("teams", &id.into()).unwrap().unwrap()
    });
    let nowhere = ObjRef::from_parts(99, 42, 1);
    for (id, team) in [("1", teams[0]), ("2", nowhere), ("3", teams[1]), ("4", nowhere)] {
        put("users", id, vec![("team".into(), Value::Reference(team))]);
    }
    let ids = |source: &str| -> Vec<String> {
        executor.execute_query(&parse_oql(source).unwrap()).unwrap().iter().map(|row| row.id.clone()).collect()
    };
    assert_eq!(ids("users.sort { .team }"), ["2", "4", "3", "1"]);
    assert_eq!(ids("users.sort { .team desc }"), ["1", "3", "2", "4"]);
    assert_eq!(answer(&executor, "users.min(.team)"), ["min=String(\"a\")"]);
    assert_eq!(answer(&executor, "users.max(.team)"), ["max=String(\"b\")"]);
    assert_eq!(answer(&executor, "users.where { .id == \"2\" }.max(.team)"), ["max=Null"]);
}
