//! Small shared HTTP client helpers for provider-facing clients.
//!
//! This keeps transport construction in one place (timeouts, connect
//! timeouts, bearer auth) while leaving domain-specific error mapping in
//! each caller.

use std::time::Duration;

/// Build a reqwest client with explicit timeouts.
pub fn build_client(
    timeout: Duration,
    connect_timeout: Option<Duration>,
) -> Result<reqwest::Client, reqwest::Error> {
    let mut b = reqwest::Client::builder().timeout(timeout);
    if let Some(ct) = connect_timeout {
        b = b.connect_timeout(ct);
    }
    b.build()
}

/// Apply an optional bearer token to a request builder.
pub fn with_bearer(req: reqwest::RequestBuilder, api_key: Option<&str>) -> reqwest::RequestBuilder {
    if let Some(key) = api_key.filter(|k| !k.is_empty()) {
        req.bearer_auth(key)
    } else {
        req
    }
}
