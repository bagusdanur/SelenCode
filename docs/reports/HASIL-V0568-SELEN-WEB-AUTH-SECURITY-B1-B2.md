# Laporan Rilis SelenCode v0.5.68 — Perbaikan Total `selen web` (Auth Contract, Halaman Login Mandiri + S1/S2/S3/S4/S6, B1 Trace, B2/B2b Stop, & Selena Improvement Inline)

- **Versi rilis:** `v0.5.68`
- **Jumlah butir:** 5
- **Pembagian kerja:** pengembang menyelesaikan seluruh paket brief perbaikan `selen web` (`BRIEF-SELEN-WEB-GABUNGAN-FINAL.md` Bagian 1, 2, 3 + temuan Audit Keamanan S1/S2/S3/S4/S6 + penempatan inline Selena Improvement): (1) **Bagian 1 — Kontrak Auth & Fail-Visible Boot** (arah yang dipilih: menyatukan server Rust dengan seluruh kontrak `/api/*` SPA tertanam sekaligus menambal fail-visible boot di `index.html` + `nodes/2` + `nodes/3` agar tidak pernah terjadi layar hitam senyap, dengan uji sapuan kontrak nol-404 otomatis di CI); (2) **Bagian 2 — Halaman `/login` Mandiri Moonlit + S1/S2/S3/S4/S6** (`src/web/login_page.rs`, `src/store.rs` tabel `web_auth_sessions`, `src/web/auth.rs`, `src/web/http.rs`, `src/web/server.rs`, `src/app/web_runner.rs` `--rotate-token` / `--token-file`): halaman login tersendiri tanpa memuat bundel aplikasi utama sebelum autentikasi, sesi server-side acak 256-bit yang langsung dicabut saat logout/rotasi (S1), rate limiter terkunci pada `CF-Connecting-IP`/peer tanpa bypass XFF + proteksi brute-force Bearer/Cookie (S2), cookie `HttpOnly; Secure; SameSite=Lax; Max-Age=604800` (S3), header `Content-Security-Policy` (`frame-ancestors 'none'`) + `X-Frame-Options: DENY` + `Strict-Transport-Security` + `Referrer-Policy` (S4), serta HTTP 413 rapi untuk body JSON > 2 MiB (S6); (3) **Bagian 3 B1 — Siklus Hidup Trace Tool & Trace Riwayat**: `ToolEvent` akhir memakai ulang `id` entri `running` yang cocok (update in-place, nol entri "Berjalan" yatim) + ekstraksi `toolEvents` historis pada `handle_session_detail`; (4) **Bagian 3 B2 + B2b + Minor**: tombol Stop menyimpan keluaran parsial assistant + penanda `> *[Dibatalkan oleh pengguna]*` ke SQLite & UI, `run_start` & `/cancel` mengikat `dbSessionId` agar sesi tidak pernah terbelah diam-diam, dan `format_human_provider_error` mengubah JSON error upstream mentah menjadi pesan manusiawi; (5) **Selena Improvement Inline**: menempelkan setiap catatan `💾 Selena improvement:` tepat di bawah pesan asisten pemicunya berdasarkan `covered_msg_count` dan menonaktifkan strip mengambang permanen di level sesi.

---

## Ringkasan Vonis Butir

- Butir 1 — LULUS: Kontrak `/api/auth/me` (401 JSON tanpa login, 200 JSON terautentikasi) dan seluruh 15+ rute `/api/*` SPA tertanam lulus sapuan uji kontrak nol-404 (`v0568_frontend_server_api_contract_zero_404s`) beserta guard gagal-terlihat di `index.html`, `nodes/2`, dan `nodes/3`.
- Butir 2 — LULUS: Halaman `/login` mandiri Moonlit (`src/web/login_page.rs`), sesi server-side `web_auth_sessions` dengan pencabutan logout & rotasi token `--rotate-token` (S1), rate limiter anti-bypass XFF + proteksi Bearer/Cookie (S2), cookie `Secure` 7 hari (S3), CSP + `X-Frame-Options: DENY` + HSTS (S4), dan 413 rapi untuk body > 2 MiB (S6) terverifikasi penuh (`v0568_standalone_login_s1_revocable_sessions_s2_ratelimit_s3_s4_s6`).
- Butir 3 — LULUS: B1 selesai di sumbernya — `handle_chat_stream` memperbarui entri `running` in-place dengan `id` yang sama, menutup sisa `running` saat terminal, dan `handle_session_detail` mengekstrak Trace riwayat (`v0568_b1_trace_zero_orphan_running_history_and_inline_selena_improvement`).
- Butir 4 — LULUS: B2 & B2b + galat manusiawi — `handle_cancel` menyimpan teks parsial + `[Dibatalkan oleh pengguna]` ke SQLite dan mengembalikan `dbSessionId` + `assistantMessage`; `run_start` mengikat `dbSessionId` sejak awal; `format_human_provider_error` menyembunyikan JSON mentah upstream (`v0568_b2_stop_preserves_partial_in_db_and_b2b_keeps_session_id`, `v0568_human_readable_provider_error_hides_raw_upstream_json`).
- Butir 5 — LULUS: Catatan `💾 Selena improvement:` menempel inline tepat di bawah pesan asisten pemicunya (live maupun riwayat) dan strip mengambang permanen `session.improvements` dinonaktifkan; seluruh suite CI Linux & Windows x64 lulus penuh.

---

## Tabel Regresi

| Metrik | Sebelum (v0.5.67) | Sesudah (v0.5.68) | Status |
|---|---:|---:|---|
| Unit & integration test CI Linux (`cargo test`) | 99 suite lulus | 100 suite (seluruh tes lulus, 0 gagal) | LULUS |
| Unit & integration test CI Windows x64 (`cargo test`) | 89 suite lulus | 90 suite (seluruh tes lulus, 0 gagal) | LULUS |
| Suite uji v0.5.68 (`v0568_web_auth_security_contract_b1_b2`) | 0 tes | 5 tes (kontrak nol-404, login mandiri + S1/S2/S3/S4/S6, B1 Trace + Selena improvement inline, B2/B2b Stop + DB, & error manusiawi) | LULUS |
| Penerimaan live #1 — Halaman login baru, rotasi token, S1–S4 di `https://selen.ryukomik.com` | Layar hitam 404 `/api/auth/me`, cookie = token master, XFF bypass 429 | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Penerimaan live #2 — B1 nol entri "Berjalan" +60s & B2/B2b Stop simpan parsial + 1 sesi utuh (Playwright) | Entri "Berjalan" yatim & Stop hapus parsial + belah sesi | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |

- Tidak diukur — Penerimaan live #1 — Halaman login baru, rotasi token, S1–S4 di `https://selen.ryukomik.com`: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0568_frontend_server_api_contract_zero_404s` & `v0568_standalone_login_s1_revocable_sessions_s2_ratelimit_s3_s4_s6`).
- Tidak diukur — Penerimaan live #2 — B1 nol entri "Berjalan" +60s & B2/B2b Stop simpan parsial + 1 sesi utuh (Playwright): pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0568_b1_trace_zero_orphan_running_history_and_inline_selena_improvement` & `v0568_b2_stop_preserves_partial_in_db_and_b2b_keeps_session_id`).

---

## Tidak Diubah

- Gateway Telegram produksi (`selencode-telegram.service`), mode TUI, Plain REPL, `browser_exec` CDP, serta perbaikan Selena Improvement `v0.5.66`–`v0.5.67` (model override sesi, watermark compaction, headroom Call #1, pemangkasan memory): dipertahankan utuh tanpa regresi.
- Akses localhost langsung (`127.0.0.1` / `localhost` tanpa header proxy), allowlist workspace dengan kanonikalisasi symlink, sanitasi upload 15 MiB, dan mekanisme reattach reload di tengah run: tetap utuh.
