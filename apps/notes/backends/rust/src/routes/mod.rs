//! The routes, grouped by what they are about. They are the same in all
//! four backends; `apps/notes/README.md` lists them.

mod console;
mod insights;
mod links;
mod notebooks;
mod notes;
mod search;
mod system;

use axum::http::{header, HeaderName, Method};
use axum::Router;
use tower_http::cors::{Any, CorsLayer};

use crate::state::AppState;
use crate::static_files;

pub fn router(state: AppState) -> Router {
    Router::new()
        .merge(system::routes())
        .merge(notebooks::routes())
        .merge(notes::routes())
        .merge(links::routes())
        .merge(search::routes())
        .merge(insights::routes())
        .merge(console::routes())
        // axum would answer these two in plain text, with 405 for the
        // second. Here both are the app's 404.
        .fallback(static_files::page_or_nothing)
        .method_not_allowed_fallback(static_files::no_such_method)
        .layer(cors())
        .with_state(state)
}

/// The page may be served from elsewhere, as it is while it is being
/// worked on.
fn cors() -> CorsLayer {
    CorsLayer::new()
        .allow_origin(Any)
        .allow_methods([Method::GET, Method::POST, Method::PUT, Method::DELETE, Method::OPTIONS])
        .allow_headers([header::CONTENT_TYPE, HeaderName::from_static("x-user")])
}
