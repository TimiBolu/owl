use axum::extract::{Request, State};
use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};

use crate::error::ApiError;
use crate::state::AppState;

/// Answers whatever no route did: a file of the built page for a GET
/// outside `/api/`, and otherwise the app's own 404.
pub async fn page_or_nothing(State(state): State<AppState>, request: Request) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_string();
    if path.starts_with("/api/") {
        return ApiError::nothing_at(&format!("{method} {path}")).into_response();
    }
    if method != Method::GET && method != Method::HEAD {
        return ApiError::nothing_at(&path).into_response();
    }
    // A folder that is not there, as before the page is first built, is a
    // file not found like any other. So is a folder asked for as if it were
    // a file, which the file service would answer with a redirect.
    match state.page().try_call(request).await {
        Ok(mut found) if found.status().is_success() || found.status() == StatusCode::NOT_MODIFIED => {
            // The page is rebuilt while the server runs.
            found.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            found.into_response()
        }
        _ => ApiError::nothing_at(&path).into_response(),
    }
}

/// Answers a method that a route's path does not take.
pub async fn no_such_method(request: Request) -> ApiError {
    ApiError::nothing_at(&format!("{} {}", request.method(), request.uri().path()))
}
