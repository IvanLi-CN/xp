use super::*;
use tempfile::tempdir;

fn setup_node(root: &std::path::Path, state_json: &[u8]) -> Paths {
    use crate::cluster_metadata::{CLUSTER_METADATA_SCHEMA_VERSION, ClusterMetadata};
    let paths = Paths::new(root.to_path_buf());
    let data_dir = paths.map_abs(std::path::Path::new("/var/lib/xp/data"));
    ClusterMetadata {
        schema_version: CLUSTER_METADATA_SCHEMA_VERSION,
        cluster_id: xp_test_fixtures::primary_cluster_id().to_owned(),
        node_id: xp_test_fixtures::primary_node_id().to_owned(),
        node_name: xp_test_fixtures::primary_node_name().to_owned(),
        access_host: xp_test_fixtures::host_fixture556().to_owned(),
        api_base_url: xp_test_fixtures::primary_api_url().to_owned(),
        has_cluster_ca_key: false,
        is_bootstrap_node: Some(false),
    }
    .save(&data_dir)
    .unwrap();
    fs::write(data_dir.join("state.json"), state_json).unwrap();
    paths
}

#[test]
fn local_virtual_lan_hub_blocks_switch_to_xray() {
    let root = tempdir().unwrap();
    let payload = serde_json::to_vec(&serde_json::json!({
        "virtual_lans": {
            "home": { "hub_node_id": xp_test_fixtures::primary_node_id() }
        }
    }))
    .unwrap();
    let paths = setup_node(root.path(), &payload);

    let err = ensure_virtual_lan_allows_runtime(&paths, RuntimeTarget::Xray).unwrap_err();
    assert_eq!(err.code, 2);
    assert!(
        err.message.starts_with("virtual_lan_hub_assigned:"),
        "{}",
        err.message
    );
    assert!(err.message.contains("home"));
    assert!(ensure_virtual_lan_allows_runtime(&paths, RuntimeTarget::XpProxy).is_ok());
}

#[test]
fn remote_hub_and_pre_vlan_state_allow_switch_to_xray() {
    let root = tempdir().unwrap();
    let remote = serde_json::to_vec(&serde_json::json!({
        "virtual_lans": {
            "office": { "hub_node_id": xp_test_fixtures::secondary_node_id() }
        }
    }))
    .unwrap();
    let paths = setup_node(root.path(), &remote);
    assert!(ensure_virtual_lan_allows_runtime(&paths, RuntimeTarget::Xray).is_ok());

    let pre_vlan = tempdir().unwrap();
    let paths = setup_node(pre_vlan.path(), b"{}");
    assert!(ensure_virtual_lan_allows_runtime(&paths, RuntimeTarget::Xray).is_ok());
}

#[test]
fn corrupt_desired_state_fails_closed_for_virtual_lan_guard() {
    let root = tempdir().unwrap();
    let paths = setup_node(root.path(), b"{not valid json");
    let err = ensure_virtual_lan_allows_runtime(&paths, RuntimeTarget::Xray).unwrap_err();
    assert_eq!(err.code, 2);
    assert!(
        err.message.starts_with("virtual_lan_state_unreadable:"),
        "{}",
        err.message
    );
}

#[test]
fn missing_metadata_fails_closed_when_virtual_lans_configured() {
    let root = tempdir().unwrap();
    let paths = Paths::new(root.path().to_path_buf());
    let data_dir = paths.map_abs(std::path::Path::new("/var/lib/xp/data"));
    fs::create_dir_all(&data_dir).unwrap();
    let payload = serde_json::to_vec(&serde_json::json!({
        "virtual_lans": {
            "home": { "hub_node_id": xp_test_fixtures::primary_node_id() }
        }
    }))
    .unwrap();
    fs::write(data_dir.join("state.json"), payload).unwrap();

    let err = ensure_virtual_lan_allows_runtime(&paths, RuntimeTarget::Xray).unwrap_err();
    assert_eq!(err.code, 2);
    assert!(
        err.message.starts_with("virtual_lan_state_unreadable:"),
        "{}",
        err.message
    );

    let empty_root = tempdir().unwrap();
    let empty_paths = Paths::new(empty_root.path().to_path_buf());
    let empty_data = empty_paths.map_abs(std::path::Path::new("/var/lib/xp/data"));
    fs::create_dir_all(&empty_data).unwrap();
    fs::write(empty_data.join("state.json"), b"{}").unwrap();
    assert!(ensure_virtual_lan_allows_runtime(&empty_paths, RuntimeTarget::Xray).is_ok());
}
