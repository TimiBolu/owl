use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{delete, get};
use axum::{Json, Router};
use owl_client::Row;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::error::ApiError;
use crate::extract::{Body, Id, User};
use crate::ids::new_id;
use crate::input::trimmed;
use crate::state::AppState;

pub fn routes() -> Router<AppState> {
    Router::new().route("/api/notebooks", get(list).post(create)).route("/api/notebooks/:id", delete(remove))
}

async fn list(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let rows: Vec<Row> = state.notes().run("notebooks", json!({})).await?;
    Ok(Json(json!({ "rows": rows })))
}

#[derive(Deserialize)]
struct NewNotebook {
    name: Option<String>,
    parent: Option<String>,
}

async fn create(
    State(state): State<AppState>,
    User(user): User,
    Body(new): Body<NewNotebook>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let name = trimmed(new.name.as_deref());
    if name.is_empty() {
        return Err(ApiError::invalid("a notebook needs a name"));
    }
    let params = json!({ "id": new_id("nb"), "name": name, "owner": user, "parent": new.parent });
    let row: Option<Row> = state.notes().one("notebook_insert", params).await?;
    Ok((StatusCode::CREATED, Json(json!({ "row": row }))))
}

/// Owl refuses this while the notebook holds notes or other notebooks, and
/// its refusal is the answer.
async fn remove(State(state): State<AppState>, Id(id): Id) -> Result<Json<Value>, ApiError> {
    let gone: Option<Row> = state.notes().one("notebook_delete", json!({ "id": id })).await?;
    if gone.is_none() {
        return Err(ApiError::missing("notebook", &id));
    }
    Ok(Json(json!({ "deleted": id })))
}
