//! Fixed-template Prometheus HTTP API client for history BFF queries.
//!
//! The client is node-local configuration: XP never discovers or assumes where Prometheus runs.
//! Only bounded `query_range` calls with an explicit window, step and point budget are exposed to
//! the BFF; browsers never supply raw PromQL.

use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    sync::Mutex,
    time::{Duration, Instant},
};

use reqwest::Url;
use serde::Deserialize;
use tokio::sync::Semaphore;

use crate::config::Config;

pub const PROMETHEUS_UNAVAILABLE_CODE: &str = "prometheus_unavailable";
pub const PROMETHEUS_QUERY_REJECTED_CODE: &str = "prometheus_query_rejected";
pub const MAX_QUERY_POINTS: usize = 2_000;
const MAX_SUCCESS_BODY_BYTES: usize = 8 * 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 1_024;

#[derive(Debug, Clone, PartialEq)]
pub struct MatrixSeries {
    pub labels: BTreeMap<String, String>,
    pub values: Vec<(f64, f64)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrometheusQueryError {
    InvalidRequest(String),
    Unavailable(String),
    Rejected(String),
    InvalidResponse(String),
}

impl fmt::Display for PrometheusQueryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRequest(message)
            | Self::Unavailable(message)
            | Self::Rejected(message)
            | Self::InvalidResponse(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for PrometheusQueryError {}

#[derive(Debug, Clone)]
struct CachedQuery {
    at: Instant,
    series: Vec<MatrixSeries>,
}

#[derive(Clone)]
pub struct PrometheusQueryClient {
    http: reqwest::Client,
    endpoint: String,
    token: Option<String>,
    timeout: Duration,
    max_window_seconds: i64,
    cache_ttl: Duration,
    gate: std::sync::Arc<Semaphore>,
    cache: std::sync::Arc<Mutex<HashMap<String, CachedQuery>>>,
}

impl PrometheusQueryClient {
    pub fn from_config(config: &Config) -> Result<Option<Self>, String> {
        let raw = config.prometheus_query_url.trim();
        if raw.is_empty() {
            return Ok(None);
        }
        let url =
            Url::parse(raw).map_err(|error| format!("invalid Prometheus query URL: {error}"))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err("Prometheus query URL must use http or https".to_string());
        }
        if url.query().is_some() || url.fragment().is_some() {
            return Err("Prometheus query URL must not contain query or fragment".to_string());
        }
        let endpoint = format!("{}/api/v1/query_range", raw.trim_end_matches('/'));
        let timeout = Duration::from_secs(config.prometheus_query_timeout_secs.clamp(1, 60));
        let max_window_seconds = i64::try_from(config.prometheus_query_max_window_days)
            .unwrap_or(90)
            .clamp(1, 730)
            .saturating_mul(24 * 60 * 60);
        let cache_ttl = Duration::from_secs(config.prometheus_query_cache_secs.min(300));
        let max_concurrency = config.prometheus_query_max_concurrency.clamp(1, 32) as usize;
        let token = (!config.prometheus_query_token.trim().is_empty())
            .then(|| config.prometheus_query_token.trim().to_string());
        let http = reqwest::Client::builder()
            .user_agent(format!("xp/{}", crate::version::VERSION))
            .build()
            .map_err(|error| format!("build Prometheus query client: {error}"))?;
        Ok(Some(Self {
            http,
            endpoint,
            token,
            timeout,
            max_window_seconds,
            cache_ttl,
            gate: std::sync::Arc::new(Semaphore::new(max_concurrency)),
            cache: std::sync::Arc::new(Mutex::new(HashMap::new())),
        }))
    }

    pub fn max_window_seconds(&self) -> i64 {
        self.max_window_seconds
    }

    pub async fn query_range(
        &self,
        promql: &str,
        start: i64,
        end: i64,
        step: u64,
    ) -> Result<Vec<MatrixSeries>, PrometheusQueryError> {
        if start < 0 || end < start {
            return Err(PrometheusQueryError::InvalidRequest(
                "query window must have 0 <= start <= end".to_string(),
            ));
        }
        if end.saturating_sub(start) > self.max_window_seconds {
            return Err(PrometheusQueryError::InvalidRequest(
                "query window exceeds configured maximum".to_string(),
            ));
        }
        if step == 0 {
            return Err(PrometheusQueryError::InvalidRequest(
                "query step must be positive".to_string(),
            ));
        }
        let points = (end.saturating_sub(start) as u64 / step).saturating_add(1);
        if points > MAX_QUERY_POINTS as u64 {
            return Err(PrometheusQueryError::InvalidRequest(format!(
                "query exceeds {MAX_QUERY_POINTS} points"
            )));
        }
        let cache_key = format!("{promql}|{start}|{end}|{step}");
        if let Some(series) = self.cached(&cache_key) {
            return Ok(series);
        }
        let deadline = tokio::time::Instant::now() + self.timeout;
        let permit = tokio::time::timeout_at(deadline, self.gate.acquire())
            .await
            .map_err(|_| {
                PrometheusQueryError::Unavailable(
                    "Prometheus query concurrency gate timed out".to_string(),
                )
            })?
            .map_err(|_| {
                PrometheusQueryError::Unavailable("Prometheus query gate is closed".to_string())
            })?;
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(PrometheusQueryError::Unavailable(
                "Prometheus query timed out before request".to_string(),
            ));
        }
        let mut request = self.http.get(&self.endpoint).timeout(remaining).query(&[
            ("query", promql.to_string()),
            ("start", start.to_string()),
            ("end", end.to_string()),
            ("step", step.to_string()),
        ]);
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }
        let response = request.send().await.map_err(|error| {
            PrometheusQueryError::Unavailable(format!("Prometheus query failed: {error}"))
        })?;
        let status = response.status();
        if !status.is_success() {
            let detail = read_limited_body(response, MAX_ERROR_BODY_BYTES)
                .await
                .map(|bytes| {
                    String::from_utf8_lossy(&bytes)
                        .chars()
                        .take(256)
                        .collect::<String>()
                })
                .unwrap_or_default();
            let message = format!("Prometheus returned HTTP {status}: {detail}");
            return if is_unavailable_status(status) {
                Err(PrometheusQueryError::Unavailable(message))
            } else {
                Err(PrometheusQueryError::Rejected(message))
            };
        }
        let body = read_limited_body(response, MAX_SUCCESS_BODY_BYTES)
            .await
            .map_err(PrometheusQueryError::InvalidResponse)?;
        let body = String::from_utf8_lossy(&body);
        let parsed = parse_query_range_response(&body)?;
        drop(permit);
        self.remember(cache_key, parsed.clone());
        Ok(parsed)
    }

    fn cached(&self, key: &str) -> Option<Vec<MatrixSeries>> {
        if self.cache_ttl.is_zero() {
            return None;
        }
        let now = Instant::now();
        let mut cache = self.cache.lock().ok()?;
        cache.retain(|_, entry| now.saturating_duration_since(entry.at) < self.cache_ttl);
        cache.get(key).map(|entry| entry.series.clone())
    }

    fn remember(&self, key: String, series: Vec<MatrixSeries>) {
        if self.cache_ttl.is_zero() {
            return;
        }
        let Ok(mut cache) = self.cache.lock() else {
            return;
        };
        if cache.len() >= 64
            && let Some(oldest) = cache
                .iter()
                .min_by_key(|(_, entry)| entry.at)
                .map(|(key, _)| key.clone())
        {
            cache.remove(&oldest);
        }
        cache.insert(
            key,
            CachedQuery {
                at: Instant::now(),
                series,
            },
        );
    }
}

fn is_unavailable_status(status: reqwest::StatusCode) -> bool {
    status.is_server_error()
        || status == reqwest::StatusCode::REQUEST_TIMEOUT
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
}

async fn read_limited_body(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, String> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(format!("Prometheus response exceeds {limit} bytes"));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| format!("read Prometheus response: {error}"))?
    {
        if body.len().saturating_add(chunk.len()) > limit {
            return Err(format!("Prometheus response exceeds {limit} bytes"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[derive(Debug, Deserialize)]
struct ApiEnvelope {
    status: String,
    #[serde(default)]
    data: Option<MatrixData>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct MatrixData {
    #[serde(default, rename = "resultType", alias = "result_type")]
    result_type: String,
    #[serde(default)]
    result: Vec<RawSeries>,
}

#[derive(Debug, Deserialize)]
struct RawSeries {
    #[serde(default)]
    metric: BTreeMap<String, String>,
    #[serde(default)]
    values: Vec<(f64, String)>,
}

fn parse_query_range_response(body: &str) -> Result<Vec<MatrixSeries>, PrometheusQueryError> {
    let envelope: ApiEnvelope = serde_json::from_str(body).map_err(|error| {
        PrometheusQueryError::InvalidResponse(format!("decode Prometheus response: {error}"))
    })?;
    if envelope.status != "success" {
        return Err(PrometheusQueryError::Rejected(
            envelope
                .error
                .unwrap_or_else(|| format!("Prometheus status is {}", envelope.status)),
        ));
    }
    let data = envelope.data.ok_or_else(|| {
        PrometheusQueryError::InvalidResponse("Prometheus response has no data".to_string())
    })?;
    if data.result_type != "matrix" {
        return Err(PrometheusQueryError::InvalidResponse(format!(
            "expected matrix result, got {}",
            data.result_type
        )));
    }
    let mut series = Vec::with_capacity(data.result.len());
    for raw in data.result {
        let mut values = Vec::with_capacity(raw.values.len());
        for (timestamp, value) in raw.values {
            let value = value.parse::<f64>().map_err(|error| {
                PrometheusQueryError::InvalidResponse(format!(
                    "invalid Prometheus sample value: {error}"
                ))
            })?;
            values.push((timestamp, value));
        }
        series.push(MatrixSeries {
            labels: raw.metric,
            values,
        });
    }
    Ok(series)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_matrix_response() {
        let body = concat!(
            r#"{"status":"success","data":{"resultType":"matrix","result":["#,
            r#"{"metric":{"metric":"domain.cpu_busy_percent","stat":"last"},"#,
            r#""values":[[1765000000,"12.5"],[1765000060,"13"]]}]}}"#
        );
        let series = parse_query_range_response(body).unwrap();
        assert_eq!(series.len(), 1);
        assert_eq!(series[0].labels["metric"], "domain.cpu_busy_percent");
        assert_eq!(
            series[0].values,
            vec![(1765000000.0, 12.5), (1765000060.0, 13.0)]
        );
    }

    #[test]
    fn rejects_error_envelope() {
        let body = r#"{"status":"error","errorType":"bad_data","error":"invalid query"}"#;
        assert!(matches!(
            parse_query_range_response(body),
            Err(PrometheusQueryError::Rejected(_))
        ));
    }

    #[test]
    fn server_and_timeout_statuses_are_unavailable() {
        assert!(is_unavailable_status(
            reqwest::StatusCode::SERVICE_UNAVAILABLE
        ));
        assert!(is_unavailable_status(
            reqwest::StatusCode::TOO_MANY_REQUESTS
        ));
        assert!(is_unavailable_status(reqwest::StatusCode::REQUEST_TIMEOUT));
        assert!(!is_unavailable_status(reqwest::StatusCode::BAD_REQUEST));
    }

    #[tokio::test]
    async fn bounded_body_reader_rejects_oversized_responses() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string("1234567890"))
            .mount(&server)
            .await;
        let response = reqwest::get(server.uri()).await.unwrap();
        assert!(read_limited_body(response, 4).await.is_err());
    }
}
