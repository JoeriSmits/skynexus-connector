//! Client for GSX's local Remote API (WebSocket, wire protocol 1). Connects
//! and reads the hello (all detection needs), subscribes to `state` only
//! when GSX is read, and sends commands with ids `sn.<n>`. Messages leave
//! here cut down to what SkyNexus uses ([`super::msg`]): a raw one can be
//! 1.7 MB and is never kept. It knows what it last sent and why the socket
//! went, for the log.

use std::collections::VecDeque;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;

use super::detect::Hello;
use super::msg::{parse_hello, Msg};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// GSX says hello right after connecting; no hello in this time is Invalid.
const HELLO_TIMEOUT: Duration = Duration::from_secs(3);
/// Anything else before it is skipped, up to this many messages.
const HELLO_WITHIN: usize = 1_000;
/// Messages kept for `next` while a command waits; the oldest are dropped.
const BACKLOG_MAX: usize = 256;
/// After our Close frame, how long GSX gets to close its side.
const CLOSE_TIMEOUT: Duration = Duration::from_millis(500);
const SEND_TIMEOUT: Duration = Duration::from_secs(3);
const RESULT_TIMEOUT: Duration = Duration::from_secs(3);

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Why a command got no result.
#[derive(Debug, thiserror::Error)]
pub enum CommandError {
    #[error("timeout")]
    Timeout,
    /// GSX said meanwhile that it stops.
    #[error("GSX stopped")]
    Stopped,
    #[error("connection closed")]
    Closed,
    #[error("send failed ({0})")]
    Send(String),
}

/// GSX's answer to a command.
#[derive(Debug, Clone, PartialEq)]
pub struct CommandResult {
    pub ok: bool,
    /// GSX's error code when `ok` is false.
    pub code: Option<String>,
    pub message: Option<String>,
    /// The whole `result` message.
    pub raw: Value,
}

pub struct GsxClient {
    ws: Ws,
    next_id: u64,
    /// `state.get`s sent on this connection.
    gets: u64,
    /// Messages that arrived while a command waited for its result.
    backlog: VecDeque<Msg>,
    result_timeout: Duration,
    /// What was last sent, and when.
    sent: Option<(String, Instant)>,
    /// Why nothing can be read any more.
    gone: Option<String>,
}

impl GsxClient {
    /// Connects to `ws://127.0.0.1:port` and reads the hello; sends nothing.
    /// `Err(Hello::Refused)` when nobody answers. Otherwise the hello GSX
    /// sent, whatever came before it (`Invalid` when none came in time that
    /// we understand). Detection needs
    /// only this; [`GsxClient::subscribe`] starts the stream, and
    /// [`GsxClient::close`] says goodbye.
    pub async fn connect(port: u16) -> Result<(GsxClient, Hello), Hello> {
        let url = format!("ws://127.0.0.1:{port}");
        let ws = match tokio::time::timeout(CONNECT_TIMEOUT, tokio_tungstenite::connect_async(&url)).await {
            Ok(Ok((ws, _))) => ws,
            _ => return Err(Hello::Refused),
        };
        let mut c = GsxClient {
            ws,
            next_id: 0,
            gets: 0,
            backlog: VecDeque::new(),
            result_timeout: RESULT_TIMEOUT,
            sent: None,
            gone: None,
        };
        let first_hello = async {
            for _ in 0..HELLO_WITHIN {
                if let Some(h) = parse_hello(&c.read_json().await?) {
                    return Some(h);
                }
            }
            None
        };
        let hello = tokio::time::timeout(HELLO_TIMEOUT, first_hello).await;
        let hello = hello.ok().flatten().unwrap_or(Hello::Invalid);
        Ok((c, hello))
    }

    /// Subscribes to the `state` channel and asks for a snapshot, which then
    /// arrives through `next`. Only for an open hello ([`Hello::open`]).
    pub async fn subscribe(&mut self) -> anyhow::Result<()> {
        self.send(&json!({"type":"subscribe","id":"subscribe","channels":["state"]}))
            .await?;
        self.state_get().await
    }

    /// Asks for a snapshot; its result is not waited for.
    pub async fn state_get(&mut self) -> anyhow::Result<()> {
        self.gets += 1;
        let id = format!("state.get.{}", self.gets);
        self.send(&json!({"type":"command","id":id,"verb":"state.get","args":{}}))
            .await
    }

    /// Sends a Close frame (time-boxed), reads what GSX still had on its way
    /// until it closes too (bounded), and drops the socket. A socket dropped
    /// with unread data is reset on Windows, and the Close frame with it.
    pub async fn close(mut self) {
        let _ = tokio::time::timeout(SEND_TIMEOUT, self.ws.close(None)).await;
        let drain = async { while let Some(Ok(_)) = self.ws.next().await {} };
        let _ = tokio::time::timeout(CLOSE_TIMEOUT, drain).await;
    }

    /// What was last sent to GSX and how long ago, for the log.
    pub fn last_sent(&self) -> String {
        match &self.sent {
            Some((what, at)) => format!("{what}, {:.1} s before", at.elapsed().as_secs_f32()),
            None => "nothing".into(),
        }
    }

    /// When something was last sent to GSX.
    pub fn sent_at(&self) -> Option<Instant> {
        self.sent.as_ref().map(|(_, at)| *at)
    }

    /// Why the connection is gone, for the log; only after `next` said so.
    pub fn gone(&self) -> &str {
        self.gone.as_deref().unwrap_or("-")
    }

    async fn send(&mut self, v: &Value) -> anyhow::Result<()> {
        let what = v.get("verb").or(v.get("type")).and_then(Value::as_str);
        self.sent = Some((what.unwrap_or("-").to_string(), Instant::now()));
        let sent = self.ws.send(Message::text(v.to_string()));
        tokio::time::timeout(SEND_TIMEOUT, sent)
            .await
            .map_err(|_| anyhow::anyhow!("send timeout"))??;
        Ok(())
    }

    /// Next JSON text message; skips pings, binary and non-JSON text.
    /// None when the connection is gone.
    async fn read_json(&mut self) -> Option<Value> {
        loop {
            let gone = match self.ws.next().await {
                Some(Ok(Message::Text(t))) => {
                    if let Ok(v) = serde_json::from_str::<Value>(&t) {
                        return Some(v);
                    }
                    continue;
                }
                Some(Ok(Message::Ping(p))) => {
                    let _ = self.ws.send(Message::Pong(p)).await;
                    continue;
                }
                Some(Ok(Message::Close(None))) => "closed by GSX".to_string(),
                Some(Ok(Message::Close(Some(f)))) => format!("closed by GSX, code {}", u16::from(f.code)),
                Some(Ok(_)) => continue,
                Some(Err(e)) => e.to_string(),
                None => "ended".to_string(),
            };
            // The first reason is the one: what comes after it follows from it.
            self.gone.get_or_insert(gone);
            return None;
        }
    }

    /// The next message from GSX; None when the connection closed.
    pub async fn next(&mut self) -> Option<Msg> {
        if let Some(m) = self.kept() {
            return Some(m);
        }
        self.read_json().await.map(|v| Msg::parse(&v))
    }

    /// A message kept while a command waited, if any is left.
    pub fn kept(&mut self) -> Option<Msg> {
        self.backlog.pop_front()
    }

    /// The next message that is already here: `Ok(None)` when there is none,
    /// `Err` when the connection closed.
    pub async fn ready(&mut self) -> Result<Option<Msg>, CommandError> {
        tokio::select! {
            biased;
            m = self.next() => m.map(Some).ok_or(CommandError::Closed),
            _ = std::future::ready(()) => Ok(None),
        }
    }

    #[cfg(test)]
    pub(crate) fn set_result_timeout(&mut self, d: Duration) {
        self.result_timeout = d;
    }

    /// Sends `verb` with `args` and waits for the `result` with the same id.
    /// Other messages in the meantime are kept for `next`; one that says GSX
    /// stops ends the wait.
    pub async fn command(&mut self, verb: &str, args: Value) -> Result<CommandResult, CommandError> {
        self.next_id += 1;
        let id = format!("sn.{}", self.next_id);
        self.send(&json!({"type":"command","id":id,"verb":verb,"args":args}))
            .await
            .map_err(|e| CommandError::Send(e.to_string()))?;
        let limit = self.result_timeout;
        let wait = async {
            loop {
                let v = self.read_json().await.ok_or(CommandError::Closed)?;
                let is_ours = v.get("type").and_then(Value::as_str) == Some("result")
                    && v.get("id").and_then(Value::as_str) == Some(id.as_str());
                if is_ours {
                    return Ok(v);
                }
                let m = Msg::parse(&v);
                if m == Msg::Other {
                    continue;
                }
                if self.backlog.len() >= BACKLOG_MAX {
                    self.backlog.pop_front();
                }
                let stops = m.stops();
                self.backlog.push_back(m);
                if stops {
                    return Err(CommandError::Stopped);
                }
            }
        };
        let raw = match tokio::time::timeout(limit, wait).await {
            Ok(r) => r?,
            Err(_) => return Err(CommandError::Timeout),
        };
        let err = raw.get("error");
        let text = |k: &str| err.and_then(|e| e.get(k)).and_then(Value::as_str).map(str::to_string);
        Ok(CommandResult {
            ok: raw.get("ok").and_then(Value::as_bool).unwrap_or(false),
            code: text("code"),
            message: text("message"),
            raw,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    type ServerWs = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

    async fn server<F, Fut>(f: F) -> u16
    where
        F: FnOnce(ServerWs) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send,
    {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (s, _) = l.accept().await.unwrap();
            f(tokio_tungstenite::accept_async(s).await.unwrap()).await;
        });
        port
    }

    async fn text(ws: &mut ServerWs) -> Value {
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(t))) => return serde_json::from_str(&t).unwrap(),
                Some(Ok(_)) => {}
                gone => panic!("the client is gone: {gone:?}"),
            }
        }
    }

    use super::super::fixtures;

    /// The hello GSX really sends, before it runs.
    fn hello() -> Message {
        Message::text(fixtures::board().lines[0].msg.to_string())
    }

    #[tokio::test]
    async fn refused_port_is_refused() {
        fixtures::limit(async {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = l.local_addr().unwrap().port();
            drop(l);
            assert!(matches!(GsxClient::connect(port).await, Err(Hello::Refused)));
        })
        .await;
    }

    #[tokio::test]
    async fn subscribe_asks_for_state_only_then_a_snapshot() {
        fixtures::limit(async {
            let port = server(|mut ws| async move {
                ws.send(hello()).await.unwrap();
                let a = text(&mut ws).await;
                let b = text(&mut ws).await;
                assert_eq!(a["type"], "subscribe");
                assert_eq!(a["channels"], json!(["state"]));
                assert_eq!(b["verb"], "state.get");
                let snap = fixtures::board().snapshot_at(60_000);
                ws.send(Message::text(snap.to_string())).await.unwrap();
                let c = text(&mut ws).await;
                assert_eq!((&b["id"], &c["id"]), (&json!("state.get.1"), &json!("state.get.2")));
                let _ = ws.next().await;
            })
            .await;
            let (mut c, hello) = GsxClient::connect(port).await.unwrap_or_else(|_| panic!("refused"));
            let want = Hello::Valid {
                protocol: 1,
                auth_required: false,
                gsx_running: false,
            };
            assert_eq!(hello, want);
            c.subscribe().await.unwrap();
            assert!(matches!(c.next().await, Some(Msg::Update(_))));
            c.state_get().await.unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn connect_sends_nothing_and_close_sends_a_close_frame() {
        fixtures::limit(async {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let port = server(|mut ws| async move {
                ws.send(hello()).await.unwrap();
                let mut got = vec![];
                while let Some(Ok(m)) = ws.next().await {
                    got.push(m);
                }
                let _ = tx.send(got);
            })
            .await;
            let (c, hello) = GsxClient::connect(port).await.unwrap_or_else(|_| panic!("refused"));
            assert!(matches!(hello, Hello::Valid { .. }));
            c.close().await;
            let got = rx.await.unwrap();
            assert_eq!(got.len(), 1, "{got:?}");
            assert!(matches!(got[0], Message::Close(_)), "{got:?}");
        })
        .await;
    }

    #[tokio::test]
    async fn frames_before_the_hello_are_skipped() {
        fixtures::limit(async {
            let port = server(|mut ws| async move {
                for m in fixtures::garbage() {
                    ws.send(Message::text(m.to_string())).await.unwrap();
                }
                ws.send(Message::text("not json")).await.unwrap();
                ws.send(Message::binary(vec![1u8, 2])).await.unwrap();
                let snap = fixtures::board().snapshot_at(60_000);
                ws.send(Message::text(snap.to_string())).await.unwrap();
                ws.send(hello()).await.unwrap();
                let _ = ws.next().await;
            })
            .await;
            let (_c, hello) = GsxClient::connect(port).await.unwrap_or_else(|_| panic!("refused"));
            assert_eq!(hello.open(), Some(false));
        })
        .await;
    }

    #[tokio::test]
    async fn frames_without_end_and_no_hello_is_invalid() {
        fixtures::limit(async {
            let port = server(|mut ws| async move {
                // Faster than they are read, and never a hello.
                while ws.send(Message::text(r#"{"type":"patch"}"#)).await.is_ok() {}
            })
            .await;
            let (_c, hello) = GsxClient::connect(port).await.unwrap_or_else(|_| panic!("refused"));
            assert_eq!(hello, Hello::Invalid);
        })
        .await;
    }

    #[tokio::test]
    async fn malformed_hello_is_invalid() {
        fixtures::limit(async {
            for bad in ["not json", r#"{"type":"hello"}"#, r#"{"type":"patch"}"#] {
                let port = server(move |mut ws| async move {
                    ws.send(Message::text(bad)).await.unwrap();
                    let _ = ws.close(None).await;
                })
                .await;
                let (_c, hello) = GsxClient::connect(port).await.unwrap_or_else(|_| panic!("refused"));
                assert_eq!(hello, Hello::Invalid, "{bad}");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn auth_required_hello_does_not_subscribe() {
        fixtures::limit(async {
            let port = server(|mut ws| async move {
                let h = r#"{"type":"hello","protocol":1,"engine":"couatl","authRequired":true}"#;
                ws.send(Message::text(h)).await.unwrap();
                let got = tokio::time::timeout(Duration::from_millis(300), ws.next()).await;
                assert!(got.is_err() || !matches!(got, Ok(Some(Ok(Message::Text(_))))));
            })
            .await;
            let (_c, hello) = GsxClient::connect(port).await.unwrap_or_else(|_| panic!("refused"));
            assert!(matches!(
                hello,
                Hello::Valid {
                    auth_required: true,
                    ..
                }
            ));
        })
        .await;
    }

    #[tokio::test]
    async fn command_matches_its_result_and_keeps_other_messages() {
        fixtures::limit(async {
            let port = server(|mut ws| async move {
                ws.send(hello()).await.unwrap();
                text(&mut ws).await;
                text(&mut ws).await;
                let cmd = text(&mut ws).await;
                assert_eq!(cmd["id"], "sn.1");
                assert_eq!(cmd["verb"], "gate.select");
                assert_eq!(cmd["args"]["gate"], "D 7");
                for m in [
                    r#"{"type":"patch","path":"/state","value":1}"#,
                    r#"{"type":"patch","path":"/services","value":[]}"#,
                    r#"{"type":"result","id":"other","ok":true}"#,
                    r#"{"type":"event","topic":"engine","gsxRunning":true}"#,
                ] {
                    ws.send(Message::text(m)).await.unwrap();
                }
                let r = r#"{"type":"result","id":"sn.1","ok":false,"error":{"code":"not_found","message":"m"}}"#;
                ws.send(Message::text(r)).await.unwrap();
                let _ = ws.next().await;
            })
            .await;
            let (mut c, _) = GsxClient::connect(port).await.unwrap_or_else(|_| panic!("refused"));
            c.subscribe().await.unwrap();
            let r = c.command("gate.select", json!({"gate":"D 7"})).await.unwrap();
            assert!(!r.ok);
            assert_eq!(r.code.as_deref(), Some("not_found"));
            // `state` too: the gate probe looks at it.
            assert!(matches!(c.next().await, Some(Msg::Update(u)) if u.spot.as_ref().is_some_and(|s| s.state == Some(Some(1)))));
            assert!(matches!(c.next().await, Some(Msg::Update(_))));
            assert_eq!(
                c.next().await,
                Some(Msg::Engine {
                    on: true,
                    restarting: false
                })
            );
        })
        .await;
    }

    #[tokio::test]
    async fn command_times_out_without_a_result() {
        fixtures::limit(async {
            let port = server(|mut ws| async move {
                ws.send(hello()).await.unwrap();
                while ws.next().await.is_some() {}
            })
            .await;
            let (mut c, _) = GsxClient::connect(port).await.unwrap_or_else(|_| panic!("refused"));
            c.result_timeout = Duration::from_millis(200);
            let e = c.command("menu.close", json!({})).await.unwrap_err();
            assert!(matches!(e, CommandError::Timeout), "{e}");
        })
        .await;
    }

    #[tokio::test]
    async fn backlog_is_capped_dropping_the_oldest() {
        fixtures::limit(async {
            let port = server(|mut ws| async move {
                ws.send(hello()).await.unwrap();
                text(&mut ws).await;
                text(&mut ws).await;
                text(&mut ws).await;
                for n in 0..300 {
                    let p = format!(r#"{{"type":"patch","path":"/simbrief","value":{{"gen":{n}}}}}"#);
                    ws.send(Message::text(p)).await.unwrap();
                }
                ws.send(Message::text(r#"{"type":"result","id":"sn.1","ok":true}"#))
                    .await
                    .unwrap();
                let _ = ws.next().await;
            })
            .await;
            let (mut c, _) = GsxClient::connect(port).await.unwrap_or_else(|_| panic!("refused"));
            c.subscribe().await.unwrap();
            c.command("menu.close", json!({})).await.unwrap();
            assert_eq!(c.backlog.len(), BACKLOG_MAX);
            let Some(Msg::Update(u)) = c.next().await else {
                panic!("no update");
            };
            assert_eq!(u.simbrief.unwrap().unwrap().gen, Some(300 - BACKLOG_MAX as u64));
        })
        .await;
    }
}
