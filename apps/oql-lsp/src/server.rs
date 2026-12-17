//! The protocol side: which message gets which answer.

use crate::analysis::{analyse, definitions, oql_files, Analysis, Lines, Role, Scratch};
use crate::lex::{self, Kind, Span};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::SystemTime;

#[derive(Default)]
pub struct Server {
    documents: HashMap<String, String>,
    roots: Vec<PathBuf>,
    scratch: Option<Scratch>,
    counter: u64,
    disk: HashMap<PathBuf, (SystemTime, String)>,
    shut_down: bool,
}

fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let path = uri.strip_prefix("file://")?;
    let mut bytes = Vec::new();
    let raw = path.as_bytes();
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%' && i + 2 < raw.len() {
            if let Ok(byte) = u8::from_str_radix(&path[i + 1..i + 3], 16) {
                bytes.push(byte);
                i += 3;
                continue;
            }
        }
        bytes.push(raw[i]);
        i += 1;
    }
    Some(PathBuf::from(String::from_utf8_lossy(&bytes).to_string()))
}

fn response(id: &Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn range(lines: &Lines, start: usize, end: usize) -> Value {
    let (from_line, from_column) = lines.position(start);
    let (to_line, to_column) = lines.position(end);
    json!({
        "start": { "line": from_line, "character": from_column },
        "end": { "line": to_line, "character": to_column }
    })
}

impl Server {
    /// Handle one message. Returns what to send back, and whether to stop.
    pub fn handle(&mut self, message: &Value) -> (Vec<Value>, bool) {
        let method = message["method"].as_str().unwrap_or("");
        let id = message.get("id").cloned();
        let params = &message["params"];
        let mut out = Vec::new();
        match method {
            "initialize" => {
                self.set_roots(params);
                out.push(response(&id.unwrap_or(Value::Null), self.capabilities()));
            }
            "initialized" => {
                self.refresh(&mut out, None);
            }
            "shutdown" => {
                self.shut_down = true;
                out.push(response(&id.unwrap_or(Value::Null), Value::Null));
            }
            "exit" => return (out, true),
            "textDocument/didOpen" => {
                let document = &params["textDocument"];
                if let (Some(uri), Some(text)) = (document["uri"].as_str(), document["text"].as_str()) {
                    self.documents.insert(uri.to_string(), text.to_string());
                    self.refresh(&mut out, Some(uri));
                }
            }
            "textDocument/didChange" => {
                let uri = params["textDocument"]["uri"].as_str().unwrap_or("").to_string();
                // The server asks for the whole text on each change.
                if let Some(text) = params["contentChanges"].as_array().and_then(|c| c.last()).and_then(|c| c["text"].as_str()) {
                    self.documents.insert(uri.clone(), text.to_string());
                    self.refresh(&mut out, Some(&uri));
                }
            }
            "textDocument/didSave" => {
                let uri = params["textDocument"]["uri"].as_str().unwrap_or("").to_string();
                if let Some(text) = params["text"].as_str() {
                    self.documents.insert(uri.clone(), text.to_string());
                }
                self.refresh(&mut out, Some(&uri));
            }
            "textDocument/didClose" => {
                if let Some(uri) = params["textDocument"]["uri"].as_str() {
                    self.documents.remove(uri);
                    out.push(json!({ "jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
                        "params": { "uri": uri, "diagnostics": [] } }));
                }
            }
            "textDocument/hover" => out.push(response(&id.unwrap_or(Value::Null), self.hover(params))),
            "textDocument/completion" => out.push(response(&id.unwrap_or(Value::Null), self.completion(params))),
            "textDocument/documentSymbol" => out.push(response(&id.unwrap_or(Value::Null), self.symbols(params))),
            "textDocument/semanticTokens/full" => out.push(response(&id.unwrap_or(Value::Null), self.tokens(params))),
            "textDocument/formatting" => out.push(response(&id.unwrap_or(Value::Null), self.formatting(params))),
            "textDocument/inlayHint" => out.push(response(&id.unwrap_or(Value::Null), self.hints(params))),
            _ => {
                if let Some(id) = id {
                    out.push(json!({ "jsonrpc": "2.0", "id": id,
                        "error": { "code": -32601, "message": format!("{method} is not supported") } }));
                }
            }
        }
        (out, false)
    }

    fn capabilities(&self) -> Value {
        json!({
            "capabilities": {
                "textDocumentSync": { "openClose": true, "change": 1, "save": { "includeText": true } },
                "hoverProvider": true,
                "completionProvider": { "triggerCharacters": ["."] },
                "documentSymbolProvider": true,
                "inlayHintProvider": true,
                "documentFormattingProvider": true,
                "semanticTokensProvider": {
                    "legend": { "tokenTypes": lex::LEGEND, "tokenModifiers": [] },
                    "full": true
                }
            },
            "serverInfo": { "name": "oql-lsp", "version": env!("CARGO_PKG_VERSION") }
        })
    }

    fn set_roots(&mut self, params: &Value) {
        let mut roots = Vec::new();
        if let Some(folders) = params["workspaceFolders"].as_array() {
            roots.extend(folders.iter().filter_map(|f| f["uri"].as_str()).filter_map(uri_to_path));
        }
        if roots.is_empty() {
            roots.extend(params["rootUri"].as_str().and_then(uri_to_path));
        }
        self.roots = roots;
    }

    /// The text of every file that can hold a definition: open ones as the
    /// editor has them, the rest as they are on disk.
    fn definition_sources(&mut self) -> Vec<String> {
        let mut sources: Vec<(String, String)> = Vec::new();
        let mut open_paths = Vec::new();
        for (uri, text) in &self.documents {
            if let Some(path) = uri_to_path(uri) {
                open_paths.push(path);
            }
            sources.push((uri.clone(), text.clone()));
        }
        let roots = self.roots.clone();
        for root in roots {
            for path in oql_files(&root) {
                if open_paths.contains(&path) {
                    continue;
                }
                let modified = std::fs::metadata(&path).and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH);
                let cached = self.disk.get(&path).filter(|(at, _)| *at == modified).map(|(_, text)| text.clone());
                let text = match cached {
                    Some(text) => text,
                    None => {
                        let text = std::fs::read_to_string(&path).unwrap_or_default();
                        self.disk.insert(path.clone(), (modified, text.clone()));
                        text
                    }
                };
                sources.push((path.to_string_lossy().to_string(), text));
            }
        }
        sources.sort();
        sources.into_iter().flat_map(|(_, text)| definitions(&text)).collect()
    }

    /// Rebuild the scratch database if the definitions changed, then
    /// publish diagnostics: for one document, or for all that are open
    /// when the schema moved under them.
    fn refresh(&mut self, out: &mut Vec<Value>, changed: Option<&str>) {
        let sources = self.definition_sources();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        std::hash::Hash::hash(&sources, &mut hasher);
        let fingerprint = std::hash::Hasher::finish(&hasher);
        let moved = self.scratch.as_ref().map(|s| s.fingerprint) != Some(fingerprint);
        if moved {
            self.counter += 1;
            // The old one is dropped, and its folder removed, before the new one is made.
            self.scratch = None;
            self.scratch = Scratch::build(&sources, self.counter).ok();
        }
        let uris: Vec<String> = match (moved, changed) {
            (false, Some(uri)) => vec![uri.to_string()],
            _ => self.documents.keys().cloned().collect(),
        };
        for uri in uris {
            let diagnostics = self.diagnostics(&uri);
            out.push(json!({ "jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
                "params": { "uri": uri, "diagnostics": diagnostics } }));
        }
    }

    fn diagnostics(&self, uri: &str) -> Vec<Value> {
        let (Some(text), Some(scratch)) = (self.documents.get(uri), self.scratch.as_ref()) else { return Vec::new() };
        let lines = Lines::new(text);
        let analysis = analyse(text, scratch);
        let mut found: Vec<Value> = analysis
            .problems
            .iter()
            .map(|problem| {
                json!({
                    "range": range(&lines, problem.start, problem.end.max(problem.start + 1)),
                    "severity": 1,
                    "source": "oql",
                    "code": problem.code,
                    "message": problem.message
                })
            })
            .collect();
        // A definition that would not load is shown on the statement that wrote it.
        for statement in &analysis.statements {
            if !matches!(statement.role, Role::Schema(_) | Role::Function(_)) {
                continue;
            }
            let written = &text[statement.start..statement.end];
            if let Some((_, message)) = scratch.unloaded.iter().find(|(chunk, _)| chunk.trim() == written.trim()) {
                found.push(json!({
                    "range": range(&lines, statement.start, statement.start + written.find(['{', '(', '\n']).unwrap_or(written.len()).max(1)),
                    "severity": 1, "source": "oql", "code": "definition", "message": message
                }));
            }
        }
        found
    }

    fn view(&self, params: &Value) -> Option<(&String, &Scratch)> {
        let uri = params["textDocument"]["uri"].as_str()?;
        Some((self.documents.get(uri)?, self.scratch.as_ref()?))
    }

    fn collection_markdown(&self, scratch: &Scratch, name: &str) -> Option<String> {
        let collection = scratch.catalogue.collection(name)?;
        let mut text = format!("```oql\nschema {} {{\n", collection.name);
        for field in &collection.fields {
            text.push_str(&format!("  {}: {}\n", field.name, field.declared));
        }
        text.push_str("}\n```\n");
        if !collection.relationships.is_empty() {
            text.push_str("\nReached from:\n");
            for relationship in &collection.relationships {
                text.push_str(&format!("- `.{}` ({} by `{}`)\n", relationship.name, relationship.from, relationship.by));
            }
        }
        Some(text)
    }

    fn hover(&self, params: &Value) -> Value {
        let Some((text, scratch)) = self.view(params) else { return Value::Null };
        let lines = Lines::new(text);
        let position = &params["position"];
        let offset = lines.offset(position["line"].as_u64().unwrap_or(0) as u32, position["character"].as_u64().unwrap_or(0) as u32);
        let spans = lex::lex(text, &scratch.collections);
        let Some(index) = spans.iter().position(|s| s.start <= offset && offset < s.end) else { return Value::Null };
        let span = &spans[index];
        let word = text[span.start..span.end].trim_start_matches('.');
        let analysis = analyse(text, scratch);
        let statement = analysis.statements.iter().find(|s| s.start <= span.start && span.start <= s.end);
        let mut sections: Vec<String> = Vec::new();

        match span.kind {
            Kind::Class => {
                if let Some(markdown) = self.collection_markdown(scratch, word) {
                    sections.push(markdown);
                }
            }
            Kind::Property => {
                let root = statement.and_then(|s| root_collection(&text[s.start..s.end], scratch));
                let path = dotted_run(text, &spans, index);
                match walk(scratch, root.as_deref(), &path) {
                    Some((owner, field)) => sections.push(format!("```oql\n{owner}.{}: {}\n```", field.name, field.declared)),
                    None => {
                        let owners: Vec<String> = scratch
                            .catalogue
                            .collections
                            .iter()
                            .filter_map(|c| c.fields.iter().find(|f| f.name == word).map(|f| format!("`{}.{}`: {}", c.name, f.name, f.declared)))
                            .take(6)
                            .collect();
                        if !owners.is_empty() {
                            sections.push(owners.join("\n\n"));
                        }
                    }
                }
            }
            Kind::Function => {
                if let Some(function) = scratch.catalogue.functions.iter().find(|f| f.name == word) {
                    sections.push(format!("```oql\nfn {}\n```", function.signature));
                } else if scratch.catalogue.builtin.iter().any(|b| b == word) {
                    sections.push(format!("`{word}`: built-in function"));
                }
            }
            _ => {}
        }

        // On the first word of a query: what the whole statement gives.
        if let Some(statement) = statement {
            if statement.role == Role::Query && span.start <= statement.start + 1 + word.len().max(1) {
                if let Some(shape) = shape_text(statement) {
                    sections.push(shape);
                }
            }
        }
        if sections.is_empty() {
            return Value::Null;
        }
        json!({ "contents": { "kind": "markdown", "value": sections.join("\n\n---\n\n") }, "range": range(&lines, span.start, span.end) })
    }

    fn completion(&self, params: &Value) -> Value {
        let Some((text, scratch)) = self.view(params) else { return json!([]) };
        let lines = Lines::new(text);
        let position = &params["position"];
        let offset = lines.offset(position["line"].as_u64().unwrap_or(0) as u32, position["character"].as_u64().unwrap_or(0) as u32);
        let before = &text[..offset];
        let word_start = before.rfind(|c: char| !c.is_alphanumeric() && c != '_').map_or(0, |n| n + 1);
        let mut items = Vec::new();

        if before[..word_start].ends_with('.') {
            // Segments written before this one: `.buyer.` gives ["buyer"].
            let mut path = Vec::new();
            let mut cursor = word_start - 1;
            loop {
                let head = &before[..cursor];
                let start = head.rfind(|c: char| !c.is_alphanumeric() && c != '_').map_or(0, |n| n + 1);
                if start == cursor || !(head[..start].ends_with('.')) {
                    break;
                }
                path.insert(0, head[start..].to_string());
                cursor = start - 1;
            }
            let analysis = analyse(text, scratch);
            let statement = analysis.statements.iter().find(|s| s.start <= offset && offset <= s.end + 1);
            let root = statement.and_then(|s| root_collection(&text[s.start..s.end.min(text.len())], scratch));
            let target = match path.is_empty() {
                true => root.clone(),
                false => follow(scratch, root.as_deref(), &path),
            };
            let candidates: Vec<&owl_db::assist::Collection> = match &target {
                Some(name) => scratch.catalogue.collection(name).into_iter().collect(),
                None => scratch.catalogue.collections.iter().collect(),
            };
            for collection in candidates {
                for field in &collection.fields {
                    items.push(json!({ "label": field.name, "kind": 5, "detail": field.declared, "sortText": format!("0{}", field.name) }));
                }
                for relationship in &collection.relationships {
                    items.push(json!({ "label": relationship.name, "kind": 5,
                        "detail": format!("rows of {} by {}", relationship.from, relationship.by), "sortText": format!("1{}", relationship.name) }));
                }
            }
            for name in &scratch.catalogue.builtin {
                items.push(json!({ "label": name, "kind": 2, "detail": "built-in", "sortText": format!("2{name}") }));
            }
            for function in &scratch.catalogue.functions {
                items.push(json!({ "label": function.name, "kind": 2, "detail": function.signature, "sortText": format!("1{}", function.name) }));
            }
            items.sort_by_key(|item| item["label"].as_str().map(str::to_string));
            items.dedup_by_key(|item| item["label"].as_str().map(str::to_string));
        } else {
            for collection in &scratch.catalogue.collections {
                items.push(json!({ "label": collection.name, "kind": 7, "detail": format!("{} fields", collection.fields.len()) }));
            }
            for keyword in lex::keywords() {
                items.push(json!({ "label": keyword, "kind": 14, "sortText": format!("2{keyword}") }));
            }
            for function in &scratch.catalogue.functions {
                items.push(json!({ "label": function.name, "kind": 3, "detail": function.signature, "sortText": format!("1{}", function.name) }));
            }
        }
        json!({ "isIncomplete": false, "items": items })
    }

    fn symbols(&self, params: &Value) -> Value {
        let Some((text, scratch)) = self.view(params) else { return json!([]) };
        let lines = Lines::new(text);
        let analysis = analyse(text, scratch);
        let symbols: Vec<Value> = analysis
            .statements
            .iter()
            .filter(|s| s.role != Role::Other)
            .map(|statement| {
                let written = &text[statement.start..statement.end];
                let first_line: String = written.lines().next().unwrap_or("").chars().take(48).collect();
                let (name, kind) = match &statement.role {
                    Role::Schema(name) => (name.clone(), 5),
                    Role::Function(name) => (name.clone(), 12),
                    Role::Binding(name) => (name.clone(), 13),
                    _ => (statement.name.clone().unwrap_or(first_line), 24),
                };
                let whole = range(&lines, statement.start, statement.end);
                let selection = range(&lines, statement.start, statement.start + written.lines().next().map_or(0, str::len).max(1));
                json!({ "name": name, "kind": kind, "range": whole, "selectionRange": selection })
            })
            .collect();
        json!(symbols)
    }

    /// One edit that replaces the whole file, or none if it is already formatted.
    fn formatting(&self, params: &Value) -> Value {
        let Some(text) = params["textDocument"]["uri"].as_str().and_then(|uri| self.documents.get(uri)) else {
            return Value::Null;
        };
        let formatted = crate::format::format_file(text);
        if &formatted == text {
            return json!([]);
        }
        let lines = Lines::new(text);
        json!([{ "range": range(&lines, 0, text.len()), "newText": formatted }])
    }

    fn tokens(&self, params: &Value) -> Value {
        let Some((text, scratch)) = self.view(params) else { return json!({ "data": [] }) };
        let lines = Lines::new(text);
        let spans = lex::lex(text, &scratch.collections);
        json!({ "data": encode(&lines, &spans) })
    }

    fn hints(&self, params: &Value) -> Value {
        let Some((text, scratch)) = self.view(params) else { return json!([]) };
        let lines = Lines::new(text);
        let analysis: Analysis = analyse(text, scratch);
        let hints: Vec<Value> = analysis
            .statements
            .iter()
            .filter_map(|statement| {
                let label = shape_label(statement)?;
                let (line, character) = lines.position(statement.end);
                Some(json!({ "position": { "line": line, "character": character }, "label": label, "paddingLeft": true,
                    "tooltip": shape_text(statement).unwrap_or_default() }))
            })
            .collect();
        json!(hints)
    }
}

/// The collection a statement starts from, when it is one the database knows.
fn root_collection(statement: &str, scratch: &Scratch) -> Option<String> {
    let word: String = statement.trim_start().chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
    scratch.collections.contains(&word).then_some(word)
}

/// The adjacent `.a.b.c` segments ending at `spans[index]`, as names.
fn dotted_run(text: &str, spans: &[Span], index: usize) -> Vec<String> {
    let mut names = vec![text[spans[index].start..spans[index].end].trim_start_matches('.').to_string()];
    let mut at = index;
    while at > 0 {
        let (before, here) = (&spans[at - 1], &spans[at]);
        if before.end != here.start || !matches!(before.kind, Kind::Property) {
            break;
        }
        names.insert(0, text[before.start..before.end].trim_start_matches('.').to_string());
        at -= 1;
    }
    names
}

/// Follow `path` from `root` through references and reverse names to the
/// collection it ends on.
fn follow(scratch: &Scratch, root: Option<&str>, path: &[String]) -> Option<String> {
    let mut current = root?.to_string();
    for name in path {
        let collection = scratch.catalogue.collection(&current)?;
        current = match collection.fields.iter().find(|f| &f.name == name) {
            Some(field) => field.refers_to.clone()?,
            None => collection.relationships.iter().find(|r| &r.name == name)?.from.clone(),
        };
    }
    Some(current)
}

/// The field a dotted path ends on, and the collection that owns it.
fn walk<'a>(scratch: &'a Scratch, root: Option<&str>, path: &[String]) -> Option<(String, &'a owl_db::assist::Field)> {
    let (last, before) = path.split_last()?;
    let owner = if before.is_empty() { root?.to_string() } else { follow(scratch, root, before)? };
    let field = scratch.catalogue.collection(&owner)?.fields.iter().find(|f| &f.name == last)?;
    Some((owner, field))
}

fn shape_label(statement: &crate::analysis::Statement) -> Option<String> {
    let checked = statement.checked.as_ref()?;
    let mut label = String::from("→ ");
    match &checked.gives {
        Some(fields) => {
            let shown: Vec<String> = fields.iter().take(6).map(|f| format!("{}: {}", f.name, f.declared)).collect();
            label.push_str(&shown.join(", "));
            if fields.len() > 6 {
                label.push_str(&format!(", +{}", fields.len() - 6));
            }
        }
        None => label.push_str("a computed value"),
    }
    if checked.one {
        label.push_str(" · one row");
    }
    if checked.writes {
        label.push_str(" · writes");
    }
    if label.chars().count() > 110 {
        label = label.chars().take(109).collect::<String>() + "…";
    }
    Some(label)
}

fn shape_text(statement: &crate::analysis::Statement) -> Option<String> {
    let checked = statement.checked.as_ref()?;
    let mut text = String::from("**Gives**");
    if checked.one {
        text.push_str(" one row at most");
    }
    text.push_str(":\n");
    match &checked.gives {
        Some(fields) => {
            for field in fields {
                text.push_str(&format!("- `{}`: {}\n", field.name, field.declared));
            }
        }
        None => text.push_str("- a computed value, not rows of one shape\n"),
    }
    if !checked.takes.is_empty() {
        text.push_str("\n**Takes**:\n");
        for parameter in &checked.takes {
            text.push_str(&format!("- `${}`: {}\n", parameter.name, parameter.declared));
        }
    }
    if checked.writes {
        text.push_str("\nThis statement **writes**.\n");
    }
    Some(text)
}

/// Semantic tokens: five numbers for each, relative to the one before.
fn encode(lines: &Lines, spans: &[Span]) -> Vec<u32> {
    let mut data = Vec::new();
    let (mut last_line, mut last_column) = (0u32, 0u32);
    for span in spans {
        // A span that crosses lines is sent a line at a time.
        let mut start = span.start;
        while start < span.end {
            let line_end = lines.text[start..span.end].find('\n').map_or(span.end, |n| start + n);
            if line_end > start {
                let (line, column) = lines.position(start);
                let length: usize = lines.text[start..line_end].chars().map(char::len_utf16).sum();
                let delta_line = line - last_line;
                let delta_column = if delta_line == 0 { column - last_column } else { column };
                data.extend([delta_line, delta_column, length as u32, span.kind.index(), 0]);
                (last_line, last_column) = (line, column);
            }
            start = line_end + 1;
        }
    }
    data
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(server: &mut Server, uri: &str, text: &str) -> Vec<Value> {
        server
            .handle(&json!({ "jsonrpc": "2.0", "method": "textDocument/didOpen",
                "params": { "textDocument": { "uri": uri, "languageId": "oql", "version": 1, "text": text } } }))
            .0
    }

    const FILE: &str = "schema people { id: String, name: String }\nschema orders { id: String, buyer: Ref(people) as orders, total: Integer }\n\norders.where { .totl > 5 }\n\norders.select { id, buyer: .buyer.name }\n";

    #[test]
    fn opening_a_file_publishes_what_the_engine_would_refuse() {
        let mut server = Server::default();
        let out = open(&mut server, "file:///nowhere/a.oql", FILE);
        let published = out.iter().find(|m| m["method"] == "textDocument/publishDiagnostics").unwrap();
        let diagnostics = published["params"]["diagnostics"].as_array().unwrap();
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(diagnostics[0]["range"]["start"]["line"], 3);
        assert_eq!(diagnostics[0]["range"]["start"]["character"], 16);
        assert!(diagnostics[0]["message"].as_str().unwrap().contains("total"));
    }

    #[test]
    fn a_query_that_passes_shows_its_rows_as_a_hint() {
        let mut server = Server::default();
        open(&mut server, "file:///nowhere/a.oql", FILE);
        let (out, _) = server.handle(&json!({ "jsonrpc": "2.0", "id": 1, "method": "textDocument/inlayHint",
            "params": { "textDocument": { "uri": "file:///nowhere/a.oql" }, "range": {} } }));
        let hints = out[0]["result"].as_array().unwrap();
        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0]["label"], "→ id: String, buyer: String");
        assert_eq!(hints[0]["position"]["line"], 5);
    }

    #[test]
    fn hover_on_a_field_names_its_owner_and_type() {
        let mut server = Server::default();
        open(&mut server, "file:///nowhere/a.oql", FILE);
        let (out, _) = server.handle(&json!({ "jsonrpc": "2.0", "id": 2, "method": "textDocument/hover",
            "params": { "textDocument": { "uri": "file:///nowhere/a.oql" }, "position": { "line": 5, "character": 34 } } }));
        let value = out[0]["result"]["contents"]["value"].as_str().unwrap();
        assert!(value.contains("people.name: String"), "{value}");
    }

    #[test]
    fn completion_after_a_reference_offers_the_fields_it_points_at() {
        let mut server = Server::default();
        open(&mut server, "file:///nowhere/a.oql", "schema people { id: String, name: String }\nschema orders { id: String, buyer: Ref(people) as orders, total: Integer }\n\norders.select { .buyer. }\n");
        let (out, _) = server.handle(&json!({ "jsonrpc": "2.0", "id": 3, "method": "textDocument/completion",
            "params": { "textDocument": { "uri": "file:///nowhere/a.oql" }, "position": { "line": 3, "character": 23 } } }));
        let labels: Vec<&str> = out[0]["result"]["items"].as_array().unwrap().iter().filter_map(|i| i["label"].as_str()).collect();
        assert!(labels.contains(&"name"), "{labels:?}");
        assert!(labels.contains(&"orders"), "{labels:?}");
        assert!(!labels.contains(&"total"), "{labels:?}");
    }

    #[test]
    fn semantic_tokens_are_relative_and_one_line_each() {
        let mut server = Server::default();
        open(&mut server, "file:///nowhere/a.oql", "schema people { id: String }\n/* a\nb */\n");
        let (out, _) = server.handle(&json!({ "jsonrpc": "2.0", "id": 4, "method": "textDocument/semanticTokens/full",
            "params": { "textDocument": { "uri": "file:///nowhere/a.oql" } } }));
        let data: Vec<u64> = out[0]["result"]["data"].as_array().unwrap().iter().map(|v| v.as_u64().unwrap()).collect();
        // schema (keyword), people (class), id (variable), String (type), then the comment on two lines.
        assert_eq!(&data[..5], &[0, 0, 6, 3, 0]);
        assert_eq!(&data[5..10], &[0, 7, 6, 10, 0]);
        let tail = &data[data.len() - 10..];
        assert_eq!(tail, &[1, 0, 4, 0, 0, 1, 0, 4, 0, 0]);
    }

    #[test]
    fn formatting_replaces_the_file_once_and_then_has_nothing_to_say() {
        let mut server = Server::default();
        let uri = "file:///nowhere/f.oql";
        open(&mut server, uri, "orders.where{.total>5}.count()\n");
        let ask = |server: &mut Server| {
            server.handle(&json!({ "jsonrpc": "2.0", "id": 5, "method": "textDocument/formatting",
                "params": { "textDocument": { "uri": uri }, "options": { "tabSize": 2, "insertSpaces": true } } })).0
        };
        let out = ask(&mut server);
        assert_eq!(out[0]["result"][0]["newText"], "orders.where { .total > 5 }.count()\n");
        server.handle(&json!({ "jsonrpc": "2.0", "method": "textDocument/didChange",
            "params": { "textDocument": { "uri": uri }, "contentChanges": [{ "text": "orders.where { .total > 5 }.count()\n" }] } }));
        assert_eq!(ask(&mut server)[0]["result"], json!([]));
    }

    #[test]
    fn unknown_requests_are_answered_not_dropped() {
        let mut server = Server::default();
        let (out, _) = server.handle(&json!({ "jsonrpc": "2.0", "id": 9, "method": "workspace/whatever" }));
        assert_eq!(out[0]["error"]["code"], -32601);
    }
}
