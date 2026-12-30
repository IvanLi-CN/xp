use super::tests::{
    VALID_ADMIN_TOKEN_HASH, disabled_cloudflare_runtime_env, empty_managed_defaults, read_env,
};
use super::*;
use crate::ops::xp_env::assert_single_raft_enable_elect_false;
use tempfile::tempdir;

#[test]
fn deploy_env_regeneration_preserves_raft_enable_elect() {
    let tmp = tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf());
    fs::create_dir_all(paths.etc_xp_dir()).unwrap();
    let initial =
        format!("XP_ADMIN_TOKEN_HASH={VALID_ADMIN_TOKEN_HASH}\nXP_RAFT_ENABLE_ELECT=false\n");
    fs::write(paths.etc_xp_env(), initial).unwrap();
    let cf = disabled_cloudflare_runtime_env();
    let defaults = empty_managed_defaults();
    let name = xp_test_fixtures::primary_node_name();
    let host = xp_test_fixtures::primary_host();
    let url = xp_test_fixtures::primary_api_url();

    ensure_xp_env_admin_token_hash_bootstrap(
        &paths,
        Mode::Real,
        name,
        host,
        url,
        &cf,
        false,
        "",
        false,
        &defaults,
        false,
    )
    .unwrap();
    let env = read_env(&paths);
    assert_single_raft_enable_elect_false(&env);

    ensure_xp_env_admin_token_hash_join(
        &paths,
        Mode::Real,
        VALID_ADMIN_TOKEN_HASH,
        name,
        host,
        url,
        &cf,
        false,
        "",
        false,
        &defaults,
        false,
    )
    .unwrap();
    let env = read_env(&paths);
    assert_single_raft_enable_elect_false(&env);
}
