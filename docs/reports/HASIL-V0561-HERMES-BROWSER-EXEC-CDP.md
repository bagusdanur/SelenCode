# Laporan Rilis SelenCode v0.5.61 — Lightweight Zero-Dep Chromium CDP `browser_exec` (Adaptasi Hermes)

- **Versi rilis:** `v0.5.61`
- **Jumlah butir:** 3
- **Pembagian kerja:** pengembang mengadaptasi pola **`browser_exec` ala Hermes** secara super ringan langsung di Rust tanpa menambah satu pun crate eksternal maupun unduhan Playwright 300 MB: (1) menambahkan modul `src/tools/browser.rs` dengan klien WebSocket RFC-6455 murni (`CdpWsClient`) untuk berbicara langsung ke Chrome DevTools Protocol (CDP), `BrowserSessionManager` pada `Ctx` yang menjaga sesi tab/cookie antar panggilan dengan pembersihan otomatis (idle timeout 3 menit + `Drop` anti Chromium zombie), 3 mode koneksi otomatis (`SELEN_BROWSER_CDP_URL` untuk sambung Chrome/VPS dari Termux, auto-launch headless Chromium/Chrome/Edge lokal, atau fallback jelas ke `fetch_url`), serta eksekusi batch `actions[]` (`goto`, `wait`, `snapshot` interaktif ringkas, `click`, `fill`, `select`, `press`, `scroll`, `extract_text`, `extract_links`, `screenshot` PNG ke `.selencode/previews/`, `eval`, `close`) lengkap dengan SSRF guard `validate_browser_url`, redaksi secret otomatis, dan pagu output ketat 8.000 char; (2) mendaftarkan `BrowserExec` ke `default_registry` (`src/tools/mod.rs`), toolset on-demand `browser` (`src/tools/toolsets.rs`, 0 token pada prompt biasa, aktif otomatis pada prompt interaksi browser), serta memblokirnya pada `is_status_query_blocked_tool` (`src/agent/loop.rs`); dan (3) menambahkan suite uji deterministik `tests/v0561_hermes_browser_exec_cdp.rs` (3 tes termasuk mock server WebSocket CDP RFC-6455 nyata) beserta pagar `< 2.000` token awal; **seluruh sel pengukuran penerimaan live pada mesin produksi adalah pengukuran penerimaan oleh Muse**.

---

## Ringkasan Vonis Butir

- Butir 1 — LULUS: `src/tools/browser.rs` (`CdpWsClient`, `BrowserSessionManager`, `BrowserExec`, `validate_browser_url`, `decode_base64`) menghadirkan otomasi browser headless Chromium via CDP tanpa dependensi crate tambahan, hemat token lewat eksekusi batch + snapshot interaktif ringkas, dan aman dari SSRF/kebocoran secret.
- Butir 2 — LULUS: Toolset `browser` terintegrasi on-demand di `src/tools/toolsets.rs` & `src/tools/mod.rs` (0 overhead token pada prompt biasa, aktif otomatis pada prompt interaksi browser) dan diblokir pada pertanyaan status murni (`src/agent/loop.rs`).
- Butir 3 — LULUS: Suite uji `tests/v0561_hermes_browser_exec_cdp.rs` (3 tes termasuk uji batch end-to-end atas mock server CDP WebSocket RFC-6455 lokal) terdaftar di CI Linux & Windows x64 dan lulus penuh bersama seluruh suite regresi dengan pagar `< 2.000` token tetap terjaga.

---

## Tabel Regresi

| Metrik | Sebelum (v0.5.60) | Sesudah (v0.5.61) | Status |
|---|---:|---:|---|
| Unit & integration test CI Linux (`cargo test`) | 92 suite lulus | 93 suite (seluruh tes lulus, 0 gagal) | LULUS |
| Unit & integration test CI Windows x64 (`cargo test`) | 82 suite lulus | 83 suite (seluruh tes lulus, 0 gagal) | LULUS |
| Suite uji v0.5.61 (`v0561_hermes_browser_exec_cdp`) | 0 tes | 3 tes (SSRF guard + base64 round-trip, batch `browser_exec` atas mock CDP WS RFC-6455 nyata + screenshot PNG + redaksi secret, progressive disclosure toolset `browser` + `< 2.000` token) | LULUS |
| Pagu estimasi token awal tugas ringan (`token_efficiency_progressive` + `v0.5.61`) | < 2.000 token | < 2.000 token (lulus, 0 regresi) | LULUS |
| Penerimaan live #1 — `browser_exec` membuka halaman nyata lewat `/usr/bin/chromium` headless di VPS, mengambil snapshot interaktif & screenshot PNG | Belum ada tool otomasi browser CDP | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Penerimaan live #2 — `keep_session=false` / `close` menutup proses Chromium bersih tanpa proses zombie tertinggal di RAM | Belum ada sesi browser CDP | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |

- Tidak diukur — Penerimaan live #1 — `browser_exec` membuka halaman nyata lewat `/usr/bin/chromium` headless di VPS, mengambil snapshot interaktif & screenshot PNG: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0561_browser_exec_batch_actions_over_real_rfc6455_cdp_ws`).
- Tidak diukur — Penerimaan live #2 — `keep_session=false` / `close` menutup proses Chromium bersih tanpa proses zombie tertinggal di RAM: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0561_browser_exec_batch_actions_over_real_rfc6455_cdp_ws` & `BrowserSessionManager::close`).

---

## Tidak Diubah

- Hermes incomplete-todo auto-nudge terpagar (`v0.5.60`), hidrasi `TodoStore` lintas restart & 4 perbaikan audit Termux #2 (`v0.5.59`), SPA statis murni Web UI (`v0.5.58`), Smart Shell Compactor & Termux API (`v0.5.57`), manajemen sesi Web UI & Custom Slash Commands (`v0.5.56`), serta checkpoint disk `/undo` & Live Reasoning (`v0.5.55`): dipertahankan utuh.
- Pagar agent utama A+B <= 5.000 token/panggilan, mode TUI, Plain REPL, `selen web`, dan Telegram Gateway: tetap utuh tanpa regresi.
