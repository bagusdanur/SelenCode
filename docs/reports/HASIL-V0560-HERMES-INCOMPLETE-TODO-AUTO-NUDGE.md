# Laporan Rilis SelenCode v0.5.60 — Hermes Incomplete-Todo Auto-Nudge Terpagar

- **Versi rilis:** `v0.5.60`
- **Jumlah butir:** 3
- **Pembagian kerja:** pengembang melengkapi adaptasi kontinuitas todo Hermes (`v0.5.59`) dengan mekanisme **incomplete-todo auto-nudge terpagar** di `src/agent/loop.rs` & `src/agent/mod.rs` agar model tidak berhenti di tengah pekerjaan bertahap saat masih ada item `update_plan` berstatus `[>]` (`in_progress`) atau `[ ]` (`pending`), dengan **0 pemborosan token tambahan**: (1) menambahkan `MAX_INCOMPLETE_TODO_NUDGES = 2`, `prompt_requests_partial_stop`, `reply_awaits_user_or_blocked`, dan `build_incomplete_todo_nudge` pada `src/agent/loop.rs` yang menyisipkan 1 pesan lanjutan terarah (`[LANJUTKAN TODO BELUM SELESAI]`) di akhir `messages` tanpa memutasi `snapshot[0]` (menjaga prompt cache tetap utuh ~95%) ketika model berhenti setelah menjalankan aksi (`tool_calls_executed > 0`) sementara tahap rencana belum tuntas; (2) menerapkan pagar anti-loop & anti-false-trigger berlapis (nonaktif pada `status_only_turn`, `pure_delivery_turn`, `Plan` mode, perintah berhenti parsial seperti `"tahap 1 saja dulu lalu berhenti"`, balasan klarifikasi/blocker `?`/`silakan pilih`/`permission denied`, mendekati deadline/step cap, serta berhenti otomatis bila nudge ke-1 tidak menghasilkan aksi tool baru); dan (3) menambahkan suite uji deterministik `tests/v0560_hermes_incomplete_todo_auto_nudge.rs` (3 tes) yang memverifikasi eksekusi tuntas dalam 1 giliran, stabilitas byte-identik `snapshot[0]`, pagar partial-stop & no-progress cap, serta pagar prompt awal `< 2.000` token; **seluruh sel pengukuran penerimaan live pada mesin produksi adalah pengukuran penerimaan oleh Muse**.

---

## Ringkasan Vonis Butir

- Butir 1 — LULUS: `build_incomplete_todo_nudge` & integrasinya di `run_turn_inner` (`src/agent/loop.rs`) menuntaskan sisa tahap `[>]`/`[ ]` dalam 1 giliran tanpa memutasi `snapshot[0]` sehingga prompt cache tetap utuh.
- Butir 2 — LULUS: Pagar `prompt_requests_partial_stop`, `reply_awaits_user_or_blocked`, syarat progres `tool_calls_executed > last_todo_nudge_tool_calls`, dan batas `MAX_INCOMPLETE_TODO_NUDGES = 2` mencegah loop tak terbatas maupun false trigger pada pertanyaan status/stop parsial/klarifikasi.
- Butir 3 — LULUS: Suite uji `tests/v0560_hermes_incomplete_todo_auto_nudge.rs` (3 tes) terdaftar di CI Linux & Windows x64 dan lulus penuh bersama seluruh suite regresi dengan pagar `< 2.000` token tetap terjaga.

---

## Tabel Regresi

| Metrik | Sebelum (v0.5.59) | Sesudah (v0.5.60) | Status |
|---|---:|---:|---|
| Unit & integration test CI Linux (`cargo test`) | 91 suite lulus | 92 suite (seluruh tes lulus, 0 gagal) | LULUS |
| Unit & integration test CI Windows x64 (`cargo test`) | 81 suite lulus | 82 suite (seluruh tes lulus, 0 gagal) | LULUS |
| Suite uji v0.5.60 (`v0560_hermes_incomplete_todo_auto_nudge`) | 0 tes | 3 tes (helper partial-stop/blocker/nudge, auto-nudge 1 giliran + `snapshot[0]` identik, pagar partial-stop & anti-loop 0-progres + `< 2.000` token) | LULUS |
| Pagu estimasi token awal tugas ringan (`token_efficiency_progressive` + `v0.5.60`) | < 2.000 token | < 2.000 token (lulus, 0 regresi) | LULUS |
| Penerimaan live #1 — perintah `"Lanjutkan"` pada sesi 3 tahap (TAHAP 2 & 3 tersisa) menuntaskan seluruh tahap + verifikasi dalam 1 giliran | Model kecil berhenti di akhir TAHAP 2 | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Penerimaan live #2 — perintah `"selesaikan tahap 1 saja dulu lalu berhenti"` tetap berhenti patuh di tahap 1 tanpa auto-nudge | Berhenti di tahap 1 | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |

- Tidak diukur — Penerimaan live #1 — perintah `"Lanjutkan"` pada sesi 3 tahap (TAHAP 2 & 3 tersisa) menuntaskan seluruh tahap + verifikasi dalam 1 giliran: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0560_auto_nudge_finishes_remaining_todo_in_same_turn_and_preserves_sys_prefix`).
- Tidak diukur — Penerimaan live #2 — perintah `"selesaikan tahap 1 saja dulu lalu berhenti"` tetap berhenti patuh di tahap 1 tanpa auto-nudge: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0560_auto_nudge_respects_partial_stop_and_no_progress_cap`).

---

## Tidak Diubah

- Hidrasi `TodoStore` lintas restart, alias `edit_file` (`old_text`/`new_text`/`old_string`/`new_string`), proteksi `lean_resume`, pagar `changed_files_section`, kalibrasi overhead review `nous/*` & `oc/*`, dan `Cache-Control: no-store` HTML Web UI (`v0.5.59`): dipertahankan utuh.
- SPA statis murni Web UI (`v0.5.58`), Smart Shell Compactor & Termux API (`v0.5.57`), manajemen sesi Web UI & Custom Slash Commands (`v0.5.56`), checkpoint disk `/undo` & Live Reasoning (`v0.5.55`), serta pagar agent utama A+B <= 5.000 token/panggilan: tetap utuh tanpa regresi.
