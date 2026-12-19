use crate::ops::admin_token::cmd_admin_token_set;
use crate::ops::cli::AdminTokenSetArgs;
use crate::ops::paths::Paths;
use tempfile::tempdir;

const VALID_HASH: &str = "$argon2id$v=19$m=4096,t=3,p=1$TqOws+M/ypxKCmnVcbWAdg$QdZvInnh6DNxvD4ZfwAGd/C/eR43+tT7eBPaPcqVjFM";
const HIGH_MEMORY_HASH: &str = "$argon2id$v=19$m=65536,t=3,p=1$TqOws+M/ypxKCmnVcbWAdg$VlLbEUvXvoESmlktijJp9QYD/jJklIIljA1vuce9P+k";

#[tokio::test]
async fn admin_token_set_creates_env_when_missing() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf());
    std::fs::create_dir_all(paths.etc_xp_dir()).unwrap();

    cmd_admin_token_set(
        paths.clone(),
        AdminTokenSetArgs {
            hash: Some(VALID_HASH.to_string()),
            token: xp_test_fixtures::none(),
            token_stdin: false,
            keep_plaintext: false,
            quiet: true,
            dry_run: false,
        },
    )
    .await
    .unwrap();

    let env = std::fs::read_to_string(paths.etc_xp_env()).unwrap();
    assert!(env.contains("XP_ADMIN_TOKEN_HASH="));
    assert!(env.contains("XP_ADMIN_TOKEN_HASH='"));
    assert!(env.contains(VALID_HASH));
}

#[tokio::test]
async fn admin_token_set_refuses_the_scrape_plaintext() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf());
    std::fs::create_dir_all(paths.etc_xp_dir()).unwrap();
    // The scrape credential is broadcast to every node and held on the collector host, so
    // promoting it to the admin token would hand that read-only secret the management API.
    let scrape = xp_test_fixtures::tertiary_endpoint_tag();
    let scrape_hash = crate::admin_token::hash_admin_token_argon2id(scrape).unwrap();
    std::fs::write(
        paths.etc_xp_env(),
        format!("XP_METRICS_SCRAPE_TOKEN_HASH={}\n", scrape_hash.as_str()),
    )
    .unwrap();

    let error = cmd_admin_token_set(
        paths.clone(),
        AdminTokenSetArgs {
            hash: xp_test_fixtures::none(),
            token: Some(xp_test_fixtures::tertiary_endpoint_tag().to_owned()),
            token_stdin: false,
            keep_plaintext: false,
            quiet: true,
            dry_run: false,
        },
    )
    .await
    .unwrap_err();

    assert_eq!(error.code, 2);
    let env = std::fs::read_to_string(paths.etc_xp_env()).unwrap();
    assert!(!env.contains("XP_ADMIN_TOKEN_HASH"));
}

#[tokio::test]
async fn admin_token_set_removes_plaintext_by_default() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf());
    std::fs::create_dir_all(paths.etc_xp_dir()).unwrap();
    std::fs::write(
        paths.etc_xp_env(),
        "XP_ADMIN_TOKEN=deadbeef\nXP_ADMIN_TOKEN_HASH=$argon2id$v=19$m=65536,t=3,p=1$abc$def\n",
    )
    .unwrap();

    cmd_admin_token_set(
        paths.clone(),
        AdminTokenSetArgs {
            hash: Some(VALID_HASH.to_string()),
            token: xp_test_fixtures::none(),
            token_stdin: false,
            keep_plaintext: false,
            quiet: true,
            dry_run: false,
        },
    )
    .await
    .unwrap();

    let env = std::fs::read_to_string(paths.etc_xp_env()).unwrap();
    assert!(!env.contains("XP_ADMIN_TOKEN="));
    assert!(env.contains(VALID_HASH));
}

#[cfg(unix)]
#[tokio::test]
async fn admin_token_set_writes_shell_safe_hash() {
    use std::process::Command;

    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf());
    std::fs::create_dir_all(paths.etc_xp_dir()).unwrap();

    cmd_admin_token_set(
        paths.clone(),
        AdminTokenSetArgs {
            hash: Some(VALID_HASH.to_string()),
            token: xp_test_fixtures::none(),
            token_stdin: false,
            keep_plaintext: false,
            quiet: true,
            dry_run: false,
        },
    )
    .await
    .unwrap();

    let env_path = paths.etc_xp_env().to_string_lossy().to_string();
    let out = Command::new("sh")
        .args([
            "-c",
            "set -a; . \"$1\"; printf '%s' \"$XP_ADMIN_TOKEN_HASH\"",
            "sh",
            env_path.as_str(),
        ])
        .output()
        .unwrap();

    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), VALID_HASH);
}

#[tokio::test]
async fn admin_token_set_rejects_high_memory_hash() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf());
    let err = cmd_admin_token_set(
        paths,
        AdminTokenSetArgs {
            hash: Some(HIGH_MEMORY_HASH.to_string()),
            token: xp_test_fixtures::none(),
            token_stdin: false,
            keep_plaintext: false,
            quiet: true,
            dry_run: false,
        },
    )
    .await
    .unwrap_err();

    assert!(err.message.contains("m=4096,t=3,p=1"));
}

#[tokio::test]
async fn admin_token_set_rejects_short_plaintext() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf());
    let err = cmd_admin_token_set(
        paths,
        AdminTokenSetArgs {
            hash: None,
            token: Some(xp_test_fixtures::token_fixture555().to_owned()),
            token_stdin: false,
            keep_plaintext: false,
            quiet: true,
            dry_run: false,
        },
    )
    .await
    .unwrap_err();

    assert!(err.message.contains("at least 32 bytes"));
}
