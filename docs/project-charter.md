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
   - Pemegang hak cipta: **username GitHub pemilik proyek** (diisi setelah `gh auth login`).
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

Prasyarat yang belum siap:

- `gh` CLI **belum terpasang** di mesin ini → perlu install + `gh auth login`, atau gunakan PAT + GitHub API.
- Username/akun GitHub pemilik proyek belum dicatat.
- Repo Git lokal belum diinisialisasi (menunggu approval desain).

## Ketersediaan nama

- `rustdroid` di **crates.io**: tersedia (belum dipakai).
- GitHub: belum diverifikasi (rate limit API tanpa autentikasi). Cek ulang setelah `gh auth login`.

## Batasan

- Tidak menyalin kode/aset/logo milik scrcpy; hanya meniru perilaku & protokol. Atribusi tetap wajib karena Apache-2.0 dan penggunaan `scrcpy-server`.
- Nama "rustdroid" dipakai agar tidak menyerupai merek "scrcpy".

## Langkah berikutnya

1. Selesaikan keputusan lingkup: viewer layar saja vs mirror + kontrol + audio.
2. Clone source scrcpy `v5.0.1` ke `D:\references\scrcpy` (di luar folder proyek).
3. Salin `scrcpy-server`, `adb.exe` dari zip v5.0.1 ke `D:\rust-scrcpy\vendor\`.
4. Tulis design doc (`docs/superpowers/specs/`) lalu rencana implementasi.
5. Scaffold proyek + `LICENSE` + `NOTICE`, `git init`, buat repo GitHub, release pertama.
