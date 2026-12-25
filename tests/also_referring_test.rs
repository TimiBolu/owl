//! Whether there are related rows that also refer to a named row, or how
//! many, answered without reading them, agrees with reading them.

use owl_db::storage::RustStore;
use owl_db::{execute_oql_file, parse_oql, parse_oql_file, QueryExecutor};
use std::sync::Arc;
use tempfile::TempDir;

#[test]
fn counting_matches_agrees_with_reading_them() {
    let directory = TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(directory.path().join("also.owl"), 64 << 20).unwrap());
    let people = (0..30).map(|n| format!("{{ id: \"p{n}\" }}")).collect::<Vec<_>>().join(",");
    let projects = (0..12).map(|n| format!("{{ id: \"j{n}\" }}")).collect::<Vec<_>>().join(",");
    let assignments = (0..80)
        .map(|n| format!("{{ id: \"a{n}\", person: \"p{}\", project: \"j{}\" }}", (n * 7) % 23, (n * 5) % 11))
        .collect::<Vec<_>>()
        .join(",");
    let file = parse_oql_file(&format!(
        "schema people {{ id: String }}\nschema projects {{ id: String }}\n\
         schema assignments {{ id: String, person: Ref(people), project: Ref(projects) }}\n\
         people.insert [{people}]\nprojects.insert [{projects}]\nassignments.insert [{assignments}]"
    ))
    .unwrap();
    let report = execute_oql_file(&file, &QueryExecutor::new_with_real_clock(store.clone())).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let rows = |query: String| {
        QueryExecutor::new_with_real_clock(store.clone())
            .execute_query(&parse_oql(&query).unwrap())
            .unwrap()
            .iter()
            .map(|row| {
                let mut fields: Vec<_> = row.fields.iter().collect();
                fields.sort_by(|left, right| left.0.cmp(right.0));
                format!("{fields:?}")
            })
            .collect::<Vec<_>>()
    };
    // The second condition of the longer form is true of every row, and
    // has each matching row read.
    for person in ["p1", "p5", "p29", "nobody"] {
        for end in ["exists()", "count()"] {
            let ask = |condition: String| {
                rows(format!(
                    "assignments.sort {{ .id.asc }}.select {{ id: .id, n: .project.assignments.where {{ {condition} }}.{end} }}"
                ))
            };
            let short = ask(format!(".person == \"{person}\""));
            assert_eq!(short, ask(format!(".person == \"{person}\" && .id != \"\"")), "{person} {end}");
            assert_eq!(short.len(), 80);
        }
    }
}
