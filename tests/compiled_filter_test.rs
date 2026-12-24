//! A compiled filter only makes a query faster. Over generated conditions and
//! rows with missing fields, nulls, mixed kinds and empty lists, it gives the
//! rows the evaluator gives, and refuses what the evaluator refuses in the
//! same words.

use owl_db::executor::{compiled_rows, set_compiled_filters};
use owl_db::storage::RustStore;
use owl_db::{execute_oql_file, parse_oql, parse_oql_file, QueryExecutor};
use std::sync::Arc;
use tempfile::TempDir;

/// A repeatable run of numbers.
struct Numbers(u64);

impl Numbers {
    fn below(&mut self, most: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % most as u64) as usize
    }

    fn pick<'a>(&mut self, of: &[&'a str]) -> &'a str {
        of[self.below(of.len())]
    }
}

fn condition(numbers: &mut Numbers, depth: usize) -> String {
    if depth < 2 && numbers.below(3) == 0 {
        let (left, right) = (condition(numbers, depth + 1), condition(numbers, depth + 1));
        return match numbers.below(3) {
            0 => format!("({left} && {right})"),
            1 => format!("({left} || {right})"),
            _ => format!("!({left})"),
        };
    }
    let field = numbers.pick(&[".n", ".word", ".flag", ".when", ".by", ".absent", ".x"]);
    let operator = numbers.pick(&["==", "!=", ">", ">=", "<", "<="]);
    let wanted = numbers.pick(&[
        "3",
        "7",
        "2.5",
        "\"b\"",
        "\"p1\"",
        "true",
        "null",
        "\"2024-03-01T00:00:00Z\"",
    ]);
    format!("{field} {operator} {wanted}")
}

/// What a query gives, or the words it is refused in.
fn outcome(executor: &QueryExecutor<RustStore>, text: &str) -> Result<Vec<String>, String> {
    executor
        .execute_query(&parse_oql(text).unwrap())
        .map(|rows| {
            rows.iter()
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
        .map_err(|error| error.to_string())
}

#[test]
fn compiled_filters_answer_as_the_evaluator_does() {
    let home = TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(home.path().join("db.owl"), 64 << 20).unwrap());
    let executor = QueryExecutor::new_with_real_clock(store);
    let schema = r#"
schema people { id: String }
schema tasks { id: String, log: List({ n: Integer, word: String, flag: Boolean, when: DateTime, by: Ref(people) })? }
schema loose { id: String }
"#;
    execute_oql_file(&parse_oql_file(schema).unwrap(), &executor).unwrap();
    for person in 0..3 {
        outcome(
            &executor,
            &format!(r#"people.insert {{ id: "p{person}" }}"#),
        )
        .unwrap();
    }
    let mut numbers = Numbers(7);
    for row in 0..40 {
        let items: Vec<String> = (0..numbers.below(4))
            .map(|_| {
                format!(
                    r#"{{ n: {}, word: "{}", flag: {}, when: "2024-0{}-01T00:00:00Z", by: "p{}" }}"#,
                    numbers.below(10),
                    numbers.pick(&["a", "b", "c"]),
                    numbers.pick(&["true", "false"]),
                    1 + numbers.below(6),
                    numbers.below(3),
                )
            })
            .collect();
        let log = match numbers.below(8) {
            0 => String::new(),
            _ => format!(", log: [{}]", items.join(", ")),
        };
        outcome(
            &executor,
            &format!(r#"tasks.insert {{ id: "k{row:02}"{log} }}"#),
        )
        .unwrap();
        // Without a declared shape, a field may hold any kind of value.
        let items: Vec<String> = (0..numbers.below(3))
            .map(|_| match numbers.below(4) {
                0 => "{ x: 1 }".to_string(),
                1 => format!("{{ n: {}, x: null }}", numbers.below(10)),
                2 => format!("{{ n: \"{}\" }}", numbers.pick(&["a", "3"])),
                _ => format!("{{ n: {}, word: {} }}", numbers.below(10), numbers.below(3)),
            })
            .collect();
        let _ = outcome(
            &executor,
            &format!(
                r#"loose.insert {{ id: "k{row:02}", log: [{}] }}"#,
                items.join(", ")
            ),
        );
    }

    let before = compiled_rows();
    for _ in 0..1500 {
        let table = numbers.pick(&["tasks", "loose"]);
        let inner = condition(&mut numbers, 0);
        let asked = match numbers.below(3) {
            0 => format!(".log.where {{ {inner} }}.exists() == true"),
            _ => format!(
                ".log.where {{ {inner} }}.count() {} {}",
                numbers.pick(&["==", ">", ">=", "<"]),
                numbers.below(3)
            ),
        };
        let text = format!("{table}.where {{ {asked} }}.sort {{ .id.asc }}.select {{ id }}");
        if parse_oql(&text).is_err() {
            continue;
        }
        set_compiled_filters(false);
        let reference = outcome(&executor, &text);
        set_compiled_filters(true);
        assert_eq!(outcome(&executor, &text), reference, "{text}");
    }
    assert!(
        compiled_rows() > before + 1000,
        "{}",
        compiled_rows() - before
    );
}

/// A condition on a task, a unit or a person, through references and back.
fn across(numbers: &mut Numbers, on: &str, depth: usize) -> String {
    if depth < 2 && numbers.below(4) == 0 {
        let (left, right) = (
            across(numbers, on, depth + 1),
            across(numbers, on, depth + 1),
        );
        return match numbers.below(3) {
            0 => format!("({left} && {right})"),
            1 => format!("({left} || {right})"),
            _ => format!("!({left})"),
        };
    }
    let operator = numbers.pick(&["==", "!=", ">", "<="]);
    let count = numbers.below(3);
    let related = |numbers: &mut Numbers, name: &str, of: &str| {
        let inner = match depth < 2 && numbers.below(3) > 0 {
            true => format!(".where {{ {} }}", across(numbers, of, depth + 1)),
            false => String::new(),
        };
        match numbers.below(2) {
            0 => format!("{name}{inner}.exists() == true"),
            _ => format!("{name}{inner}.count() {operator} {count}"),
        }
    };
    match on {
        "tasks" => match numbers.below(6) {
            0 => format!(".points {operator} {count}"),
            1 => format!(
                ".owner {} \"p{}\"",
                numbers.pick(&["==", "!="]),
                numbers.below(150)
            ),
            2 => format!(".owner.age {operator} {count}"),
            3 => format!(".owner.unit.plan {operator} \"b\""),
            4 => format!(".owner.unit {operator} null"),
            _ => related(numbers, ".owner.tasks", "tasks"),
        },
        _ => match numbers.below(4) {
            0 => format!(".age {operator} {count}"),
            1 => format!(".unit.plan {operator} \"a\""),
            2 => format!(".id {operator} \"p3\""),
            _ => related(numbers, ".tasks", "tasks"),
        },
    }
}

#[test]
fn compiled_paths_answer_as_the_evaluator_does() {
    let home = TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(home.path().join("db.owl"), 64 << 20).unwrap());
    let executor = QueryExecutor::new_with_real_clock(store.clone());
    let schema = r#"
schema units { id: String, plan: String? }
schema people { id: String, age: Integer?, unit: Ref(units)? on delete nullify }
schema tasks { id: String, points: Integer?, owner: Ref(people)? as tasks on delete nullify }
"#;
    execute_oql_file(&parse_oql_file(schema).unwrap(), &executor).unwrap();
    let mut numbers = Numbers(11);
    let run = |text: String| {
        outcome(&executor, &text).unwrap_or_else(|error| panic!("{text}: {error}"));
    };
    for unit in 0..3 {
        let plan = ["", ", plan: \"a\"", ", plan: \"b\""][unit];
        run(format!(r#"units.insert {{ id: "u{unit}"{plan} }}"#));
    }
    for person in 0..150 {
        let age = match numbers.below(4) {
            0 => String::new(),
            age => format!(", age: {age}"),
        };
        let unit = match numbers.below(4) {
            0 => String::new(),
            _ => format!(", unit: \"u{}\"", numbers.below(3)),
        };
        run(format!(r#"people.insert {{ id: "p{person}"{age}{unit} }}"#));
    }
    for task in 0..300 {
        let points = match numbers.below(4) {
            0 => String::new(),
            points => format!(", points: {points}"),
        };
        let owner = match numbers.below(6) {
            0 => String::new(),
            _ => format!(", owner: \"p{}\"", numbers.below(150)),
        };
        run(format!(
            r#"tasks.insert {{ id: "t{task:02}"{points}{owner} }}"#
        ));
    }

    let mut ask = |numbers: &mut Numbers| {
        let table = numbers.pick(&["tasks", "people"]);
        let asked = across(numbers, table, 0);
        let text = match numbers.below(3) {
            // A count of rows by what refers to them goes another way.
            2 => format!(
                "people.where {{ .tasks.where {{ {} }}.count() > {} }}.count()",
                across(numbers, "tasks", 1),
                numbers.below(3)
            ),
            0 => format!("{table}.where {{ {asked} }}.sort {{ .id.asc }}.select {{ id }}"),
            _ => format!("{table}.where {{ {asked} }}.count()"),
        };
        if parse_oql(&text).is_err() {
            return;
        }
        set_compiled_filters(false);
        let reference = outcome(&executor, &text);
        set_compiled_filters(true);
        assert_eq!(outcome(&executor, &text), reference, "{text}");
    };
    let before = compiled_rows();
    for round in 0..1200 {
        // Rows referred to go away, and come to be read from the checkpoint.
        if round == 400 {
            outcome(&executor, r#"people.where { .id == "p4" }.delete()"#).unwrap();
            outcome(&executor, r#"units.where { .id == "u1" }.delete()"#).unwrap();
        }
        if round == 800 {
            store.checkpoint().unwrap();
        }
        ask(&mut numbers);
    }
    assert!(
        compiled_rows() > before + 1000,
        "{}",
        compiled_rows() - before
    );

    // A count by what refers to a row, asked of a database just opened, so
    // that the referring rows are not held and the tally reads them itself.
    store.checkpoint().unwrap();
    let asked: Vec<String> = (0..40)
        .map(|_| {
            format!(
                "people.where {{ .tasks.where {{ {} }}.count() > {} }}.count()",
                across(&mut numbers, "tasks", 1),
                numbers.below(3)
            )
        })
        .filter(|text| parse_oql(text).is_ok())
        .collect();
    drop(executor);
    drop(store);
    let open = || {
        let store = Arc::new(RustStore::new(home.path().join("db.owl"), 64 << 20).unwrap());
        QueryExecutor::new_with_real_clock(store)
    };
    let mut compiled = 0;
    for text in asked {
        set_compiled_filters(true);
        let before = compiled_rows();
        let first = outcome(&open(), &text);
        compiled += compiled_rows() - before;
        set_compiled_filters(false);
        assert_eq!(first, outcome(&open(), &text), "{text}");
    }
    set_compiled_filters(true);
    assert!(compiled > 1000, "{compiled}");
}

#[test]
fn compiled_group_filters_answer_as_the_evaluator_does() {
    let home = TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(home.path().join("db.owl"), 64 << 20).unwrap());
    let executor = QueryExecutor::new_with_real_clock(store.clone());
    let schema = r#"
schema people { id: String }
schema tasks {
    id: String,
    n: Integer?,
    word: String?,
    tags: List(String)?,
    by: Ref(people)?,
    log: List({ n: Integer?, word: String })?
}
"#;
    execute_oql_file(&parse_oql_file(schema).unwrap(), &executor).unwrap();
    let mut numbers = Numbers(13);
    for person in 0..3 {
        outcome(
            &executor,
            &format!(r#"people.insert {{ id: "p{person}" }}"#),
        )
        .unwrap();
    }
    for row in 0..80 {
        let mut fields = String::new();
        if numbers.below(4) > 0 {
            fields += &format!(", n: {}", numbers.below(10));
        }
        if numbers.below(4) > 0 {
            fields += &format!(r#", word: "{}""#, numbers.pick(&["a", "b", "urgent"]));
        }
        if numbers.below(3) > 0 {
            let tags = numbers.pick(&["", r#""a""#, r#""a", "urgent""#]);
            fields += &format!(", tags: [{tags}]");
        }
        if numbers.below(3) > 0 {
            fields += &format!(r#", by: "p{}""#, numbers.below(3));
        }
        let items: Vec<String> = (0..numbers.below(4))
            .map(|_| match numbers.below(3) {
                0 => format!(r#"{{ word: "{}" }}"#, numbers.pick(&["a", "b"])),
                _ => format!(
                    r#"{{ n: {}, word: "{}" }}"#,
                    numbers.below(10),
                    numbers.pick(&["a", "b"])
                ),
            })
            .collect();
        fields += &format!(", log: [{}]", items.join(", "));
        outcome(
            &executor,
            &format!(r#"tasks.insert {{ id: "k{row:02}"{fields} }}"#),
        )
        .unwrap();
    }

    let before = compiled_rows();
    for round in 0..600 {
        if round == 300 {
            store.checkpoint().unwrap();
        }
        let of = |numbers: &mut Numbers| {
            let field = numbers.pick(&[".n", ".word", ".tags", ".by", ".absent"]);
            let operator = numbers.pick(&["==", "!=", ">", "<=", "contains"]);
            let wanted = numbers.pick(&["3", "\"a\"", "\"urgent\"", "\"p1\"", "null"]);
            format!("{field} {operator} {wanted}")
        };
        let first = of(&mut numbers);
        let second = match numbers.below(3) {
            0 => format!("{first} && {}", of(&mut numbers)),
            1 => format!("!({first}) || {}", of(&mut numbers)),
            _ => of(&mut numbers),
        };
        let text = match numbers.below(3) {
            0 => format!(
                "tasks.group_by {{ .word }}.select {{ word, some: where {{ {first} }}.count(), \
                 others: where {{ {second} }}.sum(.n) }}"
            ),
            1 => format!("tasks.where {{ {second} }}.group_by {{ .by }}.select {{ by, n: count() }}"),
            _ => format!(
                "tasks.log.group_by {{ .word }}.select {{ word, some: where {{ {first} }}.count() }}"
            ),
        };
        if parse_oql(&text).is_err() {
            continue;
        }
        set_compiled_filters(false);
        let reference = outcome(&executor, &text);
        set_compiled_filters(true);
        assert_eq!(outcome(&executor, &text), reference, "{text}");
    }
    assert!(
        compiled_rows() > before + 1000,
        "{}",
        compiled_rows() - before
    );
}
