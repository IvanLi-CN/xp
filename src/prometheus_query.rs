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
const MAX_CACHE_ENTRIES: usize = 64;
const MAX_CACHE_BYTES: usize = 32 * 1024 * 1024;
const MAX_RESPONSE_POINTS: usize = MAX_QUERY_POINTS * 64;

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
    fetched_at: Instant,
    series: Vec<MatrixSeries>,
    bytes: usize,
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
        let token = (!config.prometheus_query_token.trim().is_empty())
            .then(|| config.prometheus_query_token.trim().to_string());
        if raw.is_empty() {
            if token.is_some() {
                return Err("Prometheus query token requires a query URL".to_string());
            }
            return Ok(None);
        }
        let url =
            Url::parse(raw).map_err(|error| format!("invalid Prometheus query URL: {error}"))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err("Prometheus query URL must use http or https".to_string());
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err("Prometheus query URL must not contain userinfo".to_string());
        }
        if token.is_some()
            && url.scheme() == "http"
            && !url.host_str().is_some_and(is_loopback_host)
        {
            return Err(
                "Prometheus query URL must use https when a query token is configured".to_string(),
            );
        }
        if url.query().is_some() || url.fragment().is_some() {
            return Err("Prometheus query URL must not contain query or fragment".to_string());
        }
        let endpoint = format!("{}/api/v1/query_range", raw.trim_end_matches('/'));
        let timeout = Duration::from_secs(config.prometheus_query_timeout_secs.clamp(1, 10));
        let max_window_seconds = i64::try_from(config.prometheus_query_max_window_days)
            .unwrap_or(90)
            .clamp(1, 730)
            .saturating_mul(24 * 60 * 60);
        let cache_ttl = Duration::from_secs(config.prometheus_query_cache_secs.min(10));
        let max_concurrency = config.prometheus_query_max_concurrency.clamp(1, 4) as usize;
        let http = reqwest::Client::builder()
            .user_agent(format!("xp/{}", crate::version::VERSION))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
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
            let detail = match read_limited_body(response, MAX_ERROR_BODY_BYTES).await {
                Ok(bytes) => String::from_utf8_lossy(&bytes)
                    .chars()
                    .take(256)
                    .collect::<String>(),
                Err(BodyReadError::Transport(message)) => {
                    return Err(PrometheusQueryError::Unavailable(format!(
                        "Prometheus returned HTTP {status}: {message}"
                    )));
                }
                Err(BodyReadError::TooLarge(_)) => String::new(),
            };
            let message = format!("Prometheus returned HTTP {status}: {detail}");
            return if is_unavailable_status(status) {
                Err(PrometheusQueryError::Unavailable(message))
            } else {
                Err(PrometheusQueryError::Rejected(message))
            };
        }
        let body = read_limited_body(response, MAX_SUCCESS_BODY_BYTES)
            .await
            .map_err(|error| match error {
                BodyReadError::TooLarge(message) => PrometheusQueryError::InvalidResponse(message),
                BodyReadError::Transport(message) => PrometheusQueryError::Unavailable(message),
            })?;
        let parsed = parse_query_range_bytes(&body)?;
        drop(permit);
        self.remember(cache_key, &parsed);
        Ok(parsed)
    }

    fn cached(&self, key: &str) -> Option<Vec<MatrixSeries>> {
        if self.cache_ttl.is_zero() {
            return None;
        }
        let now = Instant::now();
        let mut cache = self.cache.lock().ok()?;
        cache.retain(|_, entry| now.saturating_duration_since(entry.fetched_at) < self.cache_ttl);
        let entry = cache.get_mut(key)?;
        entry.at = now;
        Some(entry.series.clone())
    }

    fn remember(&self, key: String, series: &[MatrixSeries]) {
        self.remember_with_limits_ref(key, series, MAX_CACHE_ENTRIES, MAX_CACHE_BYTES);
    }

    #[cfg(test)]
    fn remember_with_limits(
        &self,
        key: String,
        series: Vec<MatrixSeries>,
        max_entries: usize,
        max_bytes: usize,
    ) {
        self.remember_with_limits_ref(key, &series, max_entries, max_bytes);
    }

    fn remember_with_limits_ref(
        &self,
        key: String,
        series: &[MatrixSeries],
        max_entries: usize,
        max_bytes: usize,
    ) {
        if self.cache_ttl.is_zero() {
            return;
        }
        let bytes = estimated_series_bytes(series)
            .saturating_add(key.len())
            .saturating_add(std::mem::size_of::<CachedQuery>());
        if bytes > max_bytes {
            return;
        }
        let Ok(mut cache) = self.cache.lock() else {
            return;
        };
        let mut total = cache.values().map(|entry| entry.bytes).sum::<usize>();
        if let Some(existing) = cache.remove(&key) {
            total = total.saturating_sub(existing.bytes);
        }
        while !cache.is_empty()
            && (cache.len() >= max_entries || total.saturating_add(bytes) > max_bytes)
        {
            let Some(oldest) = cache
                .iter()
                .min_by_key(|(_, entry)| entry.at)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            if let Some(removed) = cache.remove(&oldest) {
                total = total.saturating_sub(removed.bytes);
            }
        }
        cache.insert(
            key,
            CachedQuery {
                at: Instant::now(),
                fetched_at: Instant::now(),
                series: series.to_vec(),
                bytes,
            },
        );
    }
}

fn estimated_series_bytes(series: &[MatrixSeries]) -> usize {
    series.iter().fold(0usize, |total, series| {
        let labels = series
            .labels
            .iter()
            .map(|(key, value)| {
                std::mem::size_of::<String>()
                    .saturating_mul(2)
                    .saturating_add(key.len())
                    .saturating_add(value.len())
                    .saturating_add(48)
            })
            .sum::<usize>();
        total
            .saturating_add(std::mem::size_of::<MatrixSeries>())
            .saturating_add(labels)
            .saturating_add(
                series
                    .values
                    .capacity()
                    .saturating_mul(std::mem::size_of::<(f64, f64)>()),
            )
    })
}

fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn is_unavailable_status(status: reqwest::StatusCode) -> bool {
    status.is_server_error()
        || matches!(
            status,
            reqwest::StatusCode::UNAUTHORIZED
                | reqwest::StatusCode::FORBIDDEN
                | reqwest::StatusCode::NOT_FOUND
                | reqwest::StatusCode::METHOD_NOT_ALLOWED
        )
        || status == reqwest::StatusCode::REQUEST_TIMEOUT
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
}

enum BodyReadError {
    TooLarge(String),
    Transport(String),
}

async fn read_limited_body(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, BodyReadError> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(BodyReadError::TooLarge(format!(
            "Prometheus response exceeds {limit} bytes"
        )));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| BodyReadError::Transport(format!("read Prometheus response: {error}")))?
    {
        if body.len().saturating_add(chunk.len()) > limit {
            return Err(BodyReadError::TooLarge(format!(
                "Prometheus response exceeds {limit} bytes"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[derive(Debug, Deserialize)]
struct ApiEnvelope {
    status: String,
    #[serde(default, rename = "errorType", alias = "error_type")]
    error_type: Option<String>,
    #[serde(default)]
    data: Option<MatrixData>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct MatrixData {
    #[serde(rename = "resultType", alias = "result_type")]
    result_type: String,
    result: Vec<RawSeries>,
}

#[derive(Debug, Deserialize)]
struct RawSeries {
    metric: BTreeMap<String, String>,
    values: Vec<(f64, String)>,
}

fn parse_query_range_bytes(body: &[u8]) -> Result<Vec<MatrixSeries>, PrometheusQueryError> {
    let body = std::str::from_utf8(body).map_err(|error| {
        PrometheusQueryError::InvalidResponse(format!(
            "Prometheus response is not valid UTF-8: {error}"
        ))
    })?;
    parse_query_range_response(body)
}

fn parse_query_range_response(body: &str) -> Result<Vec<MatrixSeries>, PrometheusQueryError> {
    let envelope: ApiEnvelope = serde_json::from_str(body).map_err(|error| {
        PrometheusQueryError::InvalidResponse(format!("decode Prometheus response: {error}"))
    })?;
    if envelope.status != "success" {
        let message = envelope
            .error
            .unwrap_or_else(|| format!("Prometheus status is {}", envelope.status));
        return Err(match envelope.error_type.as_deref() {
            Some("timeout" | "canceled" | "internal" | "unavailable") => {
                PrometheusQueryError::Unavailable(message)
            }
            _ => PrometheusQueryError::Rejected(message),
        });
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
    let mut total_points = 0usize;
    for raw in data.result {
        if raw.values.len() > MAX_QUERY_POINTS {
            return Err(PrometheusQueryError::InvalidResponse(format!(
                "Prometheus series exceeds {MAX_QUERY_POINTS} points"
            )));
        }
        total_points = total_points.saturating_add(raw.values.len());
        if total_points > MAX_RESPONSE_POINTS {
            return Err(PrometheusQueryError::InvalidResponse(format!(
                "Prometheus response exceeds {MAX_RESPONSE_POINTS} points"
            )));
        }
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
    fn rejects_invalid_utf8_and_missing_matrix_fields() {
        assert!(matches!(
            parse_query_range_bytes(&[0xff]),
            Err(PrometheusQueryError::InvalidResponse(_))
        ));
        for body in [
            r#"{"status":"success","data":{"resultType":"matrix"}}"#,
            r#"{"status":"success","data":{"resultType":"matrix","result":[{}]}}"#,
            r#"{"status":"success","data":{"resultType":"matrix","result":[{"metric":{}}]}}"#,
        ] {
            assert!(
                matches!(
                    parse_query_range_response(body),
                    Err(PrometheusQueryError::InvalidResponse(_))
                ),
                "{body}"
            );
        }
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
        assert!(is_unavailable_status(reqwest::StatusCode::UNAUTHORIZED));
        assert!(is_unavailable_status(reqwest::StatusCode::FORBIDDEN));
        assert!(is_unavailable_status(reqwest::StatusCode::NOT_FOUND));
        assert!(is_unavailable_status(
            reqwest::StatusCode::METHOD_NOT_ALLOWED
        ));
        assert!(!is_unavailable_status(reqwest::StatusCode::BAD_REQUEST));
    }

    #[test]
    fn timeout_error_envelope_is_unavailable() {
        let body = r#"{"status":"error","errorType":"timeout","error":"query timed out"}"#;
        assert!(matches!(
            parse_query_range_response(body),
            Err(PrometheusQueryError::Unavailable(_))
        ));
    }

    #[test]
    fn cache_evicts_by_entry_and_byte_budget() {
        let client = PrometheusQueryClient {
            http: reqwest::Client::new(),
            endpoint: "http://127.0.0.1:9090/api/v1/query_range".to_string(),
            token: xp_test_fixtures::none(),
            timeout: Duration::from_secs(1),
            max_window_seconds: 60,
            cache_ttl: Duration::from_secs(10),
            gate: std::sync::Arc::new(Semaphore::new(1)),
            cache: std::sync::Arc::new(Mutex::new(HashMap::new())),
        };
        let series = |count: usize| {
            vec![MatrixSeries {
                labels: BTreeMap::from([("k".to_string(), "v".to_string())]),
                values: vec![(0.0, 1.0); count],
            }]
        };
        client.remember_with_limits("a".to_string(), series(5), 2, 1_000);
        client.remember_with_limits("b".to_string(), series(5), 2, 1_000);
        client.remember_with_limits("c".to_string(), series(5), 2, 1_000);
        assert_eq!(client.cache.lock().unwrap().len(), 2);
        assert!(client.cache.lock().unwrap().contains_key("b"));
        assert!(client.cache.lock().unwrap().contains_key("c"));

        let client = PrometheusQueryClient {
            cache: std::sync::Arc::new(Mutex::new(HashMap::new())),
            ..client
        };
        client.remember_with_limits("a".to_string(), series(1), 10, 300);
        client.remember_with_limits("b".to_string(), series(1), 10, 300);
        assert_eq!(client.cache.lock().unwrap().len(), 1);
        let total = client
            .cache
            .lock()
            .unwrap()
            .values()
            .map(|entry| entry.bytes)
            .sum::<usize>();
        assert!(total <= 300);
    }

    #[test]
    fn cache_hits_do_not_extend_freshness_ttl() {
        let client = PrometheusQueryClient {
            http: reqwest::Client::new(),
            endpoint: "http://127.0.0.1:9090/api/v1/query_range".to_string(),
            token: xp_test_fixtures::none(),
            timeout: Duration::from_secs(1),
            max_window_seconds: 60,
            cache_ttl: Duration::from_secs(10),
            gate: std::sync::Arc::new(Semaphore::new(1)),
            cache: std::sync::Arc::new(Mutex::new(HashMap::new())),
        };
        client.cache.lock().unwrap().insert(
            "a".to_string(),
            CachedQuery {
                at: Instant::now(),
                fetched_at: Instant::now() - Duration::from_secs(11),
                series: Vec::new(),
                bytes: xp_test_fixtures::number_value4(),
            },
        );
        assert!(client.cached("a").is_none());
        client.cache.lock().unwrap().insert(
            "a".to_string(),
            CachedQuery {
                at: Instant::now() - Duration::from_secs(60),
                fetched_at: Instant::now(),
                series: Vec::new(),
                bytes: xp_test_fixtures::number_value4(),
            },
        );
        assert!(client.cached("a").is_some());
    }

    #[test]
    fn parse_rejects_oversized_series_and_total_points() {
        let values = (0..=MAX_QUERY_POINTS)
            .map(|index| serde_json::json!([index, "1"]))
            .collect::<Vec<_>>();
        let body = serde_json::json!({
            "status": "success",
            "data": {"resultType": "matrix", "result": [{"metric": {}, "values": values}]}
        })
        .to_string();
        assert!(matches!(
            parse_query_range_response(&body),
            Err(PrometheusQueryError::InvalidResponse(_))
        ));
    }

    #[test]
    fn parse_rejects_total_points_over_response_budget() {
        let values = vec![serde_json::json!([0, "1"]); MAX_QUERY_POINTS];
        let result = (0..=MAX_RESPONSE_POINTS / MAX_QUERY_POINTS)
            .map(|_| serde_json::json!({"metric": {}, "values": values}))
            .collect::<Vec<_>>();
        let body = serde_json::json!({
            "status": "success",
            "data": {"resultType": "matrix", "result": result}
        })
        .to_string();
        assert!(matches!(
            parse_query_range_response(&body),
            Err(PrometheusQueryError::InvalidResponse(_))
        ));
    }

    #[tokio::test]
    async fn error_body_transport_failure_is_unavailable() {
        use clap::Parser as _;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 1024];
            let _ = stream.read(&mut request).await;
            let response = concat!(
                "HTTP/1.1 400 Bad Request\r\n",
                "Content-Length: 100\r\n\r\n",
                "short",
            );
            let _ = stream.write_all(response.as_bytes()).await;
        });
        let config = crate::config::Cli::try_parse_from([
            "xp",
            "--prometheus-query-url",
            &format!("http://{address}"),
        ])
        .unwrap()
        .config;
        let client = PrometheusQueryClient::from_config(&config)
            .unwrap()
            .unwrap();
        let error = client.query_range("up", 0, 60, 60).await.unwrap_err();
        assert!(matches!(error, PrometheusQueryError::Unavailable(_)));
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

    #[tokio::test]
    async fn bounded_body_reader_rejects_chunked_oversized_responses() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 1024];
            let _ = stream.read(&mut request).await;
            let response = concat!(
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n",
                "5\r\n12345\r\n5\r\n67890\r\n0\r\n\r\n",
            );
            let _ = stream.write_all(response.as_bytes()).await;
        });
        let response = reqwest::get(format!("http://{address}")).await.unwrap();
        assert!(matches!(
            read_limited_body(response, 4).await,
            Err(BodyReadError::TooLarge(_))
        ));
    }

    #[tokio::test]
    async fn client_does_not_follow_redirects_with_a_query_token() {
        use clap::Parser as _;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let target = MockServer::start().await;
        let redirector = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/query_range"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", format!("{}/api/v1/query_range", target.uri())),
            )
            .mount(&redirector)
            .await;
        let config = crate::config::Cli::try_parse_from([
            "xp",
            "--prometheus-query-url",
            &redirector.uri(),
            "--prometheus-query-token",
            "query-secret",
        ])
        .unwrap()
        .config;
        let client = PrometheusQueryClient::from_config(&config)
            .unwrap()
            .unwrap();
        let error = client.query_range("up", 0, 60, 60).await.unwrap_err();
        assert!(matches!(error, PrometheusQueryError::Rejected(_)));
        assert!(target.received_requests().await.unwrap().is_empty());
    }

    #[test]
    fn from_config_validates_urls_tokens_and_bounds() {
        use clap::Parser as _;
        let config = |args: &[&str]| {
            let mut argv = vec!["xp"];
            argv.extend_from_slice(args);
            crate::config::Cli::try_parse_from(argv).unwrap().config
        };
        assert!(
            PrometheusQueryClient::from_config(&config(&[
                "--prometheus-query-url",
                "ftp://prometheus.example.com",
            ]))
            .is_err()
        );
        assert!(
            PrometheusQueryClient::from_config(&config(&[
                "--prometheus-query-token",
                "query-secret",
            ]))
            .is_err()
        );
        assert!(
            PrometheusQueryClient::from_config(&config(&[
                "--prometheus-query-url",
                "https://user:secret@prometheus.example.com",
            ]))
            .is_err()
        );
        assert!(
            PrometheusQueryClient::from_config(&config(&[
                "--prometheus-query-url",
                "http://prometheus.example.com:9090",
                "--prometheus-query-token",
                "query-secret",
            ]))
            .is_err()
        );
        assert!(
            PrometheusQueryClient::from_config(&config(&[
                "--prometheus-query-url",
                "http://127.0.0.1:9090/api/v1/query_range?x=1",
            ]))
            .is_err()
        );
        assert!(
            PrometheusQueryClient::from_config(&config(&[
                "--prometheus-query-url",
                "http://127.0.0.1:9090/#fragment",
            ]))
            .is_err()
        );
        assert!(
            PrometheusQueryClient::from_config(&config(&[
                "--prometheus-query-url",
                "http://127.0.0.1:9090",
                "--prometheus-query-token",
                "query-secret",
            ]))
            .unwrap()
            .is_some()
        );
        for args in [
            ["--prometheus-query-timeout-secs", "0"],
            ["--prometheus-query-timeout-secs", "11"],
            ["--prometheus-query-max-window-days", "0"],
            ["--prometheus-query-max-window-days", "731"],
            ["--prometheus-query-cache-secs", "11"],
            ["--prometheus-query-max-concurrency", "0"],
            ["--prometheus-query-max-concurrency", "5"],
        ] {
            let mut argv = vec!["xp"];
            argv.extend_from_slice(&args);
            assert!(
                crate::config::Cli::try_parse_from(argv).is_err(),
                "{args:?}"
            );
        }
        let disabled = config(&[
            "--prometheus-query-url",
            "http://127.0.0.1:9090",
            "--prometheus-query-cache-secs",
            "0",
        ]);
        assert!(
            PrometheusQueryClient::from_config(&disabled)
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn query_range_rejects_invalid_windows_steps_and_points() {
        use clap::Parser as _;
        let config = crate::config::Cli::try_parse_from([
            "xp",
            "--prometheus-query-url",
            "http://127.0.0.1:9090",
            "--prometheus-query-max-window-days",
            "2",
        ])
        .unwrap()
        .config;
        let client = PrometheusQueryClient::from_config(&config)
            .unwrap()
            .unwrap();
        assert!(matches!(
            client.query_range("up", -1, 60, 60).await,
            Err(PrometheusQueryError::InvalidRequest(_))
        ));
        assert!(matches!(
            client.query_range("up", 60, 0, 60).await,
            Err(PrometheusQueryError::InvalidRequest(_))
        ));
        assert!(matches!(
            client.query_range("up", 0, 60, 0).await,
            Err(PrometheusQueryError::InvalidRequest(_))
        ));
        assert!(matches!(
            client.query_range("up", 0, 2 * 86_400 + 60, 60).await,
            Err(PrometheusQueryError::InvalidRequest(_))
        ));
        assert!(matches!(
            client
                .query_range("up", 0, MAX_QUERY_POINTS as i64 * 60, 60)
                .await,
            Err(PrometheusQueryError::InvalidRequest(_))
        ));
    }
}
