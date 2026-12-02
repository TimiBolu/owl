//! What the `owlgen` binary does: write a Rust function for every named
//! query in a queries file.
//!
//! ```text
//! cargo run -p owl-client --bin owlgen -- --queries queries.oql --out src/notesdb.rs
//! ```
//!
//! It asks an Owl server that holds the schema what each query takes and
//! gives, and writes a function with typed parameters and typed rows, and
//! beside it one named with `_as` that decodes each row as a type the
//! caller names. A
//! query the schema does not accept stops it, naming the query, so a field
//! renamed in the schema is found when the code is made and not when a
//! request runs. The server is read from `--url` and `--token`, or
//! `OWL_URL` and `OWL_TOKEN`.
//!
//! The queries stay in OQL, in the one file every language reads. Nothing
//! here builds a query.

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::{Checked, Client, Queries};

/// Why owlgen stopped, in words for whoever ran it.
pub type Failure = Box<dyn std::error::Error + Send + Sync>;

/// What owlgen was asked to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// The file of named queries.
    pub queries: PathBuf,
    /// The Rust file to write.
    pub out: PathBuf,
    /// An Owl server that holds the schema.
    pub url: String,
    /// That server's token.
    pub token: String,
}

/// How owlgen is run.
pub const USAGE: &str = "owlgen --queries queries.oql --out src/queries_owl.rs [--url URL] [--token TOKEN]

Writes a Rust function for every named query in the queries file.
  --queries  the file of named queries (queries.oql)
  --out      the Rust file to write (queries_owl.rs)
  --url      an Owl server that holds the schema (OWL_URL)
  --token    that server's token (OWL_TOKEN)";

impl Settings {
    /// Read the arguments after the program's name. `url` and `token` are
    /// what the environment gave, used when no flag says otherwise.
    pub fn from_args(arguments: &[String], url: String, token: String) -> Result<Settings, Failure> {
        let mut settings = Settings { queries: "queries.oql".into(), out: "queries_owl.rs".into(), url, token };
        let mut rest = arguments.iter();
        while let Some(argument) = rest.next() {
            let (flag, value) = match argument.split_once('=') {
                Some((flag, value)) => (flag, Some(value.to_string())),
                None => (argument.as_str(), None),
            };
            if !matches!(flag, "--queries" | "--out" | "--url" | "--token") {
                return Err(format!("{argument} is not understood\n{USAGE}").into());
            }
            let value = match value.or_else(|| rest.next().cloned()) {
                Some(value) => value,
                None => return Err(format!("{flag} is given nothing\n{USAGE}").into()),
            };
            match flag {
                "--queries" => settings.queries = value.into(),
                "--out" => settings.out = value.into(),
                "--url" => settings.url = value,
                _ => settings.token = value,
            }
        }
        Ok(settings)
    }
}

/// Read the queries file, ask the server about each query and write the
/// Rust file. Nothing is written unless every query is accepted.
pub async fn run(settings: &Settings) -> Result<(), Failure> {
    if settings.url.is_empty() {
        return Err("no server: give --url or set OWL_URL to an Owl server that holds the schema".into());
    }
    let source = std::fs::read_to_string(&settings.queries)
        .map_err(|error| format!("read {}: {error}", settings.queries.display()))?;
    let mut builder = Client::builder(&settings.url);
    if !settings.token.is_empty() {
        builder = builder.token(&settings.token);
    }
    let code = generate(&builder.build(), &source, &settings.queries.to_string_lossy()).await?;
    let folder = settings.out.parent().filter(|folder| !folder.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::write(&settings.out, rustfmt(&code, folder))
        .map_err(|error| format!("write {}: {error}", settings.out.display()))?;
    Ok(())
}

/// The Rust code for the queries in `source`, the text of the file at
/// `path`, as the server `db` reaches describes them. It is not yet
/// formatted: see [`rustfmt`].
pub async fn generate(db: &Client, source: &str, path: &str) -> Result<String, Failure> {
    let mut found = read(source);
    if found.is_empty() {
        return Err(format!("{path} has no query: one begins at a line `-- name: <name>`").into());
    }
    let mut refused = Vec::new();
    for query in &mut found {
        let checked =
            db.checked(&query.text).await.map_err(|error| format!("ask the server about {}: {error}", query.name))?;
        if !checked.ok {
            let reason = match checked.reason() {
                "" => checked.problem.as_ref().map(|problem| problem.to_string()).unwrap_or_default(),
                reason => reason.to_string(),
            };
            refused.push(format!("  {}: {reason}", query.name));
        }
        query.checked = checked;
    }
    if !refused.is_empty() {
        return Err(format!(
            "the schema does not accept {} of the queries in {path}:\n{}",
            refused.len(),
            refused.join("\n")
        )
        .into());
    }
    let file = Path::new(path).file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    Ok(render(&file, &found))
}

/// One named query and what the server said of it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Query {
    pub name: String,
    /// The comment that stands above its text, a line at a time.
    pub doc: Vec<String>,
    pub text: String,
    pub checked: Checked,
}

/// The queries of a file in the order they are written, each with the
/// comment that stands above its text. The text of a query is what
/// [`Queries::parse`] gives for it. What the server says is still to be
/// asked.
pub fn read(source: &str) -> Vec<Query> {
    let texts = Queries::parse(source);
    let mut found: Vec<Query> = Vec::new();
    let mut in_comment = false;
    for line in source.lines() {
        if let Some(name) = line.strip_prefix("-- name:") {
            found.push(Query { name: name.trim().to_string(), ..Query::default() });
            in_comment = true;
        } else if let (Some(query), Some(comment), true) = (found.last_mut(), line.strip_prefix("--"), in_comment) {
            query.doc.push(comment.trim().to_string());
        } else {
            in_comment = false;
        }
    }
    // A name given twice is one query: its first place and its last text.
    let mut unique: Vec<Query> = Vec::new();
    for mut query in found {
        if unique.iter().all(|seen| seen.name != query.name) {
            query.text = texts.get(&query.name).unwrap_or_default().to_string();
            unique.push(query);
        }
    }
    unique
}

/// The Rust file for queries the server has described. `file` is the name
/// of the queries file, for the heading.
pub fn render(file: &str, queries: &[Query]) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "// Code generated by owlgen from {file}; DO NOT EDIT.");
    out.push_str("//\n// To write it again, run owlgen against an Owl server that holds the schema.\n\n");
    out.push_str("#![allow(dead_code)]\n\n");
    out.push_str("use owl_client::{Client, Error, Querier, QueryOptions};\nuse serde::de::DeserializeOwned;\n\n");
    for query in queries {
        render_query(&mut out, query);
    }
    out.push_str("/// What each query took and gave when this file was written: its name, its\n");
    out.push_str("/// text and its signature.\n");
    out.push_str("const MADE: &[(&str, &str, &str)] = &[\n");
    for query in queries {
        let _ = writeln!(out, "    ({:?}, {}, {:?}),", query.name, constant(&query.name), query.checked.signature());
    }
    out.push_str("];\n\n");
    out.push_str(
        "/// Asks the server about every query in this file and compares the answer
/// with what the file was written for. The error names each query the
/// server no longer accepts, or now takes or gives something else: the
/// schema has moved on, and this file is to be made again. Call it once
/// when the program starts.
pub async fn verify(db: &Client) -> Result<(), Error> {
    owl_client::verify(db, MADE).await
}
",
    );
    out
}

fn render_query(out: &mut String, query: &Query) {
    let (name, checked) = (&query.name, &query.checked);
    let constant = constant(name);
    let _ = writeln!(out, "/// The text of the query {name}.");
    let _ = writeln!(out, "const {constant}: &str = {};\n", literal(&query.text));

    let params = (!checked.takes.is_empty()).then(|| format!("{}Params", type_name(name)));
    if let Some(params) = &params {
        let fields: Vec<(&str, &str)> = checked.takes.iter().map(|field| (field.name.as_str(), field.of.as_str())).collect();
        render_struct(out, params, &format!("What the query {name} takes."), &fields, false);
    }
    let row = match &checked.gives {
        Some(gives) => {
            let row = format!("{}Row", type_name(name));
            let fields: Vec<(&str, &str)> = gives.iter().map(|field| (field.name.as_str(), field.of.as_str())).collect();
            render_struct(out, &row, &format!("A row the query {name} gives."), &fields, true);
            row
        }
        None => "serde_json::Value".to_string(),
    };

    for line in &query.doc {
        let _ = writeln!(out, "{}", format!("/// {line}").trim_end());
    }
    if !query.doc.is_empty() {
        out.push_str("///\n");
    }
    let kind = if checked.writes { "writes" } else { "reads" };
    let _ = match (checked.one, &checked.gives) {
        (true, _) => writeln!(out, "/// Runs the query {name}, which {kind} and gives one row, or `Error::NoRow`."),
        (false, None) => {
            writeln!(out, "/// Runs the query {name}, which {kind}. Its rows are given as the server wrote them.")
        }
        (false, Some(_)) => writeln!(out, "/// Runs the query {name}, which {kind}."),
    };
    out.push_str("/// `db` is a `Client`, or a `Transaction` to run it in a transaction.\n");

    let function = match field_name(name).as_str() {
        // The name of the check this file ends with.
        "verify" => "verify_".to_string(),
        function => function.to_string(),
    };
    let taken = params.as_ref().map(|params| format!(", p: &{params}")).unwrap_or_default();
    let given = if checked.one { row } else { format!("Vec<{row}>") };
    let call = if checked.one { "one" } else { "many" };
    let arguments = if params.is_some() { "p" } else { "()" };
    // A statement that writes is not marked as a read.
    let options = if checked.writes { "QueryOptions::new()" } else { "QueryOptions::new().reads(true)" };
    let function_as = as_name(&function);
    let passed = if params.is_some() { ", p" } else { "" };
    let _ = writeln!(out, "pub async fn {function}(db: &impl Querier{taken}) -> Result<{given}, Error> {{");
    let _ = writeln!(out, "    {function_as}(db{passed}).await\n}}\n");

    // The same query with the row's type left to whoever calls it.
    let _ = writeln!(out, "/// {name} with each row decoded as `T`: the row as the server wrote it, to pass on");
    out.push_str("/// unchanged, or a type of your own.");
    out.push_str(if checked.one { " With no row the error is `Error::NoRow`.\n" } else { "\n" });
    let given = if checked.one { "T" } else { "Vec<T>" };
    let _ = writeln!(
        out,
        "pub async fn {function_as}<T: DeserializeOwned + Send>(db: &impl Querier{taken}) -> Result<{given}, Error> {{"
    );
    let _ = writeln!(out, "    owl_client::{call}(db, {constant}, {arguments}, {options}).await\n}}\n");
}

/// The name of the function that leaves the row's type to its caller:
/// `notes_list_as` beside `notes_list`.
fn as_name(function: &str) -> String {
    format!("{}_as", function.trim_start_matches("r#").trim_end_matches('_'))
}

/// Writes a struct, and after it the structs of the objects inside it.
fn render_struct(out: &mut String, name: &str, doc: &str, fields: &[(&str, &str)], row: bool) {
    let mut inside = Vec::new();
    let _ = writeln!(out, "/// {doc}");
    out.push_str(if row {
        "#[derive(Debug, Clone, PartialEq, serde::Deserialize)]\n"
    } else {
        "#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]\n"
    });
    let _ = writeln!(out, "pub struct {name} {{");
    for (field, declared) in fields {
        let written = field_name(field);
        if written.trim_start_matches("r#") != *field {
            let _ = writeln!(out, "    #[serde(rename = {field:?})]");
        }
        let of = rust_type(declared, &format!("{name}{}", type_name(field)), &mut inside);
        // The server leaves an optional field with no value out of a row,
        // and a field of no known type may be one.
        if row && (of.starts_with("Option<") || of == UNKNOWN) {
            out.push_str("    #[serde(default)]\n");
        }
        let _ = writeln!(out, "    pub {written}: {of},");
    }
    out.push_str("}\n\n");
    for object in inside {
        let fields: Vec<(&str, &str)> = object.fields.iter().map(|(name, of)| (name.as_str(), of.as_str())).collect();
        render_struct(out, &object.name, &format!("An object inside {name}."), &fields, row);
    }
}

/// The type of what the server cannot tell the type of.
const UNKNOWN: &str = "serde_json::Value";

/// An object type found inside another type, to be written as a struct of
/// its own: its name, and its fields with their types as the schema
/// writes them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Object {
    pub name: String,
    pub fields: Vec<(String, String)>,
}

/// The Rust type for a type written as a schema writes it. An object is
/// a struct named `owner`, added to `inside` for the caller to write. A
/// type not known is `serde_json::Value`, so that nothing is lost in a row
/// and anything can be given as a parameter.
pub fn rust_type(declared: &str, owner: &str, inside: &mut Vec<Object>) -> String {
    let declared = declared.trim();
    let within = |prefix: &str| declared.strip_prefix(prefix)?.strip_prefix('(')?.strip_suffix(')');
    match declared {
        "String" => return "String".into(),
        "Integer" => return "i64".into(),
        "Float" => return "f64".into(),
        "Boolean" => return "bool".into(),
        // RFC 3339 text, as the driver gives and takes it.
        "DateTime" => return "String".into(),
        _ => {}
    }
    if within("Ref").is_some() {
        // A reference is the id of the row it points at.
        return "String".into();
    }
    if within("Vector").is_some() {
        return "Vec<f32>".into();
    }
    if let Some(inner) = within("Optional") {
        return match rust_type(inner, owner, inside) {
            // Null is already one of its values.
            of if of == UNKNOWN => of,
            of => format!("Option<{of}>"),
        };
    }
    if let Some(inner) = within("List") {
        return format!("Vec<{}>", rust_type(inner, owner, inside));
    }
    if let Some(body) = declared.strip_prefix('{').and_then(|rest| rest.strip_suffix('}')) {
        let mut fields = Vec::new();
        for part in split(body) {
            match part.split_once(':') {
                Some((name, of)) => fields.push((name.trim().to_string(), of.trim().to_string())),
                None => return UNKNOWN.into(),
            }
        }
        inside.push(Object { name: owner.to_string(), fields });
        return owner.to_string();
    }
    UNKNOWN.into()
}

/// Cuts a list at the commas that are not inside brackets.
fn split(list: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let (mut depth, mut start) = (0usize, 0);
    for (index, char) in list.char_indices() {
        match char {
            '(' | '{' => depth += 1,
            ')' | '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(&list[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    if !list[start..].trim().is_empty() {
        parts.push(&list[start..]);
    }
    parts
}

/// The words of a name: cut at whatever is not a letter or a digit, and
/// where a capital follows a small letter.
fn words(name: &str) -> Vec<String> {
    let mut words = vec![String::new()];
    let mut before = ' ';
    for char in name.chars() {
        if !char.is_ascii_alphanumeric() {
            words.push(String::new());
        } else {
            if char.is_ascii_uppercase() && (before.is_ascii_lowercase() || before.is_ascii_digit()) {
                words.push(String::new());
            }
            words.last_mut().expect("there is always a word").push(char);
        }
        before = char;
    }
    words.retain(|word| !word.is_empty());
    words
}

/// Turns `notes_list` into `NotesList`: the name of a type.
pub fn type_name(name: &str) -> String {
    let mut out = String::new();
    for word in words(name) {
        out.push_str(&word[..1].to_ascii_uppercase());
        out.push_str(&word[1..]);
    }
    if out.is_empty() || out.starts_with(|first: char| first.is_ascii_digit()) {
        out.insert(0, 'X');
    }
    out
}

/// Turns a name into that of a function or a field: `notes_list` as it
/// is, `notebookId` into `notebook_id`, and a word Rust keeps for itself
/// into one it allows, `type` into `r#type`.
pub fn field_name(name: &str) -> String {
    const KEPT: &[&str] = &[
        "abstract", "as", "async", "await", "become", "box", "break", "const", "continue", "do", "dyn", "else",
        "enum", "extern", "false", "final", "fn", "for", "gen", "if", "impl", "in", "let", "loop", "macro", "match",
        "mod", "move", "mut", "override", "priv", "pub", "ref", "return", "static", "struct", "trait", "true",
        "try", "type", "typeof", "unsafe", "unsized", "use", "virtual", "where", "while", "yield",
    ];
    let mut out = words(name).join("_").to_ascii_lowercase();
    if out.is_empty() || out.starts_with(|first: char| first.is_ascii_digit()) {
        out.insert(0, 'x');
    }
    if KEPT.contains(&out.as_str()) {
        out.insert_str(0, "r#");
    } else if matches!(out.as_str(), "self" | "super" | "crate" | "_") {
        // These cannot be written with r#.
        out.push('_');
    }
    out
}

/// The name of the constant that holds a query's text.
fn constant(name: &str) -> String {
    format!("{}_QUERY", words(name).join("_").to_ascii_uppercase())
}

/// Writes text as a Rust string that needs no escapes.
fn literal(text: &str) -> String {
    let mut hashes = String::new();
    while text.contains(&format!("\"{hashes}")) {
        hashes.push('#');
    }
    format!("r{hashes}\"{text}\"{hashes}")
}

/// The code as rustfmt writes it, with the settings of `folder`, the one
/// the file is for. Where rustfmt is not installed, or does not take the
/// code, the code is given back as it is.
pub fn rustfmt(code: &str, folder: &Path) -> String {
    let formatted = || -> Option<String> {
        let mut process = Command::new("rustfmt")
            .args(["--edition", "2021", "--emit", "stdout"])
            .current_dir(folder)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        // rustfmt reads all of it before it writes any.
        process.stdin.take()?.write_all(code.as_bytes()).ok()?;
        let output = process.wait_with_output().ok()?;
        (output.status.success() && !output.stdout.is_empty()).then(|| String::from_utf8(output.stdout).ok())?
    };
    formatted().unwrap_or_else(|| code.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Typed;

    #[test]
    fn types_as_rust_writes_them() {
        for (declared, want) in [
            ("String", "String"),
            ("Integer", "i64"),
            ("Float", "f64"),
            ("Boolean", "bool"),
            ("DateTime", "String"),
            ("Ref(users)", "String"),
            ("Optional(Ref(notebooks))", "Option<String>"),
            ("Optional(Integer)", "Option<i64>"),
            ("List(String)", "Vec<String>"),
            ("Optional(List(String))", "Option<Vec<String>>"),
            ("Vector(64)", "Vec<f32>"),
            ("Optional(Vector(64))", "Option<Vec<f32>>"),
            ("Any", "serde_json::Value"),
            ("Optional(Any)", "serde_json::Value"),
            ("List(Any)", "Vec<serde_json::Value>"),
            ("Object", "serde_json::Value"),
            ("{ text }", "serde_json::Value"),
        ] {
            let mut inside = Vec::new();
            assert_eq!(rust_type(declared, "Owner", &mut inside), want, "{declared}");
            assert!(inside.is_empty(), "{declared}");
        }
    }

    #[test]
    fn an_object_is_a_struct_of_its_own() {
        let mut inside = Vec::new();
        let of = rust_type("List({ text: String, at: { x: Float, tags: List(String) } })", "NoteRowChecklist", &mut inside);
        assert_eq!(of, "Vec<NoteRowChecklist>");
        assert_eq!(
            inside,
            [Object {
                name: "NoteRowChecklist".into(),
                fields: vec![("text".into(), "String".into()), ("at".into(), "{ x: Float, tags: List(String) }".into())],
            }]
        );
    }

    #[test]
    fn names_as_rust_writes_them() {
        for (name, a_type, a_field) in [
            ("notes_list", "NotesList", "notes_list"),
            ("id", "Id", "id"),
            ("notebook_id", "NotebookId", "notebook_id"),
            ("notebookId", "NotebookId", "notebook_id"),
            ("k", "K", "k"),
            ("2nd", "X2nd", "x2nd"),
            ("type", "Type", "r#type"),
            ("self", "Self", "self_"),
            ("by-day.total", "ByDayTotal", "by_day_total"),
        ] {
            assert_eq!(type_name(name), a_type, "{name}");
            assert_eq!(field_name(name), a_field, "{name}");
        }
        assert_eq!(constant("notes_list"), "NOTES_LIST_QUERY");
        for (function, with_as) in [("notes_list", "notes_list_as"), ("r#type", "type_as"), ("verify_", "verify_as")] {
            assert_eq!(as_name(function), with_as, "{function}");
        }
        assert_eq!(literal("notes.count()"), "r\"notes.count()\"");
        assert_eq!(literal("a == \"x\""), "r#\"a == \"x\"\"#");
        assert_eq!(literal("a \"# b"), "r##\"a \"# b\"##");
    }

    #[test]
    fn a_file_is_read_with_each_querys_comment() {
        let found = read(
            "-- A file.\n\n-- name: one\n-- What it is for,\n-- on two lines.\nnotes.select { id }\n-- not its doc\n\n-- name: two\r\nnotes.count()\n-- name: one\nnotes.select { title }\n",
        );
        assert_eq!(found.iter().map(|query| query.name.as_str()).collect::<Vec<_>>(), ["one", "two"]);
        assert_eq!(found[0].doc.join(" "), "What it is for, on two lines.");
        // A name given twice keeps its first place and its last text.
        assert_eq!(found[0].text, "notes.select { title }");
        assert!(found[1].doc.is_empty());
        assert_eq!(found[1].text, "notes.count()");
    }

    #[test]
    fn the_arguments_are_read_by_hand() {
        let arguments = |list: &[&str]| list.iter().map(|one| one.to_string()).collect::<Vec<_>>();
        let settings = Settings::from_args(
            &arguments(&["--queries", "q.oql", "--out=src/db.rs", "--token", "t"]),
            "http://env".into(),
            "env-token".into(),
        )
        .unwrap();
        assert_eq!(
            settings,
            Settings { queries: "q.oql".into(), out: "src/db.rs".into(), url: "http://env".into(), token: "t".into() }
        );
        let unknown = Settings::from_args(&arguments(&["--package", "x"]), String::new(), String::new()).unwrap_err();
        assert!(unknown.to_string().starts_with("--package is not understood"), "{unknown}");
        let nothing = Settings::from_args(&arguments(&["--out"]), String::new(), String::new()).unwrap_err();
        assert!(nothing.to_string().starts_with("--out is given nothing"), "{nothing}");
    }

    #[test]
    fn the_code_written_is_rust() {
        let query = |name: &str, doc: &[&str], text: &str, checked: Checked| Query {
            name: name.into(),
            doc: doc.iter().map(|line| line.to_string()).collect(),
            text: text.into(),
            checked,
        };
        let queries = [
            query(
                "note_get",
                &["One note."],
                "notes.where { .id == $id && .kind == \"x\" }.select { id, title }",
                Checked {
                    ok: true,
                    one: true,
                    takes: vec![Typed::new("id", "String"), Typed::new("type", "Optional(String)")],
                    gives: Some(vec![
                        Typed::new("id", "String"),
                        Typed::new("updated", "DateTime"),
                        Typed::new("parent", "Optional(Ref(notebooks))"),
                        Typed::new("path", "Any"),
                        Typed::new("checklist", "List({ text: String, done: Boolean })"),
                    ]),
                    ..Checked::default()
                },
            ),
            query("tags", &[], "notes.group_by { .tags }", Checked { ok: true, ..Checked::default() }),
            query(
                "note_pin",
                &[],
                "notes.where { .id == $id }.update { pinned: true }",
                Checked {
                    ok: true,
                    writes: true,
                    takes: vec![Typed::new("id", "String")],
                    gives: Some(vec![Typed::new("id", "String")]),
                    ..Checked::default()
                },
            ),
        ];
        let code = render("queries.oql", &queries);
        for want in [
            "// Code generated by owlgen from queries.oql; DO NOT EDIT.",
            "#![allow(dead_code)]",
            "const NOTE_GET_QUERY: &str = r#\"notes.where { .id == $id && .kind == \"x\" }.select { id, title }\"#;",
            "#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]\npub struct NoteGetParams {\n    pub id: String,\n    pub r#type: Option<String>,\n}",
            "#[derive(Debug, Clone, PartialEq, serde::Deserialize)]\npub struct NoteGetRow {\n    pub id: String,\n    pub updated: String,\n    #[serde(default)]\n    pub parent: Option<String>,\n    #[serde(default)]\n    pub path: serde_json::Value,\n    pub checklist: Vec<NoteGetRowChecklist>,\n}",
            "pub struct NoteGetRowChecklist {\n    pub text: String,\n    pub done: bool,\n}",
            "/// One note.\n///\n/// Runs the query note_get, which reads and gives one row, or `Error::NoRow`.",
            "use serde::de::DeserializeOwned;",
            // The typed function is the other one with the row's type named.
            "pub async fn note_get(db: &impl Querier, p: &NoteGetParams) -> Result<NoteGetRow, Error> {\n    note_get_as(db, p).await\n}",
            "/// note_get with each row decoded as `T`: the row as the server wrote it, to pass on\n/// unchanged, or a type of your own. With no row the error is `Error::NoRow`.\npub async fn note_get_as<T: DeserializeOwned + Send>(db: &impl Querier, p: &NoteGetParams) -> Result<T, Error> {",
            "    owl_client::one(db, NOTE_GET_QUERY, p, QueryOptions::new().reads(true)).await",
            // Rows the server cannot type are given as it wrote them, through the same function.
            "pub async fn tags(db: &impl Querier) -> Result<Vec<serde_json::Value>, Error> {\n    tags_as(db).await\n}",
            "/// unchanged, or a type of your own.\npub async fn tags_as<T: DeserializeOwned + Send>(db: &impl Querier) -> Result<Vec<T>, Error> {",
            "    owl_client::many(db, TAGS_QUERY, (), QueryOptions::new().reads(true)).await",
            // A statement that writes is not marked as a read.
            "pub async fn note_pin_as<T: DeserializeOwned + Send>(db: &impl Querier, p: &NotePinParams) -> Result<Vec<T>, Error> {",
            "    owl_client::many(db, NOTE_PIN_QUERY, p, QueryOptions::new()).await",
            "    (\"tags\", TAGS_QUERY, \"takes() gives rows\"),",
            "    (\"note_pin\", NOTE_PIN_QUERY, \"takes(id:String) gives(id:String) writes\"),",
            "pub async fn verify(db: &Client) -> Result<(), Error> {",
        ] {
            assert!(code.contains(want), "the code does not have:\n{want}\n\n{code}");
        }
    }
}
