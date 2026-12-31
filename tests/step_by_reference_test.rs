//! Steps from rows to the rows they lead to, `.out.to.out`, are taken by
//! reference, rows alike in all that is asked of them are asked once and
//! counted, and `in` a query looks the row up among its rows. Each has to
//! answer as reading and asking every row does.

use owl_db::executor::{member_sets_run, set_walk_by_reference, steps_by_reference_run, steps_counted_run};
use owl_db::storage::RustStore;
use owl_db::{bind_parameters, execute_oql_file, parse_oql, parse_oql_file, Document, OQLQuery, QueryExecutor, Value};
use std::collections::HashMap;
use std::sync::Arc;
use tempfile::TempDir;

const SCHEMA: &str = r#"
schema nodes { id: String, boss: Optional(Ref(nodes)) as staff, name: String, rank: Integer }
schema links { id: String, from: Ref(nodes) as out, to: Ref(nodes) as into, via: Optional(Ref(nodes)) as carried, cost: Integer }
"#;

/// Asked from every node, with what is to answer it: `s` the steps by
/// reference, `c` those with like rows counted, `m` the set of members.
const QUERIES: &[(&str, &str)] = &[
    // Rows as they are, in their order and as often as they are reached.
    ("nodes.where { .id == \"A\" }.out.to.out", "s"),
    ("nodes.where { .id == \"A\" }.out.to", "s"),
    ("nodes.where { .id == \"A\" }.out.to.select { id, rank }", "s"),
    ("nodes.where { .id == \"A\" }.out.to.boss.select { name }", "s"),
    ("nodes.where { .id == \"A\" }.boss.staff.out.select { id, cost }", "s"),
    ("nodes.where { .id == \"A\" }.out.via.into.select { id, to: .to.name }", "s"),
    ("nodes.where { .id == \"A\" }.out.to.out.sort { .cost.desc }.limit(3).select { id, cost }", "s"),
    ("nodes.where { .id == \"A\" }.out.to.out.sum(.cost)", "s"),
    ("nodes.where { .rank < 6 }.sort { .name }.out.to.out.select { id }", "s"),
    ("nodes.where { .id == \"A\" }.links.to.select { id }", ""),
    // By what they refer to, and how many.
    ("nodes.where { .id == \"A\" }.out.to.out.group_by { .to }.select { to: .to.id, by: count() }.sort { .by desc, .to }.limit(4)", "sc"),
    ("nodes.where { .id == \"A\" }.out.to.out.group_by { .to }.select { to, by: count() }", "sc"),
    // The largest of them, with what makes a group too small to matter.
    ("nodes.where { .id == \"A\" }.out.to.out.group_by { to: .to.id }.select { to, by: count() }.sort { .by desc, .to }.limit(1)", "sc"),
    ("nodes.where { .id == \"A\" }.out.to.out.group_by { .to.id }.select { to: .id, by: count() }.sort { .by desc }.limit(5)", "s"),
    ("nodes.where { .id == \"A\" }.out.to.out.group_by { .to.rank }.select { rank, by: count() }.sort { .by desc, .rank }.limit(2)", "sc"),
    ("nodes.where { .id == \"A\" }.out.to.out.group_by { .to }.select { to: .to.id, by: count() }.sort { .by, .to }.limit(2)", "sc"),
    ("nodes.where { .id == \"A\" }.out.to.out.group_by { .to }.select { to: .to.id, by: count() }.sort { .to, .by desc }.limit(2)", "sc"),
    ("nodes.where { .id == \"A\" }.out.to.out.group_by { .to }.select { to: .to.id, by: count() }.sort { .by desc, .to }.limit(0)", "sc"),
    ("nodes.where { .id == \"A\" }.out.to.out.where { .to.rank > 3 }.group_by { .to }.select { to: .to.id, by: count() }.sort { .by desc, .to }.limit(2)", "sc"),
    ("nodes.where { .id == \"A\" }.out.to.out.group_by { .to }.having { count() < 3 }.select { to: .to.id, by: count() }.sort { .by desc, .to }.limit(2)", "sc"),
    ("nodes.where { .id == \"A\" }.out.to.out.group_by { .to }.select { rank: .to.rank, boss: .to.boss.name, by: count() }", "sc"),
    ("nodes.where { .id == \"A\" }.out.to.out.group_by { to: .to.id }.select { to, by: count() }.sort { .by desc, .to }", "sc"),
    ("nodes.where { .id == \"A\" }.out.to.out.group_by { .to.rank }.select { rank, by: count() }", "sc"),
    ("nodes.where { .id == \"A\" }.out.to.out.group_by { .to }.having { count() > 1 }.select { to: .to.id, by: count() }", "sc"),
    ("nodes.where { .id == \"A\" }.out.to.out.where { .to.rank > 3 }.group_by { .to }.select { to: .to.id, by: count() }", "sc"),
    // Counted only where none of the rows lacks it.
    ("nodes.where { .id == \"A\" }.out.to.out.group_by { .via }.select { via: .via.id, by: count() }", "sc"),
    // What every row has its own of.
    ("nodes.where { .id == \"A\" }.out.to.out.group_by { .to }.select { to: .to.id, by: count(), cost: sum(.cost) }", "s"),
    ("nodes.where { .id == \"A\" }.out.to.out.group_by { .to, .cost }.select { to: .to.id, cost, by: count() }", "s"),
    // Counted, with a filter on what they refer to.
    ("nodes.where { .id == \"A\" }.out.to.out.count()", "sc"),
    ("nodes.where { .id == \"A\" }.out.count()", "sc"),
    ("nodes.where { .id == \"A\" }.boss.count()", "sc"),
    ("nodes.where { .rank < 6 }.out.via.count()", ""),
    ("nodes.where { .id == \"A\" }.links.count()", ""),
    ("nodes.where { .id == \"A\" }.out.where { .cost > 9 }.count()", ""),
    ("nodes.where { .id == \"A\" }.out.to.out.where { .to.rank > 3 }.count()", "sc"),
    ("nodes.where { .id == \"A\" }.out.to.out.where { .to == \"n03\" || !(.to.rank > 3) }.where { .to.name != \"N5\" }.count()", "sc"),
    ("nodes.where { .id == \"A\" }.out.to.out.where { .to in links.where { .from == \"A\" }.to }.count()", "scm"),
    ("nodes.where { .id == \"A\" }.out.to.out.where { .to.into.where { .from == \"A\" }.exists() }.count()", "sc"),
    ("nodes.where { .id == \"A\" }.out.to.out.where { .cost > 9 }.count()", "s"),
    ("nodes.where { .id == \"A\" }.out.to.out.where { .to.rank > 3 && .cost > 9 }.count()", "s"),
    // The row itself named, from a query inside.
    ("nodes.where { .id == \"A\" }.out.to.out.where { .to in links.where { .cost > links.cost }.to }.count()", ""),
    ("nodes.where { .id == \"A\" }.out.to.out.where { .to.into.where { .cost > links.cost }.exists() }.count()", ""),
    // Among the rows of a query, their ids, or what they refer to.
    ("links.where { .to in nodes.where { .boss == \"A\" } }.select { id }", "m"),
    ("links.where { .to in nodes.where { .boss == \"A\" }.boss }.select { id }", "m"),
    ("links.where { .via in links.where { .from == \"A\" }.to }.select { id }", "m"),
    ("links.where { .via in (links.where { .from == \"A\" && .cost > 3 }.to) }.select { id }", "m"),
    ("links.where { .cost > 2 && !(.to in links.where { .from == \"A\" }.to) }.select { id }", "m"),
    ("links.where { .to in links.where { .from == \"A\" }.via }.select { id }", "m"),
    ("nodes.where { .name in nodes.where { .boss == \"A\" }.name }.select { id }", "m"),
    ("nodes.where { .id in links.where { .from == \"A\" }.to }.select { id }", "m"),
    ("nodes.where { .rank in nodes.where { .boss == \"A\" }.rank }.select { id }", ""),
    ("nodes.where { .boss in nodes.where { .rank > nodes.rank } }.select { id }", ""),
];

fn run(executor: &QueryExecutor<RustStore>, text: &str) -> Result<Vec<String>, String> {
    answer(executor, &parse_oql(text).unwrap_or_else(|error| panic!("{text}: {error}")))
}

fn answer(executor: &QueryExecutor<RustStore>, query: &OQLQuery) -> Result<Vec<String>, String> {
    let shown = |row: &Document| {
        let mut fields: Vec<_> = row.fields.iter().map(|(name, value)| format!("{name}={value:?}")).collect();
        fields.sort();
        // Groups are numbered as they are made, and not all are.
        let id = if *row.schema == *"group" { "group" } else { row.id.as_str() };
        format!("{id} {}", fields.join(" "))
    };
    let rows = executor.execute_query(query).map_err(|error| error.to_string())?;
    Ok(rows.iter().map(shown).collect())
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

/// Compare every query from every node, and add what answered each to `by`.
fn compare(executor: &QueryExecutor<RustStore>, when: &str, by: &mut [[bool; 3]]) {
    for ((text, _), by) in QUERIES.iter().zip(by) {
        for node in 0..12 {
            // As a server is asked, with the id apart from the query.
            let id = format!("n{node:02}");
            let given = HashMap::from([("p1".to_string(), Value::String(id.as_str().into()))]);
            let bound = bind_parameters(&parse_oql(&text.replace("\"A\"", "$p1")).unwrap(), &given).unwrap();
            let text = text.replace("\"A\"", &format!("\"{id}\""));
            set_walk_by_reference(false);
            let reference = run(executor, &text);
            let bound_reference = answer(executor, &bound);
            set_walk_by_reference(true);
            let ran = || [steps_by_reference_run(), steps_counted_run(), member_sets_run()];
            let before = ran();
            assert_eq!(run(executor, &text), reference, "{when}: {text}");
            assert!(reference.is_ok(), "{when}: {text}: {reference:?}");
            assert_eq!(bound_reference, reference, "{when}, bound: {text}");
            assert_eq!(answer(executor, &bound), bound_reference, "{when}, bound: {text}");
            for (by, (after, before)) in by.iter_mut().zip(ran().iter().zip(before)) {
                *by |= *after > before;
            }
        }
    }
}

#[test]
fn steps_by_reference_answer_as_reading_every_row_does() {
    let mut by = vec![[false; 3]; QUERIES.len()];
    for (seed, links) in [(1, 16), (2, 40), (3, 90)] {
        let mut numbers = Numbers(seed);
        let home = TempDir::new().unwrap();
        let path = home.path().join("graph.owl");
        let open = || QueryExecutor::new_with_real_clock(Arc::new(RustStore::new(&path, 64 << 20).unwrap()));
        let executor = open();
        execute_oql_file(&parse_oql_file(SCHEMA).unwrap(), &executor).unwrap();
        let write = |text: String| run(&executor, &text).unwrap_or_else(|error| panic!("{text}: {error}"));
        for node in 0..12 {
            let rank = numbers.below(8);
            write(format!(r#"nodes.insert {{ id: "n{node:02}", name: "N{node}", rank: {rank} }}"#));
        }
        for node in 1..12 {
            if numbers.below(5) != 0 {
                let boss = numbers.below(12);
                write(format!(r#"nodes.where {{ .id == "n{node:02}" }}.update {{ boss: "n{boss:02}" }}"#));
            }
        }
        for link in 0..links {
            let (from, to, cost) = (numbers.below(12), numbers.below(12), numbers.below(20));
            let via = match numbers.below(3) {
                0 => String::new(),
                _ => format!(r#", via: "n{:02}""#, numbers.below(12)),
            };
            write(format!(
                r#"links.insert {{ id: "l{:02}", from: "n{from:02}", to: "n{to:02}", cost: {cost}{via} }}"#,
                (link * 37) % 97
            ));
        }
        compare(&executor, &format!("seed {seed}, written"), &mut by);
        executor.store().checkpoint().unwrap();
        for link in 0..links / 7 {
            let to = numbers.below(12);
            write(format!(r#"links.where {{ .id == "l{:02}" }}.update {{ to: "n{to:02}" }}"#, (link * 111) % 97));
            write(format!(r#"links.where {{ .id == "l{:02}" }}.delete()"#, (link * 185) % 97));
        }
        // Refused where rows still refer to it.
        let _ = run(&executor, r#"nodes.where { .id == "n11" }.delete()"#);
        compare(&executor, &format!("seed {seed}, checkpointed and changed"), &mut by);
        executor.store().checkpoint().unwrap();
        drop(executor);
        compare(&open(), &format!("seed {seed}, reopened"), &mut by);
    }
    let mut otherwise = Vec::new();
    for ((text, expected), by) in QUERIES.iter().zip(by) {
        let by: String = "scm".chars().zip(by).filter(|(_, ran)| *ran).map(|(which, _)| which).collect();
        if by != *expected {
            otherwise.push(format!("{by:?}, not {expected:?}: {text}"));
        }
    }
    assert!(otherwise.is_empty(), "answered otherwise than expected:\n{}", otherwise.join("\n"));
}

/// Rows changed in a transaction are seen by its own reads.
#[test]
fn a_transaction_steps_through_what_it_has_written() {
    let home = TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(&home.path().join("own.owl"), 64 << 20).unwrap());
    let executor = QueryExecutor::new_with_real_clock(store);
    execute_oql_file(&parse_oql_file(SCHEMA).unwrap(), &executor).unwrap();
    let write = |text: &str| run(&executor, text).unwrap();
    for node in ["a", "b", "c"] {
        write(&format!(r#"nodes.insert {{ id: "{node}", name: "{node}", rank: 1 }}"#));
    }
    write(r#"links.insert { id: "ab", from: "a", to: "b", cost: 1 }"#);
    let counted = r#"nodes.where { .id == "a" }.out.to.out.where { .to in links.where { .from == "b" }.to }.count()"#;
    let before = run(&executor, counted).unwrap();
    let transaction = executor.store().begin_transaction().unwrap();
    {
        let _bound = executor.store().bind_transaction(transaction);
        write(r#"links.insert { id: "bc", from: "b", to: "c", cost: 1 }"#);
        let own = run(&executor, counted).unwrap();
        assert!(own[0].contains("Integer(1)"), "{own:?}");
    }
    executor.store().rollback_transaction(transaction).unwrap();
    assert_eq!(run(&executor, counted).unwrap(), before);
}
