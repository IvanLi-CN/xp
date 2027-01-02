use std::net::SocketAddr;

use crate::domain::{Node, NodeQuotaReset};

pub(super) fn node_with_api_base(node_id: &str, access_host: &str, api_base_url: &str) -> Node {
    Node {
        node_id: node_id.to_owned(),
        node_name: xp_test_fixtures::label_node1_variant2().to_owned(),
        access_host: access_host.to_owned(),
        api_base_url: api_base_url.to_owned(),
        quota_limit_bytes: 0,
        quota_reset: NodeQuotaReset::default(),
    }
}

pub(super) async fn spawn_hanging_listener() -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        while let Ok((stream, _)) = listener.accept().await {
            connections.spawn(async move {
                let _stream = stream;
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            });
        }
    });
    (addr, handle)
}
