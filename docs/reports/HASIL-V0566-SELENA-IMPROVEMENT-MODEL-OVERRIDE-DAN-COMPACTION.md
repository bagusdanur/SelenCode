# Laporan Rilis SelenCode v0.5.66 — Fix Model Override Sesi & Post-Compaction Watermark Selena Improvement

- **Versi rilis:** `v0.5.66`
- **Jumlah butir:** 3
- **Pembagian kerja:** pengembang menyelesaikan 2 bug nyata pada background **Selena Improvement** yang ditemukan saat live QA `v0.5.65`: (1) pada `src/app/mod.rs` (`make_review_provider`), kini meneruskan override `primary_cfg.model`, `base_url`, dan `context_limit` dari sesi aktif / Web UI / `/model` saat membangun provider review alih-alih kembali memakai default statis `config.toml`; (2) pada `src/store.rs`, `src/agent/review.rs`, dan `src/app/session.rs` (`replace_session_messages`, `last_reviewed_msg_count`, `has_messages_newer_than_last_review`, `record_pending_signal_if_present`, `check_review_eligibility`, `prepare_bg_review_job`, `compact_now_smart`, `handle_rewind`, `handle_fork`, serta pencatatan `provider_error` ke `last_review_skip`), menyesuaikan watermark `covered_msg_count` ketika compaction atau `/rewind` menyusutkan jumlah pesan sesi agar **Selena Improvement** tidak pernah terkunci permanen di status `AlreadyReviewed`; dan (3) menambahkan suite uji deterministik (`tests/v0566_selena_improvement_compaction_and_model.rs` + unit test `make_review_provider_respects_session_model_override` di `src/app/mod.rs`).

---

## Ringkasan Vonis Butir

- Butir 1 — LULUS: `make_review_provider` di `src/app/mod.rs` menghormati override `primary_cfg.model` / `base_url` / `context_limit` milik sesi aktif / Web UI / `/model` sehingga review tidak gagal diam-diam karena kembali ke default `config.toml`.
- Butir 2 — LULUS: `replace_session_messages`, `last_reviewed_msg_count`, `has_messages_newer_than_last_review`, `check_review_eligibility`, dan `Session` menyelaraskan watermark `covered_msg_count` pasca-compaction / `/rewind` / `/fork` serta mencatat kegagalan Call #1 review sebagai `provider_error` di `last_review_skip`.
- Butir 3 — LULUS: Suite uji `tests/v0566_selena_improvement_compaction_and_model.rs` (3 tes) dan unit test `make_review_provider_respects_session_model_override` beserta seluruh suite CI Linux & Windows x64 lulus penuh (0 gagal).

---

## Tabel Regresi

| Metrik | Sebelum (v0.5.65) | Sesudah (v0.5.66) | Status |
|---|---:|---:|---|
| Unit & integration test CI Linux (`cargo test`) | 97 suite lulus | 98 suite (seluruh tes lulus, 0 gagal) | LULUS |
| Unit & integration test CI Windows x64 (`cargo test`) | 87 suite lulus | 88 suite (seluruh tes lulus, 0 gagal) | LULUS |
| Suite uji v0.5.66 (`v0566_selena_improvement_compaction_and_model` + `make_review_provider_respects_session_model_override`) | 0 tes | 4 tes (model override sesi, clamp watermark compaction, fallback legacy post-compaction, & diagnostik `provider_error`) | LULUS |
| Penerimaan live #1 — Background Selena Improvement (`💾 Selena improvement:`) pada sesi aktif model Web UI & pasca-compaction | Terkunci `AlreadyReviewed` (`309 >= 61`) / fallback ke model default `403` | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |

- Tidak diukur — Penerimaan live #1 — Background Selena Improvement (`💾 Selena improvement:`) pada sesi aktif model Web UI & pasca-compaction: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0566_selena_improvement_compaction_and_model` & `make_review_provider_respects_session_model_override`).

---

## Tidak Diubah

- Fitur anti-amnesia compaction Hermes `_keep_running_turn`, guard skrip inspeksi verifikasi, & `selen web --yes` (`v0.5.65`), hard circuit-breaker `LoopGuard` & guard builtin `env_facts` (`v0.5.64`), auto-clear todo & muat sesi awal Web UI (`v0.5.63`): dipertahankan utuh.
- Pagar pagu token request review `<= 5.000` token/panggilan (`MAX_REVIEW_CALL_INPUT_TOKENS`), pembekuan awalan prompt `FROZEN_REVIEW_SYSTEM_PROMPT`, `browser_exec` CDP QA, serta mode TUI, Plain REPL, `selen web`, dan Telegram Gateway: tetap utuh tanpa regresi.
