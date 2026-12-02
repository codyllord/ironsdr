// IronSDR web client. One WebSocket (/api/v1/ws) carries:
//   server -> client: radio state (JSON text), waterfall frames ("SPEC"),
//                     audio chunks ("AUDI", only after {"cmd":"audio","on":true})
//   client -> server: radio commands as JSON text
"use strict";

const $ = (id) => document.getElementById(id);
const el = {
  device: $("device"), freq: $("freq"), mode: $("mode"), bw: $("bw"),
  audio: $("audio"), vol: $("vol"), sq: $("sq"), sqval: $("sqval"),
  meter: document.querySelector(".meter"), meterbar: $("meterbar"), meterval: $("meterval"),
  up: $("up"), down: $("down"), gain: $("gain"), rate: $("rate"), ppm: $("ppm"), ds: $("ds"), bias: $("bias"),
  dbmin: $("dbmin"), dbmax: $("dbmax"), auto: $("auto"), status: $("status"),
  display: $("display"), spectrum: $("spectrum"), axis: $("axis"), waterfall: $("waterfall"),
  passband: $("passband"), vfoline: $("vfoline"), cursor: $("cursor"), readout: $("readout"),
  cwtoggle: $("cwtoggle"), cwbar: $("cwbar"), cwtext: $("cwtext"), cwlamp: $("cwlamp"), cwinfo: $("cwinfo"), cwclear: $("cwclear"),
  playbar: $("playbar"), playtext: $("playtext"), playstop: $("playstop"),
  rec: $("rec"), clip: $("clip"), raw: $("raw"), rawwrap: $("rawwrap"), recerr: $("recerr"),
  recs: $("recs"), reccount: $("reccount"), reclist: $("reclist"),
};

let ws = null;
let state = null;
let view = { center: 0, rate: 0, nbins: 0 };  // geometry of the last waterfall frame
let lastDb = null;
let smooth = null;
// Frames are parsed as they arrive but painted on requestAnimationFrame, so
// the status line can report what actually reached the screen.
let rxCount = 0;      // frames received this second
let drawCount = 0;    // waterfall rows painted this second
let rxGapMax = 0;     // longest gap between received frames this second (ms)
let rafGapMax = 0;    // longest gap between paints this second (ms)
let lastRx = 0, lastRaf = 0;
const rowQueue = [];  // dB rows waiting to be painted
let spectrumDirty = false, axisDirty = false;

// Per-mode tuning step (Hz) for wheel/arrow keys and click snapping, and
// bandwidth presets.
const MODE = {
  wfm: { step: 100_000, snap: 100_000, bws: [150_000, 180_000, 200_000] },
  nfm: { step: 12_500, snap: 2_500, bws: [6_250, 12_500, 25_000] },
  am:  { step: 5_000, snap: 1_000, bws: [5_000, 8_000, 10_000] },
  usb: { step: 500, snap: 100, bws: [1_800, 2_400, 2_700, 3_000] },
  lsb: { step: 500, snap: 100, bws: [1_800, 2_400, 2_700, 3_000] },
  cw:  { step: 100, snap: 10, bws: [250, 500, 1_000] },
};

// ---------- colour map (Turbo, polynomial approximation) ----------
const LUT = new Uint8ClampedArray(256 * 3);
for (let i = 0; i < 256; i++) {
  const t = i / 255;
  const r = 0.13572138 + t * (4.6153926 + t * (-42.66032258 + t * (132.13108234 + t * (-152.94239396 + t * 59.28637943))));
  const g = 0.09140261 + t * (2.19418839 + t * (4.84296658 + t * (-14.18503333 + t * (4.27729857 + t * 2.82956604))));
  const b = 0.1066733 + t * (12.64194608 + t * (-60.58204836 + t * (110.36276771 + t * (-89.90310912 + t * 27.34824973))));
  LUT[i * 3] = r * 255; LUT[i * 3 + 1] = g * 255; LUT[i * 3 + 2] = b * 255;
}

// ---------- WebSocket ----------
function connect() {
  const proto = location.protocol === "https:" ? "wss" : "ws";
  ws = new WebSocket(`${proto}://${location.host}/api/v1/ws`);
  ws.binaryType = "arraybuffer";
  ws.onopen = () => {
    setStatus("connected", "good");
    if (audio.ctx) send({ cmd: "audio", on: true }); // resume after reconnect
  };
  ws.onclose = async () => {
    setStatus("disconnected — retrying", "bad");
    // Logged out or the session expired: ask for the password, don't spin.
    if (auth.enabled && (await loadAuth()) === "none") return showLogin();
    setTimeout(connect, 2000);
  };
  ws.onmessage = (ev) => {
    if (typeof ev.data === "string") return onState(JSON.parse(ev.data));
    const magic = new Uint8Array(ev.data, 0, 4);
    if (magic[0] === 0x53) onFrame(ev.data);       // "SPEC"
    else if (magic[0] === 0x41) onAudio(ev.data);  // "AUDI"
  };
}

function send(cmd) {
  if (auth.role !== "control" && cmd.cmd !== "audio") return; // view-only
  if (ws && ws.readyState === WebSocket.OPEN) ws.send(JSON.stringify(cmd));
}

// ---------- login ----------
// GET /api/v1/auth says whether a password is set and what this browser may
// do: "control", "view" (watch + listen) or "none" (must log in).
let auth = { enabled: false, role: "control", anonymous: "control" };
async function loadAuth() {
  try {
    auth = await (await fetch("/api/v1/auth")).json();
  } catch {}
  applyRole();
  return auth.role;
}
const CONTROLS = ["device", "freq", "mode", "bw", "sq", "up", "down", "gain", "rate", "ppm", "ds", "bias", "rec", "clip", "raw"];
function applyRole() {
  const view = auth.role !== "control";
  document.body.classList.toggle("viewonly", view);
  for (const id of CONTROLS) $(id).disabled = view;
  const box = $("authbox");
  box.replaceChildren();
  if (!auth.enabled) return;
  const b = document.createElement("button");
  if (auth.role === "control") {
    b.textContent = "Log out";
    b.onclick = async () => { await fetch("/api/v1/logout", { method: "POST" }); location.reload(); };
  } else {
    box.append("View only ");
    b.textContent = "Log in";
    b.onclick = showLogin;
  }
  box.append(b);
}
function showLogin() {
  $("loginerr").textContent = "";
  $("logincancel").hidden = auth.anonymous === "none"; // nothing to see without a login
  $("logindlg").showModal();
  $("loginpw").focus();
}
$("loginform").onsubmit = async (e) => {
  e.preventDefault();
  const r = await fetch("/api/v1/login", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ password: $("loginpw").value }),
  });
  if (r.ok) location.reload();
  else { $("loginerr").textContent = "Wrong password"; $("loginpw").select(); }
};
$("logincancel").onclick = () => $("logindlg").close();
$("logindlg").addEventListener("cancel", (e) => { if (auth.anonymous === "none") e.preventDefault(); });

// ---------- radio state -> controls ----------
function onState(s) {
  state = s;
  fillSelect(el.device, s.devices.map((d) => [d.serial, d.label + (d.present ? "" : " (missing)")]), s.device);
  const qmx = s.kind === "qmx";
  document.body.classList.toggle("qmx", qmx);
  $("gainlabel").textContent = qmx ? "RF gain" : "Gain";
  const notice = $("notice");
  notice.hidden = !qmx;
  notice.textContent = qmx && s.dial_hz
    ? `QMX in IQ mode · dial ${fmtMHz(s.dial_hz)}` + (s.paused_service ? ` · ${s.paused_service} paused` : "")
    : "";
  el.mode.querySelector('option[value="wfm"]').disabled = qmx; // 48 kHz is too narrow for broadcast FM
  fillSelect(el.gain, [["auto", qmx ? "Rig setting" : "Auto"], ...s.gains_db.map((g) => [String(g), g.toFixed(qmx ? 0 : 1) + " dB"])],
    s.gain_db == null ? "auto" : String(nearest(s.gains_db, s.gain_db)));
  fillSelect(el.rate, s.sample_rates.map((r) => [String(r), (r / 1e6).toFixed(3) + " MS/s"]), String(s.sample_rate));
  const bws = [...new Set([...MODE[s.mode].bws, s.bandwidth_hz])].sort((a, b) => a - b);
  fillSelect(el.bw, bws.map((b) => [String(b), fmtBw(b)]), String(s.bandwidth_hz));
  // State arrives every second while recording; never yank a control out
  // from under the user (a dragged slider, an open dropdown, typed text).
  const idle = (c) => document.activeElement !== c;
  if (idle(el.mode)) el.mode.value = s.mode;
  if (idle(el.freq)) el.freq.value = fmtMHz(s.vfo_hz);
  if (idle(el.ppm)) el.ppm.value = s.ppm;
  if (idle(el.ds)) el.ds.value = s.direct_sampling;
  el.bias.checked = s.bias_tee;
  if (idle(el.sq)) {
    el.sq.value = s.squelch_db ?? -120;
    el.sqval.textContent = s.squelch_db == null ? "off" : `${s.squelch_db} dB`;
  }
  if (s.error) setStatus(s.error, "bad");
  else if (!s.streaming) setStatus("starting…", "");
  cwState(s);
  placeVfo();
  showRecording(s);
  deviceShown(s.device);
}

function fillSelect(sel, options, value) {
  if (document.activeElement === sel) return; // the user has it open
  const key = options.map((o) => o.join("=")).join("|");
  if (sel.dataset.key !== key) {
    sel.replaceChildren(...options.map(([v, label]) => new Option(label, v)));
    sel.dataset.key = key;
  }
  sel.value = value;
}

const nearest = (list, v) => list.reduce((a, b) => (Math.abs(b - v) < Math.abs(a - v) ? b : a), list[0] ?? v);
const fmtMHz = (hz) => (hz / 1e6).toFixed(hz % 1000 ? 6 : 4);
const fmtBw = (hz) => (hz >= 1000 ? `${+(hz / 1000).toFixed(2)} kHz` : `${hz} Hz`);

// ---------- controls -> commands ----------
el.device.onchange = () => send({ cmd: "device", serial: el.device.value });
el.mode.onchange = () => send({ cmd: "mode", mode: el.mode.value });
el.bw.onchange = () => send({ cmd: "bandwidth", hz: Number(el.bw.value) });
el.gain.onchange = () => send({ cmd: "gain", db: el.gain.value === "auto" ? null : Number(el.gain.value) });
el.rate.onchange = () => send({ cmd: "sample_rate", hz: Number(el.rate.value) });
el.ppm.onchange = () => send({ cmd: "ppm", ppm: Math.round(Number(el.ppm.value) || 0) });
el.ds.onchange = () => send({ cmd: "direct_sampling", mode: el.ds.value });
el.bias.onchange = () => send({ cmd: "bias_tee", on: el.bias.checked });
el.sq.oninput = () => {
  const v = Number(el.sq.value);
  el.sqval.textContent = v <= -120 ? "off" : `${v} dB`;
};
el.sq.onchange = () => {
  const v = Number(el.sq.value);
  send({ cmd: "squelch", db: v <= -120 ? null : v });
};

function setVfo(hz) {
  hz = Math.round(hz);
  if (hz > 0) send({ cmd: "vfo", hz });
}
function stepVfo(dir, fine) {
  if (!state) return;
  const step = MODE[state.mode].step / (fine ? 10 : 1);
  setVfo(Math.round(state.vfo_hz / step) * step + dir * step);
}
el.freq.onkeydown = (e) => {
  if (e.key === "Enter") {
    setVfo(parseFloat(el.freq.value) * 1e6);
    el.freq.blur();
  } else if (e.key === "Escape") {
    el.freq.blur();
  }
};
el.freq.onblur = () => { if (state) el.freq.value = fmtMHz(state.vfo_hz); };
el.up.onclick = () => state && send({ cmd: "tune", hz: state.center_hz + state.sample_rate / 2 });
el.down.onclick = () => state && send({ cmd: "tune", hz: state.center_hz - state.sample_rate / 2 });
document.addEventListener("keydown", (e) => {
  if (e.target.matches("input, select") || document.querySelector("dialog[open]")) return;
  if (e.key === "ArrowRight") { stepVfo(+1, e.shiftKey); e.preventDefault(); }
  if (e.key === "ArrowLeft") { stepVfo(-1, e.shiftKey); e.preventDefault(); }
});

// Colour range is remembered per device (an RTL dongle and the QMX sit
// ~25 dB apart). A device with no saved range gets fitted automatically
// once its spectrum has settled.
let prefs = { vol: 70, ranges: {} };
try { prefs = { ...prefs, ...JSON.parse(localStorage.getItem("ironsdr.prefs") ?? localStorage.getItem("sdrweb.prefs2")) }; } catch {}
el.vol.value = prefs.vol;
let shownDevice = null;
let autoFitIn = 0; // frames until auto-fit; 0 = none pending

function autoFit() {
  if (!smooth) return;
  const sorted = Float32Array.from(smooth).sort();
  const floor = sorted[Math.floor(sorted.length * 0.2)];
  const peak = sorted[Math.floor(sorted.length * 0.995)];
  // The sliders' ranges follow the fit, so very quiet sources still fit.
  el.dbmin.min = Math.min(-140, Math.round(floor - 20));
  el.dbmax.min = el.dbmin.min;
  el.dbmin.value = Math.round(floor - 3);
  el.dbmax.value = Math.round(Math.max(peak + 3, floor + 15));
  savePrefs();
}
el.auto.onclick = autoFit;
for (const r of [el.dbmin, el.dbmax, el.vol]) r.addEventListener("input", savePrefs);
function savePrefs() {
  prefs.vol = el.vol.value;
  if (shownDevice) prefs.ranges[shownDevice] = [el.dbmin.value, el.dbmax.value];
  try { localStorage.setItem("ironsdr.prefs", JSON.stringify(prefs)); } catch {}
}
function deviceShown(dev) {
  if (dev === shownDevice) return;
  shownDevice = dev;
  const r = prefs.ranges[dev];
  if (r) {
    el.dbmin.min = el.dbmax.min = Math.min(-140, Number(r[0]) - 20);
    [el.dbmin.value, el.dbmax.value] = r;
    autoFitIn = 0;
  } else {
    autoFitIn = 40; // ~1.5 s of frames
  }
}

// ---------- audio ----------
// Chunks are scheduled back to back on the AudioContext clock with ~150 ms
// of buffer. If we fall behind (gap) or drift too far ahead, re-anchor.
// Plain scheduled buffers rather than an AudioWorklet: worklets need a
// secure context, and this page is served over plain HTTP on the LAN.
//
// Only one thing plays at a time: playing a recording mutes live audio
// (and any other recording) until it pauses or ends; starting live audio
// pauses any recording.
const audio = { ctx: null, gain: null, at: 0, ducked: false };

el.audio.onclick = () => {
  if (audio.ctx) {
    send({ cmd: "audio", on: false });
    const ctx = audio.ctx;
    audio.ctx = audio.gain = null; // before close(): late chunks must not schedule on it
    ctx.close();
    el.audio.textContent = "▶ Audio";
    el.audio.classList.remove("on");
    showLevel(null);
    showPlayback();
    return;
  }
  pauseRecordings();
  audio.ctx = new AudioContext();
  audio.gain = audio.ctx.createGain();
  audio.gain.connect(audio.ctx.destination);
  audio.at = 0;
  audio.ducked = false;
  applyVolume();
  send({ cmd: "audio", on: true });
  el.audio.textContent = "■ Audio";
  el.audio.classList.add("on");
  showPlayback();
};
function applyVolume() {
  if (audio.gain) audio.gain.gain.value = audio.ducked ? 0 : (Number(el.vol.value) / 100) ** 2;
}

const recPlayers = new Map(); // recording name -> <audio>, reused across list refreshes
function pauseRecordings(except) {
  for (const a of recPlayers.values()) if (a !== except && !a.paused) a.pause();
}
const recLabels = new Map(); // recording name -> "14.056010 MHz CW · 10 Nov 18:32"
function onRecordingPlay(e) {
  pauseRecordings(e.target);
  audio.ducked = true;
  applyVolume();
  showPlayback();
}
function onRecordingStop() {
  showPlayback();
  if ([...recPlayers.values()].some((a) => !a.paused)) return;
  audio.ducked = false;
  applyVolume();
}
// Banner + muted Audio button + highlighted row while a recording plays.
function showPlayback() {
  let playing = null;
  for (const [name, a] of recPlayers) {
    const on = !a.paused && !a.ended;
    if (on) playing = name;
    const tr = a.closest("tr");
    if (tr) tr.classList.toggle("playing", on);
  }
  document.body.classList.toggle("playing", !!playing);
  el.playbar.hidden = !playing;
  if (playing) {
    el.playtext.textContent = (audio.ctx ? "Live audio muted — playing recording: " : "Playing recording: ") +
      (recLabels.get(playing) || playing);
    el.playstop.textContent = audio.ctx ? "■ Stop · back to live" : "■ Stop";
  }
}
el.playstop.onclick = () => pauseRecordings();
el.vol.addEventListener("input", applyVolume);

// ---------- CW decoder ----------
const cw = { dec: CwDecoder.create(onCwText), text: "", tuned: null, enabled: true };
try { cw.enabled = localStorage.getItem("cwDecode") !== "off"; } catch {}

el.cwtoggle.onclick = () => {
  cw.enabled = !cw.enabled;
  try { localStorage.setItem("cwDecode", cw.enabled ? "on" : "off"); } catch {}
  if (cw.enabled) cw.dec.reset(); // relearn rather than resume on stale levels
  if (state) cwState(state);
};

function onCwText(t) {
  if (t === " " && (!cw.text || cw.text.endsWith(" "))) return;
  cw.text = (cw.text + t).slice(-2000);
  const box = el.cwtext;
  const atEnd = box.scrollTop + box.clientHeight >= box.scrollHeight - 4;
  box.textContent = cw.text;
  if (atEnd) box.scrollTop = box.scrollHeight; // don't yank if they scrolled back
}
el.cwclear.onclick = () => { cw.text = ""; el.cwtext.textContent = ""; };

function cwState(s) {
  const cwMode = s.mode === "cw";
  document.body.classList.toggle("cwmode", cwMode);
  el.cwtoggle.classList.toggle("on", cw.enabled);
  el.cwtoggle.textContent = cw.enabled ? "■ CW decode" : "▶ CW decode";
  const show = cwMode && cw.enabled;
  if (el.cwbar.hidden === show) {
    el.cwbar.hidden = !show;
    resize(); // the strip takes height from the waterfall
  }
  // Retuning: drop the half-built letter and relearn noise/speed.
  const tuned = `${s.mode}:${s.vfo_hz}`;
  if (tuned !== cw.tuned) {
    cw.tuned = tuned;
    cw.dec.reset();
    if (show && cw.text && !cw.text.endsWith("\n")) onCwText("\n");
  }
}

function cwInfo() {
  if (el.cwbar.hidden) return;
  el.cwinfo.textContent = audio.ctx
    ? `${cw.dec.wpm} WPM · ${cw.dec.pitch} Hz · ${cw.dec.snrDb.toFixed(0)} dB` +
      (state && state.squelch_db != null ? " · squelch on (turn off for best decoding)" : "")
    : "start audio to decode";
}

function onAudio(buf) {
  const dv = new DataView(buf);
  const open = (dv.getUint16(6, true) & 1) === 1;
  const rate = dv.getUint32(8, true);
  const level = dv.getFloat32(12, true);
  showLevel(level, open);
  if (!audio.ctx) return;
  const pcm = new Int16Array(buf, 16, (buf.byteLength - 16) >> 1);
  if (state && state.mode === "cw" && cw.enabled) cw.dec.push(pcm, rate, open);
  const ab = audio.ctx.createBuffer(1, pcm.length, rate);
  const ch = ab.getChannelData(0);
  for (let i = 0; i < pcm.length; i++) ch[i] = pcm[i] / 32768;
  const src = audio.ctx.createBufferSource();
  src.buffer = ab;
  src.connect(audio.gain);
  const now = audio.ctx.currentTime;
  // Behind (gap or first chunk): restart 150 ms ahead. Too far ahead (the
  // radio's clock runs a hair fast, or the tab was throttled): drop this
  // chunk so the queue drains. Re-anchoring here would play the new chunk
  // on top of ones already queued.
  if (audio.at > now + 0.6) return;
  if (audio.at < now + 0.02) audio.at = now + 0.15;
  src.start(audio.at);
  audio.at += ab.duration;
}

function showLevel(db, open) {
  if (db == null) {
    el.meterbar.style.width = "0";
    el.meterval.textContent = "— dBFS";
    return;
  }
  // Map -110..-10 dBFS onto the bar.
  el.meterbar.style.width = `${Math.max(0, Math.min(100, db + 110))}%`;
  el.meterval.textContent = `${db.toFixed(0)} dBFS`;
  el.meter.classList.toggle("closed", !open);
}

// ---------- recording ----------
let recRev = -1;

el.rec.onclick = () => send(state && state.recording ? { cmd: "record_stop" } : { cmd: "record_start", raw: el.raw.checked });
el.clip.onclick = () => send({ cmd: "clip", raw: el.raw.checked });
el.recs.addEventListener("toggle", () => el.recs.open && loadRecordings());

function showRecording(s) {
  const r = s.recording;
  el.rec.classList.toggle("on", !!r);
  el.rec.textContent = r ? `■ ${fmtDur(r.secs)} · ${fmtBytes(r.bytes)}` : "● Rec";
  el.clip.textContent = `⤓ Last ${s.preroll_secs} s`;
  el.clip.disabled = !!r;
  el.rawwrap.hidden = !s.raw_available;
  const rawMBs = (s.sample_rate * (s.kind === "qmx" ? 8 : 2)) / 1e6;
  el.rawwrap.title = `Also save the full waterfall span as raw I/Q (${rawMBs.toFixed(rawMBs < 1 ? 2 : 1)} MB/s)`;
  el.raw.disabled = !!r;
  el.recerr.textContent = s.cmd_error || s.rec_error || "";
  if (s.recordings_rev !== recRev) {
    recRev = s.recordings_rev;
    loadRecordings();
  }
}

const fmtDur = (secs) => `${Math.floor(secs / 60)}:${String(Math.floor(secs % 60)).padStart(2, "0")}`;
function fmtBytes(b) {
  if (b < 1e6) return `${(b / 1e3).toFixed(0)} kB`;
  if (b < 1e9) return `${(b / 1e6).toFixed(1)} MB`;
  return `${(b / 1e9).toFixed(2)} GB`;
}

let recLoadSeq = 0;
async function loadRecordings() {
  const seq = ++recLoadSeq;
  let list;
  try {
    list = await (await fetch("/api/v1/recordings")).json();
  } catch {
    return;
  }
  if (seq !== recLoadSeq) return; // a newer refresh is on its way
  for (const name of [...recPlayers.keys()]) {
    if (!list.some((r) => r.name === name)) recPlayers.delete(name);
  }
  el.reccount.textContent = list.length;
  if (!list.length) {
    el.reclist.innerHTML = '<p class="small">No recordings yet.</p>';
    return;
  }
  const table = document.createElement("table");
  table.innerHTML = "<tr><th>Started</th><th>Frequency</th><th>Mode</th><th>Length</th><th>Size</th><th>Listen</th><th>Files</th><th></th></tr>";
  for (const r of list) {
    const i = r.info || {};
    const tr = table.insertRow();
    const base = `/recordings/${encodeURIComponent(r.name)}/`;
    const has = (f) => r.files.some((x) => x.name === f);
    tr.insertCell().textContent = i.started_utc ? new Date(i.started_utc).toLocaleString() : r.name;
    tr.insertCell().textContent = i.vfo_hz ? `${fmtMHz(i.vfo_hz)} MHz` : "";
    tr.insertCell().textContent = (i.mode || "").toUpperCase();
    const len = tr.insertCell();
    len.className = "num";
    len.textContent = i.duration_secs != null ? fmtDur(i.duration_secs) : "";
    const size = tr.insertCell();
    size.className = "num";
    size.textContent = fmtBytes(r.bytes);
    recLabels.set(r.name, [i.vfo_hz ? `${fmtMHz(i.vfo_hz)} MHz` : "", (i.mode || "").toUpperCase(),
      i.started_utc ? new Date(i.started_utc).toLocaleString() : ""].filter(Boolean).join(" · ") || r.name);
    const listen = tr.insertCell();
    if (has("audio.wav")) {
      // Reuse the existing player so a refresh doesn't cut off playback.
      let a = recPlayers.get(r.name);
      if (!a) {
        a = document.createElement("audio");
        a.controls = true;
        a.preload = "none";
        a.src = base + "audio.wav";
        a.addEventListener("play", onRecordingPlay);
        a.addEventListener("pause", onRecordingStop);
        a.addEventListener("ended", onRecordingStop);
        recPlayers.set(r.name, a);
      }
      listen.append(a);
    }
    const files = tr.insertCell();
    const link = (f, label) => {
      if (!has(f)) return;
      const a = document.createElement("a");
      a.href = base + f;
      a.download = `${r.name}_${f}`;
      a.textContent = label;
      files.append(a);
    };
    link("audio.wav", "WAV");
    link("channel.sigmf-data", "Channel I/Q");
    link("channel.sigmf-meta", "meta");
    link("raw.sigmf-data", "Raw I/Q");
    link("raw.sigmf-meta", "meta");
    const del = document.createElement("button");
    del.className = "del control-only";
    del.textContent = "✕";
    del.title = "Delete this recording from the server";
    del.onclick = async () => {
      if (!confirm(`Delete ${r.name}?`)) return;
      const a = recPlayers.get(r.name);
      if (a) a.pause();
      await fetch(`/api/v1/recordings/${encodeURIComponent(r.name)}`, { method: "DELETE" });
      loadRecordings();
    };
    tr.insertCell().append(del);
  }
  el.reclist.replaceChildren(table);
  showPlayback(); // rows were rebuilt; re-mark the one playing
}

// ---------- VFO overlay ----------
function xOf(hz) {
  const rect = el.display.getBoundingClientRect();
  return ((hz - (state.center_hz - state.sample_rate / 2)) / state.sample_rate) * rect.width;
}
function placeVfo() {
  if (!state) return;
  const x = xOf(state.vfo_hz);
  const lo = xOf(state.vfo_hz + state.passband[0]);
  const hi = xOf(state.vfo_hz + state.passband[1]);
  el.vfoline.hidden = el.passband.hidden = false;
  el.vfoline.style.left = `${x}px`;
  el.passband.style.left = `${lo}px`;
  el.passband.style.width = `${Math.max(2, hi - lo)}px`;
}

// ---------- mouse: hover readout, click to tune, wheel to step ----------
function freqAt(clientX) {
  const rect = el.display.getBoundingClientRect();
  const x = (clientX - rect.left) / rect.width;
  return { hz: state.center_hz + (x - 0.5) * state.sample_rate, x: clientX - rect.left, w: rect.width };
}
el.display.onmousemove = (e) => {
  if (!state) return;
  const f = freqAt(e.clientX);
  el.cursor.hidden = el.readout.hidden = false;
  el.cursor.style.left = f.x + "px";
  let text = fmtMHz(Math.round(f.hz)) + " MHz";
  if (smooth) {
    const bin = Math.min(view.nbins - 1, Math.max(0, Math.floor((f.x / f.w) * view.nbins)));
    text += `  ${smooth[bin].toFixed(1)} dB`;
  }
  el.readout.textContent = text;
  el.readout.style.left = Math.min(f.x + 8, f.w - el.readout.offsetWidth - 4) + "px";
};
el.display.onmouseleave = () => { el.cursor.hidden = el.readout.hidden = true; };
el.display.onclick = (e) => {
  if (!state) return;
  const snap = MODE[state.mode].snap;
  setVfo(Math.round(freqAt(e.clientX).hz / snap) * snap);
};
el.display.onwheel = (e) => {
  e.preventDefault();
  stepVfo(e.deltaY < 0 ? +1 : -1, e.shiftKey);
};

// ---------- canvases ----------
const ctx = {
  spectrum: el.spectrum.getContext("2d"),
  axis: el.axis.getContext("2d"),
  waterfall: el.waterfall.getContext("2d"),
};
let dpr = 1;
function resize() {
  dpr = window.devicePixelRatio || 1;
  for (const c of [el.spectrum, el.axis]) {
    c.width = Math.round(c.clientWidth * dpr);
    c.height = Math.round(c.clientHeight * dpr);
  }
  // Waterfall: one canvas pixel per CSS pixel keeps the scroll cheap.
  const w = Math.max(1, el.waterfall.clientWidth), h = Math.max(1, el.waterfall.clientHeight);
  if (el.waterfall.width !== w || el.waterfall.height !== h) {
    el.waterfall.width = w;
    el.waterfall.height = h;
    ctx.waterfall.fillStyle = "#000";
    ctx.waterfall.fillRect(0, 0, w, h);
  }
  drawAxis();
  if (smooth) drawSpectrum();
  placeVfo();
}
window.addEventListener("resize", resize);

function onFrame(buf) {
  const dv = new DataView(buf);
  if (dv.getUint16(4, true) !== 1) return;
  const nbins = dv.getUint16(6, true);
  const center = dv.getFloat64(8, true);
  const rate = dv.getFloat64(16, true);
  const dbLo = dv.getFloat32(24, true);
  const dbHi = dv.getFloat32(28, true);
  const bins = new Uint8Array(buf, 32, nbins);

  const geometryChanged = center !== view.center || rate !== view.rate || nbins !== view.nbins;
  view = { center, rate, nbins };

  const step = (dbHi - dbLo) / 255;
  if (!lastDb || lastDb.length !== nbins) {
    lastDb = new Float32Array(nbins);
    smooth = null;
  }
  for (let i = 0; i < nbins; i++) lastDb[i] = dbLo + bins[i] * step;
  if (!smooth || geometryChanged) smooth = Float32Array.from(lastDb);
  else for (let i = 0; i < nbins; i++) smooth[i] += 0.35 * (lastDb[i] - smooth[i]);

  if (geometryChanged) { axisDirty = true; rowQueue.length = 0; }
  if (autoFitIn > 0 && --autoFitIn === 0) autoFit();
  rowQueue.push(Float32Array.from(lastDb));
  if (rowQueue.length > 50) rowQueue.splice(0, rowQueue.length - 50); // tab was hidden
  spectrumDirty = true;

  const now = performance.now();
  if (lastRx) rxGapMax = Math.max(rxGapMax, now - lastRx);
  lastRx = now;
  rxCount++;
}

function paint(now) {
  if (lastRaf) rafGapMax = Math.max(rafGapMax, now - lastRaf);
  lastRaf = now;
  if (axisDirty) { axisDirty = false; drawAxis(); }
  // One row per display frame spreads out bursts from the network; if a
  // backlog builds up (slow paints), catch up so the waterfall stays live.
  if (rowQueue.length) {
    const k = rowQueue.length > 4 ? rowQueue.length - 2 : 1;
    drawWaterfallRows(rowQueue.splice(0, k));
    drawCount += k;
  }
  if (spectrumDirty && smooth) { spectrumDirty = false; drawSpectrum(); }
  if (!el.cwbar.hidden) el.cwlamp.classList.toggle("on", !!audio.ctx && cw.dec.keyed);
  requestAnimationFrame(paint);
}

function drawWaterfallRows(rows) {
  const c = el.waterfall, g = ctx.waterfall;
  const w = c.width, h = c.height, k = Math.min(rows.length, h);
  if (k < h) g.drawImage(c, 0, 0, w, h - k, 0, k, w, h - k);
  const img = g.createImageData(w, k);
  const lo = Number(el.dbmin.value), hi = Math.max(Number(el.dbmax.value), lo + 1);
  const scale = 255 / (hi - lo);
  // Newest row goes on top.
  for (let r = 0; r < k; r++) {
    const db = rows[rows.length - 1 - r], n = db.length, base = r * w * 4;
    for (let x = 0; x < w; x++) {
      // Max of the bins under this pixel so narrow carriers don't vanish.
      const a = Math.floor((x * n) / w), b = Math.max(a + 1, Math.floor(((x + 1) * n) / w));
      let v = -Infinity;
      for (let i = a; i < b; i++) if (db[i] > v) v = db[i];
      const idx = Math.max(0, Math.min(255, (v - lo) * scale)) | 0;
      const o = base + x * 4;
      img.data[o] = LUT[idx * 3];
      img.data[o + 1] = LUT[idx * 3 + 1];
      img.data[o + 2] = LUT[idx * 3 + 2];
      img.data[o + 3] = 255;
    }
  }
  g.putImageData(img, 0, 0);
}

function drawSpectrum() {
  const c = el.spectrum, g = ctx.spectrum;
  const w = c.width, h = c.height, n = smooth.length;
  const lo = Number(el.dbmin.value) - 10, hi = Number(el.dbmax.value) + 10;
  const y = (db) => h - ((db - lo) / (hi - lo)) * h;
  g.clearRect(0, 0, w, h);

  g.strokeStyle = "#1d2430";
  g.fillStyle = "#5c687a";
  g.font = `${11 * dpr}px ui-monospace, Menlo, monospace`;
  g.lineWidth = 1;
  for (let db = Math.ceil(lo / 10) * 10; db <= hi; db += 10) {
    const yy = Math.round(y(db)) + 0.5;
    g.beginPath(); g.moveTo(0, yy); g.lineTo(w, yy); g.stroke();
    g.fillText(`${db}`, 4 * dpr, yy - 3 * dpr);
  }

  g.beginPath();
  for (let x = 0; x < w; x++) {
    const a = Math.floor((x * n) / w), b = Math.max(a + 1, Math.floor(((x + 1) * n) / w));
    let v = -Infinity;
    for (let i = a; i < b; i++) if (smooth[i] > v) v = smooth[i];
    if (x === 0) g.moveTo(x, y(v)); else g.lineTo(x, y(v));
  }
  g.strokeStyle = "#4fb3ff";
  g.lineWidth = 1.2 * dpr;
  g.stroke();
  g.lineTo(w, h); g.lineTo(0, h); g.closePath();
  g.fillStyle = "rgba(79,179,255,0.12)";
  g.fill();

  // Squelch threshold line.
  if (state && state.squelch_db != null) {
    const yy = Math.round(y(state.squelch_db)) + 0.5;
    g.strokeStyle = "rgba(255,120,120,0.6)";
    g.setLineDash([6 * dpr, 4 * dpr]);
    g.beginPath(); g.moveTo(0, yy); g.lineTo(w, yy); g.stroke();
    g.setLineDash([]);
  }
}

function drawAxis() {
  const c = el.axis, g = ctx.axis;
  const w = c.width, h = c.height;
  g.fillStyle = "#141922";
  g.fillRect(0, 0, w, h);
  if (!view.rate) return;
  const lo = view.center - view.rate / 2;
  // Aim for a label every ~110 CSS px, on a 1/2/5 step.
  const target = (view.rate * 110 * dpr) / w;
  const mag = 10 ** Math.floor(Math.log10(target));
  const stepHz = [1, 2, 5, 10].map((m) => m * mag).find((s) => s >= target);
  const decimals = Math.max(0, Math.min(6, 6 - Math.floor(Math.log10(stepHz))));
  g.font = `${11 * dpr}px ui-monospace, Menlo, monospace`;
  g.textAlign = "center";
  g.fillStyle = "#aab4c3";
  g.strokeStyle = "#5c687a";
  for (let f = Math.ceil(lo / stepHz) * stepHz; f <= lo + view.rate; f += stepHz) {
    const x = Math.round(((f - lo) / view.rate) * w) + 0.5;
    g.beginPath(); g.moveTo(x, 0); g.lineTo(x, 5 * dpr); g.stroke();
    const label = (f / 1e6).toFixed(decimals);
    const half = g.measureText(label).width / 2;
    if (x - half >= 0 && x + half <= w) g.fillText(label, x, h - 5 * dpr);
  }
}

// ---------- status ----------
function setStatus(text, cls) {
  el.status.textContent = text;
  el.status.className = "status " + (cls || "");
}
setInterval(() => {
  const rx = rxCount, drawn = drawCount, rxGap = rxGapMax, rafGap = rafGapMax;
  rxCount = drawCount = 0;
  cwInfo();
  rxGapMax = rafGapMax = 0;
  if (ws && ws.readyState === WebSocket.OPEN && state && !state.error) {
    const centre = `centre ${(state.center_hz / 1e6).toFixed(3)}`;
    // Healthy: "25 fps". Otherwise say which side stalled: a long gap between
    // received frames is the network/server, a long gap between paints is
    // this browser.
    let perf = `${drawn} fps`;
    if (drawn < rx - 2) perf = `${drawn}/${rx} fps`;
    if (rxGap > 250) perf += ` · net stall ${Math.round(rxGap)} ms`;
    if (rafGap > 250) perf += ` · render stall ${Math.round(rafGap)} ms`;
    setStatus(state.streaming ? `${state.label} · ${centre} · ${perf}` : "starting…", state.streaming ? "good" : "");
  }
}, 1000);

resize();
requestAnimationFrame(paint);
loadAuth().then((role) => (role === "none" ? showLogin() : connect()));
