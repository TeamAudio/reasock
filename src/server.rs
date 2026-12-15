//! WebSocket server running off the main thread.
//!
//! Each connection gets its own thread. Incoming text frames are forwarded to
//! the main thread through the inbox channel; replies come back through a
//! per-connection outbox that the connection thread drains between reads.

use crate::config;
use crate::log::log;
use std::io::ErrorKind;
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::protocol::CloseFrame;
use tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tungstenite::http::StatusCode;
use tungstenite::{Error as WsError, Message};

pub type ConnId = u64;

pub enum Inbound {
    Connected { conn: ConnId, outbox: Outbox },
    /// `pending` holds the frame's calls in the connection's count of calls
    /// waiting, until it's dropped.
    Message { conn: ConnId, text: String, pending: Pending },
    Disconnected { conn: ConnId },
}

/// Most calls a connection may have waiting for the main thread.
const MAX_PENDING: usize = 32;
/// Room past `MAX_PENDING` kept for `audition.stop` and `audition.close`, so
/// a client can always silence the audition.
const CLEANUP_RESERVE: usize = 8;
/// Largest frame that may carry an audition call.
const MAX_AUDITION_FRAME: usize = 64 * 1024;
/// Most messages that may wait to be sent to a connection. A client that
/// falls further behind is disconnected.
const MAX_QUEUED: usize = 64;

#[derive(Default)]
struct OutboxState {
    queued: AtomicUsize,
    overflowed: AtomicBool,
}

/// Messages on their way to one connection.
#[derive(Clone)]
pub struct Outbox {
    sender: Sender<String>,
    /// None for local connections, which REAPER scripts drain themselves.
    state: Option<Arc<OutboxState>>,
}

impl Outbox {
    pub fn unbounded(sender: Sender<String>) -> Self {
        Self { sender, state: None }
    }

    /// Queues a message. False if the connection is gone, or has fallen too
    /// far behind; the caller should then drop the connection.
    pub fn send(&self, text: String) -> bool {
        if let Some(state) = &self.state {
            if state.queued.fetch_add(1, Ordering::SeqCst) >= MAX_QUEUED {
                state.queued.fetch_sub(1, Ordering::SeqCst);
                state.overflowed.store(true, Ordering::SeqCst);
                return false;
            }
        }
        self.sender.send(text).is_ok()
    }
}

/// One frame's calls, counted against its connection's limit until dropped,
/// whether the frame was handled, superseded, or lost to a panic.
pub struct Pending {
    counter: Arc<AtomicUsize>,
    calls: usize,
}

impl Pending {
    fn new(counter: &Arc<AtomicUsize>, calls: usize) -> Self {
        counter.fetch_add(calls, Ordering::SeqCst);
        Self {
            counter: counter.clone(),
            calls,
        }
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.counter.fetch_sub(self.calls, Ordering::SeqCst);
    }
}

/// What the server thread needs to know about a frame: its requests'
/// methods and ids (None for notifications), and whether it's a batch.
struct Frame {
    batch: bool,
    requests: Vec<(Option<String>, Option<serde_json::Value>)>,
}

impl Frame {
    /// None for text that isn't JSON; the main thread reports that.
    fn parse(text: &str) -> Option<Self> {
        let value: serde_json::Value = serde_json::from_str(text).ok()?;
        let request = |message: &serde_json::Value| {
            (
                message.get("method").and_then(|method| method.as_str()).map(str::to_owned),
                message.get("id").cloned(),
            )
        };
        Some(match &value {
            serde_json::Value::Array(messages) => Frame {
                batch: true,
                requests: messages.iter().map(request).collect(),
            },
            message => Frame {
                batch: false,
                requests: vec![request(message)],
            },
        })
    }

    fn has_audition(&self) -> bool {
        self.requests
            .iter()
            .any(|(method, _)| method.as_deref().is_some_and(|method| method.starts_with("audition.")))
    }

    /// Error replies for every request in the frame; None when they're all
    /// notifications.
    fn refuse(&self, reason: &str) -> Option<String> {
        let replies: Vec<serde_json::Value> = self
            .requests
            .iter()
            .filter_map(|(_, id)| id.clone())
            .map(|id| {
                let error = crate::protocol::RpcError::reason(&crate::protocol::OVERLOADED, reason);
                serde_json::from_str(&crate::protocol::error_reply(id, error)).expect("valid JSON")
            })
            .collect();
        match (self.batch, replies.len()) {
            (_, 0) => None,
            (false, _) => Some(replies[0].to_string()),
            (true, _) => Some(serde_json::Value::Array(replies).to_string()),
        }
    }
}

/// How many calls a frame may add to the connection's `pending` count, or
/// the reply refusing it (None: refuse silently, it was all notifications).
fn admit(text: &str, pending: usize) -> Result<usize, Option<String>> {
    let batch = text.trim_start().starts_with('[');
    let look = batch || text.len() > MAX_AUDITION_FRAME || pending >= MAX_PENDING;
    let frame = if look { Frame::parse(text) } else { None };
    let Some(frame) = frame else {
        return if pending >= MAX_PENDING + CLEANUP_RESERVE {
            Err(None)
        } else {
            Ok(1)
        };
    };
    if frame.batch && frame.has_audition() {
        return Err(frame.refuse("auditionInBatch"));
    }
    if text.len() > MAX_AUDITION_FRAME && frame.has_audition() {
        return Err(frame.refuse("tooLarge"));
    }
    let calls = frame.requests.len().max(1);
    if pending + calls > MAX_PENDING {
        let cleanup = !frame.batch
            && matches!(frame.requests[0].0.as_deref(), Some("audition.stop" | "audition.close"))
            && pending < MAX_PENDING + CLEANUP_RESERVE;
        if !cleanup {
            return Err(frame.refuse("tooManyCalls"));
        }
    }
    Ok(calls)
}

const PORTS: std::ops::RangeInclusive<u16> = 9670..=9679;
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// Binds a localhost port and starts accepting connections. Returns the port.
pub fn start(inbox: Sender<Inbound>) -> std::io::Result<u16> {
    let listener = bind()?;
    let port = listener.local_addr()?.port();
    thread::Builder::new()
        .name("reasock-accept".into())
        .spawn(move || accept_loop(listener, inbox))?;
    Ok(port)
}

fn bind() -> std::io::Result<TcpListener> {
    if let Some(port) = std::env::var("REASOCK_PORT")
        .ok()
        .and_then(|value| value.parse::<u16>().ok())
    {
        return TcpListener::bind(("127.0.0.1", port));
    }
    let mut last_error = None;
    for port in PORTS {
        match TcpListener::bind(("127.0.0.1", port)) {
            Ok(listener) => return Ok(listener),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| std::io::Error::other("no ports to try")))
}

fn accept_loop(listener: TcpListener, inbox: Sender<Inbound>) {
    let mut next_conn: ConnId = 1;
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let conn = next_conn;
                next_conn += 1;
                let inbox = inbox.clone();
                let spawned = thread::Builder::new()
                    .name(format!("reasock-conn-{conn}"))
                    .spawn(move || serve(conn, stream, inbox));
                if let Err(error) = spawned {
                    log!("conn {conn}: failed to spawn thread: {error}");
                }
            }
            Err(error) => log!("accept failed: {error}"),
        }
    }
}

/// Connection threads still running.
static ACTIVE: AtomicUsize = AtomicUsize::new(0);

/// Waits up to `timeout` for every connection thread to finish. Dropping a
/// connection's outbox makes its thread send a close frame and end.
pub fn wait_for_connections(timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while ACTIVE.load(Ordering::SeqCst) > 0 {
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(5));
    }
    true
}

fn serve(conn: ConnId, stream: TcpStream, inbox: Sender<Inbound>) {
    ACTIVE.fetch_add(1, Ordering::SeqCst);
    serve_connection(conn, stream, inbox);
    ACTIVE.fetch_sub(1, Ordering::SeqCst);
}

fn serve_connection(conn: ConnId, stream: TcpStream, inbox: Sender<Inbound>) {
    let _ = stream.set_nodelay(true);
    let check_origin = |request: &Request, response: Response| {
        let origin = request
            .headers()
            .get("origin")
            .map(|value| value.to_str().unwrap_or("(unreadable)"));
        if config::origin_allowed(origin, &config::load().allowed_origins) {
            return Ok(response);
        }
        log!(
            "conn {conn}: refused a connection from origin {}; add it to allowedOrigins in \
             ~/.reasock/config.json to allow it",
            origin.unwrap_or_default()
        );
        let mut refusal = ErrorResponse::new(Some("origin not allowed".into()));
        *refusal.status_mut() = StatusCode::FORBIDDEN;
        Err(refusal)
    };
    let mut ws = match tungstenite::accept_hdr(stream, check_origin) {
        Ok(ws) => ws,
        Err(error) => {
            log!("conn {conn}: handshake failed: {error}");
            return;
        }
    };
    // A short read timeout turns the blocking socket into a poll loop so the
    // same thread can also flush the outbox.
    let _ = ws.get_ref().set_read_timeout(Some(POLL_INTERVAL));
    // A client that stops reading mustn't hold this thread in a send forever.
    let _ = ws.get_ref().set_write_timeout(Some(WRITE_TIMEOUT));

    let (sender, outgoing) = mpsc::channel::<String>();
    let state = Arc::new(OutboxState::default());
    let outbox = Outbox {
        sender,
        state: Some(state.clone()),
    };
    let pending = Arc::new(AtomicUsize::new(0));
    if inbox.send(Inbound::Connected { conn, outbox }).is_err() {
        return;
    }
    log!("conn {conn}: connected");

    'session: loop {
        match ws.read() {
            Ok(Message::Text(text)) => {
                let text = text.as_str().to_owned();
                match admit(&text, pending.load(Ordering::SeqCst)) {
                    Ok(calls) => {
                        let pending = Pending::new(&pending, calls);
                        if inbox.send(Inbound::Message { conn, text, pending }).is_err() {
                            break;
                        }
                    }
                    Err(None) => {}
                    Err(Some(reply)) => {
                        if let Err(error) = ws.send(Message::text(reply)) {
                            log!("conn {conn}: send failed: {error}");
                            break;
                        }
                    }
                }
            }
            Ok(_) => {}
            Err(WsError::Io(error))
                if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(WsError::ConnectionClosed | WsError::AlreadyClosed) => break,
            Err(error) => {
                log!("conn {conn}: read failed: {error}");
                break;
            }
        }

        loop {
            match outgoing.try_recv() {
                Ok(text) => {
                    state.queued.fetch_sub(1, Ordering::SeqCst);
                    if let Err(error) = ws.send(Message::text(text)) {
                        log!("conn {conn}: send failed: {error}");
                        break 'session;
                    }
                }
                Err(TryRecvError::Empty) => break,
                // REAPER is shutting down, or dropped a client too slow to
                // keep up with its messages.
                Err(TryRecvError::Disconnected) => {
                    let frame = if state.overflowed.load(Ordering::SeqCst) {
                        CloseFrame {
                            code: CloseCode::Policy,
                            reason: "too many unread messages".into(),
                        }
                    } else {
                        CloseFrame {
                            code: CloseCode::Away,
                            reason: "REAPER is closing".into(),
                        }
                    };
                    let _ = ws.close(Some(frame));
                    let _ = ws.flush();
                    break 'session;
                }
            }
        }
        // Pushes out queued control frames (pongs, close replies).
        let _ = ws.flush();
    }

    log!("conn {conn}: disconnected");
    let _ = inbox.send(Inbound::Disconnected { conn });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reason(reply: &str) -> serde_json::Value {
        let reply: serde_json::Value = serde_json::from_str(reply).unwrap();
        let first = if reply.is_array() { reply[0].clone() } else { reply };
        first["error"]["data"]["reason"].clone()
    }

    #[test]
    fn ordinary_calls_are_admitted() {
        assert_eq!(admit(r#"{"jsonrpc":"2.0","id":1,"method":"project.get"}"#, 0), Ok(1));
    }

    #[test]
    fn batches_count_every_call() {
        let batch = r#"[{"jsonrpc":"2.0","id":1,"method":"a"},{"jsonrpc":"2.0","id":2,"method":"b"}]"#;
        assert_eq!(admit(batch, 0), Ok(2));
        assert_eq!(reason(&admit(batch, MAX_PENDING - 1).unwrap_err().unwrap()), "tooManyCalls");
    }

    #[test]
    fn audition_calls_are_not_batched() {
        let batch = r#"[{"jsonrpc":"2.0","id":1,"method":"audition.stop","params":{}}]"#;
        assert_eq!(reason(&admit(batch, 0).unwrap_err().unwrap()), "auditionInBatch");
    }

    #[test]
    fn large_audition_frames_are_refused() {
        let path = "a".repeat(MAX_AUDITION_FRAME);
        let call = format!(r#"{{"jsonrpc":"2.0","id":7,"method":"audition.play","params":{{"path":"{path}"}}}}"#);
        let reply = admit(&call, 0).unwrap_err().unwrap();
        assert_eq!(reason(&reply), "tooLarge");
        assert!(reply.contains(r#""id":7"#));
    }

    #[test]
    fn stop_and_close_get_the_reserved_lane() {
        let stop = r#"{"jsonrpc":"2.0","id":1,"method":"audition.stop","params":{}}"#;
        let get = r#"{"jsonrpc":"2.0","id":1,"method":"project.get"}"#;
        assert_eq!(admit(stop, MAX_PENDING), Ok(1));
        assert_eq!(reason(&admit(get, MAX_PENDING).unwrap_err().unwrap()), "tooManyCalls");
        assert!(admit(stop, MAX_PENDING + CLEANUP_RESERVE).is_err());
    }

    #[test]
    fn refused_notifications_get_no_reply() {
        let note = r#"{"jsonrpc":"2.0","method":"project.get"}"#;
        assert_eq!(admit(note, MAX_PENDING), Err(None));
    }

    #[test]
    fn pending_is_released_on_drop() {
        let counter = Arc::new(AtomicUsize::new(0));
        let pending = Pending::new(&counter, 3);
        assert_eq!(counter.load(Ordering::SeqCst), 3);
        drop(pending);
        assert_eq!(counter.load(Ordering::SeqCst), 0);
    }
}
