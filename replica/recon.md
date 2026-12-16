# Recon — scrcpy v5.0.1 → rustdroid

Sumber: source tree `D:\references\scrcpy` @ tag `v5.0.1` (commit `a60891a`), Apache-2.0.
Metode: baca dokumentasi resmi (`doc/*.md`), tabel opsi CLI (`app/src/cli.c`), struktur modul client (`app/src`), dan server (`server/src`). Tidak ada screenshot; ini aplikasi CLI/desktop, bukan app berlayar.

## Lingkup

| Item | Nilai |
|---|---|
| Produk | Alat mirroring + kontrol Android lewat ADB |
| Platform | Desktop Windows x86_64 (target awal) |
| Slice | Seluruh fitur client scrcpy, bukan subset |
| Bentuk | CLI dengan opsi setara scrcpy |
| Ukuran upstream | 16.270 baris C (client) + 11.198 baris Java (server) + 109 opsi CLI |

## Peta kemampuan (pengganti "screen inventory")

| ID | Area | Isi |
|---|---|---|
| C01 | Koneksi | ADB forward/reverse, deteksi serial, `--tcpip`, `--select-usb`, rentang port, tunnel host/port, `--force-adb-forward`, `--kill-adb-on-close` |
| C02 | Server device | Push `scrcpy-server` jar, jalankan via `app_process`, handshake + parameter sesi, cleanup |
| V01 | Video | H.264 / H.265 / AV1, `--max-size`, `--max-fps`, bitrate, `--crop`, codec-options, pilih encoder, `--video-source=display|camera`, `--display-id` |
| V02 | Video pipeline | Demux → decode (HW/SW) → render, packet merger, frame buffer, regulator (frame drop/dup), downsize-on-error |
| A01 | Audio | Opus / AAC / FLAC / raw, `--audio-source`, `--audio-dup`, audio buffer, output buffer, regulator |
| I01 | Kontrol | Protokol kontrol dua arah (inject touch/key/scroll), clipboard sync, file push (drag & drop), `--no-control` |
| I02 | Keyboard | Mode `sdk` / `uhid` / `aou`, `--raw-key-events`, `--no-key-repeat`, `--legacy-paste`, `--prefer-text` |
| I03 | Mouse | Mode `sdk` / `uhid`, hover, `--mouse-bind` (klik kanan/tengah/4/5 → back/home/appswitch), relative mode |
| I04 | Gamepad | UHID gamepad, `--gamepad=uhid|disabled`, mapping SDL gamepad → HID report |
| W01 | Jendela | Ukuran/posisi, fullscreen, always-on-top, borderless, aspect-ratio lock, `--render-fit`, background color, angle, orientasi, mipmaps |
| R01 | Rekaman | `--record`, format (mp4/mkv), orientasi rekaman, `--time-limit`, no-playback, v4l2-sink (Linux) |
| D01 | Kontrol device | `--stay-awake`, `--turn-screen-off`, `--screen-off-timeout`, `--power-off-on-close`, `--no-power-on`, `--display-ime-policy`, `--show-touches`, `--start-app` |
| D02 | Virtual display | `--new-display`, `--flex-display`, `--no-vd-destroy-content`, `--no-vd-system-decorations` |
| D03 | Camera | `--camera-id`, `--camera-size`, `--camera-ar`, `--camera-fps`, `--camera-facing`, `--camera-zoom`, `--camera-torch`, `--camera-high-speed` |
| D04 | OTG | Mode `--otg`: HID langsung via USB, tanpa video/audio |
| U01 | Utilitas | `--list-encoders`, `--list-displays`, `--list-cameras`, `--list-camera-sizes`, `--list-apps`, `--print-fps`, `--verbosity`, `--version`, `--help`, `--pause-on-exit`, `--no-cleanup`, `--no-terminal-title`, `--disable-screensaver` |

## Alur utama

```
F01 Mirror + kontrol (happy path)
    parse CLI → adb start-server → pilih device → adb forward tcp:port → push server jar
    → exec app_process → handshake (device name, codec meta) → 3 socket (video, audio, control)
    → demux loop → decode → render | input event → control msg → device inject
    edge: device tidur, layar mati, encoder gagal, adb putus, resolusi tidak didukung

F02 Audio saja            → handshake tanpa video → decode audio → output device
F03 Rekaman tanpa window  → --no-playback / --no-window → encode ulang ke mp4
F04 Camera                → video-source=camera → stream kamera, tanpa kontrol layar
F05 Virtual display       → new-display → display baru di device, jendela terpisah
F06 OTG                   → mode USB langsung, tanpa ADB video
F07 Clipboard & file      → copy di host → device clipboard, drag file → push
```

## Komponen (modul client yang harus ada di Rust)

`cli` · `options` · `adb` · `server` (push+launch) · `connection`/`tunnel` · `demuxer` · `decoder` · `hwdec` · `frame_buffer` · `video_regulator` · `audio_player` · `audio_regulator` · `controller` · `control_msg` / `device_msg` · `input_manager` · `keyboard_sdk` · `mouse_sdk` · `uhid` (keyboard/mouse/gamepad) · `recorder` · `screen` (window+texture) · `icon` · `file_pusher` · `disconnect` · `util`.

## Protokol (data model yang diinferensi)

| Entitas | Isi | Keyakinan |
|---|---|---|
| Session handshake | versi protokol, nama device, ukuran layar, codec meta video/audio | tinggi (doc/develop.md, `server.c`) |
| Video packet | 12-byte header (pts, size, flags) + payload codec | tinggi (`demuxer.c`) |
| Audio packet | header serupa, codec-specific (opus/aac/flac/raw) | tinggi |
| Control message | type byte + payload (inject key/touch/scroll, clipboard, set screen power, rotate, uhid create/input/destroy) | tinggi (`control_msg.c`) |
| Device message | clipboard, ack, uhid output | tinggi (`device_msg.c`) |
| UHID descriptor | keyboard, mouse, gamepad HID report descriptor | tinggi (`uhid/`) |

## Yang tidak bisa di-clone

| Item | Alasan |
|---|---|
| `scrcpy-server` (sisi Android) | Java, dijalankan via `app_process` di device; membangun ulang butuh Android SDK + dex. **Pakai jar resmi v5.0.1** (Apache-2.0, atribusi di NOTICE). |
| Encoder device (MediaCodec) | Milik Android itu sendiri, tidak bisa diganti. |
| Mode `v4l2-sink` | Khusus Linux; di Windows tidak ada padanannya. |
| SDL/FFmpeg | Bukan milik scrcpy; boleh dipakai ulang sebagai dependency. |

## Ukuran

XL kalau dikerjakan sekaligus: 109 opsi, 6 area besar (video, audio, kontrol, rekaman, kamera/OTG, virtual display), plus FFI codec dan HID. realistis dipecah jadi beberapa milestone; core loop (F01) adalah 40% nilai dan harus jalan lebih dulu.

## Matriks fitur

Lihat `replica/features.csv` (47 baris, prioritas must/should/could, kolom `clone` mulai dari `no`).
