use std::convert::Infallible;
use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow};
use bytes::Bytes;
use http_body_util::{BodyExt, StreamBody, combinators::BoxBody};
use hyper::{
    Request, Response, StatusCode, body::Frame, body::Incoming, server::conn::http2,
    service::service_fn,
};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    sync::mpsc,
};

use xp_proxy_core::XmuxSettings;
use xp_proxy_core::control::UserSnapshot;
use xp_proxy_core::vless::{COMMAND_TCP, COMMAND_XP_VLAN_MUX, VlessRequestError, decode_request};
use xp_proxy_core::xhttp::{StreamOneSession, StreamPermit};

type ResponseBody = BoxBody<Bytes, Infallible>;
const MAX_VLAN_UNAUTH_HANDSHAKES_PER_H2: usize = 4;

pub async fn serve<S>(
    stream: S,
    users: Vec<UserSnapshot>,
    endpoint_id: String,
    path: String,
    xmux: XmuxSettings,
    traffic: Arc<crate::traffic::TrafficContext>,
    vlan_hub: Arc<crate::vlan_hub::VlanHubRegistry>,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let io = TokioIo::new(stream);
    let session = Arc::new(Mutex::new(
        StreamOneSession::new(path.clone(), xmux).map_err(|error| anyhow!(error))?,
    ));
    let vlan_unauth = Arc::new(tokio::sync::Semaphore::new(
        MAX_VLAN_UNAUTH_HANDSHAKES_PER_H2,
    ));
    let service = service_fn(move |request| {
        handle_request(
            request,
            users.clone(),
            endpoint_id.clone(),
            path.clone(),
            session.clone(),
            traffic.clone(),
            vlan_hub.clone(),
            vlan_unauth.clone(),
        )
    });
    http2::Builder::new(TokioExecutor::new())
        .initial_stream_window_size(256 * 1024)
        .initial_connection_window_size(1024 * 1024)
        .serve_connection(io, service)
        .await
        .map_err(|error| anyhow!("HTTP/2 connection failed: {error}"))?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn handle_request(
    request: Request<Incoming>,
    users: Vec<UserSnapshot>,
    endpoint_id: String,
    path: String,
    session: Arc<Mutex<StreamOneSession>>,
    traffic: Arc<crate::traffic::TrafficContext>,
    vlan_hub: Arc<crate::vlan_hub::VlanHubRegistry>,
    vlan_unauth: Arc<tokio::sync::Semaphore>,
) -> Result<Response<ResponseBody>, Infallible> {
    let request_path = request.uri().path();
    let configured_path = path.trim_end_matches('/');
    let valid_path = request_path == path
        || request_path == format!("{configured_path}/")
        || request_path
            .strip_prefix(&format!("{configured_path}/"))
            .is_some();
    if !valid_path {
        return Ok(simple_response(StatusCode::NOT_FOUND, "path not found"));
    }
    let response = match open_stream(
        request,
        users,
        endpoint_id,
        session,
        traffic,
        vlan_hub,
        vlan_unauth,
    )
    .await
    {
        Ok(response) => response,
        Err(error) => simple_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    Ok(response)
}

async fn open_stream(
    request: Request<Incoming>,
    users: Vec<UserSnapshot>,
    endpoint_id: String,
    session: Arc<Mutex<StreamOneSession>>,
    traffic: Arc<crate::traffic::TrafficContext>,
    vlan_hub: Arc<crate::vlan_hub::VlanHubRegistry>,
    vlan_unauth: Arc<tokio::sync::Semaphore>,
) -> Result<Response<ResponseBody>> {
    if request.method() != hyper::Method::POST {
        return Err(anyhow!("XHTTP stream-one requires POST"));
    }
    let mut body = request.into_body();
    let mut buffered = Vec::with_capacity(256);
    let (vless, consumed) = loop {
        let frame = body
            .frame()
            .await
            .ok_or_else(|| anyhow!("empty XHTTP request body"))??;
        let data = frame
            .into_data()
            .map_err(|_| anyhow!("XHTTP request contained a non-data frame"))?;
        buffered.extend_from_slice(&data);
        match decode_request(&buffered) {
            Ok(decoded) => break decoded,
            Err(VlessRequestError::Truncated) if buffered.len() <= 8192 => continue,
            Err(VlessRequestError::Truncated) => {
                return Err(anyhow!("VLESS request header exceeds 8192 bytes"));
            }
            Err(error) => return Err(anyhow!(error)),
        }
    };
    if vless.command == COMMAND_XP_VLAN_MUX {
        // Authorize strictly from the committed Hub snapshot; never read accept-time
        // `users` or pre-commit `TrafficContext` memberships, and bypass `StreamOneSession`.
        let user_id = vlan_hub
            .authorize_vless_outer(&vless.user, &endpoint_id)
            .ok_or_else(|| anyhow!("unauthorized Virtual LAN user"))?;
        let permit = vlan_unauth
            .try_acquire_owned()
            .map_err(|_| anyhow!("too many concurrent Virtual LAN handshakes"))?;
        let scope = traffic.for_credential(&user_id, &endpoint_id);
        let initial = Bytes::copy_from_slice(&buffered[consumed..]);
        let (sender, receiver) = mpsc::channel::<Result<Frame<Bytes>, Infallible>>(16);
        sender
            .send(Ok(Frame::data(Bytes::from_static(&[0, 0]))))
            .await
            .map_err(|_| anyhow!("HTTP/2 response stream closed"))?;
        tokio::spawn(crate::vlan_session::serve_vlan_stream(
            crate::vlan_session::H2VlanReader::new(initial, body),
            crate::vlan_session::VlanWriter::H2(sender),
            vless.destination.0,
            user_id,
            endpoint_id,
            scope,
            vlan_hub,
            Some(permit),
        ));
        let stream = tokio_stream::wrappers::ReceiverStream::new(receiver);
        let body = StreamBody::new(stream).boxed();
        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .header("cache-control", "no-store")
            .header("x-accel-buffering", "no")
            .body(body)?);
    }
    if vless.command != COMMAND_TCP {
        return Err(anyhow!("unsupported VLESS command {}", vless.command));
    }
    let credentials = crate::traffic::parse_credentials(&users);
    let user_id = xp_proxy_core::authorized_user(&vless, &credentials)
        .ok_or_else(|| anyhow!("unauthorized VLESS user"))?;
    let scope = traffic
        .admit(user_id, &endpoint_id)
        .ok_or_else(|| anyhow!("VLESS membership is not active"))?;
    let permit = session
        .lock()
        .map_err(|_| anyhow!("XMUX session lock poisoned"))?
        .try_open_stream()
        .map_err(|error| anyhow!(error))?;
    let permit = SessionPermit { session, permit };
    let mut outbound =
        crate::dial::connect_tcp(vless.destination.0.as_str(), vless.destination.1).await?;
    outbound.set_nodelay(true)?;
    let extra = &buffered[consumed..];
    if !extra.is_empty() {
        outbound.write_all(extra).await?;
        scope.add_uplink(extra.len() as u64);
    }
    let (sender, receiver) = mpsc::channel::<Result<Frame<Bytes>, Infallible>>(16);
    sender
        .send(Ok(Frame::data(Bytes::from_static(&[0, 0]))))
        .await
        .map_err(|_| anyhow!("HTTP/2 response stream closed"))?;
    tokio::spawn(relay_body(body, outbound, sender, scope, permit));
    let stream = tokio_stream::wrappers::ReceiverStream::new(receiver);
    let body = StreamBody::new(stream).boxed();
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-store")
        .header("x-accel-buffering", "no")
        .body(body)?)
}

// Own the stream admission across connect errors, cancellation and relay failure.
struct SessionPermit {
    session: Arc<Mutex<StreamOneSession>>,
    permit: StreamPermit,
}

impl Drop for SessionPermit {
    fn drop(&mut self) {
        if let Ok(mut session) = self.session.lock() {
            session.close_stream(self.permit);
        }
    }
}

async fn relay_body(
    mut body: Incoming,
    outbound: TcpStream,
    sender: mpsc::Sender<Result<Frame<Bytes>, Infallible>>,
    traffic: crate::traffic::TrafficScope,
    _permit: SessionPermit,
) {
    let (mut read_in, mut write_out) = outbound.into_split();
    let sender_for_downlink = sender;
    let downlink_traffic = traffic.clone();
    let downlink = async move {
        let mut buffer = [0u8; 16 * 1024];
        loop {
            let size = tokio::select! {
                _ = sender_for_downlink.closed() => {
                    return Err(anyhow!("HTTP/2 response stream closed"));
                }
                read = read_in.read(&mut buffer) => read?,
            };
            if size == 0 {
                break Ok::<(), anyhow::Error>(());
            }
            downlink_traffic.add_downlink(size as u64);
            sender_for_downlink
                .send(Ok(Frame::data(Bytes::copy_from_slice(&buffer[..size]))))
                .await
                .map_err(|_| anyhow!("HTTP/2 response stream closed"))?;
        }
    };
    let uplink_traffic = traffic;
    let uplink = async move {
        while let Some(frame) = body.frame().await {
            let frame = frame?;
            let data = frame
                .into_data()
                .map_err(|_| anyhow!("XHTTP request contained a non-data frame"))?;
            write_out.write_all(&data).await?;
            uplink_traffic.add_uplink(data.len() as u64);
        }
        write_out.shutdown().await?;
        Ok::<(), anyhow::Error>(())
    };
    // A clean upload EOF is a TCP half-close: continue receiving the response.
    // Either direction failing cancels its peer and drops the admission guard.
    let _ = tokio::try_join!(downlink, uplink);
}

fn simple_response(status: StatusCode, message: &str) -> Response<ResponseBody> {
    Response::builder()
        .status(status)
        .header("content-type", "text/plain; charset=utf-8")
        .body(http_body_util::Full::new(Bytes::copy_from_slice(message.as_bytes())).boxed())
        .expect("static response is valid")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;
    use xp_proxy_core::vless::encode_tcp_request;

    #[tokio::test]
    async fn h2_body_reaches_tcp_destination_and_returns_response_body() {
        let echo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let echo_addr = echo_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = echo_listener.accept().await.unwrap();
            let mut buffer = [0u8; 32768];
            loop {
                let read = stream.read(&mut buffer).await.unwrap();
                if read == 0 {
                    break;
                }
                stream.write_all(&buffer[..read]).await.unwrap();
            }
        });

        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let user = uuid::Uuid::new_v4();
        let users = vec![UserSnapshot {
            uuid: user.to_string(),
            user_id: String::new(),
            ss2022_psk_b64: None,
            hysteria2_password: None,
        }];
        tokio::spawn(async move {
            let (stream, _) = proxy_listener.accept().await.unwrap();
            serve(
                stream,
                users,
                "endpoint-a".into(),
                "/xp-xhttp".into(),
                XmuxSettings::default(),
                Arc::new(crate::traffic::TrafficContext::fresh()),
                Arc::new(crate::vlan_hub::VlanHubRegistry::new()),
            )
            .await
            .unwrap();
        });

        let client = TcpStream::connect(proxy_addr).await.unwrap();
        let (mut sender, connection) = h2::client::handshake(client).await.unwrap();
        tokio::spawn(async move {
            let _ = connection.await;
        });
        let request = Request::builder()
            .method("POST")
            .uri("http://xhttp.test/xp-xhttp")
            .body(())
            .unwrap();
        let (response, mut body) = sender.send_request(request, false).unwrap();
        let header =
            encode_tcp_request(user, (&echo_addr.ip().to_string(), echo_addr.port()), &[]).unwrap();
        let payload = vec![42u8; 16384];
        let mut request_body = header;
        request_body.extend_from_slice(&payload);
        body.send_data(Bytes::from(request_body), true).unwrap();

        let mut response = response.await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "text/event-stream");
        assert_eq!(response.headers()["cache-control"], "no-store");
        assert_eq!(response.headers()["x-accel-buffering"], "no");
        let mut received = Vec::new();
        while let Some(chunk) = response.body_mut().data().await {
            received.extend_from_slice(&chunk.unwrap());
        }
        assert_eq!(&received[..2], &[0, 0]);
        assert_eq!(&received[2..], payload.as_slice());
    }

    #[tokio::test]
    async fn response_cancel_after_upload_eof_releases_silent_target_permit() {
        use tokio::sync::oneshot;
        use tokio::time::{Duration, timeout};

        let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target.local_addr().unwrap();
        let (half_closed_tx, half_closed_rx) = oneshot::channel();
        let (_hold_target_tx, hold_target_rx) = oneshot::channel::<()>();
        let target_task = tokio::spawn(async move {
            let (mut stream, _) = target.accept().await.unwrap();
            let mut received = Vec::new();
            stream.read_to_end(&mut received).await.unwrap();
            half_closed_tx.send(()).unwrap();
            // Keep the target silent and connected after the upload half-close.
            let _ = hold_target_rx.await;
            drop(stream);
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let user = uuid::Uuid::new_v4();
        let session = Arc::new(Mutex::new(
            StreamOneSession::new(
                "/xp-xhttp",
                XmuxSettings {
                    max_concurrency: 1,
                    ..XmuxSettings::default()
                },
            )
            .unwrap(),
        ));
        let server_session = session.clone();
        let server_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let service = service_fn(move |request| {
                handle_request(
                    request,
                    vec![UserSnapshot {
                        uuid: user.to_string(),
                        user_id: String::new(),
                        ss2022_psk_b64: None,
                        hysteria2_password: None,
                    }],
                    "endpoint-a".into(),
                    "/xp-xhttp".into(),
                    server_session.clone(),
                    Arc::new(crate::traffic::TrafficContext::fresh()),
                    Arc::new(crate::vlan_hub::VlanHubRegistry::new()),
                    Arc::new(tokio::sync::Semaphore::new(
                        MAX_VLAN_UNAUTH_HANDSHAKES_PER_H2,
                    )),
                )
            });
            let _ = http2::Builder::new(TokioExecutor::new())
                .serve_connection(TokioIo::new(stream), service)
                .await;
        });
        let client = TcpStream::connect(addr).await.unwrap();
        let (mut client, connection) = h2::client::handshake(client).await.unwrap();
        let client_task = tokio::spawn(async move {
            let _ = connection.await;
        });
        let request = Request::builder()
            .method("POST")
            .uri("http://xhttp.test/xp-xhttp")
            .body(())
            .unwrap();
        let (response, mut upload) = client.send_request(request, false).unwrap();
        let header = encode_tcp_request(
            user,
            (&target_addr.ip().to_string(), target_addr.port()),
            &[],
        )
        .unwrap();
        upload.send_data(Bytes::from(header), true).unwrap();
        let response = timeout(Duration::from_secs(1), response)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        timeout(Duration::from_secs(1), half_closed_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(session.lock().unwrap().active_streams(), 1);
        upload.send_reset(h2::Reason::CANCEL);
        drop(response);
        let released = timeout(Duration::from_millis(200), async {
            while session.lock().unwrap().active_streams() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await;
        client_task.abort();
        server_task.abort();
        target_task.abort();
        assert!(
            released.is_ok(),
            "cancelled response retained the silent target's permit"
        );
    }
}
