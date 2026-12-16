<p align="center">
  <img src="assets/logo.svg" width="96" alt="rustdroid logo">
</p>

<h1 align="center">rustdroid</h1>

<p align="center">Android screen mirroring and control over ADB, reimplemented in Rust.</p>

> Work in progress. Video (GPU or GDI), mouse/keyboard control, clipboard and
> audio playback are implemented; they still need verification on more
> devices before any latency claim is made.

## Status

| Area | State |
|---|---|
| Connection (adb, server push/launch, tunnel, handshake) | done, verified on a real device |
| Video H.264 decode + latest-frame pipeline | done, verified on a real device |
| Rendering: Direct3D 11 YUV shader, GDI fallback, letterbox | implemented, pending device verification |
| Control: touch, scroll, keyboard, clipboard | implemented, pending device verification |
| Audio: Opus decode + WASAPI playback | implemented, pending device verification |
| Camera, virtual display, recording, OTG, gamepad, file drag-drop | not implemented |

## Requirements

- Windows x86_64 (MSVC toolchain), PowerShell recommended
- `adb` from Android platform-tools (it does **not** need to be in `PATH`;
  pass `--adb D:\adb\adb.exe`)
- An Android device with USB debugging enabled
- `scrcpy-server` jar in `vendor/` (already committed)
- FFmpeg DLLs in `third_party/ffmpeg/bin/` — copy `av*.dll` and
  `swresample-*.dll` from an official scrcpy Windows release folder, see
  [third_party/README.md](third_party/README.md). They are intentionally not
  committed to Git, so a fresh clone has no `third_party/ffmpeg/bin/` yet.

## Usage

```powershell
# If adb is not in PATH (common), point at it explicitly:
cargo run --release -- --adb D:\adb\adb.exe

cargo run --release -- --serial <adb-serial>
cargo run --release -- --max-size 1280 --video-bit-rate 6000000 --max-fps 60
cargo run --release -- --max-fps 30 --no-audio   # weakest machines
cargo run --release -- --no-window --duration 5   # packet stats only
```

The defaults are tuned for low latency on a weak laptop, not for maximum
quality: `--max-size 1024` (a 1080x2400 phone streams at 460x1024),
`--video-bit-rate 4000000`, and `--max-fps 60`. scrcpy-server's own defaults
are full resolution, 8 Mbit/s, and panel refresh rate, which is what makes a
slow PC fall behind and accumulate delay. Pass `--max-size 0 --max-fps 0` for
the old unlimited behaviour. Always run a `--release` build for mirroring.

While running, a stats line prints every 5 seconds, covering that interval
only: presented fps, decoded fps (so a 30 fps source is distinguishable
from a pipeline that cannot keep up), worst frame gap, hitches (>50 ms),
frames dropped at each stage, and decode/convert/present timings
(avg/p95/max). Dropped frames under heavy motion are expected on a
weak laptop; delay that keeps *growing* over time is the failure mode to
report, together with that stats line.

| Flag | Meaning |
|---|---|
| `-s, --serial` | adb serial; required when more than one device is attached |
| `--adb` | path to the `adb` executable |
| `--max-size` | bound the longest video dimension (default 1024, `0` = unlimited) |
| `--video-bit-rate` | video bit rate, bits per second (default 4000000) |
| `--max-fps` | cap the video frame rate (default 60, `0` = unlimited) |
| `--renderer` | `auto` (Direct3D 11, GDI fallback), `gpu`, or `gdi` |
| `--no-vsync` | present without vsync (lower latency, possible tearing) |
| `--raw-keys` | letters/digits as raw Android keycodes instead of Unicode text |
| `--audio-buffer-ms` | target audio queued in the WASAPI device buffer (default 30 ms; lower = less delay, more underrun risk) |
| `--no-audio` | do not open the audio socket |
| `--no-control` | do not open the control socket |
| `--no-window` | decode nothing, print packet statistics only |
| `--port` | fixed local port for the `adb forward` tunnel |
| `--duration` | stop after N seconds |

Close the window to stop the session; the server process and `adb forward`
rule are cleaned up on exit, including when the device disconnects.

## Controls

| Input | Action |
|---|---|
| Left mouse | touch (click, drag, hover) |
| Mouse wheel | scroll at cursor |
| Right mouse | Back |
| Middle mouse | Home |
| Mouse X1 (back button) | App Switch |
| Mouse X2 (forward button) | notification panel |
| Keyboard | typing as Unicode text; arrows/Enter/Backspace/Delete/Tab/Esc (=Back), volume keys as Android keycodes |
| Ctrl+C / Ctrl+X | copy/cut on device, mirrored to the PC clipboard |
| Ctrl+V | paste the PC clipboard on the device |

The picture is letterboxed (aspect ratio preserved) when the window is
resized or the phone rotates; clicks on the black bars are ignored, and a
drag that leaves the picture still ends cleanly.

## Troubleshooting

- **`adb` is not recognized** — adb is not in `PATH`. Use
  `--adb D:\path\to\adb.exe`, and check the device first with
  `D:\path\to\adb.exe devices` (it must say `device`, not `unauthorized`;
  accept the USB-debugging prompt on the phone).
- **FFmpeg DLLs not found** — copy `avcodec-63.dll`, `avutil-61.dll` (and
  the other `av*.dll` / `swresample-*.dll`) from a scrcpy Windows release
  into `third_party\ffmpeg\bin\`, or set `RUSTDROID_FFMPEG_DIR`.
- **Cargo not found in the Git/MSYS2 terminal** — use PowerShell, where the
  MSVC Rust toolchain is on `PATH`.
- **Still laggy** — try `--max-fps 30 --no-audio`, then
  `--renderer gdi` to compare, and `--no-vsync`. Send the 5-second stats
  lines and the exit statistics when reporting it.

## How it works

rustdroid reuses the upstream `scrcpy-server` jar (Apache-2.0) as the
device-side component and speaks the scrcpy v5.0.1 wire protocol: three TCP
sockets over an `adb forward` tunnel (video, audio, control), a 64-byte
device name, codec ids, then 12-byte packet headers. Control messages are
the upstream byte layouts (inject touch/keycode/text/scroll, clipboard),
verified against the v5.0.1 sources and covered by byte-exact unit tests.

Video packets are decoded with FFmpeg (loaded at runtime, no dev package
needed, low-delay requested via `av_opt_set`). The pipeline is three stages
on separate threads — socket+decode, frame preparation, present — connected
by latest-frame-only slots: every packet is decoded (P-frames depend on
their predecessors), but preparation and presentation only ever work on the
newest frame, so a slow stage drops stale frames instead of queueing them.
Rendering uploads the YUV planes to Direct3D 11 textures and converts in a
pixel shader (flip-model swap chain, maximum frame latency 1, vsync-paced);
if D3D11 is unavailable it falls back to CPU scale + YUV->BGRA + GDI blit.
Audio is Opus decoded by the same FFmpeg DLLs into a small ring buffer
(queued latency trimmed to 40 ms, oldest samples dropped, never queued)
and played through WASAPI shared mode, filling the device buffer only up
to a 30 ms target queue instead of keeping it full. Control input runs on its own writer thread with mouse-move
coalescing, so input can never stall video, and touch/key state is released
on focus loss, rotation, and exit.

Not implemented yet: camera source, virtual displays, recording, OTG/HID,
gamepad, and drag-and-drop file transfer.

## License

Licensed under the Apache License, Version 2.0. See [LICENSE](LICENSE) and
[NOTICE](NOTICE).

rustdroid is an independent reimplementation of the
[scrcpy](https://github.com/Genymobile/scrcpy) protocol. scrcpy is developed by
Genymobile and licensed under Apache-2.0.
