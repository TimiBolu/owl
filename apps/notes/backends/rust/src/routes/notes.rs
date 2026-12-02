//! Notes: listing, reading, and every change to one. A change and the
//! activity row that records it are one transaction.

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use owl_client::{Client, Row, Transaction};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::embedding::note_vector;
use crate::error::{found, ApiError};
use crate::extract::{Body, Id, Params, User};
use crate::ids::new_id;
use crate::input::{count_words, present, trimmed, trimmed_list, whole, whole_json};
use crate::notesdb::{
    self, ActivityInsertParams, ChecklistAddParams, ChecklistToggleParams, NoteDeleteParams, NoteEmbeddingParams,
    NoteGetParams, NoteGraphParams, NoteInsertParams, NoteInsertParamsChecklist, NotePinParams, NoteSimilarParams,
    NoteTextParams, NoteTextRow, NoteUpdateParams, NotesCountParams, NotesListParams, TagAddParams, TagRemoveParams,
};
use crate::state::AppState;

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
pub async fn record(tx: &Transaction, who: &str, what: &str, note: Option<&str>) -> Result<(), ApiError> {
    let params = ActivityInsertParams {
        id: new_id("a"),
        note: note.map(str::to_string),
        who: who.to_string(),
        what: what.to_string(),
    };
    notesdb::activity_insert(tx, &params).await?;
    Ok(())
}

/// The whole of a note as the page shows it: the row as Owl wrote it.
async fn whole_note(db: &Client, id: &str) -> Result<Row, ApiError> {
    notesdb::note_get_as(db, &NoteGetParams { id: id.to_string() }).await.map_err(ApiError::or_missing("note", id))
}

/// What a note's vector is made from, read inside the transaction that
/// will write the vector.
async fn note_text(tx: &Transaction, id: &str) -> Result<NoteTextRow, ApiError> {
    notesdb::note_text(tx, &NoteTextParams { id: id.to_string() }).await.map_err(ApiError::or_missing("note", id))
}

/// A vector as a query takes one. Owl keeps a vector's numbers as `f32`,
/// which is what the generated parameter is.
fn as_stored(vector: Option<Vec<f64>>) -> Option<Vec<f32>> {
    vector.map(|vector| vector.into_iter().map(|number| number as f32).collect())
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
    let filters = NotesCountParams {
        notebook: present(params.notebook),
        tag: present(params.tag),
        author: present(params.author),
        pinned: present(params.pinned).map(|pinned| pinned == "true"),
    };
    let page = NotesListParams {
        notebook: filters.notebook.clone(),
        tag: filters.tag.clone(),
        author: filters.author.clone(),
        pinned: filters.pinned,
        offset,
        limit,
    };
    let db = state.notes().owl();
    let rows: Vec<Row> = notesdb::notes_list_as(db, &page).await?;
    let total = found(notesdb::notes_count(db, &filters).await)?.map(|counted| counted.count);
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
    let checklist =
        trimmed_list(new.checklist).into_iter().map(|text| NoteInsertParamsChecklist { text, done: false }).collect();
    let note = NoteInsertParams {
        id: new_id("n"),
        words: count_words(&body) as i64,
        embedding: as_stored(note_vector(&title, &body, &tags)),
        title,
        body,
        notebook,
        author: user,
        tags,
        checklist,
    };
    let notes = state.notes();
    let note = &note;
    notes
        .transaction(|tx| async move {
            notesdb::note_insert(&tx, note).await?;
            record(&tx, &note.author, "created", Some(&note.id)).await
        })
        .await?;
    Ok((StatusCode::CREATED, Json(json!({ "row": whole_note(notes.owl(), &note.id).await? }))))
}

async fn read(State(state): State<AppState>, Id(id): Id) -> Result<Json<Value>, ApiError> {
    let db = state.notes().owl();
    let row = whole_note(db, &id).await?;
    // A note with no words to speak of has no vector, and nothing is like
    // it. Owl would refuse a search by a vector that is not there.
    let mut similar = json!([]);
    if row.get("has_vector") == Some(&Value::Bool(true)) {
        let like: Option<Row> = found(notesdb::note_similar_as(db, &NoteSimilarParams { id, k: json!(4) }).await)?;
        if let Some(like) = like.and_then(|mut like| like.remove("similar")) {
            similar = like;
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
            let now = note_text(&tx, id_ref).await?;
            let title = title.unwrap_or(&now.title);
            let body = body.unwrap_or(&now.body);
            let update = NoteUpdateParams {
                id: id_ref.clone(),
                title: Some(title.to_string()),
                body: Some(body.to_string()),
                notebook: notebook.clone(),
                words: Some(count_words(body) as i64),
                embedding: as_stored(note_vector(title, body, &now.tags)),
            };
            notesdb::note_update(&tx, &update).await.map_err(ApiError::or_missing("note", id_ref))?;
            record(&tx, user, "edited", Some(id_ref)).await
        })
        .await?;
    Ok(Json(json!({ "row": whole_note(notes.owl(), &id).await? })))
}

async fn remove(State(state): State<AppState>, User(user): User, Id(id): Id) -> Result<Json<Value>, ApiError> {
    let (id_ref, user) = (&id, &user);
    state
        .notes()
        .transaction(|tx| async move {
            let gone = notesdb::note_delete(&tx, &NoteDeleteParams { id: id_ref.clone() })
                .await
                .map_err(ApiError::or_missing("note", id_ref))?;
            // The note is gone, so the record names it by its title.
            record(&tx, user, &format!("deleted {}", gone.title), None).await
        })
        .await?;
    Ok(Json(json!({ "deleted": id })))
}

async fn pin(State(state): State<AppState>, User(user): User, Id(id): Id) -> Result<Json<Value>, ApiError> {
    let (id_ref, user) = (&id, &user);
    let row = state
        .notes()
        .transaction(|tx| async move {
            let row: Row = notesdb::note_pin_as(&tx, &NotePinParams { id: id_ref.clone() })
                .await
                .map_err(ApiError::or_missing("note", id_ref))?;
            let what = if row.get("pinned") == Some(&Value::Bool(true)) { "pinned" } else { "unpinned" };
            record(&tx, user, what, Some(id_ref)).await?;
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
    let what = if add.is_empty() { format!("untagged {remove}") } else { format!("tagged {add}") };
    let (id_ref, add, remove, what, user) = (&id, &add, &remove, &what, &user);
    let row = state
        .notes()
        .transaction(|tx| async move {
            let changed = if add.is_empty() {
                notesdb::tag_remove_as(&tx, &TagRemoveParams { id: id_ref.clone(), tag: json!(remove) }).await
            } else {
                notesdb::tag_add_as(&tx, &TagAddParams { id: id_ref.clone(), tag: json!(add) }).await
            };
            let row: Row = changed.map_err(ApiError::or_missing("note", id_ref))?;
            // The tags are part of what a note is about.
            let now = note_text(&tx, id_ref).await?;
            let embedding = as_stored(note_vector(&now.title, &now.body, &now.tags));
            notesdb::note_embedding(&tx, &NoteEmbeddingParams { id: id_ref.clone(), embedding })
                .await
                .map_err(ApiError::or_missing("note", id_ref))?;
            record(&tx, user, what, Some(id_ref)).await?;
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
    let place = toggle.map(|place| json!(whole_json(&place, 0, 1, 10_000)));
    let what = if place.is_some() { "ticked an item" } else { "added an item" };
    let (id_ref, add, place, user) = (&id, &add, &place, &user);
    let row = state
        .notes()
        .transaction(|tx| async move {
            let changed = match place {
                Some(place) => {
                    let params = ChecklistToggleParams { id: id_ref.clone(), place: place.clone() };
                    notesdb::checklist_toggle_as(&tx, &params).await
                }
                None => {
                    notesdb::checklist_add_as(&tx, &ChecklistAddParams { id: id_ref.clone(), text: json!(add) }).await
                }
            };
            let row: Row = changed.map_err(ApiError::or_missing("note", id_ref))?;
            record(&tx, user, what, Some(id_ref)).await?;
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
    let db = state.notes().owl();
    whole_note(db, &id).await?;
    let depth = whole(params.depth.as_deref(), 3, 1, 10);
    let rows: Vec<Row> = notesdb::note_graph_as(db, &NoteGraphParams { id, depth: json!(depth) }).await?;
    Ok(Json(json!({ "rows": rows })))
}
