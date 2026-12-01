//! Notes: listing, reading, and every change to one. A change and the
//! activity row that records it are one transaction.

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use owl_client::{Row, Transaction};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::embedding::note_vector;
use crate::error::ApiError;
use crate::extract::{Body, Id, Params, User};
use crate::ids::new_id;
use crate::input::{count_words, present, trimmed, trimmed_list, whole, whole_json};
use crate::state::{AppState, Notes};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/notes", get(list).post(create))
        .route("/api/notes/:id", get(read).put(edit).delete(remove))
        .route("/api/notes/:id/pin", post(pin))
        .route("/api/notes/:id/tags", post(change_tags))
        .route("/api/notes/:id/checklist", post(change_checklist))
        .route("/api/notes/:id/graph", get(graph))
}

/// Note down, in the same transaction, who did what to which note.
pub async fn record(notes: &Notes, tx: &Transaction, who: &str, what: &str, note: Option<&str>) -> Result<(), ApiError> {
    let params = json!({ "id": new_id("a"), "note": note, "who": who, "what": what });
    notes.run_in::<Row>(tx, "activity_insert", params).await.map(|_| ())
}

/// The whole of a note as the page shows it.
async fn whole_note(notes: &Notes, id: &str) -> Result<Row, ApiError> {
    notes.one("note_get", json!({ "id": id })).await?.ok_or_else(|| ApiError::missing("note", id))
}

/// What a note's vector is made from.
#[derive(Deserialize)]
struct NoteText {
    title: String,
    body: String,
    tags: Vec<String>,
}

#[derive(Deserialize)]
struct ListParams {
    notebook: Option<String>,
    tag: Option<String>,
    author: Option<String>,
    pinned: Option<String>,
    offset: Option<String>,
    limit: Option<String>,
}

async fn list(State(state): State<AppState>, Params(params): Params<ListParams>) -> Result<Json<Value>, ApiError> {
    let offset = whole(params.offset.as_deref(), 0, 0, 100_000);
    let limit = whole(params.limit.as_deref(), 20, 1, 100);
    // A filter left out or left empty is null, and the query then lets
    // every note past it.
    let filters = json!({
        "notebook": present(params.notebook),
        "tag": present(params.tag),
        "author": present(params.author),
        "pinned": present(params.pinned).map(|pinned| pinned == "true"),
    });
    let mut page = filters.clone();
    page["offset"] = json!(offset);
    page["limit"] = json!(limit);
    let notes = state.notes();
    let rows: Vec<Row> = notes.run("notes_list", page).await?;
    let counted: Option<Row> = notes.one("notes_count", filters).await?;
    let total = counted.and_then(|mut row| row.remove("count"));
    Ok(Json(json!({ "rows": rows, "total": total, "offset": offset, "limit": limit })))
}

#[derive(Deserialize)]
struct NewNote {
    title: Option<String>,
    body: Option<String>,
    notebook: Option<String>,
    tags: Option<Vec<String>>,
    checklist: Option<Vec<String>>,
}

async fn create(
    State(state): State<AppState>,
    User(user): User,
    Body(new): Body<NewNote>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let title = trimmed(new.title.as_deref());
    let body = trimmed(new.body.as_deref());
    let notebook = trimmed(new.notebook.as_deref());
    if title.is_empty() {
        return Err(ApiError::invalid("a note needs a title"));
    }
    if notebook.is_empty() {
        return Err(ApiError::invalid("a note needs a notebook"));
    }
    let tags = trimmed_list(new.tags);
    let checklist: Vec<Value> =
        trimmed_list(new.checklist).into_iter().map(|text| json!({ "text": text, "done": false })).collect();
    let id = new_id("n");
    let note = json!({
        "id": id, "title": title, "body": body, "notebook": notebook, "author": user, "tags": tags,
        "words": count_words(&body), "checklist": checklist, "embedding": note_vector(&title, &body, &tags),
    });
    let notes = state.notes();
    let (id_ref, note, user) = (&id, &note, &user);
    notes
        .transaction(|tx| async move {
            notes.run_in::<Row>(&tx, "note_insert", note.clone()).await?;
            record(notes, &tx, user, "created", Some(id_ref)).await
        })
        .await?;
    Ok((StatusCode::CREATED, Json(json!({ "row": whole_note(notes, &id).await? }))))
}

async fn read(State(state): State<AppState>, Id(id): Id) -> Result<Json<Value>, ApiError> {
    let notes = state.notes();
    let row = whole_note(notes, &id).await?;
    // A note with no words to speak of has no vector, and nothing is like
    // it. Owl would refuse a search by a vector that is not there.
    let mut similar = json!([]);
    if row.get("has_vector") == Some(&Value::Bool(true)) {
        let found: Option<Row> = notes.one("note_similar", json!({ "id": id, "k": 4 })).await?;
        if let Some(found) = found.and_then(|mut found| found.remove("similar")) {
            similar = found;
        }
    }
    Ok(Json(json!({ "row": row, "similar": similar })))
}

#[derive(Deserialize)]
struct NoteChanges {
    title: Option<String>,
    body: Option<String>,
    notebook: Option<String>,
}

async fn edit(
    State(state): State<AppState>,
    User(user): User,
    Id(id): Id,
    Body(changes): Body<NoteChanges>,
) -> Result<Json<Value>, ApiError> {
    let title = changes.title.as_deref().map(str::trim);
    let body = changes.body.as_deref().map(str::trim);
    let notebook = present(changes.notebook);
    if title == Some("") {
        return Err(ApiError::invalid("a note needs a title"));
    }
    let notes = state.notes();
    let (id_ref, notebook, user) = (&id, &notebook, &user);
    notes
        .transaction(|tx| async move {
            let now: NoteText = notes
                .one_in(&tx, "note_text", json!({ "id": id_ref }))
                .await?
                .ok_or_else(|| ApiError::missing("note", id_ref))?;
            let title = title.unwrap_or(&now.title);
            let body = body.unwrap_or(&now.body);
            let update = json!({
                "id": id_ref, "title": title, "body": body, "notebook": notebook,
                "words": count_words(body), "embedding": note_vector(title, body, &now.tags),
            });
            notes.run_in::<Row>(&tx, "note_update", update).await?;
            record(notes, &tx, user, "edited", Some(id_ref)).await
        })
        .await?;
    Ok(Json(json!({ "row": whole_note(notes, &id).await? })))
}

async fn remove(State(state): State<AppState>, User(user): User, Id(id): Id) -> Result<Json<Value>, ApiError> {
    #[derive(Deserialize)]
    struct Gone {
        title: String,
    }
    let notes = state.notes();
    let (id_ref, user) = (&id, &user);
    notes
        .transaction(|tx| async move {
            let gone: Gone = notes
                .one_in(&tx, "note_delete", json!({ "id": id_ref }))
                .await?
                .ok_or_else(|| ApiError::missing("note", id_ref))?;
            // The note is gone, so the record names it by its title.
            record(notes, &tx, user, &format!("deleted {}", gone.title), None).await
        })
        .await?;
    Ok(Json(json!({ "deleted": id })))
}

async fn pin(State(state): State<AppState>, User(user): User, Id(id): Id) -> Result<Json<Value>, ApiError> {
    let notes = state.notes();
    let (id_ref, user) = (&id, &user);
    let row = notes
        .transaction(|tx| async move {
            let row: Row = notes
                .one_in(&tx, "note_pin", json!({ "id": id_ref }))
                .await?
                .ok_or_else(|| ApiError::missing("note", id_ref))?;
            let what = if row.get("pinned") == Some(&Value::Bool(true)) { "pinned" } else { "unpinned" };
            record(notes, &tx, user, what, Some(id_ref)).await?;
            Ok(row)
        })
        .await?;
    Ok(Json(json!({ "row": row })))
}

#[derive(Deserialize)]
struct TagChange {
    add: Option<String>,
    remove: Option<String>,
}

async fn change_tags(
    State(state): State<AppState>,
    User(user): User,
    Id(id): Id,
    Body(change): Body<TagChange>,
) -> Result<Json<Value>, ApiError> {
    let add = trimmed(change.add.as_deref());
    let remove = trimmed(change.remove.as_deref());
    if add.is_empty() == remove.is_empty() {
        return Err(ApiError::invalid("give a tag to add or a tag to remove"));
    }
    let (query, tag, what) = if add.is_empty() {
        ("tag_remove", &remove, format!("untagged {remove}"))
    } else {
        ("tag_add", &add, format!("tagged {add}"))
    };
    let notes = state.notes();
    let (id_ref, what, user) = (&id, &what, &user);
    let row = notes
        .transaction(|tx| async move {
            let row: Row = notes
                .one_in(&tx, query, json!({ "id": id_ref, "tag": tag }))
                .await?
                .ok_or_else(|| ApiError::missing("note", id_ref))?;
            // The tags are part of what a note is about.
            let now: NoteText = notes
                .one_in(&tx, "note_text", json!({ "id": id_ref }))
                .await?
                .ok_or_else(|| ApiError::missing("note", id_ref))?;
            let vector = note_vector(&now.title, &now.body, &now.tags);
            notes.run_in::<Row>(&tx, "note_embedding", json!({ "id": id_ref, "embedding": vector })).await?;
            record(notes, &tx, user, what, Some(id_ref)).await?;
            Ok(row)
        })
        .await?;
    Ok(Json(json!({ "row": row })))
}

#[derive(Deserialize)]
struct ChecklistChange {
    add: Option<String>,
    /// The place of the item to tick or untick, counted from one.
    toggle: Option<Value>,
}

async fn change_checklist(
    State(state): State<AppState>,
    User(user): User,
    Id(id): Id,
    Body(change): Body<ChecklistChange>,
) -> Result<Json<Value>, ApiError> {
    let add = trimmed(change.add.as_deref());
    let toggle = change.toggle.filter(|place| !place.is_null());
    if add.is_empty() != toggle.is_some() {
        return Err(ApiError::invalid("give an item to add or the place of one to toggle"));
    }
    let (query, params, what) = match &toggle {
        Some(place) => {
            ("checklist_toggle", json!({ "id": id, "place": whole_json(place, 0, 1, 10_000) }), "ticked an item")
        }
        None => ("checklist_add", json!({ "id": id, "text": add }), "added an item"),
    };
    let notes = state.notes();
    let (id_ref, params, user) = (&id, &params, &user);
    let row = notes
        .transaction(|tx| async move {
            let row: Row = notes
                .one_in(&tx, query, params.clone())
                .await?
                .ok_or_else(|| ApiError::missing("note", id_ref))?;
            record(notes, &tx, user, what, Some(id_ref)).await?;
            Ok(row)
        })
        .await?;
    Ok(Json(json!({ "row": row })))
}

#[derive(Deserialize)]
struct GraphParams {
    depth: Option<String>,
}

async fn graph(
    State(state): State<AppState>,
    Id(id): Id,
    Params(params): Params<GraphParams>,
) -> Result<Json<Value>, ApiError> {
    let notes = state.notes();
    whole_note(notes, &id).await?;
    let depth = whole(params.depth.as_deref(), 3, 1, 10);
    let rows: Vec<Row> = notes.run("note_graph", json!({ "id": id, "depth": depth })).await?;
    Ok(Json(json!({ "rows": rows })))
}
