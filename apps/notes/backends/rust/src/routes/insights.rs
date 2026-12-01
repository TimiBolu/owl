//! Reads over the whole database: the people, the tags, the insights and
//! what has happened lately.

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use owl_client::Row;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::error::ApiError;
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
    let rows: Vec<Row> = state.notes().run("users", json!({})).await?;
    Ok(Json(json!({ "rows": rows })))
}

async fn tags(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let rows: Vec<Row> = state.notes().run("tags", json!({})).await?;
    Ok(Json(json!({ "rows": rows })))
}

/// Each insight is the query `stats_<name>`.
const INSIGHTS: [&str; 11] = [
    "notebooks", "months", "authors", "longest", "shared_tags", "themes", "todos", "progress", "attention", "sizes",
    "owners",
];

async fn stats(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let mut insights = Map::new();
    for name in INSIGHTS {
        let rows: Vec<Row> = state.notes().run(&format!("stats_{name}"), json!({})).await?;
        insights.insert(name.to_string(), json!(rows));
    }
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
    let rows: Vec<Row> = state.notes().run("activity_feed", json!({ "limit": limit })).await?;
    Ok(Json(json!({ "rows": rows })))
}
