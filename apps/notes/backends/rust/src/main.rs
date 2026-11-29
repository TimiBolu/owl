//! The notes backend in Rust.
//!
//! It keeps nothing itself: every request becomes one or more of the named
//! queries in `../../queries.oql`, sent to an Owl server over HTTP with
//! their values as parameters. See `../../README.md` for the routes, which
//! are the same in all four backends.
//!
//! It talks to Owl over the network on purpose, as the other three do,
//! though a Rust program could link Owl in.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use axum::extract::Query;
use axum::http::{header, HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde_json::{json, Map, Value};

const BACKEND: &str = "rust";

struct App {
    dir: PathBuf,
    owl: String,
    token: String,
    queries: HashMap<String, String>,
    agent: ureq::Agent,
}

static APP: OnceLock<App> = OnceLock::new();

fn app() -> &'static App {
    APP.get().expect("the app is set before the first request")
}

fn env(name: &str, fallback: &str) -> String {
    std::env::var(name).ok().filter(|value| !value.is_empty()).unwrap_or_else(|| fallback.to_string())
}

/// A refusal on its way to the client.
#[derive(Debug)]
struct ApiError {
    status: u16,
    code: String,
    message: String,
    problem: Option<Value>,
}

impl ApiError {
    fn new(status: u16, code: &str, message: impl Into<String>) -> Self {
        ApiError { status, code: code.to_string(), message: message.into(), problem: None }
    }

    fn body(&self) -> Value {
        let mut error = json!({ "code": self.code, "message": self.message });
        if let Some(problem) = &self.problem {
            error["problem"] = problem.clone();
        }
        json!({ "error": error })
    }
}

type Reply = Result<(u16, Value), ApiError>;

fn invalid(message: &str) -> ApiError {
    ApiError::new(400, "invalid_request", message)
}

fn missing(what: &str, id: &str) -> ApiError {
    ApiError::new(404, "not_found", format!("no {what} has the id {id}"))
}

fn internal(error: impl std::fmt::Display) -> ApiError {
    ApiError::new(500, "internal", error.to_string())
}

/// The queries by name: each runs from its `-- name:` line to the next.
fn load_queries(path: &Path) -> std::io::Result<HashMap<String, String>> {
    let text = std::fs::read_to_string(path)?;
    let mut queries = HashMap::new();
    let mut name: Option<String> = None;
    let mut lines: Vec<&str> = Vec::new();
    for line in text.split('\n') {
        if let Some(rest) = line.strip_prefix("-- name:") {
            if let Some(name) = name.take() {
                queries.insert(name, lines.join("\n").trim().to_string());
            }
            name = Some(rest.trim().to_string());
            lines.clear();
        } else if name.is_some() && !line.starts_with("--") {
            lines.push(line);
        }
    }
    if let Some(name) = name {
        queries.insert(name, lines.join("\n").trim().to_string());
    }
    Ok(queries)
}

// ---------------------------------------------------------------- embedding

const STOP: &str = "the and of to in is it for on with a an that this are be as at by or so then into after how what does who";

/// A note's text as a vector of 64 numbers, the same in every backend.
///
/// Owl stores and searches vectors and does not make them. A real app would
/// ask an embedding model; this stands in for one with nothing to install:
/// each word adds one, signed, at a place chosen by its hash.
fn embed(text: &str) -> Option<Vec<f64>> {
    let mut vector = vec![0.0f64; 64];
    let mut word: Vec<u8> = Vec::new();
    let mut add = |word: &mut Vec<u8>| {
        let stopped = STOP.split(' ').any(|stop| stop.as_bytes() == word.as_slice());
        if word.len() >= 2 && !stopped {
            let mut h: u32 = 2166136261;
            for &byte in word.iter() {
                h = (h ^ u32::from(byte)).wrapping_mul(16777619);
            }
            vector[(h % 64) as usize] += if h & 0x8000_0000 == 0 { 1.0 } else { -1.0 };
        }
        word.clear();
    };
    for byte in text.bytes() {
        // Only the 26 letters are lowered, so that every language does the same.
        let byte = byte.to_ascii_lowercase();
        if byte.is_ascii_lowercase() || byte.is_ascii_digit() {
            word.push(byte);
        } else {
            add(&mut word);
        }
    }
    add(&mut word);
    let length = vector.iter().map(|x| x * x).sum::<f64>().sqrt();
    if length == 0.0 {
        return None;
    }
    Some(vector.iter().map(|x| (x / length * 1e6).round() / 1e6).collect())
}

fn note_vector(title: &str, body: &str, tags: &[String]) -> Value {
    json!(embed(&format!("{title} {body} {}", tags.join(" "))))
}

fn count_words(text: &str) -> usize {
    text.split_whitespace().count()
}

fn base36(mut number: u128) -> String {
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut digits = Vec::new();
    loop {
        digits.push(DIGITS[(number % 36) as usize]);
        number /= 36;
        if number == 0 {
            break;
        }
    }
    digits.reverse();
    String::from_utf8(digits).expect("the digits are ASCII")
}

fn new_id(prefix: &str) -> String {
    static STATE: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    // A step of a counter mixed with the clock, then scrambled: enough to
    // keep two ids made in one millisecond apart.
    let mut x = STATE.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed) ^ now.as_nanos() as u64;
    x ^= x >> 30;
    x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^= x >> 31;
    let random = format!("{:0>4}", base36(u128::from(x % (36 * 36 * 36 * 36))));
    format!("{prefix}{}{random}", base36(now.as_millis()))
}

// ---------------------------------------------------------------------- owl

/// One request to Owl. Gives the status and the JSON it answered with.
fn owl(method: &str, path: &str, body: Option<&Value>) -> Result<(u16, Value), ApiError> {
    let app = app();
    let request = app
        .agent
        .request(method, &format!("{}{path}", app.owl))
        .set("Authorization", &format!("Bearer {}", app.token));
    let result = match body {
        Some(body) => request.set("Content-Type", "application/json").send_string(&body.to_string()),
        None => request.call(),
    };
    let response = match result {
        Ok(response) => response,
        // A refusal is an answer too.
        Err(ureq::Error::Status(_, response)) => response,
        Err(error) => {
            return Err(ApiError::new(
                502,
                "owl_unreachable",
                format!("the Owl server at {} did not answer: {error}", app.owl),
            ))
        }
    };
    let status = response.status();
    let text = response.into_string().map_err(internal)?;
    if text.is_empty() {
        return Ok((status, Value::Null));
    }
    let answer = serde_json::from_str(&text)
        .unwrap_or_else(|_| json!({ "error": { "code": "owl_error", "message": text } }));
    Ok((status, answer))
}

fn failure(status: u16, answer: &Value) -> ApiError {
    let error = &answer["error"];
    ApiError {
        status,
        code: error["code"].as_str().unwrap_or("owl_error").to_string(),
        message: error["message"].as_str().unwrap_or("Owl refused the request").to_string(),
        problem: error.get("problem").filter(|problem| !problem.is_null()).cloned(),
    }
}

/// Run a named query with its parameters, and give its rows.
fn run(name: &str, params: Value, transaction: Option<&Value>) -> Result<Vec<Value>, ApiError> {
    let query = app().queries.get(name).ok_or_else(|| internal(format!("there is no query named {name}")))?;
    let mut body = json!({ "query": query, "params": params });
    if let Some(transaction) = transaction {
        body["transaction"] = transaction.clone();
    }
    let (status, mut answer) = owl("POST", "/v1/query", Some(&body))?;
    if status != 200 {
        return Err(failure(status, &answer));
    }
    match answer["rows"].take() {
        Value::Array(rows) => Ok(rows),
        _ => Ok(Vec::new()),
    }
}

fn in_path(transaction: &Value) -> String {
    transaction.as_str().map(str::to_string).unwrap_or_else(|| transaction.to_string())
}

/// Do the work in one transaction. A commit refused because someone else
/// changed the same row is the whole of the work done again, up to three
/// times.
fn transact<T>(work: impl Fn(&Value) -> Result<T, ApiError>) -> Result<T, ApiError> {
    for attempt in 0..3 {
        let (status, answer) = owl("POST", "/v1/transactions", Some(&json!({})))?;
        if status != 200 {
            return Err(failure(status, &answer));
        }
        let tx = &answer["transaction"];
        let result = match work(tx) {
            Ok(result) => result,
            Err(error) => {
                let _ = owl("POST", &format!("/v1/transactions/{}/rollback", in_path(tx)), Some(&json!({})));
                return Err(error);
            }
        };
        let (status, answer) = owl("POST", &format!("/v1/transactions/{}/commit", in_path(tx)), Some(&json!({})))?;
        if status == 200 {
            return Ok(result);
        }
        if status != 409 || attempt == 2 {
            return Err(failure(status, &answer));
        }
    }
    Err(ApiError::new(409, "conflict", "the note kept changing under this request"))
}

fn record(tx: &Value, who: &str, what: &str, note: Value) -> Result<(), ApiError> {
    run("activity_insert", json!({ "id": new_id("a"), "note": note, "who": who, "what": what }), Some(tx)).map(|_| ())
}

// ------------------------------------------------------------------ request

struct Request {
    query: HashMap<String, String>,
    user: String,
    body: Map<String, Value>,
}

fn text_of(value: Option<&Value>) -> String {
    value.and_then(Value::as_str).unwrap_or("").trim().to_string()
}

fn texts(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|list| list.iter().map(|item| text_of(Some(item))).filter(|text| !text.is_empty()).collect())
        .unwrap_or_default()
}

/// A whole number from a query value or a JSON one, kept between the least
/// and the most; anything else is the fallback.
fn whole(value: Option<&Value>, fallback: i64, least: i64, most: i64) -> i64 {
    let number = match value {
        Some(Value::Number(number)) => match number.as_f64() {
            Some(float) if float.is_finite() => float.trunc() as i64,
            _ => return fallback,
        },
        Some(Value::String(text)) => {
            let text = text.trim();
            let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
            if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
                return fallback;
            }
            match text.strip_prefix('+').unwrap_or(text).parse::<i64>() {
                Ok(number) => number,
                Err(_) => return fallback,
            }
        }
        _ => return fallback,
    };
    number.clamp(least, most)
}

impl Request {
    /// A query value, or null when it is absent or empty.
    fn text(&self, name: &str) -> Value {
        match self.query.get(name) {
            Some(value) if !value.is_empty() => json!(value),
            _ => Value::Null,
        }
    }

    fn number(&self, name: &str, fallback: i64, least: i64, most: i64) -> i64 {
        let value = self.query.get(name).map(|text| json!(text));
        whole(value.as_ref(), fallback, least, most)
    }

    fn field(&self, name: &str) -> Option<&Value> {
        self.body.get(name).filter(|value| !value.is_null())
    }
}

fn note_row(id: &str) -> Result<Value, ApiError> {
    run("note_get", json!({ "id": id }), None)?.into_iter().next().ok_or_else(|| missing("note", id))
}

fn rows_of(name: &str, params: Value) -> Reply {
    Ok((200, json!({ "rows": run(name, params, None)? })))
}

// ----------------------------------------------------------------- handlers

fn get_health(_: &Request, _: &[String]) -> Reply {
    let (_, answer) = owl("GET", "/v1/health", None)?;
    Ok((200, json!({ "backend": BACKEND, "language": "Rust", "owl": answer })))
}

fn get_users(_: &Request, _: &[String]) -> Reply {
    rows_of("users", json!({}))
}

fn get_notebooks(_: &Request, _: &[String]) -> Reply {
    rows_of("notebooks", json!({}))
}

fn get_tags(_: &Request, _: &[String]) -> Reply {
    rows_of("tags", json!({}))
}

fn post_notebook(request: &Request, _: &[String]) -> Reply {
    let name = text_of(request.field("name"));
    if name.is_empty() {
        return Err(invalid("a notebook needs a name"));
    }
    let params = json!({ "id": new_id("nb"), "name": name, "owner": request.user, "parent": request.field("parent") });
    let row = run("notebook_insert", params, None)?.into_iter().next();
    Ok((201, json!({ "row": row })))
}

fn delete_one(query: &str, what: &str, id: &str) -> Reply {
    if run(query, json!({ "id": id }), None)?.is_empty() {
        return Err(missing(what, id));
    }
    Ok((200, json!({ "deleted": id })))
}

fn delete_notebook(_: &Request, ids: &[String]) -> Reply {
    delete_one("notebook_delete", "notebook", &ids[0])
}

fn delete_link(_: &Request, ids: &[String]) -> Reply {
    delete_one("link_delete", "link", &ids[0])
}

fn list_filters(request: &Request) -> Value {
    let pinned = match request.query.get("pinned") {
        Some(value) if !value.is_empty() => json!(value == "true"),
        _ => Value::Null,
    };
    json!({
        "notebook": request.text("notebook"), "tag": request.text("tag"),
        "author": request.text("author"), "pinned": pinned,
    })
}

fn get_notes(request: &Request, _: &[String]) -> Reply {
    let offset = request.number("offset", 0, 0, 100_000);
    let limit = request.number("limit", 20, 1, 100);
    let mut page = list_filters(request);
    page["offset"] = json!(offset);
    page["limit"] = json!(limit);
    let rows = run("notes_list", page, None)?;
    let counted = run("notes_count", list_filters(request), None)?;
    let total = counted.first().map(|row| row["count"].clone());
    Ok((200, json!({ "rows": rows, "total": total, "offset": offset, "limit": limit })))
}

fn post_note(request: &Request, _: &[String]) -> Reply {
    let title = text_of(request.field("title"));
    let body = text_of(request.field("body"));
    let notebook = text_of(request.field("notebook"));
    if title.is_empty() {
        return Err(invalid("a note needs a title"));
    }
    if notebook.is_empty() {
        return Err(invalid("a note needs a notebook"));
    }
    let tags = texts(request.field("tags"));
    let checklist: Vec<Value> =
        texts(request.field("checklist")).into_iter().map(|text| json!({ "text": text, "done": false })).collect();
    let id = new_id("n");
    transact(|tx| {
        let params = json!({
            "id": id, "title": title, "body": body, "notebook": notebook, "author": request.user,
            "tags": tags, "words": count_words(&body), "checklist": checklist,
            "embedding": note_vector(&title, &body, &tags),
        });
        run("note_insert", params, Some(tx))?;
        record(tx, &request.user, "created", json!(id))
    })?;
    Ok((201, json!({ "row": note_row(&id)? })))
}

fn get_note(_: &Request, ids: &[String]) -> Reply {
    let row = note_row(&ids[0])?;
    // A note with no words to speak of has no vector, and nothing is like it.
    let mut similar = json!([]);
    if row["has_vector"] == json!(true) {
        if let Some(mut found) = run("note_similar", json!({ "id": ids[0], "k": 4 }), None)?.into_iter().next() {
            similar = found["similar"].take();
        }
    }
    Ok((200, json!({ "row": row, "similar": similar })))
}

fn put_note(request: &Request, ids: &[String]) -> Reply {
    let id = &ids[0];
    let (title, body) = (request.field("title"), request.field("body"));
    if title.is_some() && text_of(title).is_empty() {
        return Err(invalid("a note needs a title"));
    }
    let notebook = request.field("notebook").and_then(Value::as_str).filter(|text| !text.is_empty());
    transact(|tx| {
        let now = run("note_text", json!({ "id": id }), Some(tx))?.into_iter().next().ok_or_else(|| missing("note", id))?;
        let new_title = if title.is_some() { text_of(title) } else { text_of(now.get("title")) };
        let new_body = if body.is_some() { text_of(body) } else { text_of(now.get("body")) };
        let params = json!({
            "id": id, "title": new_title, "body": new_body, "notebook": notebook,
            "words": count_words(&new_body),
            "embedding": note_vector(&new_title, &new_body, &texts(now.get("tags"))),
        });
        run("note_update", params, Some(tx))?;
        record(tx, &request.user, "edited", json!(id))
    })?;
    Ok((200, json!({ "row": note_row(id)? })))
}

fn delete_note(request: &Request, ids: &[String]) -> Reply {
    let id = &ids[0];
    transact(|tx| {
        let gone = run("note_delete", json!({ "id": id }), Some(tx))?.into_iter().next().ok_or_else(|| missing("note", id))?;
        record(tx, &request.user, &format!("deleted {}", text_of(gone.get("title"))), Value::Null)
    })?;
    Ok((200, json!({ "deleted": id })))
}

fn post_pin(request: &Request, ids: &[String]) -> Reply {
    let id = &ids[0];
    let row = transact(|tx| {
        let row = run("note_pin", json!({ "id": id }), Some(tx))?.into_iter().next().ok_or_else(|| missing("note", id))?;
        let what = if row["pinned"] == json!(true) { "pinned" } else { "unpinned" };
        record(tx, &request.user, what, json!(id))?;
        Ok(row)
    })?;
    Ok((200, json!({ "row": row })))
}

fn post_tags(request: &Request, ids: &[String]) -> Reply {
    let id = &ids[0];
    let add = text_of(request.field("add"));
    let remove = text_of(request.field("remove"));
    if add.is_empty() == remove.is_empty() {
        return Err(invalid("give a tag to add or a tag to remove"));
    }
    let (query, tag, what) = if add.is_empty() {
        ("tag_remove", &remove, format!("untagged {remove}"))
    } else {
        ("tag_add", &add, format!("tagged {add}"))
    };
    let row = transact(|tx| {
        let row = run(query, json!({ "id": id, "tag": tag }), Some(tx))?.into_iter().next().ok_or_else(|| missing("note", id))?;
        // The tags are part of what a note is about.
        let now = run("note_text", json!({ "id": id }), Some(tx))?.into_iter().next().unwrap_or(Value::Null);
        let vector = note_vector(&text_of(now.get("title")), &text_of(now.get("body")), &texts(now.get("tags")));
        run("note_embedding", json!({ "id": id, "embedding": vector }), Some(tx))?;
        record(tx, &request.user, &what, json!(id))?;
        Ok(row)
    })?;
    Ok((200, json!({ "row": row })))
}

fn post_checklist(request: &Request, ids: &[String]) -> Reply {
    let id = &ids[0];
    let add = text_of(request.field("add"));
    let toggle = request.field("toggle");
    if add.is_empty() != toggle.is_some() {
        return Err(invalid("give an item to add or the place of one to toggle"));
    }
    let row = transact(|tx| {
        let (rows, what) = if add.is_empty() {
            let place = whole(toggle, 0, 1, 10_000);
            (run("checklist_toggle", json!({ "id": id, "place": place }), Some(tx))?, "ticked an item")
        } else {
            (run("checklist_add", json!({ "id": id, "text": add }), Some(tx))?, "added an item")
        };
        let row = rows.into_iter().next().ok_or_else(|| missing("note", id))?;
        record(tx, &request.user, what, json!(id))?;
        Ok(row)
    })?;
    Ok((200, json!({ "row": row })))
}

fn get_graph(request: &Request, ids: &[String]) -> Reply {
    note_row(&ids[0])?;
    rows_of("note_graph", json!({ "id": ids[0], "depth": request.number("depth", 3, 1, 10) }))
}

fn post_link(request: &Request, _: &[String]) -> Reply {
    let source = text_of(request.field("source"));
    let target = text_of(request.field("target"));
    let mut kind = text_of(request.field("kind"));
    if kind.is_empty() {
        kind = "see also".to_string();
    }
    if source.is_empty() || target.is_empty() || source == target {
        return Err(invalid("a link runs from one note to another"));
    }
    let id = new_id("l");
    transact(|tx| {
        run("link_insert", json!({ "id": id, "source": source, "target": target, "kind": kind }), Some(tx))?;
        record(tx, &request.user, &format!("linked to {target}"), json!(source))
    })?;
    Ok((201, json!({ "row": { "id": id } })))
}

fn get_search(request: &Request, _: &[String]) -> Reply {
    let q = request.query.get("q").map(|q| q.trim().to_string()).unwrap_or_default();
    if q.is_empty() {
        return Err(invalid("say what to search for"));
    }
    let k = request.number("k", 5, 1, 50);
    let notebook = request.text("notebook");
    let meaning = match embed(&q) {
        None => Vec::new(),
        Some(vector) if notebook.is_null() => run("search_all", json!({ "q": vector, "k": k }), None)?,
        Some(vector) => run("search_in_notebook", json!({ "q": vector, "k": k, "notebook": notebook }), None)?,
    };
    let words = run("search_words", json!({ "pattern": format!("%{q}%"), "k": k }), None)?;
    Ok((200, json!({ "query": q, "meaning": meaning, "words": words })))
}

const STATS: [&str; 11] = [
    "notebooks", "months", "authors", "longest", "shared_tags", "themes", "todos", "progress", "attention", "sizes",
    "owners",
];

fn get_stats(_: &Request, _: &[String]) -> Reply {
    let mut stats = Map::new();
    for name in STATS {
        stats.insert(name.to_string(), json!(run(&format!("stats_{name}"), json!({}), None)?));
    }
    Ok((200, Value::Object(stats)))
}

fn get_activity(request: &Request, _: &[String]) -> Reply {
    rows_of("activity_feed", json!({ "limit": request.number("limit", 20, 1, 200) }))
}

fn pass_on(method: &str, path: &str, body: Option<&Value>) -> Reply {
    let (status, answer) = owl(method, path, body)?;
    if status != 200 {
        return Err(failure(status, &answer));
    }
    Ok((200, answer))
}

fn get_catalogue(_: &Request, _: &[String]) -> Reply {
    pass_on("GET", "/v1/catalogue", None)
}

fn console_text(request: &Request) -> Result<String, ApiError> {
    let query = text_of(request.field("query"));
    if query.is_empty() {
        return Err(invalid("write a query"));
    }
    Ok(query)
}

fn post_check(request: &Request, _: &[String]) -> Reply {
    pass_on("POST", "/v1/check", Some(&json!({ "query": console_text(request)? })))
}

/// What a person types is only ever read, and only for so long.
fn console_run(query: &str) -> Reply {
    let body = json!({ "query": query, "read_only": true, "max_ms": 2000, "max_rows": 5000 });
    let (status, mut answer) = owl("POST", "/v1/query", Some(&body))?;
    if status != 200 {
        return Err(failure(status, &answer));
    }
    Ok((200, json!({ "rows": answer["rows"].take() })))
}

fn post_run(request: &Request, _: &[String]) -> Reply {
    console_run(&console_text(request)?)
}

fn post_explain(request: &Request, _: &[String]) -> Reply {
    let query = console_text(request)?;
    console_run(&format!("{}\n.explain()", query.trim_end().trim_end_matches(';')))
}

fn post_backup(_: &Request, _: &[String]) -> Reply {
    pass_on("POST", "/v1/backups", Some(&json!({})))
}

fn post_seed(_: &Request, _: &[String]) -> Reply {
    let counted = run("seeded", json!({}), None)?;
    if counted.first().and_then(|row| row["count"].as_i64()).unwrap_or(0) > 0 {
        return Ok((200, json!({ "seeded": false })));
    }
    let text = std::fs::read_to_string(app().dir.join("seed.json")).map_err(internal)?;
    let mut seed: Value = serde_json::from_str(&text).map_err(internal)?;
    for note in seed["notes"].as_array_mut().into_iter().flatten() {
        let body = text_of(note.get("body"));
        let vector = note_vector(&text_of(note.get("title")), &body, &texts(note.get("tags")));
        note["words"] = json!(count_words(&body));
        note["embedding"] = vector;
    }
    let mut inserted = Map::new();
    for collection in ["users", "notebooks", "notes", "links"] {
        let body = json!({ "collection": collection, "documents": seed[collection] });
        let (status, mut answer) = owl("POST", "/v1/insert", Some(&body))?;
        if status != 200 {
            return Err(failure(status, &answer));
        }
        inserted.insert(collection.to_string(), answer["inserted"].take());
    }
    Ok((200, json!({ "seeded": true, "inserted": inserted })))
}

/// The app's own queries, so the page can show what it asked.
fn get_queries(_: &Request, _: &[String]) -> Reply {
    let mut names: Vec<&String> = app().queries.keys().collect();
    names.sort();
    let rows: Vec<Value> = names.iter().map(|name| json!({ "name": name, "query": app().queries[*name] })).collect();
    Ok((200, json!({ "rows": rows })))
}

fn get_embed(request: &Request, _: &[String]) -> Reply {
    let text = request.query.get("text").map(|text| text.trim()).unwrap_or("");
    Ok((200, json!({ "vector": embed(text) })))
}

type Handler = fn(&Request, &[String]) -> Reply;

/// A route is a method, the parts of its path, and what answers it. A part
/// that begins with a colon stands for an id.
const ROUTES: &[(&str, &str, Handler)] = &[
    ("GET", "/api/health", get_health),
    ("GET", "/api/users", get_users),
    ("GET", "/api/notebooks", get_notebooks),
    ("POST", "/api/notebooks", post_notebook),
    ("DELETE", "/api/notebooks/:id", delete_notebook),
    ("GET", "/api/notes", get_notes),
    ("POST", "/api/notes", post_note),
    ("GET", "/api/notes/:id", get_note),
    ("PUT", "/api/notes/:id", put_note),
    ("DELETE", "/api/notes/:id", delete_note),
    ("POST", "/api/notes/:id/pin", post_pin),
    ("POST", "/api/notes/:id/tags", post_tags),
    ("POST", "/api/notes/:id/checklist", post_checklist),
    ("GET", "/api/notes/:id/graph", get_graph),
    ("POST", "/api/links", post_link),
    ("DELETE", "/api/links/:id", delete_link),
    ("GET", "/api/search", get_search),
    ("GET", "/api/tags", get_tags),
    ("GET", "/api/stats", get_stats),
    ("GET", "/api/activity", get_activity),
    ("GET", "/api/catalogue", get_catalogue),
    ("POST", "/api/console/check", post_check),
    ("POST", "/api/console/run", post_run),
    ("POST", "/api/console/explain", post_explain),
    ("POST", "/api/backup", post_backup),
    ("POST", "/api/seed", post_seed),
    ("GET", "/api/queries", get_queries),
    ("GET", "/api/embed", get_embed),
];

fn find_route(method: &str, path: &str) -> Option<(Handler, Vec<String>)> {
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    'routes: for (route_method, pattern, handler) in ROUTES {
        let wanted: Vec<&str> = pattern.trim_matches('/').split('/').collect();
        if *route_method != method || wanted.len() != parts.len() {
            continue;
        }
        let mut ids = Vec::new();
        for (want, part) in wanted.iter().zip(&parts) {
            if want.starts_with(':') {
                ids.push(part.to_string());
            } else if want != part {
                continue 'routes;
            }
        }
        return Some((*handler, ids));
    }
    None
}

// ----------------------------------------------------------------- answering

/// What goes back: a status, a content type and the bytes.
struct Answer {
    status: u16,
    kind: &'static str,
    body: Vec<u8>,
    api: bool,
}

fn as_json(status: u16, body: &Value) -> Answer {
    Answer { status, kind: "application/json", body: body.to_string().into_bytes(), api: true }
}

fn nothing_at(what: &str) -> Answer {
    as_json(404, &json!({ "error": { "code": "not_found", "message": format!("there is nothing at {what}") } }))
}

fn serve_file(path: &str) -> Answer {
    let name = path.trim_start_matches('/');
    let name = if name.is_empty() { "index.html" } else { name };
    // A path that climbs out of the folder is not served.
    if name.split('/').any(|part| part == ".." || part.is_empty()) {
        return nothing_at(path);
    }
    let file = app().dir.join("web").join(name);
    let (true, Ok(body)) = (file.is_file(), std::fs::read(&file)) else {
        return nothing_at(path);
    };
    let kind = match file.extension().and_then(|extension| extension.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        _ => "application/octet-stream",
    };
    Answer { status: 200, kind, body, api: false }
}

fn respond(method: &str, path: &str, query: HashMap<String, String>, user: String, raw: &[u8]) -> Answer {
    if !path.starts_with("/api/") {
        return if method == "GET" { serve_file(path) } else { nothing_at(path) };
    }
    let Some((handler, ids)) = find_route(method, path) else {
        return nothing_at(&format!("{method} {path}"));
    };
    let body = if raw.is_empty() {
        Map::new()
    } else {
        match serde_json::from_slice(raw) {
            Ok(Value::Object(body)) => body,
            _ => return as_json(400, &invalid("the body is not a JSON object").body()),
        }
    };
    match handler(&Request { query, user, body }, &ids) {
        Ok((status, body)) => as_json(status, &body),
        Err(error) => as_json(error.status, &error.body()),
    }
}

const CORS: [(&str, &str); 3] = [
    ("Access-Control-Allow-Origin", "*"),
    ("Access-Control-Allow-Methods", "GET, POST, PUT, DELETE, OPTIONS"),
    ("Access-Control-Allow-Headers", "Content-Type, X-User"),
];

async fn answer(method: Method, uri: Uri, headers: HeaderMap, Query(query): Query<HashMap<String, String>>, raw: Bytes) -> Response {
    if method == Method::OPTIONS {
        return (StatusCode::NO_CONTENT, CORS).into_response();
    }
    let user = headers.get("x-user").and_then(|value| value.to_str().ok()).unwrap_or("ada").to_string();
    let path = uri.path().to_string();
    // The work asks Owl and waits, so it is done off the threads that
    // serve connections.
    let work = tokio::task::spawn_blocking(move || respond(method.as_str(), &path, query, user, &raw));
    let answer = work.await.unwrap_or_else(|error| as_json(500, &internal(error).body()));
    let status = StatusCode::from_u16(answer.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    if answer.api {
        (status, CORS, [(header::CONTENT_TYPE, answer.kind)], answer.body).into_response()
    } else {
        (status, [(header::CONTENT_TYPE, answer.kind), (header::CACHE_CONTROL, "no-store")], answer.body).into_response()
    }
}

#[tokio::main]
async fn main() {
    let dir = PathBuf::from(env("NOTES_APP", concat!(env!("CARGO_MANIFEST_DIR"), "/../..")));
    let queries = load_queries(&dir.join("queries.oql")).expect("the queries are read");
    let owl = env("OWL_URL", "http://127.0.0.1:7979");
    // A connection is not kept for the next request: on macOS, one the
    // server has since closed fails when it is taken up again.
    let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(30)).max_idle_connections(0).build();
    let address = format!("127.0.0.1:{}", env("PORT", "8714"));
    println!("notes ({BACKEND}) on http://{address}, asking Owl at {owl}");
    let app = App { dir, owl, token: env("OWL_TOKEN", "notes-dev-token"), queries, agent };
    if APP.set(app).is_err() {
        unreachable!("the app is set once");
    }
    let listener = tokio::net::TcpListener::bind(&address).await.expect("the port is free");
    axum::serve(listener, axum::Router::new().fallback(answer)).await.expect("the server runs");
}
