use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use owl_client::Row;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::embedding::{as_stored, embed};
use crate::error::ApiError;
use crate::extract::Params;
use crate::input::{present, trimmed, whole};
use crate::notesdb::{self, SearchAllParams, SearchInNotebookParams, SearchWordsParams};
use crate::state::AppState;

pub fn routes() -> Router<AppState> {
    Router::new().route("/api/search", get(search))
}

#[derive(Deserialize)]
struct SearchParams {
    q: Option<String>,
    k: Option<String>,
    notebook: Option<String>,
}

/// Two searches: by meaning, from the vector of what was typed, and by the
/// words themselves.
async fn search(State(state): State<AppState>, Params(params): Params<SearchParams>) -> Result<Json<Value>, ApiError> {
    let q = trimmed(params.q.as_deref());
    if q.is_empty() {
        return Err(ApiError::invalid("say what to search for"));
    }
    let k = whole(params.k.as_deref(), 5, 1, 50);
    let db = state.notes().owl();
    let meaning: Vec<Row> = match (embed(&q), present(params.notebook)) {
        // Words that carry nothing make no vector to search with.
        (None, _) => Vec::new(),
        (Some(vector), None) => {
            notesdb::search_all_as(db, &SearchAllParams { q: as_stored(vector), k }).await?
        }
        (Some(vector), Some(notebook)) => {
            let params = SearchInNotebookParams { q: as_stored(vector), k, notebook };
            notesdb::search_in_notebook_as(db, &params).await?
        }
    };
    let words: Vec<Row> =
        notesdb::search_words_as(db, &SearchWordsParams { pattern: json!(format!("%{q}%")), k }).await?;
    Ok(Json(json!({ "query": q, "meaning": meaning, "words": words })))
}
