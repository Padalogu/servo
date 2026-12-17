/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The websocket handler has three main responsibilities:
//! 1) initiate the initial HTTP connection and process the response
//! 2) ensure any DOM requests for sending/closing are propagated to the network
//! 3) transmit any incoming messages/closing to the DOM
//!
//! In order to accomplish this, the handler uses a long-running loop that selects
//! over events from the network and events from the DOM, using async/await to avoid
//! the need for a dedicated thread per websocket.

use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::Poll;
use std::time::Duration;

use async_tungstenite::WebSocketStream;
use async_tungstenite::tokio::{TokioAdapter, client_async_with_config};
use bytes::Bytes;
use futures::stream::StreamExt;
use headers::{
    Authorization, Connection, HeaderMapExt, SecWebsocketKey, SecWebsocketVersion, Upgrade,
};
use http::header::{self, HeaderName, HeaderValue};
use http::{HeaderMap, Method, StatusCode, Uri, Version};
use http_body_util::{BodyExt, Empty};
use hyper::client::conn::http2;
use hyper::ext::Protocol;
use hyper::upgrade::OnUpgrade;
use hyper_util::rt::TokioIo;
use log::{debug, trace, warn};
use net_traits::request::{RequestBuilder, RequestMode};
use net_traits::{CookieSource, MessageData, WebSocketDomAction, WebSocketNetworkEvent};
use profile_traits::generic_callback::GenericCallback as ProfileGenericCallback;
use rustls_pki_types::ServerName;
use servo_base::generic_channel::CallbackSetter;
use servo_url::ServoUrl;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::select;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tungstenite::error::{Error, ProtocolError, UrlError};
use tungstenite::handshake::client::Response;
use tungstenite::protocol::{CloseFrame, Role};
use tungstenite::{ClientRequestBuilder, Message};

use crate::async_runtime::spawn_task;
use crate::connector::{TlsConfig, TokioExecutor, resolve_host_for_connect};
use crate::cookie::ServoCookie;
use crate::hosts::replace_host;
use crate::http_loader::HttpState;

/// Create a Request object for the initial HTTP request.
/// This request contains `Origin`, `Sec-WebSocket-Protocol`, `Authorization`,
/// and `Cookie` headers as appropriate.
/// Returns an error if any header values are invalid or tungstenite cannot create
/// the desired request.
pub fn create_handshake_request(
    request: RequestBuilder,
    http_state: Arc<HttpState>,
) -> Result<net_traits::request::Request, Error> {
    let origin = request.url.origin();

    let mut headers = HeaderMap::new();
    headers.insert(
        "Origin",
        HeaderValue::from_str(request.url.origin().ascii_serialization().as_ref())?,
    );

    let host = format!(
        "{}",
        origin
            .host()
            .ok_or_else(|| Error::Url(UrlError::NoHostName))?
    );
    headers.insert("Host", HeaderValue::from_str(&host)?);

    // https://websockets.spec.whatwg.org/#concept-websocket-establish
    // 3. Append (`Upgrade`, `websocket`) to request’s header list.
    headers.typed_insert(Upgrade::websocket());

    // 4. Append (`Connection`, `Upgrade`) to request’s header list.
    headers.typed_insert(Connection::upgrade());

    // 5. Let keyValue be a nonce consisting of a randomly selected 16-byte value that has been
    // forgiving-base64-encoded and isomorphic encoded.
    let mut nonce: [u8; 16] = [0; 16];
    rand::fill(&mut nonce);
    let sec_websocket_key_header: SecWebsocketKey = nonce.into();

    // 6. Append (`Sec-WebSocket-Key`, keyValue) to request’s header list.
    headers.typed_insert(sec_websocket_key_header);

    // 7. Append (`Sec-WebSocket-Version`, `13`) to request’s header list.
    headers.typed_insert(SecWebsocketVersion::V13);

    // 8. For each protocol in protocols, combine (`Sec-WebSocket-Protocol`, protocol) in request’s
    // header list.
    let protocols = match request.mode {
        RequestMode::WebSocket {
            ref protocols,
            original_url: _,
        } => protocols,
        _ => unreachable!("How did we get here?"),
    };
    if !protocols.is_empty() {
        let protocols = protocols.join(",");
        headers.insert("Sec-WebSocket-Protocol", HeaderValue::from_str(&protocols)?);
    }

    let mut cookie_jar = http_state.cookie_jar.write();
    cookie_jar.remove_expired_cookies_for_url(&request.url);
    if let Some(cookie_list) = cookie_jar.cookies_for_url(&request.url, CookieSource::HTTP) {
        headers.insert("Cookie", HeaderValue::from_str(&cookie_list)?);
    }

    if request.url.password().is_some() || request.url.username() != "" {
        headers.typed_insert(Authorization::basic(
            request.url.username(),
            request.url.password().unwrap_or(""),
        ));
    }
    Ok(request.headers(headers).build())
}

/// Process an HTTP response resulting from a WS handshake.
/// This ensures that any `Cookie` or HSTS headers are recognized.
/// Returns an error if the protocol selected by the handshake doesn't
/// match the list of provided protocols in the original request.
fn process_ws_response(
    http_state: &Arc<HttpState>,
    response: &Response,
    resource_url: &ServoUrl,
    protocols: &[String],
) -> Result<Option<String>, Error> {
    trace!("processing websocket http response for {}", resource_url);
    let mut protocol_in_use = None;
    if let Some(protocol_name) = response.headers().get("Sec-WebSocket-Protocol") {
        let protocol_name = protocol_name.to_str().unwrap_or("");
        if !protocols.is_empty() && !protocols.iter().any(|p| protocol_name == (*p)) {
            return Err(Error::Protocol(ProtocolError::InvalidHeader(Box::new(
                HeaderName::from_static("sec-websocket-protocol"),
            ))));
        }
        protocol_in_use = Some(protocol_name.to_string());
    }

    let mut jar = http_state.cookie_jar.write();
    let mut wrote_cookie = false;
    // TODO(eijebong): Replace thise once typed headers settled on a cookie impl
    for cookie in response.headers().get_all(header::SET_COOKIE) {
        let cookie_bytes = cookie.as_bytes();
        if !ServoCookie::is_valid_name_or_value(cookie_bytes) {
            continue;
        }
        if let Ok(s) = std::str::from_utf8(cookie_bytes) &&
            let Some(cookie) =
                ServoCookie::from_cookie_string(s, resource_url, CookieSource::HTTP)
        {
            jar.push(cookie, resource_url, CookieSource::HTTP);
            wrote_cookie = true;
        }
    }
    drop(jar);
    if wrote_cookie {
        http_state.cookie_version.bump();
        http_state.schedule_cookie_jar_persist();
    }

    http_state
        .hsts_list
        .write()
        .update_hsts_list_from_response(resource_url, response.headers());

    Ok(protocol_in_use)
}

#[derive(Debug)]
enum DomMsg {
    Send(Message),
    Close(Option<(u16, String)>),
}

/// Initialize a listener for DOM actions. These are routed from the IPC channel
/// to a tokio channel that the main WS client task uses to receive them.
fn setup_dom_listener(
    dom_action_receiver: CallbackSetter<WebSocketDomAction>,
    initiated_close: Arc<AtomicBool>,
) -> UnboundedReceiver<DomMsg> {
    let (sender, receiver) = unbounded_channel();

    dom_action_receiver.set_callback(move |message| {
        let dom_action = message.expect("Ws dom_action message to deserialize");
        trace!("handling WS DOM action: {:?}", dom_action);
        match dom_action {
            WebSocketDomAction::SendMessage(MessageData::Text(data)) => {
                if let Err(e) = sender.send(DomMsg::Send(Message::Text(data.into()))) {
                    warn!("Error sending websocket message: {:?}", e);
                }
            },
            WebSocketDomAction::SendMessage(MessageData::Binary(data)) => {
                if let Err(e) = sender.send(DomMsg::Send(Message::Binary(data.into()))) {
                    warn!("Error sending websocket message: {:?}", e);
                }
            },
            WebSocketDomAction::Close(code, reason) => {
                if initiated_close.fetch_or(true, Ordering::SeqCst) {
                    return;
                }
                let frame = code.map(move |c| (c, reason.unwrap_or_default()));
                if let Err(e) = sender.send(DomMsg::Close(frame)) {
                    warn!("Error closing websocket: {:?}", e);
                }
            },
        }
    });

    receiver
}

/// Listen for WS events from the DOM and the network until one side
/// closes the connection or an error occurs. Since this is an async
/// function that uses the select operation, it will run as a task
/// on the WS tokio runtime.
async fn run_ws_loop<S>(
    mut dom_receiver: UnboundedReceiver<DomMsg>,
    resource_event_sender: ProfileGenericCallback<WebSocketNetworkEvent>,
    mut stream: WebSocketStream<TokioAdapter<S>>,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        select! {
            dom_msg = dom_receiver.recv() => {
                trace!("processing dom msg: {:?}", dom_msg);
                let dom_msg = match dom_msg {
                    Some(msg) => msg,
                    None => break,
                };
                match dom_msg {
                    DomMsg::Send(m) => {
                        if let Err(e) = stream.send(m).await {
                            warn!("error sending websocket message: {:?}", e);
                        }
                    },
                    DomMsg::Close(frame) => {
                        if let Err(e) = stream.close(frame.map(|(code, reason)| {
                            CloseFrame {
                                code: code.into(),
                                reason: reason.into(),
                            }
                        })).await {
                            warn!("error closing websocket: {:?}", e);
                        }
                    },
                }
            }
            ws_msg = stream.next() => {
                trace!("processing WS stream: {:?}", ws_msg);
                let msg = match ws_msg {
                    Some(Ok(msg)) => msg,
                    Some(Err(e)) => {
                        warn!("Error in WebSocket communication: {:?}", e);
                        let _ = resource_event_sender.send(WebSocketNetworkEvent::Fail);
                        break;
                    },
                    None => {
                        warn!("Error in WebSocket communication");
                        let _ = resource_event_sender.send(WebSocketNetworkEvent::Fail);
                        break;
                    }
                };
                match msg {
                    Message::Text(s) => {
                        let message = MessageData::Text(s.as_str().to_owned());
                        if let Err(e) = resource_event_sender
                            .send(WebSocketNetworkEvent::MessageReceived(message))
                        {
                            warn!("Error sending websocket notification: {:?}", e);
                            break;
                        }
                    }

                    Message::Binary(v) => {
                        let message = MessageData::Binary(v.to_vec());
                        if let Err(e) = resource_event_sender
                            .send(WebSocketNetworkEvent::MessageReceived(message))
                        {
                            warn!("Error sending websocket notification: {:?}", e);
                            break;
                        }
                    }

                    Message::Ping(_) | Message::Pong(_) => {}

                    Message::Close(frame) => {
                        let (reason, code) = match frame {
                            Some(frame) => (frame.reason, Some(frame.code.into())),
                            None => ("".into(), None),
                        };
                        debug!("Websocket connection closing due to ({:?}) {}", code, reason);
                        let _ = resource_event_sender.send(WebSocketNetworkEvent::Close(
                            code,
                            reason.to_string(),
                        ));
                        break;
                    }

                    Message::Frame(_) => {
                        warn!("Unexpected websocket frame message");
                    }
                }
            }
        }
    }
}

enum H2ConnectError {
    ExtendedConnectUnsupported,
    Other(Error),
}

fn tls_server_name(url: &ServoUrl) -> Result<ServerName<'static>, Error> {
    let host = url.host_str().ok_or(Error::Url(UrlError::NoHostName))?;
    let trimmed = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    ServerName::try_from(trimmed.to_owned()).map_err(|e| {
        Error::Url(UrlError::UnableToConnect(format!(
            "Invalid TLS server name: {e}"
        )))
    })
}

fn build_http1_ws_request(
    original_url: &ServoUrl,
    client: &net_traits::request::Request,
) -> ClientRequestBuilder {
    let mut builder =
        ClientRequestBuilder::new(original_url.as_str().parse().expect("unable to parse URI"));
    for (key, value) in client.headers.iter() {
        builder = builder.with_header(
            key.as_str(),
            value
                .to_str()
                .expect("unable to convert header value to string"),
        );
    }
    builder
}

fn build_h2_connect_request(
    url: &ServoUrl,
    client: &net_traits::request::Request,
) -> Result<http::Request<Empty<Bytes>>, Error> {
    let host = url.host_str().ok_or(Error::Url(UrlError::NoHostName))?;
    let authority = match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    };
    let path_and_query = match url.query() {
        Some(query) => format!("{}?{}", url.path(), query),
        None => url.path().to_owned(),
    };
    let h2_scheme = match url.scheme() {
        "ws" | "http" => "http",
        _ => "https",
    };
    let uri = Uri::builder()
        .scheme(h2_scheme)
        .authority(authority.as_str())
        .path_and_query(path_and_query.as_str())
        .build()
        .map_err(|e| Error::Url(UrlError::UnableToConnect(e.to_string())))?;

    let mut builder = http::Request::builder()
        .method(Method::CONNECT)
        .uri(uri)
        .version(Version::HTTP_2);

    let headers = builder.headers_mut().expect("request builder has headers");
    let sec_ws_key = HeaderName::from_static("sec-websocket-key");
    for (key, value) in client.headers.iter() {
        if key == header::HOST ||
            key == header::CONNECTION ||
            key == header::UPGRADE ||
            *key == sec_ws_key
        {
            continue;
        }
        headers.append(key.clone(), value.clone());
    }

    let mut request = builder.body(Empty::<Bytes>::new())?;
    request
        .extensions_mut()
        .insert(Protocol::from_static("websocket"));
    Ok(request)
}

type H2WebSocketStream = WebSocketStream<TokioAdapter<TokioIo<hyper::upgrade::Upgraded>>>;

async fn start_h2_websocket(
    url: &ServoUrl,
    client: &net_traits::request::Request,
    tls_stream: TlsStream<TcpStream>,
) -> Result<
    (
        H2WebSocketStream,
        Response,
        http2::SendRequest<Empty<Bytes>>,
    ),
    H2ConnectError,
> {
    let request = build_h2_connect_request(url, client).map_err(H2ConnectError::Other)?;
    let (mut send_request, mut conn) = http2::Builder::new(TokioExecutor {})
        .initial_stream_window_size(4 * 1024 * 1024)
        .initial_connection_window_size(8 * 1024 * 1024)
        .handshake::<_, Empty<Bytes>>(TokioIo::new(tls_stream))
        .await
        .map_err(|e| H2ConnectError::Other(Error::Io(std::io::Error::other(e))))?;

    let wait_settings = poll_fn(|cx| {
        if conn.is_extended_connect_protocol_enabled() {
            return Poll::Ready(Ok(()));
        }
        match Pin::new(&mut conn).poll(cx) {
            Poll::Ready(Ok(())) => Poll::Ready(Err(H2ConnectError::ExtendedConnectUnsupported)),
            Poll::Ready(Err(err)) => {
                Poll::Ready(Err(if !conn.is_extended_connect_protocol_enabled() {
                    H2ConnectError::ExtendedConnectUnsupported
                } else {
                    H2ConnectError::Other(Error::Io(std::io::Error::other(err)))
                }))
            },
            Poll::Pending => {
                if conn.is_extended_connect_protocol_enabled() {
                    Poll::Ready(Ok(()))
                } else {
                    Poll::Pending
                }
            },
        }
    });
    match tokio::time::timeout(Duration::from_millis(300), wait_settings).await {
        Ok(Ok(())) => {},
        Ok(Err(err)) => return Err(err),
        Err(_elapsed) => {
            if !conn.is_extended_connect_protocol_enabled() {
                return Err(H2ConnectError::ExtendedConnectUnsupported);
            }
        },
    }

    let res = {
        let send_fut = async {
            send_request.ready().await?;
            send_request.send_request(request).await
        };
        tokio::pin!(send_fut);
        loop {
            select! {
                conn_res = &mut conn => {
                    return Err(if !conn.is_extended_connect_protocol_enabled() {
                        H2ConnectError::ExtendedConnectUnsupported
                    } else {
                        let io_err = match conn_res {
                            Ok(()) => std::io::Error::new(
                                std::io::ErrorKind::UnexpectedEof,
                                "HTTP/2 connection closed during WebSocket handshake",
                            ),
                            Err(err) => std::io::Error::other(err),
                        };
                        H2ConnectError::Other(Error::Io(io_err))
                    });
                },
                send_res = &mut send_fut => {
                    break match send_res {
                        Ok(res) => res,
                        Err(err) => {
                            return Err(if !conn.is_extended_connect_protocol_enabled() {
                                H2ConnectError::ExtendedConnectUnsupported
                            } else {
                                H2ConnectError::Other(Error::Io(std::io::Error::other(err)))
                            });
                        },
                    };
                },
            }
        }
    };

    spawn_task(async move {
        if let Err(err) = conn.await {
            debug!("HTTP/2 WebSocket connection ended: {err:?}");
        }
    });

    if res.status() != StatusCode::OK {
        let (parts, body) = res.into_parts();
        let body_bytes = body
            .collect()
            .await
            .ok()
            .map(|collected| collected.to_bytes().to_vec());
        let response = Response::from_parts(parts, body_bytes);
        return Err(H2ConnectError::Other(Error::Http(Box::new(response))));
    }

    let (mut parts, _body) = res.into_parts();
    let on_upgrade = parts
        .extensions
        .remove::<OnUpgrade>()
        .ok_or(H2ConnectError::Other(Error::Protocol(
            ProtocolError::HandshakeIncomplete,
        )))?;
    let response = Response::from_parts(parts, None);
    let upgraded = on_upgrade
        .await
        .map_err(|e| H2ConnectError::Other(Error::Io(std::io::Error::other(e))))?;
    let stream = WebSocketStream::from_raw_socket(
        TokioAdapter::new(TokioIo::new(upgraded)),
        Role::Client,
        None,
    )
    .await;
    Ok((stream, response, send_request))
}

fn finish_websocket_setup<S>(
    http_state: &Arc<HttpState>,
    resource_event_sender: ProfileGenericCallback<WebSocketNetworkEvent>,
    protocols: &[String],
    url: &ServoUrl,
    initiated_close: &Arc<AtomicBool>,
    dom_receiver: UnboundedReceiver<DomMsg>,
    stream: WebSocketStream<TokioAdapter<S>>,
    response: Response,
    h2_keepalive: Option<http2::SendRequest<Empty<Bytes>>>,
) -> Result<Response, Error>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let protocol_in_use = process_ws_response(http_state, &response, url, protocols)?;

    if !initiated_close.load(Ordering::SeqCst) {
        if resource_event_sender
            .send(WebSocketNetworkEvent::ConnectionEstablished { protocol_in_use })
            .is_err()
        {
            return Ok(response);
        }

        trace!("about to start ws loop for {}", url);
        spawn_task(async move {
            let _keep_h2 = h2_keepalive;
            run_ws_loop(dom_receiver, resource_event_sender, stream).await;
        });
    } else {
        trace!("client closed connection for {}, not running loop", url);
    }
    Ok(response)
}

/// Initiate a new async WS connection. Returns an error if the connection fails
/// for any reason, or if the response isn't valid. Otherwise, the endless WS
/// listening loop will be started.
pub(crate) async fn start_websocket(
    http_state: Arc<HttpState>,
    resource_event_sender: ProfileGenericCallback<WebSocketNetworkEvent>,
    protocols: &[String],
    client: &net_traits::request::Request,
    tls_config: TlsConfig,
    dom_action_receiver: CallbackSetter<WebSocketDomAction>,
) -> Result<Response, Error> {
    trace!("starting WS connection to {}", client.url());

    let initiated_close = Arc::new(AtomicBool::new(false));
    let dom_receiver = setup_dom_listener(dom_action_receiver, initiated_close.clone());

    let url = client.url();
    let host = replace_host(url.host_str().expect("URL has no host"));
    let mut net_url = client.url().into_url();
    net_url
        .set_host(Some(&host))
        .map_err(|e| Error::Url(UrlError::UnableToConnect(e.to_string())))?;

    let domain = net_url
        .host()
        .ok_or_else(|| Error::Url(UrlError::NoHostName))?;
    let port = net_url
        .port_or_known_default()
        .ok_or_else(|| Error::Url(UrlError::UnableToConnect("Unknown port".into())))?;

    let connect_host = domain.to_string();
    let addrs = resolve_host_for_connect(&connect_host, port)
        .await
        .map_err(Error::Io)?;
    let socket = TcpStream::connect(addrs.as_slice())
        .await
        .map_err(Error::Io)?;

    let mut original_url = client.original_url();
    if original_url.scheme() == "ws" && url.scheme() == "https" {
        original_url.as_mut_url().set_scheme("wss").unwrap();
    }

    if !url.is_secure_scheme() {
        let builder = build_http1_ws_request(&original_url, client);
        let (stream, response) = client_async_with_config(builder, socket, None).await?;
        return finish_websocket_setup(
            &http_state,
            resource_event_sender,
            protocols,
            &url,
            &initiated_close,
            dom_receiver,
            stream,
            response,
            None,
        );
    }

    let server_name = tls_server_name(&url)?;
    let connector = TlsConnector::from(Arc::new(tls_config.clone()));
    let tls_stream = connector
        .connect(server_name.clone(), socket)
        .await
        .map_err(Error::Io)?;

    if tls_stream.get_ref().1.alpn_protocol() == Some(b"h2") {
        match start_h2_websocket(&url, client, tls_stream).await {
            Ok((stream, response, send_request)) => {
                return finish_websocket_setup(
                    &http_state,
                    resource_event_sender,
                    protocols,
                    &url,
                    &initiated_close,
                    dom_receiver,
                    stream,
                    response,
                    Some(send_request),
                );
            },
            Err(H2ConnectError::ExtendedConnectUnsupported) => {
                debug!(
                    "HTTP/2 server does not advertise RFC 8441 Extended CONNECT for {url}, falling back to HTTP/1.1"
                );
                let mut fallback_tls_config = tls_config;
                fallback_tls_config.alpn_protocols = vec![b"http/1.1".to_vec()];
                let fallback_socket = TcpStream::connect(addrs.as_slice())
                    .await
                    .map_err(Error::Io)?;
                let fallback_connector = TlsConnector::from(Arc::new(fallback_tls_config));
                let fallback_tls_stream = fallback_connector
                    .connect(server_name, fallback_socket)
                    .await
                    .map_err(Error::Io)?;
                let builder = build_http1_ws_request(&original_url, client);
                let (stream, response) =
                    client_async_with_config(builder, fallback_tls_stream, None).await?;
                return finish_websocket_setup(
                    &http_state,
                    resource_event_sender,
                    protocols,
                    &url,
                    &initiated_close,
                    dom_receiver,
                    stream,
                    response,
                    None,
                );
            },
            Err(H2ConnectError::Other(err)) => return Err(err),
        }
    }

    let builder = build_http1_ws_request(&original_url, client);
    let (stream, response) = client_async_with_config(builder, tls_stream, None).await?;
    finish_websocket_setup(
        &http_state,
        resource_event_sender,
        protocols,
        &url,
        &initiated_close,
        dom_receiver,
        stream,
        response,
        None,
    )
}
