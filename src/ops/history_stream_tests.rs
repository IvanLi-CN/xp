use super::*;
use crate::ops::cli::{Cli, Command, XpCommand};
use crate::ops::paths::Paths;
use clap::Parser;

#[tokio::test]
async fn stream_reset_apply_requires_confirmation_before_accessing_identity() {
    let root = tempfile::tempdir().unwrap();
    let paths = Paths::new(root.path().to_path_buf());

    let cli = Cli::try_parse_from([
        "xp-ops",
        "xp",
        "history-stream-reset",
        "--stream",
        "runtime",
        "--apply",
    ])
    .unwrap();
    let Some(Command::Xp(XpCommand::HistoryStreamReset(args))) = cli.command else {
        panic!("stream reset command");
    };
    let error = cmd_xp_history_stream_reset(paths.clone(), args)
        .await
        .unwrap_err();
    assert!(format!("{error:?}").contains("--apply requires --yes"));

    let cli = Cli::try_parse_from([
        "xp-ops",
        "xp",
        "history-stream-reset",
        "--stream",
        "runtime",
        "--apply",
        "--yes",
    ])
    .unwrap();
    let Some(Command::Xp(XpCommand::HistoryStreamReset(args))) = cli.command else {
        panic!("stream reset command");
    };
    let error = cmd_xp_history_stream_reset(paths, args).await.unwrap_err();
    assert!(
        format!("{error:?}").contains("--expected-fingerprint"),
        "apply must not delete the abandoned epoch without the previewed fingerprint"
    );

    assert!(
        Cli::try_parse_from(["xp-ops", "xp", "history-stream-reset"]).is_err(),
        "--stream is required"
    );
}
