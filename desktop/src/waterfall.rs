//! Spectrum trace + scrolling waterfall. The waterfall is a ring texture:
//! each new line is uploaded with `set_partial` into one row, and drawing
//! splits the texture at the ring head so the newest line is on top.

use egui::{Color32, ColorImage, Painter, Pos2, Rect, TextureHandle, TextureOptions, pos2};

use crate::proto::Spec;

/// Waterfall history, lines.
pub const HEIGHT: usize = 512;
/// Texture width cap; wider spectra are max-pooled down to it.
const MAX_WIDTH: usize = 4096;

/// Turbo colour map (polynomial approximation, as in the web UI).
fn turbo(t: f32) -> Color32 {
    let r = 0.135_721_38
        + t * (4.615_392_6
            + t * (-42.660_323 + t * (132.131_08 + t * (-152.942_4 + t * 59.286_38))));
    let g = 0.091_402_61
        + t * (2.194_188_4
            + t * (4.842_966_6 + t * (-14.185_033 + t * (4.277_298_6 + t * 2.829_566))));
    let b = 0.106_673_3
        + t * (12.641_946
            + t * (-60.582_047 + t * (110.362_77 + t * (-89.903_11 + t * 27.348_25))));
    let c = |v: f32| (v.clamp(0.0, 1.0) * 255.0) as u8;
    Color32::from_rgb(c(r), c(g), c(b))
}

pub struct Waterfall {
    lut: [Color32; 256],
    tex: Option<TextureHandle>,
    width: usize,
    /// Row holding the newest line.
    head: usize,
    filled: usize,
    /// Geometry of the lines in the texture; a change clears it.
    pub center_hz: f64,
    pub rate: f64,
    nbins: usize,
    /// Smoothed spectrum (dB per bin) for the trace.
    pub smooth: Vec<f32>,
    /// Lines painted since the last fps sample.
    pub lines: u32,
}

impl Waterfall {
    pub fn new() -> Self {
        Self {
            lut: std::array::from_fn(|i| turbo(i as f32 / 255.0)),
            tex: None,
            width: 0,
            head: 0,
            filled: 0,
            center_hz: 0.0,
            rate: 0.0,
            nbins: 0,
            smooth: Vec::new(),
            lines: 0,
        }
    }

    pub fn has_data(&self) -> bool {
        self.rate > 0.0 && !self.smooth.is_empty()
    }

    /// Add one line, coloured with the current dB range.
    /// With `paint` false only the trace updates.
    pub fn push(&mut self, ctx: &egui::Context, spec: &Spec, db_lo: f32, db_hi: f32, paint: bool) {
        let n = spec.db.len();
        if n == 0 {
            return;
        }
        let geometry =
            spec.center_hz != self.center_hz || spec.rate != self.rate || n != self.nbins;
        if geometry {
            self.center_hz = spec.center_hz;
            self.rate = spec.rate;
            self.nbins = n;
            self.smooth = spec.db.clone();
            self.width = n.min(MAX_WIDTH);
            self.head = 0;
            self.filled = 0;
            let blank = ColorImage::new(
                [self.width, HEIGHT],
                vec![Color32::BLACK; self.width * HEIGHT],
            );
            match &mut self.tex {
                Some(t) if t.size() == [self.width, HEIGHT] => t.set(blank, TextureOptions::LINEAR),
                _ => self.tex = Some(ctx.load_texture("waterfall", blank, TextureOptions::LINEAR)),
            }
        } else {
            for (s, &d) in self.smooth.iter_mut().zip(&spec.db) {
                *s += 0.35 * (d - *s);
            }
        }

        if !paint {
            return;
        }
        let scale = 255.0 / (db_hi - db_lo).max(1.0);
        let w = self.width;
        let row: Vec<Color32> = (0..w)
            .map(|x| {
                // Max of the bins under this pixel so narrow carriers survive.
                let a = x * n / w;
                let b = ((x + 1) * n / w).max(a + 1);
                let v = spec.db[a..b]
                    .iter()
                    .copied()
                    .fold(f32::NEG_INFINITY, f32::max);
                self.lut[((v - db_lo) * scale).clamp(0.0, 255.0) as usize]
            })
            .collect();
        self.head = (self.head + HEIGHT - 1) % HEIGHT;
        self.filled = (self.filled + 1).min(HEIGHT);
        if let Some(t) = &mut self.tex {
            t.set_partial(
                [0, self.head],
                ColorImage::new([w, 1], row),
                TextureOptions::LINEAR,
            );
        }
        self.lines += 1;
    }

    /// Draw the waterfall into `rect`, newest line at the top, one texture
    /// row per screen pixel row at most (older lines fall off the bottom).
    pub fn draw(&self, painter: &Painter, rect: Rect) {
        let Some(tex) = &self.tex else { return };
        let rows = (rect.height().round() as usize).min(HEIGHT);
        let h = HEIGHT as f32;
        let px = rect.height() / rows.max(1) as f32;
        // Part 1: texture rows head..min(head+rows, HEIGHT); part 2 wraps to 0.
        let first = rows.min(HEIGHT - self.head);
        let mut y = rect.top();
        for (start, count) in [(self.head, first), (0, rows - first)] {
            if count == 0 {
                continue;
            }
            let r = Rect::from_min_max(
                pos2(rect.left(), y),
                pos2(rect.right(), y + count as f32 * px),
            );
            let uv = Rect::from_min_max(
                pos2(0.0, start as f32 / h),
                pos2(1.0, (start + count) as f32 / h),
            );
            painter.image(tex.id(), r, uv, Color32::WHITE);
            y = r.bottom();
        }
    }

    /// Trace of the smoothed spectrum, max-pooled per pixel column.
    pub fn draw_trace(
        &self,
        painter: &Painter,
        rect: Rect,
        db_lo: f32,
        db_hi: f32,
        color: Color32,
    ) {
        let n = self.smooth.len();
        if n == 0 {
            return;
        }
        let w = rect.width().max(1.0) as usize;
        let (lo, hi) = (db_lo - 10.0, db_hi + 10.0);
        let pts: Vec<Pos2> = (0..w)
            .map(|x| {
                let a = x * n / w;
                let b = ((x + 1) * n / w).max(a + 1).min(n);
                let v = self.smooth[a.min(n - 1)..b]
                    .iter()
                    .copied()
                    .fold(f32::NEG_INFINITY, f32::max);
                let t = ((v - lo) / (hi - lo)).clamp(0.0, 1.0);
                pos2(
                    rect.left() + x as f32 + 0.5,
                    rect.bottom() - t * rect.height(),
                )
            })
            .collect();
        painter.add(egui::Shape::line(pts, egui::Stroke::new(1.0, color)));
    }

    /// A dB range that fits the current spectrum: noise floor to a bit over the peaks.
    pub fn auto_range(&self) -> Option<(f32, f32)> {
        if self.smooth.is_empty() {
            return None;
        }
        let mut v = self.smooth.clone();
        v.sort_by(f32::total_cmp);
        let floor = v[v.len() / 5];
        let peak = v[v.len() - 1 - v.len() / 200];
        let lo = (floor - 5.0).floor();
        Some((lo, (peak + 5.0).max(lo + 20.0).ceil()))
    }

    /// Frequency at screen x within `rect`.
    pub fn hz_at(&self, rect: Rect, x: f32) -> f64 {
        self.center_hz + ((x - rect.left()) / rect.width() - 0.5) as f64 * self.rate
    }

    /// Screen x of `hz` within `rect`.
    pub fn x_of(&self, rect: Rect, hz: f64) -> f32 {
        rect.left() + (((hz - self.center_hz) / self.rate) as f32 + 0.5) * rect.width()
    }

    /// dB of the smoothed bin under screen x.
    pub fn db_at(&self, rect: Rect, x: f32) -> Option<f32> {
        let n = self.smooth.len();
        let i = (((x - rect.left()) / rect.width()) * n as f32).floor();
        (i >= 0.0 && (i as usize) < n).then(|| self.smooth[i as usize])
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn turbo_ends() {
        let lo = super::turbo(0.0);
        let hi = super::turbo(1.0);
        assert!(
            (lo.r() as u32 + lo.g() as u32 + lo.b() as u32) < 120,
            "low end should be dark: {lo:?}"
        );
        let mid = super::turbo(0.35);
        assert!(
            mid.b() > mid.r(),
            "lower-middle should be blue/cyan: {mid:?}"
        );
        assert!(hi.r() > hi.b(), "high end should be red-ish: {hi:?}");
    }
}
