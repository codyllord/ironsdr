//! ironsdr-desktop: native client for an IronSDR server. Talks the same v1 API
//! as the web page (one WebSocket for state, waterfall and audio), so it
//! controls the same shared receiver.

mod audio;
mod net;
mod proto;
mod waterfall;

use std::time::{Duration, Instant};

use eframe::egui;
use egui::{
    Align, Color32, Event, FontId, Key, Layout, MouseWheelUnit, RichText, Sense, Stroke, pos2, vec2,
};

use net::{Conn, Status};
use proto::{Cmd, MODES, State, fmt_hz, mode_info, parse_freq};
use waterfall::Waterfall;

const STORAGE_KEY: &str = "ironsdr-desktop";

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Settings {
    /// host:port of the IronSDR server.
    server: String,
    /// Optional; sent as `Authorization: Bearer` (stored in the app's
    /// settings file in plain text, like a browser's saved password).
    password: String,
    audio_on: bool,
    volume: f32,
    db_lo: f32,
    db_hi: f32,
    raw_rec: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            server: "localhost:8073".into(),
            password: String::new(),
            audio_on: true,
            volume: 0.8,
            db_lo: -110.0,
            db_hi: -40.0,
            raw_rec: false,
        }
    }
}

struct App {
    s: Settings,
    /// Edit buffers for the connection fields (applied on Connect).
    server_edit: String,
    password_edit: String,
    conn: Option<Conn>,
    player: audio::Player,
    wf: Waterfall,
    state: Option<State>,
    level: Option<(f32, bool)>,
    status: Status,
    /// Frequency entry: Some while the user is typing.
    freq_edit: Option<String>,
    freq_edit_focused: bool,
    wheel_acc: f32,
    /// Fit the dB range once the first lines arrive after (re)connecting.
    auto_fit_in: u32,
    // Rate readouts, sampled once a second.
    meter_at: Instant,
    rx_bytes_last: u64,
    fps: f32,
    kbps: f32,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let mut s: Settings = cc
            .storage
            .and_then(|st| eframe::get_value(st, STORAGE_KEY))
            .unwrap_or_default();
        // `ironsdr-desktop host:port` overrides (and replaces) the saved server.
        if let Some(server) = std::env::args().nth(1) {
            s.server = server;
        }
        let player = audio::Player::new(s.volume);
        let mut app = Self {
            server_edit: s.server.clone(),
            password_edit: s.password.clone(),
            s,
            conn: None,
            player,
            wf: Waterfall::new(),
            state: None,
            level: None,
            status: Status::Down("not connected".into()),
            freq_edit: None,
            freq_edit_focused: false,
            wheel_acc: 0.0,
            auto_fit_in: 0,
            meter_at: Instant::now(),
            rx_bytes_last: 0,
            fps: 0.0,
            kbps: 0.0,
        };
        app.connect(&cc.egui_ctx);
        app
    }

    fn connect(&mut self, ctx: &egui::Context) {
        self.s.server = self.server_edit.trim().to_string();
        self.s.password = self.password_edit.clone();
        self.conn = None; // drops the old thread's channel; it exits
        self.state = None;
        self.wf = Waterfall::new();
        self.player.sink.clear();
        self.rx_bytes_last = 0;
        self.auto_fit_in = 10;
        self.conn = Some(Conn::start(
            &self.s.server,
            &self.s.password,
            self.s.audio_on,
            self.player.sink.clone(),
            ctx.clone(),
        ));
    }

    fn send(&self, cmd: Cmd) {
        if let Some(c) = &self.conn {
            c.send(cmd);
        }
    }

    fn set_vfo(&self, hz: f64) {
        if hz > 0.0 {
            self.send(Cmd::Vfo {
                hz: hz.round() as u32,
            });
        }
    }

    /// Move the VFO by whole tuning steps, snapping to the step grid first.
    fn step_vfo(&self, steps: i32, fine: bool) {
        let Some(st) = &self.state else { return };
        let step = mode_info(&st.mode).step as f64 / if fine { 10.0 } else { 1.0 };
        let base = (st.vfo_hz as f64 / step).round() * step;
        self.set_vfo(base + steps as f64 * step);
    }

    /// Pull everything the net thread collected since the last frame.
    fn drain(&mut self, ctx: &egui::Context) {
        let Some(conn) = &self.conn else { return };
        let (rows, rx_bytes) = {
            let mut sh = conn.shared.lock().unwrap();
            if let Some(st) = sh.state.take() {
                self.state = Some(st);
            }
            self.level = sh.level;
            self.status = sh.status.clone();
            (std::mem::take(&mut sh.rows), sh.rx_bytes)
        };
        // Hold off painting until the first auto-fit so the opening lines
        // aren't coloured with a stale range.
        let paint = self.auto_fit_in == 0;
        for r in &rows {
            self.wf.push(ctx, r, self.s.db_lo, self.s.db_hi, paint);
        }
        if self.auto_fit_in > 0 && !rows.is_empty() {
            self.auto_fit_in = self.auto_fit_in.saturating_sub(rows.len() as u32);
            if self.auto_fit_in == 0 {
                self.auto_fit();
            }
        }
        let dt = self.meter_at.elapsed();
        if dt >= Duration::from_secs(1) {
            let secs = dt.as_secs_f32();
            self.fps = self.wf.lines as f32 / secs;
            self.kbps = (rx_bytes.saturating_sub(self.rx_bytes_last)) as f32 * 8.0 / 1000.0 / secs;
            self.rx_bytes_last = rx_bytes;
            self.wf.lines = 0;
            self.meter_at = Instant::now();
        }
    }

    fn auto_fit(&mut self) {
        if let Some((lo, hi)) = self.wf.auto_range() {
            self.s.db_lo = lo;
            self.s.db_hi = hi;
        }
    }

    // ---------------------------------------------------------------- UI

    fn connection_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("Server");
            let r1 = ui.add(egui::TextEdit::singleline(&mut self.server_edit).desired_width(180.0));
            ui.label("Password");
            let r2 = ui.add(
                egui::TextEdit::singleline(&mut self.password_edit)
                    .password(true)
                    .desired_width(110.0),
            );
            let enter =
                (r1.lost_focus() || r2.lost_focus()) && ui.input(|i| i.key_pressed(Key::Enter));
            if ui.button("Connect").clicked() || enter {
                self.connect(ui.ctx());
            }
            let (dot, text) = match &self.status {
                Status::Connected => (Color32::from_rgb(80, 200, 120), "connected".to_string()),
                Status::Connecting => (Color32::from_rgb(230, 180, 60), "connecting…".to_string()),
                Status::Down(why) => (Color32::from_rgb(220, 80, 80), why.clone()),
            };
            let (r, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
            ui.painter().circle_filled(r.center(), 4.5, dot);
            ui.label(text);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if self.status == Status::Connected {
                    ui.label(
                        RichText::new(format!("{:.0} lines/s  {:.0} kb/s", self.fps, self.kbps))
                            .monospace()
                            .weak(),
                    );
                }
            });
        });
    }

    fn controls(&mut self, ui: &mut egui::Ui) {
        let Some(st) = self.state.clone() else {
            ui.label("Waiting for the server…");
            return;
        };
        ui.horizontal_wrapped(|ui| {
            // Device
            let cur = st
                .devices
                .iter()
                .find(|d| d.serial == st.device)
                .map(|d| d.label.clone())
                .unwrap_or_else(|| st.device.clone());
            egui::ComboBox::from_id_salt("device")
                .selected_text(cur)
                .show_ui(ui, |ui| {
                    for d in &st.devices {
                        let label = if d.present {
                            d.label.clone()
                        } else {
                            format!("{} (absent)", d.label)
                        };
                        if ui.selectable_label(d.serial == st.device, label).clicked()
                            && d.serial != st.device
                        {
                            self.send(Cmd::Device {
                                serial: d.serial.clone(),
                            });
                        }
                    }
                });

            ui.separator();
            self.freq_display(ui, &st);
            ui.separator();

            // Mode
            for m in MODES {
                if ui
                    .selectable_label(st.mode == *m, m.to_uppercase())
                    .clicked()
                    && st.mode != *m
                {
                    self.send(Cmd::Mode {
                        mode: m.to_string(),
                    });
                }
            }

            // Bandwidth
            let mut bws: Vec<u32> = mode_info(&st.mode).bws.to_vec();
            if !bws.contains(&st.bandwidth_hz) {
                bws.push(st.bandwidth_hz);
                bws.sort();
            }
            egui::ComboBox::from_id_salt("bw")
                .selected_text(fmt_bw(st.bandwidth_hz))
                .width(80.0)
                .show_ui(ui, |ui| {
                    for bw in bws {
                        if ui
                            .selectable_label(bw == st.bandwidth_hz, fmt_bw(bw))
                            .clicked()
                        {
                            self.send(Cmd::Bandwidth { hz: bw });
                        }
                    }
                });
        });

        ui.horizontal_wrapped(|ui| {
            // Gain
            if !st.gains_db.is_empty() {
                ui.label("Gain");
                let txt = st
                    .gain_db
                    .map_or("Auto".to_string(), |g| format!("{g:.1} dB"));
                egui::ComboBox::from_id_salt("gain")
                    .selected_text(txt)
                    .width(80.0)
                    .show_ui(ui, |ui| {
                        if ui.selectable_label(st.gain_db.is_none(), "Auto").clicked() {
                            self.send(Cmd::Gain { db: None });
                        }
                        for &g in &st.gains_db {
                            if ui
                                .selectable_label(st.gain_db == Some(g), format!("{g:.1} dB"))
                                .clicked()
                            {
                                self.send(Cmd::Gain { db: Some(g) });
                            }
                        }
                    });
            }
            // Sample rate
            if st.sample_rates.len() > 1 {
                egui::ComboBox::from_id_salt("rate")
                    .selected_text(fmt_rate(st.sample_rate))
                    .width(90.0)
                    .show_ui(ui, |ui| {
                        for &r in &st.sample_rates {
                            if ui
                                .selectable_label(r == st.sample_rate, fmt_rate(r))
                                .clicked()
                            {
                                self.send(Cmd::SampleRate { hz: r });
                            }
                        }
                    });
            }
            if st.kind == "rtl" {
                ui.menu_button("RTL…", |ui| {
                    ui.label("Direct sampling");
                    for m in ["off", "i", "q"] {
                        if ui
                            .selectable_label(st.direct_sampling == m, m.to_uppercase())
                            .clicked()
                        {
                            self.send(Cmd::DirectSampling {
                                mode: m.to_string(),
                            });
                        }
                    }
                    let mut bt = st.bias_tee;
                    if ui.checkbox(&mut bt, "Bias-T").changed() {
                        self.send(Cmd::BiasTee { on: bt });
                    }
                });
            }

            ui.separator();
            // Squelch
            let mut sq_on = st.squelch_db.is_some();
            if ui.checkbox(&mut sq_on, "Squelch").changed() {
                let db = self.level.map_or(-60.0, |(l, _)| (l + 6.0).round());
                self.send(Cmd::Squelch {
                    db: sq_on.then_some(db),
                });
            }
            if let Some(mut db) = st.squelch_db
                && ui
                    .add(
                        egui::Slider::new(&mut db, -120.0..=0.0)
                            .suffix(" dB")
                            .step_by(1.0),
                    )
                    .changed()
            {
                self.send(Cmd::Squelch { db: Some(db) });
            }

            ui.separator();
            self.s_meter(ui);

            ui.separator();
            // Audio
            let mut on = self.s.audio_on;
            if ui.toggle_value(&mut on, "Audio").changed() {
                self.s.audio_on = on;
                if let Some(c) = &self.conn {
                    c.set_audio(on);
                }
                if !on {
                    self.player.sink.clear();
                }
            }
            if ui
                .add(egui::Slider::new(&mut self.s.volume, 0.0..=1.5).show_value(false))
                .changed()
            {
                self.player.set_volume(self.s.volume);
            }

            ui.separator();
            // Recording
            let rec = st.recording.as_ref();
            let rec_txt = match rec {
                Some(r) => RichText::new(format!("Stop rec {:.0}s", r.secs))
                    .color(Color32::from_rgb(230, 80, 80)),
                None => RichText::new("Rec"),
            };
            if ui.button(rec_txt).clicked() {
                self.send(match rec {
                    Some(_) => Cmd::RecordStop,
                    None => Cmd::RecordStart {
                        raw: self.s.raw_rec,
                    },
                });
            }
            if ui
                .button(format!("Save last {} s", st.preroll_secs))
                .on_hover_text("Save the pre-roll buffer now")
                .clicked()
            {
                self.send(Cmd::Clip {
                    raw: self.s.raw_rec,
                });
            }
            if st.raw_available {
                ui.checkbox(&mut self.s.raw_rec, "raw I/Q");
            }
        });
    }

    fn freq_display(&mut self, ui: &mut egui::Ui, st: &State) {
        let font = FontId::monospace(22.0);
        match &mut self.freq_edit {
            Some(text) => {
                let r = ui.add(
                    egui::TextEdit::singleline(text)
                        .font(font)
                        .desired_width(170.0)
                        .hint_text("7.074 / 146.52 / 14074k"),
                );
                // Focus once when the editor opens; after that, Enter
                // commits, Escape or clicking away cancels.
                if !self.freq_edit_focused {
                    r.request_focus();
                    self.freq_edit_focused = true;
                }
                let (enter, esc) =
                    ui.input(|i| (i.key_pressed(Key::Enter), i.key_pressed(Key::Escape)));
                if enter {
                    if let Some(hz) = parse_freq(text) {
                        self.send(Cmd::Vfo { hz });
                    }
                    self.freq_edit = None;
                } else if esc || r.lost_focus() {
                    self.freq_edit = None;
                }
            }
            None => {
                let r = ui
                    .add(
                        egui::Label::new(RichText::new(fmt_hz(st.vfo_hz)).font(font).strong())
                            .sense(Sense::click()),
                    )
                    .on_hover_text("Click to type a frequency");
                if r.clicked() {
                    self.freq_edit = Some(String::new());
                    self.freq_edit_focused = false;
                }
            }
        }
        if let Some(d) = st.dial_hz {
            ui.label(RichText::new(format!("dial {}", fmt_hz(d))).weak());
        }
    }

    fn s_meter(&self, ui: &mut egui::Ui) {
        let (db, open) = self.level.unwrap_or((-120.0, false));
        // -110..-10 dBFS across the bar, like the web UI.
        let t = ((db + 110.0) / 100.0).clamp(0.0, 1.0);
        let (rect, _) = ui.allocate_exact_size(vec2(120.0, 14.0), Sense::hover());
        let p = ui.painter();
        p.rect_filled(rect, 3.0, ui.visuals().extreme_bg_color);
        let mut fill = rect;
        fill.set_width(rect.width() * t);
        let c = if open {
            Color32::from_rgb(80, 200, 120)
        } else {
            Color32::from_gray(110)
        };
        p.rect_filled(fill, 3.0, c);
        let txt = if self.level.is_some() {
            format!("{db:.0} dBFS")
        } else {
            "— dBFS".into()
        };
        ui.label(RichText::new(txt).monospace());
    }

    fn bottom_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("dB");
            let lo = ui.add(
                egui::DragValue::new(&mut self.s.db_lo)
                    .range(-160.0..=0.0)
                    .speed(0.5),
            );
            let hi = ui.add(
                egui::DragValue::new(&mut self.s.db_hi)
                    .range(-150.0..=20.0)
                    .speed(0.5),
            );
            if lo.changed() || hi.changed() {
                self.s.db_hi = self.s.db_hi.max(self.s.db_lo + 1.0);
            }
            if ui.button("Auto").clicked() {
                self.auto_fit();
            }
            ui.separator();
            let mut notes: Vec<(String, Color32)> = Vec::new();
            let warn = Color32::from_rgb(230, 160, 60);
            if let Some(st) = &self.state {
                for e in [&st.error, &st.cmd_error, &st.rec_error]
                    .into_iter()
                    .flatten()
                {
                    notes.push((e.clone(), Color32::from_rgb(230, 90, 90)));
                }
                if let Some(svc) = &st.paused_service {
                    notes.push((format!("{svc} paused while this device is in use"), warn));
                }
                if !st.streaming && st.error.is_none() {
                    notes.push(("device not streaming".into(), warn));
                }
            }
            if let Err(e) = &self.player.device {
                notes.push((format!("no audio: {e}"), warn));
            }
            for (n, c) in notes {
                ui.label(RichText::new(n).color(c));
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    RichText::new(format!(
                        "audio buf {:.0} ms  underruns {}",
                        self.player.sink.queued_secs() * 1000.0,
                        self.player.sink.underruns()
                    ))
                    .weak()
                    .monospace(),
                );
            });
        });
    }

    fn display(&mut self, ui: &mut egui::Ui) {
        let full = ui.available_rect_before_wrap();
        let resp = ui.allocate_rect(full, Sense::click());
        let p = ui.painter_at(full);
        p.rect_filled(full, 0.0, Color32::from_rgb(8, 10, 16));
        if !self.wf.has_data() {
            p.text(
                full.center(),
                egui::Align2::CENTER_CENTER,
                "no spectrum yet",
                FontId::proportional(16.0),
                Color32::GRAY,
            );
            return;
        }
        let spec_h = (full.height() * 0.3).clamp(80.0, 260.0);
        let axis_h = 18.0;
        let spec = egui::Rect::from_min_size(full.min, vec2(full.width(), spec_h));
        let axis =
            egui::Rect::from_min_size(pos2(full.left(), spec.bottom()), vec2(full.width(), axis_h));
        let wfr = egui::Rect::from_min_max(pos2(full.left(), axis.bottom()), full.max);

        // dB grid lines on the spectrum every 10 dB.
        let (lo, hi) = (self.s.db_lo - 10.0, self.s.db_hi + 10.0);
        let mut db = (lo / 10.0).ceil() * 10.0;
        while db <= hi {
            let y = spec.bottom() - (db - lo) / (hi - lo) * spec.height();
            p.hline(spec.x_range(), y, Stroke::new(1.0, Color32::from_gray(35)));
            p.text(
                pos2(spec.left() + 3.0, y - 1.0),
                egui::Align2::LEFT_BOTTOM,
                format!("{db:.0}"),
                FontId::monospace(10.0),
                Color32::from_gray(110),
            );
            db += 10.0;
        }
        self.wf.draw_trace(
            &p,
            spec,
            self.s.db_lo,
            self.s.db_hi,
            Color32::from_rgb(120, 200, 255),
        );
        self.wf.draw(&p, wfr);
        self.draw_axis(&p, axis);

        // VFO + passband.
        if let Some(st) = &self.state {
            let x = self.wf.x_of(full, st.vfo_hz as f64);
            let a = self.wf.x_of(full, st.vfo_hz as f64 + st.passband.0 as f64);
            let b = self.wf.x_of(full, st.vfo_hz as f64 + st.passband.1 as f64);
            let band = egui::Rect::from_x_y_ranges(
                a.min(b)..=a.max(b).max(a.min(b) + 2.0),
                spec.y_range(),
            );
            p.rect_filled(band, 0.0, Color32::from_rgba_unmultiplied(255, 220, 80, 40));
            p.vline(
                x,
                full.y_range(),
                Stroke::new(1.0, Color32::from_rgb(255, 210, 60)),
            );
        }

        // Commands only from the first pass: egui can rerun a frame with the
        // same input (layout changes), and relative steps would apply twice.
        let act = ui.ctx().current_pass_index() == 0;

        // Hover readout, click to tune, wheel to step.
        if let Some(pos) = resp.hover_pos() {
            p.vline(
                pos.x,
                full.y_range(),
                Stroke::new(1.0, Color32::from_white_alpha(70)),
            );
            let hz = self.wf.hz_at(full, pos.x);
            let mut txt = format!("{} ", fmt_hz(hz.max(0.0).round() as u32));
            if let Some(d) = self.wf.db_at(full, pos.x) {
                txt += &format!(" {d:.1} dB");
            }
            let anchor = if pos.x > full.right() - 160.0 {
                egui::Align2::RIGHT_TOP
            } else {
                egui::Align2::LEFT_TOP
            };
            let off = if anchor == egui::Align2::RIGHT_TOP {
                -8.0
            } else {
                8.0
            };
            p.text(
                pos2(pos.x + off, spec.top() + 4.0),
                anchor,
                txt,
                FontId::monospace(12.0),
                Color32::WHITE,
            );

            let (wheel, fine) = ui.input(|i| {
                let mut d = 0.0;
                for e in &i.events {
                    if let Event::MouseWheel { unit, delta, .. } = e {
                        d += match unit {
                            MouseWheelUnit::Line => delta.y,
                            MouseWheelUnit::Point => delta.y / 40.0,
                            MouseWheelUnit::Page => delta.y * 3.0,
                        };
                    }
                }
                (d, i.modifiers.shift)
            });
            if act {
                self.wheel_acc += wheel;
            }
            let steps = self.wheel_acc.trunc();
            if steps != 0.0 {
                self.wheel_acc -= steps;
                self.step_vfo(steps as i32, fine);
            }
        }
        if act
            && resp.double_clicked()
            && let Some(pos) = resp.interact_pointer_pos()
        {
            // Recentre the span on the spot (retunes the device).
            let hz = self.wf.hz_at(full, pos.x);
            if hz > 0.0 {
                self.send(Cmd::Tune {
                    hz: hz.round() as u32,
                });
            }
        } else if act
            && resp.clicked()
            && let (Some(pos), Some(st)) = (resp.interact_pointer_pos(), &self.state)
        {
            let snap = mode_info(&st.mode).snap as f64;
            self.set_vfo((self.wf.hz_at(full, pos.x) / snap).round() * snap);
        }
    }

    fn draw_axis(&self, p: &egui::Painter, r: egui::Rect) {
        p.rect_filled(r, 0.0, Color32::from_gray(22));
        let span = self.wf.rate;
        let lo = self.wf.center_hz - span / 2.0;
        // A label every ~110 px, on a 1/2/5 step.
        let target = span * 110.0 / r.width() as f64;
        let mag = 10f64.powf(target.log10().floor());
        let step = [1.0, 2.0, 5.0, 10.0]
            .iter()
            .map(|m| m * mag)
            .find(|s| *s >= target)
            .unwrap_or(mag * 10.0);
        let decimals = (6 - step.log10().floor() as i32).clamp(0, 6) as usize;
        let mut f = (lo / step).ceil() * step;
        while f <= lo + span {
            let x = self.wf.x_of(r, f);
            p.vline(x, r.top()..=r.top() + 4.0, Stroke::new(1.0, Color32::GRAY));
            p.text(
                pos2(x, r.center().y + 2.0),
                egui::Align2::CENTER_CENTER,
                format!("{:.*}", decimals, f / 1e6),
                FontId::monospace(11.0),
                Color32::LIGHT_GRAY,
            );
            f += step;
        }
    }

    fn keys(&mut self, ui: &egui::Ui) {
        // A click on the display focuses it, so only a text field blocks keys.
        // Only act in the first pass: egui can rerun a frame with the same input.
        if self.freq_edit.is_some()
            || ui.ctx().text_edit_focused()
            || ui.ctx().current_pass_index() > 0
        {
            return;
        }
        let (l, r, shift) = ui.input(|i| {
            (
                i.key_pressed(Key::ArrowLeft),
                i.key_pressed(Key::ArrowRight),
                i.modifiers.shift,
            )
        });
        if r {
            self.step_vfo(1, shift);
        }
        if l {
            self.step_vfo(-1, shift);
        }
    }
}

fn fmt_bw(hz: u32) -> String {
    if hz >= 1000 && hz.is_multiple_of(1000) {
        format!("{} kHz", hz / 1000)
    } else if hz >= 1000 {
        format!("{:.2} kHz", hz as f32 / 1000.0)
    } else {
        format!("{hz} Hz")
    }
}

fn fmt_rate(hz: u32) -> String {
    if hz >= 1_000_000 {
        format!("{:.3} MS/s", hz as f64 / 1e6)
    } else {
        format!("{} kS/s", hz / 1000)
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if std::env::var_os("IRONSDR_DEBUG_INPUT").is_some() {
            let evs: Vec<Event> = ui.input(|i| i.events.clone());
            for e in evs.iter().filter(|e| !matches!(e, Event::PointerMoved(_))) {
                eprintln!(
                    "frame {} pass {} {e:?}",
                    ctx.cumulative_frame_nr(),
                    ctx.current_pass_index()
                );
            }
        }
        self.drain(&ctx);
        egui::Panel::top("conn").show(ui, |ui| self.connection_bar(ui));
        egui::Panel::top("controls").show(ui, |ui| self.controls(ui));
        egui::Panel::bottom("status").show(ui, |ui| self.bottom_bar(ui));
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ui, |ui| self.display(ui));
        self.keys(ui);
        // Keep the rate readouts ticking even when nothing arrives.
        ctx.request_repaint_after(Duration::from_millis(500));
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, STORAGE_KEY, &self.s);
    }
}

fn main() -> eframe::Result {
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("ironsdr-desktop")
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([640.0, 400.0]),
        ..Default::default()
    };
    eframe::run_native(
        "ironsdr-desktop",
        opts,
        Box::new(|cc| Ok(Box::new(App::new(cc)))),
    )
}
