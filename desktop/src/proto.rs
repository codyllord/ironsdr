//! The IronSDR v1 wire protocol, client side: state JSON, the commands we
//! send, and the two binary frames (`SPEC` waterfall lines, `AUDI` audio).
//! Layouts are documented in the server's src/spectrum.rs and src/radio.rs.

use serde::{Deserialize, Serialize};

/// Radio state as the server sends it. Every field defaults, so a newer
/// server that adds or drops fields doesn't break an older client.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct State {
    pub device: String,
    pub kind: String,
    pub label: String,
    pub center_hz: u32,
    pub sample_rate: u32,
    pub vfo_hz: u32,
    pub mode: String,
    pub bandwidth_hz: u32,
    pub passband: (f32, f32),
    pub squelch_db: Option<f32>,
    pub gain_db: Option<f32>,
    pub gains_db: Vec<f32>,
    pub sample_rates: Vec<u32>,
    pub ppm: i32,
    pub direct_sampling: String,
    pub bias_tee: bool,
    pub streaming: bool,
    pub error: Option<String>,
    pub devices: Vec<DeviceInfo>,
    pub recording: Option<RecStatus>,
    pub rec_error: Option<String>,
    pub cmd_error: Option<String>,
    pub dial_hz: Option<u32>,
    pub paused_service: Option<String>,
    pub preroll_secs: u32,
    pub raw_available: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct DeviceInfo {
    pub serial: String,
    pub label: String,
    pub product: String,
    pub present: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct RecStatus {
    pub name: String,
    pub secs: f32,
    pub bytes: u64,
    pub raw: bool,
}

/// Commands, mirroring the server's `RadioCommand` (plus `audio`, which is
/// per connection).
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Cmd {
    Device { serial: String },
    Tune { hz: u32 },
    Vfo { hz: u32 },
    Mode { mode: String },
    Bandwidth { hz: u32 },
    Squelch { db: Option<f32> },
    Gain { db: Option<f32> },
    SampleRate { hz: u32 },
    DirectSampling { mode: String },
    BiasTee { on: bool },
    RecordStart { raw: bool },
    RecordStop,
    Clip { raw: bool },
    Audio { on: bool },
}

/// One waterfall line.
#[derive(Debug, Clone)]
pub struct Spec {
    pub center_hz: f64,
    pub rate: f64,
    pub db: Vec<f32>,
}

/// One chunk of demodulated audio.
#[derive(Debug, Clone)]
pub struct Audio {
    pub squelch_open: bool,
    pub rate: u32,
    /// Channel power, dBFS.
    pub level_db: f32,
    pub pcm: Vec<i16>,
}

#[derive(Debug, Clone)]
pub enum Frame {
    Spec(Spec),
    Audio(Audio),
}

fn u16_at(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes(b[o..o + 2].try_into().unwrap())
}
fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn f32_at(b: &[u8], o: usize) -> f32 {
    f32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn f64_at(b: &[u8], o: usize) -> f64 {
    f64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

/// Decode a binary frame. `None` for anything unknown, short or of another
/// version, so the caller can just skip it.
pub fn parse(b: &[u8]) -> Option<Frame> {
    if b.len() < 16 || u16_at(b, 4) != 1 {
        return None;
    }
    match &b[0..4] {
        b"SPEC" => {
            if b.len() < 32 {
                return None;
            }
            let n = u16_at(b, 6) as usize;
            let bins = b.get(32..32 + n)?;
            let lo = f32_at(b, 24);
            let step = (f32_at(b, 28) - lo) / 255.0;
            Some(Frame::Spec(Spec {
                center_hz: f64_at(b, 8),
                rate: f64_at(b, 16),
                db: bins.iter().map(|&v| lo + v as f32 * step).collect(),
            }))
        }
        b"AUDI" => Some(Frame::Audio(Audio {
            squelch_open: u16_at(b, 6) & 1 == 1,
            rate: u32_at(b, 8),
            level_db: f32_at(b, 12),
            pcm: b[16..]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| i16::from_le_bytes([c[0], c[1]]))
                .collect(),
        })),
        _ => None,
    }
}

/// Per-mode tuning step and click snap (Hz), and bandwidth presets; the same
/// table as the web UI.
pub struct ModeInfo {
    pub step: u32,
    pub snap: u32,
    pub bws: &'static [u32],
}

pub const MODES: &[&str] = &["wfm", "nfm", "am", "usb", "lsb", "cw"];

pub fn mode_info(mode: &str) -> ModeInfo {
    let (step, snap, bws): (u32, u32, &'static [u32]) = match mode {
        "wfm" => (100_000, 100_000, &[150_000, 180_000, 200_000]),
        "nfm" => (12_500, 2_500, &[6_250, 12_500, 25_000]),
        "am" => (5_000, 1_000, &[5_000, 8_000, 10_000]),
        "usb" | "lsb" => (500, 100, &[1_800, 2_400, 2_700, 3_000]),
        "cw" => (100, 10, &[250, 500, 1_000]),
        _ => (1_000, 100, &[]),
    };
    ModeInfo { step, snap, bws }
}

/// "100.100.000" style: MHz with thousands groups, like a rig display.
pub fn fmt_hz(hz: u32) -> String {
    let s = hz.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push('.');
        }
        out.push(c);
    }
    out
}

/// Parse a typed frequency. Plain numbers below 30,000 are MHz ("7.074",
/// "146.52"), "k"/"m" suffixes are honoured, anything bigger is Hz.
pub fn parse_freq(s: &str) -> Option<u32> {
    let t = s.trim().to_ascii_lowercase().replace([',', '_', ' '], "");
    let (num, mult) = if let Some(n) = t.strip_suffix("mhz").or_else(|| t.strip_suffix('m')) {
        (n, 1e6)
    } else if let Some(n) = t.strip_suffix("khz").or_else(|| t.strip_suffix('k')) {
        (n, 1e3)
    } else if let Some(n) = t.strip_suffix("hz") {
        (n, 1.0)
    } else {
        let v: f64 = t.parse().ok()?;
        (t.as_str(), if v < 30_000.0 { 1e6 } else { 1.0 })
    };
    let hz = num.parse::<f64>().ok()? * mult;
    (hz > 0.0 && hz < u32::MAX as f64).then(|| hz.round() as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec_frame(center: f64, rate: f64, bins: &[u8]) -> Vec<u8> {
        let mut b = b"SPEC".to_vec();
        b.extend(1u16.to_le_bytes());
        b.extend((bins.len() as u16).to_le_bytes());
        b.extend(center.to_le_bytes());
        b.extend(rate.to_le_bytes());
        b.extend((-120f32).to_le_bytes());
        b.extend(0f32.to_le_bytes());
        b.extend(bins);
        b
    }

    #[test]
    fn spec_round_trip() {
        let Some(Frame::Spec(s)) = parse(&spec_frame(100e6, 2.4e6, &[0, 255, 51])) else {
            panic!("not a spec frame");
        };
        assert_eq!(s.center_hz, 100e6);
        assert_eq!(s.rate, 2.4e6);
        assert_eq!(s.db.len(), 3);
        assert!((s.db[0] + 120.0).abs() < 1e-4);
        assert!(s.db[1].abs() < 1e-4);
        assert!((s.db[2] + 96.0).abs() < 1e-3);
    }

    #[test]
    fn audio_frame() {
        let mut b = b"AUDI".to_vec();
        b.extend(1u16.to_le_bytes());
        b.extend(1u16.to_le_bytes());
        b.extend(48_000u32.to_le_bytes());
        b.extend((-42.5f32).to_le_bytes());
        b.extend(1000i16.to_le_bytes());
        b.extend((-2i16).to_le_bytes());
        let Some(Frame::Audio(a)) = parse(&b) else {
            panic!()
        };
        assert!(a.squelch_open);
        assert_eq!(a.rate, 48_000);
        assert_eq!(a.level_db, -42.5);
        assert_eq!(a.pcm, vec![1000, -2]);
    }

    #[test]
    fn rejects_junk() {
        assert!(parse(b"SPEC").is_none());
        let mut f = spec_frame(1.0, 1.0, &[1, 2]);
        f[4] = 2; // version 2
        assert!(parse(&f).is_none());
        let mut f = spec_frame(1.0, 1.0, &[1, 2]);
        f.truncate(33); // claims 2 bins, has 1
        assert!(parse(&f).is_none());
    }

    #[test]
    fn state_from_server_json() {
        // Real /api/v1/state shape, trimmed, plus a field we don't know.
        let j = r#"{"device":"qmx","kind":"qmx","center_hz":7062000,"sample_rate":48000,
            "vfo_hz":7054300,"mode":"cw","bandwidth_hz":500,"passband":[-250.0,250.0],
            "squelch_db":null,"gain_db":null,"gains_db":[30.0],"streaming":true,
            "dial_hz":7050000,"devices":[{"serial":"vhf","label":"VHF","product":"x","present":true}],
            "something_new":42}"#;
        let s: State = serde_json::from_str(j).unwrap();
        assert_eq!(s.vfo_hz, 7_054_300);
        assert_eq!(s.passband, (-250.0, 250.0));
        assert_eq!(s.dial_hz, Some(7_050_000));
        assert_eq!(s.devices[0].serial, "vhf");
    }

    #[test]
    fn commands_match_server_shape() {
        let j = |c: Cmd| serde_json::to_string(&c).unwrap();
        assert_eq!(j(Cmd::Vfo { hz: 5 }), r#"{"cmd":"vfo","hz":5}"#);
        assert_eq!(
            j(Cmd::Squelch { db: None }),
            r#"{"cmd":"squelch","db":null}"#
        );
        assert_eq!(j(Cmd::RecordStop), r#"{"cmd":"record_stop"}"#);
        assert_eq!(
            j(Cmd::SampleRate { hz: 1 }),
            r#"{"cmd":"sample_rate","hz":1}"#
        );
    }

    #[test]
    fn freq_parsing() {
        assert_eq!(parse_freq("7.074"), Some(7_074_000));
        assert_eq!(parse_freq("146.52"), Some(146_520_000));
        assert_eq!(parse_freq("14074k"), Some(14_074_000));
        assert_eq!(parse_freq("100100000"), Some(100_100_000));
        assert_eq!(parse_freq("1,090 MHz"), Some(1_090_000_000));
        assert_eq!(parse_freq("abc"), None);
        assert_eq!(fmt_hz(7_054_300), "7.054.300");
        assert_eq!(fmt_hz(100_000_000), "100.000.000");
    }
}
