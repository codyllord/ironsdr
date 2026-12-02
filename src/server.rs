//! HTTP + WebSocket API. Versioned under /api/v1 so a desktop client can use
//! the same endpoints as the web page.
//!
//!   GET  /api/v1/health   {"ok": true}, no auth (for monitoring)
//!   GET  /api/v1/state    current RadioState (JSON)
//!   POST /api/v1/control  one RadioCommand (JSON), e.g. {"cmd":"tune","hz":100100000}
//!   GET  /api/v1/recordings         finished recordings, newest first
//!   DELETE /api/v1/recordings/{name}
//!   GET  /recordings/{name}/{file}  download (audio.wav, *.sigmf-data/-meta, info.json)
//!   GET  /api/v1/devices  configured devices + a fresh scan of what's plugged in
//!   PUT  /api/v1/devices  {devices, default_device}: save to the config file and apply
//!   GET  /api/v1/auth     {enabled, role, anonymous}; POST /api/v1/login {password}; POST /api/v1/logout
//!
//! With `[auth]` configured, every route checks the caller's role (auth.rs):
//! the page and login are public, watching/listening/recordings need `view`,
//! everything that changes something needs `control`.
//!   GET  /api/v1/ws       WebSocket: server sends RadioState as text frames
//!                         and binary waterfall ("SPEC", spectrum.rs) and audio
//!                         ("AUDI", radio.rs) frames. Client sends RadioCommand
//!                         JSON as text, plus {"cmd":"audio","on":bool} to
//!                         start/stop its own audio stream.

use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Request, State};
use axum::http::{header, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::Extension;
use axum::{Json, Router};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use tokio::sync::{broadcast, watch};
use tower_http::services::ServeDir;
use tracing::{debug, info};

use crate::auth::{Auth, Role};
use crate::config::{DeviceConfig, QmxConfig};
use crate::discover::Detected;
use crate::radio::{RadioCommand, RadioState};
use crate::recorder::{dir_size, list_dirs, RecordingInfo};
use crate::source::SourceKind;

#[derive(Clone)]
pub struct AppState {
    pub cmd_tx: Sender<RadioCommand>,
    pub state_rx: watch::Receiver<RadioState>,
    pub frame_tx: broadcast::Sender<Bytes>,
    pub audio_tx: broadcast::Sender<Bytes>,
    pub rec_dir: PathBuf,
    pub config_path: PathBuf,
    /// Configured devices and the default one, as last saved.
    pub devices: Arc<Mutex<(Vec<DeviceConfig>, String)>>,
    pub auth: Arc<Auth>,
    /// Held while a failed login waits, so guesses are one a second.
    pub login_gate: Arc<tokio::sync::Mutex<()>>,
}

/// Per-connection messages that aren't radio commands.
#[derive(serde::Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum ClientCommand {
    Audio { on: bool },
}

pub fn router(app: AppState, static_dir: Option<&str>) -> Router {
    let r = Router::new()
        .route("/api/v1/health", get(health))
        .route("/api/v1/state", get(get_state))
        .route("/api/v1/control", post(control))
        .route("/api/v1/ws", get(ws_upgrade))
        .route("/api/v1/recordings", get(list_recordings))
        .route("/api/v1/recordings/{name}", delete(delete_recording))
        .route("/api/v1/devices", get(get_devices).put(put_devices))
        .route("/api/v1/auth", get(whoami))
        .route("/api/v1/login", post(login))
        .route("/api/v1/logout", post(logout))
        .nest_service("/recordings", ServeDir::new(&app.rec_dir));
    let r = match static_dir {
        Some(dir) => r.fallback_service(ServeDir::new(dir)),
        None => r.fallback(crate::assets::serve),
    };
    r.layer(middleware::from_fn_with_state(app.clone(), guard))
        .with_state(app)
}

/// Role each route needs.
fn required(method: &Method, path: &str) -> Role {
    match path {
        "/api/v1/health" | "/api/v1/auth" | "/api/v1/login" | "/api/v1/logout" => Role::None,
        "/api/v1/state" | "/api/v1/ws" => Role::View,
        "/api/v1/recordings" if method == Method::GET => Role::View,
        p if p.starts_with("/recordings/") => Role::View,
        p if p.starts_with("/api/") => Role::Control,
        _ => Role::None, // the page itself, so it can show the login
    }
}

async fn guard(State(app): State<AppState>, mut req: Request, next: Next) -> Response {
    let role = app.auth.role(req.headers());
    let need = required(req.method(), req.uri().path());
    if role < need {
        let code = if role == Role::None {
            StatusCode::UNAUTHORIZED
        } else {
            StatusCode::FORBIDDEN
        };
        return (
            code,
            if role == Role::None {
                "log in first"
            } else {
                "view-only login"
            },
        )
            .into_response();
    }
    req.extensions_mut().insert(role);
    next.run(req).await
}

async fn health() -> Response {
    axum::Json(serde_json::json!({"ok": true})).into_response()
}

#[derive(serde::Serialize)]
struct WhoAmI {
    enabled: bool,
    role: Role,
    anonymous: Role,
}

async fn whoami(State(app): State<AppState>, Extension(role): Extension<Role>) -> Json<WhoAmI> {
    Json(WhoAmI {
        enabled: app.auth.enabled(),
        role,
        anonymous: app.auth.anonymous(),
    })
}

#[derive(serde::Deserialize)]
struct Login {
    password: String,
}

async fn login(State(app): State<AppState>, Json(l): Json<Login>) -> Response {
    let role = app.auth.check_password(&l.password);
    if role == Role::None || !app.auth.enabled() {
        let _gate = app.login_gate.lock().await;
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        info!("failed login");
        return (StatusCode::UNAUTHORIZED, "wrong password").into_response();
    }
    info!(?role, "login");
    let cookie = crate::auth::session_cookie(&app.auth.issue(role));
    (
        [(header::SET_COOKIE, cookie)],
        Json(serde_json::json!({ "role": role })),
    )
        .into_response()
}

async fn logout() -> Response {
    (
        [(header::SET_COOKIE, crate::auth::clear_cookie())],
        StatusCode::NO_CONTENT,
    )
        .into_response()
}

async fn get_state(State(app): State<AppState>) -> Json<RadioState> {
    Json(app.state_rx.borrow().clone())
}

async fn control(State(app): State<AppState>, Json(cmd): Json<RadioCommand>) -> Response {
    match app.cmd_tx.send(cmd) {
        Ok(()) => StatusCode::ACCEPTED.into_response(),
        Err(_) => (StatusCode::SERVICE_UNAVAILABLE, "radio thread is gone").into_response(),
    }
}

async fn ws_upgrade(
    ws: WebSocketUpgrade,
    State(app): State<AppState>,
    Extension(role): Extension<Role>,
) -> Response {
    ws.on_upgrade(move |socket| client(socket, app, role))
}

async fn client(socket: WebSocket, app: AppState, role: Role) {
    let (mut tx, mut rx) = socket.split();
    let mut frames = app.frame_tx.subscribe();
    let mut state = app.state_rx.clone();
    state.mark_changed(); // send the current state straight away
    let mut audio: Option<broadcast::Receiver<Bytes>> = None;
    let (audio_ctl_tx, mut audio_ctl_rx) = tokio::sync::mpsc::unbounded_channel::<bool>();
    info!(
        "client connected ({} watching)",
        app.frame_tx.receiver_count()
    );

    let send = async {
        loop {
            let msg = tokio::select! {
                changed = state.changed() => {
                    if changed.is_err() { break; }
                    let json = serde_json::to_string(&*state.borrow_and_update()).expect("state serialises");
                    Message::Text(json.into())
                }
                frame = frames.recv() => match frame {
                    Ok(f) => Message::Binary(f),
                    // A slow client just misses waterfall lines.
                    Err(broadcast::error::RecvError::Lagged(n)) => { debug!("client lagged {n} frames"); continue; }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                chunk = recv_audio(&mut audio) => match chunk {
                    Ok(a) => Message::Binary(a),
                    Err(broadcast::error::RecvError::Lagged(n)) => { debug!("client lagged {n} audio chunks"); continue; }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                Some(on) = audio_ctl_rx.recv() => {
                    audio = on.then(|| app.audio_tx.subscribe());
                    info!("client audio {}", if on { "on" } else { "off" });
                    continue;
                }
            };
            if tx.send(msg).await.is_err() {
                break;
            }
        }
    };

    let recv = async {
        while let Some(Ok(msg)) = rx.next().await {
            match msg {
                Message::Text(t) => {
                    if let Ok(ClientCommand::Audio { on }) = serde_json::from_str(&t) {
                        let _ = audio_ctl_tx.send(on);
                        continue;
                    }
                    if role < Role::Control {
                        debug!("view-only client sent {t:?}; ignored");
                        continue;
                    }
                    match serde_json::from_str::<RadioCommand>(&t) {
                        Ok(cmd) => {
                            if app.cmd_tx.send(cmd).is_err() {
                                break;
                            }
                        }
                        Err(e) => debug!("bad command {t:?}: {e}"),
                    }
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
    };

    tokio::select! {
        _ = send => {}
        _ = recv => {}
    }
    info!("client disconnected");
}

/// Next audio chunk, or never if this client hasn't turned audio on.
async fn recv_audio(
    rx: &mut Option<broadcast::Receiver<Bytes>>,
) -> Result<Bytes, broadcast::error::RecvError> {
    match rx {
        Some(r) => r.recv().await,
        None => std::future::pending().await,
    }
}

#[derive(serde::Serialize)]
struct FileEntry {
    name: String,
    bytes: u64,
}

#[derive(serde::Serialize)]
struct RecordingEntry {
    name: String,
    /// None if info.json is missing or unreadable.
    info: Option<RecordingInfo>,
    bytes: u64,
    files: Vec<FileEntry>,
}

async fn list_recordings(State(app): State<AppState>) -> Json<Vec<RecordingEntry>> {
    let dir = app.rec_dir.clone();
    let list = tokio::task::spawn_blocking(move || {
        let mut out: Vec<RecordingEntry> = list_dirs(&dir)
            .into_iter()
            .map(|name| {
                let d = dir.join(&name);
                let info = std::fs::read(d.join("info.json"))
                    .ok()
                    .and_then(|b| serde_json::from_slice(&b).ok());
                let mut files: Vec<FileEntry> = std::fs::read_dir(&d)
                    .map(|rd| {
                        rd.filter_map(|e| e.ok())
                            .filter_map(|e| {
                                Some(FileEntry {
                                    bytes: e.metadata().ok()?.len(),
                                    name: e.file_name().into_string().ok()?,
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                files.sort_by(|a, b| a.name.cmp(&b.name));
                RecordingEntry {
                    bytes: dir_size(&d),
                    name,
                    info,
                    files,
                }
            })
            .collect();
        out.reverse(); // newest first
        out
    })
    .await
    .unwrap_or_default();
    Json(list)
}

async fn delete_recording(State(app): State<AppState>, Path(name): Path<String>) -> Response {
    // Only names that are actually listed: no paths, no partials.
    let dir = app.rec_dir.clone();
    let res = tokio::task::spawn_blocking(move || {
        if !list_dirs(&dir).contains(&name) {
            return Err(StatusCode::NOT_FOUND);
        }
        std::fs::remove_dir_all(dir.join(&name)).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        info!(%name, "recording deleted");
        Ok(())
    })
    .await
    .unwrap_or(Err(StatusCode::INTERNAL_SERVER_ERROR));
    match res {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(code) => code.into_response(),
    }
}

#[derive(serde::Serialize)]
struct DevicesView {
    config_path: String,
    config_exists: bool,
    default_device: String,
    devices: Vec<DeviceConfig>,
    detected: Vec<Detected>,
    rtl_sample_rates: &'static [u32],
}

fn devices_view(app: &AppState) -> DevicesView {
    let (devices, default_device) = app.devices.lock().unwrap().clone();
    DevicesView {
        config_path: std::fs::canonicalize(&app.config_path)
            .unwrap_or(app.config_path.clone())
            .display()
            .to_string(),
        config_exists: app.config_path.exists(),
        detected: crate::discover::scan(&devices),
        rtl_sample_rates: crate::radio::SAMPLE_RATES,
        default_device,
        devices,
    }
}

async fn get_devices(State(app): State<AppState>) -> Json<DevicesView> {
    Json(
        tokio::task::spawn_blocking(move || devices_view(&app))
            .await
            .expect("scan task"),
    )
}

#[derive(serde::Deserialize)]
struct DevicesUpdate {
    devices: Vec<DeviceConfig>,
    default_device: String,
}

async fn put_devices(State(app): State<AppState>, Json(up): Json<DevicesUpdate>) -> Response {
    let res = tokio::task::spawn_blocking(move || -> Result<DevicesView, (StatusCode, String)> {
        let bad = |m: String| (StatusCode::BAD_REQUEST, m);
        let mut current = app.devices.lock().unwrap();
        let mut devices = up.devices;
        for d in &mut devices {
            if d.kind == SourceKind::Qmx {
                // Paths and services are config-file territory: a browser may
                // only pick a detected QMX or keep a port that's already set.
                let existing = current
                    .0
                    .iter()
                    .find(|o| o.kind == SourceKind::Qmx && o.qmx.cat_port == d.qmx.cat_port);
                if existing.is_none() && !crate::discover::is_qmx_port(&d.qmx.cat_port) {
                    return Err(bad(format!(
                        "{}: {} isn't a connected QMX",
                        d.serial, d.qmx.cat_port
                    )));
                }
                let base = existing.map(|o| o.qmx.clone()).unwrap_or_default();
                d.qmx.alsa_device = base.alsa_device;
                d.qmx.pause_service = base.pause_service;
                d.index = None;
            } else {
                d.qmx = QmxConfig::default();
            }
        }
        crate::config::validate_devices(&devices, &up.default_device)
            .map_err(|e| bad(format!("{e:#}")))?;
        for d in &devices {
            crate::radio::validate(d).map_err(|e| bad(format!("{}: {e}", d.serial)))?;
        }
        crate::config::save_devices(&app.config_path, &devices, &up.default_device).map_err(
            |e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("couldn't save: {e:#}"),
                )
            },
        )?;
        info!(path = %app.config_path.display(), devices = devices.len(), "devices saved");
        *current = (devices.clone(), up.default_device.clone());
        drop(current);
        let _ = app.cmd_tx.send(RadioCommand::SetDevices {
            devices,
            default_device: up.default_device,
        });
        Ok(devices_view(&app))
    })
    .await
    .unwrap_or_else(|_| Err((StatusCode::INTERNAL_SERVER_ERROR, "save task failed".into())));
    match res {
        Ok(v) => Json(v).into_response(),
        Err((code, msg)) => (code, msg).into_response(),
    }
}

#[cfg(test)]
mod route_role_tests {
    use super::*;

    #[test]
    fn health_is_public_and_control_routes_are_not() {
        assert_eq!(required(&Method::GET, "/api/v1/health"), Role::None);
        assert_eq!(required(&Method::GET, "/api/v1/state"), Role::View);
        assert_eq!(required(&Method::POST, "/api/v1/control"), Role::Control);
        assert_eq!(
            required(&Method::DELETE, "/api/v1/recordings/x"),
            Role::Control
        );
        assert_eq!(required(&Method::PUT, "/api/v1/devices"), Role::Control);
    }
}
