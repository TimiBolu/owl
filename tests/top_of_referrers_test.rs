//! The newest few of the rows that refer to one row are read from an index on
//! the reference and the time. They are the rows that sorting all gives.

use owl_db::executor::{index_tops_read, set_walk_by_reference};
use owl_db::storage::RustStore;
use owl_db::{execute_oql_file, parse_oql, parse_oql_file, Document, QueryExecutor};
use std::sync::Arc;
use tempfile::TempDir;

const SCHEMA: &str = r#"
schema people { id: String, name: String }
schema follows {
  id: String, follower: Ref(people) as following, followed: Optional(Ref(people)) as followers,
  at: Integer, seen: Optional(DateTime), note: Optional(String), weight: Optional(Float), close: Boolean,
  index(.follower, .at), index(.follower, .seen), index(.follower, .note, .at),
  index(.follower, .weight), index(.followed, .close), index(.follower, .followed)
}
"#;

/// What follows the rows, and whether an index answers it.
const SORTS: &[(&str, bool)] = &[
    ("sort { .at desc }", true),
    ("sort { .at }", true),
    ("sort { .at desc, .id desc }", true),
    ("sort { .at, .followed.name desc }", true),
    ("sort { .seen desc }", true),
    ("sort { .seen }", true),
    ("sort { .note desc, .at }", true),
    ("sort { .note }", true),
    ("sort { .weight, .at desc }", true),
    ("sort { .weight desc }", true),
    // Through no index, by a reference, and by what is worked out.
    ("sort { .close, .at }", false),
    ("sort { .followed }", false),
    ("sort { .at + 1 }", false),
    ("sort { .followed.name }", false),
];

const PAGES: &[&str] = &[
    "limit(1)",
    "limit(3)",
    "limit(10)",
    "limit(500)",
    "first()",
    "offset(0).limit(2)",
    "offset(4).limit(5)",
    "offset(90).limit(5)",
    "limit(4).select { id: .followed.id, name: .followed.name, at, seen, note, weight }",
    "limit(6).where { .at > 3 }.select { id }",
    "limit(5).sum(.at)",
];

fn run(executor: &QueryExecutor<RustStore>, text: &str) -> Vec<String> {
    let shown = |row: &Document| {
        let mut fields: Vec<_> = row.fields.iter().map(|(name, value)| format!("{name}={value:?}")).collect();
        fields.sort();
        format!("{} {}", row.id, fields.join(" "))
    };
    let query = parse_oql(text).unwrap_or_else(|error| panic!("{text}: {error}"));
    let rows = executor.execute_query(&query).unwrap_or_else(|error| panic!("{text}: {error}"));
    rows.iter().map(shown).collect()
}

struct Numbers(u64);

impl Numbers {
    fn below(&mut self, most: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % most as u64) as usize
    }
}

fn follow(numbers: &mut Numbers, link: usize) -> String {
    // The first of them follows most.
    let follower = numbers.below(6).saturating_sub(2);
    let mut or_none = |name: &str, value: String| match numbers.below(4) {
        0 => String::new(),
        _ => format!(", {name}: {value}"),
    };
    let seen = or_none("seen", format!("\"2026-01-0{}T00:00:00Z\"", 1 + link % 7));
    let note = or_none("note", format!("\"n{}\"", link % 5));
    let weight = or_none("weight", format!("{}.5", link % 6));
    let followed = or_none("followed", format!("\"p{}\"", link % 4));
    format!(
        r#"{{ id: "f{:03}", follower: "p{follower}", at: {}, close: {}{seen}{note}{weight}{followed} }}"#,
        (link * 37) % 211,
        numbers.below(9),
        link % 3 == 0
    )
}

fn compare(executor: &QueryExecutor<RustStore>, when: &str) {
    for person in ["p0", "p2", "p3", "p5", "nobody"] {
        for (sort, indexed) in SORTS {
            for page in PAGES {
                for rows in [
                    format!("people.where {{ .id == \"{person}\" }}.following"),
                    format!("follows.where {{ .follower == \"{person}\" }}"),
                ] {
                    let text = format!("{rows}.{sort}.{page}");
                    set_walk_by_reference(false);
                    let expected = run(executor, &text);
                    set_walk_by_reference(true);
                    let before = index_tops_read();
                    assert_eq!(run(executor, &text), expected, "{when}: {text}");
                    let read = index_tops_read() > before;
                    assert!(*indexed || !read, "{when}: {text}: read from an index");
                    // The index knows none of a transaction's own writes.
                    if when == "in a transaction" {
                        assert!(!read, "{text}: read from an index in a transaction");
                    } else if person == "p0" && sort.starts_with("sort { .at desc") && *page == "limit(3)" {
                        assert!(read, "{when}: {text}: not read from the index");
                    }
                }
            }
        }
        // The other side, through a reference that may be absent.
        let text = format!("people.where {{ .id == \"{person}\" }}.followers.sort {{ .close desc }}.limit(7).select {{ id }}");
        set_walk_by_reference(false);
        let expected = run(executor, &text);
        set_walk_by_reference(true);
        assert_eq!(run(executor, &text), expected, "{when}: {text}");
    }
}

#[test]
fn the_first_of_the_referring_rows_are_those_a_sort_gives() {
    for seed in [1, 2] {
        let mut numbers = Numbers(seed);
        let home = TempDir::new().unwrap();
        let path = home.path().join("top.owl");
        let open = || QueryExecutor::new_with_real_clock(Arc::new(RustStore::new(&path, 64 << 20).unwrap()));
        let executor = open();
        execute_oql_file(&parse_oql_file(SCHEMA).unwrap(), &executor).unwrap();
        for person in 0..6 {
            run(&executor, &format!(r#"people.insert {{ id: "p{person}", name: "N{}" }}"#, person % 4));
        }
        let rows: Vec<String> = (0..130).map(|link| follow(&mut numbers, link)).collect();
        run(&executor, &format!("follows.insert [{}]", rows.join(", ")));
        compare(&executor, "written");
        executor.store().checkpoint().unwrap();
        for link in 0..30 {
            let id = format!("f{:03}", (link * 111) % 211);
            let at = numbers.below(9);
            match link % 3 {
                0 => run(&executor, &format!(r#"follows.where {{ .id == "{id}" }}.update {{ at: {at}, note: null }}"#)),
                1 => run(&executor, &format!(r#"follows.where {{ .id == "{id}" }}.update {{ follower: "p{}" }}"#, at % 4)),
                _ => run(&executor, &format!(r#"follows.where {{ .id == "{id}" }}.delete()"#)),
            };
        }
        compare(&executor, "checkpointed and changed");
        // A transaction sees its own writes, which no index has yet.
        let transaction = executor.store().begin_transaction().unwrap();
        {
            let _bound = executor.store().bind_transaction(transaction);
            run(&executor, r#"follows.insert { id: "own", follower: "p0", at: 99, close: true }"#);
            let newest = run(&executor, r#"people.where { .id == "p0" }.following.sort { .at desc }.limit(1)"#);
            assert!(newest[0].starts_with("own "), "{newest:?}");
            compare(&executor, "in a transaction");
        }
        executor.store().rollback_transaction(transaction).unwrap();
        executor.store().checkpoint().unwrap();
        drop(executor);
        compare(&open(), "reopened");
    }
}

/// Rows written before the field had a type hold others, which an index and a
/// sort order otherwise.
#[test]
fn values_of_another_type_are_left_to_the_sort() {
    let home = TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(&home.path().join("typed.owl"), 64 << 20).unwrap());
    let executor = QueryExecutor::new_with_real_clock(store);
    let script = r#"
        schema people { id: String, name: String }
        schema follows { id: String, follower: Ref(people) as following, at: Float, index(.follower, .at) }
        people.insert { id: "p", name: "P" }
        follows.insert [{ id: "a", follower: "p", at: 2 }, { id: "b", follower: "p", at: 1.5 }, { id: "c", follower: "p", at: 3 }]
    "#;
    let done = execute_oql_file(&parse_oql_file(script).unwrap(), &executor).unwrap();
    assert!(done.errors.is_empty(), "{:?}", done.errors);
    for (sort, expected) in [(".at desc", ["c", "a"]), (".at", ["b", "a"])] {
        let text = format!("people.where {{ .id == \"p\" }}.following.sort {{ {sort} }}.limit(2)");
        let ids: Vec<String> = run(&executor, &text).iter().map(|row| row[..1].to_string()).collect();
        assert_eq!(ids, expected, "{text}");
    }
}
