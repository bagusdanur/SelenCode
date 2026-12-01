# Laporan Rilis SelenCode v0.5.52 — Persistent Shell Session & Lightweight Visual Preview

- **Versi rilis:** `v0.5.52`
- **Jumlah butir:** 3
- **Pembagian kerja:** pengembang menyelesaikan Tahap 3 (tahap akhir paket paritas Hermes/DeepSeek Harness) tanpa menambah satu pun crate berat: (1) Persistent Shell Session (`src/tools/shell_session.rs` — toolset opsional `shell_session`: `shell_session_open`, `shell_session_exec`, `shell_session_list`, `shell_session_close`) yang mempertahankan `cwd`, `export` env var, dan `venv`/`conda` lintas perintah pada Linux/Termux & Windows dengan penanda sentinel unik, redaksi rahasia, batas 6 sesi aktif, pembersihan `Drop`, serta gerbang sandbox & approval penuh, (2) Lightweight Visual Preview (`src/tools/visual_preview.rs` — toolset opsional `visual_preview`: `visual_preview`) yang merender berkas `.html`/`.htm`/`.svg`, URL / dev-server localhost, maupun slide `.pptx`/`.odp`/`.pdf` ke PNG di `.selencode/previews/` menggunakan utilitas host (`chromium`/`chrome`/`msedge` atau `libreoffice` + `pdftoppm`) untuk QA visual langsung lewat `read_file` vision atau kirim lewat `send_file` (dilengkapi proteksi `.env`, path traversal, dan anti-SSRF metadata IP), serta (3) pendaftaran progressive disclosure di `src/tools/toolsets.rs` agar beban token prompt awal ringan tetap 0 byte (`< 2.000` token); **seluruh sel pengukuran penerimaan live pada mesin produksi adalah pengukuran penerimaan oleh Muse**.

---

## Ringkasan Vonis Butir

- Butir 1 — LULUS: Persistent Shell Session (`shell_session_open`, `shell_session_exec`, `shell_session_list`, `shell_session_close`) mempertahankan `cwd` & env var lintas panggilan di Linux & Windows, memblokir perintah destruktif, dan membersihkan proses anak pada `Drop` tanpa crate PTY tambahan.
- Butir 2 — LULUS: Lightweight Visual Preview (`visual_preview`) mendeteksi headless browser / LibreOffice+`pdftoppm` secara aman, menegakkan sandbox path, blokir `.env`, blokir SSRF metadata IP, serta approval wajib untuk URL, lalu menghasilkan PNG siap diperiksa lewat `read_file`.
- Butir 3 — LULUS: Suite uji `tests/v0552_shell_session_and_visual_preview.rs` (3 tes integrasi lintas Linux & Windows) lulus di CI Linux & Windows x64 dengan pagar prompt awal `< 2.000` token tetap terjaga (0 regresi).

---

## Tabel Regresi

| Metrik | Sebelum (v0.5.51) | Sesudah (v0.5.52) | Status |
|---|---:|---:|---|
| Unit & integration test CI Linux (`cargo test`) | 84 suite (385 tes lulus) | 85 suite (388 tes lulus, 0 gagal) | LULUS |
| Unit & integration test CI Windows x64 (`cargo test`) | 74 suite lulus | 75 suite (lulus, 0 gagal) | LULUS |
| Suite uji v0.5.52 (`v0552_shell_session_and_visual_preview`) | 0 tes | 3 tes (persistensi `cwd`+env shell session Linux/Windows, proteksi keamanan `visual_preview`, aktivasi progressive toolsets & pagar `< 2.000` token) | LULUS |
| Pagu estimasi token awal tugas ringan (`token_efficiency_progressive` + `v0.5.52`) | < 2.000 token | < 2.000 token (lulus, 0 regresi) | LULUS |
| Penerimaan live #1 — `shell_session` (aktivasi `venv` + `cd` persisten) & `visual_preview` (render PNG slide PPTX/HTML + QA `read_file`) di produksi | Belum tersedia | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Penerimaan live #2 — regresi penuh seluruh 6 fitur v0.5.50–v0.5.52 + agent utama A+B (≤ 5.000 token/panggilan), Resume E, dan Review 9.000 | v0.5.51 lulus | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |

- Tidak diukur — Penerimaan live #1 — `shell_session` (aktivasi `venv` + `cd` persisten) & `visual_preview` (render PNG slide PPTX/HTML + QA `read_file`) di produksi: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0552_shell_session_and_visual_preview`).
- Tidak diukur — Penerimaan live #2 — regresi penuh seluruh 6 fitur v0.5.50–v0.5.52 + agent utama A+B (≤ 5.000 token/panggilan), Resume E, dan Review 9.000: pengukuran penerimaan oleh Muse (pagu token awal `< 2.000` token diverifikasi di CI via `toolsets_progressive_activation_and_lean_prompt_cap_v0552`).

---

## Tidak Diubah

- `/rewind` & `/fork`, Prompt Cache Boundary, & Jam TTL Cache 300 dtk (`v0.5.51`), Reasoning Replay + `/think`, Mid-Turn Steering, & Login Rate Limiting + FIFO Downloads (`v0.5.50`), stabilitas prefiks `update_plan` (`v0.5.49`), dan retensi penuh skill custom (`v0.5.48`): dipertahankan utuh.
- Pagar agent utama A+B ≤ 5.000 token/panggilan, mode TUI, Plain REPL, `selen web`, dan Telegram Gateway: tetap utuh tanpa regresi.
