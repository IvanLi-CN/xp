//! Peer fan-out helpers for the TCP connection history routes.
//!
//! The serving node forwards the caller's whole filter set to the target's internal local route
//! and passes the target payload through untouched, so neither filters nor the selected wire
//! shape can be lost on the hop.

use axum::{http::header, response::Response};

use super::{
    ApiError,
    tcp_connections::{HistoryWindow, TcpConnectionUsageQuery},
};

fn encode_query_value(value: &str) -> String {
    use std::fmt::Write as _;

    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(char::from(byte));
            }
            _ => {
                let _ = write!(encoded, "%{byte:02X}");
            }
        }
    }
    encoded
}

/// Internal local path carrying every caller parameter.
pub(super) fn peer_local_query(
    window: HistoryWindow,
    query: &TcpConnectionUsageQuery,
    subjects_limit: usize,
    compact: bool,
) -> String {
    let mut pairs = vec![
        ("window".to_string(), window.as_str().to_string()),
        ("subjects_limit".to_string(), subjects_limit.to_string()),
    ];
    if let Some(value) = query.resolution.as_deref() {
        pairs.push(("resolution".to_string(), value.to_string()));
    }
    for class in &query.class {
        pairs.push(("class".to_string(), class.clone()));
    }
    for endpoint in &query.endpoint_id {
        pairs.push(("endpoint_id".to_string(), endpoint.clone()));
    }
    if compact {
        pairs.push(("series".to_string(), "compact".to_string()));
    }
    let mut path = String::from("/api/admin/_internal/nodes/tcp-connections/local?");
    for (index, (key, value)) in pairs.iter().enumerate() {
        if index > 0 {
            path.push('&');
        }
        path.push_str(key);
        path.push('=');
        path.push_str(&encode_query_value(value));
    }
    path
}

/// Streams the target payload through without decoding or re-serializing it.
pub(super) fn forward_peer_payload(response: reqwest::Response) -> Result<Response, ApiError> {
    let status = response.status();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .cloned();
    let mut builder = Response::builder().status(status.as_u16());
    let content_type =
        content_type.and_then(|value| header::HeaderValue::from_bytes(value.as_bytes()).ok());
    if let Some(content_type) = content_type {
        builder = builder.header(header::CONTENT_TYPE, content_type);
    }
    builder
        .body(axum::body::Body::from_stream(response.bytes_stream()))
        .map_err(|error| ApiError::internal(error.to_string()))
}
