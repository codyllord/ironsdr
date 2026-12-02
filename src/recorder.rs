//! Recording with pre-roll.
//!
//! The radio thread keeps rolling buffers of the last N seconds of
//!   - demodulated audio (48 kHz mono i16)          -> audio.wav
//!   - channel I/Q at the demod's IF rate (ci16_le) -> channel.sigmf-data/-meta
//!   - optionally the full span, raw from the dongle (cu8) -> raw.sigmf-data/-meta
//!
//! Starting a recording hands a copy of the buffers to a writer thread and
//! then streams live chunks to it, so a slow SD card never stalls the USB
//! reader. Each recording is a folder named after its UTC start time,
//! written as `<name>.partial` and renamed when complete.
//!
//! Retunes inside a recording become extra SigMF capture segments. A change
//! of IF or sample rate (mode/bandwidth/rate/device) ends the recording.

use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Context;
use chrono::{DateTime, SecondsFormat, Utc};
use num_complex::Complex32;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tracing::{info, warn};

use crate::dsp::{Mode, AUDIO_RATE};
use crate::source::RawFormat;

/// Elements per ring chunk. Trimming drops whole chunks, so a ring can run
/// over its capacity by at most one chunk.
const CHUNK_MAX: usize = 128 * 1024;
const MIN_FREE_BYTES: u64 = 1 << 30;
/// Data handed to the writer but not on disk yet. Past this the disk can't
/// keep up (raw I/Q is 4.8 MB/s), so the recording stops instead of eating RAM.
const MAX_BACKLOG: u64 = 256 << 20;

#[derive(Debug, Clone, Deserialize)]
pub struct RecordingConfig {
    #[serde(default = "default_rec_dir")]
    pub dir: String,
    /// Seconds of audio + channel I/Q kept before you press record.
    #[serde(default = "default_preroll")]
    pub preroll_secs: u32,
    /// Seconds of full-span raw I/Q kept (4.8 MB/s at 2.4 MS/s). 0 = off.
    #[serde(default = "default_raw_preroll")]
    pub raw_preroll_secs: u32,
    /// Recordings stop on their own after this long.
    #[serde(default = "default_max_secs")]
    pub max_secs: u32,
    /// Oldest recordings are deleted to stay under this. 0 = never prune.
    #[serde(default = "default_max_disk_mb")]
    pub max_disk_mb: u64,
}

impl Default for RecordingConfig {
    fn default() -> Self {
        Self {
            dir: default_rec_dir(),
            preroll_secs: default_preroll(),
            raw_preroll_secs: default_raw_preroll(),
            max_secs: default_max_secs(),
            max_disk_mb: default_max_disk_mb(),
        }
    }
}

fn default_rec_dir() -> String {
    "recordings".into()
}
fn default_preroll() -> u32 {
    30
}
fn default_raw_preroll() -> u32 {
    10
}
fn default_max_secs() -> u32 {
    600
}
fn default_max_disk_mb() -> u64 {
    4000
}

/// What the UI shows while recording.
#[derive(Debug, Clone, Serialize)]
pub struct RecStatus {
    pub name: String,
    /// Seconds captured so far, pre-roll included.
    pub secs: f32,
    pub bytes: u64,
    pub raw: bool,
}

/// Snapshot of the radio settings stored with a recording.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecMeta {
    pub device: String,
    pub label: String,
    pub product: String,
    pub mode: Mode,
    pub bandwidth_hz: u32,
    pub vfo_hz: u32,
    pub center_hz: u32,
}

/// info.json in each recording folder.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordingInfo {
    pub name: String,
    pub started_utc: String,
    pub duration_secs: f64,
    pub preroll_secs: f64,
    #[serde(flatten)]
    pub meta: RecMeta,
}

// ---------------------------------------------------------------- ring

#[derive(Clone)]
struct Chunk<T> {
    /// Centre frequency of this stream while the chunk was captured.
    freq: u64,
    data: Vec<T>,
}

struct Ring<T> {
    chunks: VecDeque<Chunk<T>>,
    len: usize,
    cap: usize,
}

impl<T: Clone> Ring<T> {
    fn new() -> Self {
        Self {
            chunks: VecDeque::new(),
            len: 0,
            cap: 0,
        }
    }

    fn clear(&mut self) {
        self.chunks.clear();
        self.len = 0;
    }

    fn push(&mut self, freq: u64, data: &[T]) {
        if self.cap == 0 || data.is_empty() {
            return;
        }
        match self.chunks.back_mut() {
            Some(c) if c.freq == freq && c.data.len() + data.len() <= CHUNK_MAX => {
                c.data.extend_from_slice(data)
            }
            _ => self.chunks.push_back(Chunk {
                freq,
                data: data.to_vec(),
            }),
        }
        self.len += data.len();
        while let Some(front) = self.chunks.front() {
            if self.len - front.data.len() < self.cap {
                break;
            }
            self.len -= front.data.len();
            self.chunks.pop_front();
        }
    }
}

// ---------------------------------------------------------------- recorder

enum Msg {
    Audio(Vec<i16>),
    Chan(Chunk<[i16; 2]>),
    Raw(Chunk<u8>),
    Stop,
}

struct Active {
    name: String,
    tx: Sender<Msg>,
    /// Bytes sent to the writer that it hasn't written yet.
    backlog: Arc<AtomicU64>,
    started: Instant,
    preroll_secs: f32,
    raw: bool,
    bytes: u64,
}

pub struct Recorder {
    cfg: RecordingConfig,
    audio: Ring<i16>,
    chan: Ring<[i16; 2]>,
    raw: Ring<u8>,
    chan_rate: f64,
    raw_rate: u32,
    raw_format: RawFormat,
    active: Option<Active>,
    /// Bumped by writer threads when a recording lands on disk.
    rev: Arc<AtomicU64>,
    seen_rev: u64,
    last_error: Option<String>,
    /// Set by a writer thread that hit an error (disk full, ...).
    writer_error: Arc<Mutex<Option<String>>>,
    /// Writer threads, so shutdown can wait for recordings to land.
    writers: Vec<std::thread::JoinHandle<()>>,
}

impl Active {
    fn send(&mut self, msg: Msg, bytes: u64) {
        self.bytes += bytes;
        self.backlog.fetch_add(bytes, Ordering::AcqRel);
        let _ = self.tx.send(msg);
    }
}

impl Recorder {
    pub fn new(cfg: RecordingConfig) -> Self {
        if let Err(e) = fs::create_dir_all(&cfg.dir) {
            warn!(dir = %cfg.dir, "can't create recordings dir: {e}");
        }
        recover_partials(Path::new(&cfg.dir));
        let mut audio = Ring::new();
        audio.cap = (cfg.preroll_secs * AUDIO_RATE) as usize;
        Self {
            cfg,
            audio,
            chan: Ring::new(),
            raw: Ring::new(),
            chan_rate: 0.0,
            raw_rate: 0,
            raw_format: RawFormat {
                datatype: "cu8",
                bytes_per_sample: 2,
            },
            active: None,
            rev: Arc::new(AtomicU64::new(0)),
            seen_rev: 0,
            last_error: None,
            writer_error: Arc::new(Mutex::new(None)),
            writers: Vec::new(),
        }
    }

    pub fn raw_available(&self) -> bool {
        self.cfg.raw_preroll_secs > 0
    }

    pub fn rev(&self) -> u64 {
        self.rev.load(Ordering::Acquire)
    }

    pub fn last_error(&self) -> Option<String> {
        self.last_error.clone()
    }

    /// The demodulator has to run whenever there's pre-roll to fill.
    pub fn wants_demod(&self) -> bool {
        self.cfg.preroll_secs > 0 || self.active.is_some()
    }

    /// Call whenever the demod or the dongle is rebuilt. A rate change makes
    /// the buffered I/Q meaningless and ends any recording.
    pub fn set_rates(&mut self, chan_rate: f64, raw_rate: u32, raw_format: RawFormat) {
        if chan_rate != self.chan_rate || raw_rate != self.raw_rate || raw_format != self.raw_format
        {
            if self.active.is_some() {
                info!("rate changed, ending recording");
                self.stop();
            }
            self.chan.clear();
            self.raw.clear();
            self.chan_rate = chan_rate;
            self.raw_rate = raw_rate;
            self.raw_format = raw_format;
            self.chan.cap = (self.cfg.preroll_secs as f64 * chan_rate) as usize;
            self.raw.cap = (self.cfg.raw_preroll_secs as usize)
                * raw_rate as usize
                * raw_format.bytes_per_sample;
        }
    }

    /// Device switch: nothing buffered belongs to the new device.
    pub fn reset(&mut self) {
        self.stop();
        self.audio.clear();
        self.chan.clear();
        self.raw.clear();
        self.chan_rate = 0.0;
        self.raw_rate = 0;
    }

    pub fn push_audio(&mut self, samples: &[f32]) {
        let v: Vec<i16> = samples
            .iter()
            .map(|&s| (s.clamp(-1.0, 1.0) * 32000.0) as i16)
            .collect();
        self.audio.push(0, &v);
        if let Some(a) = &mut self.active {
            let n = (v.len() * 2) as u64;
            a.send(Msg::Audio(v), n);
        }
    }

    pub fn push_chan(&mut self, freq: u64, iq: &[Complex32]) {
        let v: Vec<[i16; 2]> = iq
            .iter()
            .map(|c| {
                [
                    (c.re.clamp(-1.0, 1.0) * 32767.0) as i16,
                    (c.im.clamp(-1.0, 1.0) * 32767.0) as i16,
                ]
            })
            .collect();
        self.chan.push(freq, &v);
        if let Some(a) = &mut self.active {
            let n = (v.len() * 4) as u64;
            a.send(Msg::Chan(Chunk { freq, data: v }), n);
        }
    }

    pub fn push_raw(&mut self, freq: u64, data: &[u8]) {
        self.raw.push(freq, data);
        if let Some(a) = &mut self.active {
            if a.raw {
                a.send(
                    Msg::Raw(Chunk {
                        freq,
                        data: data.to_vec(),
                    }),
                    data.len() as u64,
                );
            }
        }
    }

    pub fn start(&mut self, meta: RecMeta, raw: bool) -> anyhow::Result<String> {
        self.last_error = None;
        let res = self.start_inner(meta, raw);
        if let Err(e) = &res {
            self.last_error = Some(format!("{e:#}"));
        }
        res
    }

    fn start_inner(&mut self, meta: RecMeta, raw: bool) -> anyhow::Result<String> {
        anyhow::ensure!(self.active.is_none(), "already recording");
        anyhow::ensure!(self.chan_rate > 0.0, "radio isn't streaming yet");
        let raw = raw && self.raw_available();
        let free = free_bytes(Path::new(&self.cfg.dir))?;
        anyhow::ensure!(
            free > MIN_FREE_BYTES,
            "only {} MB free on the recordings disk",
            free >> 20
        );

        let now = Utc::now();
        let name = format!(
            "{}_{:.4}MHz_{}",
            now.format("%Y%m%dT%H%M%SZ"),
            meta.vfo_hz as f64 / 1e6,
            meta.mode.as_str()
        );
        let preroll = self.audio.len as f64 / AUDIO_RATE as f64;
        let chan_secs = self.chan.len as f64 / self.chan_rate;
        let raw_secs =
            self.raw.len as f64 / (self.raw_format.bytes_per_sample as f64 * self.raw_rate as f64);
        let at = |secs: f64| now - chrono::Duration::milliseconds((secs * 1000.0) as i64);

        let spec = WriterSpec {
            root: PathBuf::from(&self.cfg.dir),
            name: name.clone(),
            info: RecordingInfo {
                name: name.clone(),
                started_utc: at(preroll).to_rfc3339_opts(SecondsFormat::Millis, true),
                duration_secs: 0.0,
                preroll_secs: preroll,
                meta,
            },
            chan_rate: self.chan_rate,
            chan_start: at(chan_secs),
            raw: raw.then(|| (self.raw_rate, at(raw_secs), self.raw_format)),
            max_disk_mb: self.cfg.max_disk_mb,
            rev: self.rev.clone(),
            backlog: Arc::new(AtomicU64::new(0)),
        };
        let backlog = spec.backlog.clone();
        let (tx, rx) = mpsc::channel();
        *self.writer_error.lock().unwrap() = None;
        let writer_error = self.writer_error.clone();
        self.writers.retain(|h| !h.is_finished());
        let handle = std::thread::Builder::new()
            .name("rec-writer".into())
            .spawn(move || {
                let name = spec.name.clone();
                if let Err(e) = write_recording(spec, rx) {
                    warn!(%name, "recording failed: {e:#}");
                    *writer_error.lock().unwrap() = Some(format!("recording failed: {e:#}"));
                }
            })
            .context("starting writer thread")?;
        self.writers.push(handle);

        // Pre-roll first, then live chunks follow through the same channel.
        let mut a = Active {
            name: name.clone(),
            tx,
            backlog,
            started: Instant::now(),
            preroll_secs: preroll as f32,
            raw,
            bytes: 0,
        };
        for c in &self.audio.chunks {
            a.send(Msg::Audio(c.data.clone()), (c.data.len() * 2) as u64);
        }
        for c in &self.chan.chunks {
            a.send(Msg::Chan(c.clone()), (c.data.len() * 4) as u64);
        }
        if raw {
            for c in &self.raw.chunks {
                a.send(Msg::Raw(c.clone()), c.data.len() as u64);
            }
        }
        info!(%name, preroll_secs = preroll, raw, "recording started");
        self.active = Some(a);
        Ok(name)
    }

    /// Shutdown: end any recording and wait for every writer to finish, so
    /// a restart (a deploy, say) doesn't leave a half-written recording.
    pub fn finish(&mut self) {
        self.stop();
        for h in self.writers.drain(..) {
            let _ = h.join();
        }
    }

    pub fn stop(&mut self) {
        if let Some(a) = self.active.take() {
            let _ = a.tx.send(Msg::Stop);
            info!(name = %a.name, "recording stopped");
        }
    }

    /// Enforce the length limit. Returns true when the UI should refresh:
    /// once a second while recording, and when a recording lands on disk.
    pub fn tick(&mut self, last_publish: &mut Instant) -> bool {
        if let Some(err) = self.writer_error.lock().unwrap().take() {
            // The writer is gone; stop feeding it and tell the user.
            self.active = None;
            self.last_error = Some(err);
            return true;
        }
        if let Some(a) = &self.active {
            if a.started.elapsed() >= Duration::from_secs(self.cfg.max_secs as u64) {
                info!("max recording length reached");
                self.stop();
                return true;
            }
            let backlog = a.backlog.load(Ordering::Acquire);
            if backlog > MAX_BACKLOG {
                warn!(backlog, "recordings disk can't keep up; stopping");
                self.stop();
                self.last_error = Some(format!(
                    "stopped: the recordings disk fell {} MB behind",
                    backlog >> 20
                ));
                return true;
            }
        }
        let rev = self.rev();
        let landed = rev != self.seen_rev;
        self.seen_rev = rev;
        if landed || (self.active.is_some() && last_publish.elapsed() >= Duration::from_secs(1)) {
            *last_publish = Instant::now();
            return true;
        }
        false
    }

    pub fn status(&self) -> Option<RecStatus> {
        self.active.as_ref().map(|a| RecStatus {
            name: a.name.clone(),
            secs: a.preroll_secs + a.started.elapsed().as_secs_f32(),
            bytes: a.bytes,
            raw: a.raw,
        })
    }
}

// ---------------------------------------------------------------- writer

struct WriterSpec {
    root: PathBuf,
    name: String,
    info: RecordingInfo,
    chan_rate: f64,
    chan_start: DateTime<Utc>,
    raw: Option<(u32, DateTime<Utc>, RawFormat)>,
    max_disk_mb: u64,
    rev: Arc<AtomicU64>,
    backlog: Arc<AtomicU64>,
}

/// One SigMF data file plus the capture segments for its meta file.
struct SigmfStream {
    file: BufWriter<File>,
    samples: u64,
    bytes_per_sample: u64,
    captures: Vec<(u64, u64)>, // (sample_start, frequency)
    buf: Vec<u8>,
}

impl SigmfStream {
    fn create(path: &Path, bytes_per_sample: u64) -> anyhow::Result<Self> {
        let file = File::create(path).with_context(|| format!("creating {}", path.display()))?;
        Ok(Self {
            file: BufWriter::with_capacity(1 << 20, file),
            samples: 0,
            bytes_per_sample,
            captures: Vec::new(),
            buf: Vec::new(),
        })
    }

    fn mark(&mut self, freq: u64) {
        if self.captures.last().map(|c| c.1) != Some(freq) {
            self.captures.push((self.samples, freq));
        }
    }

    fn write_meta(
        mut self,
        path: &Path,
        datatype: &str,
        rate: f64,
        hw: &str,
        desc: &str,
        start: DateTime<Utc>,
    ) -> anyhow::Result<()> {
        self.file.flush()?;
        if self.captures.is_empty() {
            self.captures.push((0, 0));
        }
        let captures: Vec<_> = self
            .captures
            .iter()
            .enumerate()
            .map(|(i, &(s, f))| {
                let mut c = json!({ "core:sample_start": s, "core:frequency": f });
                if i == 0 {
                    c["core:datetime"] = json!(start.to_rfc3339_opts(SecondsFormat::Millis, true));
                }
                c
            })
            .collect();
        let meta = json!({
            "global": {
                "core:datatype": datatype,
                "core:sample_rate": rate,
                "core:version": "1.2.0",
                "core:hw": hw,
                "core:recorder": "ironsdr",
                "core:description": desc,
            },
            "captures": captures,
            "annotations": [],
        });
        fs::write(path, serde_json::to_vec_pretty(&meta)?)?;
        Ok(())
    }
}

fn write_recording(spec: WriterSpec, rx: Receiver<Msg>) -> anyhow::Result<()> {
    let partial = spec.root.join(format!("{}.partial", spec.name));
    fs::create_dir_all(&partial).with_context(|| format!("creating {}", partial.display()))?;

    // info.json goes in first so a crash mid-recording can be recovered.
    fs::write(
        partial.join("info.json"),
        serde_json::to_vec_pretty(&spec.info)?,
    )?;
    let mut wav = WavWriter::create(&partial.join("audio.wav"), AUDIO_RATE)?;
    let mut chan = SigmfStream::create(&partial.join("channel.sigmf-data"), 4)?;
    let mut raw = match spec.raw {
        Some((_, _, fmt)) => Some(SigmfStream::create(
            &partial.join("raw.sigmf-data"),
            fmt.bytes_per_sample as u64,
        )?),
        None => None,
    };

    for msg in rx {
        let n = match &msg {
            Msg::Audio(v) => v.len() as u64 * 2,
            Msg::Chan(c) => c.data.len() as u64 * 4,
            Msg::Raw(c) => c.data.len() as u64,
            Msg::Stop => 0,
        };
        match msg {
            Msg::Audio(v) => wav.write(&v)?,
            Msg::Chan(c) => {
                chan.mark(c.freq);
                chan.buf.clear();
                for s in &c.data {
                    chan.buf.extend_from_slice(&s[0].to_le_bytes());
                    chan.buf.extend_from_slice(&s[1].to_le_bytes());
                }
                chan.file.write_all(&chan.buf)?;
                chan.samples += c.data.len() as u64;
            }
            Msg::Raw(c) => {
                if let Some(r) = &mut raw {
                    r.mark(c.freq);
                    r.file.write_all(&c.data)?;
                    r.samples += c.data.len() as u64 / r.bytes_per_sample;
                }
            }
            Msg::Stop => break,
        }
        spec.backlog.fetch_sub(n, Ordering::AcqRel);
    }

    let m = &spec.info.meta;
    let hw = format!("{} ({})", m.label, m.product);
    let desc = format!(
        "{} {:.4} MHz, {} Hz bandwidth",
        m.mode.as_str().to_uppercase(),
        m.vfo_hz as f64 / 1e6,
        m.bandwidth_hz
    );
    let audio_samples = wav.finish()?;
    chan.write_meta(
        &partial.join("channel.sigmf-meta"),
        "ci16_le",
        spec.chan_rate,
        &hw,
        &format!("Channel I/Q, {desc}"),
        spec.chan_start,
    )?;
    if let (Some(r), Some((rate, start, fmt))) = (raw, spec.raw) {
        r.write_meta(
            &partial.join("raw.sigmf-meta"),
            fmt.datatype,
            rate as f64,
            &hw,
            &format!("Full-span raw I/Q, {desc}"),
            start,
        )?;
    }

    let mut info = spec.info;
    info.duration_secs = audio_samples as f64 / AUDIO_RATE as f64;
    fs::write(partial.join("info.json"), serde_json::to_vec_pretty(&info)?)?;
    let done = spec.root.join(&spec.name);
    fs::rename(&partial, &done)?;
    info!(name = %spec.name, secs = info.duration_secs, "recording saved");

    if spec.max_disk_mb > 0 {
        prune(&spec.root, spec.max_disk_mb << 20, &spec.name);
    }
    spec.rev.fetch_add(1, Ordering::AcqRel);
    Ok(())
}

/// Recordings left as `<name>.partial` by a crash (nothing is writing at
/// startup): fix up the WAV header and info.json and keep them. The SigMF
/// data is kept but has no .sigmf-meta. Folders without an info.json
/// aren't ours to judge and are left alone.
fn recover_partials(root: &Path) {
    let Ok(rd) = fs::read_dir(root) else { return };
    for e in rd.filter_map(|e| e.ok()) {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(base) = name.strip_suffix(".partial") else {
            continue;
        };
        let dir = e.path();
        let Ok(mut info) = fs::read(dir.join("info.json"))
            .map_err(anyhow::Error::from)
            .and_then(|b| Ok(serde_json::from_slice::<RecordingInfo>(&b)?))
        else {
            continue;
        };
        let res = (|| -> anyhow::Result<()> {
            let wav = dir.join("audio.wav");
            let len = fs::metadata(&wav)?.len();
            let data = len.saturating_sub(44) & !1;
            let mut f = fs::OpenOptions::new().write(true).open(&wav)?;
            f.seek(SeekFrom::Start(4))?;
            f.write_all(&(36 + data as u32).to_le_bytes())?;
            f.seek(SeekFrom::Start(40))?;
            f.write_all(&(data as u32).to_le_bytes())?;
            info.duration_secs = (data / 2) as f64 / AUDIO_RATE as f64;
            fs::write(dir.join("info.json"), serde_json::to_vec_pretty(&info)?)?;
            let mut to = root.join(base);
            if to.exists() {
                to = root.join(format!("{base}-recovered"));
            }
            fs::rename(&dir, &to)?;
            warn!(name = %base, secs = info.duration_secs, "recovered an unfinished recording");
            Ok(())
        })();
        if let Err(e) = res {
            warn!(%name, "couldn't recover unfinished recording: {e:#}");
        }
    }
}

/// Delete the oldest finished recordings until the total fits.
fn prune(root: &Path, cap: u64, keep: &str) {
    let mut recs: Vec<(String, u64)> = list_dirs(root)
        .into_iter()
        .map(|n| (n.clone(), dir_size(&root.join(&n))))
        .collect();
    recs.sort(); // names start with the UTC timestamp
    let mut total: u64 = recs.iter().map(|r| r.1).sum();
    for (name, size) in recs {
        if total <= cap {
            break;
        }
        if name == keep {
            continue;
        }
        match fs::remove_dir_all(root.join(&name)) {
            Ok(()) => {
                info!(%name, "pruned old recording");
                total -= size;
            }
            Err(e) => warn!(%name, "prune failed: {e}"),
        }
    }
}

/// Finished recording folders, oldest first. Only folders holding an
/// info.json count, so pruning and the delete API can never touch anything
/// else that lives in the recordings dir.
pub fn list_dirs(root: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(root)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
                .filter(|e| e.path().join("info.json").is_file())
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| !n.ends_with(".partial") && !n.starts_with('.'))
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

pub fn dir_size(dir: &Path) -> u64 {
    fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter_map(|e| e.metadata().ok())
                .map(|m| m.len())
                .sum()
        })
        .unwrap_or(0)
}

fn free_bytes(path: &Path) -> anyhow::Result<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c = CString::new(path.as_os_str().as_bytes())?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: c is a valid NUL-terminated path and st is a properly sized out-param.
    let rc = unsafe { libc::statvfs(c.as_ptr(), &mut st) };
    anyhow::ensure!(
        rc == 0,
        "statvfs {}: {}",
        path.display(),
        std::io::Error::last_os_error()
    );
    Ok(st.f_bavail as u64 * st.f_frsize as u64)
}

/// 16-bit mono WAV whose header sizes are patched in on finish.
struct WavWriter {
    file: BufWriter<File>,
    samples: u64,
    buf: Vec<u8>,
}

impl WavWriter {
    fn create(path: &Path, rate: u32) -> anyhow::Result<Self> {
        let mut file = BufWriter::new(
            File::create(path).with_context(|| format!("creating {}", path.display()))?,
        );
        let mut h = Vec::with_capacity(44);
        h.extend_from_slice(b"RIFF");
        h.extend_from_slice(&0u32.to_le_bytes());
        h.extend_from_slice(b"WAVEfmt ");
        h.extend_from_slice(&16u32.to_le_bytes());
        h.extend_from_slice(&1u16.to_le_bytes()); // PCM
        h.extend_from_slice(&1u16.to_le_bytes()); // mono
        h.extend_from_slice(&rate.to_le_bytes());
        h.extend_from_slice(&(rate * 2).to_le_bytes());
        h.extend_from_slice(&2u16.to_le_bytes());
        h.extend_from_slice(&16u16.to_le_bytes());
        h.extend_from_slice(b"data");
        h.extend_from_slice(&0u32.to_le_bytes());
        file.write_all(&h)?;
        Ok(Self {
            file,
            samples: 0,
            buf: Vec::new(),
        })
    }

    fn write(&mut self, s: &[i16]) -> anyhow::Result<()> {
        self.buf.clear();
        for v in s {
            self.buf.extend_from_slice(&v.to_le_bytes());
        }
        self.file.write_all(&self.buf)?;
        self.samples += s.len() as u64;
        Ok(())
    }

    fn finish(mut self) -> anyhow::Result<u64> {
        let data = (self.samples * 2) as u32;
        self.file.flush()?;
        let f = self.file.get_mut();
        f.seek(SeekFrom::Start(4))?;
        f.write_all(&(36 + data).to_le_bytes())?;
        f.seek(SeekFrom::Start(40))?;
        f.write_all(&data.to_le_bytes())?;
        f.flush()?;
        Ok(self.samples)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CU8: RawFormat = RawFormat {
        datatype: "cu8",
        bytes_per_sample: 2,
    };

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ironsdr-test-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn meta() -> RecMeta {
        RecMeta {
            device: "vhf".into(),
            label: "VHF".into(),
            product: "NESDR".into(),
            mode: Mode::Nfm,
            bandwidth_hz: 12_500,
            vfo_hz: 146_520_000,
            center_hz: 146_000_000,
        }
    }

    fn cfg(dir: &Path) -> RecordingConfig {
        RecordingConfig {
            dir: dir.to_string_lossy().into(),
            preroll_secs: 2,
            raw_preroll_secs: 1,
            max_secs: 600,
            max_disk_mb: 0,
        }
    }

    #[test]
    fn ring_keeps_roughly_cap() {
        let mut r: Ring<u8> = Ring::new();
        r.cap = 1000;
        for _ in 0..100 {
            r.push(1, &[0u8; 300]);
        }
        assert!(r.len >= 1000 && r.len < 1000 + CHUNK_MAX, "len {}", r.len);
    }

    #[test]
    fn ring_splits_chunks_on_retune() {
        let mut r: Ring<u8> = Ring::new();
        r.cap = 10_000;
        r.push(1, &[0; 10]);
        r.push(1, &[0; 10]);
        r.push(2, &[0; 10]);
        assert_eq!(r.chunks.len(), 2);
        assert_eq!(r.len, 30);
    }

    /// Pre-roll + live data + a retune end up as a complete recording with
    /// the right WAV length and two SigMF capture segments.
    #[test]
    fn recording_round_trip() {
        let dir = tmpdir("rt");
        let mut rec = Recorder::new(cfg(&dir));
        rec.set_rates(48_000.0, 2_400_000, CU8);
        let iq = vec![Complex32::new(0.5, -0.5); 4800];
        for _ in 0..10 {
            rec.push_audio(&[0.25; 4800]); // 1 s pre-roll in total
            rec.push_chan(146_520_000, &iq);
            rec.push_raw(146_000_000, &[128u8; 9600]);
        }
        rec.start(meta(), true).unwrap();
        rec.push_audio(&[0.25; 4800]);
        rec.push_chan(146_530_000, &iq); // retune mid-recording
        rec.push_raw(146_000_000, &[128u8; 9600]);
        rec.stop();

        let mut name = None;
        for _ in 0..100 {
            name = list_dirs(&dir).into_iter().next();
            if name.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let d = dir.join(name.expect("recording landed"));
        let wav = fs::read(d.join("audio.wav")).unwrap();
        assert_eq!(wav.len(), 44 + 11 * 4800 * 2);
        assert_eq!(
            u32::from_le_bytes(wav[40..44].try_into().unwrap()) as usize,
            11 * 4800 * 2
        );

        let meta: serde_json::Value =
            serde_json::from_slice(&fs::read(d.join("channel.sigmf-meta")).unwrap()).unwrap();
        assert_eq!(meta["global"]["core:datatype"], "ci16_le");
        let caps = meta["captures"].as_array().unwrap();
        assert_eq!(caps.len(), 2);
        assert_eq!(caps[1]["core:sample_start"], 10 * 4800);
        assert_eq!(caps[1]["core:frequency"], 146_530_000u64);
        assert_eq!(
            fs::metadata(d.join("channel.sigmf-data")).unwrap().len(),
            11 * 4800 * 4
        );
        assert!(d.join("raw.sigmf-meta").exists());
        let info: RecordingInfo =
            serde_json::from_slice(&fs::read(d.join("info.json")).unwrap()).unwrap();
        assert!((info.duration_secs - 1.1).abs() < 1e-9);
        assert!((info.preroll_secs - 1.0).abs() < 1e-9);
        assert_eq!(rec.rev(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// If the writer can't write, the recording stops and says why instead
    /// of pretending to record.
    #[test]
    fn writer_failure_is_reported() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tmpdir("fail");
        let mut rec = Recorder::new(cfg(&dir));
        rec.set_rates(48_000.0, 2_400_000, CU8);
        rec.push_audio(&[0.1; 4800]);
        // Read-only recordings dir: statvfs passes, the writer's mkdir fails.
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
        rec.start(meta(), false).unwrap();
        let mut last = Instant::now();
        for _ in 0..200 {
            rec.tick(&mut last);
            if rec.status().is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(rec.status().is_none(), "still claims to be recording");
        assert!(rec.last_error().unwrap().contains("recording failed"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn prune_only_touches_recordings() {
        let dir = tmpdir("prune");
        fs::create_dir_all(dir.join("my-other-stuff")).unwrap();
        fs::write(dir.join("my-other-stuff/big.bin"), vec![0u8; 3 << 20]).unwrap();
        for n in ["20260101T000000Z_a", "20260102T000000Z_b"] {
            fs::create_dir_all(dir.join(n)).unwrap();
            fs::write(dir.join(n).join("info.json"), "{}").unwrap();
            fs::write(dir.join(n).join("audio.wav"), vec![0u8; 1 << 20]).unwrap();
        }
        prune(&dir, 1 << 20, "20260102T000000Z_b");
        assert!(dir.join("my-other-stuff/big.bin").exists());
        assert!(!dir.join("20260101T000000Z_a").exists());
        assert!(dir.join("20260102T000000Z_b").exists());
        assert_eq!(list_dirs(&dir), vec!["20260102T000000Z_b".to_string()]);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A recording cut off by a crash comes back on the next start, and
    /// finish() waits for an in-flight recording to land.
    #[test]
    fn crash_recovery_and_clean_finish() {
        let dir = tmpdir("recover");
        let mut rec = Recorder::new(cfg(&dir));
        rec.set_rates(48_000.0, 2_400_000, CU8);
        rec.push_audio(&[0.1; 4800]);
        rec.start(meta(), false).unwrap();
        rec.push_audio(&[0.1; 4800]);
        rec.finish();
        assert_eq!(
            list_dirs(&dir).len(),
            1,
            "finish() returned before the recording landed"
        );

        // Fake a crash: a .partial with info.json and a WAV whose header says 0 bytes.
        let crashed = dir.join("20260101T000000Z_crash.partial");
        fs::create_dir_all(&crashed).unwrap();
        let info = RecordingInfo {
            name: "c".into(),
            started_utc: String::new(),
            duration_secs: 0.0,
            preroll_secs: 0.0,
            meta: meta(),
        };
        fs::write(
            crashed.join("info.json"),
            serde_json::to_vec(&info).unwrap(),
        )
        .unwrap();
        let mut wav = WavWriter::create(&crashed.join("audio.wav"), AUDIO_RATE).unwrap();
        wav.write(&[0i16; 9600]).unwrap();
        wav.file.flush().unwrap();
        drop(wav);
        fs::create_dir_all(dir.join("unrelated.partial")).unwrap();
        let _rec = Recorder::new(cfg(&dir));
        let got = dir.join("20260101T000000Z_crash");
        let wav = fs::read(got.join("audio.wav")).unwrap();
        assert_eq!(
            u32::from_le_bytes(wav[40..44].try_into().unwrap()),
            9600 * 2
        );
        let info: RecordingInfo =
            serde_json::from_slice(&fs::read(got.join("info.json")).unwrap()).unwrap();
        assert!((info.duration_secs - 0.2).abs() < 1e-9);
        assert!(dir.join("unrelated.partial").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rate_change_ends_recording() {
        let dir = tmpdir("rate");
        let mut rec = Recorder::new(cfg(&dir));
        rec.set_rates(48_000.0, 2_400_000, CU8);
        rec.push_audio(&[0.1; 4800]);
        rec.start(meta(), false).unwrap();
        rec.set_rates(240_000.0, 2_400_000, CU8);
        assert!(rec.status().is_none());
        let _ = fs::remove_dir_all(&dir);
    }
}
