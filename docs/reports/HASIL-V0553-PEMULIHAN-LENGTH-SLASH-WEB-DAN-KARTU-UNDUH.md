# Laporan Rilis SelenCode v0.5.53 — Pemulihan `length` Otomatis, Anti-Amnesia Web UI, Slash Command `/`, & Kartu Unduh Tanpa Emoji

- **Versi rilis:** `v0.5.53`
- **Jumlah butir:** 3
- **Pembagian kerja:** pengembang menindaklanjuti audit forensik database nyata Termux (`selen-termux.db`: 26 sesi, 668 metrik panggilan, 2.016 pesan) serta masukan UX mobile Web UI: (1) menutup 4 akar masalah nyata dari DB — memperluas lantai `max_output_tokens = 32_768` pada `src/providers/openai.rs` untuk model reasoning DeepSeek/StepFun/Qwen3/Kimi/GLM/LongCat (menghilangkan potong 8192 di `oc/deepseek-v4.1-flash-free`), menambahkan auto-recovery 1x untuk `finish_reason=length` di `src/agent/loop.rs` yang otomatis mengarahkan pemecahan modul kecil di dalam giliran yang sama, menghentikan `is_resumed_session = true` paksa pada setiap follow-up aktif `selen web` di `src/app/web_runner.rs` (menghilangkan amnesia konteks & cache miss saat user mengetik `"Lanjutkan"`), dan mengecualikan probe `command -v`/`python -c "import ..."` di `src/agent/corrector.rs` agar tidak memicu false-positive `BELUM TERVERIFIKASI`; (2) mengembalikan footer komposer mobile Web UI agar bersih seperti `v0.5.49` serta memindahkan fitur `/think`, `/rewind`, `/fork`, `/model`, `/usage`, `/status`, `/plan`, `/new`, `/help` ke sistem slash command `/` (`POST /api/command`, 0 token LLM) lengkap dengan popup palette `/` otomatis; dan (3) mendesain ulang kartu unduh `send_file` tanpa emoji (ikon SVG Lucide + badge ekstensi berwarna + tombol `Unduh` responsif mobile) serta rekonstruksi kartu `files` persisten saat halaman Web UI di-refresh; **seluruh sel pengukuran penerimaan live pada mesin produksi adalah pengukuran penerimaan oleh Muse**.

---

## Ringkasan Vonis Butir

- Butir 1 — LULUS: Lantai output 32.768 token untuk model reasoning OpenRouter/DeepSeek/StepFun/Qwen/Kimi (`src/providers/openai.rs`), auto-recovery 1x `finish_reason=length` (`src/agent/loop.rs`), perbaikan cold-resume threshold Web UI (`src/app/web_runner.rs`), dan filter probe lingkungan (`src/agent/corrector.rs`) menutup seluruh temuan forensik `selen-termux.db`.
- Butir 2 — LULUS: Footer komposer mobile kembali bersih tanpa kepadatan tombol, sementara seluruh kontrol baru & Telegram-style commands (`/think`, `/rewind`, `/fork`, `/model`, `/usage`, `/status`, `/plan`, `/new`, `/help`) berjalan instan via `POST /api/command` (0 token LLM) + floating slash palette di `assets/webui-spa.bin`.
- Butir 3 — LULUS: Kartu unduh `send_file` didesain ulang elegan tanpa emoji (badge ekstensi berwarna + ikon SVG + tombol `Unduh` mobile-friendly) dan tetap persisten pasca-refresh lewat `project_messages_for_web`, serta suite uji `tests/v0553_length_recovery_web_slash_commands.rs` (5 tes) lulus di CI Linux & Windows x64 dengan pagar `< 2.000` token tetap terjaga.

---

## Tabel Regresi

| Metrik | Sebelum (v0.5.52) | Sesudah (v0.5.53) | Status |
|---|---:|---:|---|
| Unit & integration test CI Linux (`cargo test`) | 85 suite (388 tes lulus) | 86 suite (393 tes lulus, 0 gagal) | LULUS |
| Unit & integration test CI Windows x64 (`cargo test`) | 75 suite lulus | 76 suite (lulus, 0 gagal) | LULUS |
| Suite uji v0.5.53 (`v0553_length_recovery_web_slash_commands`) | 0 tes | 5 tes (lantai 32K DeepSeek/StepFun, auto-recovery 1x `length`, filter probe `corrector`, `POST /api/command` + kartu `files` persisten, pagar `< 2.000` token) | LULUS |
| Pagu estimasi token awal tugas ringan (`token_efficiency_progressive` + `v0553`) | < 2.000 token | < 2.000 token (lulus, 0 regresi) | LULUS |
| Penerimaan live #1 — tampilan mobile komposer bersih, slash command `/think`/`/fork`/`/rewind`/`/usage`, dan kartu unduh tanpa emoji di `selen.ryukomik.com` | Footer mobile terlalu padat | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Penerimaan live #2 — nol pemotongan `length` 8192 & nol amnesia follow-up `"Lanjutkan"` pada sesi nyata Termux/Web UI | Terpotong 8192 & amnesia pasca-`"Lanjutkan"` | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |

- Tidak diukur — Penerimaan live #1 — tampilan mobile komposer bersih, slash command `/think`/`/fork`/`/rewind`/`/usage`, dan kartu unduh tanpa emoji di `selen.ryukomik.com`: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `web_slash_command_endpoint_and_persistent_send_file_cards`).
- Tidak diukur — Penerimaan live #2 — nol pemotongan `length` 8192 & nol amnesia follow-up `"Lanjutkan"` pada sesi nyata Termux/Web UI: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `reasoning_models_get_32k_output_floor_including_deepseek_and_stepfun` & `length_truncation_auto_recovers_once_without_aborting_turn`).

---

## Tidak Diubah

- Persistent `shell_session` & `visual_preview` (`v0.5.52`), Prompt Cache Boundary & Jam TTL 300 dtk (`v0.5.51`), Reasoning Replay, Mid-Turn Steering, & Login Rate Limiting (`v0.5.50`), serta kontrak `v0518` & `v0537_webui_harvest`: dipertahankan utuh.
- Pagar agent utama A+B ≤ 5.000 token/panggilan, mode TUI, Plain REPL, `selen web`, dan Telegram Gateway: tetap utuh tanpa regresi.
