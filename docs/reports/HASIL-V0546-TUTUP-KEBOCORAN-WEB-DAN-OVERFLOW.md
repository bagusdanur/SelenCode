# Laporan Rilis SelenCode v0.5.46 — Audit Menyeluruh: Hardening Keamanan Web/Sandbox/SSRF, Penghematan Cache & Output Reasoning, & Perbaikan Termux/Telegram

- **Versi rilis:** `v0.5.46`
- **Jumlah butir:** 3
- **Pembagian kerja:** pengembang menuntaskan audit menyeluruh 3 bidang: (1) keamanan Web UI (`check_csrf_origin` anti-CSRF cross-origin `403`, perbaikan Host IPv6 `[::1]:4320`, timeout baca HTTP 15/60 dtk + tolak EOF body terpotong + SSE keepalive 15 dtk), sandbox/tools (chained symlink 2-hop iteratif + fix Termux `/sdcard`, hardening readonly allowlist `run_shell` terhadap kutip/path absolut/`git branch`, redaksi rahasia YAML/HTTP header & `sessions.title`, anti-SSRF `git clone` & IPv6 metadata SearXNG, `ReadFile` anti-FIFO, `delete_session` atomik), (2) penghematan token/cache & anti-terpotong (`web_runner.rs` progressive toolsets + persist `Role::System`, menaikkan default `max_output_tokens` ke `16384` dan lantai otomatis `32768` untuk model reasoning seperti `neon-medium`/`thinking`, `cache_control` proxy Claude lokal + `tools.last()`, `BTreeMap` deterministik di `read_tracker` & `annotate_stale_reads_in_snapshot`, pemangkasan `Block::Image` base64 lama di TUI/Plain/Web, persistensi SQLite untuk `/compact` & emergency overflow & post-tool prune, cap baris `search_text` 500 char, event budget `review.rs`), dan (3) perbaikan Telegram/Termux (pembatalan & pembersihan `ask_user` basi, timeout unduh 120 dtk + retensi `tg_uploads`/`web_uploads`, `StagedSkill` `Arc` guard + `$PREFIX/tmp`); **seluruh sel pengukuran penerimaan live pada mesin produksi adalah pengukuran penerimaan oleh Muse**.

---

## Ringkasan Vonis Butir

- Butir 1 — LULUS: Hardening keamanan penuh pada `src/web/{auth,http,server,uploads}.rs`, `src/tools/{shell,file,web}.rs`, `src/security.rs`, `src/store.rs`, dan `src/skill_installer.rs` (anti-CSRF cross-origin `403`, HTTP timeout + SSE keepalive, IPv6 localhost, chained symlink iteratif + Termux `/sdcard`, blokir bypass kutip di `run_shell`, redaksi rahasia YAML/header & `sessions.title`, anti-SSRF `git clone` & IPv6 metadata, serta `delete_session` atomik).
- Butir 2 — LULUS: Penutupan kebocoran token, cache, dan batas output pada `src/app/{web_runner,session}.rs`, `src/agent/{loop,context,review}.rs`, `src/providers/openai.rs`, `src/config.rs`, `src/tools/{read_tracker,search}.rs`, dan `src/telegram.rs` (progressive toolsets + persist `Role::System` di `selen web`, `max_output_tokens` `16384` & lantai otomatis `32768` untuk model reasoning `neon`/`thinking`/`gemini-4`/`claude-4+`, `cache_control` proxy Claude lokal + `tools.last()`, `BTreeMap` deterministik, pangkas gambar base64 lama lintas mode, persistensi SQLite `/compact` & overflow, perbaikan `ask_user` & unduh 120 dtk Telegram).
- Butir 3 — LULUS: Suite uji `tests/v0546_web_leak_audit_fixes.rs` (5 tes menyeluruh mencakup seluruh perbaikan keamanan, cache, output reasoning, persistensi SQLite, retensi upload, dan pagar prompt awal `< 2.000` token) lulus di CI Linux & Windows x64 tanpa menambah crate baru.

---

## Tabel Regresi

| Metrik | Sebelum (v0.5.45) | Sesudah (v0.5.46) | Status |
|---|---:|---:|---|
| Unit & integration test CI Linux (`cargo test`) | 78 suite (360 tes lulus) | 79 suite (365 tes lulus, 0 gagal) | LULUS |
| Unit & integration test CI Windows x64 (`cargo test`) | 68 suite lulus | 69 suite (lulus, 0 gagal) | LULUS |
| Suite uji audit keamanan, cache & reasoning (`v0546_web_leak_audit_fixes`) | 0 tes | 5 tes (progressive `selen web`, emergency overflow persist, CSRF/IPv6/retensi, `max_output_tokens` 32768 + `cache_control` + image strip + secret title + `is_forbidden_command`, pagar `< 2.000`) | LULUS |
| Pagu estimasi token awal tugas ringan (`token_efficiency_progressive` + `v0546`) | < 2.000 token | < 2.000 token (lulus, 0 regresi) | LULUS |
| Penerimaan live #1 — `selen web` di Termux (`neon-medium`/thinking tidak mudah terpotong `length` & cache stabil lintas giliran) | default 8192 terpotong `length` & turn 1 muat 40+ tool | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Penerimaan live #2 — regresi agent utama A+B (≤ 5.000 token/panggilan), Resume E, dan Review 9.000 | lulus | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |

- Tidak diukur — Penerimaan live #1 — `selen web` di Termux (`neon-medium`/thinking tidak mudah terpotong `length` & cache stabil lintas giliran): pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0546_web_leak_audit_fixes`).
- Tidak diukur — Penerimaan live #2 — regresi agent utama A+B (≤ 5.000 token/panggilan), Resume E, dan Review 9.000: pengukuran penerimaan oleh Muse (pagu token awal `< 2.000` token diverifikasi di CI via `token_efficiency_progressive` & `v0546_web_leak_audit_fixes::main_agent_lean_prompt_cap_unchanged_v0546`).

---

## Tidak Diubah

- Unggah berkas Web UI (`.md`, `SKILL.md`, `.zip`, kode, gambar, `v0.5.45`), perbaikan modal izin & daftar sesi (`v0.5.44`), peluncur auto-open & fallback port (`v0.5.43`), bundel SPA SvelteKit tertanam (`v0.5.42`), penghematan cache (`v0.5.41`), dan pruning Hermes (`v0.5.39`): dipertahankan utuh.
- Pagar agent utama A+B ≤ 5.000 token/panggilan, mode TUI, Plain REPL, dan Telegram Gateway: tetap utuh tanpa regresi.
