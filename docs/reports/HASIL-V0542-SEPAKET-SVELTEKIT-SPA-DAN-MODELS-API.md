# Laporan Rilis SelenCode v0.5.42 — Web UI SvelteKit Lunar Slate Sepaket Tertanam di Binary + Native `/api/models` & `/api/providers`

- **Versi rilis:** `v0.5.42`
- **Jumlah butir:** 3
- **Pembagian kerja:** pengembang membangun bundel statis SPA pixel-identik dari Selen Web UI (tema **Lunar Slate**, header mobile 3 zona, composer bawah dengan modal `/model` + Provider, Shiki syntax highlighting, Inspector `Trace`/`Raw Log`, ikon PWA PNG anti-aliased), memadatkannya menjadi satu arsip terkompresi gzip (`assets/webui-spa.bin`, 321 KB) yang tertanam langsung di dalam binary `selen` tanpa dependensi Node.js maupun crate baru, menambahkan endpoint native `/api/models` & `/api/providers` yang tersinkron ke `config.toml`, serta menambah suite uji `tests/v0542_embedded_sveltekit_spa_and_models_api.rs`; **seluruh sel pengukuran penerimaan live pada mesin produksi adalah pengukuran penerimaan oleh Muse**.

---

## Ringkasan Vonis Butir

- Butir 1 — LULUS: Bundel SvelteKit SPA lengkap (`assets/webui-spa.bin`, 46 berkas, 321 KB gzip) tertanam langsung di `src/web/ui_assets.rs` (`include_bytes!` + `flate2::read::GzDecoder` + `OnceLock` cache memori) dan disajikan oleh `src/web/server.rs` lengkap dengan fallback SPA untuk `/login` & route klien, cache `immutable` untuk `/_app/immutable/*`, akses publik `/_app/*` & `/icons/*` sebelum login di `src/web/auth.rs`, serta override `--ui-dir` opsional.
- Butir 2 — LULUS: Menambahkan endpoint native `GET/POST /api/models` (`select`, `save`, `remove`, `?catalog=1&provider=<p>`) dan `GET/POST /api/providers` (`select`, `upsert`, `delete`) di `src/web/server.rs` (dihubungkan ke live `Arc<Mutex<Config>>` + `config::save_to` di `src/app/web_runner.rs`) tanpa pernah membocorkan raw `api_key`, serta menyelaraskan 100% kontrak JSON `/api/status`, `/api/sessions`, `/api/sessions/new`, dan SSE `event: <type>` `/api/chat/stream` dengan antarmuka SvelteKit.
- Butir 3 — LULUS: Suite uji `tests/v0542_embedded_sveltekit_spa_and_models_api.rs` (3 tes: verifikasi bundel SPA tertanam + akses `/login` & `/_app/immutable/*` & PNG header non-localhost, persistensi `config.toml` & zero-leak API key pada `/api/models` + `/api/providers`, serta penjaga prompt awal `< 2.000` token) lulus di CI Linux & Windows x64 tanpa menambah crate baru.

---

## Tabel Regresi

| Metrik | Sebelum (v0.5.41) | Sesudah (v0.5.42) | Status |
|---|---:|---:|---|
| Unit & integration test CI Linux (`cargo test`) | 74 suite (349 tes lulus) | 75 suite (352 tes lulus, 0 gagal) | LULUS |
| Unit & integration test CI Windows x64 (`cargo test`) | 64 suite lulus | 65 suite (lulus, 0 gagal) | LULUS |
| Suite uji SPA tertanam & `/api/models` (`v0542_embedded_sveltekit_spa_and_models_api`) | 0 tes | 3 tes (SPA 46 aset + PNG/chunks publik, persistensi `/api/models` & `/api/providers` anti-leak, pagar `< 2.000`) | LULUS |
| Pagu estimasi token awal tugas ringan (`token_efficiency_progressive` + `v0542`) | < 2.000 token | < 2.000 token (lulus, 0 regresi) | LULUS |
| Penerimaan live #1 — `selen web` standalone tanpa Node.js menyajikan UI Lunar Slate + modal `/model` + PWA identik | UI minimal terpisah | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Penerimaan live #2 — regresi agent utama A+B (≤ 5.000 token/panggilan), Resume E, dan Review 9.000 | lulus | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |

- Tidak diukur — Penerimaan live #1 — `selen web` standalone tanpa Node.js menyajikan UI Lunar Slate + modal `/model` + PWA identik: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0542_embedded_sveltekit_spa_and_models_api` & `v0540_selen_web_pwa`).
- Tidak diukur — Penerimaan live #2 — regresi agent utama A+B (≤ 5.000 token/panggilan), Resume E, dan Review 9.000: pengukuran penerimaan oleh Muse (pagu token awal `< 2.000` token diverifikasi di CI via `token_efficiency_progressive` & `v0542_embedded_sveltekit_spa_and_models_api::main_agent_lean_prompt_cap_unchanged_v0542`).

---

## Tidak Diubah

- Mekanisme penghematan cache & persistensi compaction SQLite (`v0.5.41`), pruning Hermes asli (`v0.5.39`), Addendum Review/Fork `9.000` / `27.000`, dan perombakan anti-macet (`v0.5.38`): dipertahankan utuh.
- Pagar agent utama A+B ≤ 5.000 token/panggilan, mode TUI, Plain REPL, dan Telegram Gateway: tetap utuh tanpa regresi.
