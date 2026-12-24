//! Random queries and writes on the same rows under different indexes. An
//! index may change how a query is answered and never what it answers, so
//! each database must agree, row for row, with one that has no index and is
//! read with the column shortcuts off.
//!
//! A run is made from a seed, so a failure can be had again. More of them,
//! from anywhere:
//!
//! ```bash
//! OWL_CHECK_SEED=1000 OWL_CHECK_SEEDS=500 cargo test --release --test index_variation_test
//! ```

use owl_db::executor::set_column_aggregation;
use owl_db::storage::RustStore;
use owl_db::{execute_oql_file_quietly, parse_oql, parse_oql_file, QueryExecutor};
use rand::rngs::StdRng;
use rand::seq::SliceRandom;
use rand::{Rng, SeedableRng};
use std::sync::Arc;
use tempfile::TempDir;

/// The indexes a database of `people` may be given.
const INDEXES: &[&str] = &[
    "index(.level)",
    "index(.score)",
    "index(.kind)",
    "index(.active)",
    "index(.team)",
    "index(.seen)",
    "index(.meta.country)",
    "index(.meta.n)",
    "index(.meta.n, .level)",
    "index(.meta.country, .meta.n)",
    "index(.kind, .meta.n)",
    "index(.level, .team)",
    "index(.kind, .level)",
    "index(.team, .kind)",
    "index(.team, .score)",
];

const TEAMS: &[&str] = &["north", "south", "east", "west"];
const KINDS: &[&str] = &["x", "y", "z"];
const COUNTRIES: &[&str] = &["GH", "KE", "NG"];

fn pick<'a>(rng: &mut StdRng, from: &[&'a str]) -> &'a str {
    from.choose(rng).unwrap()
}

/// The fields of a row but its id. Every one is sometimes absent or tied
/// with others, which is where an index and a scan are likeliest to differ.
fn fields(rng: &mut StdRng) -> String {
    let level = if rng.gen_bool(0.1) { "null".to_string() } else { rng.gen_range(0..6).to_string() };
    let score = f64::from(rng.gen_range(0..16)) / 4.0;
    let mut meta = Vec::new();
    match rng.gen_range(0..10) {
        0 => {}
        1 => meta.push("country: null".to_string()),
        _ => meta.push(format!("country: \"{}\"", pick(rng, COUNTRIES))),
    }
    // What an object holds has no declared type.
    match rng.gen_range(0..16) {
        0 => {}
        1 => meta.push("n: null".to_string()),
        2 => meta.push(format!("n: \"{}\"", rng.gen_range(0..5))),
        3 => meta.push(format!("n: {}.5", rng.gen_range(0..5))),
        4 => meta.push(format!("n: {}.0", rng.gen_range(0..5))),
        5 => meta.push(format!("n: {}", rng.gen_bool(0.5))),
        6 => meta.push(format!("n: \"2026-03-{:02}\"", rng.gen_range(1..9))),
        _ => meta.push(format!("n: {}", rng.gen_range(0..5))),
    }
    let seen = if rng.gen_bool(0.15) {
        "null".to_string()
    } else {
        format!("\"2026-03-{:02}T00:00:00Z\"", rng.gen_range(1..9))
    };
    format!(
        "level: {level}, score: {score:.2}, kind: \"{}\", active: {}, team: \"{}\", meta: {{ {} }}, seen: {seen}, tags: [\"t{}\"], mentors: [{}], stints: [{}]",
        pick(rng, KINDS),
        rng.gen_bool(0.5),
        pick(rng, TEAMS),
        meta.join(", "),
        rng.gen_range(0..3),
        mentors(rng),
        stints(rng),
    )
}

/// References in a list, and in the objects of a list: what a delete has to
/// find through a row's values rather than its columns.
fn mentors(rng: &mut StdRng) -> String {
    let count = rng.gen_range(0..3);
    let ids: Vec<_> = (0..count).map(|_| format!("\"{}\"", pick(rng, TEAMS))).collect();
    ids.join(", ")
}

fn stints(rng: &mut StdRng) -> String {
    let count = rng.gen_range(0..3);
    let stints: Vec<_> = (0..count)
        .map(|n| format!("{{ team: \"{}\", n: {n} }}", pick(rng, TEAMS)))
        .collect();
    stints.join(", ")
}

/// One comparison of a field, its own or reached from the row, with a value.
fn comparison(rng: &mut StdRng) -> String {
    let (field, value) = match rng.gen_range(0..12) {
        0 => (".level", rng.gen_range(-1..7).to_string()),
        1 => (".score", format!("{:.2}", f64::from(rng.gen_range(0..16)) / 4.0)),
        2 => (".kind", format!("\"{}\"", pick(rng, KINDS))),
        3 => (".active", rng.gen_bool(0.5).to_string()),
        4 => (".team", format!("\"{}\"", pick(rng, TEAMS))),
        5 => (".team.region", format!("\"{}\"", pick(rng, &["a", "b"]))),
        6 => (".team.rank", rng.gen_range(0..4).to_string()),
        7 => (".meta.country", format!("\"{}\"", pick(rng, COUNTRIES))),
        8 => (".meta.n", rng.gen_range(0..5).to_string()),
        9 => (".seen", format!("\"2026-03-{:02}T00:00:00Z\"", rng.gen_range(1..9))),
        10 => (".id", format!("\"p{:03}\"", rng.gen_range(0..90))),
        // A literal of another type than the field's.
        _ => match rng.gen_range(0..5) {
            3 => (".meta.n", format!("{}.5", rng.gen_range(0..5))),
            4 => (".meta.n", format!("\"2026-03-{:02}\"", rng.gen_range(1..9))),
            0 => (".level", "2.5".to_string()),
            1 => (".score", "2".to_string()),
            _ => (".meta.n", "\"2\"".to_string()),
        },
    };
    let value = if rng.gen_bool(0.05) { "null".to_string() } else { value };
    // Mostly equality, which is what an index is most often asked.
    let operator = pick(rng, &["==", "==", "==", "==", "!=", "<", "<=", ">", ">="]);
    format!("{field} {operator} {value}")
}

fn condition(rng: &mut StdRng, depth: u32) -> String {
    match rng.gen_range(0..if depth == 0 { 1 } else { 10 }) {
        0..=4 => comparison(rng),
        5..=7 => format!("{} && {}", condition(rng, depth - 1), condition(rng, depth - 1)),
        8 => format!("({} || {})", condition(rng, depth - 1), condition(rng, depth - 1)),
        _ => format!("!({})", condition(rng, depth - 1)),
    }
}

fn filters(rng: &mut StdRng) -> String {
    match rng.gen_range(0..8) {
        0 => String::new(),
        1 => format!(".where {{ {} }}.where {{ {} }}", condition(rng, 1), condition(rng, 1)),
        _ => format!(".where {{ {} }}", condition(rng, 2)),
    }
}

fn sort(rng: &mut StdRng) -> String {
    let mut keys = vec![".level", ".score", ".kind", ".team", ".active", ".seen", ".meta.n", ".meta.country", ".id"];
    keys.shuffle(rng);
    keys.truncate(rng.gen_range(1..4));
    let keys: Vec<_> = keys.iter().map(|key| format!("{key}{}", pick(rng, &[".asc", ".desc"]))).collect();
    format!(".sort {{ {} }}", keys.join(", "))
}

fn query(rng: &mut StdRng) -> String {
    let filtered = format!("people{}", filters(rng));
    let few = rng.gen_range(0..12);
    let skipped = rng.gen_range(0..12);
    match rng.gen_range(0..16) {
        0 => filtered,
        1 => format!("{filtered}{}", sort(rng)),
        2 | 3 => format!("{filtered}{}.limit({few})", sort(rng)),
        4 => format!("{filtered}{}.offset({skipped}).limit({few})", sort(rng)),
        5 => format!("{filtered}.limit({few})"),
        6 => format!("{filtered}.offset({skipped}).limit({few})"),
        7 => format!("{filtered}.first()"),
        8 => format!("{filtered}.count()"),
        9 => format!("{filtered}.{}", pick(rng, &["sum(.level)", "avg(.score)", "min(.level)", "max(.score)", "exists()"])),
        10 => format!("{filtered}{}.limit({few}).select {{ id, level, region: .team.region }}", sort(rng)),
        11 => format!("{filtered}.select {{ id, kind, country: .meta.country }}"),
        12 => format!(
            "{filtered}.group_by {{ {} }}.select {{ n: count(), s: sum(.level), m: max(.score) }}",
            pick(rng, &[".kind", ".team", ".level", ".meta.country"])
        ),
        13 => format!("{filtered}.{}.distinct().count()", pick(rng, &["kind", "team", "level"])),
        14 => format!("teams.select {{ id, n: .members{}.count() }}", filters(rng)),
        _ => format!("teams.where {{ .members{}.exists() }}", filters(rng)),
    }
}

fn write(rng: &mut StdRng, next_id: &mut u32) -> String {
    // By id, or by whatever a filter finds, which may be through an index.
    let target = if rng.gen_bool(0.5) {
        format!(".where {{ .id == \"p{:03}\" }}", rng.gen_range(0..*next_id))
    } else {
        format!(".where {{ {} && {} }}", comparison(rng), comparison(rng))
    };
    match rng.gen_range(0..8) {
        6 => format!("people{target}.update {{ mentors: [{}] }}", mentors(rng)),
        7 => format!("people{target}.update {{ stints: [{}] }}", stints(rng)),
        0 => {
            *next_id += 1;
            format!("people.insert [ {{ id: \"p{:03}\", {} }} ]", *next_id - 1, fields(rng))
        }
        1 => format!("people{target}.delete()"),
        2 => format!("people{target}.update {{ {} }}", fields(rng)),
        3 => format!("people{target}.update {{ level: {} }}", rng.gen_range(0..6)),
        4 => format!("people{target}.update {{ team: \"{}\", kind: \"{}\" }}", pick(rng, TEAMS), pick(rng, KINDS)),
        _ => format!("people{target}.update {{ meta: {{ country: \"{}\" }} }}", pick(rng, COUNTRIES)),
    }
}

struct Database {
    indexes: String,
    store: Arc<RustStore>,
    directory: TempDir,
}

/// Runs a script, and says whether all of it was accepted.
fn script(store: &Arc<RustStore>, source: &str) -> Result<(), String> {
    let file = parse_oql_file(source).unwrap_or_else(|error| panic!("{error}\n{source}"));
    let report = execute_oql_file_quietly(&file, &QueryExecutor::new_with_real_clock(store.clone()))
        .map_err(|error| error.to_string())?;
    if report.errors.is_empty() {
        Ok(())
    } else {
        Err(format!("{:?}", report.errors))
    }
}

impl Database {
    fn new(indexes: &[&str], rows: &str) -> Self {
        let directory = TempDir::new().unwrap();
        let store = Arc::new(RustStore::new(directory.path().join("check.owl"), 64 << 20).unwrap());
        let indexes = indexes.iter().map(|index| format!(", {index}")).collect::<String>();
        let teams = TEAMS
            .iter()
            .enumerate()
            .map(|(n, id)| format!("{{ id: \"{id}\", region: \"{}\", rank: {n} }}", ["a", "b"][n % 2]))
            .collect::<Vec<_>>()
            .join(", ");
        script(
            &store,
            &format!(
                "schema teams {{ id: String, region: String, rank: Integer }}\n\
                 schema people {{ id: String, level: Optional(Integer), score: Float, kind: String, active: Boolean, \
                 team: Ref(teams) as members, meta: Object, seen: Optional(DateTime), tags: List(String), \
                 mentors: List(Ref(teams)), stints: List({{ team: Ref(teams), n: Integer }}){indexes} }}\n\
                 teams.insert [ {teams} ]\n\
                 people.insert [ {rows} ]"
            ),
        )
        .unwrap_or_else(|error| panic!("loading with [{indexes}]: {error}"));
        Self { indexes, store, directory }
    }

    /// Close the store and open what it left on disk.
    fn reopen(self) -> Self {
        let Self { indexes, store, directory } = self;
        assert_eq!(Arc::strong_count(&store), 1, "the store is still held");
        drop(store);
        let store = Arc::new(RustStore::new(directory.path().join("check.owl"), 64 << 20).unwrap());
        Self { indexes, store, directory }
    }

    fn plan(&self, query: &str) -> String {
        match self.answer(&format!("{query}.explain()")) {
            Ok(rows) => rows.join(" ").chars().take(700).collect(),
            Err(error) => error,
        }
    }

    /// The rows in order, each as its fields sorted by name, or the error.
    fn answer(&self, query: &str) -> Result<Vec<String>, String> {
        let parsed = parse_oql(query).unwrap_or_else(|error| panic!("{error}\n{query}"));
        let rows = QueryExecutor::new_with_real_clock(self.store.clone())
            .execute_query(&parsed)
            .map_err(|error| error.to_string())?;
        Ok(rows
            .iter()
            .map(|row| {
                let mut fields: Vec<_> = row.fields.iter().collect();
                fields.sort_by(|left, right| left.0.cmp(right.0));
                format!("{} {fields:?}", row.id)
            })
            .collect())
    }
}

#[derive(Default)]
struct Tally {
    compared: u64,
    refused: u64,
    failures: Vec<String>,
}

/// Holds every database to what `plain` answers without the shortcuts. Two
/// refusals agree whatever they say; a refusal and an answer do not.
fn compare(plain: &Database, others: &[Database], query: &str, when: &str, tally: &mut Tally) {
    set_column_aggregation(false);
    let wanted = plain.answer(query);
    set_column_aggregation(true);
    tally.refused += u64::from(wanted.is_err());
    for database in std::iter::once(plain).chain(others) {
        let found = database.answer(query);
        tally.compared += 1;
        if found != wanted && !(found.is_err() && wanted.is_err()) {
            tally.failures.push(format!(
                "{when}, indexes [{}]\n  {query}\n  wanted {}\n  found  {}\n  plan   {}",
                database.indexes.trim_start_matches(", "),
                shown(&wanted, &found),
                shown(&found, &wanted),
                database.plan(query),
            ));
        }
    }
}

/// How many rows, their ids, and the first that is not the other answer's.
fn shown(answer: &Result<Vec<String>, String>, other: &Result<Vec<String>, String>) -> String {
    let rows = match answer {
        Ok(rows) => rows,
        Err(error) => return format!("an error: {error}"),
    };
    let ids: Vec<_> = rows.iter().take(12).filter_map(|row| row.split(' ').next()).collect();
    let differs = other.as_ref().ok().and_then(|other| {
        rows.iter().enumerate().find(|(n, row)| other.get(*n) != Some(row)).map(|(_, row)| row.as_str())
    });
    let differs = differs.map(|row| format!("\n    first differing: {}", row.chars().take(300).collect::<String>()));
    format!("{} row(s) [{}]{}", rows.len(), ids.join(" "), differs.unwrap_or_default())
}

fn run(seed: u64, indexes: &[&str], tally: &mut Tally) {
    let mut rng = StdRng::seed_from_u64(seed);
    let mut next_id = 80;
    let rows = (0..next_id)
        .map(|n| format!("{{ id: \"p{n:03}\", {} }}", fields(&mut rng)))
        .collect::<Vec<_>>()
        .join(",\n");

    let mut plain = Database::new(&[], &rows);
    // Every index at once gives the planner the most to choose between; the
    // random handfuls leave it without its first choice.
    let mut others = vec![Database::new(indexes, &rows)];
    for _ in 0..3 {
        let count = rng.gen_range(1..5);
        let some: Vec<_> = indexes.choose_multiple(&mut rng, count).copied().collect();
        others.push(Database::new(&some, &rows));
    }

    for phase in [
        "as loaded",
        "after writes",
        "after a checkpoint",
        "after writes over a checkpoint",
        "after compaction",
        "after reopening",
    ] {
        match phase {
            "after writes" | "after writes over a checkpoint" => {
                for _ in 0..25 {
                    let statement = write(&mut rng, &mut next_id);
                    let wanted = script(&plain.store, &statement).is_ok();
                    for database in &others {
                        if script(&database.store, &statement).is_ok() != wanted {
                            tally.failures.push(format!(
                                "seed {seed}, indexes [{}]: accepted by one and not the other\n  {statement}",
                                database.indexes
                            ));
                        }
                    }
                }
            }
            "after a checkpoint" => {
                for database in std::iter::once(&plain).chain(&others) {
                    database.store.checkpoint().unwrap();
                }
            }
            "after compaction" => {
                for database in std::iter::once(&plain).chain(&others) {
                    database.store.compact().unwrap();
                }
            }
            "after reopening" => {
                plain = plain.reopen();
                others = others.into_iter().map(Database::reopen).collect();
            }
            _ => {}
        }
        let when = format!("seed {seed}, {phase}");
        for database in std::iter::once(&plain).chain(&others) {
            match database.store.audit_reverse_references() {
                // Every row refers to its team, so none just after loading
                // would be a fault of the test. Later the writes may have
                // deleted every row.
                Ok(entries) => assert!(entries > 0 || phase != "as loaded", "{when}: no references to check"),
                Err(error) => tally.failures.push(format!(
                    "{when}, indexes [{}]: {error}",
                    database.indexes.trim_start_matches(", ")
                )),
            }
        }
        compare(&plain, &others, "people", &when, tally);
        for _ in 0..80 {
            compare(&plain, &others, &query(&mut rng), &when, tally);
        }
        if !tally.failures.is_empty() {
            return;
        }
    }
}

/// Runs the seeds asked for, `seeds` of them when none are, and fails on
/// any disagreement.
fn check(indexes: &[&str], seeds: u64) {
    let setting = |name: &str, otherwise: u64| {
        std::env::var(name).ok().and_then(|value| value.parse().ok()).unwrap_or(otherwise)
    };
    let first = setting("OWL_CHECK_SEED", 1);
    let seeds = setting("OWL_CHECK_SEEDS", seeds);
    let mut tally = Tally::default();
    let mut failing = Vec::new();
    for seed in first..first + seeds {
        let before = tally.failures.len();
        run(seed, indexes, &mut tally);
        if tally.failures.len() > before {
            failing.push(seed);
        }
    }
    println!(
        "{} answers compared over {seeds} seed(s) from {first}; {} queries refused without an index",
        tally.compared, tally.refused
    );
    let shortest = {
        let mut failures = tally.failures.clone();
        failures.sort_by_key(String::len);
        failures.into_iter().take(12).collect::<Vec<_>>().join("\n\n")
    };
    assert!(
        tally.failures.is_empty(),
        "{} disagreements in {} seed(s), the first of them {:?}\n\n{shortest}",
        tally.failures.len(),
        failing.len(),
        &failing[..failing.len().min(10)]
    );
}

#[test]
fn an_index_never_changes_an_answer() {
    check(INDEXES, 20);
}
