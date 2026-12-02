# Laporan Rilis SelenCode v0.5.62 — Live Todo Panel Web UI, Aktivasi Interaktif `ask_user`, & Perbaikan Imutabilitas Cache Ala Hermes (Audit Termux #3)

- **Versi rilis:** `v0.5.62`
- **Jumlah butir:** 3
- **Pembagian kerja:** pengembang membangun **Live Todo Checklist Panel** & aktivasi interaktif penuh **`ask_user`** di Web UI sekaligus menyelesaikan 4 temuan arsitektural audit `selen-termux_(3).db` dengan **0 pemborosan token LLM**: (1) menambahkan `UiEvent::PlanSteps` (`src/agent/ui.rs`, `src/agent/loop.rs`), `WebStreamEvent::Plan` (`src/app/web_runner.rs`, `src/web/server.rs`) yang memancarkan SSE `event: plan` + replay reconnect, hidrasi otomatis `session.plan[]` pada `GET /api/sessions/:id`, `/todo` nol-token lintas permukaan (CLI/TUI/Telegram/Web) sambil menjaga `/plan` murni sebagai toggle Plan Mode, serta menyambungkan `WebChatRequest::ask_tx` -> `UserAsker::channel(ask_tx)` + SSE `ask_user_required`/`ask_user_resolved` + `POST /api/runs/:runId/ask` dan mengemas ulang SPA statis murni `assets/webui-spa.bin` (`Yt={"/":[2],"/login":[3]}`) dengan `.live-plan-panel` & `.ask-user-card`; (2) menerapkan 4 perbaikan imutabilitas cache murni ala Hermes tanpa daftar kata manual: menghapus total sliding prune per-langkah `pruned_resume_readonly` (`src/agent/loop.rs`) sehingga seluruh giliran resume bersifat append-only untuk prompt apa pun dan hanya mengandalkan prune proaktif episodik berhisteresis, membekukan `turn_frozen_env_facts` pada konteks panjang (`>= 12K` token) agar fakta baru seperti `missing_cmd:perl` tidak memecah 39K+ token prompt cache di `snapshot[1]`, menyembunyikan hint `browser` di `inactive_toolsets_hint` (`src/tools/toolsets.rs`, `src/tools/browser.rs::browser_is_available`) bila mesin tidak memiliki Chromium maupun `SELEN_BROWSER_CDP_URL`, serta mengecualikan `.svelte-kit`/`.local`/`.nuxt`/`.astro`/`.output`/`.vite`/`.turbo`/`.cache`/`out`/`coverage` dari `RepoIndex` (`src/context_index.rs`); dan (3) menambahkan suite uji deterministik `tests/v0562_web_live_todo_panel_and_ask_user.rs` (3 tes) beserta pagar `< 2.000` token awal; **seluruh sel pengukuran penerimaan live pada mesin produksi adalah pengukuran penerimaan oleh Muse**.

---

## Ringkasan Vonis Butir

- Butir 1 — LULUS: Live Todo Checklist Panel (`UiEvent::PlanSteps` -> SSE `event: plan` -> `session.plan[]` -> `.live-plan-panel`) dan `ask_user` interaktif Web UI (`WebChatRequest::ask_tx` -> SSE `ask_user_required` -> `.ask-user-card` -> `POST /api/runs/:runId/ask`) terintegrasi penuh di `assets/webui-spa.bin` (SPA statis murni), sementara `/plan` tetap murni toggle Plan Mode.
- Butir 2 — LULUS: Seluruh 4 perbaikan imutabilitas prompt cache ala Hermes (hapus `pruned_resume_readonly` per-langkah tanpa daftar kata manual, freeze `turn_frozen_env_facts` pada konteks >= 12K token, `browser_is_available()` untuk hint `browser`, dan pengecualian direktori build/internal `.svelte-kit`/`.local` di `RepoIndex`) diterapkan bersih tanpa regresi.
- Butir 3 — LULUS: Suite uji `tests/v0562_web_live_todo_panel_and_ask_user.rs` (3 tes) dan pagar anti-404 SPA (`v0542_embedded_sveltekit_spa_and_models_api`) lulus penuh di CI Linux & Windows x64 dengan pagar `< 2.000` token tetap terjaga.

---

## Tabel Regresi

| Metrik | Sebelum (v0.5.61) | Sesudah (v0.5.62) | Status |
|---|---:|---:|---|
| Unit & integration test CI Linux (`cargo test`) | 93 suite lulus | 94 suite (seluruh tes lulus, 0 gagal) | LULUS |
| Unit & integration test CI Windows x64 (`cargo test`) | 83 suite lulus | 84 suite (seluruh tes lulus, 0 gagal) | LULUS |
| Suite uji v0.5.62 (`v0562_web_live_todo_panel_and_ask_user`) | 0 tes | 3 tes (hidrasi `session.plan[]` + SSE `plan` + round-trip `ask_user` Web UI, verifikasi SPA & `< 2.000` token, imutabilitas prefiks resume tanpa daftar kata & eksklusi `.svelte-kit`/`.local` di `RepoIndex`) | LULUS |
| Pagu estimasi token awal tugas ringan (`token_efficiency_progressive` + `v0.5.62`) | < 2.000 token | < 2.000 token (lulus, 0 regresi) | LULUS |
| Penerimaan live #1 — Live Todo Panel & kartu `ask_user` tampil interaktif pada `selen.ryukomik.com` | Belum ada panel todo & `ask_user` masih non-interaktif di Web UI | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Penerimaan live #2 — sesi redesign panjang di Termux mempertahankan cache hit ~85–95% tanpa `prun=1..2` per langkah & tanpa aktivasi `browser` palsu | 18x `prun=1..2` + 2x cache break 40K token | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |

- Tidak diukur — Penerimaan live #1 — Live Todo Panel & kartu `ask_user` tampil interaktif pada `selen.ryukomik.com`: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0562_web_session_plan_hydration_live_sse_plan_and_interactive_ask_user`).
- Tidak diukur — Penerimaan live #2 — sesi redesign panjang di Termux mempertahankan cache hit ~85–95% tanpa `prun=1..2` per langkah & tanpa aktivasi `browser` palsu: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0562_hermes_prefix_immutability_without_keywords_and_repo_index_skips_build_artifacts`).

---

## Tidak Diubah

- Adaptasi Hermes `browser_exec` headless Chromium CDP (`v0.5.61`), incomplete-todo auto-nudge (`v0.5.60`), hidrasi `TodoStore` & 4 perbaikan audit Termux #2 (`v0.5.59`), SPA statis murni Web UI (`v0.5.58`), Smart Shell Compactor & Termux API (`v0.5.57`), serta manajemen sesi Web UI & Custom Slash Commands (`v0.5.56`): dipertahankan utuh.
- Pagar agent utama A+B <= 5.000 token/panggilan, mode TUI, Plain REPL, `selen web`, dan Telegram Gateway: tetap utuh tanpa regresi.
