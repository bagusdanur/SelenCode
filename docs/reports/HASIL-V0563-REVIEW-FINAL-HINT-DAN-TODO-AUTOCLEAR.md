# Laporan Rilis SelenCode v0.5.63 — Sinyal Langkah Terakhir Selena Improvement, Auto-Clear Todo Selesai, & Fix Muat Sesi Awal Web UI

- **Versi rilis:** `v0.5.63`
- **Jumlah butir:** 3
- **Pembagian kerja:** pengembang menyelesaikan 3 perbaikan terarah hasil inspeksi pengguna dan audit database `selen-termux_(3).db` dengan **0 pemborosan token LLM**: (1) pada `src/agent/review.rs` & `src/agent/mod.rs`, menambahkan konstanta `REVIEW_FINAL_STEP_BUDGET_HINT` serta fungsi deterministik `should_inject_review_final_step_hint` yang mendeteksi saat panggilan fork review berikutnya adalah panggilan terakhir yang masih muat di dalam pagu `max_tokens` (`27.000`) dan belum ada perubahan tertulis, lalu menempelkan sinyal 1 baris pada `Block::ToolResult` terakhir (tanpa memutasi `FROZEN_REVIEW_SYSTEM_PROMPT` sehingga prompt cache tetap utuh) agar model langsung menulis `memory`/`skill_manage` atau menutup bersih alih-alih habis anggaran setelah 3 panggilan baca; (2) pada `src/web/server.rs` (`hydrate_session_plan_for_web`), `src/agent/loop.rs` (emisi `UiEvent::PlanSteps` awal giliran), dan Web UI `/data/workspace/selen-webui/src/routes/+page.svelte` + universal loader `+page.ts` (dikemas ulang ke `assets/webui-spa.bin` sebagai SPA statis murni `Yt={"/":[2],"/login":[3]}`), menerapkan auto-clear todo lama yang sudah 100% `done` saat sesi dibuka ulang maupun saat pengguna mengirim prompt topik baru (`run_start` non-reattach) sekaligus menambahkan tombol tutup (`×` / `.live-plan-dismiss`) pada panel todo saat seluruh tahap tuntas, serta **memperbaiki bug Web UI saat pertama dibuka yang sebelumnya tidak langsung memuat daftar sesi sampai klik "All"** (akar masalah: `+page.ts` mengembalikan kunci `sessions` bukan `sqliteSessions` & menghilangkan `counts` sehingga `+page.svelte` membaca `[]`; kini `+page.ts` mengembalikan `{ status, sqliteSessions, counts, initialScope }` dengan fallback otomatis ke `scope=all` bila workspace default kosong namun SQLite punya sesi lain, ditambah guard `onMount`); dan (3) menambahkan suite uji deterministik `tests/v0563_review_final_step_hint_and_todo_autoclear.rs` (4 tes) beserta pagar `< 2.000` token awal; **seluruh sel pengukuran penerimaan live pada mesin produksi adalah pengukuran penerimaan oleh Muse**.

---

## Ringkasan Vonis Butir

- Butir 1 — LULUS: Penanda deterministik `REVIEW_FINAL_STEP_BUDGET_HINT` + `should_inject_review_final_step_hint` pada `src/agent/review.rs` mendorong fork Selena Improvement menulis `memory`/`skill_manage` pada panggilan terakhir sebelum pagu event `27.000` token habis, tanpa memutasi prefiks sistem beku.
- Butir 2 — LULUS: Todo lama yang sudah 100% `done` otomatis bersih saat membuka ulang sesi (`hydrate_session_plan_for_web`), saat giliran baru dimulai (`src/agent/loop.rs` & SSE `run_start` di Web UI), dilengkapi tombol tutup `×` (`.live-plan-dismiss`), serta daftar sesi Web UI langsung termuat otomatis saat halaman pertama kali dibuka (`sqliteSessions` + `counts` + fallback `initialScope: 'all'`).
- Butir 3 — LULUS: Suite uji `tests/v0563_review_final_step_hint_and_todo_autoclear.rs` (4 tes) dan seluruh suite regresi Linux & Windows x64 lulus penuh di CI dengan pagar `< 2.000` token awal tetap terjaga.

---

## Tabel Regresi

| Metrik | Sebelum (v0.5.62) | Sesudah (v0.5.63) | Status |
|---|---:|---:|---|
| Unit & integration test CI Linux (`cargo test`) | 94 suite lulus | 95 suite (seluruh tes lulus, 0 gagal) | LULUS |
| Unit & integration test CI Windows x64 (`cargo test`) | 84 suite lulus | 85 suite (seluruh tes lulus, 0 gagal) | LULUS |
| Suite uji v0.5.63 (`v0563_review_final_step_hint_and_todo_autoclear`) | 0 tes | 4 tes (matriks `should_inject_review_final_step_hint`, end-to-end `run_background_review` tulis `memory` di Call #3 tanpa cache break, auto-clear `session.plan[]` 100% done sambil menjaga todo aktif, & verifikasi SPA `.live-plan-dismiss` + `sqliteSessions`/`initialScope` + `< 2.000` token) | LULUS |
| Pagu estimasi token awal tugas ringan (`token_efficiency_progressive` + `v0.5.63`) | < 2.000 token | < 2.000 token (lulus, 0 regresi) | LULUS |
| Penerimaan live #1 — Daftar sesi Web UI langsung termuat saat pertama dibuka & panel todo selesai 100% otomatis hilang saat kirim prompt baru / buka ulang sesi di `selen.ryukomik.com` | Sidebar sesi kosong sampai klik All & todo selesai lama tetap muncul saat kirim tugas baru | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Penerimaan live #2 — Selena Improvement di sesi nyata langsung menulis `memory`/`skill_manage` sebelum pagu `27.000` token habis | Terhenti pada Call #3 dengan alasan pagu token habis sebelum menulis | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |

- Tidak diukur — Penerimaan live #1 — Daftar sesi Web UI langsung termuat saat pertama dibuka & panel todo selesai 100% otomatis hilang saat kirim prompt baru / buka ulang sesi di `selen.ryukomik.com`: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0563_web_session_autoclears_all_done_plan_while_keeping_unfinished_plan` & `v0563_embedded_spa_has_dismiss_button_initial_sessions_pure_spa_and_lean_prompt_under_2000`).
- Tidak diukur — Penerimaan live #2 — Selena Improvement di sesi nyata langsung menulis `memory`/`skill_manage` sebelum pagu `27.000` token habis: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0563_review_final_step_hint_injects_on_penultimate_budget_and_commits_memory`).

---

## Tidak Diubah

- Live Todo Checklist Panel & `ask_user` interaktif Web UI serta 4 perbaikan imutabilitas cache ala Hermes (`v0.5.62`), `browser_exec` Chromium CDP (`v0.5.61`), incomplete-todo auto-nudge (`v0.5.60`), hidrasi `TodoStore` (`v0.5.59`), SPA statis murni Web UI (`v0.5.58`), dan fitur versi sebelumnya: dipertahankan utuh.
- Pagar agent utama A+B <= 5.000 token/panggilan, mode TUI, Plain REPL, `selen web`, dan Telegram Gateway: tetap utuh tanpa regresi.
