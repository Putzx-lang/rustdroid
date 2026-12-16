<p align="center">
  <img src="assets/logo.svg" width="96" alt="rustdroid logo">
</p>

<h1 align="center">rustdroid</h1>

<p align="center">Android screen mirroring and control over ADB, reimplemented in Rust.</p>

> Work in progress. Nothing usable yet — this repository currently holds the
> project charter, license, and attribution only.

## Status

Early development. The design and implementation plan are being written.

## Requirements (planned)

- Windows x86_64 (MSVC toolchain)
- `adb` from Android platform-tools
- An Android device with USB debugging enabled

## License

Licensed under the Apache License, Version 2.0. See [LICENSE](LICENSE) and
[NOTICE](NOTICE).

rustdroid is an independent reimplementation of the
[scrcpy](https://github.com/Genymobile/scrcpy) protocol. scrcpy is developed by
Genymobile and licensed under Apache-2.0.
