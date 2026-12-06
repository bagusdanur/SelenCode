# Laporan Rilis SelenCode v0.5.70 — Semantik Cap Verifikasi Akhir: Kelas Kegagalan & Agregasi Status Akhir per Aspek

- **Versi rilis:** `v0.5.70`
- **Jumlah butir:** 4
- **Pembagian kerja:** pengembang menelusuri implementasi cap verifikasi saat ini beserta laporan/tes `v0.5.33`, merancang ulang semantik agregasi cap (kelas kegagalan + status akhir per aspek), menerapkan perbaikan dan uji `cargo test` di CI, merilis `v0.5.70`, dan men-deploy live ke produksi; pengukuran penerimaan sepenuhnya dilakukan oleh Muse.

---

## Ringkasan Vonis Butir

- Butir 1 — LULUS: Pemisahan kelas kegagalan `VerifyFailureClass::LaunchOrShellError` (`gagal-jalan-di-shell`) vs `VerifyFailureClass::ExecutionFailure` (`dijalankan-dan-gagal`) di `src/agent/corrector.rs` memastikan kegagalan peluncuran/parse di shell (`EOF in backquote substitution`, quoting rusak, `command not found`/exit 127, exit 126, helper inline gagal parse) tidak pernah sendirian menetapkan vonis GAGAL (`v0570_classify_verify_failure_distinguishes_shell_launch_vs_execution_failure`, `v0570_recurrence_js_pass_plus_shell_backquote_error_verdict_is_lulus_with_launch_class`, `v0570_end_to_end_turn_kasir_recurrence_produces_lulus_not_false_gagal`).
- Butir 2 — LULUS: Agregasi status verifikasi akhir per aspek (`VerifyAspect`: `BuildCheck`, `TestSuite`, `Lint`, `StaticCheck`, `RuntimeWeb`, `CustomScript`, `InlineProbe`) memastikan kelulusan belakangan pada aspek yang sama — termasuk lewat cara alternatif seperti heredoc `python3 - <<'EOF'` atau runner pengganti — menyalip kegagalan sebelumnya (`v0570_shell_launch_error_first_then_heredoc_workaround_passes_is_lulus`, `v0570_control_real_failure_stays_gagal_and_superseded_failure_becomes_lulus`).
- Butir 3 — LULUS: Ambang GAGAL diperketat dan gigi cap tetap tajam — `[Status Verifikasi Akhir — GAGAL]` hanya muncul untuk `ExecutionFailure` yang belum tersalip kelulusan dan secara eksplisit menyebut kelas `dijalankan-dan-gagal`, sementara kegagalan peluncuran disebut eksplisit sebagai `gagal-jalan-di-shell` (`v0570_control_real_failure_stays_gagal_and_superseded_failure_becomes_lulus`).
- Butir 4 — LULUS: Seluruh perbaikan `v0.5.33` (bebas teks panduan harness via `strip_harness_annotations`, exit code hilang = `belum terverifikasi`, tidak pernah GAGAL) serta pagar anti-bypass probe (`v0.5.15`, `v0.5.19`, `v0.5.20`, `v0.5.25`, `v0.5.65`) dan penutupan checkpoint `v0.5.37` tetap utuh 100% di seluruh suite CI Linux & Windows x64.

---

## Pilihan Desain & Sumber Riset

1. **Temuan riset harness lain:**
   - **Hermes** tidak memiliki cap verifikasi deterministik semacam SelenCode — penutupan gilirannya berupa ringkasan agent dan review latar. Karena tidak ada padanan langsung di Hermes, desain dibangun dari prinsip semantik verifikasi + pola pemeriksaan penyerahan (*submission check*) ala **SWE-agent / SWE-bench**.
   - **SWE-agent / SWE-bench** memisahkan secara tegas **Shell / Infrastructure Failure** (perintah gagal diluncurkan atau gagal diparse di shell, mis. syntax error quoting bash, exit 127 `command not found`, exit 126 `permission denied`) dari **Test / Execution Failure** (alat pemeriksa benar-benar berjalan terhadap berkas kerja dan gagal pada build/tes/assert).
2. **Akar kambuhan sesi produksi `f171a9da` (binary `v0.5.69`):**
   - `VerificationTracker` hanya menyimpan satu slot global `last_verify_cmd` / `last_verify_passed` tanpa membedakan kelas kegagalan. Ketika validator HTML Python mati di shell (`exit code: 2`, `EOF in backquote substitution`), tracker memperlakukannya sebagai bukti gagal hasil kerja (`last_verify_passed = Some(false)`), lalu `is_same_or_broader_verify_cmd` menolak cara alternatif (`-c`/`-e`/heredoc) sehingga vonis terjebak di `[Status Verifikasi Akhir — GAGAL]` meski cek JS asli sudah LULUS.
3. **Arsitektur baru di `src/agent/corrector.rs`:**
   - `classify_verify_failure`: mengklasifikasikan setiap non-zero exit (non-HTTP-lokal) ke `LaunchOrShellError` (`gagal-jalan-di-shell`) vs `ExecutionFailure` (`dijalankan-dan-gagal`). `LaunchOrShellError` dicatat ke `launch_failures` untuk transparansi tanpa meracuni `aspect_states` maupun memicu `GAGAL`.
   - `aspect_states: Vec<AspectVerifyRecord>` + `sync_aggregate_verdict`: menyimpan status **akhir per aspek**; GAGAL hanya bila masih ada minimal satu aspek berstatus `ExecutionFailure` yang belum tersalip kelulusan. Probe inline `-c`/`-e` tetap tidak diizinkan menyalip kegagalan runner formal atau skrip tes mapan (`v0.5.15`/`v0.5.19`/`v0.5.33`), dan perintah heredoc `python3 - <<'EOF'` / `node <<'EOF'` kini dikenali sebagai pemeriksa statis sah.
   - Format cap & ringkasan eksplisit menyebut kelasnya: `dijalankan-dan-gagal` pada kegagalan eksekusi nyata dan `gagal-jalan-di-shell` pada kegagalan peluncuran shell.

---

## Tabel Regresi

| Metrik | Sebelum (v0.5.69) | Sesudah (v0.5.70) | Status |
|---|---:|---:|---|
| Unit & integration test CI Linux (`cargo test`) | 101 suite lulus | 102 suite (seluruh tes lulus, 0 gagal) | LULUS |
| Unit & integration test CI Windows x64 (`cargo test`) | 91 suite lulus | 92 suite (seluruh tes lulus, 0 gagal) | LULUS |
| Suite uji v0.5.70 (`v0570_verify_cap_failure_classes_and_aspect_aggregation`) | 0 tes | 5 tes (klasifikasi shell vs eksekusi, reproduksi kambuhan kasir `f171a9da`, heredoc workaround, kontrol gigi cap GAGAL & kontrol tersalip, e2e `run_turn_counted`) | LULUS |
| Penerimaan live #1 — Kambuhan kasir (cek asli lulus + perintah pembantu mati di shell karena quoting) | Cap GAGAL palsu (sesi `f171a9da`, 0.5.69) | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Penerimaan live #2 — Kontrol gigi cap & kontrol tersalip | Baseline 0.5.33 (LULUS 2a/2b/2c) | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Penerimaan live #3 — Regresi checkpoint 0.5.37 + pagar standar A+B ≤ 5.000 & Resume E | Baseline 0.5.69 | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |

- Tidak diukur — Penerimaan live #1 — Kambuhan kasir (cek asli lulus + perintah pembantu mati di shell karena quoting): pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0570_recurrence_js_pass_plus_shell_backquote_error_verdict_is_lulus_with_launch_class` & `v0570_end_to_end_turn_kasir_recurrence_produces_lulus_not_false_gagal`).
- Tidak diukur — Penerimaan live #2 — Kontrol gigi cap & kontrol tersalip: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0570_control_real_failure_stays_gagal_and_superseded_failure_becomes_lulus`).
- Tidak diukur — Penerimaan live #3 — Regresi checkpoint 0.5.37 + pagar standar A+B ≤ 5.000 & Resume E: pengukuran penerimaan oleh Muse.

---

## Tidak Diubah

- Penutupan checkpoint & rangkuman parsial `v0.5.37`, jalur `raw_for_corrector` pra-spillover & `strip_harness_annotations` `v0.5.33`, dedup `read_file` & kesegaran berkas `v0.5.32`–`v0.5.33`, serta seluruh perbaikan `selen web` `v0.5.68`–`v0.5.69`: dipertahankan utuh tanpa perubahan.
- Gateway Telegram produksi (`selencode-telegram.service`), mode TUI, dan Plain REPL: tidak diubah.
