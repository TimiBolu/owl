//! Points on the earth: a `Point` field, how far apart two points are,
//! the rows nearest a place, and the rows inside a box. The places are
//! real ones, so every distance can be checked against a map.

use owl_db::storage::RustStore;
use owl_db::{execute_oql_file, parse_oql, parse_oql_file, Document, QueryExecutor, Value};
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
        Self { _directory: directory, executor: QueryExecutor::new_with_real_clock(store) }
    }

    fn try_script(&self, source: &str) -> Result<(), String> {
        let file = parse_oql_file(source).map_err(|error| error.to_string())?;
        let report = execute_oql_file(&file, &self.executor).map_err(|error| error.to_string())?;
        match report.errors.is_empty() {
            true => Ok(()),
            false => Err(report.errors.join("; ")),
        }
    }

    fn script(&self, source: &str) {
        self.try_script(source).unwrap_or_else(|error| panic!("{error}\n{source}"));
    }

    fn try_rows(&self, query: &str) -> Result<Vec<Document>, String> {
        let query = parse_oql(query).map_err(|error| error.to_string())?;
        self.executor.execute_query(&query).map_err(|error| error.to_string())
    }

    fn rows(&self, query: &str) -> Vec<Document> {
        self.try_rows(query).unwrap_or_else(|error| panic!("{error}\n{query}"))
    }

    fn ids(&self, query: &str) -> Vec<String> {
        self.rows(query)
            .iter()
            .map(|row| match row.get_field("id") {
                Some(Value::String(id)) => id.clone(),
                other => panic!("a row with no id: {other:?}"),
            })
            .collect()
    }

    fn number(&self, row: &Document, field: &str) -> f64 {
        match row.get_field(field) {
            Some(Value::Float(number)) => *number,
            Some(Value::Integer(number)) => *number as f64,
            other => panic!("{field} is not a number: {other:?}"),
        }
    }
}

/// Drivers around Lagos, one in Abuja, one with no place yet.
///
/// From Lagos Island, [6.4541, 3.3947]: Ikoyi is about 5 km, Yaba 8 km,
/// Ikeja 18 km, Lekki 22 km and Abuja 520 km.
fn drivers() -> Db {
    let db = Db::new();
    db.script(
        r#"
        schema drivers { id: String, state: String, at: Optional(Point) }
        drivers.insert [
          { id: "ikeja", state: "free", at: [6.6018, 3.3515] },
          { id: "yaba",  state: "busy", at: [6.5095, 3.3711] },
          { id: "ikoyi", state: "free", at: [6.4549, 3.4366] },
          { id: "lekki", state: "free", at: [6.4698, 3.5852] },
          { id: "abuja", state: "free", at: [9.0765, 7.3986] },
          { id: "new",   state: "free" }
        ]
        "#,
    );
    db
}

const ISLAND: &str = "[6.4541, 3.3947]";

#[test]
fn the_nearest_rows_come_nearest_first_with_how_far_each_is() {
    let db = drivers();
    let rows = db.rows(&format!("drivers.nearest {{ field: .at, query: {ISLAND}, k: 3 }}"));
    let found: Vec<String> = rows.iter().map(|row| row.id.clone()).collect();
    assert_eq!(found, ["ikoyi", "yaba", "ikeja"]);
    let metres: Vec<f64> = rows.iter().map(|row| db.number(row, "_score")).collect();
    assert!((metres[0] - 4_640.0).abs() < 150.0, "{metres:?}");
    assert!((metres[1] - 6_690.0).abs() < 150.0, "{metres:?}");
    assert!((metres[2] - 17_100.0).abs() < 300.0, "{metres:?}");
    // The row with no place is never found, however many are asked for.
    assert_eq!(db.rows(&format!("drivers.nearest {{ field: .at, query: {ISLAND}, k: 50 }}")).len(), 5);
}

#[test]
fn within_keeps_only_the_rows_that_near() {
    let db = drivers();
    let near = |metres: &str| db.ids(&format!("drivers.nearest {{ field: .at, query: {ISLAND}, k: 10, within: {metres} }}"));
    assert_eq!(near("5000"), ["ikoyi"]);
    assert_eq!(near("10000"), ["ikoyi", "yaba"]);
    assert_eq!(near("25000.0"), ["ikoyi", "yaba", "ikeja", "lekki"]);
    assert!(near("100").is_empty());
}

#[test]
fn a_filter_before_the_search_searches_only_what_passes() {
    let db = drivers();
    let free = db.ids(&format!(
        r#"drivers.where {{ .state == "free" }}.nearest {{ field: .at, query: {ISLAND}, k: 2 }}.select {{ id, metres: ._score }}"#
    ));
    assert_eq!(free, ["ikoyi", "ikeja"]);
}

#[test]
fn distance_of_two_points_is_metres_wherever_an_expression_goes() {
    let db = drivers();
    assert_eq!(db.ids(&format!("drivers.where {{ distance(.at, {ISLAND}) < 10000 }}")), ["ikoyi", "yaba"]);
    assert_eq!(
        db.ids(&format!(r#"drivers.where {{ .id != "new" }}.sort {{ distance(.at, {ISLAND}) desc }}.limit(2)"#)),
        ["abuja", "lekki"]
    );
    let rows = db.rows(&format!(r#"drivers.where {{ .id == "abuja" }}.select {{ id, km: distance(.at, {ISLAND}) / 1000 }}"#));
    let km = db.number(&rows[0], "km");
    assert!((km - 529.0).abs() < 8.0, "{km}");
    // A vector is still a vector: this is the length of a line, not metres.
    let rows = db.rows(r#"drivers.where { .id == "abuja" }.select { id, d: distance(vector([3.0, 0.0]), vector([0.0, 4.0])) }"#);
    assert_eq!(db.number(&rows[0], "d"), 5.0);
}

#[test]
fn within_says_whether_a_point_is_in_a_box() {
    let db = drivers();
    let lagos = db.ids(r#"drivers.where { .id != "new" && within(.at, [6.40, 3.30], [6.70, 3.50]) }"#);
    assert_eq!(lagos, ["ikeja", "ikoyi", "yaba"]);
    // A row with no place is in no box.
    assert_eq!(db.ids("drivers.where { within(.at, [-90, -180], [90, 180]) }").len(), 5);
}

#[test]
fn a_point_field_takes_only_a_latitude_and_a_longitude() {
    let db = drivers();
    for (bad, why) in [
        ("[91.0, 3.0]", "latitude"),
        ("[6.0, 181.0]", "longitude"),
        ("[6.0]", "[latitude, longitude]"),
        ("[6.0, 3.0, 1.0]", "[latitude, longitude]"),
        (r#""Lagos""#, "[latitude, longitude]"),
    ] {
        let refused = db.try_script(&format!(r#"drivers.insert {{ id: "x", state: "free", at: {bad} }}"#)).unwrap_err();
        assert!(refused.contains(why), "{bad}: {refused}");
    }
    assert_eq!(db.ids("drivers.where { .id == \"x\" }").len(), 0);
    // Whole numbers will do.
    db.script(r#"drivers.insert { id: "null-island", state: "free", at: [0, 0] }"#);
}

#[test]
fn a_search_of_points_is_asked_about_a_point() {
    let db = drivers();
    let refused = db.try_rows("drivers.nearest { field: .at, query: [1.0, 2.0, 3.0], k: 2 }").unwrap_err();
    assert!(refused.contains("[latitude, longitude]"), "{refused}");
    let refused = db.try_rows(&format!("drivers.nearest {{ field: .at, query: {ISLAND}, k: 2, within: -5 }}")).unwrap_err();
    assert!(refused.contains("metres"), "{refused}");
}

#[test]
fn points_are_there_after_a_checkpoint_and_a_reopen() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("db.owl");
    {
        let store = Arc::new(RustStore::new(&path, 16 << 20).unwrap());
        let executor = QueryExecutor::new_with_real_clock(store.clone());
        let file = parse_oql_file(
            r#"schema places { id: String, at: Point }
               places.insert [{ id: "a", at: [6.5, 3.3] }, { id: "b", at: [51.5, -0.12] }]"#,
        )
        .unwrap();
        assert!(execute_oql_file(&file, &executor).unwrap().errors.is_empty());
        store.checkpoint().unwrap();
    }
    let store = Arc::new(RustStore::new(&path, 16 << 20).unwrap());
    let executor = QueryExecutor::new_with_real_clock(store);
    let rows = executor
        .execute_query(&parse_oql("places.nearest { field: .at, query: [51.0, 0.0], k: 1 }").unwrap())
        .unwrap();
    assert_eq!(rows[0].id, "b");
    assert_eq!(rows[0].get_field("at"), Some(&Value::List(vec![Value::Float(51.5), Value::Float(-0.12)])));
}
