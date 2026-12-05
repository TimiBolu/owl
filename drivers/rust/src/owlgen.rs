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
//! Names that clash stop it too, and nothing is written: a name given
//! twice in the file, two queries that would be written under one name,
//! and a query that would take a name the file has for itself. See
//! [`clashes`].
//!
//! The queries stay in OQL, in the one file every language reads. Nothing
//! here builds a query.

use std::collections::HashMap;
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
/// Rust file. Nothing is written unless every query is accepted and no
/// two names clash.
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
    // What can be told from the names alone is told before the server is asked.
    clash_free(&found, path)?;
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
    // The objects inside what a query takes and gives have names too.
    clash_free(&found, path)?;
    let file = Path::new(path).file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    Ok(render(&file, &found))
}

/// One named query and what the server said of it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Query {
    pub name: String,
    /// The line of the file its name is on, counted from one.
    pub line: usize,
    /// The comment that stands above its text, a line at a time.
    pub doc: Vec<String>,
    pub text: String,
    pub checked: Checked,
}

/// The queries of a file in the order they are written, each with the
/// comment that stands above its text. The text of a query is what
/// [`Queries::parse`] gives for it. A name given twice is here twice, for
/// [`clashes`] to refuse. What the server says is still to be asked.
pub fn read(source: &str) -> Vec<Query> {
    let texts = Queries::parse(source);
    let mut found: Vec<Query> = Vec::new();
    let mut in_comment = false;
    for (index, line) in source.lines().enumerate() {
        if let Some(name) = line.strip_prefix("-- name:") {
            found.push(Query { name: name.trim().to_string(), line: index + 1, ..Query::default() });
            in_comment = true;
        } else if let (Some(query), Some(comment), true) = (found.last_mut(), line.strip_prefix("--"), in_comment) {
            query.doc.push(comment.trim().to_string());
        } else {
            in_comment = false;
        }
    }
    for query in &mut found {
        query.text = texts.get(&query.name).unwrap_or_default().to_string();
    }
    found
}

/// The names the written file has for itself, which no query may take:
/// what it declares and what it brings in from elsewhere.
const OWN: &[(&str, &str)] = &[
    ("verify", "its check against the schema"),
    ("QUERIES", "its list of the queries"),
    ("Client", "a type of the driver"),
    ("Error", "a type of the driver"),
    ("Querier", "a type of the driver"),
    ("QueryOptions", "a type of the driver"),
    ("DeserializeOwned", "a trait of serde"),
];

/// Every clash of names among the queries, one line each, naming the
/// queries. There are three kinds, and each stops owlgen:
///
/// - a name given twice in the file;
/// - two queries that would be written under one name: a function, the
///   function named with `_as`, the constant of a text, a `Params` or `Row`
///   struct, or the struct of an object inside one, as `x_as` beside `x`,
///   or `noteGet` beside `note_get`;
/// - a query that would take a name the file has for itself, as `verify`.
///
/// Two fields of one struct that would be written alike are a clash as
/// well. Before the server has been asked, only the names that do not
/// hang on what a query takes and gives are compared.
pub fn clashes(queries: &[Query]) -> Vec<String> {
    let mut said = Vec::new();
    // Who has each name, and as what.
    let mut taken: HashMap<String, (&str, String)> = HashMap::new();
    let mut seen: HashMap<&str, usize> = HashMap::new();
    // Two queries that clash are said once, by the first name they share.
    let mut paired: Vec<(&str, &str)> = Vec::new();
    for query in queries {
        let name = query.name.as_str();
        if let Some(first) = seen.get(name) {
            said.push(format!("{name} is given twice, at lines {first} and {}", query.line));
            continue;
        }
        seen.insert(name, query.line);
        for (written, what) in names_of(query, &mut said) {
            if let Some((_, own)) = OWN.iter().find(|(own, _)| *own == written) {
                said.push(format!("{name} would be written as {what} `{written}`, which the file has for {own}"));
                continue;
            }
            match taken.get(&written) {
                Some((other, as_what)) if *other == name => {
                    said.push(format!("{name} would be written as `{written}` twice: {as_what} and {what}"));
                }
                Some((other, _)) if paired.contains(&(*other, name)) => {}
                Some((other, as_what)) => {
                    paired.push((*other, name));
                    said.push(format!(
                        "{other} and {name} would both be written as `{written}`: {as_what} of {other} and {what} of {name}"
                    ));
                }
                None => {
                    taken.insert(written, (name, what));
                }
            }
        }
    }
    said
}

/// Stops with every clash among the queries of the file at `path`.
fn clash_free(queries: &[Query], path: &str) -> Result<(), Failure> {
    let said = clashes(queries);
    if said.is_empty() {
        return Ok(());
    }
    Err(format!("names clash in {path}, and nothing is written:\n  {}", said.join("\n  ")).into())
}

/// Every name a query is written under, with what it names. The `Params`
/// and `Row` structs are counted whether or not this query has them, so
/// that a parameter added later cannot bring a clash with it. Fields of
/// one struct that would be written alike are added to `said`.
fn names_of(query: &Query, said: &mut Vec<String>) -> Vec<(String, String)> {
    let (name, checked) = (&query.name, &query.checked);
    let function = function_name(name);
    let mut names = vec![
        (function.trim_start_matches("r#").to_string(), "the function".to_string()),
        (as_name(&function), "the function named with `_as`".to_string()),
        (constant(name), "the constant".to_string()),
    ];
    let pairs = |fields: &[crate::Typed]| -> Vec<(String, String)> {
        fields.iter().map(|field| (field.name.clone(), field.of.clone())).collect()
    };
    let (params, row) = (format!("{}Params", type_name(name)), format!("{}Row", type_name(name)));
    let mut structs = Vec::new();
    inside_of(&params, &pairs(&checked.takes), &mut structs);
    inside_of(&row, &pairs(checked.gives.as_deref().unwrap_or_default()), &mut structs);
    for (written, fields) in structs {
        let what = if written == params {
            "the struct of parameters"
        } else if written == row {
            "the struct of a row"
        } else {
            "the struct of an object"
        };
        let mut fields_seen: HashMap<String, &str> = HashMap::new();
        for (field, _) in &fields {
            let as_field = field_name(field);
            if let Some(other) = fields_seen.get(&as_field) {
                said.push(format!("{name}: the fields {other} and {field} would both be `{as_field}` in `{written}`"));
            } else {
                fields_seen.insert(as_field, field);
            }
        }
        names.push((written, what.to_string()));
    }
    names
}

/// The struct named `name` with these fields, and after it the structs of
/// the objects inside it, as [`render`] writes them.
fn inside_of(name: &str, fields: &[(String, String)], found: &mut Vec<(String, Vec<(String, String)>)>) {
    let mut inside = Vec::new();
    for (field, declared) in fields {
        rust_type(declared, &format!("{name}{}", type_name(field)), &mut inside);
    }
    found.push((name.to_string(), fields.to_vec()));
    for object in inside {
        inside_of(&object.name, &object.fields, found);
    }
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
    out.push_str("/// The queries, in the order of the file they were read from: for each its\n");
    out.push_str("/// name, its text, and its signature, which is what it took and gave when\n");
    out.push_str("/// this file was written. A program that lists its queries reads them here,\n");
    out.push_str("/// and needs no queries file when it runs.\n");
    out.push_str("pub const QUERIES: &[(&str, &str, &str)] = &[\n");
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
    owl_client::verify(db, QUERIES).await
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

    let function = function_name(name);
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

/// The name of the function that runs a query: that of the query, written
/// as Rust writes a function's. Only a word Rust keeps for itself is
/// changed, `type` into `r#type`: a name the file has for itself, such as
/// `verify`, is a clash and stops owlgen.
fn function_name(name: &str) -> String {
    field_name(name)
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
    if declared == "Point" {
        // A point is [latitude, longitude].
        return "(f64, f64)".into();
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
    let mut out = format!("{}_QUERY", words(name).join("_").to_ascii_uppercase());
    if out.starts_with(|first: char| first.is_ascii_digit() || first == '_') {
        out.insert(0, 'X');
    }
    out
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
            ("Point", "(f64, f64)"),
            ("Optional(Point)", "Option<(f64, f64)>"),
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
        assert_eq!(constant("2nd"), "X2ND_QUERY");
        // Only a word Rust keeps for itself is written another way.
        assert_eq!((function_name("type"), function_name("verify")), ("r#type".to_string(), "verify".to_string()));
        for (function, with_as) in [("notes_list", "notes_list_as"), ("r#type", "type_as"), ("self_", "self_as")] {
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
        // A name given twice is there twice, with the line of each, to be refused.
        assert_eq!(found.iter().map(|query| (query.name.as_str(), query.line)).collect::<Vec<_>>(), [("one", 3), ("two", 9), ("one", 11)]);
        assert_eq!(found[0].doc.join(" "), "What it is for, on two lines.");
        assert!(found[1].doc.is_empty());
        assert_eq!(found[1].text, "notes.count()");
        assert_eq!(clashes(&found), ["one is given twice, at lines 3 and 11"]);
    }

    /// A query the server accepted, with what it takes and gives.
    fn asked(name: &str, takes: &[(&str, &str)], gives: &[(&str, &str)]) -> Query {
        let typed = |fields: &[(&str, &str)]| fields.iter().map(|(name, of)| Typed::new(*name, *of)).collect::<Vec<_>>();
        Query {
            name: name.into(),
            text: format!("{name}.select {{ id }}"),
            checked: Checked { ok: true, takes: typed(takes), gives: Some(typed(gives)), ..Checked::default() },
            ..Query::default()
        }
    }

    #[test]
    fn objects_inside_lists_objects_and_optionals_are_structs() {
        let query = asked(
            "notebook_tree",
            &[("at", "Optional({ x: Float, y: Float })")],
            &[
                ("id", "String"),
                // A select inside a select.
                ("notes", "List({ id: String, name: String })"),
                // An object that may not be there, with an object and a list of objects inside it.
                ("owner", "Optional({ id: String, place: { city: String, tags: List(String) }, marks: List({ n: Integer, by: Optional({ id: String }) }) })"),
                ("grid", "List(List({ n: Integer }))"),
            ],
        );
        assert_eq!(clashes(std::slice::from_ref(&query)), [] as [String; 0]);
        let code = render("queries.oql", &[query]);
        const ROW: &str = "#[derive(Debug, Clone, PartialEq, serde::Deserialize)]\npub struct ";
        const PARAMS: &str = "#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]\npub struct ";
        for want in [
            format!("{PARAMS}NotebookTreeParams {{\n    pub at: Option<NotebookTreeParamsAt>,\n}}"),
            format!("/// An object inside NotebookTreeParams.\n{PARAMS}NotebookTreeParamsAt {{\n    pub x: f64,\n    pub y: f64,\n}}"),
            format!(
                "{ROW}NotebookTreeRow {{\n    pub id: String,\n    pub notes: Vec<NotebookTreeRowNotes>,\n    #[serde(default)]\n    pub owner: Option<NotebookTreeRowOwner>,\n    pub grid: Vec<Vec<NotebookTreeRowGrid>>,\n}}"
            ),
            format!("{ROW}NotebookTreeRowNotes {{\n    pub id: String,\n    pub name: String,\n}}"),
            format!(
                "/// An object inside NotebookTreeRow.\n{ROW}NotebookTreeRowOwner {{\n    pub id: String,\n    pub place: NotebookTreeRowOwnerPlace,\n    pub marks: Vec<NotebookTreeRowOwnerMarks>,\n}}"
            ),
            format!(
                "/// An object inside NotebookTreeRowOwner.\n{ROW}NotebookTreeRowOwnerPlace {{\n    pub city: String,\n    pub tags: Vec<String>,\n}}"
            ),
            format!(
                "{ROW}NotebookTreeRowOwnerMarks {{\n    pub n: i64,\n    #[serde(default)]\n    pub by: Option<NotebookTreeRowOwnerMarksBy>,\n}}"
            ),
            format!("/// An object inside NotebookTreeRowOwnerMarks.\n{ROW}NotebookTreeRowOwnerMarksBy {{\n    pub id: String,\n}}"),
            format!("{ROW}NotebookTreeRowGrid {{\n    pub n: i64,\n}}"),
        ] {
            assert!(code.contains(&want), "the code does not have:\n{want}\n\n{code}");
        }
        // Each struct is written once.
        assert_eq!(code.matches("pub struct ").count(), 9, "{code}");
    }

    #[test]
    fn names_that_clash_are_all_said() {
        let named = |name: &str| asked(name, &[], &[]);
        let none: [String; 0] = [];
        assert_eq!(clashes(&[named("notes_list"), named("note_get"), named("type"), named("self")]), none);

        // Two queries under one name: as written, and the `_as` function of one beside the other.
        assert_eq!(
            clashes(&[named("x"), named("x_as")]),
            ["x and x_as would both be written as `x_as`: the function named with `_as` of x and the function of x_as"]
        );
        let alike = clashes(&[named("note_get"), named("tags"), named("noteGet")]);
        // Said once, though every name of the two is the same.
        assert_eq!(alike, ["note_get and noteGet would both be written as `note_get`: the function of note_get and the function of noteGet"]);
        let structs = clashes(&[named("a_b"), named("ab"), named("a__b")]);
        assert_eq!(structs, ["a_b and a__b would both be written as `a_b`: the function of a_b and the function of a__b"]);

        // A name the file has for itself. It is not written another way.
        assert_eq!(
            clashes(&[named("tags"), named("verify")]),
            ["verify would be written as the function `verify`, which the file has for its check against the schema"]
        );
        assert_eq!(clashes(&[named("Verify")]).len(), 1);
        assert_eq!(clashes(&[named("verify_as"), named("queries"), named("client"), named("error")]), none);

        // The struct of an object inside one query's rows, and a struct of another query.
        let inside = clashes(&[
            asked("note", &[], &[("id", "String"), ("links_row", "List({ id: String })")]),
            asked("note_row_links", &[], &[("id", "String")]),
        ]);
        assert_eq!(
            inside,
            ["note and note_row_links would both be written as `NoteRowLinksRow`: the struct of an object of note and the struct of a row of note_row_links"]
        );
        // Before the server is asked nothing is known of the objects, and the same two pass.
        assert_eq!(clashes(&[named("note"), named("note_row_links")]), none);

        // Two fields of one struct that Rust would write alike.
        let fields = clashes(&[asked("people", &[], &[("fullName", "String"), ("full_name", "String")])]);
        assert_eq!(fields, ["people: the fields fullName and full_name would both be `full_name` in `PeopleRow`"]);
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
            line: 0,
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
            // The queries are there to be listed, in the order of the file, and are what verify asks about.
            "/// this file was written. A program that lists its queries reads them here,\n/// and needs no queries file when it runs.\npub const QUERIES: &[(&str, &str, &str)] = &[\n    (\"note_get\", NOTE_GET_QUERY, ",
            "    owl_client::verify(db, QUERIES).await",
            "    (\"tags\", TAGS_QUERY, \"takes() gives rows\"),",
            "    (\"note_pin\", NOTE_PIN_QUERY, \"takes(id:String) gives(id:String) writes\"),",
            "pub async fn verify(db: &Client) -> Result<(), Error> {",
        ] {
            assert!(code.contains(want), "the code does not have:\n{want}\n\n{code}");
        }
    }
}
