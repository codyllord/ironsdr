# IronSDR desktop client

![The desktop client](../docs/images/desktop.png)

Native client for an IronSDR server. It speaks the same `/api/v1/` WebSocket as the web page, so it
controls the same shared receiver: tuning here moves the radio for every other listener too.

```sh
cargo run --release                       # uses the saved server (localhost:8073 at first)
cargo run --release -- sdr.example:8073   # connect to this one (and remember it)
```

Builds on Linux, Windows and macOS (egui + cpal). On Linux it needs the ALSA headers
(`libasound2-dev` on Debian/Ubuntu); X11 and Wayland are both supported.

## Using it

- **Click** the spectrum or waterfall to tune the VFO (snapped per mode), **double-click** to recentre
  the span there (retunes the device), **wheel** or **←/→** to step, **Shift** for 1/10 steps.
- Click the big frequency to type one: `7.074`, `146.52`, `14074k`, `100100000`. Enter tunes,
  Escape cancels.
- The server password (if it has one) goes in the top bar and is sent as `Authorization: Bearer`.
  Settings, including that password, are saved in plain text in the app's data directory
  (eframe's storage, e.g. `~/.local/share/ironsdr-desktop/` on Linux).
- Audio goes to the default output device. It's buffered about 150 ms behind live; the status bar
  shows the buffer and any underruns.

## Not yet

Recordings list/playback, the Devices editor, the CW decoder and login roles (a view-only password
connects, but its tuning commands are ignored) are web-only for now.

## Debugging

`IRONSDR_DEBUG_INPUT=1` logs every input event except pointer moves to stderr.
`cargo test` covers the wire protocol, frequency parsing and the audio jitter buffer.
