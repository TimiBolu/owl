//! Rows written out as the JSON of a reply, straight from the values, with
//! no JSON tree built first. The text is what [`crate::rows_to_json`] and
//! `serde_json` would give.

use crate::Failure;
use owl_db::storage::RustStore;
use owl_db::{Document, QueryExecutor, Value};
use serde::ser::{Serialize, SerializeMap, SerializeSeq, Serializer};
use std::borrow::Cow;

/// Append `rows` to `out` as a JSON array of objects.
pub(crate) fn write_rows(
    executor: &QueryExecutor<RustStore>,
    rows: &[Document],
    out: &mut Vec<u8>,
) -> Result<(), Failure> {
    out.push(b'[');
    for (at, row) in rows.iter().enumerate() {
        if at > 0 {
            out.push(b',');
        }
        out.push(b'{');
        let mut first = true;
        for (name, value) in &row.fields {
            // Names starting with `_` are the executor's own.
            if name.starts_with('_') {
                continue;
            }
            // Only a value that holds a reference is copied, to name what
            // it points at.
            let value = match holds_reference(value) {
                true => Cow::Owned(executor.with_reference_ids(value)?),
                false => Cow::Borrowed(value),
            };
            if !std::mem::take(&mut first) {
                out.push(b',');
            }
            // Writing strings, numbers and lists of them into memory does
            // not fail.
            let _ = serde_json::to_writer(&mut *out, name);
            out.push(b':');
            let _ = serde_json::to_writer(&mut *out, &AsJson(&value));
        }
        out.push(b'}');
    }
    out.push(b']');
    Ok(())
}

fn holds_reference(value: &Value) -> bool {
    match value {
        Value::Reference(_) | Value::GlobalReference(_) => true,
        Value::List(items) => items.iter().any(holds_reference),
        Value::Object(fields) => fields.iter().any(|(_, value)| holds_reference(value)),
        _ => false,
    }
}

struct AsJson<'a>(&'a Value);

impl Serialize for AsJson<'_> {
    fn serialize<S: Serializer>(&self, out: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            Value::Null | Value::Reference(_) | Value::GlobalReference(_) => out.serialize_unit(),
            Value::Boolean(value) => out.serialize_bool(*value),
            Value::Integer(value) => out.serialize_i64(*value),
            // JSON has no NaN or infinity; serde_json writes them as null.
            Value::Float(value) => out.serialize_f64(*value),
            Value::String(value) => out.serialize_str(value),
            Value::DateTime(instant) => out.serialize_str(&instant.to_rfc3339()),
            Value::List(items) => {
                let mut list = out.serialize_seq(Some(items.len()))?;
                for item in items {
                    list.serialize_element(&AsJson(item))?;
                }
                list.end()
            }
            Value::Object(fields) => {
                let mut object = out.serialize_map(None)?;
                for (name, value) in fields.iter() {
                    object.serialize_entry(name, &AsJson(value))?;
                }
                object.end()
            }
            Value::Vector(numbers) => {
                let mut list = out.serialize_seq(Some(numbers.len()))?;
                for number in numbers {
                    list.serialize_element(&owl_db::vector::widened(*number))?;
                }
                list.end()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn writes_what_the_json_tree_writes() {
        let home = tempfile::TempDir::new().unwrap();
        let store = Arc::new(RustStore::new(home.path().join("reply.owl"), 64 << 20).unwrap());
        let executor = QueryExecutor::new_with_real_clock(store.clone());
        let script = |source: &str| {
            let file = owl_db::parse_oql_file(source).unwrap();
            let report = owl_db::execute_oql_file(&file, &executor).unwrap();
            assert!(report.errors.is_empty(), "{:?}", report.errors);
        };
        script(
            "schema people { id: String, name: String }\n\
             schema things { id: String, owner: Ref(people), also: List(Ref(people)), at: DateTime, \
             v: Vector(3), extra: { who: Ref(people), n: Integer, _kept: Boolean } }",
        );
        script(r#"people.insert [{ id: "p1", name: "a \"b\"\né" }, { id: "p2", name: "" }]"#);
        script(
            r#"things.insert [{ id: "t1", owner: "p1", also: ["p2", "p1"], at: "2024-03-01T10:00:00Z",
                v: [0.1, 2, -3.5], extra: { who: "p2", n: -7, _kept: true } }]"#,
        );
        script(r#"things.insert [{ id: "t2", owner: "p2", also: [], at: "2024-03-01T10:00:00.5Z", v: [0,0,0], extra: { who: "p1", n: 9000000000, _kept: false } }]"#);
        for query in [
            "things.sort { .id.asc }",
            "things.sort { .id.asc }.select { id, owner, big: 1e308 * 10, part: .extra.n / 3, name: .owner.name, all: .also }",
            "people",
            "people.where { .id == \"none\" }",
        ] {
            let rows = executor.execute_query(&owl_db::parse_oql(query).unwrap()).unwrap();
            let tree = serde_json::to_string(&crate::rows_to_json(&executor, &rows).ok().unwrap()).unwrap();
            let mut written = Vec::new();
            write_rows(&executor, &rows, &mut written).ok().unwrap();
            assert_eq!(String::from_utf8(written).unwrap(), tree, "{query}");
        }
    }

    /// References are written as ids when several rows point at one
    /// document, and as null when the open transaction deleted it.
    #[test]
    fn a_reference_is_written_as_the_transaction_sees_it() {
        let home = tempfile::TempDir::new().unwrap();
        let store = Arc::new(RustStore::new(home.path().join("reply.owl"), 64 << 20).unwrap());
        let executor = QueryExecutor::new_with_real_clock(store.clone());
        let run = |query: &str| executor.execute_query(&owl_db::parse_oql(query).unwrap()).unwrap();
        let file = owl_db::parse_oql_file(
            "schema people { id: String }\n\
             schema things { id: String, owner: Ref(people), also: List(Ref(people)) }",
        )
        .unwrap();
        assert!(owl_db::execute_oql_file(&file, &executor).unwrap().errors.is_empty());
        for person in 0..20 {
            run(&format!("people.insert {{ id: \"p{person}\" }}"));
        }
        for thing in 0..10 {
            run(&format!(
                "things.insert {{ id: \"t{thing}\", owner: \"p{}\", also: [\"p{}\", \"p7\"] }}",
                thing * 2,
                thing * 2 + 1
            ));
        }
        let rows = run("things.sort { .id.asc }");
        let reply = || {
            let mut written = Vec::new();
            write_rows(&executor, &rows, &mut written).ok().unwrap();
            String::from_utf8(written).unwrap()
        };
        assert!(reply().contains(r#""also":["p9","p7"]"#));

        let transaction = store.begin_transaction().unwrap();
        {
            let _bound = store.bind_transaction(transaction).unwrap();
            owl_db::DocumentStore::delete_document(&*store, "people", &"p7".to_string()).unwrap();
            assert!(reply().contains(r#""also":["p9",null]"#));
        }
        assert!(reply().contains(r#""also":["p9","p7"]"#));
        store.rollback_transaction(transaction).unwrap();
    }
}
