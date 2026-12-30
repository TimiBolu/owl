//! A walk of which one row is wanted, `.walk(.path).where { .id == "b" }`,
//! is searched from both ends. It has to give what walking to everyone and
//! then looking gives: the same row or none, at the same depth, by the same
//! way where several are as short.

use owl_db::executor::{set_walk_by_reference, walks_from_both_ends_run};
use owl_db::storage::RustStore;
use owl_db::{execute_oql_file, parse_oql, parse_oql_file, Document, QueryExecutor};
use std::sync::Arc;
use tempfile::TempDir;

const SCHEMA: &str = r#"
schema nodes { id: String, boss: Optional(Ref(nodes)) as staff, name: String }
schema links { id: String, from: Ref(nodes) as out, to: Ref(nodes) as into, cost: Integer }
"#;

/// Asked of every pair, with whether it is searched from both ends.
const QUERIES: &[(&str, bool)] = &[
    ("nodes.where { .id == \"A\" }.walk(.out.to).where { .id == \"B\" }.select { steps: ._depth }", true),
    ("nodes.where { .id == \"A\" }.walk(.out.to, 2).where { .id == \"B\" }.select { id, name, steps: ._depth }", true),
    ("nodes.where { .id == \"A\" }.walk(.out.to, 1).where { .id == \"B\" }.select { steps: ._depth }", true),
    ("nodes.where { .id == \"A\" }.walk(.out.to, 0).where { .id == \"B\" }.select { steps: ._depth }", true),
    ("nodes.where { .id == \"A\" }.walk(.out.to).where { .id == \"B\" }", true),
    ("nodes.where { .id == \"A\" }.walk(.out.to).where { .id == \"B\" }.exists()", true),
    ("nodes.where { .id == \"A\" }.walk(.out.to).where { .id == \"B\" }.count()", true),
    // Against the references, up a tree and down it.
    ("nodes.where { .id == \"A\" }.walk(.into.from).where { .id == \"B\" }.select { steps: ._depth }", true),
    ("nodes.where { .id == \"A\" }.walk(.boss).where { .id == \"B\" }.select { steps: ._depth, way: ._path.id }", true),
    ("nodes.where { .id == \"A\" }.walk(.staff).where { .id == \"B\" }.select { steps: ._depth, way: ._path.id }", true),
    ("nodes.where { .id == \"A\" }.walk(.boss.staff, 3).where { .id == \"B\" }.select { steps: ._depth, way: ._path.id }", true),
    // The way, and what is on it, the links between the nodes too.
    ("nodes.where { .id == \"A\" }.walk(.out.to).where { .id == \"B\" }.select { way: ._path.id }", true),
    ("nodes.where { .id == \"A\" }.walk(.out.to).where { .id == \"B\" }.select { id, cost: ._path.cost.sum(), n: ._path.count() }", true),
    ("nodes.where { .id == \"A\" }.walk(.out.to).where { .id == \"B\" }.select { id, way: ._path }", true),
    ("nodes.where { .id == \"A\" }.walk(.out.to, 4).where { .id == \"B\" }.select { way: ._path.select { id, cost } }", true),
    // From several rows, the nearest of which counts.
    ("nodes.where { .id == \"A\" || .name == \"N3\" || .name == \"N7\" }.sort { .id.desc }.walk(.out.to).where { .id == \"B\" }.select { steps: ._depth, way: ._path.id }", true),
    ("nodes.sort { .id }.walk(.out.to).where { .id == \"B\" }.select { steps: ._depth, way: ._path.id }", true),
    // Written otherwise, or with more asked.
    ("nodes.where { .id == \"A\" }.walk(.out.to).where { \"B\" == .id }.select { steps: ._depth }", true),
    ("nodes.where { .id == \"A\" }.walk(.out.to).where { .name != \"N3\" && .id == \"B\" }.select { steps: ._depth }", true),
    ("nodes.where { .id == \"A\" }.walk(.out.to).where { ._depth > 1 }.where { .id == \"B\" }.select { steps: ._depth }", true),
    ("nodes.where { .id == \"A\" }.select { id, far: .walk(.out.to).where { .id == \"B\" }.select { d: ._depth } }", true),
    // By the collection's name, through any field, which has no way back.
    ("nodes.where { .id == \"A\" }.walk(.links.to, 3).where { .id == \"B\" }.select { steps: ._depth }", false),
    // Not one row, or every way to it, or a condition that other rows bear on.
    ("nodes.where { .id == \"A\" }.walk(.out.to).where { .id == \"B\" || .name == \"N3\" }.select { id, steps: ._depth }", false),
    ("nodes.where { .id == \"A\" }.walk(.out.to).where { .id != \"B\" }.select { id, steps: ._depth }", false),
    ("nodes.where { .id == \"A\" }.routes(.out.to, 3).where { .id == \"B\" }.select { way: ._path.id }", false),
    ("nodes.where { .id == \"A\" }.walk(.out.to).limit(4).where { .id == \"B\" }.select { steps: ._depth }", false),
    // The starting row named: each row has one of its own.
    ("nodes.where { .id == \"A\" }.walk(.out.to).where { .id == \"B\" }.select { from: nodes.id, steps: ._depth }", false),
];

fn run(executor: &QueryExecutor<RustStore>, text: &str) -> Vec<String> {
    let rows = executor
        .execute_query(&parse_oql(text).unwrap_or_else(|error| panic!("{text}: {error}")))
        .unwrap_or_else(|error| panic!("{text}: {error}"));
    let shown = |row: &Document| {
        let mut fields: Vec<_> = row.fields.iter().map(|(name, value)| format!("{name}={value:?}")).collect();
        fields.sort();
        format!("{} {}", row.id, fields.join(" "))
    };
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

fn compare(executor: &QueryExecutor<RustStore>, nodes: usize, when: &str) {
    let mut found = 0;
    for (text, searched) in QUERIES {
        for from in 0..nodes {
            // Every pair with itself, and one id that is nobody's.
            for to in 0..=nodes {
                let text = text.replace("\"A\"", &format!("\"n{from:02}\"")).replace("\"B\"", &format!("\"n{to:02}\""));
                set_walk_by_reference(false);
                let reference = run(executor, &text);
                set_walk_by_reference(true);
                let before = walks_from_both_ends_run();
                assert_eq!(run(executor, &text), reference, "{when}: {text}");
                assert_eq!(walks_from_both_ends_run() > before, *searched, "{when}: {text}");
                found += reference.len();
            }
        }
    }
    assert!(found > 500, "{when}: only {found} rows to compare");
}

#[test]
fn a_walk_to_one_row_is_what_a_walk_to_all_finds_of_it() {
    // Few links, so that some have no way to others, and many, so that there
    // are several ways as short.
    for (seed, links) in [(1, 14), (2, 22), (3, 40), (4, 70)] {
        let mut numbers = Numbers(seed);
        let home = TempDir::new().unwrap();
        let path = home.path().join("graph.owl");
        let executor = QueryExecutor::new_with_real_clock(Arc::new(RustStore::new(&path, 64 << 20).unwrap()));
        execute_oql_file(&parse_oql_file(SCHEMA).unwrap(), &executor).unwrap();
        for node in 0..12 {
            run(&executor, &format!(r#"nodes.insert {{ id: "n{node:02}", name: "N{node}" }}"#));
        }
        for node in 1..12 {
            if numbers.below(5) != 0 {
                let boss = numbers.below(12);
                run(&executor, &format!(r#"nodes.where {{ .id == "n{node:02}" }}.update {{ boss: "n{boss:02}" }}"#));
            }
        }
        for link in 0..links {
            // Some link a node to itself, and some pairs are linked twice.
            let (from, to) = (numbers.below(12), numbers.below(12));
            run(
                &executor,
                &format!(r#"links.insert {{ id: "l{link:02}", from: "n{from:02}", to: "n{to:02}", cost: {} }}"#, link * 3),
            );
        }
        compare(&executor, 12, &format!("seed {seed}, written"));
        for link in 0..links / 7 {
            run(&executor, &format!(r#"links.where {{ .id == "l{:02}" }}.delete()"#, link * 5));
        }
        let _ = executor.execute_query(&parse_oql(r#"nodes.where { .id == "n11" }.delete()"#).unwrap());
        executor.store().checkpoint().unwrap();
        compare(&executor, 12, &format!("seed {seed}, changed and checkpointed"));
    }
}

/// The starting row may have been changed by what came before the walk.
#[test]
fn a_starting_row_given_another_reference_is_walked_as_it_was_given() {
    let home = TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(&home.path().join("given.owl"), 64 << 20).unwrap());
    let executor = QueryExecutor::new_with_real_clock(store);
    execute_oql_file(&parse_oql_file(SCHEMA).unwrap(), &executor).unwrap();
    run(&executor, r#"nodes.insert { id: "a", name: "A" }"#);
    run(&executor, r#"nodes.insert { id: "b", name: "B", boss: "a" }"#);
    let walked = |shape: &str| {
        run(&executor, &format!("nodes.where {{ .id == \"b\" }}{shape}.walk(.boss).where {{ .id == \"a\" }}.select {{ id }}")).len()
    };
    assert_eq!(walked(""), 1);
    assert_eq!(walked(".select { id, boss }"), 1);
    assert_eq!(walked(".select { id, boss: null }"), 0);
}
