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

#[derive(Args, Debug)]
#[command(about = "Prepare this node's Raft state for a rollback below control protocol v4")]
pub struct PrepareArgs {
    #[arg(long)]
    data_dir: Option<PathBuf>,
    #[arg(long, default_value = "http://127.0.0.1:62416")]
    api_base_url: String,
    /// Build a compatible Raft snapshot and purge its covered Hysteria2 history.
    #[arg(long, requires = "yes")]
    apply: bool,
    #[arg(long)]
    yes: bool,
}

impl PrepareArgs {
    pub(super) async fn run(self, paths: Paths) -> Result<(), ExitError> {
        let args = self;
        validate_origin(&args.api_base_url)?;
        let (client, auth) = match args.data_dir.as_deref() {
            Some(path) if path.is_absolute() => {
                internal_ops_client_for_data_dir(&paths.map_abs(path), &args.api_base_url)?
            }
            Some(_) => {
                return Err(ExitError::new(
                    2,
                    "invalid_args: --data-dir must be absolute",
                ));
            }
            None => local_internal_ops_client(&paths, &args.api_base_url)?,
        };
        let response: serde_json::Value = internal_json_request(
            &client,
            &args.api_base_url,
            &auth,
            Method::POST,
            "/api/admin/_internal/raft/prepare-hysteria2-downgrade",
            Some(
                serde_json::to_vec(&serde_json::json!({"apply": args.apply, "yes": args.yes}))
                    .expect("serialize boolean request"),
            ),
        )
        .await?;
        println!("{response}");
        Ok(())
    }
}
