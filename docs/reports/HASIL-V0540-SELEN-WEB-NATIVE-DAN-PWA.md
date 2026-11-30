# Laporan Rilis SelenCode v0.5.40 — Fase W3: Mode `selen web` Native + PWA Tertanam di Binary

- **Versi rilis:** `v0.5.40`
- **Jumlah butir:** 3
- **Pembagian kerja:** pengembang menanamkan mode **`selen web`** native langsung di dalam binary Rust `selen` (`src/web/` + `src/app/web_runner.rs` + CLI `Commands::Web`) tanpa dependensi Node.js maupun crate tambahan, lengkap dengan server HTTP/1.1 + SSE in-process, autentikasi non-localhost (`SELEN_WEBUI_TOKEN`), validasi allowlist workspace, dialog approval interaktif via kanal oneshot, tampilan `💾 Selena improvement:`, serta Web UI + manifest/Service Worker PWA tertanam (dan dukungan `--ui-dir` opsional), sekaligus menambah suite uji `tests/v0540_selen_web_pwa.rs`; **seluruh sel pengukuran penerimaan live pada mesin produksi adalah pengukuran penerimaan oleh Muse**.

---

## Ringkasan Vonis Butir

- Butir 1 — LULUS: Subperintah CLI baru **`selen web [--host 127.0.0.1] [--port 4320] [--token <TOK>] [--ui-dir <DIR>] [--workspace <DIR>]`** (`src/app/cli.rs`, `src/main.rs`, `src/app/web_runner.rs`) menjalankan server HTTP/1.1 + SSE murni berbasis Tokio (`src/web/http.rs`, `src/web/server.rs`) yang terhubung langsung in-process ke `run_turn_ui_mode`, `Approver::channel`, `run_background_review`, dan SQLite `Store` (`list_all_sessions_with_counts`, `list_session_improvements` di `src/store.rs`) tanpa spawning subprocess CLI dan tanpa Node.js.
- Butir 2 — LULUS: Penegakan keamanan & PWA penuh (`src/web/auth.rs`, `src/web/workspace.rs`, `src/web/ui_assets.rs`):
  - Akses localhost langsung lolos tanpa hambatan; akses non-localhost (proxy/tunnel dengan `CF-Connecting-IP`/`X-Forwarded-For` atau non-loopback) **diblokir `403`** bila `SELEN_WEBUI_TOKEN` belum diatur, dan diarahkan ke `/login` (`303`) / `401` API bila belum terautentikasi lewat cookie `selen_auth` (`HttpOnly; SameSite=Lax`, verifikasi constant-time) atau `Authorization: Bearer`.
  - Allowlist workspace (`discover_allowed_workspaces`, `resolve_allowed_workspace`) tervalidasi kanonis (`normalize_sandbox_path`) menolak path traversal maupun direktori di luar allowlist (`403`).
  - Aset PWA tertanam (`/`, `/login`, `/manifest.webmanifest`, `/sw.js`, `/favicon.svg`) siap pasang di Android/Windows/Linux, dengan override `--ui-dir` opsional untuk menyajikan bundel statis eksternal.
- Butir 3 — LULUS: Suite uji integrasi `tests/v0540_selen_web_pwa.rs` (5 tes end-to-end TCP HTTP + SSE + approval interaktif + improvement + auth + allowlist + penjaga prompt awal `< 2.000` token) terdaftar di CI Linux & Windows x64 tanpa menambah dependensi crate baru di `Cargo.toml`/`Cargo.lock`.

---

## Tabel Regresi

| Metrik | Sebelum (v0.5.39) | Sesudah (v0.5.40) | Status |
|---|---:|---:|---|
| Unit & integration test CI Linux (`cargo test`) | 72 suite (340 tes lulus) | 73 suite (345 tes lulus, 0 gagal) | LULUS |
| Unit & integration test CI Windows x64 (`cargo test`) | 62 suite lulus | 63 suite (lulus, 0 gagal) | LULUS |
| Suite uji `selen web` + PWA (`v0540_selen_web_pwa`) | 0 tes | 5 tes end-to-end HTTP/SSE/Auth/Allowlist/PWA (lulus, 0 gagal) | LULUS |
| Pagu estimasi token awal tugas ringan (`token_efficiency_progressive` + `v0540`) | < 2.000 token | < 2.000 token (lulus, 0 regresi) | LULUS |
| Penerimaan live #1 — `selen web` native di box / Termux + install PWA Android | belum ada di binary | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Penerimaan live #2 — regresi agent utama A+B (≤ 5.000 token/panggilan), Resume E, dan Review 9.000 | lulus | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |

- Tidak diukur — Penerimaan live #1 — `selen web` native di box / Termux + install PWA Android: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0540_selen_web_pwa`).
- Tidak diukur — Penerimaan live #2 — regresi agent utama A+B (≤ 5.000 token/panggilan), Resume E, dan Review 9.000: pengukuran penerimaan oleh Muse (pagu token awal `< 2.000` token diverifikasi di CI via `token_efficiency_progressive` dan `v0540_selen_web_pwa::main_agent_lean_prompt_cap_unchanged_v0540`).

---

## Tidak Diubah

- Seluruh mekanisme agent loop, pruning Hermes asli `v0.5.39` (`reanchor_current_turn_user_idx` + `LEAN_TAIL_KEEP_TOOL_ROUNDS = 6`), anti-macet `v0.5.38`, serta Addendum Review/Fork `9.000` / `27.000`: tidak diubah.
- Pagar agent utama A+B ≤ 5.000 token/panggilan, mode TUI, Plain REPL, dan Telegram Gateway: tetap utuh tanpa regresi.
