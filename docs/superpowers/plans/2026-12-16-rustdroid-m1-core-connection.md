# Rustdroid M1 — Core Connection & Video Stream

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** CLI Rust yang benar-benar bisa menyambung ke device, menjalankan `scrcpy-server` v5.0.1, dan membaca stream video mentah dengan protokol yang sama persis.

**Architecture:** Satu crate binary. Modul `cli` (parsing), `adb` (proses adb), `server` (push+launch+tunnel), `protocol` (framing stream). Tanpa async; satu thread reader video. Decode/render masuk M2.

**Tech Stack:** Rust 1.100 MSVC, `clap` (derive), `anyhow`. Tanpa dependency C di M1.

**Spec:** `replica/recon.md` + sumber `D:\references\scrcpy` @ `v5.0.1`.

## Global Constraints

- Protokol harus cocok dengan `scrcpy-server` v5.0.1 yang ada di `vendor/scrcpy-server.jar`; versi server dikirim sebagai argumen pertama (`5.0.1`).
- Handshake: socket pertama (video → audio → control) membawa 1 dummy byte (mode forward), lalu device name 64 byte NUL-terminated.
- Header paket 12 byte big-endian; MSB byte 0 = 1 berarti session packet (width/height), selain itu media packet (`pts_flags` u64, `size` u32).
- Flag: `CONFIG = 1<<62`, `KEY_FRAME = 1<<61`, `PTS_MASK = KEY_FRAME - 1`.
- Codec id: ASCII 4 byte (`h264`, `h265`, `av1`, `vp8`, `vp9`, `opus`, `aac`, `flac`, `raw`).
- Nama socket: `scrcpy_%08x` dari `scid`, atau `scrcpy` bila scid = -1.
- Jangan menyalin kode C/Java upstream; hanya perilaku dan layout byte.
- Semua kode baru `#![forbid(unsafe_code)]`.

## Review Focus

- Device tanpa izin USB debugging → harus gagal dengan pesan jelas, bukan hang.
- Lebih dari satu device terpasang → harus menolak dengan daftar serial, bukan memilih acak.
- Server mati sebelum handshake → reader harus timeout/EOF dan keluar, bukan menggantung.
- Paket dengan `size = 0` → dianggap error protokol.
- Nama device 64 byte tanpa NUL → tetap harus dipotong aman.

---

### Task 1: Scaffold + CLI

**Files:**
- Create: `Cargo.toml`, `src/main.rs`, `src/cli.rs`
- Test: inline `#[cfg(test)]` di `src/cli.rs`

**Interfaces:**
- Produces: `struct Args { serial: Option<String>, max_size: Option<u16>, video_bit_rate: Option<u32>, no_audio: bool, no_control: bool, port: Option<u16>, duration: Option<u64> }`

- [ ] Tulis test `parses_serial_and_limits` (assert `--serial X --max-size 1024` → field terisi).
- [ ] Jalankan `cargo test` — gagal karena belum ada.
- [ ] Implementasikan `Args` dengan `clap::Parser`.
- [ ] `cargo test` — lulus.
- [ ] Commit.

### Task 2: ADB discovery & device selection

**Files:** Create `src/adb.rs`

**Interfaces:**
- Produces: `Adb::locate(explicit: Option<&Path>) -> Result<Adb>`, `Adb::devices(&self) -> Result<Vec<Device>>`, `Adb::pick_device(&self, serial: Option<&str>) -> Result<String>`, `struct Device { serial: String, state: String }`

- [ ] Test `parses_adb_devices` dari sample output `adb devices -l`.
- [ ] Test `rejects_when_multiple_devices_without_serial`.
- [ ] Implementasi: cari `adb` di `--adb`, PATH, `D:\adb`, `%LOCALAPPDATA%\Android\Sdk\platform-tools`.
- [ ] `cargo test` — lulus. Commit.

### Task 3: Server launch + forward tunnel

**Files:** Create `src/server.rs`

**Interfaces:**
- Consumes: `Args`, `Adb`.
- Produces: `ServerCommand::build(args, scid) -> Vec<String>` (pure), `Server::start(&self) -> Result<Started>` dengan `Started { child: Child, local_port: u16, scid: u32 }`.

- [ ] Test `builds_app_process_command` (assert urutan `CLASSPATH=... app_process / com.genymobile.scrcpy.Server 5.0.1 scid=... tunnel_forward=true ...`).
- [ ] Test `generates_socket_name` (`scid=0x1234abcd` → `scrcpy_1234abcd`).
- [ ] Implementasi push jar ke `/data/local/tmp/scrcpy-server.jar`, `adb forward tcp:PORT localabstract:...`, `adb shell CLASSPATH=... app_process ...`.
- [ ] `cargo test` — lulus. Commit.

### Task 4: Handshake reader

**Files:** Create `src/protocol.rs`

**Interfaces:**
- Produces: `read_dummy(&mut impl Read) -> Result<()>`, `read_device_name(&mut impl Read) -> Result<String>`, `read_codec_id(&mut impl Read) -> Result<Codec>`, `enum Codec { H264, H265, Av1, Vp8, Vp9, Opus, Aac, Flac, Raw, Unknown(u32) }`

- [ ] Test `reads_64_byte_device_name_without_nul`.
- [ ] Test `maps_codec_ids` (`0x68323634` → `H264`).
- [ ] Implementasi + `read_exact` dengan pesan error jelas.
- [ ] `cargo test` — lulus. Commit.

### Task 5: Packet framing + session packet

**Files:** Modify `src/protocol.rs`

**Interfaces:**
- Produces: `parse_header(&[u8; 12]) -> Result<Header>`, `enum Header { Session { width: u32, height: u32, client_resized: bool }, Media { pts: Option<u64>, key_frame: bool, config: bool, size: u32 } }`

- [ ] Test session packet `[0x80,0,0,1, 0,0,4,56, 0,0,7,128]` → `Session { width: 1080, height: 1920, client_resized: true }`.
- [ ] Test media packet dengan `KEY_FRAME` → `pts` ter-mask, `key_frame = true`.
- [ ] Test `size = 0` → error.
- [ ] Implementasi parser big-endian.
- [ ] `cargo test` — lulus. Commit.

### Task 6: Wire main + vendor asset

**Files:** Modify `src/main.rs`, `Cargo.toml`, `.gitignore`; Add `vendor/scrcpy-server.jar`, `vendor/LICENSE.scrcpy.txt`

- [ ] `main` menjalankan: locate adb → pick device → start server → connect socket → dummy → device name → codec id → loop header/payload, cetak statistik tiap 1 detik, berhenti setelah `--duration` detik.
- [ ] Cleanup: hapus `adb forward` dan kill child di semua jalur keluar.
- [ ] `cargo build` + `cargo test` hijau.
- [ ] Jalankan ke device nyata (`cargo run -- --duration 5`), catat hasil.
- [ ] Commit.

## Self-Review

- Spec coverage: M1 sengaja hanya F01 bagian koneksi+video-read. Decode, audio, kontrol, rekaman = M2+.
- Risiko utama: mode tunnel. M1 memakai `adb forward` (tunnel_forward=true) karena paling sederhana dan bisa diuji tanpa listener host; reverse menyusul.
- Belum diuji end-to-end karena belum ada device terpasang — harus diuji sebelum M1 dinyatakan selesai.
