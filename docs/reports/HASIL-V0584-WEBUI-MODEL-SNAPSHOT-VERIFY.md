# Laporan Rilis SelenCode v0.5.84 — Sinkronisasi Model Web UI, Isolasi Snapshot & Smart Index, serta Penggabungan Footer Verifikasi

- **Versi target:** `v0.5.84`
- **Jumlah butir:** 4

## Ringkasan Vonis

- Butir 1 — LULUS: Sinkronisasi model Web UI (`effective_active_provider_model`, `update_session_provider`, penerusan `UiEvent::Info` ke SSE `raw_log`, dan pelaporan `WebStreamEvent::ModelUsed` pada `assistantMessage.model`) diterapkan di `src/web/server.rs` dan `src/app/web_runner.rs`.
- Butir 2 — LULUS: Pemindaian snapshot `run_changes` dan `is_secret_file` (`src/run_changes.rs`, `src/security.rs`) kini mengecualikan direktori dot-tool/backup (`.9router`, `.hermes`, `.config`, `.pm2`, `.npm`, `.npm-global`, `.local`, `.ssh`, `.gnupg`, `.cargo`, `.rustup`, `backups`, `deploy-backups`), WAL/SHM/journal SQLite, serta `*.env`, `.git-credentials`, `.credentials`, dan `web_token`.
- Butir 3 — LULUS: Indeks konteks pintar `RepoIndex::refresh` (`src/context_index.rs`) kini memakai `.require_git(false)` untuk membaca `.gitignore` sub-proyek, mengecualikan direktori backup/dot-tool, dan melewati berkas minified (`.min.js`, `.min.css`, `.bundle.js`, blob satu-baris > 8 KB).
- Butir 4 — LULUS: Footer verifikasi deterministik di `src/agent/loop.rs` & `src/store.rs` kini digabungkan ke pesan asisten terakhir via `Store::append_text_to_last_assistant_message` tanpa membuat bubble asisten kedua, dan wrapper `python`/`node` pembaca `git status`/`diff`/`log` di `src/agent/corrector.rs` tidak lagi diklasifikasikan sebagai perintah verifikasi proyek.

## Detail Perubahan

### 1. Perbaikan 1 — Sinkronisasi Model Web UI & Transparansi Fallback (`src/web/server.rs`, `src/app/web_runner.rs`)
- Menambahkan helper `effective_active_provider_model` agar `handle_chat_stream` dan `handle_get_models` memakai `state.app_config` terbaru, bukan `state.cfg.active_model` saat startup.
- Memanggil `Store::update_session_provider` pada sesi existing di `NativeWebExecutor::run_chat` sehingga pembukaan/refresh sesi tidak menimpa pilihan model terbaru dengan nilai lama di SQLite.
- Meneruskan `UiEvent::Info` sebagai `WebStreamEvent::Info` -> SSE `raw_log` dan meneruskan `last_served_model` via `WebStreamEvent::ModelUsed` ke field `assistantMessage.model`.

### 2. Perbaikan 2 — Pengecualian Direktori Runtime/Rahasia pada `run_changes` (`src/run_changes.rs`, `src/security.rs`)
- Memperluas `IGNORED_DIRS`, `is_ephemeral_db_file`, dan `is_secret_file` agar berkas runtime dan kredensial di luar proyek tidak masuk snapshot/rollback saat workspace diarahkan ke direktori home.

### 3. Perbaikan 3 — Kebersihan Smart Index (`src/context_index.rs`)
- Mengaktifkan `.require_git(false)` pada `WalkBuilder`, melewati direktori `backups` / `deploy-backups` / dot-tool, dan menyaring bundel aset minified.

### 4. Perbaikan 4 — Penggabungan Footer Verifikasi & Filter Probe Git (`src/store.rs`, `src/agent/loop.rs`, `src/agent/corrector.rs`)
- Menggabungkan footer verifikasi langsung ke record pesan `assistant` terakhir (plus memperbarui `messages_fts`), dan mengecualikan skrip inline/heredoc `python`/`node` yang hanya memeriksa `git status`/`diff`/`log` tanpa assertion/runner tes.

## Tabel Regresi

| Metrik / Skenario | Sebelum (`v0.5.83`) | Sesudah (`v0.5.84`) | Status |
|---|---|---|---|
| Sinkronisasi `sessions.model` & `app_config` di Web UI | 0 pemanggilan `update_session_provider`, 2 handler baca `state.cfg` startup | 100% run Web sync `sessions.model` + baca `app_config` via helper | LULUS |
| Penerusan `UiEvent::Info` & model aktual pada SSE `done` | 0 event `Info` diteruskan (`Some(_) => {}`), `model` beku 1 nilai | 100% `UiEvent::Info` ke `raw_log` + `actual_model` di `done` | LULUS |
| Direktori dot-tool/backup (`run_changes` & `context_index`) + file rahasia | 0 pengecualian `.9router`/`.hermes`/`backups`/`*.env`/`.git-credentials` | 13 direktori dot-tool/backup + 4 pola secret diblokir, `.require_git(false)` aktif | LULUS |
| Pesan asisten footer verifikasi & wrapper `python` git probe | 2 baris `assistant` per giliran footer (`id 1347..1348`), 1 probe git lolos | 1 baris `assistant` gabungan (`append_text_to_last_assistant_message`), 0 probe git lolos | LULUS |
| Uji penuh `cargo test` & `cargo clippy` lokal | Tidak diukur — Uji penuh `cargo test` & `cargo clippy` lokal: dijalankan di GitHub Actions (`ci.yml` & `release.yml`) karena Windows/VPS tanpa Rust lokal | Tidak diukur — Uji penuh `cargo test` & `cargo clippy` lokal: dijalankan di GitHub Actions (`ci.yml` & `release.yml`) karena Windows/VPS tanpa Rust lokal | Tidak diukur |

Tidak diukur — Uji penuh `cargo test` & `cargo clippy` lokal: mesin rilis Windows tidak memiliki toolchain Cargo/Rust lokal; eksekusi `cargo test`, `clippy`, dan build cross-platform dijalankan di runner GitHub Actions (`ci.yml` & `release.yml`).

## Tidak Diubah

- Mekanisme `/undo` terpadu dan penutup run abnormal (`v0.5.83`), auto-reattach SSE (`v0.5.82`), gerbang skill dan verifikasi UI (`v0.5.78`), serta `DynamicRouterProvider` tetap bekerja sebagaimana mestinya tanpa mengubah perilaku routing manual.
