<p align="center">
  <img src="assets/logo.svg" width="96" alt="rustdroid logo">
</p>

<h1 align="center">rustdroid</h1>

<p align="center">Android screen mirroring and control over ADB, reimplemented in Rust.</p>

Low-latency Android mirroring and control for weak laptops: a
latest-frame-only pipeline that drops stale frames instead of queueing
them, so delay does not grow over time.

## Highlights

- **Latest-frame pipeline** — socket+decode, frame preparation, and
  present run on separate threads connected by latest-frame-only
  slots. Every packet is decoded, but only the newest frame is
  converted and presented; stale frames are dropped, never queued.
- **GPU rendering with a safety net** — Direct3D 11 uploads YUV
  planes and converts in a pixel shader (flip-model swap chain,
  maximum frame latency 1, vsync-paced); if D3D11 is unavailable or
  the device is lost, it falls back to CPU convert + GDI blit
  automatically.
- **Two input modes** — SDK inject (touch/scroll/keyboard/clipboard)
  by default, or virtual physical HID keyboard/mouse with
  `-K`/`-M` (UHID, like scrcpy), plus `--stay-awake`.
- **Audio** — Opus decode + WASAPI playback with a small target
  queue (default 30 ms) instead of a permanently full device buffer.
- **Share-safe logs by default** — the device serial is masked and
  paths/statistics are hidden unless you pass `--verbose`.
- **Verified on real hardware** — at
  `--max-size 1600 --video-bit-rate 8000000 --max-fps 60 -K -M
  --stay-awake` it stays smooth for games on a ThinkPad T470
  (Core i5-6th-gen U, Intel HD Graphics 520, 8 GB RAM), and it runs
  at 55-59 fps on an old vivo 1820 (Android 8.1, 2 GB RAM).

## Limitations

Honest list, based on real-device testing:

- **Windows only** (x86_64). No Linux/macOS client yet.
- **The release zip is self-contained** (~11 MB): it bundles the
  FFmpeg DLLs, `adb`, and the scrcpy server, so there is nothing
  else to download. Building from source still needs those pieces
  provided locally (see Installation).
- **Invisible Android pointer on some Xiaomi/POCO devices** in
  `-M` (UHID mouse) mode: motion works, but Android stops drawing
  the pointer after an app opens or the display rotates, and only
  a reboot restores it. Same bug with upstream scrcpy
  ([Genymobile/scrcpy#6133](https://github.com/Genymobile/scrcpy/issues/6133));
  it is in the device input stack. The default inject mouse is the
  fallback.
- **Virtual display is experimental** — on the POCO tested, apps
  stay small windowed portrait on a black landscape display (OEM
  freeform policy), same as upstream scrcpy. No server option
  forces fullscreen.
- **Audio can lag or crackle** — very low `--audio-buffer-ms`
  values crackle on busy machines; raise it (e.g. 45) for
  smoothness at some delay cost. `--no-audio` is the lowest-latency
  mode.
- **Not implemented**: camera source, recording, OTG, gamepad,
  drag-and-drop file transfer, and automatic reconnect (a
  disconnect ends the session cleanly with statistics under
  `--verbose`).
- **No proven latency number yet** — it feels at scrcpy level or
  smoother on the hardware above, but a measured end-to-end
  "<50 ms" claim has not been verified, so we do not make it.

## Installation

### From a release (recommended)

One zip, nothing else to download (~11 MB):

1. Download `rustdroid-v<version>-windows-x86_64.zip` from
   [Releases](https://github.com/Putzx-lang/rustdroid/releases) and
   extract the whole folder.
2. Enable USB debugging on the phone, plug it in, and double-click
   `rustdroid.exe` — or run it from a terminal for flags:

```powershell
.\rustdroid.exe
.\rustdroid.exe --max-size 1600 --video-bit-rate 8000000 --max-fps 60 --audio-buffer-ms 45 -K -M --stay-awake
```

The zip already contains everything: `rustdroid.exe`, `adb.exe`
(with its two `AdbWin*.dll` helpers), the FFmpeg DLLs in
`third_party\ffmpeg\bin\`, `vendor\scrcpy-server.jar`, and the
third-party license texts in `licenses\`. Keep the folder
together; the exe finds `adb` and the DLLs next to itself, no
`PATH` setup and no separate downloads. The bundled FFmpeg DLLs
come from the official scrcpy v5.0.1 Windows release and `adb`
from Google's official platform-tools; see
`licenses\THIRD_PARTY_NOTICES.txt` in the zip for versions,
sources, and license texts.

### From source

- Windows x86_64, Rust MSVC toolchain, PowerShell recommended
- `adb` from Android platform-tools (or reuse the `adb.exe` from a
  release zip next to the built exe), USB debugging enabled
- `scrcpy-server` jar in `vendor/` (already committed)
- FFmpeg DLLs (`avcodec-63.dll`, `avutil-61.dll`,
  `swresample-7.dll`) in `third_party/ffmpeg/bin/` or beside the
  exe, e.g. copied from a release zip or an official scrcpy
  Windows release. They are intentionally not committed to Git;
  the release workflow downloads and bundles them at packaging
  time.

```powershell
cargo run --release -- --adb D:\adb\adb.exe
```

## Usage

```powershell
# If adb is not in PATH (common), point at it explicitly:
cargo run --release -- --adb D:\adb\adb.exe

cargo run --release -- --serial <adb-serial>
cargo run --release -- --max-size 1280 --video-bit-rate 6000000 --max-fps 60
cargo run --release -- --max-fps 30 --no-audio   # weakest machines
cargo run --release -- --no-window --duration 5   # packet stats only
# Physical keyboard/mouse (UHID) + stay awake, like scrcpy -K -M --stay-awake:
cargo run --release -- --adb D:\adb\adb.exe --max-size 1600 --video-bit-rate 8000000 --max-fps 60 --audio-buffer-ms 45 -K -M --stay-awake
```

The defaults are tuned for low latency on a weak laptop, not for maximum
quality: `--max-size 1024` (a 1080x2400 phone streams at 460x1024),
`--video-bit-rate 4000000`, and `--max-fps 60`. scrcpy-server's own defaults
are full resolution, 8 Mbit/s, and panel refresh rate, which is what makes a
slow PC fall behind and accumulate delay. Pass `--max-size 0 --max-fps 0` for
the old unlimited behaviour. Always run a `--release` build for mirroring.

Default logs are safe to share: the device serial is masked and
paths and statistics are hidden. With `--verbose`, a stats line
prints every 5 seconds, covering that interval only: presented fps,
decoded fps (so a 30 fps source is distinguishable from a pipeline
that cannot keep up), worst frame gap, hitches (>50 ms), frames
dropped at each stage, and decode/convert/present timings
(avg/p95/max), plus the full serial, adb/server paths, and server
output. Dropped frames under heavy motion are expected on a weak
laptop; delay that keeps *growing* over time is the failure mode to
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
| `-K`, `--keyboard=uhid` | virtual physical HID keyboard (default `--keyboard=sdk` inject) |
| `-M`, `--mouse=uhid` | virtual physical HID mouse, relative motion, real Android pointer (default `--mouse=sdk` inject) |
| `-w`, `--stay-awake` | keep the device awake while plugged in |
| `--new-display[=WxH[/DPI]]` | experimental virtual display, e.g. `--new-display=1920x1080/180` |
| `--start-app <package>` | start an app on connect, e.g. `--start-app=com.android.settings` |
| `--keep-active` | simulate user activity so virtual displays do not sleep |
| `--no-vd-system-decorations` | no system decorations on the virtual display |
| `-v`, `--verbose` | diagnostic logging: full serial, paths, server output, statistics (default logs mask the serial and hide paths/stats) |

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

### UHID physical input (`-K` / `-M`)

Like scrcpy `-K -M`, the PC keyboard/mouse become virtual physical HID
devices on Android (UHID), instead of injected touch/keycode events.
Keyboard keys are sent by physical position (scancode), so Android
applies its own layout; Esc is a real Escape, and right/middle/X1/X2
mouse buttons are real buttons, not Back/Home shortcuts. Ctrl+C/X/V
still bridge the PC clipboard.

Mouse capture: click the picture once to capture (that click is not
sent to Android); the PC cursor hides and motion drives the Android
pointer. **Ctrl+Alt releases capture.** Focus loss (Alt+Tab), capture
loss, and closing the window also release it and un-stick all
buttons/keys. UHID devices are created exactly once per session and
destroyed on clean exit.

Known Xiaomi/POCO issue: with upstream scrcpy, the Android pointer can
disappear after an app (e.g. Minecraft PE) captures it, while motion
still works, recovering only after reboot
([Genymobile/scrcpy#6133](https://github.com/Genymobile/scrcpy/issues/6133)).
That happens with AOA hardware mice too, so it is in the device input
stack, not the report descriptor. rustdroid uses the identical
upstream descriptor, creates the device once, never sends malformed
reports, and destroys it cleanly; if the pointer still vanishes on
your device, exit cleanly (close the window), and if it does not
recover, reboot the phone and use the default SDK inject mode (no
`-M`) as the fallback.


### Virtual display (`--new-display`, experimental)

`--new-display=1920x1080/180` forwards `new_display=1920x1080/180` to
the server (same option upstream scrcpy uses). It is **not** the
default. On the POCO this was developed against, the display and
encoder do work (Settings appears), but the app renders as a small
portrait phone-shaped window in the middle of a black landscape
display, same as upstream scrcpy. That is the OEM window policy:
apps that are not resizeable, or that Xiaomi forces into freeform
windows, do not fill the virtual display, and there is no
scrcpy-server option to force fullscreen (the available knobs are
size/density, `vd_system_decorations`, `keep_active`, `stay_awake`,
and starting an app). Fullscreen on such a device is therefore not
guaranteed; a resizeable landscape app (video player, game, browser)
has a much better chance than Settings.

Without an explicit `--max-size`, the session now follows the
virtual display size (1920x1080 streams at 1920x1080) instead of
being silently capped by the 1024 mirroring default; an explicit
`--max-size` still wins. Upstream docs also note some devices have
no launcher on virtual displays, so the display is simply empty
until an app is started. Best next test, combining all of it:

```powershell
cargo run --release -- --adb D:\adb\adb.exe --new-display=1920x1080/180 --no-vd-system-decorations --keep-active --start-app=com.android.settings -K -M --stay-awake
```

If Settings is still a small portrait window with decorations off,
that confirms the OEM freeform policy rather than decorations or
the encoder; try a resizeable landscape app, and try other
densities (`/240`, `/320`) since density changes how large the app
thinks the display is.

The picture is letterboxed (aspect ratio preserved) when the window is
resized or the phone rotates; clicks on the black bars are ignored, and a
drag that leaves the picture still ends cleanly.

## Troubleshooting

- **`adb` not found** — the release zip bundles `adb.exe` next to
  `rustdroid.exe`; extract the whole zip and keep them together.
  For a source build, install platform-tools or pass
  `--adb D:\path\to\adb.exe`, and check the device first with
  `adb devices` (it must say `device`, not `unauthorized`; accept
  the USB-debugging prompt on the phone).
- **FFmpeg DLLs not found** — the release zip bundles them in
  `third_party\ffmpeg\bin\` next to `rustdroid.exe`; extract the
  whole zip and keep that folder beside the exe. For a source
  build, copy `avcodec-63.dll`, `avutil-61.dll`, and
  `swresample-7.dll` there, or set `RUSTDROID_FFMPEG_DIR`.
- **Cargo not found in the Git/MSYS2 terminal** — use PowerShell, where the
  MSVC Rust toolchain is on `PATH`.
- **Android pointer invisible in `-M` mode** — known Xiaomi/POCO
  input-stack bug (see the UHID section above): motion works but
  Android does not draw the pointer, typically after an app opens
  or the display rotates, and reconnecting does not restore it.
  Close the window cleanly; if the pointer does not come back,
  reboot the phone. The default inject mouse (drop `-M`) is the
  fallback that always shows where you click.
- **Black screen / small windowed app with `--new-display`** — see
  the virtual display section above; drop the flag to mirror the
  physical display.
- **Still laggy** — try `--max-fps 30 --no-audio`, then
  `--renderer gdi` to compare, and `--no-vsync`. Re-run with
  `--verbose` and send the 5-second stats lines and the exit
  statistics when reporting it (check them for your serial/paths
  before sharing).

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

Not implemented yet: camera source, recording, OTG/HID,
gamepad, and drag-and-drop file transfer.

## License

Licensed under the Apache License, Version 2.0. See [LICENSE](LICENSE) and
[NOTICE](NOTICE).

rustdroid is an independent reimplementation of the
[scrcpy](https://github.com/Genymobile/scrcpy) protocol. scrcpy is developed by
Genymobile and licensed under Apache-2.0.
