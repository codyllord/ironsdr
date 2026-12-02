use std::path::Path;

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::dsp::Mode;
use crate::recorder::RecordingConfig;
use crate::source::SourceKind;

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    /// Address the web server binds to.
    #[serde(default = "default_listen")]
    pub listen: String,
    /// Serve the web UI from this directory instead of the copy built into
    /// the binary (for editing the page without rebuilding).
    pub static_dir: Option<String>,
    /// FFT size (bins per waterfall line). Power of two.
    #[serde(default = "default_fft_size")]
    pub fft_size: usize,
    /// Waterfall lines per second sent to clients.
    #[serde(default = "default_fps")]
    pub fps: u32,
    /// Device opened at startup; defaults to the first in [[devices]].
    #[serde(default)]
    pub default_device: String,
    #[serde(default)]
    pub recording: RecordingConfig,
    #[serde(default)]
    pub auth: crate::auth::AuthConfig,
    /// Empty (or no config file at all) = use whatever is plugged in.
    #[serde(default)]
    pub devices: Vec<DeviceConfig>,
}

/// Per-dongle defaults. These are applied every time the device is selected.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceConfig {
    /// Device id shown in the UI and API. For RTL dongles it is matched
    /// against the USB serial (set one with `rtl_eeprom -s`), unless `index`
    /// is given.
    pub serial: String,
    /// RTL only: open the Nth RTL-SDR on the bus instead of matching the
    /// serial. For dongles that all share the factory serial "00000001".
    pub index: Option<usize>,
    #[serde(default)]
    pub kind: SourceKind,
    /// Settings for `kind = "qmx"`.
    #[serde(default)]
    pub qmx: QmxConfig,
    pub label: String,
    pub center_hz: u32,
    pub sample_rate: u32,
    /// Waterfall FFT size for this device; omit for the global one.
    pub fft_size: Option<usize>,
    /// Tuner gain in dB; omit for automatic gain.
    pub gain_db: Option<f32>,
    #[serde(default)]
    pub ppm: i32,
    #[serde(default)]
    pub direct_sampling: DirectSampling,
    #[serde(default)]
    pub bias_tee: bool,
    /// Listening frequency. Defaults to the centre.
    pub vfo_hz: Option<u32>,
    #[serde(default)]
    pub mode: Mode,
    /// Receive bandwidth; omit for the mode's default.
    pub bandwidth_hz: Option<u32>,
    /// Squelch threshold, dBFS channel power; omit for open.
    pub squelch_db: Option<f32>,
}

impl DeviceConfig {
    pub fn vfo(&self) -> u32 {
        self.vfo_hz.unwrap_or(self.center_hz)
    }

    pub fn bandwidth(&self) -> u32 {
        self.bandwidth_hz
            .unwrap_or_else(|| self.mode.default_bandwidth())
    }

    /// Whether the VFO is comfortably inside the displayed span.
    pub fn vfo_in_span(&self) -> bool {
        (self.vfo() as f64 - self.center_hz as f64).abs() <= 0.45 * self.sample_rate as f64
    }
}

/// RTL2832 direct-sampling input. The RTL-SDR Blog v3's HF port is the Q branch.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DirectSampling {
    #[default]
    Off,
    I,
    Q,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct QmxConfig {
    pub cat_port: String,
    pub alsa_device: String,
    /// Waterfall centre minus the rig's dial frequency. The QMX's 12 kHz IF
    /// puts the dial 12 kHz above the I/Q centre.
    pub lo_offset_hz: i64,
    /// Swap I and Q if the spectrum comes out mirrored.
    pub iq_swap: bool,
    /// systemd service that normally owns the rig (an FT8 decoder, say);
    /// stopped while IronSDR holds the rig and restarted after. Needs a
    /// passwordless sudo rule for `systemctl stop/start <service>`.
    pub pause_service: Option<String>,
}

impl Default for QmxConfig {
    fn default() -> Self {
        Self {
            cat_port: "/dev/serial/by-id/usb-QRP_Labs_QMX_Transceiver-if00".into(),
            alsa_device: "hw:CARD=Transceiver,DEV=0".into(),
            lo_offset_hz: -12_000,
            iq_swap: false,
            pause_service: None,
        }
    }
}

fn default_listen() -> String {
    "0.0.0.0:8073".into()
}

fn default_fft_size() -> usize {
    2048
}

fn default_fps() -> u32 {
    25
}

impl Config {
    /// Read the config. A missing file, or one without [[devices]], falls
    /// back to whatever hardware is plugged in.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tracing::warn!(
                    "{} not found; using detected devices (the Devices screen can save one)",
                    path.display()
                );
                String::new()
            }
            Err(e) => return Err(e).with_context(|| format!("reading config {}", path.display())),
        };
        let mut cfg: Config = toml::from_str(&text).context("parsing config")?;
        if cfg.devices.is_empty() {
            cfg.devices = crate::discover::scan(&[])
                .into_iter()
                .map(|d| d.suggested)
                .collect();
            if cfg.devices.is_empty() {
                cfg.devices.push(crate::discover::fallback());
            }
            for d in &cfg.devices {
                tracing::info!(id = %d.serial, label = %d.label, "auto-configured device");
            }
        }
        if cfg.default_device.is_empty() {
            cfg.default_device = cfg.devices[0].serial.clone();
        }
        anyhow::ensure!(
            cfg.fft_size.is_power_of_two() && (256..=65536).contains(&cfg.fft_size),
            "fft_size must be a power of two between 256 and 65536"
        );
        anyhow::ensure!((1..=60).contains(&cfg.fps), "fps must be 1-60");
        validate_devices(&cfg.devices, &cfg.default_device)?;
        Ok(cfg)
    }

    pub fn device(&self, serial: &str) -> Option<&DeviceConfig> {
        self.devices.iter().find(|d| d.serial == serial)
    }
}

/// Checks that hold for the whole device list (each device's own ranges are
/// checked by `radio::validate`).
pub fn validate_devices(devices: &[DeviceConfig], default_device: &str) -> anyhow::Result<()> {
    anyhow::ensure!(!devices.is_empty(), "no devices configured");
    for (i, d) in devices.iter().enumerate() {
        anyhow::ensure!(
            !d.serial.is_empty()
                && d.serial.len() <= 64
                && d.serial
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)),
            "device id {:?}: use letters, digits, - _ . (max 64)",
            d.serial
        );
        anyhow::ensure!(
            !devices[..i].iter().any(|o| o.serial == d.serial),
            "device id {:?} is used twice",
            d.serial
        );
        anyhow::ensure!(!d.label.trim().is_empty(), "{}: needs a label", d.serial);
        if let Some(n) = d.fft_size {
            anyhow::ensure!(
                n.is_power_of_two() && (256..=32768).contains(&n),
                "{}: fft_size must be a power of two, 256-32768",
                d.serial
            );
        }
        if let Some(idx) = d.index {
            anyhow::ensure!(
                !devices[..i]
                    .iter()
                    .any(|o| o.kind == d.kind && o.index == Some(idx)),
                "two devices open RTL-SDR #{idx}"
            );
        }
    }
    anyhow::ensure!(
        devices.iter().any(|d| d.serial == default_device),
        "default_device {default_device:?} is not one of the devices"
    );
    Ok(())
}

/// Rewrite just `default_device` and the [[devices]] tables of the config
/// file, leaving everything else (and its comments) alone.
pub fn save_devices(
    path: &Path,
    devices: &[DeviceConfig],
    default_device: &str,
) -> anyhow::Result<()> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            "# Written by IronSDR's Devices screen; config.example.toml lists every option.\n"
                .into()
        }
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let mut doc: toml_edit::DocumentMut = text.parse().context("parsing the existing config")?;
    doc["default_device"] = toml_edit::value(default_device);
    // Comments sitting above a [[devices]] table belong to that device: keep
    // them with it (by id) when the tables are rewritten.
    let mut notes: std::collections::HashMap<String, toml_edit::RawString> =
        std::collections::HashMap::new();
    if let Some(old) = doc.get("devices").and_then(|i| i.as_array_of_tables()) {
        for t in old.iter() {
            if let (Some(id), Some(prefix)) =
                (t.get("serial").and_then(|v| v.as_str()), t.decor().prefix())
            {
                notes.insert(id.to_string(), prefix.clone());
            }
        }
    }
    let mut aot = toml_edit::ArrayOfTables::new();
    for d in devices {
        let mut t = device_table(d);
        if let Some(p) = notes.remove(&d.serial) {
            t.decor_mut().set_prefix(p);
        }
        aot.push(t);
    }
    doc.insert("devices", toml_edit::Item::ArrayOfTables(aot));
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, doc.to_string()).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

/// f32 -> f64 without the noise digits (29.7, not 29.700000762939453).
fn f32_plain(v: f32) -> f64 {
    v.to_string().parse().unwrap_or(v as f64)
}

/// One [[devices]] entry, leaving out anything at its default.
pub fn device_table(d: &DeviceConfig) -> toml_edit::Table {
    use toml_edit::value;
    let mut t = toml_edit::Table::new();
    t["serial"] = value(d.serial.as_str());
    if let Some(i) = d.index {
        t["index"] = value(i as i64);
    }
    if d.kind == SourceKind::Qmx {
        t["kind"] = value("qmx");
    }
    t["label"] = value(d.label.as_str());
    t["center_hz"] = value(d.center_hz as i64);
    if let Some(v) = d.vfo_hz {
        t["vfo_hz"] = value(v as i64);
    }
    t["mode"] = value(d.mode.as_str());
    t["sample_rate"] = value(d.sample_rate as i64);
    if let Some(v) = d.bandwidth_hz {
        t["bandwidth_hz"] = value(v as i64);
    }
    if let Some(v) = d.gain_db {
        t["gain_db"] = value(f32_plain(v));
    }
    if let Some(v) = d.squelch_db {
        t["squelch_db"] = value(f32_plain(v));
    }
    if d.ppm != 0 {
        t["ppm"] = value(d.ppm as i64);
    }
    match d.direct_sampling {
        DirectSampling::Off => {}
        DirectSampling::I => t["direct_sampling"] = value("i"),
        DirectSampling::Q => t["direct_sampling"] = value("q"),
    }
    if d.bias_tee {
        t["bias_tee"] = value(true);
    }
    if let Some(n) = d.fft_size {
        t["fft_size"] = value(n as i64);
    }
    if d.kind == SourceKind::Qmx {
        let q = &d.qmx;
        let mut qt = toml_edit::Table::new();
        qt["cat_port"] = value(q.cat_port.as_str());
        qt["alsa_device"] = value(q.alsa_device.as_str());
        qt["lo_offset_hz"] = value(q.lo_offset_hz);
        qt["iq_swap"] = value(q.iq_swap);
        if let Some(svc) = &q.pause_service {
            qt["pause_service"] = value(svc.as_str());
        }
        t.insert("qmx", toml_edit::Item::Table(qt));
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(text: &str) -> anyhow::Result<Config> {
        let p = std::env::temp_dir().join(format!(
            "ironsdr-cfg-{}-{}.toml",
            std::process::id(),
            text.len()
        ));
        std::fs::write(&p, text).unwrap();
        let r = Config::load(&p);
        let _ = std::fs::remove_file(&p);
        r
    }

    /// One dongle and nothing else is a complete config.
    #[test]
    fn minimal_config() {
        let c = load("[[devices]]\nserial = \"rtl\"\nindex = 0\nlabel = \"RTL-SDR\"\ncenter_hz = 100_000_000\nsample_rate = 2_400_000\n").unwrap();
        assert_eq!(c.default_device, "rtl");
        assert_eq!(c.listen, "0.0.0.0:8073");
        assert_eq!(c.recording.dir, "recordings");
        assert_eq!(c.devices[0].index, Some(0));
    }

    #[test]
    fn qmx_defaults_are_neutral() {
        let c = load("[[devices]]\nserial = \"qmx\"\nkind = \"qmx\"\nlabel = \"QMX\"\ncenter_hz = 7_062_000\nsample_rate = 48_000\n[devices.qmx]\niq_swap = true\n").unwrap();
        let q = &c.devices[0].qmx;
        assert!(
            q.iq_swap && q.pause_service.is_none() && q.cat_port.starts_with("/dev/serial/by-id/")
        );
    }

    /// Saving rewrites the devices but keeps the rest of the file and its
    /// comments, and what it writes loads back the same.
    #[test]
    fn save_round_trips() {
        let p = std::env::temp_dir().join(format!("ironsdr-save-{}.toml", std::process::id()));
        std::fs::write(&p, "# my notes\nfps = 20\n\n[recording]\ndir = \"/tmp/x\" # where\n\n# about old\n[[devices]]\nserial = \"old\"\nlabel = \"Old\"\ncenter_hz = 100_000_000\nsample_rate = 2_400_000\n\n# about keep\n[[devices]]\nserial = \"keep\"\nlabel = \"K\"\ncenter_hz = 100_000_000\nsample_rate = 2_400_000\n").unwrap();
        let mut a = Config::load(&p).unwrap().devices[0].clone();
        a.serial = "new".into();
        a.index = Some(1);
        a.gain_db = Some(29.7);
        a.direct_sampling = DirectSampling::Q;
        let mut q = a.clone();
        q.serial = "qmx".into();
        q.index = None;
        q.kind = SourceKind::Qmx;
        q.sample_rate = 48_000;
        q.qmx.pause_service = Some("ft8-decoder".into());
        let mut k = Config::load(&p).unwrap().devices[1].clone();
        k.label = "Kept".into();
        save_devices(&p, &[k.clone(), a.clone(), q.clone()], "qmx").unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(
            text.contains("# my notes") && text.contains("# where") && !text.contains("\"old\""),
            "{text}"
        );
        // the kept device keeps its comment; the removed one's goes with it
        assert!(
            text.contains("# about keep\n[[devices]]\nserial = \"keep\"")
                && !text.contains("# about old"),
            "{text}"
        );
        let c = Config::load(&p).unwrap();
        let _ = std::fs::remove_file(&p);
        assert_eq!(c.fps, 20);
        assert_eq!(c.default_device, "qmx");
        assert_eq!(c.devices, vec![k, a, q]);
    }

    #[test]
    fn duplicate_ids_rejected() {
        let d = "[[devices]]\nserial = \"a\"\nlabel = \"A\"\ncenter_hz = 100_000_000\nsample_rate = 2_400_000\n";
        assert!(load(&format!("{d}{d}")).is_err());
    }
}
