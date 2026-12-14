//! The read half must upload before it can be answered.
//!
//! Real Xray keeps the XHTTP response body empty until the peer has sent something, so the
//! handshake cannot be resolved inside `connect`: a caller that waits for the response first
//! deadlocks against it. These tests drive a real h2 connection whose server withholds the
//! response until it has received the client's first payload.

use super::{H2Read, H2Write};
use bytes::Bytes;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;

/// Starts one request; the server answers with `parts` as separate DATA frames once it has
/// read the client's `hello`.
async fn started(parts: Vec<Vec<u8>>) -> (H2Read, H2Write) {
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
        let upload = body.data().await.expect("request data").expect("upload");
        assert_eq!(&upload[..], b"hello", "the client must upload first");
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
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let request = http::Request::builder()
        .method("POST")
        .uri("https://test.local/xp-xhttp")
        .body(())
        .expect("request");
    let (response, send) = sender
        .ready()
        .await
        .expect("ready")
        .send_request(request, false)
        .expect("send");
    let read = H2Read {
        response: Some(response),
        body: None,
        buffered: Bytes::new(),
        release: 0,
        header: [0; 2],
        header_len: 0,
    };
    (read, H2Write { send })
}

async fn read(read: &mut H2Read, size: usize) -> std::io::Result<Vec<u8>> {
    let mut data = vec![0u8; size];
    timeout(Duration::from_secs(5), read.read_exact(&mut data))
        .await
        .expect("the read must not stall")?;
    Ok(data)
}

#[tokio::test]
async fn uploads_before_the_peer_answers() {
    let (mut read_half, mut write_half) = started(vec![vec![0, 0, 7, 8, 9]]).await;
    write_half.write_all(b"hello").await.expect("upload");
    assert_eq!(read(&mut read_half, 3).await.expect("payload"), [7, 8, 9]);
}

#[tokio::test]
async fn reassembles_a_split_response_header() {
    let (mut read_half, mut write_half) = started(vec![vec![0], vec![0, 4, 2]]).await;
    write_half.write_all(b"hello").await.expect("upload");
    assert_eq!(read(&mut read_half, 2).await.expect("payload"), [4, 2]);
}

#[tokio::test]
async fn rejects_a_truncated_response_header() {
    let (mut read_half, mut write_half) = started(vec![vec![0]]).await;
    write_half.write_all(b"hello").await.expect("upload");
    let error = read(&mut read_half, 2).await.expect_err("truncated header");
    assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
}

#[tokio::test]
async fn rejects_an_invalid_response_header() {
    let (mut read_half, mut write_half) = started(vec![vec![1, 0, 4]]).await;
    write_half.write_all(b"hello").await.expect("upload");
    let error = read(&mut read_half, 1).await.expect_err("invalid header");
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
}
