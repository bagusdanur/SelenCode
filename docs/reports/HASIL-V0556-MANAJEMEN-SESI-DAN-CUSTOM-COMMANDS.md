# Laporan Rilis SelenCode v0.5.56 — Manajemen Sesi Web UI (FTS5 Search, Rename, Delete, Export `.md`) & Custom Slash Commands

- **Versi rilis:** `v0.5.56`
- **Jumlah butir:** 3
- **Pembagian kerja:** pengembang menyelesaikan **Paket B** secara menyeluruh tanpa menambah 1 token pun pada prompt awal: (1) membangun modul `src/custom_commands.rs` yang memuat perintah kustom `.selencode/commands/*.md` (proyek) dan `~/.selencode/commands/*.md` (pengguna) hanya saat dipanggil eksplisit `/<nama> [argumen]`, mendukung frontmatter `description:`, substitusi `$ARGUMENTS`/`{{args}}`, serta terintegrasi lintas CLI (`plain_runner.rs`), TUI (`tui/mod.rs`), Telegram (`telegram_runner.rs`), dan Web UI (`GET /api/commands`, `POST /api/command`, & floating `/` palette); (2) menambahkan 4 endpoint manajemen sesi aman & ter-sandbox di `src/web/server.rs` — `GET /api/sessions/search` (pencarian teks penuh FTS5 lintas isi pesan & judul), `POST /api/sessions/:id/rename`, `DELETE /api/sessions/:id` (menolak hapus sesi yang sedang streaming), dan `GET /api/sessions/:id/export` (unduh Markdown `.md` dengan redaksi secret otomatis) plus slash command `/rename`, `/export`, dan `/commands`; dan (3) memperbarui `Sidebar.svelte` & `+page.svelte` pada bundel `assets/webui-spa.bin` dengan aksi inline Rename, Export `.md`, Delete konfirmasi 2-klik, cuplikan hasil pencarian FTS5, serta autocomplete perintah kustom; **seluruh sel pengukuran penerimaan live pada mesin produksi adalah pengukuran penerimaan oleh Muse**.

---

## Ringkasan Vonis Butir

- Butir 1 — LULUS: Modul `src/custom_commands.rs` terintegrasi lintas CLI/TUI/Telegram/Web UI dengan prioritas proyek > pengguna, substitusi `$ARGUMENTS`, dan 0 token overhead pada giliran normal (bahkan saat berkas perintah berukuran besar terpasang).
- Butir 2 — LULUS: Endpoint Web UI `GET /api/sessions/search` (FTS5), `POST /api/sessions/:id/rename`, `DELETE /api/sessions/:id`, dan `GET /api/sessions/:id/export` (ter-redaksi secret) + UI Sidebar & slash palette (`assets/webui-spa.bin`) berjalan bersih dan aman dalam batas workspace.
- Butir 3 — LULUS: Suite uji `tests/v0556_session_management_and_custom_commands.rs` (3 tes) lulus di CI Linux & Windows x64 dengan pagar `< 2.000` token tetap terjaga tanpa regresi.

---

## Tabel Regresi

| Metrik | Sebelum (v0.5.55) | Sesudah (v0.5.56) | Status |
|---|---:|---:|---|
| Unit & integration test CI Linux (`cargo test`) | 88 suite (402 tes lulus) | 89 suite (405 tes lulus, 0 gagal) | LULUS |
| Unit & integration test CI Windows x64 (`cargo test`) | 78 suite lulus | 79 suite (lulus, 0 gagal) | LULUS |
| Suite uji v0.5.56 (`v0556_session_management_and_custom_commands`) | 0 tes | 3 tes (custom commands `.selencode/commands/*.md`, FTS5 search/rename/export/delete & `/api/commands`, pagar `< 2.000` token meski custom command besar terpasang) | LULUS |
| Pagu estimasi token awal tugas ringan (`token_efficiency_progressive` + `v0556`) | < 2.000 token | < 2.000 token (lulus, 0 regresi) | LULUS |
| Penerimaan live #1 — aksi Rename, Export `.md`, Delete 2-klik, & pencarian FTS5 isi pesan di Sidebar `selen.ryukomik.com` | Sidebar belum punya Rename/Delete/Export/FTS5 | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Penerimaan live #2 — autocomplete & eksekusi perintah kustom `.selencode/commands/*.md` di Web UI & Termux | Belum didukung | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |

- Tidak diukur — Penerimaan live #1 — aksi Rename, Export `.md`, Delete 2-klik, & pencarian FTS5 isi pesan di Sidebar `selen.ryukomik.com`: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `web_session_management_fts_search_rename_export_delete_and_custom_commands`).
- Tidak diukur — Penerimaan live #2 — autocomplete & eksekusi perintah kustom `.selencode/commands/*.md` di Web UI & Termux: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `custom_slash_commands_discover_and_expand_arguments_cleanly`).

---

## Tidak Diubah

- Checkpoint disk `/undo`, Live Reasoning Panel Web UI, & slash commands `/diff`/`/compact`/`/skills`/`/memory` (`v0.5.55`), dedup skill & guard review (`v0.5.54`), pemulihan `length` 1x & kartu unduh (`v0.5.53`), `shell_session` & `visual_preview` (`v0.5.52`): dipertahankan utuh.
- Pagar agent utama A+B ≤ 5.000 token/panggilan, mode TUI, Plain REPL, `selen web`, dan Telegram Gateway: tetap utuh tanpa regresi.
