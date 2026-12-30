//! The read half must upload before it can be answered.
//!
//! Real Xray keeps the XHTTP response body empty until the peer has sent something, so the
//! handshake cannot be resolved inside `connect`: a caller that waits for the response first
//! deadlocks against it. These tests drive `RealityPool::connect` over an in-process h2
//! connection whose server withholds the response until it has read the client's upload.

use super::{H2Flow, RealityPool, RealitySpec, Target, Transport};
use base64::Engine;
use bytes::Bytes;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::timeout,
};

/// Builds a pool whose only transport is an in-process h2 connection. The peer answers with
/// `parts` as separate DATA frames, and only after it has read the client's first upload.
pub(super) async fn pooling(parts: Vec<Vec<u8>>) -> RealityPool {
    let (client, server) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        let mut connection = h2::server::handshake(server)
            .await
            .expect("server handshake");
        let (request, mut respond) = connection
            .accept()
            .await
            .expect("connection open")
            .expect("one request");
        // The driver owns the connection; the streams below only queue frames.
        tokio::spawn(async move { while connection.accept().await.is_some() {} });
        let mut body = request.into_body();
        let header = body.data().await.expect("request data").expect("upload");
        xp_proxy_core::vless::decode_request(&header)
            .expect("connect must upload the VLESS header before the peer answers");
        // Withhold the response until the caller writes after `connect` returned, so a `connect`
        // that awaited the response would deadlock instead of returning an idle flow.
        let hello = body.data().await.expect("request data").expect("upload");
        assert_eq!(
            &hello[..],
            b"hello",
            "the caller payload must follow the header"
        );
        let response = http::Response::builder()
            .status(200)
            .body(())
            .expect("response");
        let mut send = respond.send_response(response, false).expect("head");
        let last = parts.len() - 1;
        for (index, part) in parts.iter().enumerate() {
            send.send_data(Bytes::copy_from_slice(part), index == last)
                .expect("part");
        }
        // Keep both streams alive so the response ends cleanly, without a reset.
        std::future::pending::<()>().await;
    });
    let (sender, connection) = h2::client::Builder::new()
        .handshake(client)
        .await
        .expect("client handshake");
    let driver = tokio::spawn(async move {
        let _ = connection.await;
    });
    let pool = RealityPool::new(
        RealitySpec {
            remote: "127.0.0.1:1".parse().unwrap(),
            server_name: "test.local".into(),
            server_public_key: base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([9; 32]),
            private_key: base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([7; 32]),
            short_id: "aaaaaaaaaaaaaaaa".into(),
            path: "/xp-xhttp".into(),
            uuid: uuid::Uuid::new_v4(),
            xmux: Default::default(),
        },
        None,
    )
    .expect("pool");
    pool.transports.lock().await.push(Arc::new(Transport {
        sender,
        active: AtomicUsize::new(0),
        requests: AtomicUsize::new(0),
        created: Instant::now(),
        dead: Arc::new(AtomicBool::new(false)),
        suspect: Arc::new(AtomicBool::new(false)),
        ping_now: Arc::new(tokio::sync::Notify::new()),
        driver: driver.abort_handle(),
    }));
    pool
}

/// Connects through the production entry point. The peer answers only after reading the upload,
/// so a `connect` that awaited the response would never return.
async fn started(parts: Vec<Vec<u8>>) -> (RealityPool, H2Flow) {
    let pool = pooling(parts).await;
    let flow = timeout(
        Duration::from_secs(5),
        pool.connect(&Target::new("example.test", 80)),
    )
    .await
    .expect("connect must not wait for the response")
    .expect("connect");
    (pool, flow)
}

async fn read(read: &mut super::H2Read, size: usize) -> std::io::Result<Vec<u8>> {
    let mut data = vec![0u8; size];
    timeout(Duration::from_secs(5), read.read_exact(&mut data))
        .await
        .expect("the read must not stall")?;
    Ok(data)
}

#[tokio::test]
async fn uploads_before_the_peer_answers() {
    let (_pool, mut flow) = started(vec![vec![0, 0, 7, 8, 9]]).await;
    flow.write.write_all(b"hello").await.expect("upload");
    assert_eq!(read(&mut flow.read, 3).await.expect("payload"), [7, 8, 9]);
}

#[tokio::test]
async fn reassembles_a_split_response_header() {
    let (_pool, mut flow) = started(vec![vec![0], vec![0, 4, 2]]).await;
    flow.write.write_all(b"hello").await.expect("upload");
    assert_eq!(read(&mut flow.read, 2).await.expect("payload"), [4, 2]);
}

#[tokio::test]
async fn rejects_a_truncated_response_header() {
    let (_pool, mut flow) = started(vec![vec![0]]).await;
    flow.write.write_all(b"hello").await.expect("upload");
    let error = read(&mut flow.read, 2).await.expect_err("truncated header");
    assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
}

#[tokio::test]
async fn rejects_an_invalid_response_header() {
    let (_pool, mut flow) = started(vec![vec![1, 0, 4]]).await;
    flow.write.write_all(b"hello").await.expect("upload");
    let error = read(&mut flow.read, 1).await.expect_err("invalid header");
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
}
