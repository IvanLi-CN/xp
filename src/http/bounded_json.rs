use futures_util::StreamExt as _;
use serde::de::DeserializeOwned;
use std::time::Duration;

pub(super) const MAX_INTERNAL_CAPABILITY_RESPONSE_BYTES: usize = 64 * 1024;

pub(super) async fn read_bounded_internal_json<T: DeserializeOwned>(
    response: reqwest::Response,
    timeout: Duration,
) -> Result<T, String> {
    read_bounded_internal_json_with_limit(response, timeout, MAX_INTERNAL_CAPABILITY_RESPONSE_BYTES)
        .await
}

pub(super) async fn read_bounded_internal_json_with_limit<T: DeserializeOwned>(
    response: reqwest::Response,
    timeout: Duration,
    max_bytes: usize,
) -> Result<T, String> {
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes as u64)
    {
        return Err(format!("internal response exceeds {} bytes", max_bytes));
    }
    let body = tokio::time::timeout(timeout, async {
        let mut body = Vec::with_capacity(
            response.content_length().unwrap_or(0).min(max_bytes as u64) as usize,
        );
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|error| error.to_string())?;
            if body.len().saturating_add(chunk.len()) > max_bytes {
                return Err(format!("internal response exceeds {} bytes", max_bytes));
            }
            body.extend_from_slice(&chunk);
        }
        Ok::<_, String>(body)
    })
    .await
    .map_err(|_| "internal response timed out".to_string())??;
    serde_json::from_slice(&body).map_err(|error| error.to_string())
}
