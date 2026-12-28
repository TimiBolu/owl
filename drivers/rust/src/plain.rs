//! Requests to a server on plain HTTP, sent with `hyper`'s own client.
//!
//! `reqwest` sits on the same client and adds redirects, proxies, TLS and a
//! general request builder, which cost about a third of the CPU a small
//! request takes. A server on a private network needs none of them. Whatever
//! does is left to `reqwest`: an https address, a proxy named by the
//! environment, a redirect, or a client the application made itself.

use std::error::Error as _;
use std::time::Duration;

use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioExecutor, TokioTimer};
use reqwest::{Method, StatusCode};

use crate::Error;

#[derive(Debug)]
pub(crate) struct Plain {
    client: hyper_util::client::legacy::Client<HttpConnector, Full<Bytes>>,
    timeout: Duration,
}

/// An answer's status and body.
pub(crate) type Answered = (StatusCode, Bytes);

impl Plain {
    /// None when the environment names a proxy, which only `reqwest` reads.
    pub(crate) fn new(timeout: Duration) -> Option<Plain> {
        let proxied = ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"]
            .iter()
            .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()));
        if proxied {
            return None;
        }
        // As `reqwest` sets its connections.
        let mut connector = HttpConnector::new();
        connector.set_nodelay(true);
        connector.set_connect_timeout(Some(Duration::from_secs(5)));
        connector.set_keepalive(Some(Duration::from_secs(15)));
        connector.set_keepalive_interval(Some(Duration::from_secs(15)));
        connector.set_keepalive_retries(Some(3));
        let client = hyper_util::client::legacy::Client::builder(TokioExecutor::new())
            .pool_timer(TokioTimer::new())
            .pool_idle_timeout(Duration::from_secs(90))
            .build(connector);
        Some(Plain { client, timeout })
    }

    /// The request for `url`, if it is one to send from here.
    pub(crate) fn request(
        &self,
        method: &Method,
        url: &str,
        token: Option<&str>,
        key: Option<&str>,
        body: Option<Bytes>,
    ) -> Option<hyper::Request<Full<Bytes>>> {
        // A name and password in the address are `reqwest`'s to send.
        let uri: hyper::Uri = url.parse().ok()?;
        if uri.scheme_str() != Some("http") || uri.authority()?.as_str().contains('@') {
            return None;
        }
        let mut request = hyper::Request::builder().method(method.clone()).uri(uri);
        if let Some(token) = token {
            request = request.header(hyper::header::AUTHORIZATION, format!("Bearer {token}"));
        }
        if let Some(key) = key {
            request = request.header("Idempotency-Key", key);
        }
        if body.is_some() {
            request = request.header(hyper::header::CONTENT_TYPE, "application/json");
        }
        // A token that cannot be a header is for `reqwest` to refuse.
        request.body(Full::new(body.unwrap_or_default())).ok()
    }

    /// Send it and read the whole answer, within the timeout.
    pub(crate) async fn send(&self, place: &str, request: hyper::Request<Full<Bytes>>) -> Result<Answered, Error> {
        let exchange = async {
            let response = self
                .client
                .request(request)
                .await
                .map_err(|error| unreachable(place, "error sending request", &error.to_string(), error.source()))?;
            let status = response.status();
            let body = response
                .into_body()
                .collect()
                .await
                .map_err(|error| unreachable(place, "error reading the answer", &error.to_string(), error.source()))?;
            Ok((status, body.to_bytes()))
        };
        tokio::time::timeout(self.timeout, exchange)
            .await
            .unwrap_or_else(|_| Err(unreachable(place, "error sending request", "operation timed out", None)))
    }
}

fn unreachable(place: &str, doing: &str, what: &str, mut cause: Option<&(dyn std::error::Error + 'static)>) -> Error {
    let mut reason = format!("{doing}: {what}");
    while let Some(inner) = cause {
        reason.push_str(": ");
        reason.push_str(&inner.to_string());
        cause = inner.source();
    }
    Error::Unreachable { url: place.to_string(), reason }
}
