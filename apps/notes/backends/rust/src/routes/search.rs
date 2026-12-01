use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use owl_client::Row;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::embedding::embed;
use crate::error::ApiError;
use crate::extract::Params;
use crate::input::{present, trimmed, whole};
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
    let notes = state.notes();
    let meaning: Vec<Row> = match (embed(&q), present(params.notebook)) {
        // Words that carry nothing make no vector to search with.
        (None, _) => Vec::new(),
        (Some(vector), None) => notes.run("search_all", json!({ "q": vector, "k": k })).await?,
        (Some(vector), Some(notebook)) => {
            notes.run("search_in_notebook", json!({ "q": vector, "k": k, "notebook": notebook })).await?
        }
    };
    let words: Vec<Row> = notes.run("search_words", json!({ "pattern": format!("%{q}%"), "k": k })).await?;
    Ok(Json(json!({ "query": q, "meaning": meaning, "words": words })))
}
