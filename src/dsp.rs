//! Demodulation chain: raw RTL I/Q at the dongle's rate -> 48 kHz mono audio.
//!
//!   u8 I/Q -> mix VFO to 0 Hz -> FIR decimate to IF rate -> channel filter
//!          -> demod (FM / AM / SSB / CW) -> audio filter -> resample to 48 kHz
//!
//! SSB is done by mixing the passband's middle (not the VFO) down to 0 Hz,
//! low-passing to half the bandwidth, then mixing back up and taking the real
//! part. That keeps one sideband with ordinary real low-pass filters.

use std::f32::consts::PI;
use std::ops::{AddAssign, Mul};

use num_complex::Complex32;
use serde::{Deserialize, Serialize};

pub const AUDIO_RATE: u32 = 48_000;
/// Audio samples per chunk handed to `emit` (~21 ms).
const CHUNK: usize = 1024;
/// Low edge of the SSB passband, Hz from the VFO.
const SSB_LOW_CUT: f32 = 200.0;
const CW_PITCH: f32 = 700.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Wfm,
    Nfm,
    Am,
    Usb,
    Lsb,
    Cw,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Wfm => "wfm",
            Mode::Nfm => "nfm",
            Mode::Am => "am",
            Mode::Usb => "usb",
            Mode::Lsb => "lsb",
            Mode::Cw => "cw",
        }
    }

    pub fn default_bandwidth(self) -> u32 {
        match self {
            Mode::Wfm => 180_000,
            Mode::Nfm => 12_500,
            Mode::Am => 10_000,
            Mode::Usb | Mode::Lsb => 2_700,
            Mode::Cw => 500,
        }
    }

    /// Passband edges relative to the VFO, Hz. The UI draws this.
    pub fn passband(self, bw: u32) -> (f32, f32) {
        let bw = bw as f32;
        match self {
            Mode::Usb => (SSB_LOW_CUT, SSB_LOW_CUT + bw),
            Mode::Lsb => (-SSB_LOW_CUT - bw, -SSB_LOW_CUT),
            _ => (-bw / 2.0, bw / 2.0),
        }
    }
}

// ---------------------------------------------------------------- filters

/// Windowed-sinc (Blackman) low-pass. `cutoff` and `transition` are fractions
/// of the sample rate. Unity gain at DC; always odd length, symmetric.
pub fn lowpass(cutoff: f32, transition: f32, max_taps: usize) -> Vec<f32> {
    let n = ((5.5 / transition).ceil() as usize).clamp(15, max_taps) | 1;
    let m = (n - 1) as f32 / 2.0;
    let mut taps: Vec<f32> = (0..n)
        .map(|i| {
            let x = i as f32 - m;
            let sinc = if x == 0.0 {
                2.0 * cutoff
            } else {
                (2.0 * PI * cutoff * x).sin() / (PI * x)
            };
            let r = i as f32 / (n - 1) as f32;
            let w = 0.42 - 0.5 * (2.0 * PI * r).cos() + 0.08 * (4.0 * PI * r).cos();
            sinc * w
        })
        .collect();
    let sum: f32 = taps.iter().sum();
    taps.iter_mut().for_each(|t| *t /= sum);
    taps
}

/// FIR filter with integer decimation. Only computes the outputs it keeps.
/// Taps must be symmetric (all ours are), so their order doesn't matter.
pub struct Fir<T> {
    taps: Vec<f32>,
    decim: usize,
    hist: Vec<T>, // 2n long so the window is always one contiguous slice
    pos: usize,
    phase: usize,
}

impl<T> Fir<T>
where
    T: Copy + Default + AddAssign + Mul<f32, Output = T>,
{
    pub fn new(taps: Vec<f32>, decim: usize) -> Self {
        let n = taps.len();
        Self {
            taps,
            decim: decim.max(1),
            hist: vec![T::default(); 2 * n],
            pos: 0,
            phase: 0,
        }
    }

    pub fn process(&mut self, input: &[T], out: &mut Vec<T>) {
        let n = self.taps.len();
        for &x in input {
            // Compare, not `%`: an integer divide per sample adds up at 2.4 MS/s.
            self.pos += 1;
            if self.pos == n {
                self.pos = 0;
            }
            self.hist[self.pos] = x;
            self.hist[self.pos + n] = x;
            self.phase += 1;
            if self.phase == self.decim {
                self.phase = 0;
                let win = &self.hist[self.pos + 1..self.pos + 1 + n];
                out.push(dot(win, &self.taps));
            }
        }
    }
}

/// Dot product with four independent accumulators: float adds can't be
/// reordered by the compiler, so one accumulator is a serial chain of
/// add latencies. Four lets them overlap (~2x on the long first stage).
#[inline]
fn dot<T>(x: &[T], taps: &[f32]) -> T
where
    T: Copy + Default + AddAssign + Mul<f32, Output = T>,
{
    let mut acc = [T::default(); 4];
    let (xc, xr) = x.as_chunks::<4>();
    let (tc, tr) = taps.as_chunks::<4>();
    for (xs, ts) in xc.iter().zip(tc) {
        for k in 0..4 {
            acc[k] += xs[k] * ts[k];
        }
    }
    for (&v, &t) in xr.iter().zip(tr) {
        acc[0] += v * t;
    }
    let [mut a, b, c, d] = acc;
    a += b;
    a += c;
    a += d;
    a
}

/// Complex oscillator by repeated rotation, renormalised so it can't drift.
struct Nco {
    phase: Complex32,
    step: Complex32,
    count: u32,
}

impl Nco {
    fn new(freq: f64, rate: f64) -> Self {
        let w = (2.0 * std::f64::consts::PI * freq / rate) as f32;
        Self {
            phase: Complex32::new(1.0, 0.0),
            step: Complex32::from_polar(1.0, w),
            count: 0,
        }
    }

    #[inline]
    fn next(&mut self) -> Complex32 {
        let p = self.phase;
        self.phase *= self.step;
        self.count = self.count.wrapping_add(1);
        if self.count & 1023 == 0 {
            self.phase /= self.phase.norm();
        }
        p
    }
}

/// Linear-interpolating rate converter for audio that is already band-limited
/// well below both Nyquists.
struct Resampler {
    step: f64,
    pos: f64,
    prev: f32,
}

impl Resampler {
    fn new(in_rate: f64, out_rate: f64) -> Self {
        Self {
            step: in_rate / out_rate,
            pos: 0.0,
            prev: 0.0,
        }
    }

    fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        for &x in input {
            while self.pos < 1.0 {
                out.push(self.prev + (x - self.prev) * self.pos as f32);
                self.pos += self.step;
            }
            self.pos -= 1.0;
            self.prev = x;
        }
    }
}

/// Peak-following AGC: instant attack, then hold the gain for a moment
/// (so pauses between words or Morse elements don't pump the noise up) and
/// release slowly. Gain is capped so a quiet band stays quiet.
struct Agc {
    peak: f32,
    hang: u32,
    hang_left: u32,
    decay: f32,
}

/// Lowest peak the AGC normalises to: at most 60 dB of gain.
const AGC_FLOOR: f32 = 5e-4;

impl Agc {
    fn new(rate: f32) -> Self {
        Self {
            peak: AGC_FLOOR,
            hang: (0.8 * rate) as u32,
            hang_left: 0,
            decay: (-1.0 / (1.5 * rate)).exp(),
        }
    }

    #[inline]
    fn process(&mut self, x: f32) -> f32 {
        let a = x.abs();
        if a >= self.peak {
            self.peak = a;
            self.hang_left = self.hang;
        } else if self.hang_left > 0 {
            self.hang_left -= 1;
        } else {
            self.peak = (self.peak * self.decay).max(a).max(AGC_FLOOR);
        }
        x * (0.5 / self.peak)
    }
}

/// Splits a total decimation into stages of at most 10. Picks the largest
/// total <= `max_total` whose prime factors are all <= 7.
fn decimation_stages(max_total: usize) -> Vec<usize> {
    let max_total = max_total.max(1);
    let total = (1..=max_total)
        .rev()
        .find(|&d| {
            let mut r = d;
            for p in [2, 3, 5, 7] {
                while r % p == 0 {
                    r /= p;
                }
            }
            r == 1
        })
        .unwrap_or(1);
    let mut factors = Vec::new();
    let mut r = total;
    for p in [7, 5, 3, 2] {
        while r % p == 0 {
            factors.push(p);
            r /= p;
        }
    }
    // Greedily merge factors into stages up to 10, biggest first.
    let mut stages: Vec<usize> = Vec::new();
    for f in factors {
        match stages.iter_mut().find(|s| **s * f <= 10) {
            Some(s) => *s *= f,
            None => stages.push(f),
        }
    }
    stages.sort_unstable_by(|a, b| b.cmp(a));
    stages
}

// ---------------------------------------------------------------- demodulator

pub struct DemodParams {
    pub in_rate: u32,
    /// VFO minus the dongle's centre frequency, Hz.
    pub offset_hz: f64,
    pub mode: Mode,
    pub bandwidth_hz: u32,
    /// Mute below this channel power (dBFS). None = always open.
    pub squelch_db: Option<f32>,
}

pub struct Demod {
    mode: Mode,
    in_rate: f64,
    if_rate: f64,
    /// Where the mixer puts 0 Hz relative to the VFO (SSB passband middle).
    mix_bias: f64,
    nco: Nco,
    stages: Vec<Fir<Complex32>>,
    chan: Option<Fir<Complex32>>,
    post: Option<Nco>,
    fm_scale: f32,
    last: Complex32,
    deemph: Option<(f32, f32)>, // (alpha, state)
    dc: (f32, f32),             // (x[n-1], y[n-1])
    agc: Agc,
    audio_fir: Option<Fir<f32>>,
    resamp: Resampler,
    squelch_db: Option<f32>,
    open: bool,
    // scratch buffers, reused every call
    a: Vec<Complex32>,
    b: Vec<Complex32>,
    audio: Vec<f32>,
    audio2: Vec<f32>,
    out: Vec<f32>,
    level_acc: (f64, usize),
    level_db: f32,
}

impl Demod {
    pub fn new(p: &DemodParams) -> Self {
        let in_rate = p.in_rate as f64;
        let bw = p.bandwidth_hz as f64;
        let min_if = match p.mode {
            Mode::Wfm => 240_000.0_f64.max(bw * 1.2),
            // CW runs at ~12 kHz so the channel filter's taps buy steep skirts
            // (at 48 kHz, 401 taps can't make a 250 Hz filter narrower than
            // ~700 Hz). Linear upsampling to 48k leaves the image of a 700 Hz
            // tone near 11 kHz, ~48 dB down.
            Mode::Cw => 12_000.0_f64.max(bw * 4.0),
            _ => 48_000.0_f64.max(bw * 1.5),
        };
        let stages_d = decimation_stages((in_rate / min_if).floor() as usize);
        let mut rate = in_rate;
        let mut stages = Vec::new();
        for &d in &stages_d {
            // Pass up to 0.3 of the output rate, stop by 0.7: what folds back
            // lands outside the central band that later filters keep.
            stages.push(Fir::new(lowpass(0.5 / d as f32, 0.4 / d as f32, 255), d));
            rate /= d as f64;
        }
        let if_rate = rate;

        let (lo, hi) = p.mode.passband(p.bandwidth_hz);
        let half = (hi - lo) / 2.0;
        let chan = (p.mode != Mode::Wfm).then(|| {
            let tw = (half * 0.3).max(150.0);
            Fir::new(lowpass(half / if_rate as f32, tw / if_rate as f32, 401), 1)
        });
        let mix_bias = match p.mode {
            Mode::Usb | Mode::Lsb => ((lo + hi) / 2.0) as f64,
            _ => 0.0,
        };
        let post = match p.mode {
            Mode::Usb | Mode::Lsb => Some(Nco::new(mix_bias, if_rate)),
            Mode::Cw => Some(Nco::new(CW_PITCH as f64, if_rate)),
            _ => None,
        };
        let deviation = if p.mode == Mode::Wfm {
            75_000.0
        } else {
            5_000.0
        };

        // WFM: drop to ~48k with a 15 kHz audio filter. Others are already
        // near 48k and channel-filtered.
        let (audio_fir, audio_rate) = if p.mode == Mode::Wfm {
            let d = ((if_rate / AUDIO_RATE as f64).floor() as usize).max(1);
            let r = if_rate as f32;
            (
                Some(Fir::new(lowpass(15_000.0 / r, 4_000.0 / r, 401), d)),
                if_rate / d as f64,
            )
        } else {
            (None, if_rate)
        };

        Self {
            mode: p.mode,
            in_rate,
            if_rate,
            mix_bias,
            nco: Nco::new(-(p.offset_hz + mix_bias), in_rate),
            stages,
            chan,
            post,
            fm_scale: (if_rate as f32) / (2.0 * PI * deviation),
            last: Complex32::default(),
            deemph: (p.mode == Mode::Wfm)
                .then(|| (1.0 - (-1.0 / (75e-6 * if_rate as f32)).exp(), 0.0)),
            dc: (0.0, 0.0),
            agc: Agc::new(if_rate as f32),
            audio_fir,
            resamp: Resampler::new(audio_rate, AUDIO_RATE as f64),
            squelch_db: p.squelch_db,
            open: p.squelch_db.is_none(),
            a: Vec::new(),
            b: Vec::new(),
            audio: Vec::new(),
            audio2: Vec::new(),
            out: Vec::with_capacity(CHUNK * 2),
            level_acc: (0.0, 0),
            level_db: -120.0,
        }
    }

    /// Retune the mixer, keeping its phase so retunes don't click.
    pub fn set_offset(&mut self, offset_hz: f64) {
        let phase = self.nco.phase;
        self.nco = Nco::new(-(offset_hz + self.mix_bias), self.in_rate);
        self.nco.phase = phase;
    }

    pub fn set_squelch(&mut self, db: Option<f32>) {
        self.squelch_db = db;
        if db.is_none() {
            self.open = true;
        }
    }

    /// Sample rate of the channel I/Q (`channel()`).
    pub fn if_rate(&self) -> f64 {
        self.if_rate
    }

    /// Offset of the channel I/Q's 0 Hz from the VFO (the SSB passband
    /// middle; 0 for other modes).
    pub fn mix_bias(&self) -> f64 {
        self.mix_bias
    }

    /// Channel-filtered I/Q from the last `process` call.
    pub fn channel(&self) -> &[Complex32] {
        &self.a
    }

    /// Feed I/Q scaled to ±1. Calls `emit(samples, level_dbfs, squelch_open)`
    /// with ~21 ms chunks of 48 kHz audio in [-1, 1].
    pub fn process(&mut self, data: &[Complex32], emit: impl FnMut(&[f32], f32, bool)) {
        self.a.clear();
        for &x in data {
            let m = self.nco.next();
            self.a.push(x * m);
        }
        self.run(emit);
    }

    fn run(&mut self, mut emit: impl FnMut(&[f32], f32, bool)) {
        for st in &mut self.stages {
            self.b.clear();
            st.process(&self.a, &mut self.b);
            std::mem::swap(&mut self.a, &mut self.b);
        }
        if let Some(ch) = &mut self.chan {
            self.b.clear();
            ch.process(&self.a, &mut self.b);
            std::mem::swap(&mut self.a, &mut self.b);
        }

        // Channel power for the S-meter and squelch.
        for x in &self.a {
            self.level_acc.0 += x.norm_sqr() as f64;
        }
        self.level_acc.1 += self.a.len();
        if self.level_acc.1 >= (self.if_rate / 20.0) as usize {
            let p = self.level_acc.0 / self.level_acc.1 as f64;
            self.level_db = (10.0 * (p + 1e-20).log10()) as f32;
            self.level_acc = (0.0, 0);
            if let Some(sq) = self.squelch_db {
                // 2 dB hysteresis so it doesn't chatter at the threshold.
                self.open = if self.open {
                    self.level_db > sq - 2.0
                } else {
                    self.level_db > sq
                };
            }
        }

        self.audio.clear();
        match self.mode {
            Mode::Wfm | Mode::Nfm => {
                for &x in &self.a {
                    let d = x * self.last.conj();
                    self.last = x;
                    let mut y = d.im.atan2(d.re) * self.fm_scale;
                    if let Some((alpha, st)) = &mut self.deemph {
                        *st += *alpha * (y - *st);
                        y = *st;
                    }
                    self.audio.push(y);
                }
                if self.mode == Mode::Nfm {
                    dc_block(&mut self.dc, &mut self.audio);
                }
            }
            Mode::Am => {
                self.audio.extend(self.a.iter().map(|x| x.norm()));
                dc_block(&mut self.dc, &mut self.audio);
                for y in &mut self.audio {
                    *y = self.agc.process(*y);
                }
            }
            Mode::Usb | Mode::Lsb | Mode::Cw => {
                let post = self.post.as_mut().expect("post mixer for SSB/CW");
                for &x in &self.a {
                    let y = (x * post.next()).re;
                    self.audio.push(self.agc.process(y));
                }
            }
        }

        let src = if let Some(f) = &mut self.audio_fir {
            self.audio2.clear();
            f.process(&self.audio, &mut self.audio2);
            &self.audio2
        } else {
            &self.audio
        };
        self.resamp.process(src, &mut self.out);

        while self.out.len() >= CHUNK {
            if !self.open {
                self.out[..CHUNK].iter_mut().for_each(|v| *v = 0.0);
            }
            emit(&self.out[..CHUNK], self.level_db, self.open);
            self.out.drain(..CHUNK);
        }
    }
}

fn dc_block(state: &mut (f32, f32), buf: &mut [f32]) {
    let (mut xm1, mut ym1) = *state;
    for v in buf.iter_mut() {
        let y = *v - xm1 + 0.995 * ym1;
        xm1 = *v;
        ym1 = y;
        *v = y;
    }
    *state = (xm1, ym1);
}

#[cfg(test)]
mod tests {
    use super::*;

    const FS: u32 = 2_400_000;

    /// Power at `f` Hz relative to the total, via Goertzel. ~0 dB = pure tone.
    fn tone_share_db(x: &[f32], f: f32) -> f32 {
        let w = 2.0 * PI * f / AUDIO_RATE as f32;
        let c = 2.0 * w.cos();
        let (mut s1, mut s2) = (0f32, 0f32);
        for &v in x {
            let s = v + c * s1 - s2;
            s2 = s1;
            s1 = s;
        }
        let p = s1 * s1 + s2 * s2 - c * s1 * s2;
        let total: f32 = x.iter().map(|v| v * v).sum::<f32>() * x.len() as f32 / 2.0;
        10.0 * (p / total).log10()
    }

    fn run(mode: Mode, offset: f64, signal: impl Fn(f64) -> Complex32) -> (Vec<f32>, f32) {
        let mut d = Demod::new(&DemodParams {
            in_rate: FS,
            offset_hz: offset,
            mode,
            bandwidth_hz: mode.default_bandwidth(),
            squelch_db: None,
        });
        let input: Vec<Complex32> = (0..FS as usize / 2)
            .map(|n| signal(n as f64 / FS as f64))
            .collect();
        let mut audio = Vec::new();
        let mut level = 0.0;
        d.process(&input, |chunk, lvl, _| {
            audio.extend_from_slice(chunk);
            level = lvl;
        });
        // Skip filter/AGC settling.
        (audio.split_off(audio.len() / 2), level)
    }

    fn tone(f: f64, amp: f32) -> impl Fn(f64) -> Complex32 {
        move |t| Complex32::from_polar(amp, (2.0 * std::f64::consts::PI * f * t) as f32)
    }

    #[test]
    fn decimation_plans() {
        assert_eq!(decimation_stages(50), vec![10, 5]);
        assert_eq!(decimation_stages(42), vec![7, 6]);
        assert_eq!(decimation_stages(47), vec![9, 5]); // 45
        assert_eq!(decimation_stages(1), Vec::<usize>::new());
    }

    #[test]
    fn usb_carrier_above_vfo_is_audio_tone() {
        let offset = 300_000.0;
        let (audio, level) = run(Mode::Usb, offset, tone(offset + 1000.0, 0.5));
        assert!(
            tone_share_db(&audio, 1000.0) > -1.0,
            "share {}",
            tone_share_db(&audio, 1000.0)
        );
        assert!((-7.0..-5.0).contains(&level), "level {level}"); // 0.5 amplitude = -6 dBFS
    }

    #[test]
    fn usb_rejects_lower_sideband() {
        let offset = 300_000.0;
        let (_, level) = run(Mode::Usb, offset, tone(offset - 1000.0, 0.5));
        assert!(level < -50.0, "opposite sideband leaked: {level} dBFS");
    }

    #[test]
    fn lsb_carrier_below_vfo_is_audio_tone() {
        let offset = -200_000.0;
        let (audio, _) = run(Mode::Lsb, offset, tone(offset - 1500.0, 0.5));
        assert!(tone_share_db(&audio, 1500.0) > -1.0);
    }

    #[test]
    fn cw_carrier_on_vfo_gives_pitch() {
        let (audio, _) = run(Mode::Cw, 50_000.0, tone(50_000.0, 0.3));
        assert!(tone_share_db(&audio, CW_PITCH) > -1.0);
    }

    #[test]
    fn nfm_recovers_modulating_tone() {
        let offset = 400_000.0;
        // 1 kHz tone at 3 kHz deviation: phase = 2π·fc·t + (dev/fm)·sin(2π·fm·t)
        let sig = move |t: f64| {
            let ph = 2.0 * std::f64::consts::PI * offset * t
                + 3.0 * (2.0 * std::f64::consts::PI * 1000.0 * t).sin();
            Complex32::from_polar(0.5, ph as f32)
        };
        let (audio, _) = run(Mode::Nfm, offset, sig);
        assert!(tone_share_db(&audio, 1000.0) > -1.0);
        let rms = (audio.iter().map(|v| v * v).sum::<f32>() / audio.len() as f32).sqrt();
        assert!((0.3..0.6).contains(&rms), "rms {rms}"); // 3k/5k dev ≈ 0.6 peak
    }

    #[test]
    fn wfm_recovers_modulating_tone() {
        let offset = -500_000.0;
        let sig = move |t: f64| {
            let ph = 2.0 * std::f64::consts::PI * offset * t
                + 50.0 * (2.0 * std::f64::consts::PI * 1000.0 * t).sin(); // 50 kHz dev
            Complex32::from_polar(0.5, ph as f32)
        };
        let (audio, _) = run(Mode::Wfm, offset, sig);
        assert!(tone_share_db(&audio, 1000.0) > -1.0);
    }

    #[test]
    fn am_recovers_modulating_tone() {
        let offset = 100_000.0;
        let sig = move |t: f64| {
            let m = 1.0 + 0.5 * (2.0 * std::f64::consts::PI * 800.0 * t).cos();
            Complex32::from_polar(
                0.3 * m as f32,
                (2.0 * std::f64::consts::PI * offset * t) as f32,
            )
        };
        let (audio, _) = run(Mode::Am, offset, sig);
        assert!(tone_share_db(&audio, 800.0) > -1.0);
    }

    #[test]
    fn squelch_mutes_weak_signal() {
        let mut d = Demod::new(&DemodParams {
            in_rate: FS,
            offset_hz: 0.0,
            mode: Mode::Nfm,
            bandwidth_hz: 12_500,
            squelch_db: Some(-30.0),
        });
        let input: Vec<Complex32> = (0..FS as usize / 4)
            .map(|n| tone(1000.0, 0.001)(n as f64 / FS as f64))
            .collect();
        let mut opened = false;
        let mut energy = 0.0;
        d.process(&input, |c, _, open| {
            opened |= open;
            energy += c.iter().map(|v| v * v).sum::<f32>();
        });
        assert!(!opened && energy == 0.0);
    }

    /// Channel power of a carrier `off` Hz from the VFO in CW mode.
    fn cw_level(bw: u32, off: f64) -> f32 {
        let mut d = Demod::new(&DemodParams {
            in_rate: FS,
            offset_hz: 50_000.0,
            mode: Mode::Cw,
            bandwidth_hz: bw,
            squelch_db: None,
        });
        let input: Vec<Complex32> = (0..FS as usize / 2)
            .map(|n| tone(50_000.0 + off, 0.3)(n as f64 / FS as f64))
            .collect();
        let mut lvl = 0.0;
        d.process(&input, |_, l, _| lvl = l);
        lvl
    }

    /// Neighbours must be well down, and the 250 Hz filter must actually be
    /// narrower than the 500 Hz one (at a 48 kHz IF both were ~700 Hz wide).
    #[test]
    fn cw_filter_is_selective() {
        let on = cw_level(500, 0.0);
        for (bw, off, min_db) in [(500, 300.0, 20.0), (500, 400.0, 30.0), (250, 200.0, 30.0)] {
            let rej = on - cw_level(bw, off);
            assert!(
                rej > min_db,
                "{bw} Hz filter, {off} Hz off: only {rej:.1} dB down"
            );
        }
    }

    /// After a strong signal stops, the noise underneath must not jump to
    /// full volume straight away (the old 0.5 s release brought it up ~20 dB
    /// within 1.5 s), and a dead-quiet input isn't amplified past 60 dB.
    #[test]
    fn agc_holds_through_gaps_and_caps_gain() {
        let rate = 48_000.0;
        let mut agc = Agc::new(rate);
        let mut seed = 1u32;
        let mut noise = move || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 8) as f32 / (1 << 24) as f32 - 0.5
        };
        for n in 0..48_000 {
            agc.process(0.3 * (n as f32 * 0.1).sin()); // 1 s of strong signal
        }
        let mut peak = 0f32;
        for _ in 0..72_000 {
            peak = peak.max(agc.process(0.003 * noise()).abs()); // 1.5 s gap, noise 40 dB down
        }
        // old AGC (0.5 s release, no hang): ~0.05 by now
        assert!(peak < 0.015, "noise came up to {peak} within 1.5 s");
        let mut quiet = Agc::new(rate);
        let mut out = 0f32;
        for _ in 0..480_000 {
            out = out.max(quiet.process(1e-6 * noise()).abs());
        }
        assert!(out < 1e-3, "gain on silence {out}");
    }

    #[test]
    fn if_rate_targets() {
        let p = |mode| DemodParams {
            in_rate: FS,
            offset_hz: 0.0,
            mode,
            bandwidth_hz: Mode::default_bandwidth(mode),
            squelch_db: None,
        };
        assert_eq!(Demod::new(&p(Mode::Wfm)).if_rate(), 240_000.0);
        assert_eq!(Demod::new(&p(Mode::Usb)).if_rate(), 48_000.0);
        assert_eq!(Demod::new(&p(Mode::Cw)).if_rate(), 12_000.0);
    }
}
#[cfg(test)]
mod bench {
    use super::*;
    #[test]
    #[ignore]
    fn bench_chain() {
        let input: Vec<Complex32> = (0..240_000)
            .map(|n| Complex32::from_polar(0.3, n as f32 * 0.37))
            .collect();
        for mode in [Mode::Wfm, Mode::Nfm, Mode::Usb, Mode::Cw] {
            let mut d = Demod::new(&DemodParams {
                in_rate: 2_400_000,
                offset_hz: 300_000.0,
                mode,
                bandwidth_hz: mode.default_bandwidth(),
                squelch_db: None,
            });
            let t = std::time::Instant::now();
            for _ in 0..50 {
                d.process(&input, |_, _, _| {});
            }
            eprintln!(
                "{mode:?}: {:.1} ms per second of 2.4 MS/s",
                t.elapsed().as_secs_f64() * 1000.0 / 5.0
            );
        }
        let mut sp = crate::spectrum::Spectrum::new(2048, 2_400_000, 25);
        let t = std::time::Instant::now();
        for _ in 0..50 {
            sp.push(&input, |_| {});
        }
        eprintln!(
            "spectrum 2048: {:.1} ms per second",
            t.elapsed().as_secs_f64() * 1000.0 / 5.0
        );
    }
}
