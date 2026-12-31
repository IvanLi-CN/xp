use std::path::PathBuf;

use axum::http::{Method, StatusCode, Uri};
use clap::Args;

use crate::ops::{
    cli::ExitError,
    paths::Paths,
    xp::{internal_ops_client_for_data_dir, local_internal_ops_client, validate_origin},
};

const PREPARE_PATH: &str = "/api/admin/_internal/raft/prepare-virtual-lan-downgrade";

#[derive(Args, Debug, Clone)]
#[command(about = "Prepare this node's Raft state for a rollback below control protocol v5")]
pub struct PrepareArgs {
    #[arg(long)]
    data_dir: Option<PathBuf>,
    #[arg(long, default_value = "http://127.0.0.1:62416")]
    api_base_url: String,
    /// Build a compatible Raft snapshot and purge its covered Virtual LAN history.
    #[arg(long, requires = "yes")]
    apply: bool,
    #[arg(long)]
    yes: bool,
}

pub(crate) fn map_prepare_error_response(status: StatusCode, body: &str) -> ExitError {
    let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
    let code = parsed
        .as_ref()
        .and_then(|v| v.get("error"))
        .and_then(|e| e.get("code"))
        .and_then(serde_json::Value::as_str);
    let message = parsed
        .as_ref()
        .and_then(|v| v.get("error"))
        .and_then(|e| e.get("message"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or(body);
    if status == StatusCode::CONFLICT || code == Some("virtual_lan_downgrade_not_ready") {
        let detail = message
            .strip_prefix("virtual_lan_downgrade_not_ready:")
            .map(str::trim)
            .unwrap_or(message);
        return ExitError::new(7, format!("virtual_lan_downgrade_not_ready: {detail}"));
    }
    ExitError::new(
        5,
        format!("membership_lifecycle_error: {}: {body}", status.as_u16()),
    )
}

impl PrepareArgs {
    pub(super) async fn run(self, paths: Paths) -> Result<(), ExitError> {
        validate_origin(&self.api_base_url)?;
        let (client, auth) = match self.data_dir.as_deref() {
            Some(path) if path.is_absolute() => {
                internal_ops_client_for_data_dir(&paths.map_abs(path), &self.api_base_url)?
            }
            Some(_) => {
                return Err(ExitError::new(
                    2,
                    "invalid_args: --data-dir must be absolute",
                ));
            }
            None => local_internal_ops_client(&paths, &self.api_base_url)?,
        };
        let uri: Uri = PREPARE_PATH
            .parse()
            .map_err(|error| ExitError::new(5, format!("invalid internal URI: {error}")))?;
        let payload =
            serde_json::to_vec(&serde_json::json!({"apply": self.apply, "yes": self.yes}))
                .expect("serialize boolean request");
        let headers =
            auth.signed_headers(&Method::POST, &uri, Some("application/json"), &payload)?;
        let url = format!(
            "{}{}",
            self.api_base_url.trim_end_matches('/'),
            PREPARE_PATH
        );
        let response = client
            .post(url)
            .headers(headers)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(payload)
            .send()
            .await
            .map_err(|error| ExitError::new(5, format!("http_error: {error}")))?;
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(map_prepare_error_response(status, &body));
        }
        println!("{body}");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_conflict_to_exit_code_7_with_virtual_lan_prefix() {
        let body = r#"{"error":{"code":"virtual_lan_downgrade_not_ready","message":"live vlan"}}"#;
        let err = map_prepare_error_response(StatusCode::CONFLICT, body);
        assert_eq!(err.code, 7);
        assert_eq!(err.message, "virtual_lan_downgrade_not_ready: live vlan");
    }

    #[test]
    fn deduplicates_prefix_in_error_message() {
        let body = serde_json::json!({
            "error": {
                "code": "virtual_lan_downgrade_not_ready",
                "message": "virtual_lan_downgrade_not_ready: wal residue"
            }
        })
        .to_string();
        let err = map_prepare_error_response(StatusCode::CONFLICT, &body);
        assert_eq!(err.code, 7);
        assert_eq!(err.message, "virtual_lan_downgrade_not_ready: wal residue");
    }
}
