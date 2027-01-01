use std::path::PathBuf;

use axum::http::Method;
use clap::Args;

use crate::ops::{
    cli::ExitError,
    paths::Paths,
    xp::{
        internal_json_request, internal_ops_client_for_data_dir, local_internal_ops_client,
        validate_origin,
    },
};

const CLEANUP_PATH: &str = "/api/admin/_internal/history-repository/cleanup";

#[derive(Args, Debug)]
#[command(about = "Preview or delete the removed History Repository database on this node")]
pub struct CleanupArgs {
    #[arg(long)]
    data_dir: Option<PathBuf>,
    #[arg(long, default_value = "http://127.0.0.1:62416")]
    api_base_url: String,
    /// Delete history.sqlite3* after verifying local state migration completed.
    #[arg(long, requires = "yes")]
    apply: bool,
    #[arg(long)]
    yes: bool,
}

impl CleanupArgs {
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
        let response: serde_json::Value = internal_json_request(
            &client,
            &self.api_base_url,
            &auth,
            Method::POST,
            CLEANUP_PATH,
            Some(
                serde_json::to_vec(&serde_json::json!({"apply": self.apply, "yes": self.yes}))
                    .expect("serialize boolean request"),
            ),
        )
        .await?;
        println!("{response}");
        Ok(())
    }
}
