//! What a handler takes from a request. Each of these stands in for one of
//! axum's own extractors so that a request it turns away is refused in the
//! app's error shape, not axum's plain text.

use axum::async_trait;
use axum::body::Bytes;
use axum::extract::rejection::{BytesRejection, PathRejection, QueryRejection};
use axum::extract::{FromRequest, FromRequestParts, Path, Query, Request};
use axum::http::request::Parts;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use crate::error::ApiError;

/// The request's body as `T`. No body is an empty object. The content type
/// is not looked at.
pub struct Body<T>(pub T);

#[async_trait]
impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for Body<T> {
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &S) -> Result<Self, ApiError> {
        let raw = Bytes::from_request(request, state)
            .await
            .map_err(|rejection: BytesRejection| ApiError::new(rejection.status(), "invalid_request", rejection.body_text()))?;
        let fields: Map<String, Value> = if raw.is_empty() {
            Map::new()
        } else {
            serde_json::from_slice(&raw).map_err(|_| ApiError::invalid("the body is not a JSON object"))?
        };
        serde_json::from_value(Value::Object(fields))
            .map(Body)
            .map_err(|error| ApiError::invalid(format!("the body is not as expected: {error}")))
    }
}

/// The values after the `?` as `T`, a struct of optional text. Of a name
/// given twice, the last is taken.
pub struct Params<T>(pub T);

#[async_trait]
impl<S: Send + Sync, T: DeserializeOwned> FromRequestParts<S> for Params<T> {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, ApiError> {
        let Query(pairs) = Query::<Vec<(String, String)>>::from_request_parts(parts, state)
            .await
            .map_err(|rejection: QueryRejection| ApiError::invalid(rejection.body_text()))?;
        let fields: Map<String, Value> = pairs.into_iter().map(|(name, value)| (name, Value::String(value))).collect();
        serde_json::from_value(Value::Object(fields)).map(Params).map_err(|error| ApiError::invalid(error.to_string()))
    }
}

/// The id in the path.
pub struct Id(pub String);

#[async_trait]
impl<S: Send + Sync> FromRequestParts<S> for Id {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, ApiError> {
        let Path(id) = Path::<String>::from_request_parts(parts, state)
            .await
            .map_err(|rejection: PathRejection| ApiError::invalid(rejection.body_text()))?;
        Ok(Id(id))
    }
}

/// The person acting: the `X-User` header, `ada` if absent.
pub struct User(pub String);

#[async_trait]
impl<S: Send + Sync> FromRequestParts<S> for User {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, ApiError> {
        let named = parts.headers.get("x-user").and_then(|value| value.to_str().ok()).filter(|name| !name.is_empty());
        Ok(User(named.unwrap_or("ada").to_string()))
    }
}
