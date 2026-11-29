# Laporan Rilis SelenCode v0.5.35 — Kesegaran Resume Deterministik oleh Harness

- **Versi rilis:** `v0.5.35`
- **Jumlah butir:** 1
- **Pembagian kerja:** pengembang membangun, menjalankan `cargo test` & CI, menulis laporan, dan merilis; pengukuran penerimaan live sepenuhnya dilakukan oleh Muse.

---

## Ringkasan Vonis Butir

- Butir 1 — LULUS: Menegakkan kesegaran berkas terlacak secara deterministik di lapisan harness dengan anotasi `[ISI BASI]` di tempat tanpa memutasi riwayat DB (`src/agent/context.rs:432-517` & `548-676`), penyegaran otomatis isi terbaru berkas berubah ke snapshot dinamis (`src/tools/read_tracker.rs:152-246`, `627-828`, terpasang di `src/agent/loop.rs:1086-1092`, `1225-1273`, `1480-1518`) berpagu keras `16.000` char/berkas dan `24.000` char total, pembaruan sidik SHA-256 tracker + SQLite tepat 1× per perubahan lewat `FinalizeRefreshGuard`, penanganan eksplisit berkas terhapus tanpa suntikan isi, nol overhead pada berkas tak berubah, dan diverifikasi oleh 5 tes integrasi baru (`tests/v0535_deterministic_resume_refresh.rs`) serta seluruh suite CI Linux & Windows x64.

---

## Rincian Teknis

### 1. Bentuk Akhir Mekanisme (Anotasi + Suntikan, `file:baris`)

1. **Anotasi `[ISI BASI]` di tempat (audit DB tetap utuh):**
   - **Jalur resume (`src/agent/context.rs:432-517`, `build_resume_snapshot_with_read_status`):**
     - Ringkasan `read_file` lama untuk berkas berstatus `Modified` diberi label `[ISI BASI — berkas '<path>' BERUBAH di disk sejak dibaca; isi terbaru sudah disegarkan otomatis di konteks sesi]`, dan untuk `Deleted` diberi label `[ISI BASI — berkas '<path>' TERHAPUS/HILANG (sudah tidak ada di disk); jangan mengutip isi lamanya]`.
     - Pesan `Role::Assistant` lama pada giliran pembacaan yang sama (atau yang menyebut path/nama berkas berubah/terhapus) diberi banner awalan `[ISI BASI — ...]` **hanya di snapshot tampilan model**, tanpa memodifikasi atau menghapus isi `messages` / SQLite.
   - **Jalur sesi hidup non-resume (`src/agent/context.rs:548-676`, `annotate_stale_reads_in_snapshot`):**
     - Menambahkan prefiks `[ISI BASI — ...]` pada `Block::ToolResult` hasil `read_file` lama serta `Block::Text` jawaban asisten terkait di salinan snapshot (`src/agent/loop.rs:1502`), sambil membiarkan riwayat asli di `messages` dan DB tetap utuh.
2. **Suntikan isi terbaru deterministik oleh harness:**
   - **`src/tools/read_tracker.rs:627-828` (`ReadFileTracker::check_and_refresh_tracked_files`):** untuk setiap berkas terlacak yang berubah (`ResumeReadStatus::Modified`), harness membaca isi terbaru langsung dari disk secara aman sandbox (`resolve_in_sandbox`), menolak berkas rahasia (`is_secret_file`) dan biner/gambar/PDF, meredaksi rahasia (`redact_secrets`), serta menegakkan pagu keras per berkas dan pagu total.
   - **`src/tools/read_tracker.rs:152-246` (`format_refreshed_files_snapshot_section`):** memformat blok penyegaran dengan label sumber eksplisit `"Isi terbaru \`<path>\` per <waktu_UTC>, disegarkan otomatis karena berkas berubah:\n<isi>"` dan menyisipkannya pada bagian `--- Perubahan Berkas Sejak Terakhir Dibaca ---` di `src/agent/loop.rs:1086-1092` (resume) serta `src/agent/loop.rs:1480-1518` (non-resume).
   - **Berkas terhapus (`ResumeReadStatus::Deleted`):** tidak ada isi yang disuntikkan; snapshot memuat catatan eksplisit `"Berkas terhapus/hilang sejak terakhir dibaca di sesi ini: \`<path>\` — berkas ini sudah tidak ada di disk; JANGAN mengutip isi lamanya sebagai masih berlaku."` (`src/tools/read_tracker.rs:230-240`) dan riwayat lamanya dianotasi `[ISI BASI]`.
   - **Berkas tak berubah (`ResumeReadStatus::Unchanged`):** tidak disentuh sama sekali (0 suntikan, 0 anotasi, perilaku dedup v0.5.32 identik 100%).
3. **Keputusan terhadap penanda BASI ala v0.5.33:**
   - **Digantikan** oleh suntikan isi terbaru otomatis untuk semua berkas berubah yang muat di dalam pagu (model langsung melihat isi terbaru, tidak lagi bergantung pada kepatuhan memanggil `read_file`).
   - **Dipertahankan sebagai lapisan cadangan eksplisit** untuk kasus pengecualian (berkas terpotong pagu, sisa pagu total habis `< 200` char, berkas biner/PDF/gambar, atau gagal baca disk) pada `src/tools/read_tracker.rs:170-196` dan `218-229`.

### 2. Disiplin Ukuran (Pagu Per Berkas & Pagu Total Suntikan)

- **Pagu per berkas:** **`16.000` karakter** (`DEFAULT_REFRESH_PER_FILE_MAX_CHARS = crate::tools::file::DEFAULT_FILE_READ_MAX_CHARS` di `src/tools/read_tracker.rs:30`, mengikuti `ctx.tool_budget.file_read_max_chars` dengan batas atas keras `16.000` char di `src/agent/loop.rs:1225-1231`).
- **Pagu total suntikan per resume/giliran:** **`24.000` karakter** (`MAX_TOTAL_REFRESH_INJECT_CHARS = 24_000` di `src/tools/read_tracker.rs:34`, ≈ `8.000` token pada estimator internal 3 char/token).
- **Pengecualian terpaksa (berkas melebihi pagu):**
  - Bila satu berkas berubah melampaui `16.000` karakter atau sisa pagu total, harness hanya menyuntikkan **potongan awal** (dipotong rapi pada batas baris, tidak pernah melebihi sisa pagu) beserta catatan eksplisit `(TERPOTONG di pagu 16000 char/berkas · 24000 char total; ukuran asli <N> char — panggil read_file(path="<path>") bila butuh detail lengkap)` (`src/tools/read_tracker.rs:170-183`, `801-820`).
  - Bila sisa pagu total `< 200` karakter untuk berkas berubah berikutnya, isi tidak disuntikkan dan jatuh ke catatan BASI cadangan yang meminta `read_file` (`src/tools/read_tracker.rs:702-713`, `184-196`).
  - Pada kedua kasus pengecualian di atas, tracker **dibiarkan terinvalidasi** sehingga panggilan `read_file` oleh model tetap mengembalikan isi penuh tanpa terkena dedup.

### 3. Titik Pembaruan Sidik Tracker (Tepat 1× per Perubahan)

- **Pembaruan sidik SHA-256 (`src/tools/read_tracker.rs:744-791`):** begitu satu berkas berubah disegarkan utuh (`!truncated`), harness menghitung SHA-256 byte mentah & SHA-256 teks ternormalisasi lalu segera menulis ulang entri tracker di memori (`in_current_generation = false` sementara sepanjang giliran berjalan agar `read_file` eksplisit di giliran yang sama tetap dapat berjalan bila diperlukan) **dan** langsung memperbarui tabel SQLite `session_read_files` lewat `upsert_session_read_file`.
- **Aktivasi generasi di akhir giliran (`src/agent/loop.rs:1257-1273` → `src/tools/read_tracker.rs:832-841`):** `FinalizeRefreshGuard` (RAII `Drop` guard) memanggil `tracker.finalize_refreshed_entries(&canons)` saat giliran selesai (baik normal maupun early return), mengaktifkan `in_current_generation = true`. Akibatnya, pada giliran/resume berikutnya tanpa perubahan baru, berkas tersebut berstatus `Unchanged` (0 suntikan, 0 anotasi — penyegaran terjadi tepat **1× per perubahan**).
- **Berkas terhapus (`src/tools/read_tracker.rs:958-963`):** diinvalidasi dari memori dan dihapus dari `session_read_files` (`delete_session_read_file_path`) sehingga tidak terus memicu pemberitahuan berulang di giliran berikutnya.
- **Pembersihan status bila model tetap memanggil `read_file` (`src/agent/loop.rs:2595-2636`):** berkas yang baru dibaca ulang segar dihapus dari `turn_refreshed_files` dan statusnya diubah ke `Unchanged` untuk langkah selanjutnya di giliran yang sama.

### 4. Biaya Token Penyegaran Berkas Kecil Tipikal (Pengukuran Internal)

Diukur melalui estimator konteks internal SelenCode (`analyze_token_breakdown`, rasio terkalibrasi 3 char/token di `src/agent/context.rs:698-752`, diverifikasi oleh tes `v0535_unchanged_resume_has_zero_injection_and_zero_annotation` di `tests/v0535_deterministic_resume_refresh.rs:251-278` — bukan uji live LLM):

- **Berkas tak berubah (`kata.txt`):** `+0` karakter / **`+0` token** (0 suntikan, 0 anotasi).
- **Penyegaran 1× berkas kecil tipikal (`kata.txt`, 12 karakter `"Anggrek#9907"`):**
  - Blok suntikan `--- Perubahan Berkas Sejak Terakhir Dibaca ---` + header `Isi terbaru \`kata.txt\` per <RFC3339>, disegarkan otomatis karena berkas berubah:` + isi 12 char = `+153` karakter ≈ **`+51` token**.
  - Anotasi `[ISI BASI]` di tempat pada jawaban asisten sebelumnya (+166 karakter ≈ `+55–56` token) dan catatan `read_file` (+2 karakter ≈ `+1` token) = total **`+321` karakter ≈ `+107` token** (terverifikasi `< 250` token di tes CI, dibayar hanya **1×** saat berkas berubah; giliran berikutnya kembali `+0` token).

---

## Tabel Regresi

| Metrik | Sebelum (v0.5.34) | Sesudah (v0.5.35) | Status |
|---|---:|---:|---|
| Unit & integration test CI Linux (`cargo test`) | 67 suite (309 tes lulus) | 68 suite (314 tes lulus, 0 gagal) | LULUS |
| Unit & integration test CI Windows x64 (`cargo test`) | 57 suite lulus | 58 suite (lulus, 0 gagal) | LULUS |
| Uji integrasi khusus v0.5.35 (`v0535_deterministic_resume_refresh`) | 0 tes | 5 tes (5 lulus, 0 gagal) | LULUS |
| Overhead internal resume berkas tak berubah (`analyze_token_breakdown`) | 0 token | 0 token (0 suntikan, 0 anotasi) | LULUS |
| Biaya internal penyegaran 1× berkas kecil tipikal (`kata.txt`, 12 char) | +64 token (hanya sinyal BASI) | +107 token (+51 suntikan + +56 anotasi `[ISI BASI]`, tepat 1×) | LULUS |
| Kontrol kesegaran live (`Melati#4821` → `Anggrek#9907`) | GAGAL 2/2 (model abai sinyal) | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Resume E live berkas tak berubah (≤ 7.500 token, ≈ 3.206 input) | 3.206 input | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Kontrol berkas terhapus live (tidak mengutip isi basi) | belum teruji | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Regresi A+B live (≤ 5.000 token/panggilan, penutup tunggal) | baseline v0.5.34 | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |

- Tidak diukur — Kontrol kesegaran live (`Melati#4821` → `Anggrek#9907`): pengukuran penerimaan oleh Muse (sesuai pembagian kerja rilis, uji penerimaan live dijalankan oleh Muse).
- Tidak diukur — Resume E live berkas tak berubah (≤ 7.500 token, ≈ 3.206 input): pengukuran penerimaan oleh Muse.
- Tidak diukur — Kontrol berkas terhapus live (tidak mengutip isi basi): pengukuran penerimaan oleh Muse.
- Tidak diukur — Regresi A+B live (≤ 5.000 token/panggilan, penutup tunggal): pengukuran penerimaan oleh Muse.

---

## Tidak Diubah

- Dedup pembacaan `read_file` untuk berkas tak berubah (`v0.5.32`), termasuk stub `unchanged` dan eskalasi `BLOCKED:` pada pengulangan ke-2+.
- Cap verifikasi akhir berbasis `exit_code` terekam (`v0.5.33`).
- Retry otomatis 1× untuk langkah model kosong nol-konten dan cap `[Respons model kosong]` (`v0.5.34`).
- Validasi cron/watch, sistem review, dan orchestrator.
