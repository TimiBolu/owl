//! The console: queries a person typed. These are the only routes that
//! send Owl text that is not one of the app's named queries.

use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use owl_client::{QueryOptions, Row};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::error::ApiError;
use crate::extract::Body;
use crate::input::trimmed;
use crate::state::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/console/check", post(check))
        .route("/api/console/run", post(run))
        .route("/api/console/explain", post(explain))
}

#[derive(Deserialize)]
struct Typed {
    query: Option<String>,
}

impl Typed {
    fn text(&self) -> Result<String, ApiError> {
        let query = trimmed(self.query.as_deref());
        if query.is_empty() {
            return Err(ApiError::invalid("write a query"));
        }
        Ok(query)
    }
}

async fn check(State(state): State<AppState>, Body(typed): Body<Typed>) -> Result<Json<Value>, ApiError> {
    Ok(Json(state.notes().owl().check(&typed.text()?).await?))
}

async fn run(State(state): State<AppState>, Body(typed): Body<Typed>) -> Result<Json<Value>, ApiError> {
    read(&state, &typed.text()?).await
}

async fn explain(State(state): State<AppState>, Body(typed): Body<Typed>) -> Result<Json<Value>, ApiError> {
    let query = typed.text()?;
    read(&state, &format!("{}\n.explain()", query.trim_end().trim_end_matches(';'))).await
}

/// What a person types is only ever read, and only for so long.
async fn read(state: &AppState, query: &str) -> Result<Json<Value>, ApiError> {
    let limits = QueryOptions::new().read_only(true).max_ms(2000).max_rows(5000);
    let rows: Vec<Row> = state.notes().owl().query_with(query, (), limits).await?;
    Ok(Json(json!({ "rows": rows })))
}
