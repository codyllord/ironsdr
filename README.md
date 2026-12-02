# IronSDR

[![CI](https://github.com/codyllord/ironsdr/actions/workflows/ci.yml/badge.svg)](https://github.com/codyllord/ironsdr/actions/workflows/ci.yml)

A software-defined radio receiver in Rust that you use from a browser. Plug an RTL-SDR dongle (or a
QRP Labs QMX) into a Raspberry Pi, run one binary, and tune it from any phone or laptop on your
network.

![Broadcast FM on an RTL-SDR: spectrum, waterfall and the VFO passband](docs/images/web.png)

Features:
- Live spectrum and waterfall; click to tune, wheel or arrow keys to step
- WFM, NFM, AM, USB, LSB and CW demodulation, with the audio played in the browser
- On-screen Morse decoder in CW mode
- Recording with a 30 s pre-roll: hit record and you get the half minute before it too. Audio as
  WAV, I/Q as [SigMF](https://sigmf.org)
- Device discovery and a Devices screen that writes the config for you
- Optional login with full-control and view-only passwords
- A versioned HTTP/WebSocket API, plus a native desktop client ([`desktop/`](desktop/)) that uses it
- One self-contained binary: the web UI is built in, and there's no librtlsdr or other C SDR library

Sources:
- **RTL-SDR dongles** via [`rtl-sdr-rs`](https://crates.io/crates/rtl-sdr-rs) (pure Rust over USB),
  including direct sampling for HF on the RTL-SDR Blog v3.
- **QRP Labs QMX/QMX+** in IQ mode: its USB sound card carries the I/Q, tuning goes over CAT with a
  receive-only command whitelist (the transmitter can't be keyed from IronSDR). The rig's dial and
  gain are put back when you switch away.

Status: early, but in daily use on a Raspberry Pi 4. Linux only (it uses ALSA and Linux serial and
USB access); CI builds on x86_64 and aarch64.

> **No password is set by default.** Anyone who can reach port 8073 can tune the radio, record,
> delete recordings and change the device list. Set `[auth]` in the config before exposing it
> beyond a network you trust, and put a TLS reverse proxy in front if it leaves your LAN.

## Run it

Needs a recent stable Rust (install with [rustup](https://rustup.rs)) and the ALSA headers
(`sudo apt install libasound2-dev pkg-config` on Debian, Ubuntu and Raspberry Pi OS).

```sh
cargo build --release
./target/release/ironsdr --list-devices   # what's plugged in, plus config entries for it
./target/release/ironsdr                  # no config.toml yet? it uses whatever it finds
```

Then open `http://<host>:8073`. **⚙ Devices** in the page shows the connected radios, lets you add,
name, reorder and set starting frequencies for them, and saves `config.toml` (only `default_device` and the
`[[devices]]` tables are rewritten; the rest of the file and its comments are kept). The new list applies
immediately. Everything else (listen address, recording, a QMX's `pause_service`) is set in the file; see
`config.example.toml`. `ironsdr.service.example` is a systemd unit to start from.

**RTL-SDR on Linux:** the kernel's DVB-T driver grabs the dongle first, so blacklist it and give your
user USB access:

```sh
echo -e 'blacklist dvb_usb_rtl28xxu\nblacklist rtl2832\nblacklist rtl2830' | sudo tee /etc/modprobe.d/blacklist-rtlsdr-dvb.conf
echo 'SUBSYSTEM=="usb", ATTRS{idVendor}=="0bda", ATTRS{idProduct}=="2838", GROUP="plugdev", MODE="0660"' | sudo tee /etc/udev/rules.d/98-rtlsdr.rules
sudo udevadm control --reload && sudo rmmod dvb_usb_rtl28xxu 2>/dev/null; true
```

With several dongles, give each a unique serial (`rtl_eeprom -d N -s name`) or use `index` in the config.

**QMX:** the user needs the `dialout` (CAT port) and `audio` groups. If another program normally
owns the rig, `pause_service` stops that systemd unit while IronSDR has it; that needs a sudoers rule
such as `sdr ALL=(root) NOPASSWD: /usr/bin/systemctl stop my-ft8-decoder, /usr/bin/systemctl start my-ft8-decoder`.

## Notes

- One shared receiver: every browser sees and controls the same tuning.
- **Login is optional** (`[auth]` in the config). Without a password anyone who can reach the port
  controls the radio. With one, you can add a view-only password and/or let visitors watch and
  listen without logging in (`anonymous = "view"`). Sessions are signed cookies (30 days, survive
  restarts; changing a password logs everyone out). Scripts send `Authorization: Bearer <password>`.
  Plain HTTP sends the password in the clear, so use a TLS reverse proxy beyond your LAN.
- The web UI is built into the binary; `static_dir` serves it from disk instead while you edit it.
- The page is plain HTTP, so audio uses scheduled `AudioBuffer`s rather than an AudioWorklet (worklets
  need a secure context).
- `cargo test` runs synthetic signals through every demod mode; `node cw-test.js` is the Morse
  decoder's regression run.

## API (v1)

The web page uses the same API as the native client in `desktop/` (see its README).

- `GET /api/v1/state`: radio state JSON
- `POST /api/v1/control`: one command, e.g. `{"cmd":"tune","hz":100100000}`. Commands:
  `device{serial}`, `tune{hz}`, `vfo{hz}`, `mode{mode}`, `bandwidth{hz}`, `squelch{db|null}`,
  `gain{db|null}`, `sample_rate{hz}`, `ppm{ppm}`, `direct_sampling{mode:off|i|q}`, `bias_tee{on}`,
  `record_start{raw}`, `record_stop`, `clip{raw}`
- `GET /api/v1/ws`: text frames carry state JSON; binary frames carry the waterfall (`SPEC` v1, see
  `src/spectrum.rs`) and 48 kHz i16 audio with channel level and squelch state (`AUDI` v1, `src/radio.rs`).
  The client sends commands as text, plus `{"cmd":"audio","on":true}` to start its own audio.
- `GET /api/v1/recordings`, `DELETE /api/v1/recordings/{name}`, files at `/recordings/{name}/{file}`
- `GET/PUT /api/v1/devices`: configured devices + detected hardware; save a new device list
- `GET /api/v1/auth` (enabled, your role), `POST /api/v1/login {password}`, `POST /api/v1/logout`.
  Watching (state, WebSocket, recordings) needs the `view` role; anything that changes something needs `control`.

## Recording

Rolling pre-roll buffers (audio + channel I/Q, plus optional full-span raw I/Q). **● Rec** records from
the start of the pre-roll until you stop it; **⤓ Last 30 s** saves the pre-roll instantly. Each
recording is a folder holding `audio.wav` (48 kHz mono), `channel.sigmf-*` (ci16_le at the IF rate;
retunes become capture segments), optionally `raw.sigmf-*` (cu8 for RTL, ci32_le for the QMX) and
`info.json`. Changing mode, bandwidth, sample rate or device ends a recording. The oldest recordings
are deleted past `max_disk_mb` (only folders IronSDR wrote, i.e. holding an `info.json`). Stopping
IronSDR finishes a recording in progress; one cut off by a crash is recovered on the next start.

## Desktop client

[`desktop/`](desktop/) is a native client (egui) for Linux, macOS and Windows. It talks the same API
as the web page, so it controls the same shared receiver. See [its README](desktop/README.md).

![The desktop client on the same broadcast FM station](docs/images/desktop.png)

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option.
The `rtl-sdr-rs` dependency is MPL-2.0.
