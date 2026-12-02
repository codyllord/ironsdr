//! The WebSocket connection: one background thread per server, reconnecting
//! with backoff. Waterfall lines and state land in `Shared` for the UI;
//! audio goes straight to the player so it doesn't wait on UI frames.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

use crate::audio::AudioSink;
use crate::proto::{self, Cmd, Frame, Spec, State};

/// Waterfall lines kept for the UI between paints. More than this means the
/// window was hidden or stalled; old lines are dropped so it stays live.
const MAX_ROWS: usize = 64;

#[derive(Debug, Clone, PartialEq)]
pub enum Status {
    Connecting,
    Connected,
    /// Waiting to retry, with the reason.
    Down(String),
}

pub struct Shared {
    pub status: Status,
    pub state: Option<State>,
    pub rows: VecDeque<Spec>,
    /// Latest channel level (dBFS) and squelch state, from audio frames.
    pub level: Option<(f32, bool)>,
    /// Bytes received, for a rate readout.
    pub rx_bytes: u64,
}

pub struct Conn {
    pub shared: Arc<Mutex<Shared>>,
    tx: mpsc::UnboundedSender<Cmd>,
    want_audio: Arc<AtomicBool>,
}

impl Conn {
    /// `server` is "host:port" (an http:// or ws:// prefix is tolerated).
    pub fn start(
        server: &str,
        password: &str,
        audio_on: bool,
        sink: AudioSink,
        repaint: egui::Context,
    ) -> Self {
        let shared = Arc::new(Mutex::new(Shared {
            status: Status::Connecting,
            state: None,
            rows: VecDeque::new(),
            level: None,
            rx_bytes: 0,
        }));
        let (tx, rx) = mpsc::unbounded_channel();
        let want_audio = Arc::new(AtomicBool::new(audio_on));
        let url = ws_url(server);
        let password = password.to_string();
        let (sh, wa) = (shared.clone(), want_audio.clone());
        std::thread::Builder::new()
            .name("sdr-net".into())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("tokio runtime");
                rt.block_on(run(url, password, rx, sh, wa, sink, repaint));
            })
            .expect("spawn net thread");
        Self {
            shared,
            tx,
            want_audio,
        }
    }

    pub fn send(&self, cmd: Cmd) {
        let _ = self.tx.send(cmd);
    }

    pub fn set_audio(&self, on: bool) {
        self.want_audio.store(on, Ordering::Relaxed);
        self.send(Cmd::Audio { on });
    }
}

pub fn ws_url(server: &str) -> String {
    let s = server.trim().trim_end_matches('/');
    let s = s
        .strip_prefix("http://")
        .or_else(|| s.strip_prefix("ws://"))
        .unwrap_or(s);
    format!("ws://{s}/api/v1/ws")
}

fn set_status(sh: &Mutex<Shared>, st: Status, ctx: &egui::Context) {
    sh.lock().unwrap().status = st;
    ctx.request_repaint();
}

async fn run(
    url: String,
    password: String,
    mut rx: mpsc::UnboundedReceiver<Cmd>,
    sh: Arc<Mutex<Shared>>,
    want_audio: Arc<AtomicBool>,
    sink: AudioSink,
    ctx: egui::Context,
) {
    let mut backoff = Duration::from_secs(1);
    loop {
        set_status(&sh, Status::Connecting, &ctx);
        let why = match session(&url, &password, &mut rx, &sh, &want_audio, &sink, &ctx).await {
            Ok(Ended::AppGone) => return,
            Ok(Ended::Closed) => {
                backoff = Duration::from_secs(1);
                "server closed the connection".to_string()
            }
            Err(e) => e,
        };
        sink.clear();
        {
            let mut s = sh.lock().unwrap();
            s.level = None;
            s.status = Status::Down(why);
        }
        ctx.request_repaint();
        // Wait out the backoff, but quit promptly if the app drops us.
        // Commands sent while down are dropped: they'd act on stale state.
        let sleep = tokio::time::sleep(backoff);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                _ = &mut sleep => break,
                c = rx.recv() => if c.is_none() { return },
            }
        }
        backoff = (backoff * 2).min(Duration::from_secs(10));
    }
}

enum Ended {
    Closed,
    AppGone,
}

async fn session(
    url: &str,
    password: &str,
    rx: &mut mpsc::UnboundedReceiver<Cmd>,
    sh: &Mutex<Shared>,
    want_audio: &AtomicBool,
    sink: &AudioSink,
    ctx: &egui::Context,
) -> Result<Ended, String> {
    let mut req = url
        .into_client_request()
        .map_err(|e| format!("bad address: {e}"))?;
    if !password.is_empty() {
        let v = HeaderValue::from_str(&format!("Bearer {password}"))
            .map_err(|_| "password has characters a header can't carry".to_string())?;
        req.headers_mut().insert("authorization", v);
    }
    let connect = tokio_tungstenite::connect_async(req);
    let (ws, _) = tokio::time::timeout(Duration::from_secs(8), connect)
        .await
        .map_err(|_| "connect timed out".to_string())?
        .map_err(|e| match e {
            WsError::Http(r) if r.status().as_u16() == 401 => {
                "password missing or wrong".to_string()
            }
            WsError::Http(r) => format!("server said {}", r.status()),
            e => e.to_string(),
        })?;
    let (mut wtx, mut wrx) = ws.split();
    set_status(sh, Status::Connected, ctx);
    if want_audio.load(Ordering::Relaxed) {
        send(&mut wtx, &Cmd::Audio { on: true }).await?;
    }

    loop {
        tokio::select! {
            msg = wrx.next() => {
                let msg = match msg {
                    None => return Ok(Ended::Closed),
                    Some(Err(e)) => return Err(e.to_string()),
                    Some(Ok(m)) => m,
                };
                match msg {
                    Message::Text(t) => {
                        match serde_json::from_str::<State>(&t) {
                            Ok(st) => {
                                let mut s = sh.lock().unwrap();
                                s.rx_bytes += t.len() as u64;
                                s.state = Some(st);
                            }
                            Err(e) => eprintln!("bad state json: {e}"),
                        }
                        ctx.request_repaint();
                    }
                    Message::Binary(b) => {
                        let len = b.len() as u64;
                        match proto::parse(&b) {
                            Some(Frame::Spec(spec)) => {
                                let mut s = sh.lock().unwrap();
                                s.rx_bytes += len;
                                s.rows.push_back(spec);
                                while s.rows.len() > MAX_ROWS {
                                    s.rows.pop_front();
                                }
                                drop(s);
                                ctx.request_repaint();
                            }
                            Some(Frame::Audio(a)) => {
                                {
                                    let mut s = sh.lock().unwrap();
                                    s.rx_bytes += len;
                                    s.level = Some((a.level_db, a.squelch_open));
                                }
                                if want_audio.load(Ordering::Relaxed) {
                                    sink.push(&a.pcm, a.rate);
                                }
                            }
                            None => {}
                        }
                    }
                    Message::Close(_) => return Ok(Ended::Closed),
                    _ => {}
                }
            }
            cmd = rx.recv() => match cmd {
                None => {
                    let _ = wtx.send(Message::Close(None)).await;
                    return Ok(Ended::AppGone);
                }
                Some(c) => send(&mut wtx, &c).await?,
            },
        }
    }
}

async fn send<S>(wtx: &mut S, cmd: &Cmd) -> Result<(), String>
where
    S: SinkExt<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    let json = serde_json::to_string(cmd).expect("commands serialise");
    wtx.send(Message::Text(json.into()))
        .await
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    #[test]
    fn urls() {
        assert_eq!(
            super::ws_url("sdr.example:8073"),
            "ws://sdr.example:8073/api/v1/ws"
        );
        assert_eq!(
            super::ws_url("http://sdr.lan:8073/"),
            "ws://sdr.lan:8073/api/v1/ws"
        );
    }
}
