// Devices screen: what's plugged in, what's configured, edit and save.
// Talks to GET/PUT /api/v1/devices; the server writes [[devices]] in the
// config file and switches the radio over live.
"use strict";

const dev = {
  dlg: $("devdlg"), found: $("devfound"), list: $("devlist"), err: $("deverr"), path: $("devpath"),
  view: null,    // last GET /api/v1/devices
  draft: null,   // { devices: [...], default_device }
};

const MODES = ["wfm", "nfm", "am", "usb", "lsb", "cw"];
const FFT_SIZES = [1024, 2048, 4096, 8192, 16384];

$("devopen").onclick = async () => {
  dev.err.textContent = "";
  dev.dlg.showModal();
  await devLoad(true);
};
$("devclose").onclick = $("devcancel").onclick = () => dev.dlg.close();
$("devscan").onclick = () => devLoad(false);
$("devsave").onclick = devSave;

// fresh = start the draft over from the saved config; otherwise just rescan.
async function devLoad(fresh) {
  dev.found.innerHTML = '<p class="small">Scanning…</p>';
  try {
    const r = await fetch("/api/v1/devices");
    dev.view = await r.json();
  } catch (e) {
    dev.err.textContent = `Couldn't load devices: ${e}`;
    return;
  }
  if (fresh || !dev.draft) {
    dev.draft = { devices: structuredClone(dev.view.devices), default_device: dev.view.default_device };
  }
  dev.path.textContent = dev.view.config_exists
    ? `Saves to ${dev.view.config_path}`
    : `No config file yet: saving creates ${dev.view.config_path}`;
  devRender();
}

// Is detected hardware `h` the configured device `d`?
function devMatches(h, d) {
  if (h.kind !== d.kind) return false;
  if (h.kind === "qmx") return h.configured_as === d.serial || h.port === d.qmx.cat_port;
  return d.index != null ? d.index === h.index : !h.serial_shared && d.serial === h.serial;
}

function devRender() {
  const found = dev.view.detected;
  // ---- connected hardware
  if (!found.length) {
    dev.found.innerHTML = '<p class="small">Nothing found. RTL-SDR on Linux needs the DVB driver blacklisted and USB access (see the README).</p>';
  } else {
    const t = document.createElement("table");
    t.innerHTML = '<tr><th>Radio</th><th>Product</th><th title="What the hardware itself reports: the USB serial stored in an RTL dongle, or the QMX\'s serial port">Reported serial / port</th><th></th></tr>';
    for (const h of found) {
      const tr = t.insertRow();
      tr.insertCell().textContent = h.kind === "qmx" ? "QMX" : `RTL-SDR #${h.index}`;
      tr.insertCell().textContent = h.product;
      const id = tr.insertCell();
      id.textContent = h.kind === "qmx" ? h.port : h.serial ? `USB serial “${h.serial}”` : "no USB serial";
      if (h.serial_shared) id.append(Object.assign(document.createElement("span"), { className: "small", textContent: " not unique, opened by number" }));
      const act = tr.insertCell();
      const used = dev.draft.devices.find((d) => devMatches(h, d));
      if (used) {
        act.textContent = `configured as “${used.label}”`;
        act.className = "small";
      } else {
        const b = document.createElement("button");
        b.textContent = "+ Add";
        b.onclick = () => {
          const d = structuredClone(h.suggested);
          while (dev.draft.devices.some((o) => o.serial === d.serial)) d.serial += "_";
          dev.draft.devices.push(d);
          devRender();
        };
        act.append(b);
      }
    }
    dev.found.replaceChildren(t);
  }

  // ---- configured devices
  dev.list.replaceChildren(...dev.draft.devices.map((d, i) => devCard(d, i, found)));
  if (!dev.draft.devices.length) dev.list.innerHTML = '<p class="small">No devices: add one above.</p>';
}

function devCard(d, i, found) {
  const card = document.createElement("div");
  card.className = "devcard";
  const live = found.some((h) => devMatches(h, d));
  const rtl = d.kind !== "qmx";

  const head = document.createElement("div");
  head.className = "devhead";
  head.append(
    Object.assign(document.createElement("span"), { className: "devdot" + (live ? " on" : ""), title: live ? "connected" : "not connected" }),
    field("Name", input(d.label, (v) => (d.label = v), { size: 18 })),
    field("ID", input(d.serial, (v) => {
      if (dev.draft.default_device === d.serial) dev.draft.default_device = v;
      d.serial = v;
    }, { size: 8, title: "Used by the API and saved settings; for RTL dongles opened by serial, the USB serial" })),
  );
  const def = document.createElement("label");
  def.className = "check";
  const radio = Object.assign(document.createElement("input"), { type: "radio", name: "devdefault", checked: dev.draft.default_device === d.serial });
  radio.onchange = () => (dev.draft.default_device = d.serial);
  def.append(radio, " open at start");
  head.append(def, Object.assign(document.createElement("span"), { className: "spacer" }));
  if (state && state.device === d.serial) {
    const cur = document.createElement("button");
    cur.textContent = "Use current tuning";
    cur.title = "Start this device where it's tuned now";
    cur.onclick = () => {
      Object.assign(d, {
        center_hz: state.center_hz, vfo_hz: state.vfo_hz, mode: state.mode, bandwidth_hz: state.bandwidth_hz,
        gain_db: state.gain_db, sample_rate: state.sample_rate, ppm: state.ppm,
        direct_sampling: state.direct_sampling, bias_tee: state.bias_tee,
      });
      devRender();
    };
    head.append(cur);
  }
  head.append(
    button("↑", "Move up", i === 0, () => devMove(i, -1)),
    button("↓", "Move down", i === dev.draft.devices.length - 1, () => devMove(i, 1)),
    button("✕", "Remove", false, () => {
      dev.draft.devices.splice(i, 1);
      if (dev.draft.default_device === d.serial) dev.draft.default_device = dev.draft.devices[0]?.serial ?? "";
      devRender();
    }),
  );

  const body = document.createElement("div");
  body.className = "devbody";
  if (rtl) {
    const rtls = found.filter((h) => h.kind === "rtl");
    const opts = [["serial", `by serial “${d.serial}”`], ...rtls.map((h) => [String(h.index), `#${h.index} (${h.product})`])];
    if (d.index != null && !rtls.some((h) => h.index === d.index)) opts.push([String(d.index), `#${d.index}`]);
    body.append(field("Open", select(opts, d.index == null ? "serial" : String(d.index), (v) => {
      d.index = v === "serial" ? null : Number(v);
      devRender();
    }), "Which dongle: by USB serial (set with rtl_eeprom -s), or by its position on the bus"));
  } else {
    body.append(field("Port", Object.assign(document.createElement("code"), { textContent: d.qmx.cat_port })));
  }
  body.append(
    field("Centre MHz", mhz(d.center_hz, (hz) => (d.center_hz = hz))),
    field("Listen MHz", mhz(d.vfo_hz ?? d.center_hz, (hz) => (d.vfo_hz = hz))),
    field("Mode", select(MODES.filter((m) => rtl || m !== "wfm").map((m) => [m, m.toUpperCase()]), d.mode, (v) => {
      d.mode = v;
      d.bandwidth_hz = null;
    })),
  );
  if (rtl) {
    const rates = dev.view.rtl_sample_rates;
    body.append(field("Rate", select(rates.map((r) => [String(r), (r / 1e6).toFixed(3) + " MS/s"]), String(d.sample_rate), (v) => (d.sample_rate = Number(v)))));
  }
  body.append(field(rtl ? "Gain dB" : "RF gain dB", input(d.gain_db ?? "", (v) => {
    d.gain_db = v.trim() === "" ? null : Number(v);
  }, { size: 5, placeholder: rtl ? "auto" : "rig", title: "Empty = automatic (RTL) or the rig's own setting (QMX)" })));
  if (rtl) {
    body.append(
      field("Direct", select([["off", "off"], ["i", "I"], ["q", "Q (v3 HF)"]], d.direct_sampling, (v) => (d.direct_sampling = v)), "Direct sampling for HF below 24 MHz"),
      field("PPM", input(d.ppm, (v) => (d.ppm = Math.round(Number(v) || 0)), { size: 4 })),
      check("Bias-T", d.bias_tee, (v) => (d.bias_tee = v)),
    );
  } else {
    body.append(
      field("LO offset Hz", input(d.qmx.lo_offset_hz, (v) => (d.qmx.lo_offset_hz = Math.round(Number(v) || 0)), { size: 7, title: "Waterfall centre minus the rig's dial (-12000 for the QMX)" })),
      check("Swap I/Q", d.qmx.iq_swap, (v) => (d.qmx.iq_swap = v)),
    );
    if (d.qmx.pause_service) body.append(Object.assign(document.createElement("span"), { className: "small", textContent: `pauses ${d.qmx.pause_service} (set in the config file)` }));
  }
  body.append(field("FFT", select([["", "default"], ...FFT_SIZES.map((n) => [String(n), String(n)])], d.fft_size ? String(d.fft_size) : "", (v) => {
    d.fft_size = v ? Number(v) : null;
  }), "Waterfall bins; bigger = finer frequency detail"));

  card.append(head, body);
  return card;
}

function devMove(i, by) {
  const l = dev.draft.devices;
  [l[i], l[i + by]] = [l[i + by], l[i]];
  devRender();
}

async function devSave() {
  dev.err.textContent = "";
  $("devsave").disabled = true;
  try {
    const r = await fetch("/api/v1/devices", {
      method: "PUT",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(dev.draft),
    });
    if (!r.ok) {
      dev.err.textContent = (await r.text()) || `save failed (${r.status})`;
      return;
    }
    dev.view = await r.json();
    dev.draft = null;
    dev.dlg.close();
  } catch (e) {
    dev.err.textContent = `save failed: ${e}`;
  } finally {
    $("devsave").disabled = false;
  }
}

// ---- small form helpers
function field(label, control, title) {
  const l = document.createElement("label");
  l.append(label + " ", control);
  if (title) l.title = title;
  return l;
}
function input(value, onchange, attrs = {}) {
  const e = Object.assign(document.createElement("input"), { type: "text", value: String(value), spellcheck: false, ...attrs });
  e.onchange = () => onchange(e.value);
  return e;
}
function mhz(hz, set) {
  const e = input(fmtMHz(hz), (v) => {
    const n = parseFloat(v);
    if (n > 0) set(Math.round(n * 1e6));
    e.value = fmtMHz(Math.round(n * 1e6) || hz);
  }, { size: 11, inputMode: "decimal" });
  return e;
}
function select(options, value, onchange) {
  const e = document.createElement("select");
  e.replaceChildren(...options.map(([v, label]) => new Option(label, v)));
  e.value = value;
  e.onchange = () => onchange(e.value);
  return e;
}
function check(label, on, onchange) {
  const l = document.createElement("label");
  l.className = "check";
  const c = Object.assign(document.createElement("input"), { type: "checkbox", checked: !!on });
  c.onchange = () => onchange(c.checked);
  l.append(c, " " + label);
  return l;
}
function button(text, title, disabled, onclick) {
  return Object.assign(document.createElement("button"), { textContent: text, title, disabled, onclick });
}
