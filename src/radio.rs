//! The radio thread: owns the active source (RTL-SDR dongle or QMX+),
//! applies control commands and turns its samples into waterfall frames,
//! demodulated audio and recordings.
//!
//! Commands only edit the settings. The stream loop then diffs old against
//! new and pushes what changed: frequency, gain and sample rate go to the
//! source live; VFO/mode/bandwidth/squelch go to the demodulator. Direct
//! sampling, ppm, bias-T and switching devices reopen the source.

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use bytes::{BufMut, Bytes, BytesMut};
use num_complex::Complex32;
use rtl_sdr_rs::DeviceDescriptors;
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, watch};
use tracing::{info, warn};

use crate::config::{Config, DeviceConfig, DirectSampling};
use crate::dsp::{Demod, DemodParams, Mode, AUDIO_RATE};
use crate::recorder::{RecMeta, RecStatus, Recorder};
use crate::source::{sample_rates, RawFormat, Source, SourceKind};
use crate::spectrum::{encode_frame, Spectrum};

const RETRY: Duration = Duration::from_secs(3);

/// Sample rates the RTL2832 handles cleanly (it rejects 300k-900k).
pub const SAMPLE_RATES: &[u32] = &[
    250_000, 1_024_000, 1_400_000, 1_800_000, 1_920_000, 2_048_000, 2_400_000, 2_560_000,
];

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum RadioCommand {
    Device {
        serial: String,
    },
    /// Retune the dongle (centre of the waterfall).
    Tune {
        hz: u32,
    },
    /// Move the listening frequency. Retunes the dongle if it leaves the span.
    Vfo {
        hz: u32,
    },
    Mode {
        mode: Mode,
    },
    Bandwidth {
        hz: u32,
    },
    /// `null` = squelch off.
    Squelch {
        db: Option<f32>,
    },
    /// `null` = automatic gain.
    Gain {
        db: Option<f32>,
    },
    SampleRate {
        hz: u32,
    },
    Ppm {
        ppm: i32,
    },
    DirectSampling {
        mode: DirectSampling,
    },
    BiasTee {
        on: bool,
    },
    /// Start recording, including the pre-roll. `raw` adds full-span I/Q.
    RecordStart {
        #[serde(default)]
        raw: bool,
    },
    RecordStop,
    /// Save just the pre-roll (the last N seconds) right now.
    Clip {
        #[serde(default)]
        raw: bool,
    },
    /// New device list from the Devices screen (already validated and
    /// saved). Internal only: clients can't send it over the WebSocket.
    #[serde(skip)]
    SetDevices {
        devices: Vec<DeviceConfig>,
        default_device: String,
    },
    /// Process exit: finish recordings, then say so on `done`. Internal only.
    #[serde(skip)]
    Shutdown {
        done: std::sync::mpsc::SyncSender<()>,
    },
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct DeviceInfo {
    pub serial: String,
    pub label: String,
    pub product: String,
    pub present: bool,
}

/// Everything a client needs to draw the controls. Sent as JSON on connect
/// and whenever it changes.
#[derive(Debug, Clone, Serialize, Default)]
pub struct RadioState {
    pub device: String,
    pub kind: SourceKind,
    pub label: String,
    pub center_hz: u32,
    pub sample_rate: u32,
    pub vfo_hz: u32,
    pub mode: Mode,
    pub bandwidth_hz: u32,
    /// Passband edges relative to the VFO, Hz (for drawing).
    pub passband: (f32, f32),
    pub squelch_db: Option<f32>,
    pub gain_db: Option<f32>,
    /// Gains the tuner supports, dB.
    pub gains_db: Vec<f32>,
    pub sample_rates: Vec<u32>,
    pub ppm: i32,
    pub direct_sampling: DirectSampling,
    pub bias_tee: bool,
    pub streaming: bool,
    pub error: Option<String>,
    pub devices: Vec<DeviceInfo>,
    /// Active recording, if any.
    pub recording: Option<RecStatus>,
    pub rec_error: Option<String>,
    /// Why the last control command was refused (out of range etc).
    pub cmd_error: Option<String>,
    /// QMX only: the rig's dial frequency (waterfall centre - lo offset).
    pub dial_hz: Option<u32>,
    /// Service stopped to free the current device (QMX `pause_service`).
    pub paused_service: Option<String>,
    pub preroll_secs: u32,
    /// Whether full-span raw I/Q pre-roll is configured.
    pub raw_available: bool,
    /// Bumped whenever a recording lands on disk; clients refetch the list.
    pub recordings_rev: u64,
}

/// Audio frame layout (little endian), 16-byte header then i16 mono samples:
///   0  [u8; 4] magic "AUDI"
///   4  u16     format version (1)
///   6  u16     flags: bit 0 = squelch open
///   8  u32     sample rate
///   12 f32     channel power, dBFS
pub const AUDIO_MAGIC: &[u8; 4] = b"AUDI";

pub struct Radio {
    cfg: Config,
    /// Live settings per dongle, so switching away and back keeps your place.
    settings: HashMap<String, DeviceConfig>,
    current: String,
    cmd_rx: Receiver<RadioCommand>,
    state_tx: watch::Sender<RadioState>,
    frame_tx: broadcast::Sender<Bytes>,
    audio_tx: broadcast::Sender<Bytes>,
    recorder: Recorder,
    /// Consecutive open/stream failures, for retry backoff.
    failures: u32,
}

enum StreamEnd {
    /// Settings changed in a way that needs the device reopened.
    Restart,
    Error(anyhow::Error),
}

impl Radio {
    pub fn new(
        cfg: Config,
        cmd_rx: Receiver<RadioCommand>,
        state_tx: watch::Sender<RadioState>,
        frame_tx: broadcast::Sender<Bytes>,
        audio_tx: broadcast::Sender<Bytes>,
    ) -> Self {
        let settings = cfg
            .devices
            .iter()
            .map(|d| {
                let mut d = d.clone();
                d.vfo_hz = Some(d.vfo());
                (d.serial.clone(), d)
            })
            .collect();
        let current = cfg.default_device.clone();
        let recorder = Recorder::new(cfg.recording.clone());
        Self {
            cfg,
            settings,
            current,
            cmd_rx,
            state_tx,
            frame_tx,
            audio_tx,
            recorder,
            failures: 0,
        }
    }

    fn cur(&self) -> &DeviceConfig {
        &self.settings[&self.current]
    }

    pub fn run(mut self) {
        loop {
            let s = self.cur().clone();
            let devices = list_devices(&self.cfg);
            self.publish(|st| {
                set_from(st, &s);
                st.devices = devices;
                st.paused_service = None;
            });
            match Source::open(&s) {
                Ok((source, gains)) => {
                    info!(serial = %s.serial, hz = s.center_hz, rate = s.sample_rate, "streaming");
                    self.failures = 0;
                    let paused = source.paused_service();
                    self.publish(|st| {
                        st.gains_db = gains;
                        st.streaming = true;
                        st.error = None;
                        st.paused_service = paused;
                    });
                    match self.stream(source) {
                        StreamEnd::Restart => {}
                        StreamEnd::Error(e) => self.fail(e),
                    }
                }
                Err(e) => self.fail(e),
            }
        }
    }

    /// Log the error, show it to clients, then wait before retrying while
    /// still accepting commands (e.g. switching to the other dongle). The wait
    /// doubles on repeated failures (3 s .. 60 s), so a QMX that won't open
    /// doesn't bounce its `pause_service` every few seconds. Any command
    /// retries at once.
    fn fail(&mut self, e: anyhow::Error) {
        warn!(serial = %self.current, "{e:#}");
        self.failures += 1;
        self.publish(|st| {
            st.streaming = false;
            st.error = Some(format!("{e:#}"));
        });
        let wait = RETRY * 2u32.pow(self.failures.saturating_sub(1).min(4));
        match self.cmd_rx.recv_timeout(wait.min(Duration::from_secs(60))) {
            Ok(cmd) => {
                self.apply(cmd);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => std::process::exit(0),
        }
    }

    /// Record a command in the settings. Returns false if the stream must
    /// restart to apply it.
    fn apply(&mut self, cmd: RadioCommand) -> bool {
        if let RadioCommand::Shutdown { done } = cmd {
            self.recorder.finish();
            let _ = done.send(());
            // main hands the rig back and exits; nothing more to do here.
            loop {
                std::thread::park();
            }
        }
        if let RadioCommand::SetDevices {
            devices,
            default_device,
        } = cmd
        {
            return self.set_devices(devices, default_device);
        }
        if let RadioCommand::Device { serial } = &cmd {
            if !self.settings.contains_key(serial) {
                self.refuse(format!("unknown device {serial:?}"));
                return true;
            }
            if *serial == self.current {
                return true; // already there; don't bounce the source
            }
            self.recorder.reset();
            self.current = serial.clone();
            return false;
        }
        // Check against a copy first so a bad value never reaches the
        // settings (it would make every reopen fail too).
        let mut trial = self.cur().clone();
        let live = apply_to(&mut trial, &cmd);
        if let Err(msg) = validate(&trial) {
            self.refuse(msg);
            return true;
        }
        self.settings.insert(self.current.clone(), trial.clone());
        self.publish(|st| {
            set_from(st, &trial);
            st.cmd_error = None;
        });
        live
    }

    /// Swap in a new device list. Devices whose config didn't change keep
    /// their live settings; the stream restarts only if the current device
    /// was removed or changed.
    fn set_devices(&mut self, devices: Vec<DeviceConfig>, default_device: String) -> bool {
        let old = std::mem::replace(&mut self.cfg.devices, devices);
        self.cfg.default_device = default_device;
        let mut settings = HashMap::new();
        for d in &self.cfg.devices {
            let unchanged = old.iter().any(|o| o == d);
            let live = match self.settings.get(&d.serial) {
                Some(s) if unchanged => s.clone(),
                _ => {
                    let mut d = d.clone();
                    d.vfo_hz = Some(d.vfo());
                    d
                }
            };
            settings.insert(d.serial.clone(), live);
        }
        self.settings = settings;
        let cur_unchanged = old
            .iter()
            .any(|o| o.serial == self.current && self.cfg.device(&self.current) == Some(o));
        let devices = list_devices(&self.cfg);
        self.publish(|st| st.devices = devices);
        info!(devices = self.cfg.devices.len(), "device list updated");
        if cur_unchanged {
            return true;
        }
        if !self.settings.contains_key(&self.current) {
            self.current = self.cfg.default_device.clone();
        }
        self.recorder.reset();
        false
    }

    fn refuse(&self, msg: String) {
        warn!("refused command: {msg}");
        self.publish(|st| st.cmd_error = Some(msg));
    }
}

/// Apply a command to a device's settings. Returns false if the stream must
/// restart for it to take effect.
fn apply_to(s: &mut DeviceConfig, cmd: &RadioCommand) -> bool {
    match *cmd {
        RadioCommand::Device { .. }
        | RadioCommand::SetDevices { .. }
        | RadioCommand::Shutdown { .. } => false,
        RadioCommand::Tune { hz } => {
            s.center_hz = hz;
            if !s.vfo_in_span() {
                s.vfo_hz = Some(hz);
            }
            true
        }
        RadioCommand::Vfo { hz } => {
            s.vfo_hz = Some(hz);
            if !s.vfo_in_span() {
                // Put the VFO a quarter span off centre, clear of the DC spike.
                s.center_hz = hz.saturating_sub(s.sample_rate / 4).max(1);
            }
            true
        }
        RadioCommand::Mode { mode } => {
            s.mode = mode;
            s.bandwidth_hz = None;
            true
        }
        RadioCommand::Bandwidth { hz } => {
            s.bandwidth_hz = Some(hz.clamp(100, 250_000));
            true
        }
        RadioCommand::Squelch { db } => {
            s.squelch_db = db;
            true
        }
        RadioCommand::Gain { db } => {
            s.gain_db = db;
            true
        }
        RadioCommand::SampleRate { hz } => {
            s.sample_rate = hz;
            if !s.vfo_in_span() {
                s.vfo_hz = Some(s.center_hz);
            }
            true
        }
        RadioCommand::Ppm { ppm } => {
            s.ppm = ppm;
            false
        }
        RadioCommand::DirectSampling { mode } => {
            s.direct_sampling = mode;
            false
        }
        RadioCommand::BiasTee { on } => {
            s.bias_tee = on;
            false
        }
        // Handled in stream(); nothing to record while not streaming.
        RadioCommand::RecordStart { .. } | RadioCommand::RecordStop | RadioCommand::Clip { .. } => {
            true
        }
    }
}

/// Frequencies the device can actually be centred on.
fn center_range(s: &DeviceConfig) -> std::ops::RangeInclusive<u32> {
    match (s.kind, s.direct_sampling) {
        // QMX+ covers 160-6 m; the waterfall centre sits 12 kHz off the dial.
        (SourceKind::Qmx, _) => 1_000_000..=55_000_000,
        // RTL2832 ADC direct: up to its 28.8 MHz clock.
        (SourceKind::Rtl, DirectSampling::I | DirectSampling::Q) => 100_000..=28_800_000,
        // R820T/R828D tuner.
        (SourceKind::Rtl, DirectSampling::Off) => 24_000_000..=1_766_000_000,
    }
}

/// Reject settings the device can't run, with a message for the user.
pub fn validate(s: &DeviceConfig) -> Result<(), String> {
    let r = center_range(s);
    if !r.contains(&s.center_hz) {
        let hint = if s.kind == SourceKind::Rtl
            && s.direct_sampling == DirectSampling::Off
            && s.center_hz < *r.start()
        {
            " (below 24 MHz needs direct sampling)"
        } else {
            ""
        };
        return Err(format!(
            "{} can't tune to {:.3} MHz; range {:.3}-{:.3} MHz{hint}",
            s.label,
            s.center_hz as f64 / 1e6,
            *r.start() as f64 / 1e6,
            *r.end() as f64 / 1e6
        ));
    }
    if !sample_rates(s.kind).contains(&s.sample_rate) {
        return Err(format!("{} doesn't support {} S/s", s.label, s.sample_rate));
    }
    if s.kind == SourceKind::Qmx && s.mode == Mode::Wfm {
        return Err("WFM needs a wider span than the QMX's 48 kHz".into());
    }
    Ok(())
}

impl Radio {
    fn stream(&mut self, mut source: Source) -> StreamEnd {
        let mut s = self.cur().clone();
        let mut spectrum = Spectrum::new(
            s.fft_size.unwrap_or(self.cfg.fft_size),
            s.sample_rate,
            self.cfg.fps,
        );
        let mut demod = Demod::new(&demod_params(&s));
        let raw_format = source.raw_format();
        self.recorder
            .set_rates(demod.if_rate(), s.sample_rate, raw_format);
        let mut last_rec_publish = Instant::now();
        let mut iq: Vec<Complex32> = Vec::new();
        let mut raw: Vec<u8> = Vec::new();

        loop {
            // Drain everything queued, but touch the hardware once: a burst
            // of wheel steps is one retune, not ten (a QMX retune blocks this
            // thread for ~200 ms of CAT round trip).
            let mut dirty = false;
            while let Ok(cmd) = self.cmd_rx.try_recv() {
                let rec = matches!(
                    cmd,
                    RadioCommand::RecordStart { .. }
                        | RadioCommand::Clip { .. }
                        | RadioCommand::RecordStop
                );
                if rec {
                    // Settings queued before it must be live (and in its metadata) first.
                    if std::mem::take(&mut dirty) {
                        if let Err(e) = self.reconfigure(
                            &mut source,
                            &mut spectrum,
                            &mut demod,
                            &mut s,
                            raw_format,
                        ) {
                            return StreamEnd::Error(e.context("reconfiguring"));
                        }
                    }
                }
                match cmd {
                    RadioCommand::RecordStart { raw } => {
                        let _ = self.recorder.start(self.rec_meta(&s), raw);
                        self.publish_recording();
                    }
                    RadioCommand::Clip { raw } => {
                        if self.recorder.start(self.rec_meta(&s), raw).is_ok() {
                            self.recorder.stop();
                        }
                        self.publish_recording();
                    }
                    RadioCommand::RecordStop => {
                        self.recorder.stop();
                        self.publish_recording();
                    }
                    other => {
                        if !self.apply(other) {
                            return StreamEnd::Restart;
                        }
                        dirty = true;
                    }
                }
            }
            if dirty {
                if let Err(e) =
                    self.reconfigure(&mut source, &mut spectrum, &mut demod, &mut s, raw_format)
                {
                    return StreamEnd::Error(e.context("reconfiguring"));
                }
            }

            if let Err(e) = source.next(&mut iq, &mut raw) {
                return StreamEnd::Error(e);
            }
            // Skip the DSP entirely for outputs nobody is consuming.
            if self.frame_tx.receiver_count() > 0 {
                let tx = &self.frame_tx;
                let (center, rate) = (s.center_hz as f64, s.sample_rate as f64);
                spectrum.push(&iq, |db| {
                    let _ = tx.send(encode_frame(db, center, rate));
                });
            }
            self.recorder.push_raw(s.center_hz as u64, &raw);
            let listening = self.audio_tx.receiver_count() > 0;
            if listening || self.recorder.wants_demod() {
                let tx = &self.audio_tx;
                let rec = &mut self.recorder;
                demod.process(&iq, |samples, level, open| {
                    rec.push_audio(samples);
                    if listening {
                        let _ = tx.send(encode_audio(samples, level, open));
                    }
                });
                let chan_hz = (s.vfo() as f64 + demod.mix_bias()).round() as u64;
                self.recorder.push_chan(chan_hz, demod.channel());
            }
            if self.recorder.tick(&mut last_rec_publish) {
                self.publish_recording();
            }
        }
    }

    /// Push the difference between the running settings `s` and the
    /// current ones to the source, waterfall and demodulator.
    fn reconfigure(
        &mut self,
        source: &mut Source,
        spectrum: &mut Spectrum,
        demod: &mut Demod,
        s: &mut DeviceConfig,
        raw_format: RawFormat,
    ) -> anyhow::Result<()> {
        let new = self.cur().clone();
        if new.sample_rate != s.sample_rate {
            source.set_sample_rate(new.sample_rate)?;
            spectrum.set_rate(new.sample_rate, self.cfg.fps);
        }
        if new.center_hz != s.center_hz {
            source.tune(new.center_hz)?;
            spectrum.reset();
        }
        if new.gain_db != s.gain_db {
            let gains = self.state_tx.borrow().gains_db.clone();
            source.set_gain(new.gain_db, &gains)?;
        }
        if new.sample_rate != s.sample_rate
            || new.mode != s.mode
            || new.bandwidth() != s.bandwidth()
        {
            *demod = Demod::new(&demod_params(&new));
            // A different IF or sample rate ends any recording.
            self.recorder
                .set_rates(demod.if_rate(), new.sample_rate, raw_format);
            self.publish_recording();
        } else {
            if new.vfo() != s.vfo() || new.center_hz != s.center_hz {
                demod.set_offset(new.vfo() as f64 - new.center_hz as f64);
            }
            if new.squelch_db != s.squelch_db {
                demod.set_squelch(new.squelch_db);
            }
        }
        *s = new;
        Ok(())
    }

    fn publish(&self, f: impl FnOnce(&mut RadioState)) {
        self.state_tx.send_modify(f);
    }

    fn publish_recording(&self) {
        let (status, err, rev) = (
            self.recorder.status(),
            self.recorder.last_error(),
            self.recorder.rev(),
        );
        self.publish(|st| {
            st.recording = status;
            st.rec_error = err;
            st.recordings_rev = rev;
        });
    }

    fn rec_meta(&self, s: &DeviceConfig) -> RecMeta {
        let product = self
            .state_tx
            .borrow()
            .devices
            .iter()
            .find(|d| d.serial == s.serial)
            .map(|d| d.product.clone())
            .unwrap_or_default();
        RecMeta {
            device: s.serial.clone(),
            label: s.label.clone(),
            product,
            mode: s.mode,
            bandwidth_hz: s.bandwidth(),
            vfo_hz: s.vfo(),
            center_hz: s.center_hz,
        }
    }
}

fn demod_params(s: &DeviceConfig) -> DemodParams {
    DemodParams {
        in_rate: s.sample_rate,
        offset_hz: s.vfo() as f64 - s.center_hz as f64,
        mode: s.mode,
        bandwidth_hz: s.bandwidth(),
        squelch_db: s.squelch_db,
    }
}

fn encode_audio(samples: &[f32], level_db: f32, open: bool) -> Bytes {
    let mut b = BytesMut::with_capacity(16 + samples.len() * 2);
    b.put_slice(AUDIO_MAGIC);
    b.put_u16_le(1);
    b.put_u16_le(open as u16);
    b.put_u32_le(AUDIO_RATE);
    b.put_f32_le(level_db);
    for &v in samples {
        b.put_i16_le((v.clamp(-1.0, 1.0) * 32000.0) as i16);
    }
    b.freeze()
}

fn set_from(st: &mut RadioState, s: &DeviceConfig) {
    st.device = s.serial.clone();
    st.kind = s.kind;
    st.label = s.label.clone();
    st.center_hz = s.center_hz;
    st.sample_rate = s.sample_rate;
    st.vfo_hz = s.vfo();
    st.mode = s.mode;
    st.bandwidth_hz = s.bandwidth();
    st.passband = s.mode.passband(s.bandwidth());
    st.squelch_db = s.squelch_db;
    st.gain_db = s.gain_db;
    st.ppm = s.ppm;
    st.direct_sampling = s.direct_sampling;
    st.bias_tee = s.bias_tee;
    st.sample_rates = sample_rates(s.kind);
    st.dial_hz =
        (s.kind == SourceKind::Qmx).then(|| (s.center_hz as i64 - s.qmx.lo_offset_hz) as u32);
}

pub fn initial_state(cfg: &Config) -> RadioState {
    let mut st = RadioState {
        preroll_secs: cfg.recording.preroll_secs,
        raw_available: cfg.recording.raw_preroll_secs > 0,
        ..Default::default()
    };
    set_from(
        &mut st,
        cfg.device(&cfg.default_device)
            .expect("validated in Config::load"),
    );
    st
}

fn list_devices(cfg: &Config) -> Vec<DeviceInfo> {
    let found: Vec<_> = DeviceDescriptors::new()
        .map(|d| d.iter().collect())
        .unwrap_or_default();
    cfg.devices
        .iter()
        .map(|d| {
            if d.kind == SourceKind::Qmx {
                return DeviceInfo {
                    serial: d.serial.clone(),
                    label: d.label.clone(),
                    product: "QMX+ (IQ mode)".into(),
                    present: std::path::Path::new(&d.qmx.cat_port).exists(),
                };
            }
            let hit = found.iter().find(|f| match d.index {
                Some(i) => f.index == i,
                None => f.serial == d.serial,
            });
            DeviceInfo {
                serial: d.serial.clone(),
                label: d.label.clone(),
                product: hit.map(|f| f.product.clone()).unwrap_or_default(),
                present: hit.is_some(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::QmxConfig;

    fn dev(kind: SourceKind, ds: DirectSampling, center: u32, rate: u32) -> DeviceConfig {
        DeviceConfig {
            serial: "t".into(),
            index: None,
            kind,
            qmx: QmxConfig::default(),
            label: "test".into(),
            center_hz: center,
            sample_rate: rate,
            fft_size: None,
            gain_db: None,
            ppm: 0,
            direct_sampling: ds,
            bias_tee: false,
            vfo_hz: None,
            mode: Mode::Usb,
            bandwidth_hz: None,
            squelch_db: None,
        }
    }

    #[test]
    fn validation() {
        // NESDR can't go below 24 MHz without direct sampling...
        let e = validate(&dev(
            SourceKind::Rtl,
            DirectSampling::Off,
            7_000_000,
            2_400_000,
        ))
        .unwrap_err();
        assert!(e.contains("direct sampling"), "{e}");
        // ...but the v3 in direct sampling can.
        assert!(validate(&dev(
            SourceKind::Rtl,
            DirectSampling::Q,
            7_000_000,
            2_400_000
        ))
        .is_ok());
        // The QMX only does 48 kHz, and no WFM.
        assert!(validate(&dev(
            SourceKind::Qmx,
            DirectSampling::Off,
            7_062_000,
            2_400_000
        ))
        .is_err());
        let mut q = dev(SourceKind::Qmx, DirectSampling::Off, 7_062_000, 48_000);
        assert!(validate(&q).is_ok());
        q.mode = Mode::Wfm;
        assert!(validate(&q).is_err());
        // Odd sample rates the RTL rejects.
        assert!(validate(&dev(
            SourceKind::Rtl,
            DirectSampling::Off,
            100_000_000,
            500_000
        ))
        .is_err());
    }

    /// Moving the VFO off-screen recentres so the VFO sits a quarter span
    /// in; on the QMX that lands the dial exactly on the VFO.
    #[test]
    fn vfo_off_screen_recentres() {
        let mut q = dev(SourceKind::Qmx, DirectSampling::Off, 7_062_000, 48_000);
        apply_to(&mut q, &RadioCommand::Vfo { hz: 14_047_500 });
        assert_eq!(q.center_hz, 14_035_500);
        assert_eq!((q.center_hz as i64 - q.qmx.lo_offset_hz) as u32, 14_047_500);
    }
}
