//! Turns raw RTL-SDR bytes into averaged, FFT-shifted power spectra (dBFS)
//! and packs them into the binary waterfall frame sent to clients.

use std::sync::Arc;

use bytes::{BufMut, Bytes, BytesMut};
use num_complex::Complex32;
use rustfft::{Fft, FftPlanner};

/// Quantisation range of the u8 bins in a frame. 120 dB over 255 steps is
/// ~0.47 dB per step, finer than anything visible on a waterfall.
pub const DB_MIN: f32 = -120.0;
pub const DB_MAX: f32 = 0.0;

/// Frame layout (little endian), 32-byte header then `nbins` u8 values:
///   0  [u8; 4]  magic "SPEC"
///   4  u16      format version (1)
///   6  u16      nbins
///   8  f64      center frequency, Hz
///   16 f64      sample rate, Hz (= displayed span)
///   24 f32      dB value of bin byte 0
///   28 f32      dB value of bin byte 255
pub const FRAME_MAGIC: &[u8; 4] = b"SPEC";
pub const FRAME_VERSION: u16 = 1;

pub struct Spectrum {
    n: usize,
    fft: Arc<dyn Fft<f32>>,
    window: Vec<f32>,
    /// 1 / (sum of window)^2: scales |X|^2 so a full-scale tone reads 0 dBFS.
    norm: f32,
    buf: Vec<Complex32>,
    scratch: Vec<Complex32>,
    /// Last n raw samples (circular), so FFTs can overlap.
    hist: Vec<Complex32>,
    pos: usize,
    filled: usize,
    since_fft: usize,
    /// Samples between FFTs: n normally; less (overlap) when n is longer
    /// than a frame, so big FFTs on slow sources still give 25 lines/s.
    hop: usize,
    acc: Vec<f32>,
    acc_count: u32,
    samples_since_frame: usize,
    samples_per_frame: usize,
    out: Vec<f32>,
}

impl Spectrum {
    pub fn new(n: usize, sample_rate: u32, fps: u32) -> Self {
        let fft = FftPlanner::new().plan_fft_forward(n);
        let window: Vec<f32> = (0..n)
            .map(|i| {
                let x = std::f32::consts::PI * 2.0 * i as f32 / n as f32;
                0.5 - 0.5 * x.cos() // Hann
            })
            .collect();
        let wsum: f32 = window.iter().sum();
        let scratch = vec![Complex32::default(); fft.get_inplace_scratch_len()];
        let mut s = Self {
            n,
            fft,
            window,
            norm: 1.0 / (wsum * wsum),
            buf: vec![Complex32::default(); n],
            scratch,
            hist: vec![Complex32::default(); n],
            pos: 0,
            filled: 0,
            since_fft: 0,
            hop: n,
            acc: vec![0.0; n],
            acc_count: 0,
            samples_since_frame: 0,
            samples_per_frame: 0,
            out: vec![0.0; n],
        };
        s.set_rate(sample_rate, fps);
        s
    }

    pub fn set_rate(&mut self, sample_rate: u32, fps: u32) {
        self.samples_per_frame = (sample_rate / fps.max(1)) as usize;
        self.hop = self.samples_per_frame.clamp(1, self.n);
        self.reset();
    }

    /// Drop any partially accumulated data, e.g. after a retune.
    pub fn reset(&mut self) {
        self.filled = 0;
        self.since_fft = 0;
        self.acc.iter_mut().for_each(|v| *v = 0.0);
        self.acc_count = 0;
        self.samples_since_frame = 0;
    }

    /// Feed I/Q scaled to ±1. Calls `emit` with an FFT-shifted dBFS spectrum
    /// (lowest frequency first) each time a frame's worth of samples is in.
    pub fn push(&mut self, data: &[Complex32], mut emit: impl FnMut(&[f32])) {
        for &x in data {
            self.hist[self.pos] = x;
            self.pos += 1;
            if self.pos == self.n {
                self.pos = 0;
            }
            self.filled = (self.filled + 1).min(self.n);
            self.since_fft += 1;
            self.samples_since_frame += 1;

            if self.filled == self.n && self.since_fft >= self.hop {
                self.since_fft = 0;
                // Oldest sample first: hist[pos] is the oldest.
                let (newer, older) = self.hist.split_at(self.pos);
                for ((b, &h), &w) in self
                    .buf
                    .iter_mut()
                    .zip(older.iter().chain(newer))
                    .zip(&self.window)
                {
                    *b = h * w;
                }
                self.fft
                    .process_with_scratch(&mut self.buf, &mut self.scratch);
                for (a, x) in self.acc.iter_mut().zip(&self.buf) {
                    *a += x.norm_sqr();
                }
                self.acc_count += 1;

                if self.samples_since_frame >= self.samples_per_frame {
                    let half = self.n / 2;
                    let scale = self.norm / self.acc_count as f32;
                    for (j, o) in self.out.iter_mut().enumerate() {
                        let p = self.acc[(j + half) % self.n] * scale;
                        *o = 10.0 * (p + 1e-20).log10();
                    }
                    emit(&self.out);
                    self.acc.iter_mut().for_each(|v| *v = 0.0);
                    self.acc_count = 0;
                    self.samples_since_frame = 0;
                }
            }
        }
    }
}

pub fn encode_frame(db: &[f32], center_hz: f64, sample_rate: f64) -> Bytes {
    let mut b = BytesMut::with_capacity(32 + db.len());
    b.put_slice(FRAME_MAGIC);
    b.put_u16_le(FRAME_VERSION);
    b.put_u16_le(db.len() as u16);
    b.put_f64_le(center_hz);
    b.put_f64_le(sample_rate);
    b.put_f32_le(DB_MIN);
    b.put_f32_le(DB_MAX);
    let k = 255.0 / (DB_MAX - DB_MIN);
    for &v in db {
        b.put_u8(((v - DB_MIN) * k).clamp(0.0, 255.0) as u8);
    }
    b.freeze()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A full-scale complex tone at +fs/4 should land at 0 dBFS, 3/4 of the
    /// way across the shifted spectrum.
    #[test]
    fn tone_lands_in_right_bin_at_0dbfs() {
        let n = 1024;
        let mut s = Spectrum::new(n, 1024 * 4, 1);
        let data: Vec<Complex32> = (0..n * 4)
            .map(|i| Complex32::from_polar(1.0, std::f32::consts::PI * 0.5 * i as f32))
            .collect();
        let mut got = None;
        s.push(&data, |db| got = Some(db.to_vec()));
        let db = got.expect("one frame");
        let (peak, val) = db
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .unwrap();
        assert_eq!(peak, n / 2 + n / 4);
        assert!((-0.5..0.5).contains(val), "peak {val} dBFS");
    }

    /// A big FFT on a slow source overlaps so it still makes ~fps frames.
    #[test]
    fn overlap_keeps_frame_rate() {
        let mut s = Spectrum::new(8192, 48_000, 25);
        let data = vec![Complex32::new(0.1, 0.0); 48_000];
        let mut frames = 0;
        s.push(&data, |_| frames += 1);
        assert!((20..=25).contains(&frames), "{frames} frames/s");
    }

    #[test]
    fn frame_header_round_trips() {
        let f = encode_frame(&[DB_MIN, DB_MAX, -60.0], 100e6, 2.4e6);
        assert_eq!(&f[0..4], FRAME_MAGIC);
        assert_eq!(u16::from_le_bytes([f[6], f[7]]), 3);
        assert_eq!(f64::from_le_bytes(f[8..16].try_into().unwrap()), 100e6);
        assert_eq!(&f[32..], &[0, 255, 127]);
    }
}
