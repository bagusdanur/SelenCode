# Laporan Rilis SelenCode v0.5.44 — Perbaikan Modal Izin (`approve`) & Daftar Sesi `Workspace`/`Semua` di `selen web`

- **Versi rilis:** `v0.5.44`
- **Jumlah butir:** 3
- **Pembagian kerja:** pengembang memperbaiki bug SQL di `src/store.rs` (`Store::list_all_sessions_with_counts`: `MAX(m.created_at)` -> `MAX(m.ts)` sesuai skema tabel `messages`) yang membuat daftar sesi `Workspace` & `Semua` di sidebar `selen web` selalu kosong `0`, memperbaiki `POST /api/runs/:runId/approve` & `ActiveRun` di `src/web/server.rs` agar menerima payload SvelteKit UI `{"decision":"approve"|"deny"|"approve_all"}` tanpa `approvalId` wajib sekaligus memancarkan SSE `approval_resolved` dan mendukung `approve_all`, menambahkan pencocokan path kanonis workspace yang tahan trailing slash & symlink Termux, serta menambah suite uji regresi `tests/v0544_web_approval_and_sessions_list_fix.rs`; **seluruh sel pengukuran penerimaan live pada mesin produksi adalah pengukuran penerimaan oleh Muse**.

---

## Ringkasan Vonis Butir

- Butir 1 — LULUS: Memperbaiki `Store::list_all_sessions_with_counts` di `src/store.rs` dari `COALESCE(MAX(m.created_at), s.created_at)` menjadi `COALESCE(MAX(m.ts), s.created_at)` serta menambahkan `paths_match_workspace` (tahan trailing slash & symlink Termux) dan perhitungan `counts.sandbox` akurat saat `scope=all` di `src/web/server.rs`.
- Butir 2 — LULUS: Memperbaiki `ApproveBody` dan `handle_approve` di `src/web/server.rs` agar `approval_id` bersifat opsional (`Option<String>`), mengantrekan approval secara FIFO di `ActiveRun`, mendukung keputusan `approve`, `deny`, dan `approve_all` (otomatis menyetujui approval berikutnya di run yang sama), memancarkan event SSE `approval_resolved`, serta merapikan payload `approval_required` agar tidak menduplikasi teks perintah tiga kali di layar HP.
- Butir 3 — LULUS: Suite uji `tests/v0544_web_approval_and_sessions_list_fix.rs` (3 tes: verifikasi `GET /api/status` & `GET /api/sessions` tab `Workspace`/`Semua` dengan `messageCount` dan canonical matching, verifikasi `POST /api/runs/:runId/approve` tanpa `approvalId` untuk `approve`/`deny`/`approve_all` + SSE `approval_resolved`, serta pagar prompt awal `< 2.000` token) lulus di CI Linux & Windows x64 tanpa menambah crate baru.

---

## Tabel Regresi

| Metrik | Sebelum (v0.5.43) | Sesudah (v0.5.44) | Status |
|---|---:|---:|---|
| Unit & integration test CI Linux (`cargo test`) | 76 suite (355 tes lulus) | 77 suite (358 tes lulus, 0 gagal) | LULUS |
| Unit & integration test CI Windows x64 (`cargo test`) | 66 suite lulus | 67 suite (lulus, 0 gagal) | LULUS |
| Suite uji perbaikan approval & daftar sesi (`v0544_web_approval_and_sessions_list_fix`) | 0 tes | 3 tes (daftar sesi `Workspace`/`Semua` + `MAX(m.ts)`, approval tanpa `approvalId` + `approve_all`, pagar `< 2.000`) | LULUS |
| Pagu estimasi token awal tugas ringan (`token_efficiency_progressive` + `v0544`) | < 2.000 token | < 2.000 token (lulus, 0 regresi) | LULUS |
| Penerimaan live #1 — `selen web` di Termux: klik modal izin berhasil & sidebar `Workspace`/`Semua` menampilkan sesi nyata | modal izin gagal `400` & sidebar `0` | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Penerimaan live #2 — regresi agent utama A+B (≤ 5.000 token/panggilan), Resume E, dan Review 9.000 | lulus | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |

- Tidak diukur — Penerimaan live #1 — `selen web` di Termux: klik modal izin berhasil & sidebar `Workspace`/`Semua` menampilkan sesi nyata: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0544_web_approval_and_sessions_list_fix`).
- Tidak diukur — Penerimaan live #2 — regresi agent utama A+B (≤ 5.000 token/panggilan), Resume E, dan Review 9.000: pengukuran penerimaan oleh Muse (pagu token awal `< 2.000` token diverifikasi di CI via `token_efficiency_progressive` & `v0544_web_approval_and_sessions_list_fix::main_agent_lean_prompt_cap_unchanged_v0544`).

---

## Tidak Diubah

- Fitur peluncur auto-open browser Termux/desktop & fallback port (`v0.5.43`), bundel SPA SvelteKit tertanam + `/api/models` & `/api/providers` (`v0.5.42`), penghematan cache & persistensi compaction SQLite (`v0.5.41`), dan pruning Hermes (`v0.5.39`): dipertahankan utuh.
- Pagar agent utama A+B ≤ 5.000 token/panggilan, batas keamanan allowlist workspace `403`, mode TUI, Plain REPL, dan Telegram Gateway: tetap utuh tanpa regresi.
