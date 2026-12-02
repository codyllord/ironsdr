mod assets;
mod auth;
mod config;
mod discover;
mod dsp;
mod radio;
mod recorder;
mod server;
mod source;
mod spectrum;

use std::path::PathBuf;

use anyhow::Context;
use tokio::sync::{broadcast, watch};
use tracing::info;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,nusb=warn,rtl_sdr_rs=warn".into()),
        )
        .init();

    let path = match parse_args()? {
        Args::Run(p) => p,
        Args::ListDevices(p) => return list_devices(&p),
    };
    // If a previous run died holding the QMX, hand it back first.
    source::release_stale_qmx();
    let cfg = config::Config::load(&path)?;

    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
    let (state_tx, state_rx) = watch::channel(radio::initial_state(&cfg));
    // ~2 s of waterfall lines; slower clients skip ahead.
    let (frame_tx, _) = broadcast::channel(64);
    // ~1.3 s of audio chunks.
    let (audio_tx, _) = broadcast::channel(64);

    let shutdown_tx = cmd_tx.clone();
    let radio = radio::Radio::new(
        cfg.clone(),
        cmd_rx,
        state_tx,
        frame_tx.clone(),
        audio_tx.clone(),
    );
    std::thread::Builder::new()
        .name("radio".into())
        .spawn(move || radio.run())
        .context("starting radio thread")?;

    let auth = std::sync::Arc::new(auth::Auth::new(cfg.auth.clone())?);
    if !auth.enabled()
        && !cfg.listen.starts_with("127.")
        && !cfg.listen.starts_with("[::1]")
        && !cfg.listen.starts_with("localhost")
    {
        tracing::warn!(
            "no [auth] password: anyone who can reach {} can control the radio",
            cfg.listen
        );
    }
    let app = server::router(
        server::AppState {
            cmd_tx,
            state_rx,
            frame_tx,
            audio_tx,
            rec_dir: cfg.recording.dir.clone().into(),
            config_path: path.clone(),
            devices: std::sync::Arc::new(std::sync::Mutex::new((
                cfg.devices.clone(),
                cfg.default_device.clone(),
            ))),
            auth,
            login_gate: Default::default(),
        },
        cfg.static_dir.as_deref(),
    );
    let listener = tokio::net::TcpListener::bind(&cfg.listen)
        .await
        .with_context(|| format!("binding {}", cfg.listen))?;
    info!("listening on http://{}", cfg.listen);
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let mut term =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .expect("SIGTERM handler");
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            info!("shutting down");
        })
        .await?;
    // Let a recording in progress land on disk before exiting.
    let (done_tx, done_rx) = std::sync::mpsc::sync_channel(1);
    if shutdown_tx
        .send(radio::RadioCommand::Shutdown { done: done_tx })
        .is_ok()
        && done_rx
            .recv_timeout(std::time::Duration::from_secs(20))
            .is_err()
    {
        tracing::warn!("recordings didn't finish within 20 s");
    }
    // The radio thread never gets to drop the QMX source on exit, so hand the
    // rig back here (no-op unless it's held).
    source::release_stale_qmx();
    Ok(())
}

enum Args {
    Run(PathBuf),
    ListDevices(PathBuf),
}

const USAGE: &str = "usage: ironsdr [-c config.toml] [--list-devices]";

fn parse_args() -> anyhow::Result<Args> {
    let mut config = PathBuf::from("config.toml");
    let mut list = false;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "-c" | "--config" => config = args.next().context(USAGE)?.into(),
            "--list-devices" | "-l" => list = true,
            "-h" | "--help" => {
                println!("{USAGE}\n\n  -c, --config FILE   config file (default config.toml; missing = use detected devices)\n  -l, --list-devices  show connected radios and config entries for them");
                std::process::exit(0);
            }
            _ => anyhow::bail!(USAGE),
        }
    }
    Ok(if list {
        Args::ListDevices(config)
    } else {
        Args::Run(config)
    })
}

/// `--list-devices`: what's plugged in, and [[devices]] entries to paste.
fn list_devices(config: &std::path::Path) -> anyhow::Result<()> {
    // Only what the file itself lists, not the auto-config fallback.
    let configured: Vec<config::DeviceConfig> = std::fs::read_to_string(config)
        .ok()
        .and_then(|t| toml::from_str::<config::Config>(&t).ok())
        .map(|c| c.devices)
        .unwrap_or_default();
    let found = discover::scan(&configured);
    if found.is_empty() {
        println!("No RTL-SDR dongles or QMX rigs found.");
        println!("RTL-SDR on Linux: is the DVB driver blacklisted and do you have USB access? (see README)");
        return Ok(());
    }
    println!("Connected radios:");
    for d in &found {
        let what = match d.kind {
            source::SourceKind::Rtl => format!(
                "RTL-SDR #{}  serial {:?}{}",
                d.index.unwrap_or(0),
                d.serial,
                if d.serial_shared {
                    " (not unique: open it by index)"
                } else {
                    ""
                }
            ),
            source::SourceKind::Qmx => format!("QMX  {}", d.port.as_deref().unwrap_or("")),
        };
        let cfg = match &d.configured_as {
            Some(id) => format!("configured as {id:?}"),
            None => "not in the config".into(),
        };
        println!("  {what}  {}  [{cfg}]", d.product);
    }
    let new: Vec<_> = found.iter().filter(|d| d.configured_as.is_none()).collect();
    if !new.is_empty() {
        let mut doc = toml_edit::DocumentMut::new();
        let mut aot = toml_edit::ArrayOfTables::new();
        for d in &new {
            aot.push(config::device_table(&d.suggested));
        }
        doc.insert("devices", toml_edit::Item::ArrayOfTables(aot));
        println!(
            "\nEntries for {} (or use the Devices screen in the web UI):\n\n{doc}",
            config.display()
        );
    }
    Ok(())
}
