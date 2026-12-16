<p align="center">
  <img src="assets/logo.svg" width="96" alt="rustdroid logo">
</p>

<h1 align="center">rustdroid</h1>

<p align="center">Android screen mirroring and control over ADB, reimplemented in Rust.</p>

> Work in progress. The connection, video decode, and window are in place; input control
> and audio playback are not implemented yet.

## Status

| Milestone | State |
|---|---|
| M1 — adb discovery, `scrcpy-server` push + launch, tunnel, handshake, packet framing | done, verified on a real device |
| M2 — H.264 decode (FFmpeg) + Win32 window | implemented, pending device verification |
| M3 — input control (touch, keyboard, mouse) | not started |
| M4 — audio playback | not started |

## Requirements

- Windows x86_64 (MSVC toolchain)
- `adb` from Android platform-tools
- An Android device with USB debugging enabled
- `scrcpy-server` jar in `vendor/` (already committed)
- FFmpeg DLLs in `third_party/ffmpeg/bin/` — see [third_party/README.md](third_party/README.md)

## Usage

```powershell
cargo run --release -- --serial <adb-serial>
cargo run --release -- --max-size 1280 --video-bit-rate 6000000 --max-fps 60
cargo run --release -- --no-window --duration 5   # packet stats only
```

The defaults are tuned for low latency on a weak laptop, not for maximum
quality: `--max-size 1024` (a 1080x2400 phone streams at 460x1024),
`--video-bit-rate 4000000`, and `--max-fps 60`. scrcpy-server's own defaults
are full resolution, 8 Mbit/s, and panel refresh rate, which is what makes a
slow PC fall behind and accumulate delay. Pass `--max-size 0 --max-fps 0` for
the old unlimited behaviour, or `--max-fps 30 --no-audio` if the machine
still cannot keep up. Always run a `--release` build for mirroring; a debug
build's YUV conversion alone can cost a frame interval.

| Flag | Meaning |
|---|---|
| `-s, --serial` | adb serial; required when more than one device is attached |
| `--adb` | path to the `adb` executable |
| `--max-size` | bound the longest video dimension (default 1024, `0` = unlimited) |
| `--video-bit-rate` | video bit rate, bits per second (default 4000000) |
| `--max-fps` | cap the video frame rate (default 60, `0` = unlimited) |
| `--no-audio` | do not open the audio socket |
| `--no-control` | do not open the control socket |
| `--no-window` | decode nothing, print packet statistics only |
| `--port` | fixed local port for the `adb forward` tunnel |
| `--duration` | stop after N seconds |

Close the window to stop the session; the server process and `adb forward` rule are
cleaned up on exit.

## How it works

rustdroid reuses the upstream `scrcpy-server` jar (Apache-2.0) as the device-side
component and speaks the scrcpy v5.0.1 wire protocol: three TCP sockets over an
`adb forward` tunnel, a 64-byte device name, a codec id, then 12-byte packet headers.
Video packets are decoded with FFmpeg (loaded at runtime, no dev package needed,
with `AV_CODEC_FLAG_LOW_DELAY` requested via `av_opt_set`), converted from
YUV420P/NV12 to BGRA in Rust, and blitted with Win32 GDI. The pipeline is
three stages on separate threads — socket+decode, scale+convert, present —
connected by latest-frame-only slots: every packet is decoded (P-frames depend
on their predecessors), but conversion and presentation only ever work on the
newest frame, so a slow stage drops stale frames instead of queueing them and
letting latency grow. The exit statistics report how many frames were dropped
at each stage; a healthy session on a weak laptop drops some frames under
motion but never falls progressively behind.

## License

Licensed under the Apache License, Version 2.0. See [LICENSE](LICENSE) and
[NOTICE](NOTICE).

rustdroid is an independent reimplementation of the
[scrcpy](https://github.com/Genymobile/scrcpy) protocol. scrcpy is developed by
Genymobile and licensed under Apache-2.0.
