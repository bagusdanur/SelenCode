# Laporan Rilis SelenCode v0.5.62 — Live Todo Panel Web UI & Aktivasi Interaktif `ask_user` di Web UI

- **Versi rilis:** `v0.5.62`
- **Jumlah butir:** 3
- **Pembagian kerja:** pengembang membangun **Live Todo Checklist Panel** pada Web UI sekaligus mengaktifkan dukungan interaktif penuh **`ask_user`** di Web UI (sebelumnya hanya aktif di CLI/TUI/Telegram dan masih `non_interactive` di `web_runner.rs`) dengan **0 pemborosan token LLM**: (1) menambahkan `UiEvent::PlanSteps` (`src/agent/ui.rs`, `src/agent/loop.rs`), jembatan `WebStreamEvent::Plan` (`src/app/web_runner.rs`, `src/web/server.rs`) yang memancarkan SSE `event: plan` beserta replay saat reconnect, hidrasi otomatis `session.plan[]` pada `GET /api/sessions/:id`, serta perintah `/todo` nol-token lintas permukaan (CLI, TUI, Telegram, Web UI) dengan tetap menjaga `/plan` murni sebagai toggle Plan Mode; (2) menyambungkan `WebChatRequest::ask_tx` -> `UserAsker::channel(ask_tx)` di `src/app/web_runner.rs`, SSE `event: ask_user_required` / `event: ask_user_resolved` + endpoint `POST /api/runs/:runId/ask` di `src/web/server.rs`, serta mengemas ulang bundel SPA statis murni `assets/webui-spa.bin` (`Yt={"/":[2],"/login":[3]}`) dengan widget lipat `live-plan-panel` (hanya muncul bila ada todo aktif, tanpa emoji berisik) dan kartu klarifikasi interaktif `ask-user-card` (tombol pilihan bernomor + input teks bebas + Lewati); dan (3) menambahkan suite uji deterministik `tests/v0562_web_live_todo_panel_and_ask_user.rs` (2 tes) beserta pagar `< 2.000` token awal; **seluruh sel pengukuran penerimaan live pada mesin produksi adalah pengukuran penerimaan oleh Muse**.

---

## Ringkasan Vonis Butir

- Butir 1 — LULUS: Live Todo Checklist Panel (`UiEvent::PlanSteps` -> SSE `event: plan` -> `GET /api/sessions/:id` `session.plan[]` -> `.live-plan-panel` di `assets/webui-spa.bin`) menampilkan progres `[x]`/`[>]`/`[ ]` secara live & persisten lintas refresh dengan 0 token tambahan, sementara `/plan` tetap murni toggle Plan Mode.
- Butir 2 — LULUS: `ask_user` kini 100% interaktif di Web UI (`WebChatRequest::ask_tx` -> `UserAsker::channel` -> SSE `ask_user_required` -> kartu `.ask-user-card` -> `POST /api/runs/:runId/ask` -> `AskUserAnswer` kembali ke agent), sejajar dengan CLI, TUI, dan Telegram.
- Butir 3 — LULUS: Suite uji `tests/v0562_web_live_todo_panel_and_ask_user.rs` (2 tes) dan pagar anti-404 SPA (`v0542_embedded_sveltekit_spa_and_models_api`) lulus penuh di CI Linux & Windows x64 dengan pagar `< 2.000` token tetap terjaga.

---

## Tabel Regresi

| Metrik | Sebelum (v0.5.61) | Sesudah (v0.5.62) | Status |
|---|---:|---:|---|
| Unit & integration test CI Linux (`cargo test`) | 93 suite lulus | 94 suite (seluruh tes lulus, 0 gagal) | LULUS |
| Unit & integration test CI Windows x64 (`cargo test`) | 83 suite lulus | 84 suite (seluruh tes lulus, 0 gagal) | LULUS |
| Suite uji v0.5.62 (`v0562_web_live_todo_panel_and_ask_user`) | 0 tes | 2 tes (hidrasi `session.plan[]`, SSE `plan`, round-trip interaktif `ask_user` Web UI, `/plan` murni & `/todo`, verifikasi bundel SPA + `< 2.000` token) | LULUS |
| Pagu estimasi token awal tugas ringan (`token_efficiency_progressive` + `v0.5.62`) | < 2.000 token | < 2.000 token (lulus, 0 regresi) | LULUS |
| Penerimaan live #1 — Live Todo Panel muncul otomatis & bisa dilipat/dibuka pada `selen.ryukomik.com` saat Selena memanggil `update_plan` | Belum ada panel todo di Web UI | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Penerimaan live #2 — kartu klarifikasi `ask_user` tampil di Web UI & meneruskan pilihan/jawaban bebas ke Selena | `ask_user` masih `non_interactive` di Web UI | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |

- Tidak diukur — Penerimaan live #1 — Live Todo Panel muncul otomatis & bisa dilipat/dibuka pada `selen.ryukomik.com` saat Selena memanggil `update_plan`: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0562_web_session_plan_hydration_live_sse_plan_and_interactive_ask_user` & `v0562_slash_todo_embedded_spa_ui_and_lean_token_budget`).
- Tidak diukur — Penerimaan live #2 — kartu klarifikasi `ask_user` tampil di Web UI & meneruskan pilihan/jawaban bebas ke Selena: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0562_web_session_plan_hydration_live_sse_plan_and_interactive_ask_user`).

---

## Tidak Diubah

- Adaptasi Hermes `browser_exec` headless Chromium CDP (`v0.5.61`), incomplete-todo auto-nudge (`v0.5.60`), hidrasi `TodoStore` & 4 perbaikan audit Termux #2 (`v0.5.59`), SPA statis murni Web UI (`v0.5.58`), Smart Shell Compactor & Termux API (`v0.5.57`), serta manajemen sesi Web UI & Custom Slash Commands (`v0.5.56`): dipertahankan utuh.
- Pagar agent utama A+B <= 5.000 token/panggilan, mode TUI, Plain REPL, `selen web`, dan Telegram Gateway: tetap utuh tanpa regresi.
