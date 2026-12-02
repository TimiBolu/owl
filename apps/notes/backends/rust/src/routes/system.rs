//! The backend itself and the database as a whole: health, seeding, the
//! catalogue, a backup, and the two routes that show the page what the
//! backend asks and how it embeds.

use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::embedding::{embed, note_vector};
use crate::error::{found, ApiError};
use crate::extract::Params;
use crate::input::{count_words, trimmed};
use crate::notesdb;
use crate::state::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/health", get(health))
        .route("/api/seed", post(seed))
        .route("/api/catalogue", get(catalogue))
        .route("/api/backup", post(backup))
        .route("/api/queries", get(queries))
        .route("/api/embed", get(embedding))
}

async fn health(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let owl = state.notes().owl().health().await?;
    Ok(Json(json!({ "backend": crate::BACKEND, "language": "Rust", "owl": owl })))
}

/// A note as `seed.json` holds it: the fields its vector is made from, and
/// the rest kept as they are.
#[derive(Deserialize)]
struct SeedNote {
    title: String,
    body: String,
    #[serde(default)]
    tags: Vec<String>,
}

/// Fill an empty database from `seed.json`. A database that has people in
/// it is left alone.
async fn seed(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let notes = state.notes();
    let counted = found(notesdb::seeded(notes.owl()).await)?;
    if counted.is_some_and(|row| row.count > 0) {
        return Ok(Json(json!({ "seeded": false })));
    }
    let text = tokio::fs::read_to_string(state.config().seed_file()).await.map_err(ApiError::internal)?;
    let mut seed: Map<String, Value> = serde_json::from_str(&text).map_err(ApiError::internal)?;
    for note in seed.get_mut("notes").and_then(Value::as_array_mut).into_iter().flatten() {
        let SeedNote { title, body, tags } = SeedNote::deserialize(&*note).map_err(ApiError::internal)?;
        note["words"] = json!(count_words(&body));
        note["embedding"] = json!(note_vector(&title, &body, &tags));
    }
    let mut inserted = Map::new();
    for collection in ["users", "notebooks", "notes", "links"] {
        let documents = seed.get(collection).ok_or_else(|| ApiError::internal(format!("seed.json has no {collection}")))?;
        let ids = notes.owl().insert(collection, documents).await?;
        inserted.insert(collection.to_string(), json!(ids.len()));
    }
    Ok(Json(json!({ "seeded": true, "inserted": inserted })))
}

async fn catalogue(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    Ok(Json(state.notes().owl().catalogue().await?))
}

async fn backup(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    Ok(Json(state.notes().owl().backup().await?))
}

/// The app's own queries by name, so the page can show what it asked. This
/// is the one use of `queries.oql` as text: nothing is run from it.
async fn queries(State(state): State<AppState>) -> Json<Value> {
    let mut rows: Vec<(&str, &str)> = state.notes().queries().iter().collect();
    rows.sort();
    let rows: Vec<Value> = rows.into_iter().map(|(name, query)| json!({ "name": name, "query": query })).collect();
    Json(json!({ "rows": rows }))
}

#[derive(Deserialize)]
struct EmbedParams {
    text: Option<String>,
}

async fn embedding(Params(params): Params<EmbedParams>) -> Json<Value> {
    Json(json!({ "vector": embed(&trimmed(params.text.as_deref())) }))
}
