# Laporan Rilis SelenCode v0.5.43 — `selen web` Auto-Open Browser (Termux/Desktop), Smart Port Fallback, & Shortcut Interaktif

- **Versi rilis:** `v0.5.43`
- **Jumlah butir:** 3
- **Pembagian kerja:** pengembang menambahkan modul peluncur lintas platform `src/web/launcher.rs` (auto-open browser pada Termux via `termux-open-url` dengan fallback Android `am start`, Windows `cmd /C start`, macOS `open`, dan Linux desktop `xdg-open`, otomatis nonaktif di SSH/headless atau via `--no-open`), fallback port otomatis `4320..=4330` saat `--port` tidak dikunci eksplisit, deteksi IP LAN IPv4 murni stdlib untuk `--host 0.0.0.0`, shortcut interaktif `[o]` buka browser ulang & `[q]` berhenti di TTY, serta suite uji `tests/v0543_web_launcher_and_port_fallback.rs`; **seluruh sel pengukuran penerimaan live pada mesin produksi adalah pengukuran penerimaan oleh Muse**.

---

## Ringkasan Vonis Butir

- Butir 1 — LULUS: Modul `src/web/launcher.rs` menentukan urutan perintah buka-browser per platform (`termux-open-url` + fallback `am start --user 0 -a android.intent.action.VIEW -d <url>` di Termux Android, `cmd /C start` di Windows, `open` di macOS, `xdg-open` di Linux desktop) dan aman melewati auto-open di sesi SSH maupun server Linux headless tanpa menimbulkan error.
- Butir 2 — LULUS: `selen web` di `src/app/cli.rs`, `src/main.rs`, dan `src/app/web_runner.rs` mendukung `--port` opsional dengan fallback otomatis `4320..=4330` bila port default sedang dipakai, flag `--no-open`, normalisasi `--host localhost`, tampilan URL `Local` (`127.0.0.1`) + `Network` (IP LAN IPv4 saat `--host 0.0.0.0`), serta perintah cepat `[o]` buka browser & `[q]` berhenti khusus saat dijalankan di terminal interaktif (TTY).
- Butir 3 — LULUS: Suite uji `tests/v0543_web_launcher_and_port_fallback.rs` (3 tes: resolusi perintah browser Termux/Windows/macOS/Linux/headless/SSH, URL lokal/LAN + kandidat port + banner startup, serta pagar prompt awal `< 2.000` token) lulus di CI Linux & Windows x64 tanpa menambah crate baru.

---

## Tabel Regresi

| Metrik | Sebelum (v0.5.42) | Sesudah (v0.5.43) | Status |
|---|---:|---:|---|
| Unit & integration test CI Linux (`cargo test`) | 75 suite (352 tes lulus) | 76 suite (355 tes lulus, 0 gagal) | LULUS |
| Unit & integration test CI Windows x64 (`cargo test`) | 65 suite lulus | 66 suite (lulus, 0 gagal) | LULUS |
| Suite uji peluncur Web UI & port fallback (`v0543_web_launcher_and_port_fallback`) | 0 tes | 3 tes (auto-open Termux/desktop/SSH, URL lokal+LAN & port fallback `4320..=4330`, pagar `< 2.000`) | LULUS |
| Pagu estimasi token awal tugas ringan (`token_efficiency_progressive` + `v0543`) | < 2.000 token | < 2.000 token (lulus, 0 regresi) | LULUS |
| Penerimaan live #1 — `selen web` langsung membuka browser di Termux/desktop & fallback port otomatis saat 4320 dipakai | buka manual + gagal jika 4320 sibuk | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Penerimaan live #2 — regresi agent utama A+B (≤ 5.000 token/panggilan), Resume E, dan Review 9.000 | lulus | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |

- Tidak diukur — Penerimaan live #1 — `selen web` langsung membuka browser di Termux/desktop & fallback port otomatis saat 4320 dipakai: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0543_web_launcher_and_port_fallback`).
- Tidak diukur — Penerimaan live #2 — regresi agent utama A+B (≤ 5.000 token/panggilan), Resume E, dan Review 9.000: pengukuran penerimaan oleh Muse (pagu token awal `< 2.000` token diverifikasi di CI via `token_efficiency_progressive` & `v0543_web_launcher_and_port_fallback::main_agent_lean_prompt_cap_unchanged_v0543`).

---

## Tidak Diubah

- Bundel SvelteKit Lunar Slate SPA + PWA tertanam (`assets/webui-spa.bin`), native `/api/models` & `/api/providers` (`v0.5.42`), penghematan cache & persistensi compaction SQLite (`v0.5.41`), dan pruning Hermes (`v0.5.39`): dipertahankan utuh.
- Pagar agent utama A+B ≤ 5.000 token/panggilan, mode TUI, Plain REPL, dan Telegram Gateway: tetap utuh tanpa regresi.
