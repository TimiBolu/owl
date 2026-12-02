use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{delete, post};
use axum::{Json, Router};
use owl_client::Row;
use serde::Deserialize;
use serde_json::{json, Value};

use super::notes::record;
use crate::error::ApiError;
use crate::extract::{Body, Id, User};
use crate::ids::new_id;
use crate::input::trimmed;
use crate::notesdb::{self, LinkDeleteParams, LinkInsertParams};
use crate::state::AppState;

pub fn routes() -> Router<AppState> {
    Router::new().route("/api/links", post(create)).route("/api/links/:id", delete(remove))
}

#[derive(Deserialize)]
struct NewLink {
    source: Option<String>,
    target: Option<String>,
    kind: Option<String>,
}

async fn create(
    State(state): State<AppState>,
    User(user): User,
    Body(new): Body<NewLink>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let source = trimmed(new.source.as_deref());
    let target = trimmed(new.target.as_deref());
    let mut kind = trimmed(new.kind.as_deref());
    if kind.is_empty() {
        kind = "see also".to_string();
    }
    if source.is_empty() || target.is_empty() || source == target {
        return Err(ApiError::invalid("a link runs from one note to another"));
    }
    let link = LinkInsertParams { id: new_id("l"), source, target, kind };
    let (link, user) = (&link, &user);
    state
        .notes()
        .transaction(|tx| async move {
            notesdb::link_insert(&tx, link).await?;
            record(&tx, user, &format!("linked to {}", link.target), Some(&link.source)).await
        })
        .await?;
    Ok((StatusCode::CREATED, Json(json!({ "row": { "id": link.id } }))))
}

async fn remove(State(state): State<AppState>, Id(id): Id) -> Result<Json<Value>, ApiError> {
    notesdb::link_delete_as::<Row>(state.notes().owl(), &LinkDeleteParams { id: id.clone() })
        .await
        .map_err(ApiError::or_missing("link", &id))?;
    Ok(Json(json!({ "deleted": id })))
}
