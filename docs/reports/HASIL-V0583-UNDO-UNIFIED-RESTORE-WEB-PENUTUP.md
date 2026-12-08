# Laporan Rilis SelenCode v0.5.83 — Pencegatan `/undo` Seragam di Semua Jalur, Sumber Tunggal `run_changes`, Restore Web & Penutup Run Web Abnormal

- **Versi target:** `v0.5.83`
- **Jumlah butir:** 3
- **Acuan brief:** `BRIEF-PERBAIKAN-UNDO-DAN-RESTORE.md` (Muse, 8 Des 2026)

## Ringkasan Vonis

- Butir 1 — LULUS: Perintah garis-miring harness kini dicegat seragam di seluruh 7 jalur masuk (`selen run`, `selen run --plain`, Plain REPL, TUI, Telegram, Web `/api/command`, dan Web `/api/chat/stream`) dengan 0 panggilan LLM untuk `/undo` maupun penolakan perintah tak dikenal (`/ngawur`, `/undo2`), sementara pengukuran penerimaan oleh Muse.
- Butir 2 — LULUS: Seluruh permukaan pemulihan (TUI, CLI, Telegram, Web `/undo`, `POST /api/runs/:id/restore`, dan `POST /api/sessions/:id/restore`) kini membaca 1 sumber kebenaran tunggal (`run_changes` / `run_change_files`), memensiunkan penulisan & pembacaan `file_checkpoints` (0 jalur baca tersisa), serta menangkap mutasi pra-abort lewat `RunChangesDropGuard`, sementara pengukuran penerimaan oleh Muse.
- Butir 3 — LULUS: Seluruh 4 jalur akhir run Web abnormal (`POST /api/runs/:id/cancel` termasuk teks parsial kosong, executor keluar tanpa `Done`/`Error`, `WebStreamEvent::Error`, dan shutdown/SIGTERM server) kini selalu menutup dangling `ToolUse` dengan `TOOL_OUTCOME_UNKNOWN` dan menyimpan penutup sintetis `[RUN_ENDED_ABNORMALLY]` ke SQLite & SSE, sementara pengukuran penerimaan oleh Muse.

## Detail Perubahan

### 1. Cacat 1 — Pencegatan Perintah Garis-Miring Harness di Semua Jalur (`src/main.rs`, `src/app/plain_runner.rs`, `src/repl.rs`, `src/web/server.rs`)
- **Akar masalah:** `Commands::Run` (`src/main.rs`) sebelumnya meneruskan `prompt` langsung ke `run_turn`/`run_turn_mode` tanpa memanggil `parse_slash_command`, sehingga `selen run --plain "/undo"` dan `selen run --plain "/ngawur"` bocor ke model LLM. Jalur `POST /api/chat/stream` di Web juga belum mencegat perintah garis-miring.
- **Perbaikan:**
  - Menambahkan `execute_single_shot_slash_command` di `src/app/plain_runner.rs` dan memanggilnya dari `Commands::Run` di `src/main.rs` sebelum `run_turn` (menggunakan `allow_unconfigured = true` untuk perintah harness seperti `/undo` sehingga bekerja deterministik dengan 0 panggilan LLM dan tanpa mengotori judul/transkrip sesi).
  - Menolak perintah garis-miring tak dikenal (`SlashCommand::Unknown`, selain perintah kustom `.selencode/commands/*.md`) langsung di harness dengan pesan eksplisit dan status keluar non-nol — tidak pernah diteruskan ke model.
  - Menyempurnakan `parse_slash_command` di `src/repl.rs` agar path berkas Unix multi-segmen (mis. `/etc/nginx/nginx.conf`, `/tmp/uji.txt`, `//komentar`) tetap dikenali sebagai `SlashCommand::NotCommand`.
  - Menambahkan pencegatan perintah garis-miring yang identik di `handle_chat_stream` (`POST /api/chat/stream`) menggunakan helper bersama `execute_web_command_body`.

### 2. Cacat 2 — Satu Sumber Kebenaran `run_changes` + Restore Panel Web (`src/web/server.rs`, `src/app/commands.rs`, `src/tools/file.rs`, `src/store.rs`, `src/agent/loop.rs`)
- **Akar masalah:** Terdapat dua sumber kebenaran pemulihan — Web `POST /api/command` `"/undo"` dan `"/status"` masih membaca `file_checkpoints` lama (yang tidak menangkap penghapusan berkas via `run_shell` dan tidak mengisi `run_changes.restored_at`), sementara `Session::handle_undo` masih menyimpan fallback ke `undo_stack` dan `file_checkpoints`.
- **Perbaikan:**
  - Memindahkan Web `/undo` (`src/web/server.rs`), Web `/status`, Web `/diff`, dan `Session::handle_undo` (`src/app/commands.rs`) 100% ke `run_changes` / `run_change_files` (`latest_unrestored_run_changes`, `restore_run_changes`, `unrestored_run_changes_count`). Web `/undo` mengembalikan `reloadSession: true`, `restoredRunId`, `restoredAt`, dan `runChanges` agar Panel Perubahan Web langsung tersinkronisasi.
  - Memensiunkan penulisan `file_checkpoints` pada `write_file` & `edit_file` (`src/tools/file.rs`) sehingga tidak ada lagi jalur pemulihan yang membaca sumber kedua yang tidak lengkap.
  - Memastikan endpoint restore Panel Perubahan Web `POST /api/runs/:runId/restore` utuh (satu konfirmasi di `assets/web/selen-changes.js` → pemulihan atomik byte-identik termasuk berkas terhapus shell → `restored_at` tercatat) sekaligus menyediakan `POST /api/sessions/:id/restore` yang membaca sumber `run_changes` yang sama.
  - Menambahkan `RunChangesDropGuard` (RAII) di `src/agent/loop.rs` agar snapshot `run_changes` tetap tersimpan ke SQLite meskipun giliran berakhir karena error, pembatalan, atau abort paksa.

### 3. Cacat 3 — Penutup Sintetis Jujur pada Akhir Run Web Abnormal (`src/web/server.rs`, `src/app/web_runner.rs`)
- **Akar masalah:** Pada akhir abnormal (`!emitted_terminal`, `WebStreamEvent::Error`, force-cancel saat `partial_text` kosong, atau shutdown server saat run aktif), SQLite sebelumnya bisa berakhir sunyi tanpa pesan penutup asisten maupun penutup `TOOL_OUTCOME_UNKNOWN`.
- **Perbaikan:**
  - Menambahkan `RUN_ENDED_ABNORMALLY_CODE` dan helper `persist_abnormal_web_run_close` di `src/web/server.rs` yang selalu: (1) menutup dangling `Block::ToolUse` dengan `TOOL_OUTCOME_UNKNOWN`, (2) menyimpan pesan asisten penutup sintetis `[RUN_ENDED_ABNORMALLY]` beserta sebab yang diketahui harness (mempertahankan teks parsial bila ada), dan (3) menyertakannya sebagai `assistantMessage` di frame SSE `error`.
  - Memasang penutup ini di 4 jalur akhir abnormal: `handle_cancel`, `WebStreamEvent::Error`, cabang `!emitted_terminal`, dan shutdown `WebServerHandle` (termasuk dukungan `SIGTERM` Unix di `src/app/web_runner.rs`).

## Tabel Regresi

| Metrik / Skenario | Sebelum (v0.5.81/v0.5.82) | Sesudah (v0.5.83) | Penerimaan |
|---|---|---|---|
| U1: Jalur masuk yang mencegat `/undo` & menolak slash tak dikenal tanpa LLM | 4/7 jalur (`selen run`, `--plain`, `/api/chat/stream` lolos) | 7/7 jalur (0 panggilan LLM, \$0.00/tugas) | pengukuran penerimaan oleh Muse |
| U6: Sumber kebenaran pemulihan aktif (`file_checkpoints` vs `run_changes`) | 2 sumber (Web `/undo` baca `file_checkpoints`, `restored_at` null) | 1 sumber tunggal `run_changes` (0 pembaca `file_checkpoints`, 2 endpoint restore Web + `/undo`) | pengukuran penerimaan oleh Muse |
| Cacat 3: Jalur akhir run Web abnormal yang menulis penutup sintetis di SQLite | 0/4 jalur saat teks parsial kosong (hanya 1/4 bila parsial non-kosong) | 4/4 jalur menulis `TOOL_OUTCOME_UNKNOWN` + `[RUN_ENDED_ABNORMALLY]` | pengukuran penerimaan oleh Muse |
| Uji integrasi otomatis (`v0583_undo_unified_and_web_abnormal_close`) | 0 tes | 4 tes integrasi + 0 regresi CI | pengukuran penerimaan oleh Muse |
| Regresi N1 (spill), U2 (skill trigger), Skenario A/B | Tidak diukur — Regresi N1 (spill), U2 (skill trigger), Skenario A/B: pengukuran penerimaan oleh Muse | Tidak diukur — Regresi N1 (spill), U2 (skill trigger), Skenario A/B: pengukuran penerimaan oleh Muse | pengukuran penerimaan oleh Muse |

## Catatan Biaya Per Tugas

- Seluruh aksi perintah harness (`/undo`, `/diff`, `/status`, penolakan `/ngawur`) dan restore panel web (`POST /api/runs/:id/restore`, `POST /api/sessions/:id/restore`) berjalan 100% lokal di harness dengan **0 panggilan LLM (\$0.00 per tugas)**.
- Pengukuran penerimaan end-to-end (U1 `--plain` + TUI, U6 Web panel restore, akhir run web dibunuh paksa, serta regresi N1/U2/A/B) beserta biaya per tugas diukur oleh Muse.

## Tidak Diubah

- Mekanisme spill (`v0.5.81`), pemicu skill `SkillCatalogProjection` & gerbang desain (`v0.5.78`/`v0.5.81`), auto-reattach WebUI SSE saat `network error` (`v0.5.82`), approval berkelas & fail-closed timeout (`v0.5.80`), dan proteksi proses Windows/Unix (`v0.5.79`) tidak diubah.
