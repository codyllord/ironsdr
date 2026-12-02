//! Radio sources. Each one delivers blocks of complex samples (for the
//! waterfall and demod) plus the same block as raw bytes (for recording).
//!
//! - `Rtl`: RTL-SDR dongle over USB (rtl-sdr-rs async reader), cu8 raw.
//! - `Qmx`: QRP Labs QMX+ in IQ mode. I/Q arrives on its USB sound card
//!   (48 kHz, S24_3LE, L=I R=Q) and tuning goes over CAT. Opening it can
//!   pause a service that normally owns the rig (`pause_service`) and saves
//!   the rig's dial/gain/IQ settings; dropping it puts everything back.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use alsa::pcm::{Access, Format, HwParams, PCM};
use alsa::{Direction, ValueOr};
use anyhow::{bail, ensure, Context};
use num_complex::Complex32;
use rtl_sdr_rs::{
    AsyncReadControlHandle, AsyncReadEvent, AsyncReadHandle, DirectSampleMode, RtlSdr, TunerGain,
};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::config::{DeviceConfig, DirectSampling};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceKind {
    #[default]
    Rtl,
    Qmx,
}

/// How a source's raw bytes are laid out, for SigMF.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawFormat {
    pub datatype: &'static str,
    pub bytes_per_sample: usize,
}

pub const QMX_RATE: u32 = 48_000;
/// RF gains offered for the QMX (dB, its `RG` command). Factory default is 54.
const QMX_GAINS: std::ops::RangeInclusive<u32> = 30..=66;
/// Written while the rig is held, so a crash can be cleaned up on restart.
/// Under systemd that's $RUNTIME_DIRECTORY (keep it across restarts with
/// RuntimeDirectoryPreserve=yes); otherwise the user's runtime dir.
fn qmx_marker() -> std::path::PathBuf {
    let dir = std::env::var_os("RUNTIME_DIRECTORY")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("XDG_RUNTIME_DIR").map(|d| std::path::PathBuf::from(d).join("ironsdr"))
        })
        .unwrap_or_else(|| {
            std::env::temp_dir().join(format!("ironsdr-{}", unsafe { libc::getuid() }))
        });
    let _ = std::fs::create_dir_all(&dir);
    dir.join("qmx-held")
}

pub enum Source {
    Rtl(Box<Rtl>),
    Qmx(Box<Qmx>),
}

impl Source {
    /// Open and configure the device. Returns the source and its gain table (dB).
    pub fn open(s: &DeviceConfig) -> anyhow::Result<(Source, Vec<f32>)> {
        match s.kind {
            SourceKind::Rtl => {
                let (rtl, gains) = Rtl::open(s)?;
                Ok((Source::Rtl(Box::new(rtl)), gains))
            }
            SourceKind::Qmx => {
                let qmx = Qmx::open(s)?;
                let gains = QMX_GAINS.step_by(3).map(|g| g as f32).collect();
                Ok((Source::Qmx(Box::new(qmx)), gains))
            }
        }
    }

    pub fn raw_format(&self) -> RawFormat {
        match self {
            Source::Rtl(_) => RawFormat {
                datatype: "cu8",
                bytes_per_sample: 2,
            },
            Source::Qmx(_) => RawFormat {
                datatype: "ci32_le",
                bytes_per_sample: 8,
            },
        }
    }

    /// Block until the next block of samples. `iq` gets complex samples
    /// scaled to ±1, `raw` the same block in `raw_format()`.
    pub fn next(&mut self, iq: &mut Vec<Complex32>, raw: &mut Vec<u8>) -> anyhow::Result<()> {
        match self {
            Source::Rtl(r) => r.next(iq, raw),
            Source::Qmx(q) => q.next(iq, raw),
        }
    }

    /// Retune so the waterfall centre is `center_hz`.
    pub fn tune(&mut self, center_hz: u32) -> anyhow::Result<()> {
        match self {
            Source::Rtl(r) => {
                r.min_gen = r.ctl.tune(center_hz)?;
                Ok(())
            }
            Source::Qmx(q) => q.tune(center_hz),
        }
    }

    pub fn set_gain(&mut self, db: Option<f32>, gains: &[f32]) -> anyhow::Result<()> {
        match self {
            Source::Rtl(r) => {
                r.ctl.set_tuner_gain(tuner_gain(db, gains))?;
                Ok(())
            }
            Source::Qmx(q) => match db {
                Some(db) => q.set_gain(nearest(db, gains).round() as u32),
                None => q.restore_gain(),
            },
        }
    }

    /// Service stopped to free the device, if any (shown in the UI).
    pub fn paused_service(&self) -> Option<String> {
        match self {
            Source::Qmx(q) => q.paused_service.clone(),
            Source::Rtl(_) => None,
        }
    }

    pub fn set_sample_rate(&mut self, hz: u32) -> anyhow::Result<()> {
        match self {
            Source::Rtl(r) => {
                r.min_gen = r.ctl.set_sample_rate(hz)?;
                Ok(())
            }
            Source::Qmx(_) => {
                ensure!(hz == QMX_RATE, "the QMX only does {QMX_RATE} S/s");
                Ok(())
            }
        }
    }
}

pub fn sample_rates(kind: SourceKind) -> Vec<u32> {
    match kind {
        SourceKind::Rtl => crate::radio::SAMPLE_RATES.to_vec(),
        SourceKind::Qmx => vec![QMX_RATE],
    }
}

fn nearest(want: f32, gains: &[f32]) -> f32 {
    gains
        .iter()
        .copied()
        .min_by(|a, b| (a - want).abs().total_cmp(&(b - want).abs()))
        .unwrap_or(want)
}

/// Nearest supported gain, in the tenths of a dB the RTL driver uses.
fn tuner_gain(db: Option<f32>, gains_db: &[f32]) -> TunerGain {
    match db {
        None => TunerGain::Auto,
        Some(want) => TunerGain::Manual((nearest(want, gains_db) * 10.0).round() as i32),
    }
}

// ---------------------------------------------------------------- RTL-SDR

/// Bytes per USB transfer: 16384 I/Q samples, ~7 ms at 2.4 MS/s.
const RTL_BUF_LEN: usize = 32 * 1024;
const RTL_BUF_NUM: usize = 15;

pub struct Rtl {
    reader: AsyncReadHandle,
    ctl: AsyncReadControlHandle,
    /// Samples tagged with an older generation predate the last retune.
    min_gen: u64,
    lut: [f32; 256],
}

impl Rtl {
    fn open(s: &DeviceConfig) -> anyhow::Result<(Rtl, Vec<f32>)> {
        let mut sdr = match s.index {
            Some(i) => {
                RtlSdr::open_with_index(i).with_context(|| format!("opening RTL-SDR #{i}"))?
            }
            None => RtlSdr::open_with_serial(&s.serial)
                .with_context(|| format!("opening RTL-SDR serial {:?}", s.serial))?,
        };
        sdr.set_sample_rate(s.sample_rate)
            .context("setting sample rate")?;
        if s.ppm != 0 {
            sdr.set_freq_correction(s.ppm).context("setting ppm")?;
        }
        let ds = match s.direct_sampling {
            DirectSampling::Off => DirectSampleMode::Off,
            DirectSampling::I => DirectSampleMode::On,
            DirectSampling::Q => DirectSampleMode::OnSwap,
        };
        if s.direct_sampling != DirectSampling::Off {
            sdr.set_direct_sampling(ds)
                .context("enabling direct sampling")?;
        }
        sdr.set_center_freq(s.center_hz).context("tuning")?;
        let gains: Vec<f32> = sdr
            .get_tuner_gains()
            .context("reading gain table")?
            .into_iter()
            .map(|g| g as f32 / 10.0)
            .collect();
        sdr.set_tuner_gain(tuner_gain(s.gain_db, &gains))
            .context("setting gain")?;
        sdr.set_bias_tee(s.bias_tee).context("setting bias-T")?;
        sdr.reset_buffer().context("resetting buffer")?;
        let reader = sdr
            .into_async_reader(RTL_BUF_NUM, RTL_BUF_LEN)
            .context("starting stream")?;
        let mut lut = [0f32; 256];
        for (i, v) in lut.iter_mut().enumerate() {
            *v = (i as f32 - 127.4) / 128.0;
        }
        let ctl = reader.control_handle();
        Ok((
            Rtl {
                reader,
                ctl,
                min_gen: 0,
                lut,
            },
            gains,
        ))
    }

    fn next(&mut self, iq: &mut Vec<Complex32>, raw: &mut Vec<u8>) -> anyhow::Result<()> {
        loop {
            match self.reader.recv() {
                Some(Ok(AsyncReadEvent::Samples { generation, data })) => {
                    if generation < self.min_gen {
                        continue;
                    }
                    iq.clear();
                    iq.extend(
                        data.as_chunks::<2>().0.iter().map(|p| {
                            Complex32::new(self.lut[p[0] as usize], self.lut[p[1] as usize])
                        }),
                    );
                    *raw = data;
                    return Ok(());
                }
                Some(Ok(_)) => {} // reconfiguration marker
                Some(Err(e)) => return Err(anyhow::Error::new(e).context("reading samples")),
                None => bail!("sample stream ended"),
            }
        }
    }
}

// ---------------------------------------------------------------- QMX

/// Frames per ALSA read: ~21 ms.
const QMX_PERIOD: usize = 1024;
/// Samples dropped after a retune while the rig's synth settles.
const QMX_SETTLE: usize = 960;

pub struct Qmx {
    pcm: PCM,
    cat: Cat,
    /// Rig settings found on open, put back on drop.
    orig_dial: u64,
    orig_gain: u32,
    /// Waterfall centre minus dial (the rig's 12 kHz IF puts the dial
    /// above the I/Q centre).
    lo_offset: i64,
    iq_swap: bool,
    paused_service: Option<String>,
    discard: usize,
    buf: Vec<u8>,
}

impl Qmx {
    fn open(s: &DeviceConfig) -> anyhow::Result<Qmx> {
        let q = &s.qmx;
        // Take the rig from whatever service normally owns it.
        let paused_service = match &q.pause_service {
            Some(svc) if !svc.is_empty() && service_active(svc) => {
                info!(%svc, "pausing while the QMX is in use");
                run_sudo(&["systemctl", "stop", svc])?;
                Some(svc.clone())
            }
            _ => None,
        };
        // From here on a failure must still hand the rig back.
        let mut guard = Restore {
            cat_port: q.cat_port.clone(),
            dial: None,
            gain: None,
            service: paused_service.clone(),
            done: false,
        };

        let mut cat = Cat::open(&q.cat_port)?;
        let id = cat.query("ID;")?;
        ensure!(id == "ID020;", "unexpected rig ID {id:?} on {}", q.cat_port);
        let orig_dial = parse_num(&cat.query("FA;")?, "FA")?;
        let orig_gain = parse_num(&cat.query("RG;")?, "RG")? as u32;
        guard.dial = Some(orig_dial);
        guard.gain = Some(orig_gain);
        write_marker(&q.cat_port, orig_dial, orig_gain, paused_service.as_deref());

        cat.send("Q91;")?;
        ensure!(cat.query("Q9;")? == "Q91;", "QMX didn't enter IQ mode");
        let dial = (s.center_hz as i64 - q.lo_offset_hz) as u64;
        cat.send(&format!("FA{dial};"))?;
        if let Some(g) = s.gain_db {
            cat.send(&format!("RG{};", g.round() as u32))?;
        }

        let pcm = open_capture(&q.alsa_device)?;
        info!(dial, orig_dial, orig_gain, "QMX in IQ mode");
        guard.done = true; // Qmx's own Drop restores from here
        Ok(Qmx {
            pcm,
            cat,
            orig_dial,
            orig_gain,
            lo_offset: q.lo_offset_hz,
            iq_swap: q.iq_swap,
            paused_service,
            discard: QMX_SETTLE,
            buf: vec![0; QMX_PERIOD * 6],
        })
    }

    fn next(&mut self, iq: &mut Vec<Complex32>, raw: &mut Vec<u8>) -> anyhow::Result<()> {
        loop {
            let frames = match self.pcm.io_bytes().readi(&mut self.buf) {
                Ok(n) => n,
                Err(e) => {
                    // Overrun (EPIPE) and friends: recover and carry on.
                    warn!("QMX capture: {e}");
                    self.pcm
                        .try_recover(e, true)
                        .context("recovering QMX capture")?;
                    continue;
                }
            };
            let skip = self.discard.min(frames);
            self.discard -= skip;
            if skip == frames {
                continue;
            }
            iq.clear();
            raw.clear();
            for f in self.buf[skip * 6..frames * 6].as_chunks::<6>().0 {
                let (mut i, mut q) = (s24(f[0], f[1], f[2]), s24(f[3], f[4], f[5]));
                if self.iq_swap {
                    std::mem::swap(&mut i, &mut q);
                }
                iq.push(Complex32::new(
                    i as f32 / 8_388_608.0,
                    q as f32 / 8_388_608.0,
                ));
                raw.extend_from_slice(&(i << 8).to_le_bytes());
                raw.extend_from_slice(&(q << 8).to_le_bytes());
            }
            return Ok(());
        }
    }

    fn tune(&mut self, center_hz: u32) -> anyhow::Result<()> {
        let dial = center_hz as i64 - self.lo_offset;
        ensure!(dial > 0, "dial frequency out of range");
        self.cat.send(&format!("FA{dial};"))?;
        self.discard = QMX_SETTLE;
        Ok(())
    }

    fn set_gain(&mut self, db: u32) -> anyhow::Result<()> {
        self.cat.send(&format!("RG{db};"))
    }

    fn restore_gain(&mut self) -> anyhow::Result<()> {
        self.cat.send(&format!("RG{};", self.orig_gain))
    }
}

impl Drop for Qmx {
    fn drop(&mut self) {
        let _ = self.pcm.drop();
        let mut r = Restore {
            cat_port: String::new(),
            dial: Some(self.orig_dial),
            gain: Some(self.orig_gain),
            service: self.paused_service.take(),
            done: false,
        };
        r.run(Some(&mut self.cat));
    }
}

/// Hands the rig back: IQ mode off, original dial and gain, service restarted.
struct Restore {
    cat_port: String,
    dial: Option<u64>,
    gain: Option<u32>,
    service: Option<String>,
    /// Set once run (or once ownership passes to Qmx), so Drop is a no-op.
    done: bool,
}

impl Restore {
    fn run(&mut self, cat: Option<&mut Cat>) {
        self.done = true;
        let mut opened;
        let cat = match cat {
            Some(c) => Some(c),
            None => {
                opened = Cat::open(&self.cat_port).ok();
                opened.as_mut()
            }
        };
        if let Some(cat) = cat {
            let _ = cat.send("Q90;");
            if let Some(d) = self.dial {
                let _ = cat.send(&format!("FA{d};"));
            }
            if let Some(g) = self.gain {
                let _ = cat.send(&format!("RG{g};"));
            }
            info!("QMX handed back (IQ off, dial/gain restored)");
        }
        let _ = std::fs::remove_file(qmx_marker());
        if let Some(svc) = self.service.take() {
            match run_sudo(&["systemctl", "start", &svc]) {
                Ok(()) => info!(%svc, "restarted"),
                Err(e) => warn!(%svc, "couldn't restart: {e:#}"),
            }
        }
    }
}

impl Drop for Restore {
    fn drop(&mut self) {
        // Only does anything if Qmx::open failed part-way.
        if !self.done {
            self.run(None);
        }
    }
}

/// If a previous run died holding the QMX, hand it back now.
pub fn release_stale_qmx() {
    let marker = qmx_marker();
    let Ok(text) = std::fs::read_to_string(&marker) else {
        return;
    };
    let mut it = text.split_whitespace();
    let (Some(port), Some(dial), Some(gain)) = (it.next(), it.next(), it.next()) else {
        let _ = std::fs::remove_file(&marker);
        return;
    };
    warn!("QMX still held (shutdown or earlier crash); restoring it");
    let mut r = Restore {
        cat_port: port.to_string(),
        dial: dial.parse().ok(),
        gain: gain.parse().ok(),
        service: it.next().map(str::to_string),
        done: false,
    };
    r.run(None);
}

fn write_marker(port: &str, dial: u64, gain: u32, service: Option<&str>) {
    let _ = std::fs::write(
        qmx_marker(),
        format!("{port} {dial} {gain} {}\n", service.unwrap_or("")),
    );
}

fn s24(a: u8, b: u8, c: u8) -> i32 {
    // Sign-extend 24 -> 32 bits.
    (i32::from_le_bytes([a, b, c, 0]) << 8) >> 8
}

fn parse_num(reply: &str, prefix: &str) -> anyhow::Result<u64> {
    reply
        .strip_prefix(prefix)
        .and_then(|r| r.strip_suffix(';'))
        .and_then(|n| n.parse().ok())
        .with_context(|| format!("bad {prefix} reply {reply:?}"))
}

fn open_capture(device: &str) -> anyhow::Result<PCM> {
    let pcm = PCM::new(device, Direction::Capture, false)
        .with_context(|| format!("opening ALSA {device}"))?;
    {
        let hwp = HwParams::any(&pcm)?;
        hwp.set_channels(2)?;
        hwp.set_rate(QMX_RATE, ValueOr::Nearest)?;
        hwp.set_format(Format::S243LE)?;
        hwp.set_access(Access::RWInterleaved)?;
        hwp.set_period_size_near(QMX_PERIOD as alsa::pcm::Frames, ValueOr::Nearest)?;
        // ~1 s of buffer: CAT round trips block this thread for up to ~0.6 s.
        hwp.set_buffer_size_near((QMX_PERIOD * 48) as alsa::pcm::Frames)?;
        pcm.hw_params(&hwp)
            .context("configuring QMX capture (48 kHz S24_3LE stereo)")?;
    }
    pcm.start()?;
    Ok(pcm)
}

fn service_active(svc: &str) -> bool {
    std::process::Command::new("systemctl")
        .args(["is-active", "--quiet", svc])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn run_sudo(args: &[&str]) -> anyhow::Result<()> {
    let st = std::process::Command::new("sudo")
        .arg("-n")
        .args(args)
        .status()
        .context("running sudo")?;
    ensure!(st.success(), "sudo {} failed ({st})", args.join(" "));
    Ok(())
}

// ---------------------------------------------------------------- CAT

/// Receive-only CAT link to the QMX. Anything that could key the
/// transmitter (TX, TQ) or touch EEPROM (MM) is refused here, and ESC is
/// never sent (it drops the port into terminal mode until a power cycle).
pub struct Cat {
    file: Option<File>,
}

const CAT_ALLOWED: &[&str] = &["ID;", "FA", "MD;", "Q9", "RG"];

fn cat_allowed(cmd: &str) -> bool {
    let ok_chars = cmd.ends_with(';')
        && cmd[..cmd.len() - 1]
            .chars()
            .all(|c| c.is_ascii_alphanumeric());
    ok_chars
        && CAT_ALLOWED.iter().any(|p| cmd.starts_with(p))
        && match &cmd[..2] {
            "FA" | "RG" => cmd[2..cmd.len() - 1].chars().all(|c| c.is_ascii_digit()),
            "Q9" => matches!(cmd, "Q9;" | "Q90;" | "Q91;"),
            _ => true,
        }
}

impl Cat {
    pub fn open(port: &str) -> anyhow::Result<Cat> {
        ensure!(
            Path::new(port).exists(),
            "{port} not present (is the QMX plugged in?)"
        );
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY)
            .open(port)
            .with_context(|| format!("opening {port}"))?;
        let fd = file.as_raw_fd();
        // SAFETY: fd is an open tty; termios is fully initialised by tcgetattr.
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            ensure!(libc::tcgetattr(fd, &mut t) == 0, "tcgetattr {port}");
            libc::cfmakeraw(&mut t);
            libc::cfsetspeed(&mut t, libc::B115200);
            // Non-blocking reads; read_reply waits with poll() instead, so a
            // reply is picked up the moment it arrives.
            t.c_cc[libc::VMIN] = 0;
            t.c_cc[libc::VTIME] = 0;
            ensure!(
                libc::tcsetattr(fd, libc::TCSANOW, &t) == 0,
                "tcsetattr {port}"
            );
            // The QMX only answers with DTR asserted (pyserial's default too).
            let bits: libc::c_int = libc::TIOCM_DTR | libc::TIOCM_RTS;
            libc::ioctl(fd, libc::TIOCMBIS, &bits);
            libc::tcflush(fd, libc::TCIOFLUSH);
        }
        Ok(Cat { file: Some(file) })
    }

    /// Send a set command (no reply expected; a "?;" reply is an error).
    /// The QMX rejects within a few ms at 115200 baud, so a short wait
    /// catches errors; a later stray "?;" is flushed before the next command.
    pub fn send(&mut self, cmd: &str) -> anyhow::Result<()> {
        self.write(cmd)?;
        let reply = self.read_reply(Duration::from_millis(40))?;
        ensure!(reply != "?;", "QMX rejected {cmd}");
        Ok(())
    }

    /// Send a query and return its reply, e.g. "FA;" -> "FA00007074000;".
    pub fn query(&mut self, cmd: &str) -> anyhow::Result<String> {
        self.write(cmd)?;
        let reply = self.read_reply(Duration::from_millis(600))?;
        ensure!(!reply.is_empty(), "no reply to {cmd}");
        ensure!(reply != "?;", "QMX rejected {cmd}");
        Ok(reply)
    }

    fn write(&mut self, cmd: &str) -> anyhow::Result<()> {
        ensure!(
            cat_allowed(cmd),
            "CAT command {cmd:?} is not on the receive-only list"
        );
        let f = self.file.as_mut().context("CAT port closed")?;
        // Drop anything left over (a late reply) so it isn't read as ours.
        // SAFETY: f is an open tty.
        unsafe { libc::tcflush(f.as_raw_fd(), libc::TCIFLUSH) };
        f.write_all(cmd.as_bytes())?;
        Ok(())
    }

    fn read_reply(&mut self, wait: Duration) -> anyhow::Result<String> {
        let f = self.file.as_mut().context("CAT port closed")?;
        let deadline = Instant::now() + wait;
        let mut out = Vec::new();
        let mut b = [0u8; 64];
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let mut pfd = libc::pollfd {
                fd: f.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: pfd is a valid pollfd for an open fd.
            let r = unsafe { libc::poll(&mut pfd, 1, left.as_millis().max(1) as libc::c_int) };
            if r < 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e.into());
            }
            if r == 0 {
                break; // timed out
            }
            let n = f.read(&mut b)?;
            if n == 0 {
                break; // hung up
            }
            out.extend_from_slice(&b[..n]);
            if out.ends_with(b";") {
                break;
            }
        }
        Ok(String::from_utf8_lossy(&out).into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cat_whitelist() {
        for ok in [
            "ID;",
            "FA;",
            "FA7074000;",
            "MD;",
            "Q9;",
            "Q91;",
            "Q90;",
            "RG;",
            "RG54;",
        ] {
            assert!(cat_allowed(ok), "{ok}");
        }
        for bad in [
            "TX;",
            "TQ1;",
            "TQ0;",
            "MMBand config.|RF gain (db)[3]=63;",
            "FA7074000",
            "Q92;",
            "RG5a;",
            "\x1b",
            "FA1;TX;",
            "MD2;",
            "KY TEST;",
        ] {
            assert!(!cat_allowed(bad), "{bad}");
        }
    }

    #[test]
    fn s24_sign_extends() {
        assert_eq!(s24(0xff, 0xff, 0x7f), 8_388_607);
        assert_eq!(s24(0x00, 0x00, 0x80), -8_388_608);
        assert_eq!(s24(0xff, 0xff, 0xff), -1);
    }

    #[test]
    fn parse_replies() {
        assert_eq!(parse_num("FA00007074000;", "FA").unwrap(), 7_074_000);
        assert_eq!(parse_num("RG054;", "RG").unwrap(), 54);
        assert!(parse_num("?;", "RG").is_err());
    }
}
