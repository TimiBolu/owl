use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

/// A refusal on its way to the client: `{"error": {code, message, problem?}}`
/// with a status.
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    code: String,
    message: String,
    problem: Option<Box<Value>>,
}

impl ApiError {
    pub fn new(status: StatusCode, code: &str, message: impl Into<String>) -> Self {
        ApiError { status, code: code.to_string(), message: message.into(), problem: None }
    }

    /// The request is not one this backend takes.
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid_request", message)
    }

    /// Nothing has that id. `what` is the kind of thing: a note, a link.
    pub fn missing(what: &str, id: &str) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", format!("no {what} has the id {id}"))
    }

    /// How the failure of a query that gives one row is answered: no row
    /// means nothing has that id, and anything else is Owl's own failure.
    pub fn or_missing<'a>(what: &'a str, id: &'a str) -> impl FnOnce(owl_client::Error) -> ApiError + 'a {
        move |error| match error {
            owl_client::Error::NoRow => Self::missing(what, id),
            other => other.into(),
        }
    }

    /// No route or file is there. `place` is the path, with the method
    /// before it for a route.
    pub fn nothing_at(place: &str) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", format!("there is nothing at {place}"))
    }

    /// Something of the backend's own went wrong.
    pub fn internal(error: impl std::fmt::Display) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", error.to_string())
    }
}

/// The row of a query that gives one, or none where Owl had no row to give.
pub fn found<T>(answer: Result<T, owl_client::Error>) -> Result<Option<T>, ApiError> {
    match answer {
        Ok(row) => Ok(Some(row)),
        Err(owl_client::Error::NoRow) => Ok(None),
        Err(other) => Err(other.into()),
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut error = json!({ "code": self.code, "message": self.message });
        if let Some(problem) = self.problem {
            error["problem"] = *problem;
        }
        (self.status, Json(json!({ "error": error }))).into_response()
    }
}

impl From<owl_client::Error> for ApiError {
    fn from(error: owl_client::Error) -> Self {
        match error {
            // Owl's refusal is passed on with Owl's status and words.
            owl_client::Error::Server { status, code, message, problem } => ApiError {
                status: StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
                code,
                message,
                problem,
            },
            unreachable @ owl_client::Error::Unreachable { .. } => {
                Self::new(StatusCode::BAD_GATEWAY, "owl_unreachable", unreachable.to_string())
            }
            other => Self::internal(other),
        }
    }
}
