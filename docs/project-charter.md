# Rustdroid — Project Charter

Catatan keputusan proyek. Dibuat 2026-12-16.

## Identitas

| Item | Nilai |
|---|---|
| Nama proyek | **rustdroid** |
| Tujuan | Implementasi ulang scrcpy (mirroring + kontrol Android via adb) dalam Rust |
| Upstream acuan | [Genymobile/scrcpy](https://github.com/Genymobile/scrcpy), tag `v5.0.1` |
| Bahasa | Rust (toolchain MSVC 1.100.1) |
| Platform target awal | Windows x86_64 |

## Logo

- Sumber sementara: `.AssetSementara/logo.svg`
- Deskripsi: huruf "R" garis tebal oranye `#F97316`, titik biru `#38BDF8` di ujung atas, `viewBox 0 0 128 128`.
- Status: **sementara**. Saat scaffolding, salin ke `assets/logo.svg` sebagai jalur final; folder `.AssetSementara` tidak dipakai oleh build/release dan tidak di-commit sebagai aset resmi.

## Lisensi & atribusi

Wajib, tidak boleh ditinggal:

1. **LICENSE — Apache License 2.0**
   - File `LICENSE` di root repo, teks Apache-2.0 penuh.
   - Pemegang hak cipta: **Putzx-lang** (username GitHub).
   - `LICENSE` berisi teks Apache-2.0 kanonik (verbatim dari apache.org); baris hak cipta ada di `NOTICE`.
   - Semua file sumber membawa header/atribusi yang sesuai bila memuat kode pihak ketiga.

2. **NOTICE — wajib ada**
   - File `NOTICE` di root repo.
   - Wajib mengatribusi **Genymobile / scrcpy** (Apache-2.0) karena proyek ini meniru protokol dan berpotensi memuat/mendistribusikan `scrcpy-server` serta turunan kode/dokumen upstream.
   - Bila `vendor/scrcpy-server` (jar Android) ikut di-redistribusi: sertakan salinan `LICENSE` + `NOTICE` scrcpy di `vendor/`, dan sebutkan perubahan bila ada (pasal 4 Apache-2.0).
   - Alternatif yang lebih ringan: unduh `scrcpy-server` saat build/runtime, jangan di-commit.
   - Daftar dependensi Rust (crates) dan lisensinya dicantumkan di NOTICE atau `licenses/` saat rilis pertama.

## Repository, publish, release

Izin diberikan pemilik proyek (2026-12-16) untuk:

- Membuat **repository GitHub baru khusus proyek ini**.
- Mempublikasikan proyek (public).
- Membuat **release** (tag + binary artifact).

Prasyarat yang sudah siap:

- `gh` CLI v2.107.0 terpasang di `%LOCALAPPDATA%\Programs\gh\bin` (sudah masuk PATH user).
- Login GitHub aktif sebagai **Putzx-lang** (token di keyring, scope: `gist`, `read:org`, `repo`).
- Git identity: `Putzx-lang <riski5525368@gmail.com>`.

Status repo (2026-12-16):

- Repo lokal: `D:\rust-scrcpy`, branch `main`, root commit `202a167`.
- Repo GitHub: https://github.com/Putzx-lang/rustdroid — **PRIVATE**.
- Isi commit pertama: `LICENSE`, `NOTICE`, `README.md`, `.gitignore`, `assets/logo.svg`, `docs/project-charter.md`.
- `.opencode/` dan `.AssetSementara/` di-gitignore.

Urutan publish: repo **private dulu** → release pertama → baru dijadikan **public**.

Catatan: token belum punya scope `workflow`. Perlu `gh auth refresh -s workflow` kalau nanti memakai GitHub Actions.

## Ketersediaan nama

- `rustdroid` di **crates.io**: tersedia (belum dipakai). Belum diklaim.
- GitHub: `Putzx-lang/rustdroid` kini dipakai proyek ini (private).

## Langkah berikutnya

1. Selesaikan keputusan lingkup: viewer layar saja vs mirror + kontrol + audio.
2. Clone source scrcpy `v5.0.1` ke `D:\references\scrcpy` (di luar folder proyek).
3. Salin `scrcpy-server`, `adb.exe` dari zip v5.0.1 ke `D:\rust-scrcpy\vendor\`.
4. Tulis design doc (`docs/superpowers/specs/`) lalu rencana implementasi.
5. Scaffold crate Rust, release pertama, lalu ubah repo jadi public.

## Status implementasi

- **M1 selesai & teruji (2026-12-16):** crate Rust, CLI, discovery adb, push + launch `scrcpy-server` v5.0.1, tunnel `adb forward`, handshake (dummy byte, device name 64B, codec id), framing paket 12B + session packet, drain audio, 18 unit test hijau.
- **Hasil uji device nyata** (POCO 2409FPCC4G, Android 16): `video h264`, `audio opus`, `session 1080x2400`, 24 paket video / 0,62 MiB dalam 6 detik, cleanup bersih (tidak ada `adb forward` atau proses server tersisa). `--max-size 1024` menghasilkan `session 460x1024`.
- **M2 (berikutnya):** decode video (FFmpeg) + render window (SDL3), lalu kontrol.
- Rencana detail: `docs/superpowers/plans/2026-12-16-rustdroid-m1-core-connection.md`.


## Batasan

- Tidak menyalin kode/aset/logo milik scrcpy; hanya meniru perilaku & protokol. Atribusi tetap wajib karena Apache-2.0 dan penggunaan `scrcpy-server`.
- Nama "rustdroid" dipakai agar tidak menyerupai merek "scrcpy".

## Langkah berikutnya

1. Selesaikan keputusan lingkup: viewer layar saja vs mirror + kontrol + audio.
2. Clone source scrcpy `v5.0.1` ke `D:\references\scrcpy` (di luar folder proyek).
3. Salin `scrcpy-server`, `adb.exe` dari zip v5.0.1 ke `D:\rust-scrcpy\vendor\`.
4. Tulis design doc (`docs/superpowers/specs/`) lalu rencana implementasi.
5. Scaffold proyek + `LICENSE` + `NOTICE`, `git init`, buat repo GitHub, release pertama.
