use crate::ops::cli::MetricsTokenSetArgs;
use crate::ops::cli::MetricsTokenShowArgs;
use crate::ops::metrics_token::{cmd_metrics_token_set, cmd_metrics_token_show};
use crate::ops::paths::Paths;
use tempfile::tempdir;

const VALID_HASH: &str = concat!(
    "$argon2id$v=19$m=4096,t=3,p=1$TqOws+M/ypxKCmnVcbWAdg$",
    "QdZvInnh6DNxvD4ZfwAGd/C/eR43+tT7eBPaPcqVjFM",
);
const HIGH_MEMORY_HASH: &str = concat!(
    "$argon2id$v=19$m=65536,t=3,p=1$TqOws+M/ypxKCmnVcbWAdg$",
    "VlLbEUvXvoESmlktijJp9QYD/jJklIIljA1vuce9P+k",
);

fn set_args(hash: &str) -> MetricsTokenSetArgs {
    MetricsTokenSetArgs {
        hash: Some(hash.to_string()),
        token: xp_test_fixtures::none(),
        token_stdin: false,
        quiet: true,
        dry_run: false,
    }
}

#[tokio::test]
async fn metrics_token_set_refuses_the_admin_plaintext() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf());
    std::fs::create_dir_all(paths.etc_xp_dir()).unwrap();
    // Any catalog secret above the 32-byte floor stands in for the admin token: what matters is
    // that the stored admin hash was derived from exactly this plaintext.
    let admin = xp_test_fixtures::tertiary_endpoint_tag();
    let admin_hash = crate::admin_token::hash_admin_token_argon2id(admin).unwrap();
    std::fs::write(
        paths.etc_xp_env(),
        format!("XP_ADMIN_TOKEN_HASH={}\n", admin_hash.as_str()),
    )
    .unwrap();

    // Argon2id salts randomly, so this request hashes to a string that differs from the stored
    // admin hash while carrying the same secret.
    let error = cmd_metrics_token_set(
        paths.clone(),
        MetricsTokenSetArgs {
            hash: xp_test_fixtures::none(),
            token: Some(xp_test_fixtures::tertiary_endpoint_tag().to_owned()),
            token_stdin: false,
            quiet: true,
            dry_run: false,
        },
    )
    .await
    .unwrap_err();

    assert_eq!(error.code, 2);
    let env = std::fs::read_to_string(paths.etc_xp_env()).unwrap();
    assert!(!env.contains("XP_METRICS_SCRAPE_TOKEN_HASH"));
}

#[tokio::test]
async fn metrics_token_set_refuses_the_admin_hash() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf());
    std::fs::create_dir_all(paths.etc_xp_dir()).unwrap();
    std::fs::write(
        paths.etc_xp_env(),
        format!("XP_ADMIN_TOKEN_HASH={VALID_HASH}\n"),
    )
    .unwrap();

    let error = cmd_metrics_token_set(paths.clone(), set_args(VALID_HASH))
        .await
        .unwrap_err();

    assert_eq!(error.code, 2);
    // The refusal happens before the write: the admin credential stays the only one in the file.
    let env = std::fs::read_to_string(paths.etc_xp_env()).unwrap();
    assert!(!env.contains("XP_METRICS_SCRAPE_TOKEN_HASH"));
}

#[tokio::test]
async fn metrics_token_set_writes_only_the_metrics_key() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf());
    std::fs::create_dir_all(paths.etc_xp_dir()).unwrap();
    std::fs::write(
        paths.etc_xp_env(),
        "XP_ADMIN_TOKEN_HASH=$argon2id$v=19$m=65536,t=3,p=1$abc$def\n",
    )
    .unwrap();

    cmd_metrics_token_set(paths.clone(), set_args(VALID_HASH))
        .await
        .unwrap();

    let env = std::fs::read_to_string(paths.etc_xp_env()).unwrap();
    assert!(env.contains("XP_METRICS_SCRAPE_TOKEN_HASH='"));
    assert!(env.contains(VALID_HASH));
    // The admin key is an unrelated line and must survive untouched.
    assert!(env.contains("XP_ADMIN_TOKEN_HASH=$argon2id$v=19$m=65536,t=3,p=1$abc$def"));
}

#[tokio::test]
async fn metrics_token_set_replaces_an_existing_hash() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf());
    std::fs::create_dir_all(paths.etc_xp_dir()).unwrap();
    std::fs::write(paths.etc_xp_env(), "XP_METRICS_SCRAPE_TOKEN_HASH='stale'\n").unwrap();

    cmd_metrics_token_set(paths.clone(), set_args(VALID_HASH))
        .await
        .unwrap();

    let env = std::fs::read_to_string(paths.etc_xp_env()).unwrap();
    assert!(!env.contains("stale"));
    assert_eq!(env.matches("XP_METRICS_SCRAPE_TOKEN_HASH=").count(), 1);
}

#[tokio::test]
async fn metrics_token_set_rejects_a_high_memory_hash() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf());
    std::fs::create_dir_all(paths.etc_xp_dir()).unwrap();

    let error = cmd_metrics_token_set(paths.clone(), set_args(HIGH_MEMORY_HASH))
        .await
        .unwrap_err();

    assert_eq!(error.code, 2);
    assert!(!paths.etc_xp_env().exists());
}

#[tokio::test]
async fn metrics_token_show_reads_the_stored_hash() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf());
    std::fs::create_dir_all(paths.etc_xp_dir()).unwrap();
    cmd_metrics_token_set(paths.clone(), set_args(VALID_HASH))
        .await
        .unwrap();

    cmd_metrics_token_show(paths.clone(), MetricsTokenShowArgs { redacted: false })
        .await
        .unwrap();

    let error = cmd_metrics_token_show(
        Paths::new(tempdir().unwrap().path().to_path_buf()),
        MetricsTokenShowArgs { redacted: false },
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, 2);
}
