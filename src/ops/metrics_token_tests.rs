use crate::ops::cli::MetricsTokenSetArgs;
use crate::ops::cli::MetricsTokenShowArgs;
use crate::ops::metrics_token::{cmd_metrics_token_set, cmd_metrics_token_show};
use crate::ops::paths::Paths;
use crate::ops::token_env::{EnvHashSpec, METRICS_TOKEN_KEY, rendered_hash};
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
async fn metrics_token_set_refuses_the_legacy_admin_plaintext() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf());
    std::fs::create_dir_all(paths.etc_xp_dir()).unwrap();
    // A node that never migrated keeps the admin secret only as the legacy plaintext key, so the
    // refusal has to read that key instead of the hash.
    let admin = xp_test_fixtures::tertiary_endpoint_tag();
    std::fs::write(paths.etc_xp_env(), format!("XP_ADMIN_TOKEN={admin}\n")).unwrap();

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

fn spec() -> EnvHashSpec {
    EnvHashSpec {
        hash_key: METRICS_TOKEN_KEY,
        obsolete_plaintext_key: None,
        label: "metrics scrape token",
    }
}

#[tokio::test]
async fn show_prints_the_bare_phc_and_redacts_only_the_middle() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf());
    std::fs::create_dir_all(paths.etc_xp_dir()).unwrap();
    cmd_metrics_token_set(paths.clone(), set_args(VALID_HASH))
        .await
        .unwrap();

    // Operators copy this string into `--hash` on other nodes, and the parser neither trims quotes
    // nor tolerates them, so the stored form must never be echoed back quoted.
    let plain = rendered_hash(&paths, &spec(), false).unwrap();
    assert_eq!(plain, VALID_HASH);
    assert!(!plain.contains('\''));

    let redacted = rendered_hash(&paths, &spec(), true).unwrap();
    assert_ne!(redacted, plain);
    assert_eq!(redacted.len(), plain.len());
    assert_eq!(&redacted[..4], &plain[..4]);
    assert_eq!(&redacted[plain.len() - 4..], &plain[plain.len() - 4..]);
}

#[tokio::test]
async fn show_rejects_a_present_but_invalid_value() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf());
    std::fs::create_dir_all(paths.etc_xp_dir()).unwrap();
    std::fs::write(
        paths.etc_xp_env(),
        format!("{METRICS_TOKEN_KEY}=not-a-phc\n"),
    )
    .unwrap();

    let error = cmd_metrics_token_show(paths, MetricsTokenShowArgs { redacted: false })
        .await
        .unwrap_err();
    assert_eq!(error.code, 2);
    assert!(error.message.contains("token_invalid"), "{}", error.message);
}

#[tokio::test]
async fn an_indented_stale_key_is_replaced_instead_of_duplicated() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf());
    std::fs::create_dir_all(paths.etc_xp_dir()).unwrap();
    // A shell-sourced env file may indent its keys. The rewrite has to match the key the way the
    // read path does, or the stale line survives: `show` reports the first (old) value while the
    // runtime loads the last (new) one.
    std::fs::write(
        paths.etc_xp_env(),
        format!("  {METRICS_TOKEN_KEY}={HIGH_MEMORY_HASH}\n"),
    )
    .unwrap();

    cmd_metrics_token_set(paths.clone(), set_args(VALID_HASH))
        .await
        .unwrap();

    let env = std::fs::read_to_string(paths.etc_xp_env()).unwrap();
    assert_eq!(env.matches(METRICS_TOKEN_KEY).count(), 1, "{env}");
    assert!(env.contains(VALID_HASH), "{env}");
    assert!(!env.contains(HIGH_MEMORY_HASH), "{env}");
}
