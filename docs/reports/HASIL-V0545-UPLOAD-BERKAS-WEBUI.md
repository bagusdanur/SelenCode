# Laporan Rilis SelenCode v0.5.45 — Unggah Berkas Web UI (`.md`, Skill, `.zip`, Kode, Gambar) Sepaket di Binary

- **Versi rilis:** `v0.5.45`
- **Jumlah butir:** 3
- **Pembagian kerja:** pengembang menambahkan modul unggah berkas aman `src/web/uploads.rs` (dekoder base64 murni Rust tanpa crate baru, batas 15 MB, sanitasi nama berkas anti traversal ke `<workspace>/.selencode/web_uploads/`, deteksi otomatis `SKILL.md` / arsip `.zip` & `.tar.gz` / gambar multimodal), menambahkan endpoint `POST /api/uploads` + dukungan `attachments` di `POST /api/chat/stream` pada `src/web/server.rs` (serta menaikkan `MAX_BODY_BYTES` menjadi 24 MB di `src/web/http.rs`), menambahkan tombol klip (`Paperclip`), drag-and-drop, clipboard paste, dan chip lampiran di Web UI SvelteKit yang dikemas ulang ke `assets/webui-spa.bin` (323 KB gzip), serta menambah suite uji `tests/v0545_web_file_upload_and_attachments.rs`; **seluruh sel pengukuran penerimaan live pada mesin produksi adalah pengukuran penerimaan oleh Muse**.

---

## Ringkasan Vonis Butir

- Butir 1 — LULUS: Modul `src/web/uploads.rs` dan endpoint `POST /api/uploads` di `src/web/server.rs` menyimpan unggahan `.md` (`SKILL.md`), arsip `.zip`/`.tar.gz`/`.7z`, dokumen, kode, maupun gambar (hingga 15 MB) secara aman di `<workspace>/.selencode/web_uploads/` dengan sanitasi ketat anti path-traversal (`../../`, `..\`, drive Windows, dotfiles `.env`) dan penegakan allowlist workspace (`403 WORKSPACE_NOT_ALLOWED`).
- Butir 2 — LULUS: `POST /api/chat/stream` memvalidasi setiap `relPath` lampiran terhadap `.selencode/web_uploads/` dan memformat prompt setara jalur Telegram (`read_file` untuk `.md`/kode, petunjuk periksa/ekstrak untuk `.zip`/arsip, `@<relPath>` multimodal untuk gambar), serta antarmuka SvelteKit (`assets/webui-spa.bin`) menyajikan tombol lampiran, drag-and-drop, paste gambar/berkas, dan chip lampiran (`SKILL`/`ZIP`) yang rapi di desktop maupun mobile.
- Butir 3 — LULUS: Suite uji `tests/v0545_web_file_upload_and_attachments.rs` (2 tes komprehensif: unggah `SKILL.md`, `.zip`, `.png`, sanitasi traversal, allowlist `403`, format prompt chat tanpa teks + penolakan lampiran palsu `400`, serta pagar prompt awal `< 2.000` token) lulus di CI Linux & Windows x64 tanpa menambah crate baru.

---

## Tabel Regresi

| Metrik | Sebelum (v0.5.44) | Sesudah (v0.5.45) | Status |
|---|---:|---:|---|
| Unit & integration test CI Linux (`cargo test`) | 77 suite (358 tes lulus) | 78 suite (360 tes lulus, 0 gagal) | LULUS |
| Unit & integration test CI Windows x64 (`cargo test`) | 67 suite lulus | 68 suite (lulus, 0 gagal) | LULUS |
| Suite uji unggah berkas Web UI (`v0545_web_file_upload_and_attachments`) | 0 tes | 2 tes (upload `.md`/`.zip`/`.png` + anti-traversal + allowlist `403` + chat attachment prompt, pagar `< 2.000`) | LULUS |
| Pagu estimasi token awal tugas ringan (`token_efficiency_progressive` + `v0545`) | < 2.000 token | < 2.000 token (lulus, 0 regresi) | LULUS |
| Penerimaan live #1 — `selen web` di Termux/desktop dapat mengunggah `SKILL.md` & `.zip` lalu dibaca/dipasang oleh Selena | belum ada tombol unggah | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Penerimaan live #2 — regresi agent utama A+B (≤ 5.000 token/panggilan), Resume E, dan Review 9.000 | lulus | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |

- Tidak diukur — Penerimaan live #1 — `selen web` di Termux/desktop dapat mengunggah `SKILL.md` & `.zip` lalu dibaca/dipasang oleh Selena: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0545_web_file_upload_and_attachments`).
- Tidak diukur — Penerimaan live #2 — regresi agent utama A+B (≤ 5.000 token/panggilan), Resume E, dan Review 9.000: pengukuran penerimaan oleh Muse (pagu token awal `< 2.000` token diverifikasi di CI via `token_efficiency_progressive` & `v0545_web_file_upload_and_attachments::main_agent_lean_prompt_cap_unchanged_v0545`).

---

## Tidak Diubah

- Perbaikan approval modal & daftar sesi `Workspace`/`Semua` (`v0.5.44`), peluncur auto-open & fallback port (`v0.5.43`), native `/api/models` & `/api/providers` (`v0.5.42`), penghematan cache & persistensi compaction SQLite (`v0.5.41`), dan pruning Hermes (`v0.5.39`): dipertahankan utuh.
- Pagar agent utama A+B ≤ 5.000 token/panggilan, mode TUI, Plain REPL, dan Telegram Gateway: tetap utuh tanpa regresi.
