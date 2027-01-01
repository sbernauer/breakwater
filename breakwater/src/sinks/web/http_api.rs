use std::{
    net::{IpAddr, SocketAddr},
    time::Duration,
};

use axum::{
    extract::{
        ConnectInfo, State, WebSocketUpgrade,
        ws::{Message, Utf8Bytes, WebSocket},
    },
    response::Response,
};
use futures::{SinkExt, StreamExt, stream::SplitSink};
use tokio::{sync::broadcast, time::Instant};
use tracing::trace;

use crate::sinks::web::state::{ChatRateLimiter, WebState};

/// Maximum length (in characters) of a chat username and message. Enforced server-side so a crafted
/// client can't bypass the frontend's `maxlength` and blow up the UI.
///
/// Note: If you change this value, please also change it in the frontend.
const MAX_CHAT_NAME_LEN: usize = 20;
const MAX_CHAT_MESSAGE_LEN: usize = 256;

/// Maximum size (in bytes) of a websocket message from a client. The server keeps a message in memory
/// until it is complete, so without a limit a few clients could use up all of it.
///
/// Chat messages are the only messages clients send. The additional 1 KiB is for the rest of the JSON,
/// such as the keys.
const MAX_CLIENT_MESSAGE_SIZE: usize =
    (MAX_CHAT_NAME_LEN + MAX_CHAT_MESSAGE_LEN) * MAX_JSON_BYTES_PER_CHAR + 1024;

/// JSON can escape a character as two UTF-16 surrogates, e.g. `\ud83d\ude00` for 😀
const MAX_JSON_BYTES_PER_CHAR: usize = 12;

/// The window over which the per-IP chat rate limit is applied.
const CHAT_RATE_LIMIT_WINDOW: Duration = Duration::from_mins(1);

/// Number of chat messages that are kept around and replayed to clients when they connect. Without
/// this the chat would be empty for everybody who didn't watch from the very beginning - including
/// clients that only briefly went away, as we close the websocket while a browser tab is hidden.
const CHAT_HISTORY_LEN: usize = 100;

/// Content type for JavaScript. Browsers refuse to run module scripts and workers that are served
/// as anything else.
const JAVASCRIPT: &str = "text/javascript; charset=utf-8";

/// The files making up the web UI, embedded into the binary, as `(path, content type, body)`.
///
/// Note: If you add a file to the `frontend` directory, please also add it here.
pub const FRONTEND_FILES: &[(&str, &str, &str)] = &[
    (
        "/",
        "text/html; charset=utf-8",
        include_str!("frontend/index.html"),
    ),
    (
        "/style.css",
        "text/css; charset=utf-8",
        include_str!("frontend/style.css"),
    ),
    ("/main.js", JAVASCRIPT, include_str!("frontend/main.js")),
    ("/util.js", JAVASCRIPT, include_str!("frontend/util.js")),
    (
        "/connection.js",
        JAVASCRIPT,
        include_str!("frontend/connection.js"),
    ),
    ("/canvas.js", JAVASCRIPT, include_str!("frontend/canvas.js")),
    (
        "/endpoints.js",
        JAVASCRIPT,
        include_str!("frontend/endpoints.js"),
    ),
    ("/stats.js", JAVASCRIPT, include_str!("frontend/stats.js")),
    ("/chat.js", JAVASCRIPT, include_str!("frontend/chat.js")),
    (
        "/frame-worker.js",
        JAVASCRIPT,
        include_str!("frontend/frame-worker.js"),
    ),
    (
        "/decode-worker.js",
        JAVASCRIPT,
        include_str!("frontend/decode-worker.js"),
    ),
];

pub async fn ws_handler(
    ws: WebSocketUpgrade,
    ConnectInfo(who): ConnectInfo<SocketAddr>,
    State(state): State<WebState>,
) -> Response {
    // `to_canonical` turns IPv4-mapped IPv6 addresses (which is what we get for legacy IP clients on
    // a dual-stack listener) back into plain IPv4 addresses, just like the Pixelflut server does.
    // Otherwise the same client would show up as `::ffff:1.2.3.4` in the chat, but as `1.2.3.4` in
    // the statistics.
    let ip = who.ip().to_canonical();

    limit_message_size(ws).on_upgrade(move |socket| handle_socket(socket, ip, state))
}

/// By default, clients can send messages of up to 64 MiB, in frames of up to 16 MiB
fn limit_message_size(ws: WebSocketUpgrade) -> WebSocketUpgrade {
    ws.max_message_size(MAX_CLIENT_MESSAGE_SIZE)
        .max_frame_size(MAX_CLIENT_MESSAGE_SIZE)
}

/// Serves the JSON messages (hello, statistics and chat) of one client. Frames have their own
/// websocket, see [`frames_ws_handler`].
async fn handle_socket(socket: WebSocket, ip: IpAddr, state: WebState) {
    // Split so we can read incoming chat messages and write outgoing stats/chat concurrently.
    let (mut sender, mut receiver) = socket.split();

    // Tell the client the canvas dimensions (so it can size the `<canvas>` and allocate
    // `ImageData`), the Pixelflut endpoints to advertise and the IP address we see it as - the
    // client can't know the latter itself, but wants to point out its own traffic in the statistics.
    let hello = serde_json::json!({
        "type": "hello",
        "width": state.width,
        "height": state.height,
        "advertised_endpoints": state.advertised_endpoints,
        "your_ip": ip,
        // So the client can cap its chat at the same number of messages that we replay on connect.
        "chat_history_len": CHAT_HISTORY_LEN,
    })
    .to_string();
    if sender.send(Message::Text(hello.into())).await.is_err() {
        return;
    }

    let mut stats_rx = state.stats_tx.subscribe();

    // Grab the chat history and subscribe to new messages in one go, i.e. while holding the lock.
    // Otherwise a message sent in between the two would either be missed or shown twice, as
    // `handle_incoming_chat` also records and broadcasts it while holding the lock.
    let (chat_history, mut chat_rx) = {
        let chat_history = state
            .chat_history
            .lock()
            .expect("chat history mutex poisoned");

        (
            chat_history.iter().cloned().collect::<Vec<_>>(),
            state.chat_tx.subscribe(),
        )
    };

    // Replay the recent messages, so that the chat isn't empty for clients that only join now.
    for message in chat_history {
        if sender.send(Message::Text(message)).await.is_err() {
            return;
        }
    }

    loop {
        tokio::select! {
            stats_msg = stats_rx.recv() => match stats_msg {
                Ok(json) => {
                    if sender.send(Message::Text(json)).await.is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => break,
            },
            chat_msg = chat_rx.recv() => match chat_msg {
                Ok(json) => {
                    if sender.send(Message::Text(json)).await.is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => break,
            },
            incoming = receiver.next() => match incoming {
                Some(Ok(Message::Text(text))) => handle_incoming_chat(&text, ip, &state, &mut sender).await,
                // Client closed the connection or errored.
                Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                // Ignore anything else the client might send (binary, ping, pong).
                Some(Ok(_)) => {}
            },
        }
    }
}

/// The frames get a websocket of their own, so that a client can stop receiving them (e.g. while
/// it shows something else than the canvas) and still get statistics and chat on `/ws`.
pub async fn frames_ws_handler(ws: WebSocketUpgrade, State(state): State<WebState>) -> Response {
    limit_message_size(ws).on_upgrade(move |socket| handle_frames_socket(socket, state))
}

/// Sends every compressed frame to the client. The frames are only encoded while at least one
/// client is subscribed, see `WebSink::encode_loop`.
async fn handle_frames_socket(socket: WebSocket, state: WebState) {
    let (mut sender, mut receiver) = socket.split();
    let mut frame_rx = state.frame_tx.subscribe();

    loop {
        tokio::select! {
            frame = frame_rx.recv() => match frame {
                Ok(frame) => {
                    if sender.send(Message::Binary(frame)).await.is_err() {
                        // Client disconnected.
                        break;
                    }
                }
                // This client fell behind: skip the dropped frames and continue with the newest one.
                // This is what throttles slow clients to a lower frame rate.
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    trace!(skipped, "web client lagging behind, dropping frames");
                }
                Err(broadcast::error::RecvError::Closed) => break,
            },
            // The client doesn't send us anything, but we need to notice when it goes away.
            incoming = receiver.next() => match incoming {
                Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                Some(Ok(_)) => {}
            },
        }
    }
}

/// Parses, validates and rate-limits an incoming chat message. On success it is broadcast to all
/// clients; if the sender hit the rate limit, a `chat_error` is sent back only to them.
async fn handle_incoming_chat(
    text: &str,
    ip: IpAddr,
    state: &WebState,
    sender: &mut SplitSink<WebSocket, Message>,
) {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
        return;
    };
    if value.get("type").and_then(serde_json::Value::as_str) != Some("chat") {
        return;
    }

    let name = value
        .get("name")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .trim();
    let message = value
        .get("text")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .trim();
    if name.is_empty() || message.is_empty() {
        return;
    }

    // Basic sanity caps so a single message can't blow up the UI.
    let name: String = name.chars().take(MAX_CHAT_NAME_LEN).collect();
    let message: String = message.chars().take(MAX_CHAT_MESSAGE_LEN).collect();

    match check_rate_limit(&state.chat_rate_limiter, ip, state.chat_rate_limit) {
        Ok(()) => {
            let json =
                serde_json::json!({ "type": "chat", "name": name, "text": message, "ip": ip });
            let serialized = Utf8Bytes::from(json.to_string());

            // Record and broadcast while holding the lock, see `handle_socket` for why.
            let mut chat_history = state
                .chat_history
                .lock()
                .expect("chat history mutex poisoned");
            if chat_history.len() >= CHAT_HISTORY_LEN {
                chat_history.pop_front();
            }
            chat_history.push_back(serialized.clone());

            // Ignore the error: it only means no clients are currently connected.
            let _ = state.chat_tx.send(serialized);
        }
        Err(recent) => {
            let json = serde_json::json!({
                "type": "chat_error",
                "text": format!(
                    "Your IP {ip} already sent {recent} messages in the last minute, limit is {}",
                    state.chat_rate_limit,
                ),
            });
            let _ = sender
                .send(Message::Text(Utf8Bytes::from(json.to_string())))
                .await;
        }
    }
}

/// Records a chat message for `ip` if it is within the per-IP rate limit.
///
/// Returns `Ok(())` if allowed (and records the message), or `Err(recent)` with the number of
/// messages already sent within [`CHAT_RATE_LIMIT_WINDOW`] if the limit has been reached.
fn check_rate_limit(limiter: &ChatRateLimiter, ip: IpAddr, limit: u32) -> Result<(), usize> {
    let now = Instant::now();
    let mut limiter = limiter.lock().expect("chat rate limiter mutex poisoned");
    let timestamps = limiter.entry(ip).or_default();

    // Drop timestamps that have aged out of the window.
    while timestamps
        .front()
        .is_some_and(|&t| now.duration_since(t) > CHAT_RATE_LIMIT_WINDOW)
    {
        timestamps.pop_front();
    }

    if timestamps.len() >= limit as usize {
        Err(timestamps.len())
    } else {
        timestamps.push_back(now);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        sync::{Arc, Mutex},
    };

    use axum::{Router, routing::get};
    use rstest::rstest;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        time::timeout,
    };

    use super::*;
    use crate::sinks::web::state::ChatHistory;

    const TIMEOUT: Duration = Duration::from_secs(5);

    /// Starts a server and opens a websocket connection to it
    async fn connect(path: &str) -> TcpStream {
        let state = WebState {
            frame_tx: broadcast::channel(1).0,
            stats_tx: broadcast::channel(1).0,
            chat_tx: broadcast::channel(1).0,
            chat_rate_limit: 1,
            chat_rate_limiter: Arc::new(Mutex::new(HashMap::new())),
            chat_history: ChatHistory::default(),
            width: 1,
            height: 1,
            advertised_endpoints: Vec::new(),
        };
        let app = Router::new()
            .route("/ws", get(ws_handler))
            .route("/ws/frames", get(frames_ws_handler))
            .with_state(state)
            .into_make_service_with_connect_info::<SocketAddr>();
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a free port should be available");
        let address = listener.local_addr().expect("the listener is bound");
        tokio::spawn(async move { axum::serve(listener, app).await });

        let mut stream = TcpStream::connect(address)
            .await
            .expect("the server is listening");
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
            Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: MDAwMDAwMDAwMDAwMDAwMA==\r\n\r\n"
        );
        stream
            .write_all(request.as_bytes())
            .await
            .expect("the server reads the request");
        stream
    }

    /// The header of a text message. The masking key is zero, so the payload doesn't need to be masked.
    fn message_header(len: usize) -> Vec<u8> {
        let mut header = vec![0x81, 0xff];
        header.extend((len as u64).to_be_bytes());
        header.extend([0; 4]);
        header
    }

    #[rstest]
    #[case("/ws")]
    #[case("/ws/frames")]
    #[tokio::test]
    async fn closes_connection_if_message_is_too_large(#[case] path: &str) {
        let mut stream = connect(path).await;

        // The server must not wait for the rest of the message
        stream
            .write_all(&message_header(MAX_CLIENT_MESSAGE_SIZE + 1))
            .await
            .expect("the server reads the header");

        // It doesn't matter how the connection ends, so ignore errors
        let _ = timeout(TIMEOUT, stream.read_to_end(&mut Vec::new()))
            .await
            .expect("the server should close the connection");
    }

    #[tokio::test]
    async fn accepts_longest_chat_message() {
        let mut stream = connect("/ws").await;

        // No character needs more bytes than an emoji that is escaped as two UTF-16 surrogates
        let escaped_emoji = r"\ud83d\ude00";
        let message = format!(
            r#"{{"type": "chat", "name": "{}", "text": "{}"}}"#,
            escaped_emoji.repeat(MAX_CHAT_NAME_LEN),
            escaped_emoji.repeat(MAX_CHAT_MESSAGE_LEN)
        );
        let mut input = message_header(message.len());
        input.extend(message.as_bytes());
        stream
            .write_all(&input)
            .await
            .expect("the server reads the message");

        let expected = "😀".repeat(MAX_CHAT_MESSAGE_LEN);
        let mut received = Vec::new();
        while !String::from_utf8_lossy(&received).contains(&expected) {
            let bytes_read = timeout(TIMEOUT, stream.read_buf(&mut received))
                .await
                .expect("the server should send the message to everybody")
                .expect("the connection should stay open");
            assert_ne!(bytes_read, 0, "the server closed the connection");
        }
    }
}
