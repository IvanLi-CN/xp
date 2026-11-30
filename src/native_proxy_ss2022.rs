//! Snapshot construction for Shadowsocks 2022 listeners.
//!
//! Ownership stays in [`crate::native_proxy_supervisor::is_native_endpoint`]; this module only
//! turns one already-owned endpoint into a listener and rejects metadata that would otherwise
//! publish an unserviceable credential.

use xp_proxy_core::ListenerSnapshot;

/// Builds the `Ss2022` listener for one endpoint.
///
/// The data plane serves exactly one method and 16-byte server PSKs, so a mismatch is an error
/// instead of a listener the activation self-test would reject later.
pub(crate) fn build_listener(
    endpoint: &crate::domain::Endpoint,
) -> anyhow::Result<ListenerSnapshot> {
    let meta: crate::protocol::Ss2022EndpointMeta = serde_json::from_value(endpoint.meta.clone())
        .map_err(|error| {
        anyhow::anyhow!(
            "ss2022 endpoint {} has invalid metadata: {error}",
            endpoint.endpoint_id
        )
    })?;
    if meta.method != crate::protocol::SS2022_METHOD_2022_BLAKE3_AES_128_GCM {
        anyhow::bail!(
            "ss2022 endpoint {} declares unsupported method {}",
            endpoint.endpoint_id,
            meta.method
        );
    }
    xp_proxy_core::ss2022::decode_psk_b64(&meta.server_psk_b64).map_err(|error| {
        anyhow::anyhow!(
            "ss2022 endpoint {} has an invalid server PSK: {error}",
            endpoint.endpoint_id
        )
    })?;
    Ok(ListenerSnapshot::Ss2022 {
        bind: format!("0.0.0.0:{}", endpoint.port),
        endpoint_id: endpoint.endpoint_id.clone(),
        method: meta.method,
        server_psk_b64: meta.server_psk_b64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint(meta: serde_json::Value) -> crate::domain::Endpoint {
        crate::domain::Endpoint {
            endpoint_id: xp_test_fixtures::primary_endpoint_id().into(),
            node_id: xp_test_fixtures::primary_node_id().into(),
            tag: xp_test_fixtures::primary_endpoint_tag().into(),
            kind: crate::domain::EndpointKind::Ss2022_2022Blake3Aes128Gcm,
            port: 8443,
            meta,
        }
    }

    fn build_error(meta: serde_json::Value) -> anyhow::Error {
        build_listener(&endpoint(meta)).expect_err("malformed metadata must not publish")
    }

    #[test]
    fn builds_a_verified_ss2022_listener() {
        let listener = build_listener(&endpoint(xp_test_fixtures::endpoint_ss_meta().clone()))
            .expect("fixture metadata is valid");
        let ListenerSnapshot::Ss2022 {
            bind,
            endpoint_id,
            method,
            server_psk_b64,
        } = listener
        else {
            panic!("expected an Ss2022 listener");
        };
        assert_eq!(bind, "0.0.0.0:8443");
        assert_eq!(endpoint_id, xp_test_fixtures::primary_endpoint_id());
        assert_eq!(method, "2022-blake3-aes-128-gcm");
        assert_eq!(server_psk_b64, xp_test_fixtures::endpoint_server_psk_b64());
    }

    #[test]
    fn rejects_malformed_ss2022_metadata() {
        let mut unsupported = xp_test_fixtures::endpoint_ss_meta().clone();
        unsupported["method"] = serde_json::json!("2022-blake3-chacha20-poly1305");
        let mut invalid_psk = xp_test_fixtures::endpoint_ss_meta().clone();
        invalid_psk["server_psk_b64"] = serde_json::json!("not-base64");
        let mut missing_psk = xp_test_fixtures::endpoint_ss_meta().clone();
        missing_psk
            .as_object_mut()
            .expect("fixture SS metadata is an object")
            .remove("server_psk_b64");
        for (meta, expected) in [
            (unsupported, "declares unsupported method"),
            (invalid_psk, "has an invalid server PSK"),
            (missing_psk, "has invalid metadata"),
        ] {
            let error = build_error(meta).to_string();
            let endpoint = format!(
                "ss2022 endpoint {}",
                xp_test_fixtures::primary_endpoint_id()
            );
            assert!(
                error.contains(&endpoint) && error.contains(expected),
                "unexpected error: {error}"
            );
        }
    }
}
