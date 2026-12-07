# HASIL — SelenCode v0.5.77 (Panel Perubahan Berkas Ringkas, Sheet/Drawer Moonlit Tidak Memenuhi Layar, Diff & Pemulihan Per Run)

- **Versi target:** `v0.5.77`
- **Jumlah butir:** 9
- **Pembagian kerja (2026-11-27):** Pengembang menyelesaikan Analisis Fase 0 (inventarisasi `RunSnapshot.written_files`, `file_checkpoints`, `UndoStack`, serta adaptasi pola snapshot bayangan Hermes `tools/checkpoint_manager.py`), mengimplementasikan lapisan data perubahan per run + diff + pemulihan byte-identik, API Web + panel ringkas Moonlit di Selen Web (bottom-sheet <= 68dvh di HP / side-drawer <= 420px di desktop), ringkasan CLI + `/diff`, dan ringkasan teks polos Telegram, menjalankan `cargo test` penuh via CI, merilis `v0.5.77`, dan menandai seluruh kriteria penerimaan live sebagai **pengukuran penerimaan oleh Muse**.

## Bab 1 — Analisis Fase 0 (Keadaan Sebelumnya & Adaptasi Hermes `checkpoint_manager.py`)

### 1. Audit `RunSnapshot.written_files` & Snapshot Isi-Sebelum di SelenCode (`v0.5.76`)
- **`RunSnapshot.written_files` (`src/web/server.rs:232, 3996–4008`):** hanya menyimpan `Vec<String>` nama jalur yang dipetik dari ringkasan event tool `write_file`, `edit_file`, dan `lsp_rename`. Tidak menyimpan status (`baru`/`diubah`/`dihapus`), ukuran, statistik baris `+N −M`, isi sebelum, maupun aksi berkas yang terjadi lewat `run_shell` (seperti penghapusan berkas `rm` atau generator skrip).
- **`UndoStack` (`src/tools/undo.rs`):** menyimpan `FileSnapshot { path, rel, before, after }` di RAM (maks 200 entri / 32 MB), hanya diumpan oleh `write_file`/`edit_file`/`lsp_rename` dan hilang saat proses ditutup.
- **`file_checkpoints` di SQLite (`src/store.rs:572–582, 2000–2150`):** sudah menyimpan isi sebelum (`prev_content BLOB`) per `(session_id, turn_id, path)` untuk `/undo` (retensi 40 giliran per sesi, batas 2 MB per berkas), namun:
  1. Terkunci pada `turn_id` sesi, bukan `run_id` Web UI yang stabil untuk navigasi panel per run.
  2. Tidak mencatat `after_content`, status `deleted`, statistik `+N −M`, maupun berkas yang dihapus/dibuat lewat `run_shell` (Selen tidak memiliki tool `delete_file` terpisah sehingga penghapusan berkas terjadi lewat shell).

### 2. Adaptasi Pola Hermes `tools/checkpoint_manager.py` di SelenCode (`v0.5.77`)
- Hermes menggunakan *shadow snapshot* terpusat (`~/.hermes/checkpoints/store/`) yang menangkap keadaan folder proyek sebelum aksi modifikasi tanpa pernah menyentuh `.git` proyek pengguna.
- Di SelenCode (`src/run_changes.rs`), prinsip yang sama diadaptasi secara native di Rust (nol dependensi binary `git`, aman lintas Linux/Termux/Windows):
  - **`PreRunSnapshot::capture(&ctx.cwd)`** mengambil snapshot bayangan ringan seluruh berkas proyek di awal setiap giliran `Execute` (melewati direktori derau `.git`, `node_modules`, `target`, `.next`, `.svelte-kit`, `__pycache__`, `.venv`, `.selencode`, berkas `selen.db*`, symlink, dan berkas rahasia via `is_secret_file`; jaring pengaman patologi maks `6.000` berkas & `48 MB` RAM per run aktif).
  - **`PreRunSnapshot::diff_against_disk(...)`** di akhir giliran membandingkan keadaan disk sesudah vs sebelum byte-per-byte (dilengkapi sentuhan awal dari `UndoStack::first_before_snapshots_since` agar berkas di luar filter default tetap tertangkap), mendeteksi berkas **baru (`added`)**, **diubah (`modified`)**, **dihapus (`deleted`)**, dan **biner** (NUL byte / non-UTF-8 tanpa diff teks), serta menghitung `+N −M` dan unified diff standar via `similar::TextDiff::from_lines`.
  - **Kebijakan retensi penyimpanan (`src/store.rs`):** mengikuti disiplin `file_checkpoints` yang sudah berlaku — maksimum **`40` run perubahan terbaru per sesi** (`MAX_RUN_CHANGES_PER_SESSION = 40`), maksimum **`2 MB` konten blob per berkas** (`MAX_CHANGE_SNAPSHOT_BYTES = 2 * 1024 * 1024`), serta pembersihan kaskade otomatis saat sesi dihapus (`delete_session`).

---

## Ringkasan Vonis Per Butir

- Butir 1 — LULUS: Lapisan data per run (`src/run_changes.rs`, tabel SQLite `run_changes` & `run_change_files` di `src/store.rs`, terhubung otomatis di `src/agent/loop.rs`) mencatat jalur relatif, status (`added`/`modified`/`deleted`), hitungan `+N −M`, deteksi biner (status + ukuran tanpa diff teks), dan snapshot isi sebelum + sesudah untuk diff & pemulihan byte-identik.
- Butir 2 — LULUS: Kebijakan retensi aktif secara atomik di `Store::save_run_changes` (maks 40 run per sesi, batas blob 2 MB/berkas, kaskade hapus saat sesi dihapus) sehingga basis data tidak tumbuh tanpa batas.
- Butir 3 — LULUS: Selen Web (`assets/web/selen-changes.js`, `assets/web/selen-changes.css`, terkemas ke `assets/webui-spa.bin` via `scripts/pack_webui_changes.py`) menampilkan panel **tertutup secara bawaan** berupa satu baris ringkasan ringkas di atas komposer (`N berkas berubah · +X −Y`), menjaga percakapan tetap utuh terlihat.
- Butir 4 — LULUS: Ketukan pada baris ringkasan membuka lembar geser Moonlit yang hanya menutupi sebagian layar — pola **bottom-sheet** `max-height: min(68dvh, 560px)` pada HP (`<768px`, menyisakan chat terlihat di atasnya) dan **side-drawer kanan** `width: min(420px, 90vw)` pada layar lebar (`>=768px`) — dengan daftar berkas bergulir, jalur terpotong rapi, lencana status, dan chip `+N −M`.
- Butir 5 — LULUS: Ketukan pada satu berkas membuka unified diff dua warna (`var(--ok)` / `var(--danger)`) **di dalam lembar yang sama** (tumpukan navigasi dengan tombol `← Daftar` / `← Kembali`, bukan halaman baru / layar penuh), serta tampilan bersih untuk berkas biner.
- Butir 6 — LULUS: Tombol **"Pulihkan run ini"** di footer lembar dengan konfirmasi inline satu kali (`Batal` / `Ya, Pulihkan`) memanggil `POST /api/runs/:runId/restore`, memulihkan berkas diubah, menghidupkan kembali berkas terhapus, menghapus berkas baru beserta direktori kosong buatannya, dan menandai run sebagai **`Dipulihkan`**.
- Butir 7 — LULUS: Seluruh gaya menggunakan token desain Moonlit bawaan (`--bg-surface`, `--bg-elevated`, `--border`, `--ink`, `--ok`, `--danger`, `--font-sans` Plus Jakarta Sans, `--font-mono` JetBrains Mono dengan `tabular-nums`) sehingga menyatu alami di mode gelap maupun terang.
- Butir 8 — LULUS: Pada permukaan Terminal CLI/TUI/Plain, akhir giliran yang mengubah berkas mencetak blok ringkasan ringkas (`format_cli_changes_block`, dibatasi 10 baris + `…dan N berkas lain`) disertai perintah `/diff <berkas>` (`SlashCommand::Diff`, `Session::handle_diff`) tanpa TUI layar penuh baru.
- Butir 9 — LULUS: Pada permukaan Telegram (`src/app/telegram_runner.rs`), akhir run yang mengubah berkas mengirim ringkasan teks polos (`format_telegram_changes_summary`, maks 10 berkas, jumlah berkas + total `+/−`, tanpa lampiran diff).

## Tabel Regresi

| Metrik | Sebelum (v0.5.76) | Sesudah (v0.5.77) | Status |
|---|---|---|---|
| Test integrasi baru `v0577_run_changes_panel` lolos | 0 | 3 | LULUS |
| Pelacakan berkas berubah, dibuat, dihapus, & biner per run (`run_changes`) | 0 | 1 | LULUS |
| Endpoint Web API perubahan, diff, & pulihkan run (`/changes`, `/diff`, `/restore`) | 0 | 4 | LULUS |
| Batas tinggi maksimum bottom-sheet HP pada CSS Moonlit (`dvh`) | 0 | 68 | LULUS |
| Batas lebar maksimum side-drawer desktop pada CSS Moonlit (`px`) | 0 | 420 | LULUS |
| Retensi maksimum run perubahan per sesi di SQLite (run) | 0 | 40 | LULUS |
| Ukuran bundel `assets/webui-spa.bin` (byte) | 345649 | 352847 | LULUS |
| Penerimaan live 1 — Project kecil lewat web & CLI: daftar panel cocok persis dengan diff independen Muse (berkas, status, +N -M) | Tidak diukur | Tidak diukur | BELUM_DIUKUR |
| Penerimaan live 2 — Diff berkas diedit, dibuat, & dihapus cocok dengan perubahan sebenarnya | Tidak diukur | Tidak diukur | BELUM_DIUKUR |
| Penerimaan live 3 — Viewport HP 390x844: ringkasan 1 baris, sheet tidak menutupi seluruh layar, tutup kembali persis | Tidak diukur | Tidak diukur | BELUM_DIUKUR |
| Penerimaan live 4 — Pulihkan run mengembalikan isi folder byte-identik (termasuk berkas terhapus hidup lagi) | Tidak diukur | Tidak diukur | BELUM_DIUKUR |
| Penerimaan live 5 — Ringkasan Telegram tiba sebagai teks polos terbaca tanpa lampiran diff | Tidak diukur | Tidak diukur | BELUM_DIUKUR |

- Tidak diukur — Penerimaan live 1 — Project kecil lewat web & CLI: daftar panel cocok persis dengan diff independen Muse (berkas, status, +N -M): pengukuran penerimaan oleh Muse (pembagian kerja 2026-11-27).
- Tidak diukur — Penerimaan live 2 — Diff berkas diedit, dibuat, & dihapus cocok dengan perubahan sebenarnya: pengukuran penerimaan oleh Muse (pembagian kerja 2026-11-27).
- Tidak diukur — Penerimaan live 3 — Viewport HP 390x844: ringkasan 1 baris, sheet tidak menutupi seluruh layar, tutup kembali persis: pengukuran penerimaan oleh Muse (pembagian kerja 2026-11-27).
- Tidak diukur — Penerimaan live 4 — Pulihkan run mengembalikan isi folder byte-identik (termasuk berkas terhapus hidup lagi): pengukuran penerimaan oleh Muse (pembagian kerja 2026-11-27).
- Tidak diukur — Penerimaan live 5 — Ringkasan Telegram tiba sebagai teks polos terbaca tanpa lampiran diff: pengukuran penerimaan oleh Muse (pembagian kerja 2026-11-27).

## Tidak Diubah
- Seluruh fitur `v0.5.76` (ekonomi konteks berbasis tekanan ala Hermes, pelaporan token penutup giliran/sesi, jaring pengaman patologi) dan `v0.5.75` (isi skill utuh + indeks 60-char) tidak diubah.
- `WebStreamEvent::Done` tidak mengubah tanda tangan struct sehingga 100% kompatibel dengan seluruh test & runner sebelumnya.
- `/undo` & tabel `file_checkpoints` tetap berjalan penuh tanpa regresi.
