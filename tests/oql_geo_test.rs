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
                Some(Value::String(id)) => id.to_string(),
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

/// Two thousand places on a grid over Lagos and around, about 550 metres
/// apart, and a few far away.
fn grid() -> Db {
    let db = Db::new();
    db.script("schema places { id: String, kind: String, at: Optional(Point) }");
    let mut rows = Vec::new();
    for north in 0..50 {
        for east in 0..40 {
            let (latitude, longitude) = (6.40 + f64::from(north) * 0.005, 3.30 + f64::from(east) * 0.005);
            rows.push(format!(r#"{{ id: "p{north}_{east}", kind: "grid", at: [{latitude:.4}, {longitude:.4}] }}"#));
        }
    }
    rows.push(r#"{ id: "nairobi", kind: "far", at: [-1.2921, 36.8219] }"#.to_string());
    rows.push(r#"{ id: "fiji", kind: "far", at: [-17.7134, 178.0650] }"#.to_string());
    rows.push(r#"{ id: "samoa", kind: "far", at: [-13.7590, -172.1046] }"#.to_string());
    rows.push(r#"{ id: "nowhere", kind: "far" }"#.to_string());
    db.script(&format!("places.insert [{}]", rows.join(",")));
    db
}

#[test]
fn a_search_of_a_place_reads_that_place_from_the_index_and_finds_what_a_scan_finds() {
    let db = grid();
    let scored = |rows: &[Document]| -> Vec<(String, i64)> {
        rows.iter().map(|row| (row.id.clone(), (db.number(row, "_score") * 1000.0).round() as i64)).collect()
    };
    for (place, k, within) in [
        ("[6.4541, 3.3947]", 7, None),
        ("[6.4541, 3.3947]", 500, Some(2_000)),
        ("[6.52, 3.41]", 1, None),
        ("[6.9, 3.9]", 25, None),
        ("[-15.0, -179.5]", 2, None),
        ("[-15.0, -179.5]", 10, Some(900_000)),
        ("[50.0, 10.0]", 3, None),
        ("[6.4541, 3.3947]", 3000, None),
    ] {
        let within = within.map_or(String::new(), |metres| format!(", within: {metres}"));
        owl_db::executor::point_index_entries_read();
        let found = db.rows(&format!("places.nearest {{ field: .at, query: {place}, k: {k}{within} }}"));
        let read = owl_db::executor::point_index_entries_read();
        assert!(read.is_some(), "the search of {place} did not use the index");
        // Asked of rows already taken, the search reads and measures
        // every one of them.
        let scanned =
            db.rows(&format!("places.offset(0).nearest {{ field: .at, query: {place}, k: {k}{within} }}"));
        assert!(owl_db::executor::point_index_entries_read().is_none());
        assert_eq!(scored(&found), scored(&scanned), "{place} k {k}{within}");
    }

    // Seven of two thousand, near the middle of the grid: a few hundred
    // entries at the most are read, not all of them.
    owl_db::executor::point_index_entries_read();
    db.rows("places.nearest { field: .at, query: [6.4541, 3.3947], k: 7 }");
    let read = owl_db::executor::point_index_entries_read().unwrap();
    assert!(read < 400, "{read} entries read");
    // Across the line where longitude turns over, Fiji and Samoa are
    // both near.
    assert_eq!(db.ids("places.nearest { field: .at, query: [-15.0, -179.5], k: 2 }"), ["fiji", "samoa"]);
}

#[test]
fn a_search_after_a_filter_reads_the_index_and_asks_the_filter_of_the_rows_it_finds() {
    let db = grid();
    let scored = |rows: &[Document]| -> Vec<(String, i64)> {
        rows.iter().map(|row| (row.id.clone(), (db.number(row, "_score") * 1000.0).round() as i64)).collect()
    };
    for (filter, place, k, within) in [
        (r#".kind == "grid""#, "[6.4541, 3.3947]", 7, None),
        (r#".kind == "grid""#, "[6.4541, 3.3947]", 500, Some(2_000)),
        (r#".kind == "grid""#, "[-15.0, -179.5]", 3, None),
        // Few rows pass, and they are far: the search goes on outward
        // until it has them.
        (r#".kind == "far""#, "[6.4541, 3.3947]", 2, None),
        (r#".kind == "far""#, "[6.4541, 3.3947]", 10, None),
        (r#".kind == "far""#, "[6.4541, 3.3947]", 2, Some(50_000)),
        (r#".id >= "p3" && .kind != "far""#, "[6.52, 3.41]", 40, None),
        (r#".kind == "none""#, "[6.52, 3.41]", 4, None),
    ] {
        let within = within.map_or(String::new(), |metres| format!(", within: {metres}"));
        let search = format!("nearest {{ field: .at, query: {place}, k: {k}{within} }}");
        owl_db::executor::point_index_entries_read();
        let found = db.rows(&format!("places.where {{ {filter} }}.{search}"));
        assert!(
            owl_db::executor::point_index_entries_read().is_some(),
            "the search of {place} after {filter} did not use the index"
        );
        let scanned = db.rows(&format!("places.offset(0).where {{ {filter} }}.{search}"));
        assert!(owl_db::executor::point_index_entries_read().is_none());
        assert_eq!(scored(&found), scored(&scanned), "{filter} {place} k {k}{within}");
    }

    // Seven of the grid near its middle: the filter is asked of a few
    // rows, and the index is not read to its end.
    owl_db::executor::point_index_entries_read();
    db.rows(r#"places.where { .kind == "grid" }.nearest { field: .at, query: [6.4541, 3.3947], k: 7 }"#);
    let read = owl_db::executor::point_index_entries_read().unwrap();
    assert!(read < 400, "{read} entries read");
}

#[test]
fn the_index_of_points_follows_every_write() {
    let db = grid();
    let nearest = || db.ids("places.nearest { field: .at, query: [6.4541, 3.3947], k: 1 }");
    let first = nearest();
    db.script(r#"places.where { .id == "nowhere" }.update { at: [6.4541, 3.3947] }"#);
    assert_eq!(nearest(), ["nowhere"]);
    db.script(r#"places.where { .id == "nowhere" }.update { at: [40.0, 40.0] }"#);
    assert_eq!(nearest(), first);
    db.script(&format!(r#"places.where {{ .id == "{}" }}.delete()"#, first[0]));
    assert_ne!(nearest(), first);
    db.script(r#"places.where { .id == "nowhere" }.update { at: null }"#);
    assert_eq!(db.rows("places.nearest { field: .at, query: [40.0, 40.0], k: 1, within: 1000 }").len(), 0);
    // Every search above was the index's.
    owl_db::executor::point_index_entries_read();
    nearest();
    assert!(owl_db::executor::point_index_entries_read().is_some());
}
