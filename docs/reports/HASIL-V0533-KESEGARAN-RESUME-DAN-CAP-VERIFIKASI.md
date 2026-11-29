# Laporan Rilis SelenCode v0.5.33 — Sinyal Kesegaran Berkas Resume/Sesi + Integritas Cap Verifikasi Akhir

- **Versi rilis:** `v0.5.33`
- **Jumlah butir:** 2
- **Pembagian kerja:** pengembang membangun, menguji lewat `cargo test` & CI, menulis laporan, dan merilis; pengukuran penerimaan live sepenuhnya dilakukan oleh Muse.

---

## Ringkasan Vonis Butir

- Butir 1 — LULUS: Menambahkan pemeriksaan kesegaran berkas terlacak di awal setiap giliran sesi yang sudah memiliki riwayat (mencakup sesi `/resume` maupun sesi hidup berumur panjang) dengan membedakan status `Unchanged`, `Modified`, dan `Deleted` di `src/tools/read_tracker.rs`, lalu menyisipkan bagian snapshot dinamis `--- Perubahan Berkas Sejak Terakhir Dibaca ---` (di luar pagu `cap_dynamic_injection`, hanya untuk berkas berubah/terhapus, 0 byte bila tak ada perubahan) di `src/agent/loop.rs` & `src/agent/context.rs`, serta memperbarui tracker ke sidik SHA-256 baru segera sesudah berkas dibaca ulang.
- Butir 2 — LULUS: Mengaudit jalur cacat cap verifikasi akhir hingga menemukan rantai penyebabnya (`spillover_with_preview` menutup `exit code: 0` → `parse_exit_code` mengembalikan `None` → `detect_tooling_config_error_hint` menempel `[PEMULIHAN PERKAKAS]` pada build sukses → `observe_tool_at_step` mencatat `exit code tidak tercatat (GAGAL)` mengutip `[PEMULIHAN PERKAKAS]`), lalu memperbaiki secara struktural dengan meneruskan keluaran mentah pra-spillover/pra-anotasi `raw_for_corrector` ke `VerificationTracker`, mensyaratkan `exit code` tercatat untuk vonis LULUS/GAGAL (`None` → `belum terverifikasi`), membersihkan teks harness lewat `strip_harness_annotations`, mencatat cap waktu eksekusi, dan menangani perubahan konfigurasi proyek tengah sesi.

---

## Rincian Desain & Audit

### Masalah 1 — Kesegaran Berkas Resume & Sesi Panjang

- **Titik pemeriksaan perubahan:** dijalankan di awal **setiap giliran** yang sudah memiliki riwayat (`had_prior_messages == true` di `src/agent/loop.rs:1206-1226`, memanggil `ReadFileTracker::check_tracked_freshness` di `src/tools/read_tracker.rs:493-595`).
  - **Alasan keputusan per-giliran (bukan hanya saat load/resume):** (1) hanya memeriksa berkas yang sudah tercatat di `session_read_files` / `ReadFileTracker`, **tidak pernah memindai proyek** (biaya < 1 ms untuk beberapa berkas); (2) melindungi sesi gateway Telegram / TUI / REPL berumur panjang ketika berkas diubah atau dihapus dari luar di tengah sesi tanpa `/resume`; (3) bila tidak ada berkas yang berubah atau terhapus, `format_changed_files_snapshot_section` mengembalikan `None` sehingga **0 byte / 0 token** ditambahkan ke konteks (Resume E tak berubah & Regresi A+B tidak terbebani).
- **Bentuk persis bagian snapshot dinamis** (`format_changed_files_snapshot_section` di `src/tools/read_tracker.rs:116-162`, disisipkan sebagai blok `--- Perubahan Berkas Sejak Terakhir Dibaca ---` di `src/agent/loop.rs:1069-1078` untuk sesi resume di luar `cap_dynamic_injection`, dan sebagai pesan sistem efemeral per-giliran tidak tersimpan DB di `src/agent/loop.rs:1449-1463` untuk giliran lanjutan sesi hidup):
  - Untuk berkas berubah (`Modified`):
    > `Berkas berubah sejak terakhir dibaca di sesi ini: \`<path>\`, ... — isi yang ada di konteksmu untuk berkas ini sudah BASI; WAJIB baca ulang berkas tersebut dengan \`read_file\` sebelum menjawab atau bekerja berdasarkan isinya.`
  - Untuk berkas terhapus (`Deleted`):
    > `Berkas terhapus/hilang sejak terakhir dibaca di sesi ini: \`<path>\`, ... — berkas ini sudah tidak ada di disk; JANGAN mengutip isi lamanya sebagai masih berlaku.`
  - Berkas tak berubah (`Unchanged`) **tidak pernah disebut** di bagian ini (perilaku dedup `{"status":"unchanged"}` v0.5.32 tetap utuh).
- **Perlakuan berkas terhapus:** `check_tracked_freshness` mendeteksi `!p.exists()`, `ErrorKind::NotFound`, atau path tak lagi dapat diresolusi sebagai `ResumeReadStatus::Deleted`, langsung menginvalidasi entri di memori & `session_read_files`, dan menampilkannya pada baris terhapus di snapshot serta pada `build_resume_snapshot_with_read_status` (`src/agent/context.rs:433-436`).
- **Siklus pasca-baca-ulang:** ketika model memanggil `read_file` atas berkas yang berubah, `ReadFile::run` mengembalikan isi baru penuh, memperbarui `ReadFileTracker` & SQLite `session_read_files` ke sidik SHA-256 baru, dan `src/agent/loop.rs:2472-2509` langsung memperbarui status berkas itu di `turn_read_statuses` menjadi `Unchanged` agar langkah berikutnya pada giliran yang sama tidak lagi menandainya basi.

### Masalah 2 — Audit & Perbaikan Struktural Cap Verifikasi Akhir

#### 1. Hasil Audit Kode (sebelum perbaikan v0.5.33)
- **Penghitungan & pencetakan cap penutup:**
  - `src/agent/loop.rs:1877-1910`: saat `reply.tool_calls.is_empty()` dan `mode == TurnMode::Execute`, memanggil `corrector.honest_unverified_closing_note(&last_text)` (`src/agent/corrector.rs:1643-1681`) dan `corrector.closing_verification_summary_line(turn_requests_edit)` (`src/agent/corrector.rs:1707-1748`).
- **Jalur data masuk ke `VerificationTracker`:**
  - `src/agent/loop.rs:2372` memanggil `corrector.observe_tool_at_step(&call.name, &call.args, &content, is_error, step + 1)` memakai `content` yang **sudah diubah** oleh `shape_tool_output` (`src/agent/loop.rs:3067-3127` → `spillover_with_preview` di `src/agent/context.rs:1013-1046`) dan **sudah ditempeli** catatan harness `[PEMULIHAN PERKAKAS]` (`src/agent/loop.rs:2272-2280` → `detect_tooling_config_error_hint` di `src/agent/corrector.rs:627-667`).
- **Jalur tepat terjadinya tiga kekeliruan pada sesi produksi Svelte (`cd catatan-keuangan && npm run build`):**
  1. Build sukses (`exit code: 0`, output >12 KB / melampaui budget) dibungkus `spillover_with_preview`, menaruh 2 baris header `[Spillover \`run_shell\` ...]` **di atas** baris `exit code: 0`.
  2. `parse_exit_code` (`src/agent/corrector.rs:1297-1301`) hanya memeriksa baris ke-1 (`output.lines().next()`) sehingga mengembalikan `None`, dan `out_txt.starts_with("exit code: 0")` (`src/agent/loop.rs:2270`, `src/agent/corrector.rs:629,1610`) bernilai `false`.
  3. Karena output build Vite/SvelteKit menyebut `.svelte-kit/` (`src/agent/corrector.rs:647`), `detect_tooling_config_error_hint` menembak palsu pada build sukses dan menempelkan `[PEMULIHAN PERKAKAS] ...` di baris terakhir `out_txt`.
  4. `observe_tool_at_step` (`src/agent/corrector.rs:1604-1633`) menyimpan `last_verify_exit_code = None` dan `last_verify_passed = Some(false)`, lalu `extract_verify_key_line` (`1303-1326`) & `honest_unverified_closing_note` (`1666-1677`) mengambil baris non-kosong terakhir — yaitu `[PEMULIHAN PERKAKAS] ...` — dan mencetak `exit code tidak tercatat (GAGAL)`.

#### 2. Daftar Lengkap Input yang Kini Dibaca Penghitung Cap (`VerificationTracker`)
1. `raw_for_corrector` (`src/agent/loop.rs`): keluaran mentah teredaksi langsung dari `tool.run` **sebelum** `shape_tool_output`/spillover dan **sebelum** penyisipan `[PEMULIHAN PERKAKAS]`/`[PANDUAN PERKAKAS]`/hook.
2. `last_verify_cmd: Option<String>` — perintah verifikasi nyata yang tercatat.
3. `last_verify_exit_code: Option<i32>` — exit code numerik tercatat dari `parse_exit_code`.
4. `last_verify_recorded_at: Option<String>` & `last_verify_step: Option<usize>` — cap waktu UTC RFC3339 & langkah eksekusi tercatat.
5. `last_verify_passed: Option<bool>`, `last_verify_local_http_failed: bool`, `has_verification_run: bool`, `verified_after_last_edit: bool`, `edited_code_file` / `edited_files`.
6. `last_verify_key_line: Option<String>` & `last_verify_output: Option<String>` — hanya stdout/stderr asli perintah yang telah dibersihkan melalui `strip_harness_annotations`.

#### 3. Mengapa Ketiga Kekeliruan Secara Struktural Tidak Bisa Terjadi Lagi
1. **Keberhasilan tercatat tidak bisa dikalahkan:** `raw_for_corrector` membuat `exit code: 0` tidak pernah tertutup header `[Spillover ...]`; `observe_tool_at_step` mengabaikan eksekusi tanpa exit code numerik (`None`), `is_error == true`, dan `"Ditolak user"`; probe lepas (`node -e`, `curl` eksternal, scaffold) tidak memenuhi `should_update`. Bila `package.json`/`tsconfig.json`/`Cargo.toml`/konfigurasi proyek diubah di tengah sesi, `project_config_edited_since_verify` mengizinkan perintah verifikasi baru menggantikan perintah lama yang basi pada eksekusi pertamanya yang tercatat.
2. **"Exit code tidak tercatat" tidak pernah menjadi GAGAL:** `observe_tool_at_step` mensyaratkan `Some(ec)` sebelum mencatat vonis; `honest_unverified_closing_note` hanya mencetak `[Status Verifikasi Akhir — GAGAL]` saat `confirmed_recorded_failure` (`ec != 0` atau HTTP lokal 4xx/5xx tercatat), dan selain itu mencetak `[Status Verifikasi Akhir — BELUM TERVERIFIKASI]`; `closing_verification_summary_line` selalu mencetak `belum terverifikasi — belum diverifikasi` bila tidak ada exit code tercatat.
3. **Teks harness tidak pernah dikutip sebagai error perintah:** `corrector` menerima `raw_for_corrector` sebelum anotasi harness ditambahkan; `detect_tooling_config_error_hint` hanya aktif bila `matches!(parse_exit_code(output), Some(c) if c != 0)`; dan `strip_harness_annotations` menyaring seluruh baris berawalan `[PEMULIHAN PERKAKAS]`, `[PANDUAN PERKAKAS`, `[PANDUAN PATCH]`, `[Self-Correction`, `[PERINGATAN PENGULANGAN`, `[Gerbang Skill Harness]`, `[Spillover `, `(Catatan: bagian tengah tidak ditampilkan`, `[Status Verifikasi Akhir`, dan `[Dedup:` sebelum disimpan maupun dikutip pada cap.

---

## Tabel Regresi

| Metrik | Sebelum (v0.5.32) | Sesudah (v0.5.33) | Status |
|---|---:|---:|---|
| Unit & integration test CI Linux (`cargo test`) | 65 suite (301 tes lulus) | 66 suite (305 tes lulus, 0 gagal) | LULUS |
| Unit & integration test CI Windows x64 (`cargo test`) | 55 suite lulus | 56 suite (lulus, 0 gagal) | LULUS |
| Uji integrasi khusus v0.5.33 (`v0533_resume_freshness_and_verify_cap`) | 0 tes | 4 tes (4 lulus, 0 gagal; mencakup reproduksi spillover Svelte) | LULUS |
| Kontrol kesegaran live (berkas diubah → jawaban nilai baru `Anggrek#9907`) | gagal (jawab nilai lama) | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Resume E live (berkas tak berubah ≤ 7.500 token & 0 baca-ulang) | 3.199 token (LULUS) | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Cap verifikasi live (Svelte 3 kasus: LULUS / GAGAL asli / belum terverifikasi) | cap GAGAL palsu di produksi | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Regresi A+B live (rata-rata ≤ 5.000 token/panggilan, penutup tunggal) | baseline v0.5.32 | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |

- Tidak diukur — Kontrol kesegaran live (berkas diubah → jawaban nilai baru `Anggrek#9907`): pengukuran penerimaan oleh Muse.
- Tidak diukur — Resume E live (berkas tak berubah ≤ 7.500 token & 0 baca-ulang): pengukuran penerimaan oleh Muse.
- Tidak diukur — Cap verifikasi live (Svelte 3 kasus: LULUS / GAGAL asli / belum terverifikasi): pengukuran penerimaan oleh Muse.
- Tidak diukur — Regresi A+B live (rata-rata ≤ 5.000 token/panggilan, penutup tunggal): pengukuran penerimaan oleh Muse.

---

## Tidak Diubah

- Perilaku dedup `read_file` untuk berkas tidak berubah (`{"status":"unchanged","dedup":true,"content_returned":false}` + eskalasi `BLOCKED:`) tetap persis seperti `v0.5.32`.
- Validasi pintu masuk cron/watch (`v0.5.32`), sistem review / Selena improvement, orchestrator, perilaku gerbang di luar cap akhir, serta utang bukti lama di luar cakupan brief tidak disentuh.
- Brief `v0.5.34` (retry langkah model kosong) tidak dicampurkan ke rilis `v0.5.33` ini.
