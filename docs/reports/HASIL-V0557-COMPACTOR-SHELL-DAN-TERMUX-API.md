# Laporan Rilis SelenCode v0.5.57 — Smart Error-Aware Shell Compactor & Integrasi Termux Native (`termux-api`)

- **Versi rilis:** `v0.5.57`
- **Jumlah butir:** 3
- **Pembagian kerja:** pengembang menyelesaikan **Paket C** yang **menurunkan** konsumsi token pada log shell panjang sekaligus meningkatkan ketahanan di Termux Android dengan **0 pemborosan token tambahan**: (1) menambahkan `compact_shell_output_error_aware` & `is_shell_diagnostic_line` pada `src/agent/context.rs` dan menghubungkannya ke `spillover_with_preview` serta `shape_tool_output` (`src/agent/loop.rs`) untuk `run_shell` & `shell_session_exec` — otomatis mengekstrak jendela baris error bernomor (`error[`, `Traceback`, `SyntaxError`, `TS####:`, `FAILED`, `panicked at`) yang terkubur di tengah log panjang sambil menjaga `exit code:` dan batas karakter ketat agar model tidak perlu memanggil `read_file` ekstra pada file arsip spillover; (2) menambahkan modul `src/termux_api.rs` dengan `TermuxWakeLockGuard` RAII berbasis reference-count (`termux-wake-lock` / `termux-wake-unlock` otomatis selama giliran berjalan di Termux agar proses panjang tidak dibunuh OS Android) serta `maybe_notify_turn_done` (`termux-notification` non-blocking ber-redaksi secret bila giliran berlangsung >= 15 detik, dengan opt-out `SELEN_TERMUX_API=0` dan 100% no-op di luar Termux); dan (3) menambahkan suite uji deterministik `tests/v0557_smart_shell_compactor_and_termux_api.rs` (4 tes) yang memverifikasi ekstraksi error tengah Rust/Python/TS, fallback bersih log tanpa error, deteksi & sanitasi Termux API, serta pagar awal `< 2.000` token; **seluruh sel pengukuran penerimaan live pada mesin produksi adalah pengukuran penerimaan oleh Muse**.

---

## Ringkasan Vonis Butir

- Butir 1 — LULUS: `compact_shell_output_error_aware` (`src/agent/context.rs`) & integrasinya di `spillover_with_preview` / `shape_tool_output` (`src/agent/loop.rs`) terbukti mempertahankan error Rust/Python/TypeScript di tengah log panjang > 14 KB dalam pratinjau ringkas hemat token.
- Butir 2 — LULUS: Modul `src/termux_api.rs` terpasang pada `run_turn_inner` (`TermuxWakeLockGuard` RAII + notifikasi lokal `>= 15s` ter-redaksi secret, opt-out `SELEN_TERMUX_API=0`, 0 biaya di luar Termux).
- Butir 3 — LULUS: Suite uji `tests/v0557_smart_shell_compactor_and_termux_api.rs` (4 tes) lulus di CI Linux & Windows x64 dengan pagar `< 2.000` token tetap terjaga tanpa regresi.

---

## Tabel Regresi

| Metrik | Sebelum (v0.5.56) | Sesudah (v0.5.57) | Status |
|---|---:|---:|---|
| Unit & integration test CI Linux (`cargo test`) | 89 suite (405 tes lulus) | 90 suite (409 tes lulus, 0 gagal) | LULUS |
| Unit & integration test CI Windows x64 (`cargo test`) | 79 suite lulus | 80 suite (lulus, 0 gagal) | LULUS |
| Suite uji v0.5.57 (`v0557_smart_shell_compactor_and_termux_api`) | 0 tes | 4 tes (ekstraksi error tengah Rust/Python/TS, fallback log bersih, deteksi/opt-out/redaksi Termux API, pagar `< 2.000` token) | LULUS |
| Pagu estimasi token awal tugas ringan (`token_efficiency_progressive` + `v0.5.57`) | < 2.000 token | < 2.000 token (lulus, 0 regresi) | LULUS |
| Penerimaan live #1 — pratinjau error langsung terbaca tanpa `read_file` ulang pada build gagal panjang di Termux/Web UI | Error tengah terpotong 40/60 head/tail | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Penerimaan live #2 — `termux-wake-lock` menahan tugas panjang & `termux-notification` berbunyi saat giliran >= 15 dtk selesai di Android | Belum ada wake-lock & notifikasi Termux | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |

- Tidak diukur — Penerimaan live #1 — pratinjau error langsung terbaca tanpa `read_file` ulang pada build gagal panjang di Termux/Web UI: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `smart_shell_compactor_preserves_middle_rust_python_and_ts_errors`).
- Tidak diukur — Penerimaan live #2 — `termux-wake-lock` menahan tugas panjang & `termux-notification` berbunyi saat giliran >= 15 dtk selesai di Android: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `termux_api_detection_opt_out_and_notification_sanitization`).

---

## Tidak Diubah

- Manajemen sesi Web UI (FTS5 search, Rename, Delete, Export `.md`) & Custom Slash Commands (`v0.5.56`), checkpoint disk `/undo`, Live Reasoning Panel, & slash command nol-token (`v0.5.55`), dedup skill & guard review (`v0.5.54`), serta pemulihan `length` 1x (`v0.5.53`): dipertahankan utuh.
- Pagar agent utama A+B ≤ 5.000 token/panggilan, mode TUI, Plain REPL, `selen web`, dan Telegram Gateway: tetap utuh tanpa regresi.
