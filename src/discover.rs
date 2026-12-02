//! Finding hardware: RTL-SDR dongles on USB, and QMX rigs by their serial
//! port's /dev/serial/by-id name. Used by `--list-devices`, by the auto
//! config when there are no [[devices]], and by the UI's Devices screen.

use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::config::{DeviceConfig, QmxConfig};
use crate::dsp::Mode;
use crate::source::SourceKind;

const BY_ID: &str = "/dev/serial/by-id";

#[derive(Debug, Clone, Serialize)]
pub struct Detected {
    pub kind: SourceKind,
    /// RTL: position on the bus (what `index` in the config means).
    pub index: Option<usize>,
    /// RTL: USB serial. QMX: the by-id port name.
    pub serial: String,
    pub product: String,
    /// QMX: CAT port path.
    pub port: Option<String>,
    /// RTL: another dongle reports the same serial, so open it by index.
    pub serial_shared: bool,
    /// Id of the configured device that is this hardware, if any.
    pub configured_as: Option<String>,
    /// A [[devices]] entry that would use it.
    pub suggested: DeviceConfig,
}

pub fn scan(configured: &[DeviceConfig]) -> Vec<Detected> {
    let mut out = Vec::new();
    let mut taken: Vec<String> = configured.iter().map(|d| d.serial.clone()).collect();

    let rtls: Vec<_> = rtl_sdr_rs::DeviceDescriptors::new()
        .map(|d| d.iter().collect())
        .unwrap_or_default();
    for r in &rtls {
        let shared =
            r.serial.is_empty() || rtls.iter().filter(|o| o.serial == r.serial).count() > 1;
        let id = unique_id(
            if shared {
                format!("rtl{}", r.index)
            } else {
                r.serial.clone()
            },
            &mut taken,
        );
        let product = [r.manufacturer.as_str(), r.product.as_str()]
            .iter()
            .filter(|s| !s.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join(" ");
        let suggested = DeviceConfig {
            serial: id,
            index: shared.then_some(r.index),
            label: {
                // Clones and the Blog v3 all say "RTL2838UHIDIR"; others name themselves.
                let name = if r.product.is_empty() || r.product.contains("RTL2838") {
                    "RTL-SDR"
                } else {
                    r.product.as_str()
                };
                if shared {
                    format!("{name} #{}", r.index)
                } else {
                    format!("{name} ({})", r.serial)
                }
            },
            center_hz: 100_000_000,
            vfo_hz: Some(100_300_000),
            mode: Mode::Wfm,
            sample_rate: 2_400_000,
            gain_db: Some(30.0),
            ..blank()
        };
        let configured_as = configured
            .iter()
            .find(|d| {
                d.kind == SourceKind::Rtl
                    && match d.index {
                        Some(i) => i == r.index,
                        None => !shared && d.serial == r.serial,
                    }
            })
            .map(|d| d.serial.clone());
        out.push(Detected {
            kind: SourceKind::Rtl,
            index: Some(r.index),
            serial: r.serial.clone(),
            product: if product.is_empty() {
                "RTL-SDR".into()
            } else {
                product
            },
            port: None,
            serial_shared: shared,
            configured_as,
            suggested,
        });
    }

    for port in qmx_ports() {
        let name = port
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let port_s = port.to_string_lossy().into_owned();
        let id = unique_id("qmx".into(), &mut taken);
        let suggested = DeviceConfig {
            serial: id,
            kind: SourceKind::Qmx,
            qmx: QmxConfig {
                cat_port: port_s.clone(),
                ..QmxConfig::default()
            },
            label: "HF (QMX)".into(),
            center_hz: 7_062_000, // dial on 7.074 FT8, a busy spot to check alignment
            vfo_hz: Some(7_074_000),
            mode: Mode::Usb,
            sample_rate: crate::source::QMX_RATE,
            fft_size: Some(8192),
            ..blank()
        };
        let configured_as = configured
            .iter()
            .find(|d| d.kind == SourceKind::Qmx && same_file(&d.qmx.cat_port, &port))
            .map(|d| d.serial.clone());
        out.push(Detected {
            kind: SourceKind::Qmx,
            index: None,
            serial: name.clone(),
            product: product_from_by_id(&name),
            port: Some(port_s),
            serial_shared: false,
            configured_as,
            suggested,
        });
    }
    out
}

/// Whether a configured CAT port is one of the detected QMX ports (or the
/// same tty through another name, e.g. a udev symlink).
pub fn is_qmx_port(path: &str) -> bool {
    qmx_ports().iter().any(|p| same_file(path, p))
}

fn qmx_ports() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(BY_ID)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .is_some_and(|n| n.to_string_lossy().to_ascii_uppercase().contains("QMX"))
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

fn same_file(a: impl AsRef<Path>, b: impl AsRef<Path>) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

/// "usb-QRP_Labs_QMX_Transceiver-if00" -> "QRP Labs QMX Transceiver"
fn product_from_by_id(name: &str) -> String {
    let s = name.strip_prefix("usb-").unwrap_or(name);
    let s = s.rsplit_once("-if").map(|(a, _)| a).unwrap_or(s);
    s.replace('_', " ")
}

fn unique_id(base: String, taken: &mut Vec<String>) -> String {
    let mut id = base.clone();
    let mut n = 2;
    while taken.contains(&id) {
        id = format!("{base}{n}");
        n += 1;
    }
    taken.push(id.clone());
    id
}

fn blank() -> DeviceConfig {
    DeviceConfig {
        serial: String::new(),
        index: None,
        kind: SourceKind::Rtl,
        qmx: QmxConfig::default(),
        label: String::new(),
        center_hz: 0,
        sample_rate: 0,
        fft_size: None,
        gain_db: None,
        ppm: 0,
        direct_sampling: Default::default(),
        bias_tee: false,
        vfo_hz: None,
        mode: Mode::default(),
        bandwidth_hz: None,
        squelch_db: None,
    }
}

/// Stand-in when nothing at all is plugged in, so the radio has something
/// to retry (it shows "not found" until a dongle appears).
pub fn fallback() -> DeviceConfig {
    DeviceConfig {
        serial: "rtl".into(),
        index: Some(0),
        label: "RTL-SDR".into(),
        center_hz: 100_000_000,
        vfo_hz: Some(100_300_000),
        mode: Mode::Wfm,
        sample_rate: 2_400_000,
        gain_db: Some(30.0),
        ..blank()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn by_id_names() {
        assert_eq!(
            product_from_by_id("usb-QRP_Labs_QMX_Transceiver-if00"),
            "QRP Labs QMX Transceiver"
        );
    }

    #[test]
    fn ids_stay_unique() {
        let mut taken = vec!["qmx".to_string()];
        assert_eq!(unique_id("qmx".into(), &mut taken), "qmx2");
        assert_eq!(unique_id("qmx".into(), &mut taken), "qmx3");
    }
}
