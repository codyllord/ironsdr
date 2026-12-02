//! Audio out: a jitter buffer fed from the network thread, drained by the
//! sound card's callback with linear resampling to whatever rate the card
//! runs at. Same policy as the web UI: start ~150 ms behind, and if the
//! queue grows past 600 ms (the radio's clock runs a hair fast, or we
//! stalled) drop the oldest audio back to 150 ms.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SizedSample};

const START_SECS: f32 = 0.15;
const MAX_SECS: f32 = 0.6;

struct Buf {
    q: VecDeque<f32>,
    rate_in: u32,
    /// Fraction of the way from q[0] to q[1].
    frac: f64,
    /// False until START_SECS has queued (again after an underrun).
    primed: bool,
    underruns: u64,
}

impl Buf {
    fn target(&self) -> usize {
        (self.rate_in as f32 * START_SECS) as usize
    }
}

/// The network side's handle: push PCM in, clear on reconnect.
#[derive(Clone)]
pub struct AudioSink {
    buf: Arc<Mutex<Buf>>,
}

impl AudioSink {
    fn new() -> Self {
        Self {
            buf: Arc::new(Mutex::new(Buf {
                q: VecDeque::new(),
                rate_in: 48_000,
                frac: 0.0,
                primed: false,
                underruns: 0,
            })),
        }
    }

    pub fn push(&self, pcm: &[i16], rate: u32) {
        let mut b = self.buf.lock().unwrap();
        if rate != b.rate_in && rate > 0 {
            b.q.clear();
            b.rate_in = rate;
            b.primed = false;
        }
        b.q.extend(pcm.iter().map(|&s| s as f32 / 32768.0));
        if b.q.len() > (b.rate_in as f32 * MAX_SECS) as usize {
            let excess = b.q.len() - b.target();
            b.q.drain(..excess);
        }
    }

    pub fn clear(&self) {
        let mut b = self.buf.lock().unwrap();
        b.q.clear();
        b.primed = false;
    }

    /// Queued audio, seconds (a latency readout).
    pub fn queued_secs(&self) -> f32 {
        let b = self.buf.lock().unwrap();
        b.q.len() as f32 / b.rate_in.max(1) as f32
    }

    pub fn underruns(&self) -> u64 {
        self.buf.lock().unwrap().underruns
    }

    /// Fill `out` (one mono sample per output frame) at `rate_out`.
    fn pull(&self, out: &mut [f32], rate_out: u32, gain: f32) {
        let mut b = self.buf.lock().unwrap();
        let step = b.rate_in as f64 / rate_out as f64;
        if !b.primed && b.q.len() >= b.target() {
            b.primed = true;
        }
        for o in out.iter_mut() {
            if !b.primed || b.q.len() < 2 {
                if b.primed {
                    b.primed = false;
                    b.underruns += 1;
                }
                *o = 0.0;
                continue;
            }
            let f = b.frac as f32;
            *o = (b.q[0] * (1.0 - f) + b.q[1] * f) * gain;
            b.frac += step;
            while b.frac >= 1.0 {
                b.q.pop_front();
                b.frac -= 1.0;
            }
        }
    }
}

/// Owns the output stream (which isn't Send on every platform, so it lives
/// with the UI). Dropping it stops the sound.
pub struct Player {
    pub sink: AudioSink,
    volume: Arc<AtomicU32>,
    _stream: Option<cpal::Stream>,
    /// What we're playing on, or why there's no sound.
    pub device: Result<String, String>,
}

impl Player {
    pub fn new(volume: f32) -> Self {
        let sink = AudioSink::new();
        let vol = Arc::new(AtomicU32::new(volume.to_bits()));
        match open(sink.clone(), vol.clone()) {
            Ok((stream, name)) => Self {
                sink,
                volume: vol,
                _stream: Some(stream),
                device: Ok(name),
            },
            Err(e) => Self {
                sink,
                volume: vol,
                _stream: None,
                device: Err(format!("{e:#}")),
            },
        }
    }

    pub fn set_volume(&self, v: f32) {
        self.volume.store(v.to_bits(), Ordering::Relaxed);
    }
}

fn open(sink: AudioSink, vol: Arc<AtomicU32>) -> anyhow::Result<(cpal::Stream, String)> {
    let host = cpal::default_host();
    let dev = host
        .default_output_device()
        .ok_or_else(|| anyhow::anyhow!("no audio output device"))?;
    let name = dev
        .description()
        .map(|d| d.to_string())
        .unwrap_or_else(|_| "default output".into());
    let sup = dev.default_output_config()?;
    let fmt = sup.sample_format();
    let cfg: cpal::StreamConfig = sup.into();
    let stream = match fmt {
        cpal::SampleFormat::F32 => build::<f32>(&dev, cfg, sink, vol)?,
        cpal::SampleFormat::I16 => build::<i16>(&dev, cfg, sink, vol)?,
        cpal::SampleFormat::I32 => build::<i32>(&dev, cfg, sink, vol)?,
        cpal::SampleFormat::U16 => build::<u16>(&dev, cfg, sink, vol)?,
        f => anyhow::bail!("unsupported output sample format {f}"),
    };
    stream.play()?;
    Ok((stream, name))
}

fn build<T>(
    dev: &cpal::Device,
    cfg: cpal::StreamConfig,
    sink: AudioSink,
    vol: Arc<AtomicU32>,
) -> anyhow::Result<cpal::Stream>
where
    T: SizedSample + FromSample<f32>,
{
    let ch = cfg.channels as usize;
    let rate = cfg.sample_rate;
    let mut mono: Vec<f32> = Vec::new();
    let stream = dev.build_output_stream(
        cfg,
        move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
            let frames = data.len() / ch;
            mono.resize(frames, 0.0);
            sink.pull(&mut mono, rate, f32::from_bits(vol.load(Ordering::Relaxed)));
            for (frame, &s) in data.chunks_mut(ch).zip(&mono) {
                frame.fill(T::from_sample(s));
            }
        },
        |e| eprintln!("audio stream error: {e}"),
        None,
    )?;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primes_then_plays_then_underruns() {
        let s = AudioSink::new();
        let mut out = vec![1.0; 100];
        s.push(&[16384; 1000], 48_000); // < 150 ms
        s.pull(&mut out, 48_000, 1.0);
        assert!(out.iter().all(|&v| v == 0.0), "plays before primed");
        s.push(&[16384; 7000], 48_000);
        s.pull(&mut out, 48_000, 1.0);
        assert!(out.iter().all(|&v| (v - 0.5).abs() < 1e-6));
        let mut big = vec![0.0; 10_000];
        s.pull(&mut big, 48_000, 1.0);
        assert_eq!(s.underruns(), 1);
    }

    #[test]
    fn drops_backlog_and_resamples() {
        let s = AudioSink::new();
        s.push(&vec![0; 48_000], 48_000); // 1 s queued
        assert!((s.queued_secs() - START_SECS).abs() < 0.01);
        // 48 kHz into a 96 kHz card: two output samples per input sample.
        s.clear();
        s.push(&vec![1000; 8000], 48_000);
        let before = s.queued_secs();
        let mut out = vec![0.0; 960];
        s.pull(&mut out, 96_000, 1.0);
        let used = (before - s.queued_secs()) * 48_000.0;
        assert!((used - 480.0).abs() <= 1.0, "consumed {used}");
    }
}
