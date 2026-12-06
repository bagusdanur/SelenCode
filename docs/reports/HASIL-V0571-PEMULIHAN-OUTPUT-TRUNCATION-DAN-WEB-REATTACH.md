# Laporan Rilis SelenCode v0.5.71 — Pemulihan Pemotongan `max_output_tokens` di Giliran yang Sama (Adaptasi Hermes) + `fileCount` & Reattach Reload `selen web`

- **Versi rilis:** `v0.5.71`
- **Jumlah butir:** 5
- **Pembagian kerja:** pengembang membaca langsung modul sumber Hermes (`agent/turn_truncation.py`, `agent/turn_tool_validation.py`, `agent/repetition_guard.py`, `agent/turn_retry_state.py`, dan `agent/conversation_loop.py`), mengadaptasi mekanisme pemulihan pemotongan output ke Rust, memperbaiki `fileCount` di `/api/runs/active` serta ketahanan reattach reload tengah run di Web UI, menjalankan verifikasi `cargo test` & CI, merilis `v0.5.71`, dan men-deploy live ke produksi; pengukuran penerimaan sepenuhnya dilakukan oleh Muse.

---

## Ringkasan Vonis Butir

- Butir 1 — LULUS: Pemulihan tool-call terpotong di giliran yang sama dengan kenaikan otomatis `max_output_tokens` (`boosted_output_cap` + `Provider::stream_chat_with_max_tokens`), deteksi router yang menyamarkan `length` menjadi `tool_calls` (`detect_truncated_tool_calls`), instruksi korektif yang meningkat makin konkret (`≤400 → ≤250 → ≤150 → ≤100` baris), dan batas jujur 4 percobaan beruntun tanpa kemajuan berkas (`MAX_TRUNCATED_TOOL_CALL_RETRIES = 4`) tanpa pernah menerapkan tool call sebagian maupun menyuruh pemilik mengedit config (`v0571_b1_boosted_cap_repetition_guard_overlap_dedup_and_no_config_advice`, `v0571_b1_truncated_tool_call_recovers_in_same_turn_with_auto_boost_and_escalating_nudges`, `v0571_b1_control_stuck_truncations_stop_honestly_after_retry_limit`).
- Butir 2 — LULUS: Pemulihan teks terpotong hingga maks 4 kelanjutan (`MAX_TEXT_CONTINUATION_RETRIES = 4`) dengan nudge sintetis `[Selen-Continuation]` yang disaring dari proyeksi sesi Web UI (`project_messages_for_web_full`) dan diruntuhkan via `collapse_continuation_trail` + deduplikasi tumpang-tindih sambungan (`join_truncated_parts`) menjadi satu pesan asisten utuh di SQLite (`v0571_b1_text_continuation_collapses_and_guards_repetition_and_overflow`).
- Butir 3 — LULUS: Ketiga penjaga anti-putaran-bodong aktif penuh — `is_repetition_dominated` / `is_runaway_repetition` (port 3 lapis dari `agent/repetition_guard.py`), `prompt_filled_context_window` (`< 512` sisa jendela konteks tidak dilanjutkan), dan penutupan jujur kehabisan pagu oleh reasoning tanpa keluaran tampak (`build_thinking_exhausted_closing_message`) (`v0571_b1_text_continuation_collapses_and_guards_repetition_and_overflow`).
- Butir 4 — LULUS: `fileCount` di `GET /api/runs/active` kini melacak seluruh berkas unik yang benar-benar berhasil ditulis/diedit lewat `write_file`/`edit_file`/`lsp_rename` (`RunSnapshot.written_files`) digabung dengan berkas `send_file` tanpa menghitung panggilan yang ditolak/gagal (`v0571_b2_active_runs_filecount_and_mid_run_reload_reattach`).
- Butir 5 — LULUS: Muat ulang di tengah run kembali menyambung utuh ke tampilan run aktif — `fd()` di `nodes/2.CsDuP7Aq.js` melakukan pre-fetch `/api/runs/active` + sesi aktif sebelum mount agar tidak pernah mendarat di daftar sesi kosong, `Qr()` menutup drawer mobile (`d(Wt,!1)`), memakai `credentials:"include"` & `cache:"no-store"`, otomatis menyambung ulang bila stream terputus sementara oleh proxy, dan `handle_run_reattach_stream` menyertakan `dbSessionId` + keepalive 10 detik (`v0571_b2_active_runs_filecount_and_mid_run_reload_reattach`).

---

## Pemetaan Adaptasi Hermes → SelenCode (Bagian 1)

| Mekanisme Hermes (`hermes-agent`) | Adaptasi di SelenCode (`v0.5.71`) | Catatan / Alasan Penyesuaian |
|---|---|---|
| `agent/turn_truncation.py::boosted_output_cap` & `_ephemeral_max_output_tokens` | `src/agent/truncation.rs::boosted_output_cap` + `Provider::stream_chat_with_max_tokens` (`openai.rs`, `anthropic.rs`, `gemini.rs`, `router.rs`) | Formula identik `base * 2^n` (min `requested_cap`, maks `max(32_768, 2*anchor)` dibatasi pagu model/65.536). Efemeral per giliran — tidak pernah menyuruh pemilik mengubah `selencode.toml`. |
| `agent/turn_truncation.py::_retry_truncated_tool_call` (maks 4x + final rollback) | `src/agent/loop.rs` (`MAX_TRUNCATED_TOOL_CALL_RETRIES = 4`) + `build_escalating_tool_truncation_nudge` | Ditambah bimbingan korektif yang **meningkat makin konkret** (`≤400 → ≤250 → ≤150 → ≤100` baris) agar model monolitik seperti Nemotron memecah ke kerangka + `edit_file` bertahap; counter di-reset bila ada penulisan berkas berhasil; sesudah 4x tanpa kemajuan → penutupan jujur `OUTPUT_TRUNCATION_HEADER` tanpa saran edit config. |
| `agent/turn_tool_validation.py:216-222` (router menyamarkan `length` → `tool_calls`) | `src/agent/truncation.rs::detect_truncated_tool_calls` (dipanggil `has_truncated_tool_call`) | Mendeteksi `finish_reason` panjang maupun `_raw` JSON tidak utuh (termasuk tidak berujung `}`/`]`) saat router mengubah `finish_reason` menjadi `"tool_calls"`; tidak pernah mengeksekusi sebagian. |
| `agent/turn_truncation.py::_continue_text` + `collapse_continuation_trail` + `_join_truncated_parts` | `src/agent/truncation.rs::MAX_TEXT_CONTINUATION_RETRIES = 4`, `build_text_continuation_nudge`, `collapse_continuation_trail`, `join_truncated_parts` + filter `project_messages_for_web_full` | Maks 4 kelanjutan teks; jejak fragmen & nudge sintetis `[Selen-Continuation]` hanya hidup di memori, diruntuhkan jadi 1 pesan asisten ter-dedupe sambungan di SQLite, dan disaring dari proyeksi Web UI. |
| `agent/repetition_guard.py::is_repetition_dominated` & `is_runaway_repetition` | `src/agent/truncation.rs::is_repetition_dominated` & `is_runaway_repetition` | Port penuh 3 lapis ke Rust (line dominance, 60-char window count, 32-anchor periodic run; ambang 400 char, ≥5x, ≥50%). Memutus kelanjutan sebelum loop bodong membesar. |
| `agent/turn_truncation.py::_prompt_filled_window` (`_MIN_CONTINUATION_HEADROOM = 512`) & `_THINKING_EXHAUSTED` | `prompt_filled_context_window`, `build_context_window_filled_closing_message`, `build_thinking_exhausted_closing_message` | Melindungi agar parsial akibat jendela konteks penuh (<512 sisa) tidak dilanjutkan, dan kehabisan pagu reasoning tanpa teks tampak langsung ditutup jujur. |
| `agent/turn_retry_state.py::TurnRetryState` | `src/agent/truncation.rs::TurnTruncationState` | Membukukan counter retry, boost efemeral, fragmen teks, dan reset saat ada kemajuan berkas dalam satu struct giliran. |
| Codex Responses `status=incomplete` (`continue_codex_incomplete`), OAuth/Bedrock/Vertex refresh, & Python-only `content_filter` transport hook | **Tidak di-port** (dinyatakan eksplisit) | SelenCode single-binary Rust berkomunikasi lewat 3 transport standar (`openai.rs`, `anthropic.rs`, `gemini.rs` + `DynamicRouterProvider`), tidak memiliki transport khusus OpenAI Codex Responses/Bedrock/Vertex OAuth, dan failover provider sudah ditangani `DynamicRouterProvider`. |

---

## Tabel Regresi

| Metrik | Sebelum (v0.5.70) | Sesudah (v0.5.71) | Status |
|---|---:|---:|---|
| Unit & integration test CI Linux (`cargo test`) | 102 suite lulus | 103 suite (seluruh tes lulus, 0 gagal) | LULUS |
| Unit & integration test CI Windows x64 (`cargo test`) | 92 suite lulus | 93 suite (seluruh tes lulus, 0 gagal) | LULUS |
| Suite uji v0.5.71 (`v0571_truncation_recovery_filecount_and_reattach`) | 0 tes | 5 tes (boosted cap + repetition guard + overlap dedup, pemulihan tool-call 1 giliran, kontrol batas jujur 4x, kelanjutan teks + penjaga repetition/overflow, `fileCount` + reattach reload) | LULUS |
| Penerimaan live Bagian 1 — tugas satu berkas ±1.000 baris dari `max_output_tokens` 8.192 | Mati 2 giliran, 0 berkas | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Penerimaan live Bagian 1 — kontrol kejujuran & regresi berkas kecil / A+B ≤ 5.000 / Resume E | Baseline 0.5.70 | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Penerimaan live Bagian 2 — `fileCount` ≥ 1 saat run menulis berkas & reload tengah run menyambung ulang | `fileCount=0`, reload mendarat di daftar sesi | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |

- Tidak diukur — Penerimaan live Bagian 1 — tugas satu berkas ±1.000 baris dari `max_output_tokens` 8.192: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0571_b1_truncated_tool_call_recovers_in_same_turn_with_auto_boost_and_escalating_nudges`).
- Tidak diukur — Penerimaan live Bagian 1 — kontrol kejujuran & regresi berkas kecil / A+B ≤ 5.000 / Resume E: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0571_b1_control_stuck_truncations_stop_honestly_after_retry_limit` & `v0571_b1_text_continuation_collapses_and_guards_repetition_and_overflow`).
- Tidak diukur — Penerimaan live Bagian 2 — `fileCount` ≥ 1 saat run menulis berkas & reload tengah run menyambung ulang: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0571_b2_active_runs_filecount_and_mid_run_reload_reattach`).

---

## Tidak Diubah

- Semantik cap verifikasi `v0.5.70` (kelas `gagal-jalan-di-shell` vs `dijalankan-dan-gagal` & agregasi per aspek), perbaikan `selen web` `v0.5.68`–`v0.5.69` (login mandiri, S1–S6, B1/B2/B2b, Z1/Z2, Selena Improvement inline), serta kontrak nol-penerapan-sebagian pada tool call terpotong: dipertahankan utuh.
- Gateway Telegram produksi (`selencode-telegram.service`), mode TUI, dan Plain REPL: tidak diubah.
