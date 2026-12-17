//! What the server knows about a workspace and its files.
//!
//! The schema is read from the `.oql` files themselves: every `schema` and
//! `fn` statement in the workspace is loaded into a scratch database that
//! holds no rows, and queries are checked against that. No server needs to
//! be running.

use owl_db::assist::{self, Catalogue, Checked};
use owl_db::parser::{
    parse_error_position, parse_oql_file, resolve_query_with_bindings, resolve_query_with_value_bindings,
    split_statements_with_lines, Expression, OQLFile, OQLFileStatement, OQLQuery,
};
use owl_db::storage::RustStore;
use owl_db::{parser::execute_oql_file_quietly as execute_oql_file, QueryExecutor};
use std::collections::{hash_map::DefaultHasher, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Text with the means to turn a byte offset into a line and column and back.
pub struct Lines<'a> {
    pub text: &'a str,
    starts: Vec<usize>,
}

impl<'a> Lines<'a> {
    pub fn new(text: &'a str) -> Self {
        let mut starts = vec![0];
        starts.extend(text.match_indices('\n').map(|(at, _)| at + 1));
        Lines { text, starts }
    }

    /// Line and column, the column counted in UTF-16 units as the protocol does.
    pub fn position(&self, offset: usize) -> (u32, u32) {
        let offset = offset.min(self.text.len());
        let line = self.starts.partition_point(|start| *start <= offset) - 1;
        let column: usize = self.text[self.starts[line]..offset].chars().map(char::len_utf16).sum();
        (line as u32, column as u32)
    }

    pub fn offset(&self, line: u32, column: u32) -> usize {
        let Some(start) = self.starts.get(line as usize) else { return self.text.len() };
        let end = self.starts.get(line as usize + 1).copied().unwrap_or(self.text.len());
        let mut units = 0;
        for (at, character) in self.text[*start..end].char_indices() {
            if units >= column || character == '\n' {
                return start + at;
            }
            units += character.len_utf16() as u32;
        }
        end
    }
}

/// What one statement of a file turned out to be.
#[derive(Clone, Debug, PartialEq)]
pub enum Role {
    Schema(String),
    Function(String),
    Binding(String),
    Query,
    Other,
}

pub struct Statement {
    /// Byte range in the file.
    pub start: usize,
    pub end: usize,
    pub role: Role,
    /// For a query that passed: what it takes and gives.
    pub checked: Option<Checked>,
    /// The `-- name:` comment above it, if there is one.
    pub name: Option<String>,
}

pub struct Problem {
    pub start: usize,
    pub end: usize,
    pub message: String,
    pub code: String,
}

pub struct Analysis {
    pub statements: Vec<Statement>,
    pub problems: Vec<Problem>,
}

/// A scratch database holding the workspace's schemas and functions.
pub struct Scratch {
    pub executor: QueryExecutor<RustStore>,
    pub catalogue: Catalogue,
    pub collections: HashSet<String>,
    directory: PathBuf,
    pub fingerprint: u64,
    /// Statements that could not be loaded, by file: text and message.
    pub unloaded: Vec<(String, String)>,
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

/// A folder no other scratch database in this process uses.
fn directory_for(_: u64) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let number = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    std::env::temp_dir().join(format!("oql-lsp-{}-{number}", std::process::id()))
}

fn is_definition(chunk: &str) -> bool {
    let first = chunk.trim_start().split(|c: char| !c.is_alphanumeric() && c != '_').next().unwrap_or("");
    matches!(first, "schema" | "fn")
}

/// The statements of `text` that define the shape of the database.
pub fn definitions(text: &str) -> Vec<String> {
    split_statements_with_lines(text)
        .into_iter()
        .map(|(_, chunk)| chunk)
        .filter(|chunk| is_definition(chunk))
        .collect()
}

impl Scratch {
    pub fn build(definitions: &[String], counter: u64) -> Result<Scratch, String> {
        let directory = directory_for(counter);
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
        let store = Arc::new(RustStore::new(directory.join("db.owl"), 8 << 20).map_err(|error| error.to_string())?);
        let executor = QueryExecutor::new_with_real_clock(store);
        // A schema may refer to one defined later in the file. Try again
        // with what is left until a pass loads nothing.
        let mut pending: Vec<(String, String)> = definitions.iter().map(|d| (d.clone(), String::new())).collect();
        loop {
            let before = pending.len();
            let mut failed = Vec::new();
            for (chunk, _) in pending {
                let outcome = parse_oql_file(&chunk)
                    .map_err(|error| error.to_string())
                    .and_then(|file| execute_oql_file(&file, &executor).map_err(|error| error.to_string()))
                    .and_then(|report| match report.errors.first() {
                        Some(error) => Err(error.clone()),
                        None => Ok(()),
                    });
                if let Err(message) = outcome {
                    failed.push((chunk, message));
                }
            }
            pending = failed;
            if pending.is_empty() || pending.len() == before {
                break;
            }
        }
        let catalogue = assist::catalogue(&executor).unwrap_or_default();
        let collections = catalogue.collections.iter().map(|c| c.name.clone()).collect();
        let mut hasher = DefaultHasher::new();
        definitions.hash(&mut hasher);
        Ok(Scratch { executor, catalogue, collections, directory, fingerprint: hasher.finish(), unloaded: pending })
    }
}

/// Whether a chunk holds nothing but comments and blank lines.
fn comment_only(chunk: &str) -> bool {
    let mut rest = chunk.trim_start();
    while !rest.is_empty() {
        if rest.starts_with("//") || rest.starts_with("--") {
            rest = rest.find('\n').map_or("", |n| rest[n..].trim_start());
        } else if let Some(after) = rest.strip_prefix("/*") {
            rest = after.find("*/").map_or("", |n| after[n + 2..].trim_start());
        } else {
            return false;
        }
    }
    true
}

/// The first word of a statement, and the byte offset it starts at.
fn leading_word(chunk: &str) -> (usize, &str) {
    let start = chunk.len() - chunk.trim_start().len();
    let word_end = chunk[start..]
        .find(|c: char| !c.is_alphanumeric() && c != '_')
        .map_or(chunk.len(), |n| start + n);
    (start, &chunk[start..word_end])
}

/// The name a `-- name: x` comment gives the statement that follows it.
fn name_before(text: &str, start: usize) -> Option<String> {
    let before = text[..start].trim_end();
    let line = before.rsplit('\n').next()?.trim();
    let comment = line.strip_prefix("--").or_else(|| line.strip_prefix("//"))?.trim();
    comment.strip_prefix("name:").map(|name| name.trim().to_string())
}

/// Where in a statement a problem's message points: the quoted name it
/// speaks of, as a field after a dot when that is how it was written.
fn locate(chunk: &str, message: &str) -> Option<(usize, usize)> {
    // The names the message quotes, up to its suggestion. A refusal that
    // names a collection and then a field is about the field.
    let spoken = message.split("Did you mean").next().unwrap_or(message);
    let quoted = spoken
        .split('\'')
        .skip(1)
        .step_by(2)
        .filter(|name| !name.is_empty() && name.len() < 80)
        .last()?;
    let dotted = format!(".{quoted}");
    let (at, length) = match chunk.find(&dotted) {
        Some(at) => (at + 1, quoted.len()),
        None => (chunk.find(quoted)?, quoted.len()),
    };
    Some((at, at + length))
}

pub fn analyse(text: &str, scratch: &Scratch) -> Analysis {
    let mut statements = Vec::new();
    let mut problems = Vec::new();
    let mut query_bindings: HashMap<String, OQLQuery> = HashMap::new();
    let mut value_bindings: HashMap<String, Expression> = HashMap::new();
    let lines = Lines::new(text);
    let mut search_from = 0;

    for (line, chunk) in split_statements_with_lines(text) {
        let line_start = lines.offset(line.saturating_sub(1) as u32, 0).max(search_from.min(text.len()));
        // A comment above a statement can arrive as a chunk of its own.
        if comment_only(&chunk) {
            continue;
        }
        let (lead, word) = leading_word(&chunk);
        let probe: String = chunk.chars().skip(lead).take(24).collect();
        let start = text[line_start..].find(&probe).map_or(line_start, |at| line_start + at);
        let end = start + chunk.trim_end().len().saturating_sub(lead);
        search_from = end.min(text.len());
        let name = name_before(text, start);
        let mut statement = Statement { start, end: end.min(text.len()), role: Role::Other, checked: None, name };
        let is_query_shaped = !matches!(word, "schema" | "fn" | "drop" | "transaction");

        let file: OQLFile = match parse_oql_file(&chunk) {
            Ok(file) => file,
            Err(error) => {
                let mut message = error.to_string();
                if let Some(rest) = message.strip_prefix("in the statement that starts on line ") {
                    if let Some((_, tail)) = rest.split_once(": ") {
                        message = tail.to_string();
                    }
                }
                let (from, to) = match is_query_shaped.then(|| parse_error_position(&chunk)).flatten() {
                    Some((l, c)) => {
                        let rel = Lines::new(&chunk).offset(l as u32 - 1, c as u32 - 1);
                        let rel = rel.min(chunk.len().saturating_sub(1));
                        let length = chunk[rel..].find(|c: char| c.is_whitespace()).unwrap_or(chunk.len() - rel).max(1);
                        (start + rel - lead.min(rel), start + rel - lead.min(rel) + length)
                    }
                    None => (start, start + word.len().max(1)),
                };
                problems.push(Problem { start: from, end: to.min(text.len()), message, code: "parse_error".into() });
                statements.push(statement);
                continue;
            }
        };

        for parsed in &file.statements {
            match parsed {
                OQLFileStatement::Schema(definition) => statement.role = Role::Schema(definition.name.clone()),
                OQLFileStatement::FunctionDef(function) => statement.role = Role::Function(function.name.clone()),
                OQLFileStatement::QueryBinding(binding) => {
                    statement.role = Role::Binding(binding.name.clone());
                    query_bindings.insert(binding.name.clone(), binding.query.clone());
                }
                OQLFileStatement::ValueBinding(binding) => {
                    statement.role = Role::Binding(binding.name.clone());
                    value_bindings.insert(format!("${}", binding.name), binding.value.clone());
                    value_bindings.insert(binding.name.clone(), binding.value.clone());
                }
                OQLFileStatement::Query(query) => {
                    statement.role = Role::Query;
                    check_query(query, &chunk, start, lead, scratch, &query_bindings, &value_bindings, &mut statement, &mut problems);
                }
                _ => {}
            }
        }
        statements.push(statement);
    }
    Analysis { statements, problems }
}

#[allow(clippy::too_many_arguments)]
fn check_query(
    query: &OQLQuery,
    chunk: &str,
    start: usize,
    lead: usize,
    scratch: &Scratch,
    query_bindings: &HashMap<String, OQLQuery>,
    value_bindings: &HashMap<String, Expression>,
    statement: &mut Statement,
    problems: &mut Vec<Problem>,
) {
    // A statement that reads a script value is run by the script, not
    // checked against a collection.
    if value_bindings.contains_key(&query.collection) {
        return;
    }
    let uses_bindings = !query_bindings.is_empty() || !value_bindings.is_empty();
    let failure = if uses_bindings {
        match resolve_query_with_bindings(query, query_bindings) {
            Ok(resolved) => {
                let resolved = resolve_query_with_value_bindings(&resolved, value_bindings);
                scratch.executor.check_query(&resolved).err().map(|error| {
                    let known = &scratch.catalogue;
                    assist::Problem::of_error(&error, known)
                })
            }
            Err(message) => Some(assist::Problem::of_parse(chunk, message)),
        }
    } else {
        match assist::check(&scratch.executor, chunk.trim()) {
            Ok(checked) => {
                statement.checked = Some(checked);
                None
            }
            Err(problem) => Some(problem),
        }
    };
    if let Some(problem) = failure {
        let mut message = problem.message.clone();
        if let Some(suggestion) = &problem.suggestion {
            if !message.contains(suggestion.as_str()) {
                message.push_str(&format!(" Did you mean '{suggestion}'?"));
            }
        }
        let (from, to) = match locate(chunk, &message) {
            Some((from, to)) => (start + from - lead.min(from), start + to - lead.min(from)),
            None => (start, start + chunk.trim_start().split_whitespace().next().map_or(1, str::len)),
        };
        problems.push(Problem { start: from, end: to, message, code: problem.code.to_string() });
    }
}

/// Every `.oql` file under `root`, skipping build and dependency folders.
pub fn oql_files(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0)];
    while let Some((directory, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if path.is_dir() {
                if depth < 6 && !name.starts_with('.') && !matches!(name.as_str(), "target" | "node_modules") {
                    stack.push((path, depth + 1));
                }
            } else if path.extension().is_some_and(|extension| extension == "oql") && found.len() < 500 {
                found.push(path);
            }
        }
    }
    found.sort();
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCHEMA: &str = r#"
schema people { id: String, name: String, age: Integer }
schema orders { id: String, buyer: Ref(people) as orders, total: Integer }
"#;

    fn scratch(counter: u64) -> Scratch {
        Scratch::build(&definitions(SCHEMA), counter).unwrap()
    }

    #[test]
    fn a_misspelt_field_is_pointed_at_with_the_name_that_was_meant() {
        let db = scratch(9001);
        let text = "-- name: big\norders.where { .totl > 5 }\n";
        let analysis = analyse(text, &db);
        assert_eq!(analysis.problems.len(), 1, "{:?}", analysis.problems.iter().map(|p| &p.message).collect::<Vec<_>>());
        let problem = &analysis.problems[0];
        assert_eq!(&text[problem.start..problem.end], "totl");
        assert!(problem.message.contains("total"), "{}", problem.message);
        assert_eq!(analysis.statements[0].name.as_deref(), Some("big"));
    }

    #[test]
    fn a_good_query_gives_the_shape_of_its_rows() {
        let db = scratch(9002);
        let analysis = analyse("orders.select { id, total }", &db);
        assert!(analysis.problems.is_empty());
        let gives = analysis.statements[0].checked.as_ref().unwrap().gives.clone().unwrap();
        let shape: Vec<String> = gives.iter().map(|f| format!("{}: {}", f.name, f.declared)).collect();
        assert_eq!(shape, vec!["id: String", "total: Integer"]);
    }

    #[test]
    fn a_parse_error_points_into_the_statement_below_others() {
        let db = scratch(9003);
        let text = "orders.count()\n\norders.where { .total >> 5 }\n";
        let analysis = analyse(text, &db);
        assert_eq!(analysis.problems.len(), 1);
        assert!(analysis.problems[0].start >= text.find("orders.where").unwrap());
        assert_eq!(analysis.problems[0].code, "parse_error");
    }

    #[test]
    fn a_script_binding_is_known_to_the_statements_after_it() {
        let db = scratch(9004);
        let text = "min_total = 5\n\norders.where { .total > $min_total }\n";
        let analysis = analyse(text, &db);
        assert!(analysis.problems.is_empty(), "{:?}", analysis.problems.iter().map(|p| &p.message).collect::<Vec<_>>());
    }

    #[test]
    fn positions_count_utf16_units() {
        let lines = Lines::new("é = 1\nabc");
        assert_eq!(lines.position(3), (0, 2));
        assert_eq!(lines.offset(1, 2), 9);
    }
}
