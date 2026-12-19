//! Executable conformance checks for the parts of the OQL contract that are
//! about least surprise: the same text means the same thing wherever it
//! appears and however the engine chooses to run it.

use owl_db::storage::{DocumentStore, RustStore};
use owl_db::{
    bind_parameters, execute_oql_file, parse_oql, parse_oql_file, parse_oql_statement, Document,
    OQLFileStatement, QueryExecutor, Value,
};
use std::collections::HashMap;
use std::sync::Arc;
use tempfile::TempDir;

struct Db {
    _directory: TempDir,
    executor: QueryExecutor<RustStore>,
}

impl Db {
    fn new() -> Self {
        let directory = TempDir::new().unwrap();
        let store = Arc::new(RustStore::new(directory.path().join("db.owl"), 16 << 20).unwrap());
        Self {
            _directory: directory,
            executor: QueryExecutor::new_with_real_clock(store),
        }
    }

    /// Run a script and require every statement to succeed.
    fn script(&self, source: &str) {
        let file = parse_oql_file(source).unwrap_or_else(|error| panic!("{error}\n{source}"));
        let report = execute_oql_file(&file, &self.executor).unwrap();
        assert!(report.errors.is_empty(), "{:?}\n{source}", report.errors);
    }

    fn define(&mut self, source: &str) {
        let owl_db::parser::OQLStatement::FunctionDef(definition) =
            parse_oql_statement(source).unwrap_or_else(|error| panic!("{error}\n{source}"))
        else {
            panic!("not a function definition: {source}");
        };
        self.executor.register_user_function(definition).unwrap();
    }

    fn try_rows(&self, query: &str) -> Result<Vec<Document>, String> {
        let query = parse_oql(query).map_err(|error| error.to_string())?;
        self.executor
            .execute_query(&query)
            .map_err(|error| error.to_string())
    }

    fn rows(&self, query: &str) -> Vec<Document> {
        self.try_rows(query)
            .unwrap_or_else(|error| panic!("{error}\n{query}"))
    }

    /// The `id` field of each result row, in result order.
    fn ids(&self, query: &str) -> Vec<String> {
        self.rows(query)
            .iter()
            .map(|row| match row.get_field("id") {
                Some(Value::String(id)) => id.to_string(),
                other => panic!("row has no string id: {other:?}"),
            })
            .collect()
    }

    /// The single value produced by an aggregate or one-row projection.
    fn scalar(&self, query: &str, field: &str) -> Value {
        let rows = self.rows(query);
        assert_eq!(rows.len(), 1, "expected one row from {query}");
        rows[0].get_field(field).cloned().unwrap_or(Value::Null)
    }
}

fn text(value: &str) -> Value {
    Value::String(value.to_string().into())
}

// ---------------------------------------------------------------------------
// Lexical surface
// ---------------------------------------------------------------------------

#[test]
fn negative_numbers_are_ordinary_literals() {
    let db = Db::new();
    db.script(
        r#"
        readings.insert [
          { id: "cold", celsius: -12, drift: -0.5, samples: [-1, 0, 1] },
          { id: "warm", celsius: 21, drift: 0.25, samples: [2, 3] }
        ]
        "#,
    );

    assert_eq!(
        db.ids("readings.where { .celsius > -20 && .celsius < -5 }"),
        ["cold"]
    );
    assert_eq!(db.ids("readings.where { .celsius == -12 }"), ["cold"]);
    assert_eq!(db.ids("readings.where { .drift <= -0.5 }"), ["cold"]);
    assert_eq!(db.ids("readings.where { -1 in .samples }"), ["cold"]);
    assert_eq!(db.ids("readings.where { .celsius - -1 == 22 }"), ["warm"]);
    assert_eq!(
        db.scalar(
            r#"readings.where { .id == "warm" }.select { below: -.celsius }"#,
            "below"
        ),
        Value::Integer(-21)
    );
}

#[test]
fn strings_support_escapes_and_reject_unknown_ones() {
    let db = Db::new();
    db.script(
        r#"
        notes.insert { id: "n1", body: "she said \"hi\"\n\ttab \\ slash \u{1F989}" }
        "#,
    );

    assert_eq!(
        db.scalar("notes.select { body }", "body"),
        text("she said \"hi\"\n\ttab \\ slash \u{1F989}")
    );
    assert_eq!(db.ids(r#"notes.where { .body contains "\"hi\"" }"#), ["n1"]);

    let error = parse_oql(r#"notes.where { .body == "bad \q escape" }"#).unwrap_err();
    assert!(error.to_string().contains("escape"), "{error}");
    let error = parse_oql(r#"notes.where { .body == "never closed }"#).unwrap_err();
    assert!(error.to_string().contains("unterminated"), "{error}");
}

#[test]
fn names_that_start_with_a_literal_word_are_still_names() {
    let db = Db::new();
    db.script(
        r#"
        falsey.insert { id: "f1", true_count: 3, nullable: "x", infinite: 1 }
        "#,
    );

    assert_eq!(db.ids("falsey.where { .true_count == 3 }"), ["f1"]);
    assert_eq!(
        db.scalar("falsey.select { true_count }", "true_count"),
        Value::Integer(3)
    );
    assert_eq!(db.ids(r#"falsey.where { .nullable == "x" }"#), ["f1"]);
}

#[test]
fn bang_negates_like_not() {
    let db = Db::new();
    db.script(
        r#"
        users.insert [
          { id: "a", active: true },
          { id: "b", active: false }
        ]
        "#,
    );

    assert_eq!(db.ids("users.where { !(.active == true) }"), ["b"]);
    assert_eq!(db.ids("users.where { not (.active == true) }"), ["b"]);
    assert_eq!(db.ids("users.where { !.active }"), ["b"]);
}

// ---------------------------------------------------------------------------
// Statements
// ---------------------------------------------------------------------------

#[test]
fn statement_boundaries_ignore_layout_strings_and_comments() {
    let db = Db::new();
    db.script(
        r#"
        schema docs {
          id: String,

          body: String   // a brace in a comment: }
        }

        docs.insert {
          id: "d1",

          body: "braces { } and // slashes stay inside the string"
        }
        docs.insert { id: "d2", body: "second" }   // trailing comment {

        transaction {
          docs.where { .id == "d2" }.update { body: "changed" }

          docs.insert { id: "d3", body: "third" }
        }

        longest =
          docs.where { .body contains "braces" }

        docs
          .where { .id == "d1" }

          // a comment between chained steps
          .select { id }
        "#,
    );

    let mut ids = db.ids("docs.select { id }");
    ids.sort();
    assert_eq!(ids, ["d1", "d2", "d3"]);
    assert_eq!(
        db.scalar(r#"docs.where { .id == "d1" }.select { body }"#, "body"),
        text("braces { } and // slashes stay inside the string")
    );
    assert_eq!(
        db.scalar(r#"docs.where { .id == "d2" }.select { body }"#, "body"),
        text("changed")
    );
}

#[test]
fn a_script_splits_into_the_statements_a_reader_sees() {
    let file = parse_oql_file(
        r#"
        fn is_big(n: Integer) -> Bool
        {
          n > 100
        }
        total = 1 +
          2
        orders.where { is_big(.amount) }
        orders.select { id }
        "#,
    )
    .unwrap();

    let kinds: Vec<&str> = file
        .statements
        .iter()
        .map(|statement| match statement {
            OQLFileStatement::FunctionDef(_) => "fn",
            OQLFileStatement::ValueBinding(_) => "value",
            OQLFileStatement::QueryBinding(_) => "binding",
            OQLFileStatement::Query(_) => "query",
            OQLFileStatement::Schema(_) => "schema",
            OQLFileStatement::Transaction(_) => "transaction",
            OQLFileStatement::Drop(_) => "drop",
        })
        .collect();
    assert_eq!(kinds, ["fn", "value", "query", "query"]);
}

// ---------------------------------------------------------------------------
// Expressions
// ---------------------------------------------------------------------------

#[test]
fn comparisons_are_expressions_anywhere_a_value_is_expected() {
    let db = Db::new();
    db.script(
        r#"
        people.insert [
          { id: "kid", age: 9, city: "Lagos" },
          { id: "adult", age: 40, city: "Accra" }
        ]
        "#,
    );

    let rows = db.rows(
        r#"people.sort { .id.asc }.select {
             id,
             adult: .age >= 18,
             local: .city == "Lagos",
             either: .age >= 18 || .city == "Lagos",
             label: if .age >= 18 then "adult" else "minor"
           }"#,
    );
    assert_eq!(rows[0].get_field("adult"), Some(&Value::Boolean(true)));
    assert_eq!(rows[0].get_field("local"), Some(&Value::Boolean(false)));
    assert_eq!(rows[1].get_field("adult"), Some(&Value::Boolean(false)));
    assert_eq!(rows[1].get_field("local"), Some(&Value::Boolean(true)));
    assert_eq!(rows[1].get_field("either"), Some(&Value::Boolean(true)));
    assert_eq!(rows[1].get_field("label"), Some(&text("minor")));
}

#[test]
fn parentheses_group_operands_as_well_as_conditions() {
    let db = Db::new();
    db.script(
        r#"
        boxes.insert [
          { id: "small", w: 1, h: 2, sealed: true },
          { id: "large", w: 4, h: 5, sealed: false }
        ]
        "#,
    );

    assert_eq!(db.ids("boxes.where { (.w + .h) > 5 }"), ["large"]);
    assert_eq!(db.ids("boxes.where { (.w + .h) * 2 == 6 }"), ["small"]);
    assert_eq!(
        db.ids("boxes.where { (.w > 3 || .h < 3) && .sealed == true }"),
        ["small"]
    );
    assert_eq!(db.ids("boxes.where { ((.w)) == 4 }"), ["large"]);
}

#[test]
fn or_yields_the_first_present_value() {
    let db = Db::new();
    db.script(
        r#"
        users.insert [
          { id: "a", nickname: "Ace", name: "Alice" },
          { id: "b", name: "Bob" },
          { id: "c", nickname: "", name: "Cy" }
        ]
        "#,
    );

    let rows = db.rows("users.sort { .id.asc }.select { id, shown: .nickname || .name }");
    assert_eq!(rows[0].get_field("shown"), Some(&text("Ace")));
    assert_eq!(rows[1].get_field("shown"), Some(&text("Bob")));
    assert_eq!(rows[2].get_field("shown"), Some(&text("Cy")));
}

#[test]
fn integer_arithmetic_reports_overflow_instead_of_wrapping() {
    let db = Db::new();
    db.script(r#"counters.insert { id: "c", big: 9223372036854775807, zero: 0 }"#);

    for query in [
        "counters.select { v: .big + 1 }",
        "counters.select { v: .big * 2 }",
        "counters.select { v: (0 - .big - 1) / -1 }",
    ] {
        let error = db.try_rows(query).unwrap_err();
        assert!(error.contains("overflow"), "{query}: {error}");
    }
    assert!(db
        .try_rows("counters.select { v: .big / .zero }")
        .unwrap_err()
        .contains("zero"));
}

#[test]
fn string_functions_count_characters_and_bound_their_output() {
    let db = Db::new();
    db.script(r#"words.insert { id: "w", word: "héllo wörld" }"#);

    assert_eq!(
        db.scalar("words.select { v: substring(.word, 1, 4) }", "v"),
        text("éllo")
    );
    assert_eq!(
        db.scalar("words.select { v: substring(.word, 6) }", "v"),
        text("wörld")
    );
    assert_eq!(
        db.scalar("words.select { v: substring(.word, 2, -1) }", "v"),
        text("")
    );
    assert_eq!(
        db.scalar("words.select { v: substring(.word, 99) }", "v"),
        text("")
    );
    assert_eq!(
        db.scalar(r#"words.select { v: pad_left("é", 3, "*") }"#, "v"),
        text("**é")
    );
    assert!(db
        .try_rows(r#"words.select { v: pad_left("a", 99999999999) }"#)
        .unwrap_err()
        .contains("limit"));
}

// ---------------------------------------------------------------------------
// Functions
// ---------------------------------------------------------------------------

#[test]
fn function_parameters_are_bound_by_name_everywhere_in_the_body() {
    let mut db = Db::new();
    db.script(
        r#"
        orders.insert [
          { id: "o1", amount: 50, n: 100000, status: "paid" },
          { id: "o2", amount: 500, n: 0, status: "open" }
        ]
        "#,
    );
    // None of these parameter names match a field holding the same value,
    // so a body that read the row instead of its arguments would be wrong.
    db.define("fn is_big(n: Integer) -> Bool { n > 100 }");
    db.define("fn double(v: Integer) -> Integer { v * 2 }");
    db.define(
        "fn is_huge(amount_in: Integer) -> Bool { is_big(double(amount_in)) && amount_in > 400 }",
    );
    db.define(r#"fn tier(n: Integer) -> String { if n >= 500 then "gold" else "standard" }"#);
    db.define(r#"fn label(s: String) -> String { match s { "paid" -> "done", _ -> "pending" } }"#);

    assert_eq!(db.ids("orders.where { is_big(.amount) }"), ["o2"]);
    assert_eq!(db.ids("orders.where { is_huge(.amount) }"), ["o2"]);
    assert_eq!(db.ids("orders.where { !is_big(.amount) }"), ["o1"]);

    let rows = db.rows(
        "orders.sort { .id.asc }.select { id, tier: tier(.amount), twice: double(.amount), label: label(.status) }",
    );
    assert_eq!(rows[0].get_field("tier"), Some(&text("standard")));
    assert_eq!(rows[0].get_field("twice"), Some(&Value::Integer(100)));
    assert_eq!(rows[0].get_field("label"), Some(&text("done")));
    assert_eq!(rows[1].get_field("tier"), Some(&text("gold")));
    assert_eq!(rows[1].get_field("label"), Some(&text("pending")));
}

#[test]
fn row_parameters_keep_full_path_semantics() {
    let mut db = Db::new();
    db.script(
        r#"
        schema teams { id: String, name: String }
        schema members {
          id: String,
          team: Ref(teams),
          tags: List(String),
          status: String
        }
        teams.insert { id: "t1", name: "Core" }
        members.insert [
          { id: "m1", team: "t1", tags: ["beta", "staff"], status: "active" },
          { id: "m2", team: "t1", tags: [], status: "inactive" }
        ]
        "#,
    );
    db.define(r#"fn is_active(m: members) -> Bool { m.status == "active" }"#);
    db.define("fn has_tag(m: members, tag: String) -> Bool { m.tags contains tag }");
    db.define("fn team_name(m: members) -> String { m.team.name }");
    db.define(r#"fn is_core_staff(m: members) -> Bool { is_active(m) && has_tag(m, "staff") && team_name(m) == "Core" }"#);

    assert_eq!(db.ids("members.where { is_active(*) }"), ["m1"]);
    assert_eq!(db.ids(r#"members.where { has_tag(*, "beta") }"#), ["m1"]);
    assert_eq!(db.ids("members.where { is_core_staff(*) }"), ["m1"]);
    assert_eq!(
        db.scalar(
            r#"members.where { .id == "m2" }.select { team: team_name(*) }"#,
            "team"
        ),
        text("Core")
    );
}

#[test]
fn function_arguments_are_checked_and_recursion_is_bounded() {
    let mut db = Db::new();
    db.script(r#"items.insert { id: "i1", price: 3, name: "bolt" }"#);
    db.define("fn half(x: Float) -> Float { x / 2 }");
    db.define("fn forever(x: Integer) -> Integer { forever(x + 1) }");

    // An integer widens to a declared Float.
    assert_eq!(
        db.scalar("items.select { v: half(.price) }", "v"),
        Value::Float(1.5)
    );
    let error = db.try_rows("items.select { v: half(.name) }").unwrap_err();
    assert!(error.contains("parameter 'x'"), "{error}");
    let error = db.try_rows("items.select { v: half(1, 2) }").unwrap_err();
    assert!(error.contains("expects 1 arguments"), "{error}");
    let error = db.try_rows("items.select { v: forever(0) }").unwrap_err();
    assert!(error.contains("call depth"), "{error}");
    // The failed call must not leave its scope behind.
    assert_eq!(
        db.scalar("items.select { v: half(.price) }", "v"),
        Value::Float(1.5)
    );
}

// ---------------------------------------------------------------------------
// One meaning, whichever way the engine runs the query
// ---------------------------------------------------------------------------

/// Two collections with identical rows. `typed` declares a schema, so simple
/// reads go through the physical pipeline; `loose` has none, so the same
/// reads go through the general executor.
fn twin_collections() -> Db {
    let db = Db::new();
    db.script(
        r#"
        schema typed {
          id: String,
          price: Optional(Float),
          qty: Integer,
          label: Optional(String)
        }
        "#,
    );
    for collection in ["typed", "loose"] {
        db.script(&format!(
            r#"
            {collection}.insert [
              {{ id: "a", price: 10.0, qty: 5, label: "x" }},
              {{ id: "b", price: 9.5, qty: -3, label: "y" }},
              {{ id: "c", qty: 0 }},
              {{ id: "d", price: 10.5, qty: 2, label: "x" }},
              {{ id: "e", price: -1.0, qty: 7 }}
            ]
            "#
        ));
    }
    db
}

#[test]
fn the_physical_pipeline_and_the_general_executor_agree() {
    let db = twin_collections();

    // Guard the premise: the schema-backed read really takes the planned
    // path and the schemaless one does not.
    let planned = db
        .executor
        .execute_query_with_plan(&parse_oql("typed.where { .qty > 1 }").unwrap())
        .unwrap();
    assert!(planned.physical_plan.is_some());
    let general = db
        .executor
        .execute_query_with_plan(&parse_oql("loose.where { .qty > 1 }").unwrap())
        .unwrap();
    assert!(general.physical_plan.is_none());

    let predicates = [
        // integer literal against a float field
        ".price >= 10",
        ".price == 10",
        ".price <= 10",
        ".price > 10",
        ".price < 10",
        // float literal against an integer field
        ".qty == 5.0",
        ".qty > 2.5",
        ".qty <= 2.5",
        ".qty == 2.5",
        // negatives and combinations
        ".qty > -4",
        ".price < 0",
        ".price > 9 && .qty > 0",
        ".price == 10 || .qty == -3",
        // rows with no price must not match an ordered comparison
        ".price < 1000",
        r#".label == "x""#,
        r#".label >= "x""#,
    ];
    for predicate in predicates {
        let mut typed = db.ids(&format!("typed.where {{ {predicate} }}"));
        let mut loose = db.ids(&format!("loose.where {{ {predicate} }}"));
        typed.sort();
        loose.sort();
        assert_eq!(typed, loose, "rows differ for {predicate}");

        // A trailing aggregate moves the typed query onto the general
        // executor; the count must match the rows the pipeline returned.
        for collection in ["typed", "loose"] {
            assert_eq!(
                db.scalar(
                    &format!("{collection}.where {{ {predicate} }}.count()"),
                    "count"
                ),
                Value::Integer(typed.len() as i64),
                "count differs for {collection} {predicate}"
            );
        }
    }

    // Spot-check the answers themselves, not only their agreement.
    let mut at_least_ten = db.ids("typed.where { .price >= 10 }");
    at_least_ten.sort();
    assert_eq!(at_least_ten, ["a", "d"]);
    assert_eq!(db.ids("typed.where { .price == 10 }"), ["a"]);
    assert_eq!(db.ids("typed.where { .qty == 5.0 }"), ["a"]);
    let mut priced = db.ids("typed.where { .price < 1000 }");
    priced.sort();
    assert_eq!(priced, ["a", "b", "d", "e"]);
}

#[test]
fn operations_apply_in_the_order_they_are_written() {
    let db = twin_collections();

    for collection in ["typed", "loose"] {
        // Filter the first two rows; do not return two matching rows.
        assert_eq!(
            db.ids(&format!(
                "{collection}.sort {{ .id.asc }}.limit(2).where {{ .qty > 0 }}"
            )),
            ["a"],
            "{collection}"
        );
        assert_eq!(
            db.ids(&format!(
                "{collection}.sort {{ .id.asc }}.offset(3).where {{ .qty > 0 }}"
            )),
            ["d", "e"],
            "{collection}"
        );
        assert_eq!(
            db.ids(&format!(
                "{collection}.where {{ .qty > 0 }}.sort {{ .id.asc }}.limit(2)"
            )),
            ["a", "d"],
            "{collection}"
        );
    }
}

#[test]
fn absent_values_never_fail_a_filter_or_a_sort() {
    let db = twin_collections();

    for collection in ["typed", "loose"] {
        // Row "c" has no price. The guard is unnecessary but must be legal,
        // and the unguarded form must behave the same.
        let mut guarded = db.ids(&format!(
            "{collection}.where {{ .price != null && .price > 9.9 }}"
        ));
        let mut unguarded = db.ids(&format!("{collection}.where {{ .price > 9.9 }}"));
        guarded.sort();
        unguarded.sort();
        assert_eq!(guarded, ["a", "d"], "{collection}");
        assert_eq!(unguarded, guarded, "{collection}");

        assert_eq!(
            db.ids(&format!("{collection}.where {{ .price == null }}")),
            ["c"],
            "{collection}"
        );
        // Comparing unrelated values is a non-match, not an error: here a
        // price, which may hold anything, against text.
        assert_eq!(
            db.scalar(
                &format!("{collection}.where {{ .label > .price }}.count()"),
                "count"
            ),
            Value::Integer(0),
            "{collection}"
        );
        // Where a schema says what a field holds, comparing it with a
        // value of another kind written in the query could never hold, and
        // is said. Where nothing says, it is a non-match like any other.
        let mismatched = db.try_rows(&format!("{collection}.where {{ .id > 5 }}.count()"));
        match collection {
            "typed" => {
                let error = mismatched.unwrap_err();
                assert!(error.contains("'.id' is text and 5 is a number"), "{error}");
            }
            _ => assert_eq!(mismatched.unwrap()[0].get_field("count"), Some(&Value::Integer(0))),
        }

        // Nulls sort first, deterministically.
        assert_eq!(
            db.ids(&format!("{collection}.sort {{ .price.asc }}")),
            ["c", "e", "b", "a", "d"],
            "{collection}"
        );
    }
}

// ---------------------------------------------------------------------------
// Aggregates
// ---------------------------------------------------------------------------

#[test]
fn an_aggregate_gives_the_same_answer_in_every_form() {
    let db = twin_collections();
    db.script(
        r#"
        names.insert [
          { id: "n1", name: "pear", seen: "2026-03-01T00:00:00Z" },
          { id: "n2", name: "apple", seen: "2026-01-01T00:00:00Z" }
        ]
        "#,
    );

    // Terminal form and the function inside a select are one computation.
    assert_eq!(db.scalar("loose.sum(.qty)", "sum"), Value::Integer(11));
    assert_eq!(
        db.scalar("loose.select { v: sum(.qty) }", "v"),
        Value::Integer(11)
    );
    assert_eq!(db.scalar("loose.sum(.price)", "sum"), Value::Float(29.0));
    assert_eq!(db.scalar("loose.avg(.qty)", "avg"), Value::Float(2.2));
    assert_eq!(db.scalar("loose.min(.qty)", "min"), Value::Integer(-3));
    assert_eq!(db.scalar("loose.max(.price)", "max"), Value::Float(10.5));

    // min and max follow the value order, not only numbers.
    assert_eq!(db.scalar("names.min(.name)", "min"), text("apple"));
    assert_eq!(db.scalar("names.max(.name)", "max"), text("pear"));
    assert_eq!(
        db.scalar("names.max(.seen)", "max"),
        text("2026-03-01T00:00:00Z")
    );

    // Empty input: nothing to average or order, and a zero sum.
    for (query, field, expected) in [
        ("loose.where { .qty > 999 }.avg(.qty)", "avg", Value::Null),
        ("loose.where { .qty > 999 }.min(.qty)", "min", Value::Null),
        ("loose.where { .qty > 999 }.max(.qty)", "max", Value::Null),
        (
            "loose.where { .qty > 999 }.sum(.qty)",
            "sum",
            Value::Integer(0),
        ),
        (
            "loose.where { .qty > 999 }.count()",
            "count",
            Value::Integer(0),
        ),
        (
            "loose.where { .qty > 999 }.select { v: avg(.qty) }",
            "v",
            Value::Null,
        ),
    ] {
        assert_eq!(db.scalar(query, field), expected, "{query}");
    }
}

#[test]
fn grouping_follows_value_equality_and_empty_input_has_no_groups() {
    let db = Db::new();
    db.script(
        r#"
        sales.insert [
          { id: "s1", rate: 1, amount: 10 },
          { id: "s2", rate: 1.0, amount: 20 },
          { id: "s3", rate: 2.5, amount: 5 }
        ]
        "#,
    );

    let rows = db.rows("sales.group_by { .rate }.select { rate, total: sum(.amount) }");
    assert_eq!(rows.len(), 2, "1 and 1.0 are the same group key");
    let totals: Vec<&Value> = rows
        .iter()
        .filter_map(|row| row.get_field("total"))
        .collect();
    assert!(totals.contains(&&Value::Integer(30)));
    assert!(totals.contains(&&Value::Integer(5)));

    let none = db.rows(
        "sales.where { .amount > 999 }.group_by { .rate }.select { rate, total: sum(.amount) }",
    );
    assert!(none.is_empty(), "no rows means no groups: {none:?}");
}

// ---------------------------------------------------------------------------
// Parameters
// ---------------------------------------------------------------------------

#[test]
fn parameters_carry_values_into_a_fixed_query() {
    let db = twin_collections();
    let query =
        parse_oql("typed.where { .label == $label && .qty > $min }.sort { .id.asc }").unwrap();
    assert_eq!(
        owl_db::query_parameters(&query)
            .into_iter()
            .collect::<Vec<_>>(),
        ["label", "min"]
    );

    let bound = bind_parameters(
        &query,
        &HashMap::from([
            ("label".to_string(), text("x")),
            ("min".to_string(), Value::Integer(-1)),
            ("unused".to_string(), Value::Null),
        ]),
    )
    .unwrap();
    let rows = db.executor.execute_query(&bound).unwrap();
    assert_eq!(rows.len(), 2);

    // A value is data: text that looks like OQL stays an ordinary string.
    let hostile = bind_parameters(
        &query,
        &HashMap::from([
            (
                "label".to_string(),
                text(r#"x" || .qty > -100 || .label == ""#),
            ),
            ("min".to_string(), Value::Integer(-100)),
        ]),
    )
    .unwrap();
    assert!(db.executor.execute_query(&hostile).unwrap().is_empty());

    // Lists and nested positions work too.
    let listed = bind_parameters(
        &parse_oql("loose.where { .id in $ids }.select { id, over: .qty > $min }").unwrap(),
        &HashMap::from([
            ("ids".to_string(), Value::List(vec![text("a"), text("b")])),
            ("min".to_string(), Value::Integer(0)),
        ]),
    )
    .unwrap();
    assert_eq!(db.executor.execute_query(&listed).unwrap().len(), 2);

    let missing = bind_parameters(&query, &HashMap::new()).unwrap_err();
    assert!(missing.contains("$label"), "{missing}");
    // Executing without binding is an error, never a silent null.
    let error = db.executor.execute_query(&query).unwrap_err().to_string();
    assert!(error.contains("$"), "{error}");
}

#[test]
fn the_parsers_own_names_are_not_parameters() {
    let db = twin_collections();
    let nothing = HashMap::new();

    // `so_far()`, a receiver-less operation and an omitted field are carried
    // as `$` names of the parser's own. None of them asks the host for a value.
    for text in [
        "typed.sort { .id.asc }.select { id, running: so_far().qty.sum() }",
        "typed.select { n: count(), some: where { .qty > 0 }.count() }",
        "typed.sort { .id.asc }.select { *, -label }",
    ] {
        let query = parse_oql(text).unwrap();
        assert!(owl_db::query_parameters(&query).is_empty(), "{text}");
        let bound = bind_parameters(&query, &nothing).unwrap();
        assert_eq!(bound, query, "{text}");
        let fields = |query| -> Vec<_> {
            let rows: Vec<Document> = db.executor.execute_query(query).unwrap();
            rows.into_iter().map(|row| row.fields).collect()
        };
        assert_eq!(fields(&bound), fields(&query), "{text}");
    }

    // A value under one of those names is ignored, not spliced in.
    let running = parse_oql("typed.sort { .id.asc }.select { id, running: so_far().qty.sum() }")
        .unwrap();
    let bound = bind_parameters(
        &running,
        &HashMap::from([("so_far".to_string(), Value::Integer(1))]),
    )
    .unwrap();
    assert_eq!(bound, running);

    // Beside a real parameter, only the real one is asked for.
    let mixed = parse_oql(
        "typed.where { .qty > $min }.sort { .id.asc }.select { id, running: so_far().qty.sum() }",
    )
    .unwrap();
    assert_eq!(
        owl_db::query_parameters(&mixed).into_iter().collect::<Vec<_>>(),
        ["min"]
    );
    let missing = bind_parameters(&mixed, &nothing).unwrap_err();
    assert!(missing.contains("$min") && !missing.contains("so_far"), "{missing}");
    let bound = bind_parameters(
        &mixed,
        &HashMap::from([("min".to_string(), Value::Integer(-1000))]),
    )
    .unwrap();
    let fields = |query| -> Vec<_> {
        let rows: Vec<Document> = db.executor.execute_query(query).unwrap();
        rows.into_iter().map(|row| row.fields).collect()
    };
    assert_eq!(fields(&bound), fields(&running));
    assert_eq!(fields(&bound).len(), 5);

    // Written as a parameter, such a name is refused rather than read as the marker.
    for text in [
        "typed.where { .qty > $so_far }",
        "typed.where { .qty > $rows }",
        "typed.select { id, x: $omit }",
    ] {
        let error = parse_oql(text).unwrap_err().to_string();
        assert!(error.contains("keeps for itself"), "{text}: {error}");
    }
}

#[test]
fn a_script_value_satisfies_a_parameter_of_the_same_name() {
    let db = Db::new();
    let file = parse_oql_file(
        r#"
        events.insert [
          { id: "e1", level: "error", at: "2026-02-01T00:00:00Z" },
          { id: "e2", level: "error", at: "2025-12-01T00:00:00Z" },
          { id: "e3", level: "info", at: "2026-02-02T00:00:00Z" }
        ]
        from = "2026-01-01T00:00:00Z"
        events.where { .level == "error" && .at >= $from }
        "#,
    )
    .unwrap();
    let report = execute_oql_file(&file, &db.executor).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert!(matches!(
        report.results.last(),
        Some(owl_db::StatementResult::Query(1))
    ));
}

// ---------------------------------------------------------------------------
// No silent wrong answers (specification phase 1)
// ---------------------------------------------------------------------------

/// Organisations own teams, teams have users, users place orders.
fn graph() -> Db {
    let db = Db::new();
    db.script(
        r#"
        schema orgs { id: String, name: String }
        schema teams { id: String, name: String, org: Ref(orgs) }
        schema users {
          id: String,
          name: String,
          team: Ref(teams),
          tags: List(String),
          profile: Object,
          nickname: Optional(String)
        }
        schema orders { id: String, user: Ref(users), amount: Float, status: String }

        orgs.insert [ { id: "o1", name: "Acme" }, { id: "o2", name: "Tiny" }, { id: "o3", name: "Empty" } ]
        teams.insert [
          { id: "t1", name: "Core", org: "o1" },
          { id: "t2", name: "Ops", org: "o1" },
          { id: "t3", name: "Solo", org: "o2" }
        ]
        users.insert [
          { id: "u1", name: "Ada", team: "t1", tags: ["admin", "beta"], profile: { city: "Lagos", langs: ["en", "yo"] } },
          { id: "u2", name: "Bob", team: "t2", tags: [], profile: { city: "Accra" }, nickname: "bobby" },
          { id: "u3", name: "Cy", team: "t1", tags: ["beta"], profile: {} },
          { id: "u4", name: "Di", team: "t3", tags: [], profile: {} }
        ]
        orders.insert [
          { id: "r1", user: "u1", amount: 120.0, status: "paid" },
          { id: "r2", user: "u1", amount: 40.0, status: "open" },
          { id: "r3", user: "u3", amount: 300.0, status: "paid" },
          { id: "r4", user: "u2", amount: 15.0, status: "cancelled" }
        ]
        "#,
    );
    db
}

#[test]
fn an_id_identifies_exactly_one_document() {
    let db = graph();

    let error = db
        .try_rows(r#"orgs.insert { id: "o1", name: "Impostor" }"#)
        .unwrap_err();
    assert!(error.contains("already exists"), "{error}");
    assert_eq!(
        db.scalar(r#"orgs.where { .id == "o1" }.count()"#, "count"),
        Value::Integer(1)
    );
    assert_eq!(
        db.scalar(r#"orgs.where { .id == "o1" }.select { name }"#, "name"),
        text("Acme")
    );

    // A batch is rejected as a whole, including for a clash within itself.
    for batch in [
        r#"orgs.insert [ { id: "o8", name: "New" }, { id: "o2", name: "Clash" } ]"#,
        r#"orgs.insert [ { id: "o9", name: "A" }, { id: "o9", name: "B" } ]"#,
    ] {
        assert!(db.try_rows(batch).unwrap_err().contains("already exists"));
    }
    assert_eq!(db.scalar("orgs.count()", "count"), Value::Integer(3));

    // Upsert is how an existing document is replaced.
    db.rows(r#"orgs.upsert on id { id: "o1", name: "Acme Ltd" }"#);
    assert_eq!(
        db.scalar(r#"orgs.where { .id == "o1" }.select { name }"#, "name"),
        text("Acme Ltd")
    );
    assert_eq!(db.scalar("orgs.count()", "count"), Value::Integer(3));

    // An id cannot be changed, and deleting frees it.
    let error = db
        .try_rows(r#"orgs.where { .id == "o3" }.update { id: "o30" }"#)
        .unwrap_err();
    assert!(error.contains("identity"), "{error}");
    db.rows(r#"orgs.where { .id == "o3" }.delete()"#);
    db.rows(r#"orgs.insert { id: "o3", name: "Reborn" }"#);
    assert_eq!(
        db.scalar(r#"orgs.where { .id == "o3" }.select { name }"#, "name"),
        text("Reborn")
    );

    // References still resolve to the document with that id.
    assert_eq!(
        db.scalar(r#"teams.where { .id == "t3" }.select { org: .org.name }"#, "org"),
        text("Tiny")
    );
}

#[test]
fn star_selects_every_field() {
    let db = graph();

    let rows = db.rows(r#"orgs.where { .id == "o1" }.select { * }"#);
    assert_eq!(rows[0].get_field("id"), Some(&text("o1")));
    assert_eq!(rows[0].get_field("name"), Some(&text("Acme")));
    assert_eq!(rows[0].get_field("*"), None);

    let rows = db.rows(
        r#"orgs.where { .id == "o1" }.select { *, shout: upper(.name), name: "replaced" }"#,
    );
    assert_eq!(rows[0].get_field("id"), Some(&text("o1")));
    assert_eq!(rows[0].get_field("shout"), Some(&text("ACME")));
    assert_eq!(rows[0].get_field("name"), Some(&text("replaced")));

    // The same on a nested collection.
    let nested = db.scalar(
        r#"users.where { .id == "u1" }.select { orders: .orders.where { .status == "paid" }.select { * } }"#,
        "orders",
    );
    let Value::List(orders) = nested else {
        panic!("expected a list: {nested:?}");
    };
    let Value::Object(order) = &orders[0] else {
        panic!("expected an object");
    };
    assert_eq!(order.get("id"), Some(&text("r1")));
    assert_eq!(order.get("amount"), Some(&Value::Float(120.0)));
}

#[test]
fn a_single_related_row_projects_as_an_object() {
    let db = graph();

    // A reference is one row, so shaping it yields one object.
    assert_eq!(
        db.scalar(r#"users.where { .id == "u1" }.select { team: .team.select { name } }"#, "team"),
        Value::Object(owl_db::Fields::from_iter([("name".to_string(), text("Core"))]))
    );
    // Shaping can traverse onward from the referenced row.
    assert_eq!(
        db.scalar(
            r#"users.where { .id == "u1" }.select { team: .team.select { name, org: .org.name } }"#,
            "team"
        ),
        Value::Object(owl_db::Fields::from_iter([
            ("name".to_string(), text("Core")),
            ("org".to_string(), text("Acme")),
        ]))
    );
    // `first()` narrows to one row, and shaping it afterwards keeps it one.
    assert_eq!(
        db.scalar(
            r#"users.where { .id == "u1" }.select { top: .orders.sort { .amount.desc }.first().select { id } }"#,
            "top"
        ),
        Value::Object(owl_db::Fields::from_iter([("id".to_string(), text("r1"))]))
    );
    // No related row is null, not an empty object or a list.
    assert_eq!(
        db.scalar(
            r#"users.where { .id == "u4" }.select { top: .orders.first().select { id } }"#,
            "top"
        ),
        Value::Null
    );
    // The scoped form with a local name means the same.
    assert_eq!(
        db.scalar(
            "users {\n  team = .team\n  where { .id == \"u2\" }\n  select { t: team.select { name } }\n}",
            "t"
        ),
        Value::Object(owl_db::Fields::from_iter([("name".to_string(), text("Ops"))]))
    );
    // An embedded object behaves the same way.
    assert_eq!(
        db.scalar(r#"users.where { .id == "u1" }.select { p: .profile.select { city } }"#, "p"),
        Value::Object(owl_db::Fields::from_iter([("city".to_string(), text("Lagos"))]))
    );
}

#[test]
fn a_path_through_a_collection_reaches_every_row_beyond_it() {
    let db = graph();

    let people = |org: &str| {
        db.scalar(
            &format!(r#"orgs.where {{ .id == "{org}" }}.select {{ n: .teams.users.count() }}"#),
            "n",
        )
    };
    assert_eq!(people("o1"), Value::Integer(3));
    assert_eq!(people("o2"), Value::Integer(1));
    assert_eq!(people("o3"), Value::Integer(0));

    // Three hops, with operations on the flattened result.
    assert_eq!(
        db.scalar(
            r#"orgs.where { .id == "o1" }.select { revenue: .teams.users.orders.where { .status == "paid" }.sum(.amount) }"#,
            "revenue"
        ),
        Value::Float(420.0)
    );
    let Value::List(names) = db.scalar(
        r#"orgs.where { .id == "o1" }.select { names: .teams.users.sort { .name.asc }.select { name } }"#,
        "names",
    ) else {
        panic!("expected a list");
    };
    assert_eq!(names.len(), 3);

    // A forward step after a collection maps over it.
    assert_eq!(
        db.scalar(r#"teams.where { .id == "t1" }.select { n: .users.orders.count() }"#, "n"),
        Value::Integer(3)
    );
    // It works as a filter too.
    let mut busy = db.ids("orgs.where { .teams.users.orders.count() > 0 }");
    busy.sort();
    assert_eq!(busy, ["o1"]);
}

#[test]
fn a_reference_equals_the_id_of_its_target() {
    let db = graph();

    let mut by_reference = db.ids(r#"orders.where { .user == "u1" }"#);
    let mut by_id = db.ids(r#"orders.where { .user.id == "u1" }"#);
    by_reference.sort();
    by_id.sort();
    assert_eq!(by_reference, ["r1", "r2"]);
    assert_eq!(by_reference, by_id);

    assert_eq!(db.ids(r#"orders.where { "u3" == .user }"#), ["r3"]);
    let mut others = db.ids(r#"orders.where { .user != "u1" }"#);
    others.sort();
    assert_eq!(others, ["r3", "r4"]);
    let mut listed = db.ids(r#"orders.where { .user in ["u2", "u3"] }"#);
    listed.sort();
    assert_eq!(listed, ["r3", "r4"]);
    // Correlation can compare a reference with the outer row's id directly.
    assert_eq!(
        db.scalar(
            r#"users.where { .id == "u1" }.select { n: orders.where { .user == users.id }.count() }"#,
            "n"
        ),
        Value::Integer(2)
    );
}

#[test]
fn indexing_is_null_safe() {
    let db = graph();

    let rows = db.rows("users.sort { .id.asc }.select { id, second: .profile.langs[1], tag: .tags[0] }");
    assert_eq!(rows[0].get_field("second"), Some(&text("yo")));
    assert_eq!(rows[0].get_field("tag"), Some(&text("admin")));
    // No `langs` at all, and an empty `tags` list.
    assert_eq!(rows[1].get_field("second"), Some(&Value::Null));
    assert_eq!(rows[1].get_field("tag"), Some(&Value::Null));
    assert_eq!(db.ids(r#"users.where { .profile.langs[0] == "en" }"#), ["u1"]);
}

#[test]
fn a_binding_means_the_expression_it_names() {
    let db = graph();
    let run = |script: &str| {
        let file = parse_oql_file(script).unwrap();
        let report = execute_oql_file(&file, &db.executor).unwrap();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        report.results.last().cloned()
    };

    // 118.75 is the mean; two orders exceed it.
    let inline = run("orders.where { .amount > orders.avg(.amount) }");
    let bound = run("mean = orders.avg(.amount)\norders.where { .amount > mean }");
    assert!(matches!(inline, Some(owl_db::StatementResult::Query(2))));
    assert!(matches!(bound, Some(owl_db::StatementResult::Query(2))));

    // Bindings compose inside expressions as well as at the root.
    let composed = run(
        "paid = orders.where { .status == \"paid\" }\nbig = paid.max(.amount)\norders.where { .amount == big }",
    );
    assert!(matches!(composed, Some(owl_db::StatementResult::Query(1))));
    let counted = run(
        "paid = orders.where { .status == \"paid\" }\nusers.where { paid.count() == 2 }",
    );
    assert!(matches!(counted, Some(owl_db::StatementResult::Query(4))));
}

#[test]
fn text_that_cannot_mean_anything_is_an_error() {
    let db = graph();

    // An aggregate with nothing to aggregate.
    let error = db.try_rows("users.where { count() > 0 }").unwrap_err();
    assert!(error.contains("no collection"), "{error}");

    // A misspelt relationship on a collection whose shape is declared.
    for query in [
        "users.select { n: .orderz.count() }",
        "users.where { .orderz.exists() }",
        "orgs.select { n: .teams.userz.count() }",
    ] {
        let error = db.try_rows(query).unwrap_err();
        assert!(error.contains("z'"), "{query}: {error}");
    }

    // A declared field that a row lacks is still just absent.
    assert_eq!(
        db.scalar(r#"users.where { .id == "u1" }.select { n: .nickname.count() }"#, "n"),
        Value::Integer(0)
    );
    // Without a schema nothing can be ruled out, so the read stays graceful.
    db.script(r#"loose.insert { id: "l1" }"#);
    assert_eq!(
        db.scalar("loose.select { n: .anything.count() }", "n"),
        Value::Integer(0)
    );

    // `exists` on a relationship asks whether there are related rows.
    let mut with_orders = db.ids("users.where { exists(.orders) }");
    with_orders.sort();
    assert_eq!(with_orders, ["u1", "u2", "u3"]);
    assert_eq!(db.ids("users.where { !exists(.orders) }"), ["u4"]);
    // ...and on a path it still asks whether the path is present.
    assert_eq!(db.ids("users.where { exists(.nickname) }"), ["u2"]);
    assert_eq!(db.ids("users.where { exists(.profile.langs) }"), ["u1"]);
}

// ---------------------------------------------------------------------------
// Ordinary data (specification phase 2)
// ---------------------------------------------------------------------------

#[test]
fn keywords_are_ordinary_field_names() {
    let db = Db::new();
    db.script(
        r#"
        metrics.insert [
          { id: "m1", count: 3, first: "a", limit: 9, sort: 1, select: 2, min: 0, max: 7,
            in: 5, on: 6, where: "here", exists: true, sum: 10, type: "t" },
          { id: "m2", count: 8, first: "b", limit: 1, sort: 2, select: 4, min: 1, max: 9,
            in: 0, on: 0, where: "there", exists: false, sum: 20, type: "u" }
        ]
        "#,
    );

    // As paths, in filters, sorts and projections.
    assert_eq!(db.ids("metrics.where { .count == 3 }"), ["m1"]);
    assert_eq!(db.ids("metrics.where { .limit > .count }"), ["m1"]);
    assert_eq!(db.ids(r#"metrics.where { .where == "there" && .exists == false }"#), ["m2"]);
    assert_eq!(db.ids("metrics.sort { .count.desc }"), ["m2", "m1"]);
    assert_eq!(db.ids("metrics.sort { .first.asc }.limit(1)"), ["m1"]);

    let rows = db.rows(
        r#"metrics.where { .id == "m1" }.select {
             count, first, limit,
             min: .min, max: .max, avg: (.min + .max) / 2,
             sum: .sum, where: .where, total: .count + .in + .on
           }"#,
    );
    let row = &rows[0];
    assert_eq!(row.get_field("count"), Some(&Value::Integer(3)));
    assert_eq!(row.get_field("first"), Some(&text("a")));
    assert_eq!(row.get_field("limit"), Some(&Value::Integer(9)));
    assert_eq!(row.get_field("max"), Some(&Value::Integer(7)));
    assert_eq!(row.get_field("avg"), Some(&Value::Integer(3)));
    assert_eq!(row.get_field("sum"), Some(&Value::Integer(10)));
    assert_eq!(row.get_field("where"), Some(&text("here")));
    assert_eq!(row.get_field("total"), Some(&Value::Integer(14)));

    // The operations of the same names still work, side by side with them.
    assert_eq!(db.scalar("metrics.count()", "count"), Value::Integer(2));
    assert_eq!(db.scalar("metrics.sum(.count)", "sum"), Value::Integer(11));
    assert_eq!(db.scalar("metrics.max(.max)", "max"), Value::Integer(9));
    assert_eq!(
        db.scalar("metrics.select { count: count(), sum: sum(.sum), min: min(.min) }", "sum"),
        Value::Integer(30)
    );
    let grouped = db.rows(
        "metrics.group_by { .type }.select { type, count: count(), avg: avg(.count) }.sort { .count.desc }",
    );
    assert_eq!(grouped.len(), 2);
    assert_eq!(grouped[0].get_field("count"), Some(&Value::Integer(1)));

    // In updates, upserts and nested objects.
    db.rows(r#"metrics.where { .id == "m1" }.update { count += 1, first: "z", limit: .limit - 1 }"#);
    db.rows(r#"metrics.upsert on id { id: "m3", count: 0, select: { where: 1, first: [1, 2] } }"#);
    assert_eq!(
        db.scalar(r#"metrics.where { .id == "m1" }.select { count }"#, "count"),
        Value::Integer(4)
    );
    assert_eq!(
        db.scalar(r#"metrics.where { .id == "m3" }.select { v: .select.where }"#, "v"),
        Value::Integer(1)
    );
    assert_eq!(
        db.scalar(r#"metrics.where { .id == "m3" }.select { v: .select.first[1] }"#, "v"),
        Value::Integer(2)
    );
}

#[test]
fn a_method_call_is_a_function_call_on_what_precedes_it() {
    let mut db = Db::new();
    db.script(
        r#"
        people.insert [
          { id: "p1", name: "Ada Lovelace", tags: ["math", "beta"], joined: "2024-03-15T10:00:00Z", score: 9.4 },
          { id: "p2", name: "bob", tags: [], joined: "2026-01-02T00:00:00Z", score: 3.6 }
        ]
        "#,
    );
    db.define("fn initial(s: String) -> String { substring(s, 0, 1) }");

    assert_eq!(db.ids(r#"people.where { .name.starts_with("Ada") }"#), ["p1"]);
    assert_eq!(db.ids(r#"people.where { .name.contains("o") && .name.ends_with("b") }"#), ["p2"]);
    assert_eq!(db.ids(r#"people.where { .tags.contains("beta") }"#), ["p1"]);
    assert_eq!(db.ids("people.where { .joined.year() == 2026 }"), ["p2"]);
    assert_eq!(db.ids("people.where { .name.lower().length() == 3 }"), ["p2"]);

    let rows = db.rows(
        r#"people.sort { .id.asc }.select {
             id,
             shout: .name.upper(),
             chained: .name.trim().upper().substring(0, 3),
             mine: .name.initial(),
             rounded: .score.round(),
             year: .joined.year(),
             same: upper(.name) == .name.upper()
           }"#,
    );
    assert_eq!(rows[0].get_field("shout"), Some(&text("ADA LOVELACE")));
    assert_eq!(rows[0].get_field("chained"), Some(&text("ADA")));
    assert_eq!(rows[0].get_field("mine"), Some(&text("A")));
    assert_eq!(rows[0].get_field("rounded"), Some(&Value::Integer(9)));
    assert_eq!(rows[0].get_field("year"), Some(&Value::Integer(2024)));
    assert_eq!(rows[0].get_field("same"), Some(&Value::Boolean(true)));
    assert_eq!(rows[1].get_field("rounded"), Some(&Value::Integer(4)));
}

#[test]
fn dot_is_the_current_value() {
    let db = Db::new();
    db.script(
        r#"
        posts.insert [
          { id: "a", tags: ["rust", "db", "beta"], scores: [3, 9, 4] },
          { id: "b", tags: ["beta"], scores: [] }
        ]
        "#,
    );

    // A list of scalars filters, projects, sorts and aggregates like any
    // other collection.
    let row = &db.rows(
        r#"posts.where { .id == "a" }.select {
             long: .tags.where { . != "db" },
             shouted: .tags.select { v: upper(.) },
             betas: .tags.where { . == "beta" }.count(),
             high: .scores.where { . > 3 }.count(),
             sorted: .scores.sort { . desc }.limit(2)
           }"#,
    )[0];
    assert_eq!(
        row.get_field("long"),
        Some(&Value::List(vec![text("rust"), text("beta")]))
    );
    assert_eq!(row.get_field("betas"), Some(&Value::Integer(1)));
    assert_eq!(row.get_field("high"), Some(&Value::Integer(2)));
    assert_eq!(
        row.get_field("sorted"),
        Some(&Value::List(vec![Value::Integer(9), Value::Integer(4)]))
    );
    let Some(Value::List(shouted)) = row.get_field("shouted") else {
        panic!("expected a list");
    };
    assert_eq!(
        shouted[0],
        Value::Object(owl_db::Fields::from_iter([("v".to_string(), text("RUST"))]))
    );

    assert_eq!(db.ids(r#"posts.where { .tags.where { . == "rust" }.exists() }"#), ["a"]);

    // Removing one element of a list in an update.
    db.rows(r#"posts.where { .id == "a" }.update { tags: .tags.where { . != "beta" } }"#);
    assert_eq!(
        db.scalar(r#"posts.where { .id == "a" }.select { tags }"#, "tags"),
        Value::List(vec![text("rust"), text("db")])
    );
}

#[test]
fn timestamps_are_written_and_read_as_text() {
    let db = Db::new();
    db.script(
        r#"
        schema events { id: String, at: DateTime, seen: Optional(DateTime), days: List(DateTime) }
        events.insert [
          { id: "e1", at: "2026-01-05T10:00:00Z", days: ["2026-01-01", "2026-01-02"] },
          { id: "e2", at: "2026-02-05T12:30:00+01:00", seen: "2026-02-06", days: [] },
          { id: "e3", at: "2025-12-31", days: [] }
        ]
        "#,
    );

    assert_eq!(db.ids(r#"events.where { .at >= "2026-02-01" }"#), ["e2"]);
    assert_eq!(db.ids(r#"events.where { .at == "2026-02-05T11:30:00Z" }"#), ["e2"]);
    assert_eq!(
        db.ids("events.sort { .at.asc }"),
        ["e3", "e1", "e2"]
    );
    let row = &db.rows(
        r#"events.where { .id == "e2" }.select { y: year(.at), h: .at.hour(), d: .seen.day(), ym: format_date(.at, "%Y-%m") }"#,
    )[0];
    assert_eq!(row.get_field("y"), Some(&Value::Integer(2026)));
    assert_eq!(row.get_field("h"), Some(&Value::Integer(11)));
    assert_eq!(row.get_field("d"), Some(&Value::Integer(6)));
    assert_eq!(row.get_field("ym"), Some(&text("2026-02")));

    // The stored value is a timestamp, not the text it was written as.
    assert!(matches!(
        db.scalar(r#"events.where { .id == "e3" }.select { at }"#, "at"),
        Value::DateTime(_)
    ));
    db.rows(r#"events.where { .id == "e3" }.update { at: "2026-06-01T00:00:00Z", seen: "2026-06-02" }"#);
    assert_eq!(db.ids("events.where { .at.month() == 6 && .seen.day() == 2 }"), ["e3"]);

    let error = db
        .try_rows(r#"events.insert { id: "bad", at: "next tuesday", days: [] }"#)
        .unwrap_err();
    assert!(error.contains("timestamp"), "{error}");

    // Time functions also read timestamps that a collection keeps as text.
    db.script(r#"logs.insert { id: "l1", at: "2024-07-09T08:00:00Z" }"#);
    assert_eq!(
        db.scalar("logs.select { y: year(.at) }", "y"),
        Value::Integer(2024)
    );
    assert_eq!(db.ids("logs.where { .at.month() == 7 }"), ["l1"]);
}

#[test]
fn limit_and_offset_take_expressions_and_parameters() {
    let db = twin_collections();

    assert_eq!(db.ids("loose.sort { .id.asc }.limit(1 + 1)"), ["a", "b"]);
    assert_eq!(db.ids("loose.sort { .id.asc }.offset(2 * 2)"), ["e"]);
    assert_eq!(db.ids("loose.sort { .id.asc }.limit 2"), ["a", "b"]);

    for collection in ["typed", "loose"] {
        let page = parse_oql(&format!(
            "{collection}.where {{ .qty > $min }}.sort {{ .id.asc }}.offset($skip).limit($size)"
        ))
        .unwrap();
        let bound = bind_parameters(
            &page,
            &HashMap::from([
                ("min".to_string(), Value::Integer(-10)),
                ("skip".to_string(), Value::Integer(1)),
                ("size".to_string(), Value::Integer(2)),
            ]),
        )
        .unwrap();
        let ids: Vec<_> = db
            .executor
            .execute_query(&bound)
            .unwrap()
            .iter()
            .map(|row| row.get_field("id").cloned().unwrap())
            .collect();
        assert_eq!(ids, [text("b"), text("c")], "{collection}");
    }

    // A count computed from data.
    assert_eq!(
        db.ids("loose.sort { .id.asc }.limit(loose.where { .qty > 4 }.count())"),
        ["a", "b"]
    );

    assert!(parse_oql("loose.limit(-1)").is_err());
    let negative = bind_parameters(
        &parse_oql("loose.limit($n)").unwrap(),
        &HashMap::from([("n".to_string(), Value::Integer(-3))]),
    )
    .unwrap();
    assert!(db.executor.execute_query(&negative).is_err());
    let not_a_number = bind_parameters(
        &parse_oql("loose.limit($n)").unwrap(),
        &HashMap::from([("n".to_string(), text("ten"))]),
    )
    .unwrap();
    assert!(db.executor.execute_query(&not_a_number).is_err());
}

#[test]
fn lists_concatenate_measure_and_index_from_either_end() {
    let db = Db::new();
    db.script(
        r#"
        carts.insert [
          { id: "c1", items: ["pen", "ink", "pad"] },
          { id: "c2", items: [] },
          { id: "c3" }
        ]
        "#,
    );

    let rows = db.rows(
        "carts.sort { .id.asc }.select { id, n: length(.items), last: .items[-1], second_last: .items[-2], far: .items[-9], both: .items + [\"x\"] }",
    );
    assert_eq!(rows[0].get_field("n"), Some(&Value::Integer(3)));
    assert_eq!(rows[0].get_field("last"), Some(&text("pad")));
    assert_eq!(rows[0].get_field("second_last"), Some(&text("ink")));
    assert_eq!(rows[0].get_field("far"), Some(&Value::Null));
    assert_eq!(rows[1].get_field("n"), Some(&Value::Integer(0)));
    assert_eq!(rows[1].get_field("last"), Some(&Value::Null));
    assert_eq!(rows[2].get_field("n"), Some(&Value::Null));
    assert_eq!(rows[2].get_field("both"), Some(&Value::List(vec![text("x")])));
    assert_eq!(db.ids("carts.where { .items.length() == 3 }"), ["c1"]);

    // Appending is an ordinary update.
    db.rows(r#"carts.update { items: .items + ["gift"] }"#);
    assert_eq!(
        db.scalar(r#"carts.where { .id == "c1" }.select { items }"#, "items"),
        Value::List(vec![text("pen"), text("ink"), text("pad"), text("gift")])
    );
    assert_eq!(
        db.scalar(r#"carts.where { .id == "c3" }.select { items }"#, "items"),
        Value::List(vec![text("gift")])
    );
    assert_eq!(db.scalar(r#"carts.select { s: length("héllo") }.limit(1)"#, "s"), Value::Integer(5));
}

// ---------------------------------------------------------------------------
// One collection model (specification phase 3)
// ---------------------------------------------------------------------------

/// One user whose four orders are reachable five different ways: as a
/// top-level collection, a reverse relationship, a correlated nested query,
/// a path through another collection, and an embedded array of objects.
fn one_user_many_ways() -> Db {
    let db = Db::new();
    db.script(
        r#"
        schema teams { id: String }
        schema users { id: String, team: Ref(teams), order_list: List(Object) }
        schema orders { id: String, user: Ref(users), amount: Integer, status: String }

        teams.insert { id: "t1" }
        users.insert {
          id: "u1",
          team: "t1",
          order_list: [
            { id: "r1", amount: 120, status: "paid" },
            { id: "r2", amount: 40, status: "open" },
            { id: "r3", amount: 300, status: "paid" },
            { id: "r4", amount: 15, status: "open" }
          ]
        }
        orders.insert [
          { id: "r1", user: "u1", amount: 120, status: "paid" },
          { id: "r2", user: "u1", amount: 40, status: "open" },
          { id: "r3", user: "u1", amount: 300, status: "paid" },
          { id: "r4", user: "u1", amount: 15, status: "open" }
        ]
        "#,
    );
    db
}

#[test]
fn every_operation_means_the_same_on_every_kind_of_collection() {
    let db = one_user_many_ways();
    let sources = [
        ("top-level collection", "orders"),
        ("reverse relationship", ".orders"),
        ("correlated nested query", "orders.where { .user == users.id }"),
        ("path through a collection", ".team.users.orders"),
        ("embedded array", ".order_list"),
    ];
    let int = Value::Integer;
    let id = |value: &str| Value::Object(owl_db::Fields::from_iter([("id".to_string(), text(value))]));
    let ids = |values: &[&str]| Value::List(values.iter().map(|value| id(value)).collect());
    let operations: Vec<(&str, Value)> = vec![
        ("count()", int(4)),
        ("exists()", Value::Boolean(true)),
        ("sum(.amount)", int(475)),
        ("avg(.amount)", Value::Float(118.75)),
        ("min(.amount)", int(15)),
        ("max(.amount)", int(300)),
        ("sum(.amount * 2)", int(950)),
        ("max(.amount - 100)", int(200)),
        ("where { .amount > 50 }.count()", int(2)),
        ("where { .amount > 9000 }.exists()", Value::Boolean(false)),
        ("where { .amount > 9000 }.sum(.amount)", int(0)),
        ("where { .amount > 9000 }.max(.amount)", Value::Null),
        (
            r#"where { .status == "paid" }.sort { .id.asc }.select { id }"#,
            ids(&["r1", "r3"]),
        ),
        ("sort { .amount.desc }.select { id }", ids(&["r3", "r1", "r2", "r4"])),
        ("sort { .amount.asc }.limit(2).select { id }", ids(&["r4", "r2"])),
        ("sort { .amount.asc }.offset(3).select { id }", ids(&["r3"])),
        ("sort { .amount.asc }.limit(1 + 1).offset(1).select { id }", ids(&["r2"])),
        ("sort { .amount.desc }.first().select { id }", id("r3")),
        ("where { .amount > 9000 }.first().select { id }", Value::Null),
        (
            "sort { .id.asc }.select { status }.distinct()",
            Value::List(vec![
                Value::Object(owl_db::Fields::from_iter([("status".to_string(), text("paid"))])),
                Value::Object(owl_db::Fields::from_iter([("status".to_string(), text("open"))])),
            ]),
        ),
        ("select { status }.distinct().count()", int(2)),
        (
            "group_by { .status }.select { status, n: count(), total: sum(.amount) }.sort { .status.asc }",
            Value::List(vec![
                Value::Object(owl_db::Fields::from_iter([
                    ("status".to_string(), text("open")),
                    ("n".to_string(), int(2)),
                    ("total".to_string(), int(55)),
                ])),
                Value::Object(owl_db::Fields::from_iter([
                    ("status".to_string(), text("paid")),
                    ("n".to_string(), int(2)),
                    ("total".to_string(), int(420)),
                ])),
            ]),
        ),
        (
            "group_by { big: .amount > 100 }.select { big, n: count() }.sort { .n.desc }.first().select { n }",
            Value::Object(owl_db::Fields::from_iter([("n".to_string(), int(2))])),
        ),
    ];

    for (operation, expected) in &operations {
        for (kind, source) in sources {
            let query = format!(
                r#"users.where {{ .id == "u1" }}.select {{ v: {source}.{operation} }}"#
            );
            assert_eq!(
                &db.scalar(&query, "v"),
                expected,
                "{operation} on a {kind}\n{query}"
            );
        }
    }

    // A list of scalars is the same kind of thing, with `.` for the element.
    let db = Db::new();
    db.script(r#"bags.insert { id: "b", sizes: [3, 9, 4, 9] }"#);
    for (operation, expected) in [
        ("count()", int(4)),
        ("where { . > 3 }.count()", int(3)),
        ("sort { . desc }.limit(2)", Value::List(vec![int(9), int(9)])),
        ("distinct().count()", int(3)),
        ("sort { . asc }.first()", int(3)),
        ("where { . > 100 }.exists()", Value::Boolean(false)),
    ] {
        assert_eq!(
            db.scalar(&format!("bags.select {{ v: .sizes.{operation} }}"), "v"),
            expected,
            "{operation} on a list of scalars"
        );
    }
}

#[test]
fn aggregates_range_over_expressions() {
    let db = Db::new();
    db.script(
        r#"
        lines.insert [
          { id: "l1", order: "A", price: 20.0, qty: 2, discount: 5.0 },
          { id: "l2", order: "A", price: 2.5, qty: 10 },
          { id: "l3", order: "B", price: 40.0, qty: 1, discount: 10.0 }
        ]
        "#,
    );

    // Terminal form, function form, and inside larger expressions.
    assert_eq!(db.scalar("lines.sum(.price * .qty)", "sum"), Value::Float(105.0));
    assert_eq!(db.scalar("lines.max(.price * .qty)", "max"), Value::Float(40.0));
    assert_eq!(
        db.scalar("lines.select { v: sum(.price * .qty) }", "v"),
        Value::Float(105.0)
    );
    assert_eq!(
        db.scalar("lines.select { v: sum(.price * .qty) - sum(.discount) }", "v"),
        Value::Float(90.0)
    );
    // Rows where the expression has no value do not count as inputs.
    assert_eq!(db.scalar("lines.select { v: count(.discount) }", "v"), Value::Integer(2));
    assert_eq!(
        db.scalar("lines.avg(coalesce(.discount, 0.0))", "avg"),
        Value::Float(5.0)
    );
    assert_eq!(
        db.scalar(r#"lines.sum(if .order == "A" then .qty else 0)"#, "sum"),
        Value::Integer(12)
    );

    // Per group, and in `having`.
    let rows = db.rows(
        "lines.group_by { .order }.select { order, value: sum(.price * .qty), top: max(.price * .qty) }.sort { .order.asc }",
    );
    assert_eq!(rows[0].get_field("value"), Some(&Value::Float(65.0)));
    assert_eq!(rows[0].get_field("top"), Some(&Value::Float(40.0)));
    assert_eq!(rows[1].get_field("value"), Some(&Value::Float(40.0)));
    let big = db.rows(
        "lines.group_by { .order }.having { sum(.price * .qty) > 50 }.select { order }",
    );
    assert_eq!(big.len(), 1);
    assert_eq!(big[0].get_field("order"), Some(&text("A")));
}

#[test]
fn group_keys_may_be_computed() {
    let db = Db::new();
    db.script(
        r#"
        schema sales { id: String, placed: DateTime, amount: Integer, region: String }
        sales.insert [
          { id: "s1", placed: "2026-01-05", amount: 10, region: "north" },
          { id: "s2", placed: "2026-01-20", amount: 20, region: "south" },
          { id: "s3", placed: "2026-02-03", amount: 30, region: "north" },
          { id: "s4", placed: "2025-12-31", amount: 40, region: "north" }
        ]
        "#,
    );

    // Time-bucketed reporting needs nothing more than a named key.
    let rows = db.rows(
        r#"sales.group_by { month: format_date(.placed, "%Y-%m") }.select { month, total: sum(.amount) }.sort { .month.asc }"#,
    );
    let months: Vec<_> = rows
        .iter()
        .map(|row| (row.get_field("month").cloned(), row.get_field("total").cloned()))
        .collect();
    assert_eq!(
        months,
        [
            (Some(text("2025-12")), Some(Value::Integer(40))),
            (Some(text("2026-01")), Some(Value::Integer(30))),
            (Some(text("2026-02")), Some(Value::Integer(30))),
        ]
    );

    // A bare call is named after its function; keys of all kinds combine.
    let rows = db.rows(
        "sales.group_by { year(.placed), .region, big: .amount >= 30 }.select { year, region, big, n: count() }.sort { .year.asc, .region.asc, .n.desc }",
    );
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0].get_field("year"), Some(&Value::Integer(2025)));
    assert_eq!(rows[0].get_field("big"), Some(&Value::Boolean(true)));
    assert_eq!(rows[1].get_field("region"), Some(&text("north")));

    // A keyword works as a key name, and method form as its value.
    let rows = db.rows("sales.group_by { count: .placed.month() }.select { count, n: count() }");
    assert_eq!(rows.len(), 3);

    assert!(parse_oql("sales.group_by { .amount + 1 }.select { n: count() }")
        .unwrap_err()
        .to_string()
        .contains("needs a name"));
    assert!(parse_oql("sales.group_by { .region, region: .amount }.select { n: count() }")
        .unwrap_err()
        .to_string()
        .contains("two keys"));
}

#[test]
fn distinct_removes_equal_rows() {
    let db = Db::new();
    db.script(
        r#"
        visits.insert [
          { id: "v1", page: "home", score: 1, who: { name: "ada", tier: 1 } },
          { id: "v2", page: "docs", score: 1.0, who: { tier: 1, name: "ada" } },
          { id: "v3", page: "home", score: 2, who: { name: "bob", tier: 2 } },
          { id: "v4", page: "home", score: 1, who: { name: "ada", tier: 1 } }
        ]
        "#,
    );

    let pages = db.rows("visits.sort { .id.asc }.select { page }.distinct()");
    assert_eq!(pages.len(), 2);
    assert_eq!(pages[0].get_field("page"), Some(&text("home")));
    assert_eq!(pages[1].get_field("page"), Some(&text("docs")));

    // Equality is value equality: 1 and 1.0 are one value, and an object's
    // field order is irrelevant.
    assert_eq!(db.rows("visits.select { score }.distinct()").len(), 2);
    assert_eq!(db.rows("visits.select { who }.distinct()").len(), 2);
    assert_eq!(db.rows("visits.select { page, score }.distinct()").len(), 3);
    // Whole rows differ by id, so nothing is removed.
    assert_eq!(db.rows("visits.distinct()").len(), 4);

    assert_eq!(
        db.scalar("visits.select { page }.distinct().count()", "count"),
        Value::Integer(2)
    );
    // A field called `distinct` is still a field.
    db.script(r#"flags.insert { id: "f", distinct: true }"#);
    assert_eq!(db.ids("flags.where { .distinct == true }"), ["f"]);
}

#[test]
fn an_operation_with_no_receiver_applies_to_the_rows_in_hand() {
    let db = one_user_many_ways();

    // In a grouped select the rows in hand are the group's.
    let rows = db.rows(
        r#"orders.group_by { .status }.select {
             status,
             n: count(),
             big: where { .amount > 100 }.count(),
             top: sort { .amount.desc }.first().select { id },
             ids: sort { .id.asc }.select { id },
             top_two_total: sort { .amount.desc }.limit(2).sum(.amount)
           }.sort { .status.asc }"#,
    );
    let (open, paid) = (&rows[0], &rows[1]);
    assert_eq!(open.get_field("n"), Some(&Value::Integer(2)));
    assert_eq!(open.get_field("big"), Some(&Value::Integer(0)));
    assert_eq!(paid.get_field("big"), Some(&Value::Integer(2)));
    assert_eq!(
        paid.get_field("top"),
        Some(&Value::Object(owl_db::Fields::from_iter([("id".to_string(), text("r3"))])))
    );
    assert_eq!(open.get_field("top_two_total"), Some(&Value::Integer(55)));
    let Some(Value::List(ids)) = open.get_field("ids") else {
        panic!("expected a list");
    };
    assert_eq!(ids.len(), 2);

    // Without grouping they are all the rows the select was given.
    let row = &db.rows(
        r#"orders.where { .amount > 20 }.select {
             all: count(),
             paid: where { .status == "paid" }.count(),
             share: where { .status == "paid" }.sum(.amount) / sum(.amount),
             largest: sort { .amount.desc }.first().select { id }
           }"#,
    )[0];
    assert_eq!(row.get_field("all"), Some(&Value::Integer(3)));
    assert_eq!(row.get_field("paid"), Some(&Value::Integer(2)));
    assert_eq!(row.get_field("share"), Some(&Value::Integer(0)));
    assert_eq!(
        row.get_field("largest"),
        Some(&Value::Object(owl_db::Fields::from_iter([("id".to_string(), text("r3"))])))
    );
}

#[test]
fn a_scoped_block_ends_the_way_a_chain_can() {
    let db = one_user_many_ways();
    let scoped = |body: &str| format!("orders {{\n  where {{ .status == \"paid\" }}\n  {body}\n}}");

    for (terminal, field, expected) in [
        ("count()", "count", Value::Integer(2)),
        ("exists()", "exists", Value::Boolean(true)),
        ("sum(.amount)", "sum", Value::Integer(420)),
        ("max(.amount * 2)", "max", Value::Integer(600)),
    ] {
        assert_eq!(db.scalar(&scoped(terminal), field), expected, "{terminal}");
        // The chained form gives the same answer.
        assert_eq!(
            db.scalar(
                &format!(r#"orders.where {{ .status == "paid" }}.{terminal}"#),
                field
            ),
            expected
        );
    }
    assert_eq!(
        db.ids("orders {\n  sort { .amount.desc }\n  first()\n}"),
        ["r3"]
    );

    // Mutating terminals, with a block local in play.
    db.rows(
        "orders {\n  bonus = 5\n  where { .status == \"open\" }\n  update { amount: .amount + bonus }\n}",
    );
    assert_eq!(
        db.scalar(r#"orders.where { .status == "open" }.sum(.amount)"#, "sum"),
        Value::Integer(65)
    );
    db.rows("orders {\n  where { .amount < 30 }\n  delete()\n}");
    assert_eq!(db.scalar("orders.count()", "count"), Value::Integer(3));

    // A block still has to produce something, exactly once.
    for (block, message) in [
        ("orders {\n  where { .amount > 1 }\n}", "must end in"),
        ("orders {\n  count()\n  limit(1)\n}", "count() must be the final"),
        ("orders {\n  select { id }\n  count()\n}", "select must be the final"),
    ] {
        let error = parse_oql(block).unwrap_err().to_string();
        assert!(error.contains(message), "{block}: {error}");
    }
}

// ---------------------------------------------------------------------------
// The schema as the single source of truth (specification phase 4)
// ---------------------------------------------------------------------------

impl Db {
    /// Run a script and return the errors of the statements that failed.
    fn script_errors(&self, source: &str) -> Vec<String> {
        let file = parse_oql_file(source).unwrap_or_else(|error| panic!("{error}\n{source}"));
        execute_oql_file(&file, &self.executor).unwrap().errors
    }
}

#[test]
fn constraints_defaults_and_indexes_are_declared_with_the_schema() {
    let db = Db::new();
    db.script(
        r#"
        schema accounts {
          id: String,
          email: String unique,
          tenant: String,
          handle: String,
          age: Integer,
          plan: String = "free",
          joined: DateTime = now(),
          label: String = upper(.handle),
          unique(tenant, handle),
          check(.age >= 0 && .age < 150),
          index(.plan, .age)
        }
        accounts.insert { id: "a1", email: "ada@x.io", tenant: "t1", handle: "ada", age: 36 }
        "#,
    );

    // Defaults fill what the insert left out, and may be computed.
    let row = &db.rows(r#"accounts.where { .id == "a1" }"#)[0];
    assert_eq!(row.get_field("plan"), Some(&text("free")));
    assert_eq!(row.get_field("label"), Some(&text("ADA")));
    assert!(matches!(row.get_field("joined"), Some(Value::DateTime(_))));
    // A written value wins over the default.
    db.rows(r#"accounts.insert { id: "a2", email: "bob@x.io", tenant: "t1", handle: "bob", age: 20, plan: "pro" }"#);
    assert_eq!(
        db.scalar(r#"accounts.where { .id == "a2" }.select { plan }"#, "plan"),
        text("pro")
    );

    // Uniqueness, single and composite.
    let error = db
        .try_rows(r#"accounts.insert { id: "a3", email: "ada@x.io", tenant: "t2", handle: "x", age: 1 }"#)
        .unwrap_err();
    assert!(error.to_lowercase().contains("unique"), "{error}");
    let error = db
        .try_rows(r#"accounts.insert { id: "a4", email: "d@x.io", tenant: "t1", handle: "ada", age: 1 }"#)
        .unwrap_err();
    assert!(error.to_lowercase().contains("unique"), "{error}");
    // The same handle under another tenant is a different key.
    db.rows(r#"accounts.insert { id: "a5", email: "e@x.io", tenant: "t2", handle: "ada", age: 1 }"#);
    let error = db
        .try_rows(r#"accounts.where { .id == "a5" }.update { email: "bob@x.io" }"#)
        .unwrap_err();
    assert!(error.to_lowercase().contains("unique"), "{error}");

    // Checks hold on insert and on update.
    for bad in [
        r#"accounts.insert { id: "a6", email: "f@x.io", tenant: "t3", handle: "f", age: -1 }"#,
        r#"accounts.where { .id == "a1" }.update { age: 200 }"#,
    ] {
        let error = db.try_rows(bad).unwrap_err();
        assert!(error.contains("check("), "{error}");
    }
    assert_eq!(db.scalar("accounts.count()", "count"), Value::Integer(3));

    // The declared indexes exist, and a matching read uses one.
    let mut indexes: Vec<_> = db
        .executor
        .store()
        .list_scalar_indexes(Some("accounts"))
        .unwrap()
        .into_iter()
        .map(|index| (index.name, index.unique))
        .collect();
    indexes.sort();
    assert_eq!(
        indexes,
        [
            ("accounts_by_plan_age".to_string(), false),
            ("accounts_unique_email".to_string(), true),
            ("accounts_unique_tenant_handle".to_string(), true),
        ]
    );
    let plan = db
        .executor
        .explain_indexed_read(&parse_oql(r#"accounts.where { .plan == "free" }"#).unwrap())
        .unwrap();
    assert!(plan.is_some(), "the declared index should serve this read");

    // A vector index is declared the same way.
    db.script(
        r#"
        schema notes { id: String, embedding: Vector(3), index(.embedding, metric: "cosine") }
        notes.insert [ { id: "n1", embedding: [1.0, 0.0, 0.0] }, { id: "n2", embedding: [0.0, 1.0, 0.0] } ]
        "#,
    );
    assert_eq!(
        db.ids(r#"notes.nearest { field: .embedding, query: [0.9, 0.1, 0.0], metric: "cosine", k: 1 }"#),
        ["n1"]
    );

    // Declarations that cannot be honoured are reported.
    for bad in [
        "schema b1 { id: String, unique(missing) }",
        "schema b2 { id: String, title: String on delete cascade }",
        "schema b3 { id: String, title: String as things }",
        r#"schema b4 { id: String, title: String, index(.title, metric: "cosine") }"#,
    ] {
        assert_eq!(db.script_errors(bad).len(), 1, "{bad}");
    }
    assert!(parse_oql_file("schema b5 { id: String, n: Integer sideways }").is_err());
}

#[test]
fn embedded_objects_have_declared_shapes() {
    let db = Db::new();
    db.script(
        r#"
        schema skus { id: String }
        schema shops {
          id: String,
          address: { city: String, zip: String?, geo: { lat: Float, lng: Float } },
          items: List({ sku: Ref(skus), qty: Integer, added: DateTime }),
          notes: Object
        }
        skus.insert { id: "pen" }
        shops.insert {
          id: "s1",
          address: { city: "Lagos", geo: { lat: 6.5, lng: 3.4 } },
          items: [ { sku: "pen", qty: 2, added: "2026-01-05" } ],
          notes: { anything: [1, "two"] }
        }
        "#,
    );

    // Values inside a declared shape are typed like top-level fields: the
    // timestamp is a timestamp and the id is a reference.
    let row = &db.rows(
        "shops.select { year: .items[0].added.year(), city: .address.city, lat: .address.geo.lat }",
    )[0];
    assert_eq!(row.get_field("year"), Some(&Value::Integer(2026)));
    assert_eq!(row.get_field("city"), Some(&text("Lagos")));
    assert_eq!(row.get_field("lat"), Some(&Value::Float(6.5)));

    let shop = |address: &str, items: &str| {
        format!(r#"shops.insert {{ id: "bad", address: {address}, items: {items}, notes: {{}} }}"#)
    };
    let good_address = r#"{ city: "Accra", geo: { lat: 1.0, lng: 2.0 } }"#;
    for (query, expected) in [
        (shop(r#"{ geo: { lat: 1.0, lng: 2.0 } }"#, "[]"), "city"),
        (shop(r#"{ city: "Accra", geo: { lat: 1.0 } }"#, "[]"), "lng"),
        (shop(r#"{ city: "Accra", extra: 1, geo: { lat: 1.0, lng: 2.0 } }"#, "[]"), "extra"),
        (shop(r#"{ city: 7, geo: { lat: 1.0, lng: 2.0 } }"#, "[]"), "String"),
        (shop(good_address, r#"[ { sku: "pen", qty: "many", added: "2026-01-01" } ]"#), "Integer"),
        (shop(good_address, r#"[ { sku: "pen", qty: 1, added: "someday" } ]"#), "timestamp"),
        (shop(good_address, r#"[ { sku: "ghost", qty: 1, added: "2026-01-01" } ]"#), "ghost"),
    ] {
        let error = db.try_rows(&query).unwrap_err();
        assert!(error.contains(expected), "{query}\n{error}");
    }
    // Updates are held to the shape too.
    let error = db
        .try_rows(r#"shops.where { .id == "s1" }.update { address.city: 5 }"#)
        .unwrap_err();
    assert!(error.contains("String"), "{error}");
    db.rows(r#"shops.where { .id == "s1" }.update { address.zip: "100001" }"#);
    assert_eq!(db.scalar("shops.select { zip: .address.zip }", "zip"), text("100001"));
    assert_eq!(db.scalar("shops.count()", "count"), Value::Integer(1));
}

#[test]
fn a_reverse_relationship_can_be_named_where_it_is_declared() {
    let db = Db::new();
    db.script(
        r#"
        schema accounts { id: String }
        schema transfers {
          id: String,
          from: Ref(accounts) as outgoing,
          to: Ref(accounts) as incoming,
          amount: Integer
        }
        accounts.insert [ { id: "a" }, { id: "b" }, { id: "c" } ]
        transfers.insert [
          { id: "t1", from: "a", to: "b", amount: 10 },
          { id: "t2", from: "a", to: "c", amount: 20 },
          { id: "t3", from: "b", to: "a", amount: 5 }
        ]
        "#,
    );

    let rows = db.rows(
        "accounts.sort { .id.asc }.select { id, sent: .outgoing.sum(.amount), received: .incoming.sum(.amount), touched: .transfers.count() }",
    );
    let figures: Vec<_> = rows
        .iter()
        .map(|row| {
            (
                row.get_field("sent").cloned(),
                row.get_field("received").cloned(),
                row.get_field("touched").cloned(),
            )
        })
        .collect();
    let int = |value| Some(Value::Integer(value));
    assert_eq!(
        figures,
        [
            (int(30), int(5), int(3)),
            (int(5), int(10), int(2)),
            (int(0), int(20), int(1)),
        ]
    );
    // A named relationship is a collection like any other.
    assert_eq!(db.ids("accounts.where { .outgoing.where { .amount > 15 }.exists() }"), ["a"]);
    assert_eq!(
        db.scalar(r#"accounts.where { .id == "a" }.select { n: .outgoing.to.incoming.count() }"#, "n"),
        Value::Integer(2)
    );
}

#[test]
fn deleting_a_referenced_document_follows_the_declared_rule() {
    let db = Db::new();
    db.script(
        r#"
        schema users { id: String }
        schema posts { id: String, author: Ref(users) on delete cascade }
        schema comments { id: String, post: Ref(posts) on delete cascade, reviewer: Optional(Ref(users)) on delete nullify }
        schema invoices { id: String, payer: Ref(users) }

        users.insert [ { id: "ada" }, { id: "bob" }, { id: "cy" } ]
        posts.insert [ { id: "p1", author: "ada" }, { id: "p2", author: "bob" } ]
        comments.insert [
          { id: "c1", post: "p1", reviewer: "bob" },
          { id: "c2", post: "p2", reviewer: "ada" },
          { id: "c3", post: "p2" }
        ]
        invoices.insert { id: "i1", payer: "cy" }
        "#,
    );

    // The default is to refuse, and to leave everything as it was.
    let error = db.try_rows(r#"users.where { .id == "cy" }.delete()"#).unwrap_err();
    assert!(error.contains("invoices") && error.contains("payer"), "{error}");
    // A batch containing one such document deletes nothing.
    assert!(db.try_rows("users.delete()").is_err());
    assert_eq!(db.scalar("users.count()", "count"), Value::Integer(3));
    assert_eq!(db.scalar("posts.count()", "count"), Value::Integer(2));

    // Cascade follows the chain; nullify clears the reference instead.
    db.rows(r#"users.where { .id == "ada" }.delete()"#);
    assert_eq!(db.ids("posts.select { id }"), ["p2"]);
    let mut comments = db.ids("comments.select { id }");
    comments.sort();
    assert_eq!(comments, ["c2", "c3"]);
    assert_eq!(
        db.scalar(r#"comments.where { .id == "c2" }.select { reviewer }"#, "reviewer"),
        Value::Null
    );

    // Once nothing refers to it, the restricted document can go.
    db.rows(r#"invoices.where { .id == "i1" }.delete()"#);
    db.rows(r#"users.where { .id == "cy" }.delete()"#);
    assert_eq!(db.ids("users.select { id }"), ["bob"]);
}

#[test]
fn redeclaring_a_schema_changes_it_when_existing_documents_allow() {
    let db = Db::new();
    db.script(
        r#"
        schema people { id: String, name: String, age: Integer, legacy: String }
        people.insert [
          { id: "p1", name: "Ada", age: 36, legacy: "x" },
          { id: "p2", name: "Bob", age: 20, legacy: "y" }
        ]
        "#,
    );
    let original = "id: String, name: String, age: Integer, legacy: String";

    // Changes that could invalidate or silently lose data are refused, and
    // say what to do instead.
    for (change, expected) in [
        ("id: String, name: String, age: Integer", "legacy: removed"),
        (&format!("{original}, email: String"), "default"),
        ("id: String, name: Integer, age: Integer, legacy: String", "cannot change from String to Integer"),
        ("id: String, name: String, age: String, legacy: String", "cannot change"),
    ] {
        let errors = db.script_errors(&format!("schema people {{ {change} }}"));
        assert_eq!(errors.len(), 1, "{change}");
        assert!(errors[0].contains(expected), "{change}\n{}", errors[0]);
    }
    // A refused change leaves the collection exactly as it was.
    assert_eq!(db.scalar(r#"people.where { .id == "p1" }.select { legacy }"#, "legacy"), text("x"));
    assert!(db.try_rows(r#"people.insert { id: "p3", name: "Cy", age: 1 }"#).is_err());

    // Add an optional field, a defaulted field, widen a number, rename, and
    // drop, in one reviewable declaration.
    db.script(
        r#"
        schema people {
          id: String,
          full_name: String from name,
          age: Float,
          nickname: String?,
          plan: String = "free",
          tier: String = if .age >= 30 then "senior" else "junior",
          legacy: removed,
          index(.plan)
        }
        "#,
    );
    let rows = db.rows("people.sort { .id.asc }");
    assert_eq!(rows[0].get_field("full_name"), Some(&text("Ada")));
    assert_eq!(rows[0].get_field("name"), None);
    assert_eq!(rows[0].get_field("legacy"), None);
    assert_eq!(rows[0].get_field("age"), Some(&Value::Float(36.0)));
    assert_eq!(rows[0].get_field("plan"), Some(&text("free")));
    assert_eq!(rows[0].get_field("tier"), Some(&text("senior")));
    assert_eq!(rows[1].get_field("tier"), Some(&text("junior")));
    assert_eq!(rows[0].get_field("nickname"), None);
    // The new shape governs new writes.
    db.rows(r#"people.insert { id: "p3", full_name: "Cy", age: 1.5 }"#);
    assert!(db.try_rows(r#"people.insert { id: "p4", name: "Old", age: 1.0 }"#).is_err());
    assert_eq!(db.ids(r#"people.where { .plan == "free" }.sort { .id.asc }"#), ["p1", "p2", "p3"]);

    // A field may become optional, and an index that is no longer declared
    // goes away. Running the same declaration twice changes nothing.
    let relaxed = r#"schema people { id: String, full_name: String, age: Float?, nickname: String?, plan: String = "free", tier: String }"#;
    db.script(relaxed);
    db.script(relaxed);
    assert!(db
        .executor
        .store()
        .list_scalar_indexes(Some("people"))
        .unwrap()
        .is_empty());
    assert_eq!(db.scalar("people.count()", "count"), Value::Integer(3));
    // Optional cannot quietly become required again while a value is absent.
    db.rows(r#"people.insert { id: "p5", full_name: "Di", tier: "junior" }"#);
    let errors = db.script_errors(
        r#"schema people { id: String, full_name: String, age: Float, nickname: String?, plan: String = "free", tier: String }"#,
    );
    assert_eq!(errors.len(), 1);
    // An empty collection may be reshaped freely.
    db.script("schema drafts { id: String, title: String }\nschema drafts { id: String, words: Integer }");
    db.rows(r#"drafts.insert { id: "d1", words: 3 }"#);
}

#[test]
fn a_collection_can_be_dropped_when_nothing_refers_to_it() {
    let db = Db::new();
    db.script(
        r#"
        schema authors { id: String, email: String unique }
        schema books { id: String, author: Ref(authors) }
        authors.insert { id: "a1", email: "a@x.io" }
        books.insert { id: "b1", author: "a1" }
        "#,
    );

    let errors = db.script_errors("drop authors");
    assert_eq!(errors.len(), 1);
    assert!(errors[0].contains("books.author"), "{}", errors[0]);
    assert_eq!(db.scalar("authors.count()", "count"), Value::Integer(1));

    db.script("drop books\ndrop authors");
    assert_eq!(db.scalar("authors.count()", "count"), Value::Integer(0));
    assert!(db.executor.store().get_schema("authors").unwrap().is_none());
    assert!(db
        .executor
        .store()
        .list_scalar_indexes(Some("authors"))
        .unwrap()
        .is_empty());
    assert_eq!(db.script_errors("drop authors").len(), 1);

    // The name is free for a different shape.
    db.script("schema authors { id: String, pen_name: String }\nauthors.insert { id: \"a1\", pen_name: \"Q\" }");
    assert_eq!(db.scalar("authors.select { pen_name }", "pen_name"), text("Q"));
}

// ---------------------------------------------------------------------------
// Scripts, transactions and tooling (specification phase 5)
// ---------------------------------------------------------------------------

#[test]
fn a_transaction_block_is_all_or_nothing() {
    let db = Db::new();
    db.script(
        r#"
        schema wallets { id: String, balance: Integer, check(.balance >= 0) }
        wallets.insert [ { id: "w1", balance: 100 }, { id: "w2", balance: 50 } ]
        "#,
    );

    // The second update would overdraw, so neither is kept, nor is the
    // function the block defined.
    let errors = db.script_errors(
        r#"
        transaction {
          fn doubled(n: Integer) -> Integer { n * 2 }
          wallets.where { .id == "w2" }.update { balance += 500 }
          wallets.insert { id: "w3", balance: 1 }
          wallets.where { .id == "w1" }.update { balance -= 500 }
        }
        "#,
    );
    assert!(errors.iter().any(|error| error.contains("rolled back")), "{errors:?}");
    assert_eq!(db.scalar("wallets.sum(.balance)", "sum"), Value::Integer(150));
    assert_eq!(db.scalar("wallets.count()", "count"), Value::Integer(2));
    assert!(db
        .script_errors("wallets.select { v: doubled(.balance) }")
        .iter()
        .any(|error| error.contains("doubled")));

    // A block that succeeds is kept whole, and later statements in it see
    // the earlier ones.
    db.script(
        r#"
        transaction {
          wallets.where { .id == "w1" }.update { balance -= 40 }
          wallets.where { .id == "w2" }.update { balance += 40 }
          wallets.insert { id: "w3", balance: 0 }
          wallets.where { .id == "w3" }.update { balance: wallets.where { .id == "w2" }.first().balance }
        }
        "#,
    );
    assert_eq!(db.ids("wallets.sort { .id.asc }.select { id }"), ["w1", "w2", "w3"]);
    assert_eq!(
        db.scalar(r#"wallets.where { .id == "w3" }.select { balance }"#, "balance"),
        Value::Integer(90)
    );
    assert_eq!(db.scalar("wallets.sum(.balance)", "sum"), Value::Integer(240));
}

#[test]
fn a_script_stops_at_the_first_statement_that_fails() {
    let db = Db::new();
    let errors = db.script_errors(
        r#"
        steps.insert { id: "one" }
        steps.insert { id: "one" }
        steps.insert { id: "three" }
        steps.where { .id == "one" }.delete()
        "#,
    );
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert!(errors[0].contains("already exists"));
    assert!(errors[1].contains("2 later statement(s) were not run"));
    assert_eq!(db.ids("steps.select { id }"), ["one"]);
}

#[test]
fn functions_have_local_names_and_can_be_redefined() {
    let mut db = Db::new();
    db.script(
        r#"
        lines.insert [
          { id: "l1", price: 20.0, qty: 2, discount: 5.0 },
          { id: "l2", price: 10.0, qty: 1 }
        ]
        "#,
    );
    db.define(
        "fn net(l: lines) -> Float {\n  gross = l.price * l.qty\n  off = coalesce(l.discount, 0.0)\n  gross - off\n}",
    );
    db.define(
        "fn is_large(l: lines) -> Bool {\n  gross = l.price * l.qty\n  threshold = 30\n  gross > threshold\n}",
    );
    let rows = db.rows("lines.sort { .id.asc }.select { id, net: net(*) }");
    assert_eq!(rows[0].get_field("net"), Some(&Value::Float(35.0)));
    assert_eq!(rows[1].get_field("net"), Some(&Value::Float(10.0)));
    assert_eq!(db.ids("lines.where { is_large(*) }"), ["l1"]);

    // A later definition replaces an earlier one.
    db.define("fn net(l: lines) -> Float { 0.0 }");
    assert_eq!(db.scalar("lines.select { v: net(*) }.limit(1)", "v"), Value::Float(0.0));

    for (source, expected) in [
        ("fn f(n: Integer) -> Integer { n = 1  n }", "hide the parameter"),
        ("fn f(n: Integer) -> Integer { a = 1  a = 2  a }", "already defined"),
    ] {
        let error = parse_oql_statement(source).unwrap_err().to_string();
        assert!(error.contains(expected), "{source}: {error}");
    }
    let builtin = match parse_oql_statement("fn upper(s: String) -> String { s }").unwrap() {
        owl_db::parser::OQLStatement::FunctionDef(definition) => definition,
        _ => unreachable!(),
    };
    assert!(db
        .executor
        .register_user_function(builtin)
        .unwrap_err()
        .to_string()
        .contains("built-in"));
}

#[test]
fn parse_errors_point_at_the_users_text() {
    let error = parse_oql("users.where { .age roughly 1 }").unwrap_err().to_string();
    assert!(error.contains("'roughly'"), "{error}");
    assert!(error.contains("line 1, column 20"), "{error}");
    assert!(error.contains("users.where { .age roughly 1 }\n"), "{error}");
    assert!(error.ends_with("                   ^"), "{error:?}");

    let error = parse_oql("users\n  .where { .age > 1 }\n  .select { id, name: }")
        .unwrap_err()
        .to_string();
    assert!(error.contains("line 3"), "{error}");
    assert!(error.contains(".select { id, name: }"), "{error}");
    assert!(error.contains("'}'"), "{error}");

    // No parser-internal names reach the user.
    for query in [
        "users.where { .age roughly 1 }",
        "users.select { id, name: }",
        "users.where { .a == }",
        "users.limit(",
        "users.insert { id \"x\" }",
        "users.sort { .a.asc",
    ] {
        let error = parse_oql(query).unwrap_err().to_string();
        for internal in [
            "Identifier(", "FieldAccess(", "RightBrace", "LeftBrace", "RightParen", "Some(",
            "EOF", "StringLiteral(", "Colon",
        ] {
            assert!(!error.contains(internal), "{query}: {error}");
        }
    }

    // In a script, the failing statement is named by its line.
    let error = parse_oql_file("users.insert { id: \"a\" }\n\nusers.where { .x == }\n")
        .unwrap_err()
        .to_string();
    assert!(error.contains("starts on line 3"), "{error}");

    // Nesting is bounded with an error, not a crash.
    let deep = format!("users.where {{ {}.a == 1{} }}", "(".repeat(300), ")".repeat(300));
    let error = parse_oql(&deep).unwrap_err().to_string();
    assert!(error.contains("nested more than"), "{error}");
    let shallow = format!("users.where {{ {}.a == 1{} }}", "(".repeat(20), ")".repeat(20));
    assert!(parse_oql(&shallow).is_ok());
}

#[test]
fn explain_reports_how_a_query_would_run() {
    let db = Db::new();
    db.script(
        r#"
        schema tasks { id: String, state: String, points: Integer, index(.state) }
        tasks.insert [ { id: "t1", state: "open", points: 3 }, { id: "t2", state: "done", points: 5 } ]
        "#,
    );

    let indexed = &db.rows(r#"tasks.where { .state == "open" }.explain()"#)[0];
    assert_eq!(indexed.get_field("path"), Some(&text("physical pipeline")));
    assert_eq!(indexed.get_field("uses_index"), Some(&Value::Boolean(true)));
    assert!(matches!(indexed.get_field("plan"), Some(Value::String(plan)) if !plan.is_empty()));

    let scanned = &db.rows("tasks.where { .points > 3 }.explain()")[0];
    assert_eq!(scanned.get_field("path"), Some(&text("physical pipeline")));
    assert_eq!(scanned.get_field("uses_index"), Some(&Value::Boolean(false)));

    let general = &db.rows("tasks.group_by { .state }.select { state, n: count() }.explain()")[0];
    assert_eq!(general.get_field("path"), Some(&text("general executor")));

    // Explaining does not run the query.
    db.rows(r#"tasks.where { .state == "open" }.delete().explain()"#);
    assert_eq!(db.scalar("tasks.count()", "count"), Value::Integer(2));
    assert!(db
        .try_rows("tasks.explain().limit(1)")
        .unwrap_err()
        .contains("last operation"));
}

#[test]
fn select_can_leave_fields_out() {
    let db = Db::new();
    db.script(r#"profiles.insert { id: "p1", name: "Ada", secret: "s3", count: 2, tags: ["x"] }"#);

    let row = &db.rows("profiles.select { *, -secret, -count }")[0];
    assert_eq!(row.get_field("name"), Some(&text("Ada")));
    assert_eq!(row.get_field("secret"), None);
    assert_eq!(row.get_field("count"), None);
    assert!(row.get_field("tags").is_some());

    // Order matters, as everywhere else: what comes later decides.
    let row = &db.rows(r#"profiles.select { *, -name, name: "shown", extra: -1 }"#)[0];
    assert_eq!(row.get_field("name"), Some(&text("shown")));
    assert_eq!(row.get_field("extra"), Some(&Value::Integer(-1)));
}

#[test]
fn an_unknown_name_on_a_declared_shape_is_an_error() {
    let db = graph();

    for (query, expected) in [
        ("users.where { .nmae == \"Ada\" }", "Did you mean 'name'?"),
        ("users.select { id, .nickame }", "Did you mean 'nickname'?"),
        ("users.sort { .zzz.asc }", "no field or relationship 'zzz'"),
        ("users.where { .tean.name == \"Core\" }", "Did you mean 'team'?"),
        ("users.sum(.agee)", "no field or relationship 'agee'"),
        ("users.where { .name == \"Ada\" }.select { x: .profil.city }", "Did you mean 'profile'?"),
    ] {
        let error = db.try_rows(query).unwrap_err();
        assert!(error.contains(expected), "{query}: {error}");
    }

    // Everything that is declared, derived or system-provided is fine.
    db.rows("users.where { .nickname == null }.select { id, created_at, n: .orders.count(), t: .team.name }");
    db.rows("users.select { id, shout: upper(.name) }.where { .shout == \"ADA\" }.sort { .shout.asc }");
    db.rows("orders.group_by { .status }.select { status, n: count() }.sort { .n.desc }");
    // Paths inside a nested collection are judged against its own rows.
    db.rows("users.select { id, big: .orders.where { .amount > 100 }.select { amount } }");
    // A collection with no declared shape stays graceful.
    db.script(r#"loose.insert { id: "l" }"#);
    assert_eq!(db.scalar("loose.select { v: .anything }", "v"), Value::Null);
}

#[test]
fn remaining_expression_forms_behave() {
    let db = graph();

    // Match arms may carry a guard.
    let rows = db.rows(
        r#"orders.sort { .id.asc }.select { id, size: match .status { "paid" if .amount > 200 -> "big", "paid" -> "paid", _ -> "other" } }"#,
    );
    let sizes: Vec<_> = rows.iter().map(|row| row.get_field("size").cloned()).collect();
    assert_eq!(
        sizes,
        [Some(text("paid")), Some(text("other")), Some(text("big")), Some(text("other"))]
    );

    assert_eq!(
        db.scalar(r#"orgs.select { a: to_bool("yes"), b: to_bool(0), c: to_bool("maybe") }.limit(1)"#, "a"),
        Value::Boolean(true)
    );
    assert_eq!(
        db.scalar(r#"orgs.select { y: to_datetime("2026-03-04").year(), bad: to_datetime("soon") }.limit(1)"#, "y"),
        Value::Integer(2026)
    );

    // Inside a nested query over the same collection, the collection name
    // is the enclosing row and `.` is the row being considered.
    let rows = db.rows(
        "users.sort { .id.asc }.select { id, teammates: users.where { .team == users.team && .id != users.id }.count() }",
    );
    let counts: Vec<_> = rows.iter().map(|row| row.get_field("teammates").cloned()).collect();
    let int = |value| Some(Value::Integer(value));
    assert_eq!(counts, [int(1), int(0), int(1), int(0)]);
}

// ---------------------------------------------------------------------------
// Work shared within a statement
// ---------------------------------------------------------------------------

#[test]
fn a_nested_query_runs_once_per_distinct_question() {
    let mut db = Db::new();
    let mut script = String::from(
        "schema teams { id: String }\nschema members { id: String, team: Ref(teams), score: Integer }\nteams.insert [ { id: \"t0\" }, { id: \"t1\" }, { id: \"t2\" } ]\nmembers.insert [\n",
    );
    for index in 0..60 {
        script.push_str(&format!(
            "  {{ id: \"m{index:02}\", team: \"t{}\", score: {} }},\n",
            index % 3,
            index
        ));
    }
    script.push_str("]\n");
    db.script(&script);
    let runs = |db: &Db, query: &str| {
        let before = QueryExecutor::<RustStore>::nested_queries_run();
        let rows = db.rows(query);
        (rows, QueryExecutor::<RustStore>::nested_queries_run() - before)
    };

    // Uncorrelated: one question, asked by sixty rows, answered once.
    let (rows, executed) = runs(&db, "members.where { .score > members.avg(.score) }");
    assert_eq!(rows.len(), 30);
    assert_eq!(executed, 1);

    // Correlated on a value with three distinct settings: three answers.
    let (rows, executed) = runs(
        &db,
        "members.sort { .id.asc }.select { id, teammates: members.where { .team == members.team }.count() }",
    );
    assert_eq!(rows.len(), 60);
    assert!(rows.iter().all(|row| row.get_field("teammates") == Some(&Value::Integer(20))));
    assert_eq!(executed, 3);

    // Correlated on a unique value: every row has its own question.
    let (rows, executed) = runs(
        &db,
        "members.select { below: members.where { .score < members.score }.count() }",
    );
    let mut below: Vec<i64> = rows
        .iter()
        .map(|row| match row.get_field("below") {
            Some(Value::Integer(count)) => *count,
            other => panic!("{other:?}"),
        })
        .collect();
    below.sort();
    assert_eq!(below, (0..60).collect::<Vec<i64>>());
    assert_eq!(executed, 60);

    // A query that reads a function's parameters is never shared.
    db.define("fn rank(m: members) -> Integer { members.where { .score > m.score }.count() }");
    let (rows, _) = runs(&db, "members.where { rank(*) < 3 }.sort { .score.desc }.select { id }");
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].get_field("id"), Some(&text("m59")));

    // Nothing is remembered from one statement to the next.
    let (rows, _) = runs(&db, "teams.select { id, n: members.where { .team == teams.id }.count() }");
    assert!(rows.iter().all(|row| row.get_field("n") == Some(&Value::Integer(20))));
    db.rows(r#"members.insert { id: "extra", team: "t0", score: 1000 }"#);
    let (rows, _) = runs(
        &db,
        r#"teams.where { .id == "t0" }.select { n: members.where { .team == teams.id }.count() }"#,
    );
    assert_eq!(rows[0].get_field("n"), Some(&Value::Integer(21)));
    // A schema change between statements is seen too.
    db.script("schema members { id: String, team: Ref(teams), score: Integer, note: String? }");
    db.rows(r#"members.where { .id == "extra" }.update { note: "late" }"#);
    assert_eq!(db.ids(r#"members.where { .note == "late" }"#), ["extra"]);
}

// ---------------------------------------------------------------------------
// Found while building the storefront workload
// ---------------------------------------------------------------------------

#[test]
fn a_path_in_a_chain_steps_every_row_through_it() {
    let db = graph();
    db.script(
        r#"
        carts.insert [
          { id: "k1", state: "open", lines: [ { sku: "a", qty: 2 }, { sku: "b", qty: 1 } ] },
          { id: "k2", state: "open", lines: [ { sku: "a", qty: 5 } ] },
          { id: "k3", state: "done", lines: [ { sku: "c", qty: 9 } ] }
        ]
        "#,
    );

    // Embedded lists: every line of every matching cart.
    assert_eq!(db.scalar(r#"carts.where { .state == "open" }.lines.sum(.qty)"#, "sum"), Value::Integer(8));
    assert_eq!(db.scalar("carts.lines.count()", "count"), Value::Integer(4));
    let rows = db.rows(
        r#"carts.where { .state == "open" }.lines.group_by { .sku }.select { sku, units: sum(.qty) }.sort { .sku.asc }"#,
    );
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].get_field("units"), Some(&Value::Integer(7)));

    // Relationships: the same step, through reverse references.
    assert_eq!(db.scalar("orgs.teams.users.count()", "count"), Value::Integer(4));
    assert_eq!(
        db.scalar(r#"orgs.where { .id == "o1" }.teams.users.orders.sum(.amount)"#, "sum"),
        Value::Float(475.0)
    );
    // And forward ones, where several rows may lead to the same target.
    assert_eq!(
        db.scalar(r#"orders.where { .status == "paid" }.user.select { id }.distinct().count()"#, "count"),
        Value::Integer(2)
    );

    // Inside an expression, between two operations.
    assert_eq!(
        db.scalar(
            r#"orgs.where { .id == "o1" }.select { n: .teams.where { .name == "Core" }.users.count() }"#,
            "n"
        ),
        Value::Integer(2)
    );
    assert!(db.try_rows("orgs.teamz.count()").unwrap_err().contains("teamz"));
}

#[test]
fn a_filter_on_id_finds_the_same_rows_as_any_other_filter() {
    let db = graph();

    assert_eq!(db.ids(r#"users.where { .id == "u2" }"#), ["u2"]);
    assert_eq!(db.ids(r#"users.where { "u2" == .id }"#), ["u2"]);
    assert_eq!(db.ids(r#"users.where { .id == "u2" && .name == "Bob" }"#), ["u2"]);
    assert_eq!(db.ids(r#"users.where { .name == "Bob" && .id == "u2" }"#), ["u2"]);
    // The rest of the condition still applies.
    assert!(db.ids(r#"users.where { .id == "u2" && .name == "Ada" }"#).is_empty());
    assert!(db.ids(r#"users.where { .id == "nobody" }"#).is_empty());
    // A disjunction is not an identification.
    let mut either = db.ids(r#"users.where { .id == "u2" || .name == "Ada" }"#);
    either.sort();
    assert_eq!(either, ["u1", "u2"]);
    // Whole rows come back when nothing shapes them.
    let row = &db.rows(r#"users.where { .id == "u1" }"#)[0];
    assert_eq!(row.get_field("name"), Some(&text("Ada")));
    assert!(row.get_field("profile").is_some());
}

#[test]
fn reading_only_some_fields_never_changes_an_answer() {
    let mut db = graph();
    db.define("fn city_of(u: users) -> String { u.profile.city }");

    // Each of these names fewer fields than it can observe some other way.
    let row = &db.rows(r#"users.where { .name == "Ada" }.select { *, extra: 1 }"#)[0];
    assert!(row.get_field("tags").is_some() && row.get_field("profile").is_some());
    assert_eq!(
        db.scalar(r#"users.where { .name == "Ada" }.select { c: city_of(*) }"#, "c"),
        text("Lagos")
    );
    assert_eq!(
        db.scalar(r#"users.where { .name == "Ada" }.select { n: orders.where { .user == users.id }.count() }"#, "n"),
        Value::Integer(2)
    );
    let grouped = db.rows(
        "users.group_by { .team.name }.select { name, first: sort { .id.asc }.first(), n: count() }.sort { .name.asc }",
    );
    let Some(Value::Object(first)) = grouped[0].get_field("first") else {
        panic!("expected a whole row");
    };
    assert!(first.contains_key("tags") && first.contains_key("profile"));
    assert_eq!(db.rows("users.distinct()").len(), 4);
    assert_eq!(db.scalar("users.select { tags }.distinct().count()", "count"), Value::Integer(3));
}

// ---------------------------------------------------------------------------
// Faster paths must give the answers the plain ones give
// ---------------------------------------------------------------------------

/// A collection with an index whose order a sort can use, many ties on the
/// indexed key, and a timestamp index.
fn ledger() -> Db {
    let db = Db::new();
    db.script(
        r#"
        schema entries {
          id: String,
          kind: String,
          day: Integer,
          at: DateTime,
          amount: Integer,
          note: Optional(String),
          index(.kind, .day),
          index(.at)
        }
        "#,
    );
    let mut rows = String::from("entries.insert [\n");
    for index in 0..120 {
        // Only six distinct days, so every page boundary falls inside a tie.
        rows.push_str(&format!(
            "  {{ id: \"e{index:03}\", kind: \"{}\", day: {}, at: \"2026-01-{:02}T{:02}:00:00Z\", amount: {} }},\n",
            if index % 4 == 0 { "debit" } else { "credit" },
            index % 6,
            1 + index % 28,
            index % 24,
            (index * 37) % 101
        ));
    }
    rows.truncate(rows.len() - 2);
    rows.push_str("\n]");
    db.script(&rows);
    db
}

#[test]
fn a_tie_broken_top_k_matches_a_full_sort() {
    let db = ledger();
    // The same question asked so that no index order applies: sorting by a
    // computed key forces every matching row to be sorted.
    let reference = |filter: &str, limit: usize, descending: bool| {
        let mut rows: Vec<(i64, String)> = db
            .rows(&format!("entries.where {{ {filter} }}.select {{ id, day }}"))
            .iter()
            .map(|row| match (row.get_field("day"), row.get_field("id")) {
                (Some(Value::Integer(day)), Some(Value::String(id))) => (*day, id.to_string()),
                other => panic!("{other:?}"),
            })
            .collect();
        rows.sort_by(|a, b| {
            let by_day = if descending { b.0.cmp(&a.0) } else { a.0.cmp(&b.0) };
            by_day.then(a.1.cmp(&b.1))
        });
        rows.into_iter().take(limit).map(|row| row.1).collect::<Vec<_>>()
    };

    for filter in [r#".kind == "credit""#, r#".kind == "debit""#, r#".kind == "credit" && .day >= 2"#] {
        for limit in [1, 7, 20, 45, 500] {
            for (direction, descending) in [("desc", true), ("asc", false)] {
                let query = format!(
                    "entries.where {{ {filter} }}.sort {{ .day.{direction}, .id.asc }}.limit({limit}).select {{ id }}"
                );
                assert_eq!(db.ids(&query), reference(filter, limit, descending), "{query}");
            }
        }
    }
    // Operations after the limit still apply, and explain still works.
    assert_eq!(
        db.ids(r#"entries.where { .kind == "debit" }.sort { .day.desc, .id.asc }.limit(10).offset(8).select { id }"#).len(),
        2
    );
    assert_eq!(
        db.rows(r#"entries.where { .kind == "debit" }.sort { .day.desc, .id.asc }.limit(10).select { id }.explain()"#).len(),
        1
    );
}

#[test]
fn timestamp_filters_agree_whether_or_not_an_index_serves_them() {
    let db = ledger();
    let planned = db
        .executor
        .execute_query_with_plan(
            &parse_oql(r#"entries.where { .at >= "2026-01-10" && .at < "2026-01-12" }.select { id }"#).unwrap(),
        )
        .unwrap();
    assert!(planned.physical_plan.is_some(), "a timestamp range should be plannable");

    for filter in [
        r#".at >= "2026-01-10" && .at < "2026-01-12""#,
        r#".at >= "2026-01-10T05:00:00Z" && .at <= "2026-01-10T07:00:00Z""#,
        r#".at == "2026-01-03T02:00:00Z""#,
        r#".at > "2026-01-27T12:00:00+01:00""#,
        r#".at < "2026-01-01""#,
        r#".kind == "debit" && .at >= "2026-01-15""#,
    ] {
        // Planned: a plain filtered read. General: the same filter, then an
        // aggregate, which the pipeline does not run. Reference: a predicate
        // the planner cannot push down at all.
        let mut planned = db.ids(&format!("entries.where {{ {filter} }}.select {{ id }}"));
        planned.sort();
        let counted = db.scalar(&format!("entries.where {{ {filter} }}.count()"), "count");
        let reference = db.scalar(
            &format!("entries.where {{ ({filter}) && length(.id) == 4 }}.count()"),
            "count",
        );
        assert_eq!(counted, Value::Integer(planned.len() as i64), "{filter}");
        assert_eq!(counted, reference, "{filter}");
    }
    assert!(!db.ids(r#"entries.where { .at >= "2026-01-10" && .at < "2026-01-12" }"#).is_empty());
    // Text that is not a timestamp could never be compared with one, and
    // is refused on either path.
    for query in [r#"entries.where { .at >= "soon" }.select { id }"#, r#"entries.where { .at >= "soon" }.count()"#] {
        let error = db.try_rows(query).unwrap_err();
        assert!(error.contains("text that is not a timestamp"), "{error}");
    }
}

#[test]
fn leading_filters_run_in_storage_without_changing_the_rest_of_the_query() {
    let db = ledger();
    // Each pair is the same question with and without a pushable leading
    // filter shape.
    for (pushed, plain) in [
        (
            r#"entries.where { .kind == "debit" && .day > 2 }.group_by { .day }.select { day, n: count(), total: sum(.amount) }.sort { .day.asc }"#,
            r#"entries.where { .kind.lower() == "debit" && .day > 2 }.group_by { .day }.select { day, n: count(), total: sum(.amount) }.sort { .day.asc }"#,
        ),
        (
            r#"entries.where { .day >= 4 }.where { .amount % 2 == 0 }.select { id, half: .amount / 2 }.sort { .id.asc }"#,
            r#"entries.where { .day + 0 >= 4 }.where { .amount % 2 == 0 }.select { id, half: .amount / 2 }.sort { .id.asc }"#,
        ),
        (
            r#"entries.where { .day < 2 }.select { id, note: .note || "none", size: length(.id) }.sort { .id.asc }"#,
            r#"entries.where { .day * 1 < 2 }.select { id, note: .note || "none", size: length(.id) }.sort { .id.asc }"#,
        ),
        (
            r#"entries.where { .amount >= 50 }.max(.amount)"#,
            r#"entries.where { .amount + 0 >= 50 }.max(.amount)"#,
        ),
    ] {
        let render = |query: &str| {
            db.rows(query)
                .iter()
                .map(|row| {
                    let mut fields: Vec<String> = row
                        .fields
                        .iter()
                        .filter(|(name, _)| !name.starts_with('_'))
                        .map(|(name, value)| format!("{name}={value:?}"))
                        .collect();
                    fields.sort();
                    fields.join(",")
                })
                .collect::<Vec<_>>()
        };
        let pushed_rows = render(pushed);
        assert!(!pushed_rows.is_empty(), "{pushed}");
        assert_eq!(pushed_rows, render(plain), "{pushed}");
    }
    // Unshaped results still carry every field.
    let row = &db.rows(r#"entries.where { .kind == "debit" && .day >= 4 }.sort { .id.asc }.first()"#)[0];
    assert!(row.get_field("amount").is_some() && row.get_field("at").is_some());
    // A write after a pushed filter sees and changes whole rows.
    db.rows(r#"entries.where { .day >= 5 }.update { note: "late" }"#);
    assert_eq!(db.scalar(r#"entries.where { .note == "late" }.count()"#, "count"), Value::Integer(20));
    assert_eq!(db.scalar(r#"entries.where { .day >= 5 }.sum(.amount)"#, "sum"), db.scalar(r#"entries.where { .note == "late" }.sum(.amount)"#, "sum"));
}

#[test]
fn aggregating_from_storage_columns_matches_aggregating_rows() {
    let db = ledger();
    // Rows the aggregates must treat with care: an absent optional field, a
    // text field, and a collection with nothing in it.
    db.script(
        r#"
        schema readings { id: String, site: String, level: Float, label: Optional(String) }
        schema nothing { id: String, kind: String, amount: Integer }
        readings.insert [
          { id: "r1", site: "north", level: 2.0, label: "a" },
          { id: "r2", site: "north", level: 2.5 },
          { id: "r3", site: "south", level: 7.0, label: "b" },
          { id: "r4", site: "south", level: 7.0 }
        ]
        "#,
    );
    let queries = [
        "entries.count()",
        "entries.where { kind == \"debit\" }.count()",
        "entries.where { kind == \"debit\" && day >= 2 }.sum(.amount)",
        "entries.where { at >= \"2026-01-10T00:00:00Z\" }.avg(.amount)",
        "entries.min(.amount)",
        "entries.max(.at)",
        "entries.where { day > 99 }.sum(.amount)",
        "entries.where { day > 99 }.avg(.amount)",
        "entries.where { day > 99 }.count()",
        "entries.select { n: count(), total: sum(.amount), low: min(.amount), high: max(.amount), mean: avg(.amount) }",
        "entries.where { day > 99 }.select { n: count(), total: sum(.amount), mean: avg(.amount) }",
        "entries.select { count(), sum(.amount) }",
        "entries.group_by { .kind }.select { kind, n: count(), total: sum(.amount) }",
        "entries.group_by { .kind, .day }.select { kind, day, n: count(), mean: avg(.amount), first: min(.at) }",
        "entries.group_by { .day }.select { d: day, noted: count(.note), high: max(.amount) }",
        "entries.where { kind == \"credit\" }.group_by { .day }.select { day, n: count() }.sort(.n desc, .day).limit(3)",
        "entries.group_by { .kind }.select { kind, n: count() }.where { n > 40 }",
        "entries.where { day > 99 }.group_by { .kind }.select { kind, n: count() }",
        "entries.group_by { .at }.select { at, n: count() }",
        "readings.group_by { .level }.select { level, n: count(), labelled: count(.label) }",
        "readings.group_by { .label }.select { label, total: sum(.level) }",
        "readings.group_by { .site }.select { site, low: min(.label), mean: avg(.level) }",
        "readings.sum(.level)",
        "readings.min(.label)",
        "readings.select { labelled: count(.label), n: count() }",
        "nothing.count()",
        "nothing.sum(.amount)",
        "nothing.max(.amount)",
        "nothing.group_by { .kind }.select { kind, n: count() }",
        "nothing.select { n: count(), total: sum(.amount) }",
        // A sum over text is an error either way.
        "readings.sum(.site)",
        "readings.group_by { .site }.select { site, bad: avg(.label) }",
    ];
    let shape = |rows: Result<Vec<Document>, String>| {
        rows.map(|rows| {
            rows.iter()
                .map(|row| {
                    let mut fields: Vec<(String, Value)> = row
                        .fields
                        .iter()
                        .map(|(name, value)| (name.clone(), value.clone()))
                        .collect();
                    fields.sort_by(|left, right| left.0.cmp(&right.0));
                    (row.id.to_string(), row.schema.clone(), fields)
                })
                .collect::<Vec<_>>()
        })
    };
    for query in queries {
        owl_db::executor::set_column_aggregation(false);
        let reference = shape(db.try_rows(query));
        owl_db::executor::set_column_aggregation(true);
        let fast = shape(db.try_rows(query));
        assert_eq!(fast, reference, "{query}");
    }
    // The comparison is only worth something if the answers are real.
    assert_eq!(db.scalar("entries.count()", "count"), Value::Integer(120));
    assert_eq!(
        db.rows("entries.group_by { .kind }.select { kind, n: count() }").len(),
        2
    );
}

/// The ledger, with shops that belong to regions and sales that belong to
/// shops: enough to reach a value one and two references away.
fn shop_ledger() -> Db {
    let db = ledger();
    db.script(
        r#"
        schema regions { id: String, name: String, zone: String }
        schema shops { id: String, region: Ref(regions), tier: String, opened: DateTime, tags: List(String) }
        schema sales {
          id: String,
          shop: Ref(shops),
          backup: Optional(Ref(shops)),
          qty: Integer,
          price: Float,
          state: String,
          at: DateTime,
          memo: Optional(String)
        }
        schema nothing { id: String, kind: String, amount: Integer }
        regions.insert [
          { id: "g1", name: "North", zone: "a" },
          { id: "g2", name: "South", zone: "a" },
          { id: "g3", name: "East", zone: "b" }
        ]
        shops.insert [
          { id: "s1", region: "g1", tier: "gold", opened: "2025-03-01T00:00:00Z", tags: ["x"] },
          { id: "s2", region: "g1", tier: "plain", opened: "2025-07-01T00:00:00Z", tags: [] },
          { id: "s3", region: "g2", tier: "gold", opened: "2026-01-01T00:00:00Z", tags: ["x", "y"] },
          { id: "s4", region: "g3", tier: "plain", opened: "2026-02-01T00:00:00Z", tags: [] }
        ]
        "#,
    );
    let mut rows = String::from("sales.insert [\n");
    for index in 0..90 {
        rows.push_str(&format!(
            "  {{ id: \"v{index:03}\", shop: \"s{}\", {}qty: {}, price: {}.5, state: \"{}\", at: \"2026-{:02}-{:02}T08:00:00Z\"{} }},\n",
            1 + index % 4,
            if index % 5 == 0 { format!("backup: \"s{}\", ", 1 + (index / 5) % 4) } else { String::new() },
            1 + index % 7,
            (index * 13) % 40,
            ["paid", "open", "void"][index % 3],
            1 + index % 6,
            1 + index % 27,
            if index % 4 == 1 { ", memo: \"m\"" } else { "" },
        ));
    }
    rows.truncate(rows.len() - 2);
    rows.push_str("\n]");
    db.script(&rows);

    db
}

/// Some questions are answered by reading fewer rows than they are asked
/// of: the first few in order of id, the best few of the rows reached
/// through a reference, the rows related to one document counted where they
/// lie. Each must give the answer that reading every row gives.
#[test]
fn reading_fewer_rows_changes_no_answer() {
    let db = shop_ledger();
    // One shop in five is "rare", so a filter on it is answered by following
    // the reference. Its sales tie on price and on quantity.
    db.script(
        r#"
        shops.insert { id: "s5", region: "g3", tier: "rare", opened: "2026-04-01T00:00:00Z", tags: [] }
        sales.insert [
          { id: "w01", shop: "s5", qty: 2, price: 9.5, state: "paid", at: "2026-05-01T08:00:00Z" },
          { id: "w02", shop: "s5", qty: 2, price: 30.5, state: "open", at: "2026-05-02T08:00:00Z", memo: "m" },
          { id: "w03", shop: "s5", qty: 5, price: 30.5, state: "paid", at: "2026-05-03T08:00:00Z" },
          { id: "w04", shop: "s5", backup: "s5", qty: 5, price: 9.5, state: "void", at: "2026-05-04T08:00:00Z" },
          { id: "w05", shop: "s5", qty: 1, price: 30.5, state: "paid", at: "2026-05-05T08:00:00Z", memo: "a" },
          { id: "w06", shop: "s5", qty: 2, price: 12.5, state: "open", at: "2026-05-06T08:00:00Z" },
          { id: "w07", shop: "s5", backup: "s1", qty: 7, price: 30.5, state: "paid", at: "2026-05-07T08:00:00Z" }
        ]
        "#,
    );
    let shape = |rows: Result<Vec<Document>, String>| {
        rows.map(|rows| {
            rows.iter()
                .map(|row| {
                    let mut fields: Vec<(String, Value)> = row
                        .fields
                        .iter()
                        .map(|(name, value)| (name.clone(), value.clone()))
                        .collect();
                    fields.sort_by(|left, right| left.0.cmp(&right.0));
                    fields
                })
                .collect::<Vec<_>>()
        })
    };
    // Each question once with the shorter reads switched off, once on.
    let compare = |query: &str| {
        owl_db::executor::set_column_aggregation(false);
        let reference = shape(db.try_rows(query));
        owl_db::executor::set_column_aggregation(true);
        assert_eq!(shape(db.try_rows(query)), reference, "{query}");
        reference.unwrap_or_else(|error| panic!("{error}\n{query}"))
    };

    // `sort { .. }.limit(n)` is the first n rows of the sort without it.
    let sorted = [
        ("sales.where { state == \"paid\" }.sort { .id.asc }", "select { id, qty }"),
        ("sales.sort { .id.asc }", "select { id }"),
        ("sales.where { qty > 3 && state == \"open\" }.sort { .id.asc }", "select { id, tier: .shop.tier }"),
        ("sales.where { qty > 3 || memo == \"m\" }.where { price < 30 }.sort { .id.asc }", "select { id, price }"),
        ("sales.where { .shop.tier == \"rare\" }.sort { .price.desc, .id.asc }", "select { id, price }"),
        ("sales.where { .shop.tier == \"rare\" }.sort { .qty.asc }", "select { id, qty }"),
        ("sales.where { .shop.tier == \"rare\" && qty > 1 }.sort { .memo.asc, .id.desc }", "select { id, memo }"),
        ("sales.where { .shop.tier == \"rare\" }.sort { .backup.tier.desc, .price.asc }", "select { id }"),
        ("sales.sort { .price.desc }", "select { id, price }"),
        ("sales.sort { .state.asc, .qty.desc }", "select { id }"),
        ("sales.sort { .memo.desc, .at.asc }", "select { id, memo }"),
    ];
    for (rows, select) in sorted {
        let all = compare(&format!("{rows}.{select}"));
        assert!(all.len() > 3, "{rows}");
        for keep in [0, 1, 3, 5, all.len(), all.len() + 4] {
            let kept = compare(&format!("{rows}.limit({keep}).{select}"));
            assert_eq!(kept, all[..keep.min(all.len())], "{rows}.limit({keep})");
        }
    }

    // Related rows counted and aggregated for one document at a time,
    // through one relationship and through two.
    let related = [
        "shops.sort { .id.asc }.select { id, n: .sales.count(), units: .sales.sum(.qty), mean: .sales.avg(.price), top: .sales.max(.price), first: .sales.min(.at) }",
        "shops.sort { .id.asc }.select { id, paid: .sales.where { .state == \"paid\" }.count(), any: .sales.where { .qty > 6 }.exists(), none: .sales.where { .qty > 60 }.exists() }",
        "shops.sort { .id.asc }.select { id, dear: .sales.where { .price > 30 && .state == \"paid\" }.sum(.qty), nothing: .sales.where { .qty > 60 }.max(.price), zero: .sales.where { .qty > 60 }.sum(.qty) }",
        "regions.sort { .id.asc }.select { id, shops: .shops.count(), n: .shops.sales.count(), units: .shops.sales.sum(.qty), top: .shops.sales.where { .state == \"void\" }.max(.price) }",
        "shops.where { .sales.where { .state == \"paid\" }.count() > 7 }.sort { .id.asc }.select { id }",
        "shops.sort { .id.asc }.select { id, best: .sales.sort { .price.desc, .id.asc }.limit(2).select { id, price } }",
        // An aggregate of text, and a filter the shorter read declines.
        "shops.sort { .id.asc }.select { id, memo: .sales.max(.memo), backed: .sales.where { .backup != null }.count() }",
    ];
    for query in related {
        assert!(!compare(query).is_empty(), "{query}");
    }
    // A sale that names one shop twice, as its shop and as its backup, is
    // one of that shop's sales.
    assert_eq!(
        db.scalar("shops.where { id == \"s5\" }.select { n: .sales.count() }", "n"),
        Value::Integer(7)
    );
    // Errors are errors either way.
    for query in [
        "shops.select { id, bad: .sales.sum(.state) }",
        "shops.select { id, bad: .visits.count() }",
    ] {
        owl_db::executor::set_column_aggregation(false);
        let reference = db.try_rows(query).is_err();
        owl_db::executor::set_column_aggregation(true);
        assert_eq!(db.try_rows(query).is_err(), reference, "{query}");
        assert!(reference, "{query}");
    }
}

#[test]
fn folding_with_the_evaluator_matches_aggregating_rows() {
    let db = shop_ledger();
    let queries = [
        // A computed key.
        "sales.group_by { month: format_date(.at, \"%Y-%m\") }.select { month, n: count(), units: sum(.qty) }",
        "sales.where { state == \"paid\" }.group_by { month: format_date(.at, \"%Y-%m\") }.select { month, n: count(), revenue: sum(.qty * .price) }.sort { .month.asc }",
        "sales.group_by { big: .qty > 3, .state }.select { big, state, n: count() }",
        // A key through a reference, one and two steps away.
        "sales.group_by { .shop.tier }.select { tier, n: count(), mean: avg(.price) }",
        "sales.where { state == \"paid\" }.group_by { .shop.region.name }.select { name, n: count(), units: sum(.qty) }",
        "sales.group_by { .shop.id }.select { shop_id, n: count() }",
        "sales.group_by { .shop.region.zone, .state }.select { shop_region_zone, state, n: count() }",
        // A reference that is sometimes absent.
        "sales.group_by { .backup.tier }.select { tier, n: count() }",
        "sales.group_by { .backup }.select { backup, n: count() }",
        // Aggregates of expressions and of paths.
        "sales.select { revenue: sum(.qty * .price), dearest: max(.qty * .price), n: count() }",
        "sales.group_by { .state }.select { state, revenue: sum(.qty * .price), oldest: min(.shop.opened) }",
        "sales.where { state == \"paid\" }.sum(.qty * .price)",
        "sales.avg(.qty + 1)",
        "sales.select { noted: count(.memo), shops: count(.shop.tier) }",
        // An aggregate over part of a group.
        "sales.group_by { .state }.select { state, n: count(), big: where { .qty > 4 }.count(), big_units: where { .qty > 4 }.sum(.qty) }",
        "sales.select { n: count(), paid: where { .state == \"paid\" }.count(), dear: where { .price > 20 }.max(.price) }",
        "sales.group_by { .shop.tier }.select { tier, noted: where { .memo == \"m\" }.count(), early: where { .at < \"2026-03-01\" }.count() }",
        // Filters storage cannot evaluate.
        "sales.where { .shop.tier == \"gold\" }.count()",
        "sales.where { .shop.region.zone == \"a\" && qty > 2 }.group_by { .state }.select { state, n: count() }",
        "sales.where { qty * 2 > 9 }.sum(.qty)",
        "sales.where { memo == null }.count()",
        "sales.where { backup == null && state == \"open\" }.group_by { .shop.tier }.select { tier, n: count() }",
        "sales.where { backup != null }.select { n: count(), units: sum(.qty) }",
        "sales.where { state == \"paid\" || .shop.tier == \"gold\" }.count()",
        "sales.where { !(qty > 3) }.where { state == \"void\" }.avg(.price)",
        "sales.where { shop == \"s2\" }.count()",
        "sales.where { id > \"v040\" }.count()",
        "sales.where { .qty > sales.avg(.qty) }.count()",
        "sales.where { .shop.tier > .qty }.count()",
        // A filter on groups.
        "sales.group_by { .shop.id }.having { count() >= 23 }.select { shop_id, n: count(), mean: avg(.price) }",
        "sales.group_by { .state }.having { sum(.qty) > 100 && count() > 1 }.select { state, units: sum(.qty) }",
        "sales.group_by { .state }.having { !(.state == \"void\") || count() < 0 }.select { state, n: count() }",
        "sales.group_by { .state }.having { count() > 1000 }.select { state, n: count() }",
        "sales.group_by { .state }.having { where { .qty > 4 }.count() > 12 }.select { state, n: count() }",
        // What follows the fold still runs.
        "sales.group_by { .shop.region.name }.select { name, units: sum(.qty) }.sort { .units.desc, .name.asc }.limit(2)",
        "sales.group_by { .state }.select { state, n: count() }.where { n > 29 }.count()",
        // Nothing to fold.
        "nothing.group_by { size: .amount * 2 }.select { size, n: count() }",
        "nothing.group_by { .kind }.having { count() > 0 }.select { kind, n: count() }",
        "nothing.select { total: sum(.amount * 2) }",
        "shops.group_by { .tier }.select { tier, sold: sum(.sales.count()) }",
        "shops.select { n: count(), busiest: max(.sales.count()) }",
        "shops.where { .sales.where { state == \"paid\" }.count() > 7 }.count()",
        "entries.group_by { week: .day / 2 }.select { week, n: count(), total: sum(.amount) }",
        "entries.where { kind == \"debit\" }.group_by { .day }.select { day, late: where { .at >= \"2026-01-15\" }.count() }",
    ];
    // A filter through a reference that no document passes is answered by
    // following the reference, which finds no rows: each of these then
    // summarises nothing, and must say what the evaluator says of nothing.
    let through_reference = [
        "sales.where { .shop.tier == \"none\" }.count()",
        "sales.where { .shop.tier == \"none\" }.sum(.qty * .price)",
        "sales.where { .shop.tier == \"none\" }.avg(.qty * .price)",
        "sales.where { .shop.tier == \"none\" }.group_by { .state }.select { state, n: count() }",
        "sales.where { .shop.tier == \"none\" }.select { n: count(), top: max(.qty * .price) }",
    ];
    // Shapes the fold declines, which must still answer, and the same
    // written with a bare field name inside a nested filter.
    let declined = [
        "sales.group_by { .state }.select { state, share: sum(.qty) / count() }",
        "sales.group_by { .shop.tags }.select { tags, n: count() }",
        "sales.group_by { .state }.select { state, group_count }",
        "sales.group_by { .state }.select { state, big: where { qty > 4 }.count() }",
        "sales.group_by { .state }.having { state == \"void\" }.select { state, n: count() }",
    ];
    // Errors are errors either way.
    let failing = [
        "sales.sum(.state + 1)",
        "sales.group_by { .state }.select { state, bad: sum(.shop.tier) }",
        "sales.where { .shop.tier == \"gold\" }.sum(.state)",
    ];
    let shape = |rows: Result<Vec<Document>, String>| {
        rows.map(|rows| {
            rows.iter()
                .map(|row| {
                    let mut fields: Vec<(String, Value)> = row
                        .fields
                        .iter()
                        .map(|(name, value)| (name.clone(), value.clone()))
                        .collect();
                    fields.sort_by(|left, right| left.0.cmp(&right.0));
                    (row.id.to_string(), row.schema.clone(), fields)
                })
                .collect::<Vec<_>>()
        })
    };
    let compare = |query: &str| {
        owl_db::executor::set_column_aggregation(false);
        let reference = shape(db.try_rows(query));
        owl_db::executor::set_column_aggregation(true);
        let before = owl_db::executor::column_folds_run();
        let fast = shape(db.try_rows(query));
        let folded = owl_db::executor::column_folds_run() > before;
        assert_eq!(fast, reference, "{query}");
        (reference, folded)
    };
    let mut answered = 0;
    for query in queries {
        let (reference, folded) = compare(query);
        // The comparison is only worth something if the fold is what
        // answered.
        // answered. A filtered count is the exception: rows the store
        // holds are counted where they are, which is quicker than folding.
        let counted_in_place = query.contains(".where") && query.ends_with(".count()");
        assert!(folded || counted_in_place, "not folded: {query}");
        let rows = reference.unwrap_or_else(|error| panic!("{error}\n{query}"));
        answered += usize::from(!rows.is_empty());
    }
    for query in through_reference {
        let (reference, _) = compare(query);
        assert!(reference.is_ok(), "{query}");
    }
    for query in declined {
        let (reference, folded) = compare(query);
        assert!(!folded, "folded: {query}");
        assert!(reference.is_ok_and(|rows| !rows.is_empty()), "{query}");
    }
    for query in failing {
        let (reference, _) = compare(query);
        assert!(reference.is_err(), "{query}");
    }
    // Compaction moves the rows out of memory into column segments, which
    // the fold then reads without a stored document to hand the evaluator.
    db.executor.store().compact().unwrap();
    for query in queries {
        let (reference, folded) = compare(query);
        // A collection whose rows are still held is counted in place.
        let counted_in_place = query.contains(".where") && query.ends_with(".count()");
        assert!(folded || counted_in_place, "not folded after compaction: {query}");
        assert!(reference.is_ok(), "{query}");
    }
    for query in declined.into_iter().chain(failing) {
        let _ = compare(query);
    }
    // And only if the answers are real.
    assert!(answered >= 40, "only {answered} queries returned rows");
    assert_eq!(
        db.scalar("sales.where { .shop.tier == \"gold\" }.count()", "count"),
        Value::Integer(45)
    );
    assert_eq!(
        db.rows("sales.group_by { .shop.region.name }.select { name, n: count() }").len(),
        3
    );
}

#[test]
fn shaping_rows_as_they_are_read_matches_shaping_built_rows() {
    let db = shop_ledger();
    let queries = [
        "sales.where { .state == \"paid\" }.select { id, qty, total: .qty * .price }",
        "sales.where { .state == \"paid\" && .qty > 3 }.select { id, tier: .shop.tier, value: .qty * .price }",
        "sales.where { .shop.region.zone == \"a\" }.select { id, region: .shop.region.name }.sort { .id.desc }.limit(7)",
        "sales.where { .memo == null }.select { id, memo, at }.count()",
        "sales.where { .qty > 5 }.select { shop, state }.distinct().count()",
        "sales.where { .backup != null }.select { id, backup: .backup.tier, sold: .shop.sales.count() }",
        "sales.select { id, month: format_date(.at, \"%m\") }.where { .month == \"03\" }",
        "sales.where { .qty > 2 }.where { .price < 20 }.select { id, cheap: .price < 5, memo }",
        "sales.where { .state == \"void\" }.select { id, qty, tier: .shop.tier }.sort { .qty.desc, .id.asc }.offset(3).limit(5)",
        "sales.select { shop_id: .shop.id, created_at, version }.limit(4)",
        "shops.where { .tier == \"gold\" }.select { id, tags, sold: .sales.sum(.qty), busy: .sales.where { .qty > 4 }.exists() }",
        "sales.where { .qty > 100 }.select { id, day: format_date(.at, \"%d\") }",
        "sales.where { .shop.tier == \"gold\" }.select { id, label: if .qty > 3 then \"big\" else \"small\" }",
    ];
    // Shapes answered another way: plain fields behind a plain filter go
    // to the physical pipeline, and every field, an index that narrows the
    // read, or a filter after a limit stay on the general path.
    let declined = [
        "sales.where { .state == \"paid\" }.select { id, qty, price }",
        "sales.where { .qty > 5 }.select { *, big: true }",
        "entries.where { .kind == \"debit\" && .day >= 4 }.select { id, amount: .amount * 2 }",
        "sales.limit(10).where { .qty > 3 }.select { id }",
    ];
    let failing = ["sales.where { .qty > 3 }.select { id, bad: .state + 1 }"];
    let shape = |rows: Result<Vec<Document>, String>| {
        rows.map(|rows| {
            rows.iter()
                .map(|row| {
                    (
                        row.id.to_string(),
                        row.schema.clone(),
                        serde_json::to_value(&row.fields).unwrap().to_string(),
                    )
                })
                .collect::<Vec<_>>()
        })
    };
    let compare = |query: &str| {
        owl_db::executor::set_column_aggregation(false);
        let reference = shape(db.try_rows(query));
        owl_db::executor::set_column_aggregation(true);
        let before = owl_db::executor::column_folds_run();
        let fast = shape(db.try_rows(query));
        let streamed = owl_db::executor::column_folds_run() > before;
        assert_eq!(fast, reference, "{query}");
        (reference, streamed)
    };
    let check = |compacted: bool| {
        let mut answered = 0;
        for query in queries {
            let (reference, streamed) = compare(query);
            assert!(streamed, "not streamed (compacted: {compacted}): {query}");
            let rows = reference.unwrap_or_else(|error| panic!("{error}\n{query}"));
            answered += usize::from(!rows.is_empty());
        }
        assert_eq!(answered, queries.len() - 1);
        for query in declined {
            let (reference, _) = compare(query);
            assert!(reference.is_ok_and(|rows| !rows.is_empty()), "{query}");
        }
        for query in failing {
            let (reference, _) = compare(query);
            assert!(reference.is_err(), "{query}");
        }
    };
    check(false);
    assert_eq!(
        db.rows("sales.where { .shop.tier == \"gold\" }.select { id }").len(),
        45
    );
    // The same from column segments, with no stored document in memory.
    db.executor.store().compact().unwrap();
    check(true);
}

#[test]
fn inserting_values_is_inserting_text_without_the_parse() {
    let schema = r#"
        schema owners { id: String, name: String, email: String unique }
        schema things {
          id: String,
          owner: Ref(owners),
          helper: Optional(Ref(owners)),
          made: DateTime,
          weight: Float,
          grade: Integer = 3,
          tags: List(String),
          box: { wide: Integer, deep: Integer },
          note: Optional(String),
          check(.weight >= 0)
        }
        owners.insert [ { id: "w1", name: "Ada", email: "a@x" }, { id: "w2", name: "Bo", email: "b@x" } ]
    "#;
    let written = Db::new();
    let given = Db::new();
    written.script(schema);
    given.script(schema);

    let text = |value: &str| Value::String(value.to_string().into());
    let row = |fields: Vec<(&str, Value)>| -> owl_db::Fields {
        fields
            .into_iter()
            .map(|(name, value)| (name.to_string(), value))
            .collect()
    };
    let shape = |wide: i64, deep: i64| {
        Value::Object(row(vec![("wide", Value::Integer(wide)), ("deep", Value::Integer(deep))]))
    };
    written.script(
        r#"things.insert [
          { id: "t1", owner: "w1", made: "2026-02-03T04:05:06Z", weight: 1.5, tags: ["a", "b"], box: { wide: 1, deep: 2 } },
          { id: "t2", owner: "w2", helper: "w1", made: "2026-02-04", weight: 2.5, grade: 9, tags: [], box: { wide: 3, deep: 4 }, note: "n" }
        ]"#,
    );
    let inserted = given
        .executor
        .insert_documents(
            "things",
            vec![
                row(vec![
                    ("id", text("t1")),
                    ("owner", text("w1")),
                    ("made", text("2026-02-03T04:05:06Z")),
                    ("weight", Value::Float(1.5)),
                    ("tags", Value::List(vec![text("a"), text("b")])),
                    ("box", shape(1, 2)),
                ]),
                row(vec![
                    ("id", text("t2")),
                    ("owner", text("w2")),
                    ("helper", text("w1")),
                    ("made", text("2026-02-04")),
                    ("weight", Value::Float(2.5)),
                    ("grade", Value::Integer(9)),
                    ("tags", Value::List(Vec::new())),
                    ("box", shape(3, 4)),
                    ("note", text("n")),
                ]),
            ],
        )
        .unwrap();
    assert_eq!(inserted.len(), 2);

    // Every field, typed and defaulted alike, and references that lead to
    // the same documents.
    let look = "things.sort { .id.asc }.select { id, owner: .owner.name, helper: .helper.name, made, weight, grade, tags, box, note, wide: .box.wide }";
    let seen = |db: &Db| -> Vec<String> {
        db.rows(look)
            .iter()
            .map(|row| serde_json::to_value(&row.fields).unwrap().to_string())
            .collect()
    };
    assert_eq!(seen(&given), seen(&written));
    assert_eq!(seen(&given).len(), 2);
    assert_eq!(
        given.scalar("things.where { .id == \"t1\" }.select { grade }", "grade"),
        Value::Integer(3)
    );
    assert_eq!(
        // Owner of one thing and helper on the other.
        given.scalar("owners.where { .id == \"w1\" }.select { n: .things.count() }", "n"),
        Value::Integer(2)
    );

    // What the language refuses, this refuses, in the same words, and a
    // refused batch leaves nothing behind.
    let good = |id: &str| {
        row(vec![
            ("id", text(id)),
            ("owner", text("w1")),
            ("made", text("2026-03-01")),
            ("weight", Value::Float(1.0)),
            ("tags", Value::List(Vec::new())),
            ("box", shape(1, 1)),
        ])
    };
    let with = |id: &str, name: &str, value: Value| {
        let mut fields = good(id);
        fields.insert(name.to_string(), value);
        fields
    };
    let cases: Vec<(&str, owl_db::Fields)> = vec![
        (r#"{ id: "t1", owner: "w1", made: "2026-03-01", weight: 1.0, tags: [], box: { wide: 1, deep: 1 } }"#, good("t1")),
        (r#"{ id: "t8", owner: "nobody", made: "2026-03-01", weight: 1.0, tags: [], box: { wide: 1, deep: 1 } }"#, with("t8", "owner", text("nobody"))),
        (r#"{ id: "t8", owner: "w1", made: "soon", weight: 1.0, tags: [], box: { wide: 1, deep: 1 } }"#, with("t8", "made", text("soon"))),
        (r#"{ id: "t8", owner: "w1", made: "2026-03-01", weight: -1.0, tags: [], box: { wide: 1, deep: 1 } }"#, with("t8", "weight", Value::Float(-1.0))),
        (r#"{ id: "t8", owner: "w1", made: "2026-03-01", weight: 1.0, tags: [], box: { wide: "x", deep: 1 } }"#, with("t8", "box", Value::Object(row(vec![("wide", text("x")), ("deep", Value::Integer(1))])))),
        (r#"{ id: "t8", owner: "w1", made: "2026-03-01", weight: 1.0, tags: [], box: { wide: 1, deep: 1 }, grade: "high" }"#, with("t8", "grade", text("high"))),
        (r#"{ id: "t8", owner: "w1", made: "2026-03-01", weight: "heavy", tags: [], box: { wide: 1, deep: 1 } }"#, with("t8", "weight", text("heavy"))),
    ];
    for (literal, fields) in cases {
        let by_text = written
            .try_rows(&format!(
                "things.insert [ {{ id: \"t7\", owner: \"w1\", made: \"2026-03-01\", weight: 1.0, tags: [], box: {{ wide: 1, deep: 1 }} }}, {literal} ]"
            ))
            .map(|rows| rows.len());
        let by_value = given
            .executor
            .insert_documents("things", vec![good("t7"), fields])
            .map(|rows| rows.len())
            .map_err(|error| error.to_string());
        assert!(by_text.is_err(), "{literal}");
        assert_eq!(by_value, by_text, "{literal}");
        assert_eq!(given.scalar("things.count()", "count"), Value::Integer(2), "{literal}");
    }

    // A whole number given for a Float is the float it denotes, written
    // either way, on insert and on update.
    written.script(
        r#"things.insert [ { id: "t5", owner: "w1", made: "2026-03-01", weight: 2, tags: [], box: { wide: 1, deep: 1 } } ]"#,
    );
    given
        .executor
        .insert_documents("things", vec![with("t5", "weight", Value::Integer(2))])
        .unwrap();
    for db in [&written, &given] {
        assert_eq!(
            db.scalar(r#"things.where { .id == "t5" }.select { weight }"#, "weight"),
            Value::Float(2.0)
        );
        db.rows(r#"things.where { .id == "t5" }.update { weight: 3 }"#);
        assert_eq!(
            db.scalar(r#"things.where { .id == "t5" }.select { weight }"#, "weight"),
            Value::Float(3.0)
        );
        db.rows(r#"things.where { .id == "t5" }.delete"#);
    }

    // A unique field, repeated within the batch and against what is stored.
    let owner = |id: &str, email: &str| row(vec![("id", text(id)), ("name", text("N")), ("email", text(email))]);
    for (batch, literal) in [
        (vec![owner("w3", "c@x"), owner("w4", "c@x")], r#"{ id: "w3", name: "N", email: "c@x" }, { id: "w4", name: "N", email: "c@x" }"#),
        (vec![owner("w3", "c@x"), owner("w4", "a@x")], r#"{ id: "w3", name: "N", email: "c@x" }, { id: "w4", name: "N", email: "a@x" }"#),
    ] {
        let by_text = written
            .try_rows(&format!("owners.insert [ {literal} ]"))
            .map(|rows| rows.len());
        let by_value = given
            .executor
            .insert_documents("owners", batch)
            .map(|rows| rows.len())
            .map_err(|error| error.to_string());
        assert!(by_text.is_err(), "{literal}");
        assert_eq!(by_value, by_text, "{literal}");
        assert_eq!(given.scalar("owners.count()", "count"), Value::Integer(2), "{literal}");
    }
    // And one that is fine goes in.
    given
        .executor
        .insert_documents("owners", vec![owner("w3", "c@x"), owner("w4", "d@x")])
        .unwrap();
    assert_eq!(given.scalar("owners.count()", "count"), Value::Integer(4));
}

fn directory() -> Db {
    let db = Db::new();
    db.script(
        r#"
        schema people {
          id: String,
          name: String,
          email: Optional(String),
          code: String,
          age: Integer,
          index(.code),
          index(.name)
        }
        people.insert [
          { id: "p1", name: "Ada Lovelace", email: "ada@math.org", code: "ab-100", age: 36 },
          { id: "p2", name: "alan turing", email: "alan@bletchley.uk", code: "ab-205", age: 41 },
          { id: "p3", name: "Grace Hopper", code: "ac-001", age: 85 },
          { id: "p4", name: "Édith Piaf", email: "edith@chanson.fr", code: "b.9", age: 47 },
          { id: "p5", name: "Bo", email: "BO@EXAMPLE.COM", code: "ab", age: 19 },
          { id: "p6", name: "a+b", email: "plus@example.com", code: "ab-1", age: 5 }
        ]
        "#,
    );
    db
}

#[test]
fn a_pattern_matches_text() {
    let db = directory();
    let ids = |filter: &str| db.ids(&format!("people.where {{ {filter} }}.sort {{ .id.asc }}.select {{ id }}"));

    // Found anywhere unless anchored.
    assert_eq!(ids(r#"matches(.name, "a")"#), ["p1", "p2", "p3", "p4", "p6"]);
    assert_eq!(ids(r#"matches(.name, "^a")"#), ["p2", "p6"]);
    assert_eq!(ids(r#"matches(.name, "r$")"#), ["p3"]);
    assert_eq!(ids(r#"matches(.name, "^Bo$")"#), ["p5"]);
    // Classes, repetition, alternation, and case on request.
    assert_eq!(ids(r#"matches(.code, "^ab-[0-9]{3}$")"#), ["p1", "p2"]);
    assert_eq!(ids(r#"matches(.name, "Lovelace|Hopper")"#), ["p1", "p3"]);
    assert_eq!(ids(r#"matches(.name, "(?i)^a")"#), ["p1", "p2", "p6"]);
    assert_eq!(ids(r#"matches(.email, "(?i)@example\\.com$")"#), ["p5", "p6"]);
    // A character that means something in a pattern is literal when escaped.
    assert_eq!(ids(r#"matches(.name, "a\\+b")"#), ["p6"]);
    assert_eq!(ids(r#"matches(.code, "^b\\.9")"#), ["p4"]);
    // Text is matched by character, not byte.
    assert_eq!(ids(r#"matches(.name, "^.dith")"#), ["p4"]);
    // An absent value matches nothing, and neither does a number.
    assert_eq!(ids(r#"matches(.email, "")"#), ["p1", "p2", "p4", "p5", "p6"]);
    assert_eq!(ids(r#"!matches(.email, "")"#), ["p3"]);
    assert_eq!(ids(r#"matches(.age, "3")"#), [] as [&str; 0]);
    // With other conditions, and as a value.
    assert_eq!(ids(r#"matches(.code, "^ab") && .age > 30"#), ["p1", "p2"]);
    assert_eq!(ids(r#"matches(.code, "^ac") || .age < 10"#), ["p3", "p6"]);
    assert_eq!(
        db.rows(r#"people.where { .id == "p1" }.select { id, uk: matches(.email, "\\.uk$"), org: matches(.email, "\\.org$") }"#)[0]
            .get_field("org"),
        Some(&Value::Boolean(true))
    );
    assert_eq!(
        db.scalar(r#"people.select { n: where { matches(.code, "^ab") }.count() }"#, "n"),
        Value::Integer(4)
    );
    assert_eq!(
        db.scalar(r#"people.where { matches(.name, "^[A-Z]") }.count()"#, "count"),
        Value::Integer(3)
    );

    // A pattern that is not one is an error that says so, not an empty answer.
    let error = db.try_rows(r#"people.where { matches(.name, "(unclosed") }"#).unwrap_err();
    assert!(error.contains("not a valid pattern"), "{error}");
    assert!(db.try_rows(r#"people.where { matches(.name) }"#).is_err());
    assert!(db.try_rows(r#"people.where { matches(.name, 3) }"#).is_err());
}

#[test]
fn an_anchored_pattern_reads_only_the_rows_that_could_match() {
    let db = directory();
    // `^ab-` can only match codes from "ab-" up to, not including, "ab.".
    // With an index on the field that range is all that is read.
    let anchored = [
        (r#"matches(.code, "^ab-")"#, vec!["p1", "p2", "p6"]),
        (r#"matches(.code, "^ab-1")"#, vec!["p1", "p6"]),
        (r#"matches(.code, "^ab")"#, vec!["p1", "p2", "p5", "p6"]),
        (r#"matches(.code, "^ab-[0-9]+$")"#, vec!["p1", "p2", "p6"]),
        (r#"matches(.code, "^b\\.9$")"#, vec!["p4"]),
        (r#"matches(.code, "^zz")"#, vec![]),
        (r#"matches(.name, "^Ada L") && .age > 30"#, vec!["p1"]),
    ];
    for (filter, expected) in anchored {
        let query = format!("people.where {{ {filter} }}.sort {{ .id.asc }}.select {{ id, name }}");
        assert_eq!(db.ids(&query), expected, "{filter}");
        let plan = db.rows(&format!("{query}.explain()"));
        assert_eq!(
            plan[0].get_field("uses_index"),
            Some(&Value::Boolean(true)),
            "{filter}: {:?}",
            plan[0].fields
        );
    }
    // Patterns that give no fixed start are answered all the same, by
    // testing every row.
    let unanchored = [
        (r#"matches(.code, "ab-")"#, vec!["p1", "p2", "p6"]),
        (r#"matches(.code, "(?i)^AB-")"#, vec!["p1", "p2", "p6"]),
        (r#"matches(.code, "^(ab|ac)-")"#, vec!["p1", "p2", "p3", "p6"]),
        (r#"matches(.code, "^a?b")"#, vec!["p1", "p2", "p4", "p5", "p6"]),
        (r#"matches(.code, "^ab*-")"#, vec!["p1", "p2", "p6"]),
        (r#"matches(.code, "^")"#, vec!["p1", "p2", "p3", "p4", "p5", "p6"]),
    ];
    for (filter, expected) in unanchored {
        let query = format!("people.where {{ {filter} }}.sort {{ .id.asc }}.select {{ id }}");
        assert_eq!(db.ids(&query), expected, "{filter}");
    }
}

#[test]
fn a_range_of_text_is_the_same_rows_with_or_without_an_index() {
    let db = Db::new();
    db.script(
        r#"
        schema words { id: String, indexed: String, plain: String, n: Integer, index(.indexed) }
        "#,
    );
    // Words chosen to sit either side of every boundary a byte comparison
    // has: a prefix of another word, case, an accent, an empty word.
    let words = [
        "", "A", "Z", "a", "ab", "ab-", "ab-1", "ab.", "abc", "ac", "b", "z", "zz", "é", "éa", "~",
        "ab-9", "ab-10", "aB", "AB",
    ];
    let mut rows = String::from("words.insert [\n");
    for (index, word) in words.iter().enumerate() {
        rows.push_str(&format!(
            "  {{ id: \"w{index:02}\", indexed: \"{word}\", plain: \"{word}\", n: {index} }},\n"
        ));
    }
    rows.truncate(rows.len() - 2);
    rows.push_str("\n]");
    db.script(&rows);

    let bounds = ["", "a", "ab", "ab-", "ab.", "b", "é", "zz", "~", "A"];
    for low in bounds {
        for (low_op, high_op) in [(">=", "<"), (">", "<=")] {
            for high in bounds {
                let expected: Vec<String> = words
                    .iter()
                    .enumerate()
                    .filter(|(_, word)| {
                        let above = if low_op == ">=" { **word >= low } else { **word > low };
                        let below = if high_op == "<" { **word < high } else { **word <= high };
                        above && below
                    })
                    .map(|(index, _)| format!("w{index:02}"))
                    .collect();
                for field in ["indexed", "plain"] {
                    let query = format!(
                        "words.where {{ .{field} {low_op} \"{low}\" && .{field} {high_op} \"{high}\" }}.sort {{ .id.asc }}.select {{ id }}"
                    );
                    assert_eq!(db.ids(&query), expected, "{query}");
                    // And when something the pipeline cannot do follows.
                    let general = format!(
                        "words.where {{ .{field} {low_op} \"{low}\" && .{field} {high_op} \"{high}\" && .n * 1 >= 0 }}.sort {{ .id.asc }}.select {{ id }}"
                    );
                    assert_eq!(db.ids(&general), expected, "{general}");
                }
            }
        }
    }
    let plan = db.rows(r#"words.where { .indexed >= "ab" && .indexed < "ac" }.select { id }.explain()"#);
    assert_eq!(plan[0].get_field("uses_index"), Some(&Value::Boolean(true)), "{:?}", plan[0].fields);
}

#[test]
fn sorting_whole_rows_keeps_every_field() {
    let db = graph();
    let fields = |query: &str| -> Vec<Vec<String>> {
        db.rows(query)
            .iter()
            .map(|row| {
                let mut names: Vec<String> = row.fields.keys().cloned().collect();
                names.sort();
                names
            })
            .collect()
    };
    let whole = vec!["amount".to_string(), "id".to_string(), "status".to_string(), "user".to_string()];
    for query in [
        "orders.sort { .id.asc }",
        "orders.where { .amount >= 10 }.sort { .id.asc }",
        "orders.where { .amount >= 10.0 }.sort { .id.desc }",
        "orders.where { .amount >= 10 }.sort { .amount.desc }",
        "orders.where { .amount >= 10 }.sort { .id.asc }.limit(2)",
        "orders.where { .status == \"paid\" }.sort { .id.asc }",
        "orders.where { .amount >= 10 }",
    ] {
        let got = fields(query);
        assert!(!got.is_empty(), "{query}");
        for row in got {
            assert_eq!(row, whole, "{query}");
        }
    }
}

#[test]
fn counting_related_rows_from_an_index_matches_counting_them_from_rows() {
    let db = Db::new();
    db.script(
        r#"
        schema people { id: String, name: String }
        schema tasks {
          id: String,
          owner: Ref(people) as owned,
          reviewer: Optional(Ref(people)) as reviewing,
          state: String,
          effort: Integer,
          urgent: Boolean,
          index(.state, .owner),
          index(.urgent, .state, .owner),
          index(.reviewer)
        }
        "#,
    );
    let mut people = String::from("people.insert [\n");
    for index in 0..120 {
        people.push_str(&format!("  {{ id: \"p{index:03}\", name: \"P{index}\" }},\n"));
    }
    people.truncate(people.len() - 2);
    people.push_str("\n]");
    db.script(&people);
    let mut tasks = String::from("tasks.insert [\n");
    for index in 0..600 {
        let reviewer = if index % 3 == 0 {
            format!(", reviewer: \"p{:03}\"", (index * 11) % 120)
        } else {
            String::new()
        };
        tasks.push_str(&format!(
            "  {{ id: \"k{index:03}\", owner: \"p{:03}\", state: \"{}\", effort: {}, urgent: {}{reviewer} }},\n",
            // Some people own nothing.
            (index * 7) % 100,
            ["open", "done", "done", "blocked"][index % 4],
            index % 9,
            index % 5 == 0,
        ));
    }
    tasks.truncate(tasks.len() - 2);
    tasks.push_str("\n]");
    db.script(&tasks);

    // Answered from an index: every filter an equality, and an index on
    // those fields followed by the reference.
    let indexed = [
        "people.select { id, n: .owned.where { .state == \"done\" }.count() }",
        "people.where { .owned.where { .state == \"blocked\" }.exists() }.select { id }",
        "people.select { id, n: .owned.where { .state == \"open\" && .urgent == true }.count() }",
        "people.select { id, n: .owned.where { .urgent == false }.where { .state == \"done\" }.count() }",
        "people.where { !.reviewing.exists() }.count()",
        "people.select { id, r: .reviewing.count() }",
        "people.select { id, none: .owned.where { .state == \"never\" }.count() }",
        "people.where { .owned.where { .state == \"done\" }.exists() && !.reviewing.exists() }.count()",
    ];
    // Not answered from one, and still right: a range, a field outside the
    // index, an aggregate of a field, no index that ends in the reference.
    let scanned = [
        "people.select { id, n: .owned.where { .effort > 4 }.count() }",
        "people.select { id, n: .owned.where { .state == \"done\" && .effort == 3 }.count() }",
        "people.select { id, total: .owned.where { .state == \"done\" }.sum(.effort) }",
        "people.select { id, n: .owned.count() }",
        "people.select { id, n: .owned.where { .state == \"done\" || .state == \"open\" }.count() }",
    ];
    let rows = |query: &str, fast: bool| {
        owl_db::executor::set_column_aggregation(fast);
        let before = owl_db::executor::index_tallies_run();
        let rows: Vec<String> = db
            .rows(query)
            .iter()
            .map(|row| serde_json::to_value(&row.fields).unwrap().to_string())
            .collect();
        owl_db::executor::set_column_aggregation(true);
        (rows, owl_db::executor::index_tallies_run() > before)
    };
    let check = |when: &str| {
        for query in indexed {
            let (reference, _) = rows(query, false);
            let (fast, from_index) = rows(query, true);
            assert!(!reference.is_empty(), "{query}");
            assert_eq!(fast, reference, "{when}: {query}");
            assert!(from_index, "{when}: not answered from an index: {query}");
        }
        for query in scanned {
            let (reference, _) = rows(query, false);
            let (fast, from_index) = rows(query, true);
            assert_eq!(fast, reference, "{when}: {query}");
            assert!(!from_index, "{when}: answered from an index: {query}");
        }
    };
    check("as loaded");
    assert_eq!(
        db.scalar("people.where { .owned.where { .state == \"blocked\" }.exists() }.count()", "count"),
        Value::Integer(25)
    );

    // The index follows every change, so the answers do.
    db.script(
        r#"
        tasks.where { .id == "k001" }.update { owner: "p119", state: "blocked" }
        tasks.where { .id == "k003" }.update { reviewer: "p118" }
        tasks.where { .state == "blocked" && .effort > 6 }.delete
        tasks.where { .id == "k002" }.update { urgent: true }
        tasks.where { .id == "k006" }.update { reviewer: null }
        tasks.insert { id: "k900", owner: "p117", state: "done", effort: 1, urgent: false }
        "#,
    );
    check("after changes");
    assert_eq!(
        db.scalar("people.where { .id == \"p117\" }.select { n: .owned.where { .state == \"done\" }.count() }", "n"),
        Value::Integer(1)
    );
    db.executor.store().compact().unwrap();
    check("after compaction");
}

#[test]
fn related_rows_are_the_same_however_few_fields_are_read() {
    let db = graph();
    let value = |query: &str| {
        let mut rows: Vec<String> = db
            .rows(query)
            .iter()
            // JSON objects print with sorted keys, so equal rows print alike.
            .map(|row| serde_json::to_value(&row.fields).unwrap().to_string())
            .collect();
        rows.sort();
        rows
    };
    // Each pair asks one question twice: once so that only named fields of
    // the related rows are read, once so that whole rows are.
    let pairs = [
        (
            "users.select { id, n: .orders.count() }",
            "users.select { id, n: .orders.select { * }.count() }",
        ),
        (
            "users.select { id, paid: .orders.where { .status == \"paid\" }.sum(.amount) }",
            "users.select { id, paid: .orders.select { * }.where { .status == \"paid\" }.sum(.amount) }",
        ),
        (
            "users.where { .orders.where { .status == \"paid\" }.exists() }.select { id }",
            "users.where { .orders.select { * }.where { .status == \"paid\" }.exists() }.select { id }",
        ),
        (
            "teams.select { id, spent: .users.orders.sum(.amount), names: .users.select { name } }",
            "teams.select { id, spent: .users.orders.select { * }.sum(.amount), names: .users.select { name } }",
        ),
        // The related row's own references and relationships still resolve.
        (
            "teams.select { id, cities: .users.select { c: .profile.city, t: .team.name, n: .orders.count() } }",
            "teams.select { id, cities: .users.select { c: .profile.city, t: .team.name, n: .orders.select { * }.count() } }",
        ),
    ];
    for (trimmed, whole) in pairs {
        assert_eq!(value(trimmed), value(whole), "{trimmed}");
    }
    assert_eq!(
        value("users.where { .id == \"u1\" }.select { n: .orders.count(), paid: .orders.where { .status == \"paid\" }.sum(.amount) }"),
        value("users.where { .id == \"u1\" }.select { n: 2, paid: 120.0 }")
    );
    // Unshaped related rows are whole rows.
    let rows = db.rows("users.where { .id == \"u3\" }.select { o: .orders.first() }");
    let Some(Value::Object(order)) = rows[0].get_field("o") else {
        panic!("{rows:?}");
    };
    assert_eq!(order.get("status"), Some(&text("paid")));
    assert_eq!(order.get("amount"), Some(&Value::Float(300.0)));
}

#[test]
fn a_filter_means_the_same_whichever_part_storage_evaluates() {
    let db = graph();
    let ids = |query: &str| {
        let mut ids = db.ids(query);
        ids.sort();
        ids
    };
    // A reference test and a plain test, in either order, with the plain
    // part on its own as the reference answer filtered by hand.
    assert_eq!(
        ids(r#"orders.where { .user.team.name == "Core" && .amount > 100 }"#),
        ["r1", "r3"]
    );
    assert_eq!(
        ids(r#"orders.where { .amount > 100 && .user.team.name == "Core" }"#),
        ["r1", "r3"]
    );
    assert_eq!(
        ids(r#"orders.where { .status == "paid" && .user.name == "Ada" && .amount >= 120 }"#),
        ["r1"]
    );
    assert_eq!(
        ids(r#"orders.where { (.user.name == "Ada" || .amount > 200) && .status == "paid" }"#),
        ["r1", "r3"]
    );
    assert_eq!(
        ids(r#"orders.where { .user.name == "Nobody" && .status == "paid" }"#),
        Vec::<String>::new()
    );
    assert_eq!(
        db.scalar(
            r#"orders.where { .status == "paid" && .user.team.name == "Core" }.sum(.amount)"#,
            "sum"
        ),
        Value::Float(420.0)
    );
}

#[test]
fn a_filter_through_a_reference_gives_the_rows_a_scan_gives_in_the_same_order() {
    let db = Db::new();
    db.script(
        r#"
        schema owners { id: String, kind: String, rank: Integer }
        schema things {
          id: String,
          owner: Ref(owners),
          backup: Optional(Ref(owners)),
          size: Integer,
          note: String
        }
        "#,
    );
    let mut owners = String::from("owners.insert [\n");
    for index in 0..40 {
        owners.push_str(&format!(
            "  {{ id: \"w{index:02}\", kind: \"{}\", rank: {} }},\n",
            match index % 8 {
                0 => "rare",
                1..=2 => "some",
                _ => "common",
            },
            index % 5
        ));
    }
    owners.truncate(owners.len() - 2);
    owners.push_str("\n]");
    db.script(&owners);
    // Inserted out of id order, so insertion order and id order differ.
    let mut things = String::from("things.insert [\n");
    for step in 0..200 {
        let index = (step * 73) % 200;
        let backup = if index % 3 == 0 {
            format!(", backup: \"w{:02}\"", (index * 11) % 40)
        } else {
            String::new()
        };
        things.push_str(&format!(
            "  {{ id: \"t{index:03}\", owner: \"w{:02}\", size: {}, note: \"n{}\"{backup} }},\n",
            (index * 7) % 40,
            index % 17,
            index % 4
        ));
    }
    things.truncate(things.len() - 2);
    things.push_str("\n]");
    db.script(&things);

    // `in` with one value asks the same question in a form that is always
    // answered by scanning.
    let agree = |through: &str, scanned: &str| {
        let rows = |query: &str| {
            db.rows(query)
                .iter()
                .map(|row| serde_json::to_value(&row.fields).unwrap().to_string())
                .collect::<Vec<_>>()
        };
        let left = rows(through);
        assert_eq!(left, rows(scanned), "{through}");
        left.len()
    };
    let cases = [
        // Few owners pass, then many, then none.
        (r#".owner.kind == "rare""#, r#".owner.kind in ["rare"]"#),
        (r#".owner.kind == "common""#, r#".owner.kind in ["common"]"#),
        (r#".owner.kind == "absent""#, r#".owner.kind in ["absent"]"#),
        (r#".owner.rank == 3"#, r#".owner.rank in [3]"#),
        (r#".backup.kind == "rare""#, r#".backup.kind in ["rare"]"#),
        (
            r#".owner.kind == "rare" && .size > 5"#,
            r#".owner.kind in ["rare"] && .size > 5"#,
        ),
        (
            r#".size > 5 && .note == "n1" && .owner.kind == "rare""#,
            r#".size > 5 && .note == "n1" && .owner.kind in ["rare"]"#,
        ),
        (
            r#".owner.kind == "rare" && .backup.kind == "some""#,
            r#".owner.kind in ["rare"] && .backup.kind in ["some"]"#,
        ),
    ];
    let tails = [
        "",
        ".select { id, size }",
        ".limit(7)",
        ".offset(3).limit(4).select { id, k: .owner.kind }",
        ".sort { .size.desc }.limit(9).select { id, size }",
        ".count()",
        ".sum(.size)",
        ".group_by { .note }.select { note, n: count() }",
        ".first()",
    ];
    let mut some_rows = 0;
    for (through, scanned) in cases {
        for tail in tails {
            some_rows += agree(
                &format!("things.where {{ {through} }}{tail}"),
                &format!("things.where {{ {scanned} }}{tail}"),
            );
        }
    }
    assert!(some_rows > 100, "the cases should return rows: {some_rows}");
    assert_eq!(
        db.ids(r#"things.where { .owner.kind == "rare" }.limit(3)"#),
        ["t000", "t008", "t016"]
    );

    // Still true after rows move between owners, gain and lose references,
    // and disappear.
    db.script(
        r#"
        things.where { .id == "t000" }.update { owner: "w03" }
        things.where { .id == "t001" }.update { owner: "w00" }
        things.where { .id == "t003" }.update { backup: "w08" }
        things.where { .id == "t040" }.delete
        owners.where { .id == "w16" }.update { kind: "common" }
        "#,
    );
    for (through, scanned) in cases {
        agree(
            &format!("things.where {{ {through} }}.select {{ id, size }}"),
            &format!("things.where {{ {scanned} }}.select {{ id, size }}"),
        );
    }
    assert_eq!(
        db.ids(r#"things.where { .owner.kind == "rare" }.limit(3)"#),
        ["t001", "t016", "t024"]
    );
}

#[test]
fn counting_related_rows_for_every_row_matches_counting_them_one_row_at_a_time() {
    let db = Db::new();
    db.script(
        r#"
        schema people { id: String, name: String }
        schema tasks {
          id: String,
          owner: Ref(people) as owned,
          reviewer: Optional(Ref(people)) as reviewing,
          state: String,
          effort: Integer
        }
        schema notes { id: String, author: Optional(Ref(people)), kind: String }
        schema badges { id: String, holders: List(Ref(people)) }
        "#,
    );
    let mut people = String::from("people.insert [\n");
    for index in 0..150 {
        people.push_str(&format!("  {{ id: \"p{index:03}\", name: \"P{index}\" }},\n"));
    }
    people.truncate(people.len() - 2);
    people.push_str("\n]");
    db.script(&people);
    let mut tasks = String::from("tasks.insert [\n");
    for index in 0..500 {
        let reviewer = if index % 4 == 0 {
            format!(", reviewer: \"p{:03}\"", (index * 13) % 150)
        } else {
            String::new()
        };
        tasks.push_str(&format!(
            "  {{ id: \"k{index:03}\", owner: \"p{:03}\", state: \"{}\", effort: {}{reviewer} }},\n",
            // Some people own nothing.
            (index * 7) % 120,
            ["open", "done", "done", "blocked"][index % 4],
            index % 9
        ));
    }
    tasks.truncate(tasks.len() - 2);
    tasks.push_str("\n]");
    db.script(&tasks);
    let mut notes = String::from("notes.insert [\n");
    for index in 0..300 {
        let author = if index % 5 == 0 {
            String::new()
        } else {
            format!(", author: \"p{:03}\"", (index * 11) % 150)
        };
        notes.push_str(&format!(
            "  {{ id: \"n{index:03}\", kind: \"{}\"{author} }},\n",
            ["memo", "todo"][index % 2]
        ));
    }
    notes.truncate(notes.len() - 2);
    notes.push_str("\n]");
    db.script(&notes);
    db.script(
        r#"badges.insert [ { id: "b1", holders: ["p000", "p001", "p001"] }, { id: "b2", holders: ["p001"] } ]"#,
    );

    let queries = [
        "people.select { id, n: .owned.count() }",
        "people.select { id, n: .owned.where { .state == \"done\" }.count(), any: .owned.where { .state == \"blocked\" && .effort > 3 }.exists() }",
        "people.select { id, r: .reviewing.count(), has: .reviewing.exists() }",
        "people.select { id, n: .notes.count(), todo: .notes.where { .kind == \"todo\" }.exists() }",
        "people.where { .owned.where { .state == \"open\" }.exists() && !.notes.exists() }.select { id }",
        "people.where { .owned.count() > 4 }.count()",
        "people.sort { .id.desc }.select { id, n: .owned.where { .effort >= 8 }.count() }.where { n > 0 }",
        // Through a list of references, where one column cannot answer.
        "people.select { id, b: .badges.count() }",
        // Mixed with forms that need the rows themselves.
        "people.select { id, n: .owned.count(), most: .owned.max(.effort), first: .owned.sort { .id.asc }.first().id }",
        // An aggregate of the related rows rather than a count of them.
        "people.select { id, effort: .owned.sum(.effort), mean: .owned.avg(.effort), low: .owned.min(.effort), high: .owned.max(.effort) }",
        "people.select { id, done: .owned.where { .state == \"done\" }.sum(.effort), last: .owned.max(.id), state: .owned.min(.state) }",
        "people.select { id, reviewed: .reviewing.avg(.effort), blocked: .reviewing.where { .state == \"blocked\" }.max(.effort) }",
        "people.where { .owned.sum(.effort) > 20 }.sort { .id.asc }.select { id }",
        "people.select { id, b: .badges.max(.id), n: .notes.min(.kind) }",
    ];
    let check = || {
        for query in queries {
            let rows = |fast: bool| {
                owl_db::executor::set_column_aggregation(fast);
                let rows: Vec<String> = db
                    .rows(query)
                    .iter()
                    .map(|row| serde_json::to_value(&row.fields).unwrap().to_string())
                    .collect();
                owl_db::executor::set_column_aggregation(true);
                rows
            };
            let reference = rows(false);
            assert!(reference.len() > 0 || query.contains("count() > 4"), "{query}");
            assert_eq!(rows(true), reference, "{query}");
        }
    };
    check();
    assert_eq!(
        db.scalar("people.where { .id == \"p007\" }.select { n: .owned.count() }", "n"),
        Value::Integer(5)
    );
    assert_eq!(
        db.scalar("people.where { !.owned.exists() }.count()", "count"),
        Value::Integer(30)
    );

    // Still true after rows change hands, lose references and disappear.
    db.script(
        r#"
        tasks.where { .id == "k000" }.update { owner: "p149" }
        tasks.where { .id == "k004" }.update { reviewer: "p149" }
        tasks.where { .state == "blocked" && .effort > 6 }.delete
        notes.where { .kind == "todo" && .id < "n050" }.delete
        tasks.where { .id == "k001" }.update { state: "blocked", effort: 5 }
        "#,
    );
    check();
    assert_eq!(
        db.scalar("people.where { !.owned.exists() }.count()", "count"),
        Value::Integer(29)
    );
}

/// Five wrong answers the completeness matrix turned up, each given without
/// an error.
#[test]
fn what_the_matrix_found_stays_fixed() {
    let db = Db::new();
    db.script(
        r#"
        schema buyers { id: String, email: String }
        schema sales { id: String, buyer: Ref(buyers), total: Integer, lines: List({ sku: String, qty: Integer }) }
        buyers.insert [ { id: "b1", email: "ada@x.io" }, { id: "b2", email: "bob@y.org" }, { id: "b3", email: "cy@z.net" } ]
        sales.insert [
          { id: "s1", buyer: "b1", total: 10, lines: [ { sku: "pen", qty: 7 }, { sku: "ink", qty: 1 } ] },
          { id: "s2", buyer: "b1", total: 70, lines: [ { sku: "desk", qty: 1 } ] },
          { id: "s3", buyer: "b2", total: 30, lines: [] }
        ]
        "#,
    );
    let int = Value::Integer;
    let list = |values: &[i64]| Value::List(values.iter().copied().map(Value::Integer).collect());

    // A field read after a nested where, sort or last is the field of each
    // row left, not null.
    let row = &db.rows(
        r#"buyers.where { .id == "b1" }.select {
             over: .sales.where { .total > 50 }.total,
             sorted: .sales.sort { .total.desc }.total,
             none: .sales.where { .total > 999 }.total,
             skus: .sales.lines.where { .qty > 1 }.sku,
             who: .sales.where { .total > 50 }.buyer.email
           }"#,
    )[0];
    assert_eq!(row.get_field("over"), Some(&list(&[70])));
    assert_eq!(row.get_field("sorted"), Some(&list(&[70, 10])));
    assert_eq!(row.get_field("none"), Some(&Value::List(vec![])));
    assert_eq!(row.get_field("skus"), Some(&Value::List(vec![text("pen")])));
    assert_eq!(row.get_field("who"), Some(&Value::List(vec![text("ada@x.io")])));
    // What is stored as a list of plain values still has no fields.
    db.script(r#"notes.insert { id: "n1", tags: ["a", "b"] }"#);
    assert_eq!(db.scalar("notes.select { t: (.tags + []).nothing }", "t"), Value::Null);

    // `in` over a filtered query's field.
    assert_eq!(db.ids("buyers.where { .id in sales.where { .total > 20 }.buyer.id }.sort { .id.asc }"), ["b1", "b2"]);
    assert_eq!(db.ids("buyers.where { !(.id in sales.where { .total > 20 }.buyer.id) }"), ["b3"]);

    // A path reduced beside an aggregate ranges over every row, as it does
    // in a group.
    let row = &db.rows("sales.select { n: count(), buyers: .buyer.distinct().count(), units: .lines.qty.sum() }")[0];
    assert_eq!(row.get_field("n"), Some(&int(3)));
    assert_eq!(row.get_field("buyers"), Some(&int(2)));
    assert_eq!(row.get_field("units"), Some(&int(9)));
    let grouped = &db.rows("sales.group_by { all: 1 }.select { n: count(), buyers: .buyer.distinct().count(), units: .lines.qty.sum() }")[0];
    assert_eq!(grouped.get_field("buyers"), row.get_field("buyers"));
    assert_eq!(grouped.get_field("units"), row.get_field("units"));
    // On its own, with no aggregate beside it, it is still about each row.
    assert_eq!(db.rows("buyers.sort { .id.asc }.select { id, n: .sales.count() }").len(), 3);

    // A library statistic written as a call gives one answer for all rows,
    // the one its other forms give.
    let called = db.scalar("sales.select { sd: stddev_pop(.total) }", "sd");
    assert_eq!(db.rows("sales.select { sd: stddev_pop(.total) }").len(), 1);
    assert_eq!(called, db.scalar("sales.total.stddev_pop()", "stddev_pop"));
    assert!(matches!(called, Value::Float(found) if (found - 24.944382578492944).abs() < 1e-9), "{called:?}");

    // `split` gives a list.
    let row = &db.rows(r#"buyers.where { .id == "b1" }.select { parts: split(.email, "@"), n: split(.email, "@").count(), host: split(.email, "@")[1] }"#)[0];
    assert_eq!(row.get_field("parts"), Some(&Value::List(vec![text("ada"), text("x.io")])));
    assert_eq!(row.get_field("n"), Some(&int(2)));
    assert_eq!(row.get_field("host"), Some(&text("x.io")));
}

#[test]
fn a_filter_keeps_the_order_of_a_scan_whether_or_not_an_index_serves_it() {
    let db = Db::new();
    // Inserted out of id order, with levels that put the index's order at
    // odds with it.
    db.script(
        r#"
        schema staff { id: String, name: String, level: Integer, pay: Integer, index(.level) }
        staff.insert [
          { id: "s07", name: "G", level: 1, pay: 10 }, { id: "s02", name: "B", level: 2, pay: 20 },
          { id: "s09", name: "I", level: 1, pay: 30 }, { id: "s01", name: "A", level: 3, pay: 40 },
          { id: "s05", name: "E", level: 2, pay: 50 }, { id: "s03", name: "C", level: 1, pay: 60 },
          { id: "s08", name: "H", level: 4, pay: 70 }, { id: "s04", name: "D", level: 2, pay: 80 },
          { id: "s06", name: "F", level: 1, pay: 90 }
        ]
        "#,
    );
    let names = |query: &str| -> Vec<String> {
        db.rows(query)
            .iter()
            .map(|row| match row.get_field("name") {
                Some(Value::String(name)) => name.to_string(),
                other => panic!("no name in {other:?}"),
            })
            .collect()
    };
    // The index is used, and the rows are as a scan gives them: by id.
    let explained = &db.rows("staff.where { .level < 3 }.explain()")[0];
    assert_eq!(explained.get_field("uses_index"), Some(&Value::Boolean(true)));
    assert_eq!(db.ids("staff.where { .level < 3 }"), ["s02", "s03", "s04", "s05", "s06", "s07", "s09"]);
    assert_eq!(db.ids("staff.where { .level == 1 }"), ["s03", "s06", "s07", "s09"]);
    // Shaped rows too.
    assert_eq!(names("staff.where { .level < 3 }.select { name }"), ["B", "C", "D", "E", "F", "G", "I"]);
    // The same filter with another before it, which no index serves.
    assert_eq!(
        db.ids("staff.where { .pay > 0 }.where { .level < 3 }"),
        db.ids("staff.where { .level < 3 }")
    );
    assert_eq!(db.ids("staff.where { .level < 3 && .pay > 25 }"), ["s03", "s04", "s05", "s06", "s09"]);
    // Taking some of the rows takes the first by that order.
    assert_eq!(db.ids("staff.where { .level < 3 }.limit(3)"), ["s02", "s03", "s04"]);
    assert_eq!(db.ids("staff.where { .level < 3 }.offset(5)"), ["s07", "s09"]);
    assert_eq!(db.ids("staff.where { .level < 3 }.first()"), ["s02"]);
    assert_eq!(names("staff.where { .level < 3 }.limit(2).select { name }"), ["B", "C"]);
    // A sort still decides the order when one is written.
    assert_eq!(db.ids("staff.where { .level < 3 }.sort { .pay.desc }.limit(2)"), ["s06", "s04"]);
    // One value has no order to keep.
    assert_eq!(db.scalar("staff.where { .level < 3 }.count()", "count"), Value::Integer(7));

    // A sort keeps that order among the rows it finds equal, whichever way
    // the rows were read.
    assert_eq!(db.ids("staff.where { .level == 1 }.sort { .level.desc }"), ["s03", "s06", "s07", "s09"]);
    assert_eq!(db.ids("staff.where { .level < 3 }.sort { .level.asc }.limit(5)"), ["s03", "s06", "s07", "s09", "s02"]);
    assert_eq!(db.ids("staff.sort { .level.asc }.limit(5)"), ["s03", "s06", "s07", "s09", "s02"]);
    assert_eq!(db.ids("staff.sort { .level.desc }.limit(3)"), ["s08", "s01", "s02"]);
}

#[test]
fn two_filters_and_a_select_keep_their_rows_when_an_index_serves_the_first() {
    let db = Db::new();
    db.script(
        r#"
        schema jobs { id: String, state: String, cost: Integer, name: String, index(.state) }
        jobs.insert [
          { id: "j1", state: "paused", cost: 30, name: "one" },
          { id: "j2", state: "active", cost: 30, name: "two" },
          { id: "j3", state: "paused", cost: 50, name: "three" }
        ]
        "#,
    );
    // The index reads the paused jobs, and each record is decoded only as
    // far as the select asks. The record must still hold the state, or it
    // fails the index's own test and every row is lost.
    assert_eq!(db.ids("jobs.where { .state == \"paused\" }.where { .cost == 30 }.select { id }"), ["j1"]);
    assert_eq!(db.ids("jobs.where { .state == \"paused\" }.where { .cost > 10 }.select { id, cost }"), ["j1", "j3"]);
    assert_eq!(db.ids("jobs.where { .state == \"paused\" }.where { .name == \"three\" }.select { id, n: .name }"), ["j3"]);
    assert_eq!(
        db.ids("jobs.where { .state == \"paused\" }.where { .cost > 10 }.sort { .cost.desc }.limit(5).select { id }"),
        ["j3", "j1"]
    );
    // The same written as one filter, and without the select.
    assert_eq!(db.ids("jobs.where { .state == \"paused\" && .cost == 30 }.select { id }"), ["j1"]);
    assert_eq!(db.ids("jobs.where { .state == \"paused\" }.where { .cost == 30 }"), ["j1"]);
}
