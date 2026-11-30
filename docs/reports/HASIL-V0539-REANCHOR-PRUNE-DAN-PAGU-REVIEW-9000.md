# Laporan Rilis SelenCode v0.5.39 — Port Mekanisme Prune Hermes Asli (Re-Anchor Fail-Closed + Ekor 6 Ronde) & Addendum Pagu Review/Fork 9.000

- **Versi rilis:** `v0.5.39`
- **Jumlah butir:** 3
- **Pembagian kerja:** pengembang mengimplementasikan port eksak mekanisme pruning ekor giliran aktif Hermes (`reanchor_current_turn_user_idx` fail-closed + `LEAN_TAIL_KEEP_TOOL_ROUNDS = 6` + `LEAN_TAIL_DEMOTE_MIN_CHARS = 1_500`) untuk menutup temuan sesi nyata T34/T35 di `c5c312cc`, menerapkan **Addendum v0.5.36** (kenaikan pagu input review/fork `5.000 → 9.000` token/panggilan dengan pagu total per event bawaan `27.000` token), menambahkan suite uji regresi `tests/v0539_hermes_prune_and_review_9000.rs`, serta memverifikasi GitHub Actions CI (Linux + Windows x64 + Clippy); **seluruh sel pengukuran penerimaan live pada mesin produksi adalah pengukuran penerimaan oleh Muse**.

---

## Ringkasan Vonis Butir

- Butir 1 — LULUS: Re-anchor dinamis indeks baris `Role::User` pembuka giliran aktif (`reanchor_current_turn_user_idx` di `src/agent/context.rs`, dipanggil setiap langkah di `src/agent/loop.rs`) mengikuti persis Hermes `agent/context_compressor_prune.py::_keep_running_turn` (baris 75–91): indeks dihitung ulang tiap langkah sehingga tidak pernah basi sesudah `compact_messages_structured` menyusutkan riwayat raksasa (~1.900 pesan → ~16 pesan, memperbaiki bug amnesia pasca-compaction T35), dan menerapkan kontrak **fail-closed** (melewati pruning bila baris `Role::User` tidak lagi ditemukan atau indeks tidak valid, bukan fallback ke indeks `0`).
- Butir 2 — LULUS: Perlindungan giliran aktif pada `prune_old_tool_results_with_archive_protecting_turn` dan `proactive_prune_context_with_archive_protecting_turn` (`src/agent/context.rs`) kini memakai mekanisme Hermes asli dari `agent/context_compressor_tail.py::demote_stale_tail_tools` (baris 11–12 & 75–117): melindungi penuh **`LEAN_TAIL_KEEP_TOOL_ROUNDS = 6`** ronde tool terbaru pada giliran aktif (seluruh tool: `read_file`, `search_text`, `run_shell`, dll. beserta argumen `ToolUse`-nya), sementara hasil tool giliran aktif yang **lebih tua dari 6 ronde** dan berukuran **`>= LEAN_TAIL_DEMOTE_MIN_CHARS` (1.500 karakter)** diarsipkan ke `pruned/<session_id>/` dan di-demote menjadi stub 1 baris agar giliran maraton panjang (seperti T34 92 ronde) tidak membengkakkan token/panggilan tanpa batas.
- Butir 3 — LULUS: **Addendum v0.5.36 — Pagu Review/Fork Naik ke 9.000** diterapkan bersih:
  - **Pagu input per panggilan review/fork:** **`9.000` token/panggilan** (naik dari `5.000`), didefinisikan pada `src/agent/review.rs::MAX_REVIEW_CALL_INPUT_TOKENS` (juga diekspor ulang di `src/agent/mod.rs` dan ditampilkan dinamis pada `/review status` di `src/app/commands.rs`).
  - **Pagu total per event review:** **`27.000` token/event** (= 3 × 9.000, naik dari `6.000` agar fork multi-langkah tetap memiliki batas keras dan tidak mengembara tanpa ujung), didefinisikan pada `src/agent/review.rs::DEFAULT_REVIEW_EVENT_MAX_TOKENS` dan menjadi nilai bawaan `ReviewCfg::max_tokens` (`default_review_max_tokens()` di `src/config.rs`).
  - Penambahan 2 tahap pemangkasan awal yang lebih kaya di `build_pruned_review_prompt_with_reads_for_session` (`src/agent/review.rs`) agar transkrip kaya memanfaatkan ruang baru `9.000`/panggilan, disertai pagar keras per panggilan (`call_cap`) DAN pagar kumulatif total per event (`max_tokens`) dengan `no_change_reason` spesifik di `review_runs`.

---

## Ringkasan Parameter & Lokasi Konstanta / Konfigurasi

| Parameter / Mekanisme | Sebelum (v0.5.38) | Sesudah (v0.5.39) | Lokasi Konstanta / Konfigurasi |
|---|---|---|---|
| Re-anchor awal giliran aktif | Dihitung 1× pra-loop (`active_turn_start_idx`, bisa basi pasca-compaction) | Dihitung ulang tiap langkah via `reanchor_current_turn_user_idx` + **fail-closed** (`None`/non-User → lewati prune) | `src/agent/context.rs::reanchor_current_turn_user_idx`, `src/agent/loop.rs` |
| Batas perlindungan ekor giliran aktif | Melindungi seluruh `read_file` giliran aktif tanpa batas ronde | **6 ronde tool terbaru** dilindungi utuh (semua tool); > 6 ronde & `>= 1.500` char diarsip + di-demote (port eksak Hermes `demote_stale_tail_tools`) | `src/agent/context.rs::LEAN_TAIL_KEEP_TOOL_ROUNDS` (`6`), `LEAN_TAIL_DEMOTE_MIN_CHARS` (`1_500`) |
| Pagu input per panggilan review/fork | `5.000` token/panggilan | **`9.000` token/panggilan** | `src/agent/review.rs::MAX_REVIEW_CALL_INPUT_TOKENS` (`9_000`), `src/app/commands.rs` |
| Pagu total per event review | `6.000` token (konfigurasi default) | **`27.000` token/event** (batas keras kumulatif `in_tok + out_tok + step_est <= max_tokens`) | `src/agent/review.rs::DEFAULT_REVIEW_EVENT_MAX_TOKENS` (`27_000`), `src/config.rs::ReviewCfg::max_tokens` (`default_review_max_tokens`) |
| Pagar agent utama (A+B & prompt awal) | Prompt awal `< 2.000` token; A+B ≤ 5.000/panggilan | **Tidak berubah** | `src/agent/context.rs`, `tests/token_efficiency_progressive.rs`, `tests/v0539_hermes_prune_and_review_9000.rs` |

---

## Tabel Regresi

| Metrik | Sebelum (v0.5.38) | Sesudah (v0.5.39) | Status |
|---|---:|---:|---|
| Unit & integration test CI Linux (`cargo test`) | 71 suite (335 tes lulus) | 72 suite (340 tes lulus, 0 gagal) | LULUS |
| Unit & integration test CI Windows x64 (`cargo test`) | 61 suite lulus | 62 suite (lulus, 0 gagal) | LULUS |
| Suite regresi baru (`v0539_hermes_prune_and_review_9000`) | 0 tes | 5 tes (re-anchor fail-closed, ekor 6 ronde, review kaya 9.000 + `ag/*`, pagu keras per-event, pagar agent utama) | LULUS |
| Pagu estimasi token awal tugas ringan (`token_efficiency_progressive` + `v0539`) | < 2.000 token | < 2.000 token (lulus, 0 regresi) | LULUS |
| Penerimaan live #1 — koreksi skill bernama pada transkrip kaya (`ag/gemini-4-hydrogen-medium`) → patch selesai + `💾 Selena improvement: Skill '<nama>' patched` | gagal di pagu 5.000 | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Penerimaan live #2 — skenario ramping 0.5.36 + kelahiran skill lewat review | lulus / sebagian | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Penerimaan live #3 — regresi agent utama A+B (≤ 5.000 token/panggilan) & Resume E | lulus | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Penerimaan live #4 — sesi panjang pasca-compaction (T35) & giliran maraton (T34) | amnesia pasca-compaction / 65K avg_in | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |

- Tidak diukur — Penerimaan live #1 — koreksi skill bernama pada transkrip kaya (`ag/gemini-4-hydrogen-medium`) → patch selesai + `💾 Selena improvement: Skill '<nama>' patched`: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0539_hermes_prune_and_review_9000::addendum_review_9000_rich_transcript_completes_patch_with_ag_overhead`).
- Tidak diukur — Penerimaan live #2 — skenario ramping 0.5.36 + kelahiran skill lewat review: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0536_hermes_parity_review_fork`).
- Tidak diukur — Penerimaan live #3 — regresi agent utama A+B (≤ 5.000 token/panggilan) & Resume E: pengukuran penerimaan oleh Muse (pagu token awal `< 2.000` token diverifikasi di CI via `token_efficiency_progressive` dan `v0539_hermes_prune_and_review_9000::main_agent_lean_prompt_cap_unchanged`).
- Tidak diukur — Penerimaan live #4 — sesi panjang pasca-compaction (T35) & giliran maraton (T34): pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0539_hermes_prune_and_review_9000::hermes_reanchor_and_fail_closed_after_compaction` & `hermes_lean_tail_6_rounds_bounds_marathon_turn`).

---

## Tidak Diubah

- Pagar agent utama A+B ≤ 5.000 token/panggilan, prompt awal ramping `< 2.000` token, dan Resume E: tidak disentuh.
- Mekanisme Selena Improvement v0.5.36 lain (fork berperkakas whitelist 5 tool, tulis langsung, backup byte-for-byte + `/review undo`, format laporan tunggal `💾 Selena improvement: ...`, `no_change_reason` wajib tercatat): dipertahankan utuh.
- Seluruh perombakan anti-macet v0.5.38 (`edit_file` 10 strategi Hermes + char-level `find_closest_lines`, `LoopGuard` per-ronde + `is_harness_gate_denial`, isolasi baca spillover/pruned sesi aktif, pagu subagent 30/50): dipertahankan utuh.
