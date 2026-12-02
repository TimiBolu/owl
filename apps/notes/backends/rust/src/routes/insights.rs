//! Reads over the whole database: the people, the tags, the insights and
//! what has happened lately.

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use owl_client::Row;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::error::ApiError;
use crate::notesdb;
use crate::extract::Params;
use crate::input::whole;
use crate::state::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/users", get(users))
        .route("/api/tags", get(tags))
        .route("/api/stats", get(stats))
        .route("/api/activity", get(activity))
}

async fn users(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let rows: Vec<Row> = notesdb::users_as(state.notes().owl()).await?;
    Ok(Json(json!({ "rows": rows })))
}

async fn tags(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let rows: Vec<Row> = notesdb::tags_as(state.notes().owl()).await?;
    Ok(Json(json!({ "rows": rows })))
}

/// Each insight is the query `stats_<name>`, and they are answered in this
/// order.
async fn stats(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let db = state.notes().owl();
    let mut insights = Map::new();
    let mut put = |name: &str, rows: Vec<Row>| insights.insert(name.to_string(), json!(rows));
    put("notebooks", notesdb::stats_notebooks_as(db).await?);
    put("months", notesdb::stats_months_as(db).await?);
    put("authors", notesdb::stats_authors_as(db).await?);
    put("longest", notesdb::stats_longest_as(db).await?);
    put("shared_tags", notesdb::stats_shared_tags_as(db).await?);
    put("themes", notesdb::stats_themes_as(db).await?);
    put("todos", notesdb::stats_todos_as(db).await?);
    put("progress", notesdb::stats_progress_as(db).await?);
    put("attention", notesdb::stats_attention_as(db).await?);
    put("sizes", notesdb::stats_sizes_as(db).await?);
    put("owners", notesdb::stats_owners_as(db).await?);
    Ok(Json(Value::Object(insights)))
}

#[derive(Deserialize)]
struct ActivityParams {
    limit: Option<String>,
}

async fn activity(
    State(state): State<AppState>,
    Params(params): Params<ActivityParams>,
) -> Result<Json<Value>, ApiError> {
    let limit = whole(params.limit.as_deref(), 20, 1, 200);
    let rows: Vec<Row> = notesdb::activity_feed_as(state.notes().owl(), &notesdb::ActivityFeedParams { limit }).await?;
    Ok(Json(json!({ "rows": rows })))
}
