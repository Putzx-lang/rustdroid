# Rustdroid M2 — Decode video + show a window

Tanggal: 2026-12-16. Lanjutan dari M1 (`2026-12-16-rustdroid-m1-core-connection.md`).

## Tujuan

Membuktikan jalur video lengkap: paket H.264 dari `scrcpy-server` → decoder FFmpeg →
konversi warna → jendela di Windows, tanpa server/client pihak ketiga selain DLL FFmpeg
yang sudah ada di bundle scrcpy.

## Kendala yang mengubah rencana

Rencana awal M2 memakai **SDL3**. Paket `SDL3-devel` tidak bisa diunduh: CDN
`release-assets.githubusercontent.com` tidak terjangkau, SourceForge/gyan.dev reset atau
<1 KB/s, dan kuota jaringan pemilik proyek terbatas. Karena itu jendela dibuat langsung
dengan **Win32 + GDI** (`StretchDIBits`), yang tidak butuh unduhan sama sekali.

Konsekuensi: `swscale` juga tidak tersedia (tidak ada di bundle scrcpy), jadi konversi
YUV → BGRA ditulis sendiri.

## Arsitektur

| Modul | Peran |
|---|---|
| `src/ffi.rs` | Muat `avutil-61.dll` lalu `avcodec-63.dll` lewat `libloading`; bungkus `avcodec_send_packet` / `avcodec_receive_frame`; salin plane keluar dari `AVFrame`. |
| `src/yuv.rs` | Konversi `YUV420P`/`YUVJ420P`/`NV12` → BGRA memakai matriks BT.601 limited-range, sadar `linesize`. |
| `src/win32.rs` | Satu jendela `WS_OVERLAPPEDWINDOW`, `WM_PAINT` → `StretchDIBits` dari frame terakhir; pompa pesan non-blocking. |
| `src/main.rs` | Wiring: handshake → buat window + decoder → loop paket → decode → present. |

Detail penting:

- DLL dimuat dengan `LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS`.
  Tanpa flag ini `avcodec-63.dll` gagal (error 126) karena dependensinya (`avutil-61.dll`,
  `swresync`/dll lain) tidak ada di search path default.
- `AVFrame`/`AVPacket` diakses lewat struct prefix `#[repr(C)]`, bukan bindgen, supaya tidak
  perlu header FFmpeg. Setelah disalin, frame di-`av_frame_unref` agar buffer tidak tertahan.
- `biHeight` negatif pada `BITMAPINFOHEADER` = baris top-down, cocok dengan urutan output
  konversi (baris 0 di atas).
- `--no-window` tetap ada: mode statistik saja, dipakai untuk uji jaringan/protokol tanpa GUI.

## Checklist

- [x] `Cargo.toml`: `libloading 0.8.9`, `windows-sys 0.101.0` (`Win32_Foundation`,
      `Win32_UI_WindowsAndMessaging`, `Win32_Graphics_Gdi`). Semua sudah ada di cache lokal.
- [x] `src/yuv.rs` + 4 unit test (hitam Y=16, putih Y=235, padding `linesize`, BT.601 merah).
- [x] `src/ffi.rs`: loader + decoder + `DecodedFrame::to_bgra`.
- [x] `src/win32.rs`: window, `WM_PAINT`, `WM_SIZE`, `WM_DESTROY`, pompa pesan.
- [x] `src/main.rs`: buat window/decoder setelah handshake, decode per paket, hitung
      `frames decoded`, tutup rapi saat jendela ditutup.
- [x] `ffi` smoke test: decoder terbuka dari DLL lokal; input sampah tidak crash
      (FFmpeg melaporkan `No start code is found`).
- [ ] Uji device nyata: jendela menampilkan layar HP, `frames decoded` naik, tutup jendela
      → proses dan `adb forward` bersih. **Tertunda: belum ada device terhubung.**
- [ ] Regresi M1: `--max-size 1024` tetap memberi `session 460x1024` dengan window aktif.

## Perintah uji

```
cargo build --offline
cargo test --offline            # 24 test
cargo run --offline -- --duration 20            # jendela + statistik
cargo run --offline -- --duration 5 --no-window # statistik saja
```

`--duration` berhenti sendiri; kalau jendela ditutup lebih dulu, proses ikut berhenti
dan `Guard` mematikan server + menghapus `adb forward`.

## Risiko yang sudah dipetakan

- **Format piksel lain** (mis. `YUV444P`, 10-bit) belum didukung — decoder akan melaporkan
  `unsupported decoded pixel format`; encoder Android default 4:2:0 jadi aman untuk sekarang.
- **Resolusi/rotasi berubah** saat runtime: `Header::Session` mengubah `stats`, tetapi ukuran
  jendela belum menyesuaikan aspek. Ditangani di M3.
- **Latensi**: baca paket memblokir, jadi pompa pesan hanya jalan saat ada frame. Layar diam
  membuat jendela sesaat tidak responsif; perbaikan menyusul bersama jalur kontrol.
