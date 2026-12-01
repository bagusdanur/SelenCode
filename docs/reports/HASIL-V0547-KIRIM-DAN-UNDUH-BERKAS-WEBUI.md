# Laporan Rilis SelenCode v0.5.47 — Unduh Berkas (`send_file` Web UI), Modal Izin Scrollable Anti-Oversize, & Re-Attach Run Aktif Pasca-Refresh

- **Versi rilis:** `v0.5.47`
- **Jumlah butir:** 3
- **Pembagian kerja:** pengembang menuntaskan tiga peningkatan inti `selen web`: (1) pengiriman & unduhan berkas lintas mode Web UI (`SendFile` mendukung `ctx.web_file_tx` dan direktori skills pengguna `<config_dir>/selencode/skills/` selain `<data_dir>/selencode/skills/`, SSE `file_ready` + `done.assistantMessage.files`, endpoint `GET /api/files/download?id=...` & `?path=...&cwd=...` dengan batas 50 MB + blokir `is_secret_file` + traversal `403`, kartu unduhan `[⬇ Unduh]` & pratinjau gambar di SvelteKit Web UI, serta aktivasi kata kunci progressive toolset `kirim ppt`/`kirim skill`/`unduh file`), (2) perbaikan modal izin oversize di layar HP (`ApprovalDialog.svelte` berstruktur header + body scrollable `max-height: min(86dvh, 660px)` + footer tombol `Tolak` / `Izinkan Semua` / `Izinkan` selalu menempel terlihat di bawah + ringkasan perintah panjang dengan tombol `Lihat penuh`), serta (3) ketahanan refresh browser (`ActiveRun` coordinator dipisah dari soket HTTP SSE sehingga refresh/putus jaringan tidak mematikan pekerjaan Selena maupun permintaan approval yang sedang menunggu, endpoint `GET /api/runs/active` & `GET /api/runs/:runId/stream` dengan replay snapshot deterministik berbasis `seq`, auto-reattach di `onMount`, dan peringatan `beforeunload`); **seluruh sel pengukuran penerimaan live pada mesin produksi adalah pengukuran penerimaan oleh Muse**.

---

## Ringkasan Vonis Butir

- Butir 1 — LULUS: Pengiriman & unduhan berkas Web UI (`src/tools/send_file.rs`, `src/tools/mod.rs`, `src/tools/toolsets.rs`, `src/app/web_runner.rs`, `src/web/server.rs`, `assets/webui-spa.bin`) menyajikan kartu unduhan `[⬇ Unduh]` untuk `.pptx`, `SKILL.md`, arsip, dan gambar melalui `GET /api/files/download` sambil tetap memblokir berkas rahasia (`.env`, `config.toml`) dan path traversal (`403`).
- Butir 2 — LULUS: Modal izin scrollable anti-oversize (`ApprovalDialog.svelte`) dengan footer tombol aksi sticky (`Tolak`, `Izinkan Semua`, `Izinkan`) dan ketahanan refresh browser melalui coordinator run terpisah (`GET /api/runs/active` + `GET /api/runs/:runId/stream` + auto-reattach Web UI) mencegah hilangnya pekerjaan aktif maupun permintaan izin yang tertunda.
- Butir 3 — LULUS: Suite uji `tests/v0547_web_send_file_and_download.rs` (4 tes menyeluruh: `send_file` Web UI + unduhan biner identik + blokir `.env`/traversal `403`, simulasi putus koneksi/refresh di tengah approval + re-attach sampai `done`, aktivasi kata kunci `tg_files`, dan pagar prompt awal `< 2.000` token) lulus di CI Linux & Windows x64 tanpa menambah crate baru.

---

## Tabel Regresi

| Metrik | Sebelum (v0.5.46) | Sesudah (v0.5.47) | Status |
|---|---:|---:|---|
| Unit & integration test CI Linux (`cargo test`) | 79 suite (365 tes lulus) | 80 suite (369 tes lulus, 0 gagal) | LULUS |
| Unit & integration test CI Windows x64 (`cargo test`) | 69 suite lulus | 70 suite (lulus, 0 gagal) | LULUS |
| Suite uji kirim berkas & ketahanan refresh (`v0547_web_send_file_and_download`) | 0 tes | 4 tes (`send_file` Web UI + `/api/files/download`, blokir `.env`/traversal `403`, disconnect-refresh + re-attach approval `done`, kata kunci `tg_files`, pagar `< 2.000`) | LULUS |
| Pagu estimasi token awal tugas ringan (`token_efficiency_progressive` + `v0547`) | < 2.000 token | < 2.000 token (lulus, 0 regresi) | LULUS |
| Penerimaan live #1 — `selen web` di HP/Termux (modal izin tidak oversize, refresh tidak hilangkan run/approval, unduh `.pptx`/`SKILL.md` 1 klik) | `send_file` khusus Telegram, modal oversize, refresh matikan run | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Penerimaan live #2 — regresi agent utama A+B (≤ 5.000 token/panggilan), Resume E, dan Review 9.000 | lulus | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |

- Tidak diukur — Penerimaan live #1 — `selen web` di HP/Termux (modal izin tidak oversize, refresh tidak hilangkan run/approval, unduh `.pptx`/`SKILL.md` 1 klik): pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0547_web_send_file_and_download`).
- Tidak diukur — Penerimaan live #2 — regresi agent utama A+B (≤ 5.000 token/panggilan), Resume E, dan Review 9.000: pengukuran penerimaan oleh Muse (pagu token awal `< 2.000` token diverifikasi di CI via `token_efficiency_progressive` & `v0547_web_send_file_and_download::main_agent_lean_prompt_cap_unchanged_v0547`).

---

## Tidak Diubah

- Hardening keamanan, penghematan token/cache, dan lantai output reasoning `32768` (`v0.5.46`), unggah berkas Web UI (`v0.5.45`), perbaikan daftar sesi & approval (`v0.5.44`), peluncur auto-open & fallback port (`v0.5.43`), serta bundel SPA SvelteKit tertanam (`v0.5.42`): dipertahankan utuh.
- Pagar agent utama A+B ≤ 5.000 token/panggilan, mode TUI, Plain REPL, dan Telegram Gateway: tetap utuh tanpa regresi.
