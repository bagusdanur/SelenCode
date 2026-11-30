# Laporan Rilis SelenCode v0.5.38 — Rombak Total Anti-Macet (Riset Hermes + DeepSeek Harness + Replay Sesi Nyata `c5c312cc`)

- **Versi rilis:** `v0.5.38`
- **Jumlah butir:** 6
- **Pembagian kerja:** pengembang melaksanakan riset forensik *read-only* terhadap sesi box `c5c312cc-63b2-4dbe-b7e0-ae48c94f6163` + riset sumber primer **Hermes Agent** (box rev `ae2a81ccc0` / `NousResearch/hermes-agent`) & **DeepSeek Harness** (`deepseek-ai/deepseek-harness`), menyusun `docs/research/RISET-ANTI-MACET.md`, merombak kompleks anti-macet, membangun uji putar-ulang berbasis fixture nyata `c5c312cc` (`tests/v0538_anti_stall_overhaul.rs`), memverifikasi GitHub Actions CI (Linux + Windows x64 + Clippy), dan menerbitkan rilis `v0.5.38`; **seluruh sel pengukuran penerimaan live pada mesin produksi adalah pengukuran penerimaan oleh Muse**.

---

## Ringkasan Vonis Butir

- Butir 1 — LULUS: Berkas riset Fase 1 `docs/research/RISET-ANTI-MACET.md` disusun tuntas sebelum perubahan kode, memuat forensik penuh seluruh 33 giliran (1.666 pesan, 824 panggilan, 1.145 hasil tool, 4 `review_runs`, 2 `session_checkpoints`, 2 `session_env_facts`, 14 `gateway_ingress_log`) sesi box `c5c312cc-63b2-4dbe-b7e0-ae48c94f6163`, inventaris 15 masalah (M1–M15) lengkap dengan status pasca-0.5.37, serta tabel pemetaan titik cekikan Selen → Hermes → DeepSeek Harness → keputusan ADOPSI/ADAPTASI/TOLAK.
- Butir 2 — LULUS: `edit_file` (`src/tools/file.rs`) dirombak mengadopsi rantai 10 strategi `tools/fuzzy_match.py` Hermes (`exact`, `line_trimmed`, `indent_preserving`, `whitespace_normalized`, `escape_normalized`, `trimmed_boundary`, `unicode_normalized`, `whitespace_collapsed`, `gutter_stripped` `N|`, `block_anchor`, `context_aware`) + idempotensi `already_applied` + catatan jujur strategi/batas aproksimasi; `find_closest_lines` kini berbasis kemiripan tingkat-karakter (`> 0.30`, top-3 wilayah bernomor + visualisasi tab/spasi `→`/`·`, memperbaiki bug lama `TextDiff::from_lines` = 0 pada diff 1 baris); kontradiksi kompresi-vs-ketepatan (kejadian T32 17:35 & T30 msg 3348/3350) diputus dari 3 sisi (perlindungan `read_file` giliran aktif di `src/agent/context.rs` ala Hermes `_keep_running_turn`, pengecualian `read_file` dari `force_spillover` di `src/agent/loop.rs` ala DeepSeek Harness `spill-policy/src/index.ts:136`, dan pembacaan berkas SEGAR dari disk saat `edit_file`); pesan galat tool utama (`security.rs`, `read_file`, `search_text`, `skill_edit`) diperkaya agar model pulih dalam satu langkah.
- Butir 3 — LULUS: `LoopGuard` (`src/agent/corrector.rs`) dan `run_turn_inner` (`src/agent/loop.rs`) dirombak mengadopsi pola Hermes `conversation_loop.py` + DeepSeek Harness `packages/guard/repeat-tool-reminder/src/index.ts`: evaluasi stagnasi kini per **ronde LLM** (`begin_round`/`finish_round`, 1 batch paralel gagal = maks 1 ronde), `tool_fail_limit` kumulatif yang dulu menuduh palsu *"argumen identik"* lintas berkas berbeda dihapus total, pengingat advisory hanya pada `(tool, canonical_args)` identik (`REPEAT_REMINDER_THRESHOLDS = [3, 5, 8]`), setiap keberhasilan menyela langsung me-reset hitungan buntu ke `0`, dan rem keras baru berhenti pada buntu sungguhan `MAX_NO_PROGRESS_ROUNDS = 6` ronde penuh tanpa kemajuan (naik dari `4` panggilan individual dalam 1 batch) dengan penutup parsial jujur (`[PENUTUP PARSIAL — buntu sungguhan]`).
- Butir 4 — LULUS: Klasifikasi eksplisit `is_harness_gate_denial` (`src/agent/corrector.rs`) mengecualikan seluruh penolakan gerbang harness sendiri (path di luar folder project, arsip spillover sesi lain, symlink/rahasia/`node_modules`, perintah terlarang shell, mode `read-only`, penolakan approval user) dari penghitung error & rem stagnasi; replay persis Fixture T28 (5× `read_file` paralel ditolak gerbang folder) terbukti tidak memicu rem dan giliran lanjut hingga selesai.
- Butir 5 — LULUS: `resolve_in_session_archive` (`src/security.rs`) + `Ctx::resolve_read_path` (`src/tools/mod.rs`, dipakai `read_file` & `search_text`) mengizinkan pembacaan read-only terhadap arsip `spillover` dan `pruned` milik sesi aktif (`<data_dir>/selencode/{spillover,pruned}/<active_session_id>/`), sementara arsip sesi lain, traversal `..`, symlink keluar, serta operasi tulis (`write_file`/`edit_file`) ke folder spillover tetap ditolak keras.
- Butir 6 — LULUS: Tata kelola langkah mengikuti pola perjalanan Hermes (`IterationBudget`): agent utama tetap `max_steps = 0` (tak terbatas) + dinding waktu 900 dtk + checkpoint pra-timeout; pagu perjalanan subagent (`src/agent/subagent.rs`) dinaikkan ke skala Hermes (`CHILD_MAX_STEPS: 10 → 30`, `WORKER_MAX_STEPS: 16 → 50`); seluruh suite CI + pagar estimasi token awal `< 2.000` token tetap hijau tanpa regresi (regresi live A+B ≤ 5.000 & Resume E: pengukuran penerimaan oleh Muse).

---

## Pemetaan Klaim → Riset & Bukti Replay Sesi Nyata `c5c312cc`

Rincian lengkap riset primer & inventaris 15 masalah sesi `c5c312cc` tersedia di `docs/research/RISET-ANTI-MACET.md`.

### 1. Perbandingan Angka Ambang Lama (v0.5.37) vs Baru (v0.5.38)

| Parameter / Mekanisme | Lama (v0.5.37) | Baru (v0.5.38) | Dasar Riset |
|---|---|---|---|
| Satuan hitung stagnasi | Per **panggilan tool** (`4` call gagal dalam 1 batch paralel = langsung mati!) | Per **ronde LLM** (`begin_round`..`finish_round`; 1 batch paralel = maks 1 ronde) | Hermes `conversation_loop.py` (nol per-call kill) + forensik M1 `c5c312cc` (8/8 kematian dari 1 batch paralel) |
| Ambang rem buntu sungguhan | `MAX_CONSECUTIVE_ERRORS = 4` (per call) | `MAX_NO_PROGRESS_ROUNDS = 6` (ronde penuh berturut-turut nol kemajuan; reset 0 pada tiap sukses) | Adaptasi Hermes + DSH `repeat-tool-reminder` |
| Penolakan gerbang harness | Dihitung error stagnasi (6/8 kematian: T06..T28, T30) | **Dikecualikan total** (`is_harness_gate_denial`) | Forensik M2 `c5c312cc` + DSH `tool-fs/src/error.ts` |
| Pengingat pengulangan | `tool_fail_limit = Some(3)` kumulatif tanpa reset → tuduhan palsu *"argumen identik"* | Dihapus; diganti pengingat advisory pada `(tool, canonical_args)` identik `[3, 5, 8]` | DSH `packages/guard/repeat-tool-reminder/src/index.ts` |
| Strategi fuzzy `edit_file` | 4 strategi (`exact`, `line_trimmed`, `indent_preserving`, `unicode_normalized`) | **10 strategi + kupas gutter `N\|` + `already_applied`** | Hermes `tools/fuzzy_match.py` (856 baris) |
| Diagnostik `edit_file` gagal | `TextDiff::from_lines` ambang `0.45` (buta 15/25 kegagalan di `c5c312cc`!) | `find_closest_lines` char-level `> 0.30`, top-3 wilayah segar + visualisasi `→`/`·` | Hermes `tools/fuzzy_match.py::find_closest_lines` |
| Spillover `read_file` | `turn_budget` memaksa spillover `read_file` > 2 KB (`T30` msg 3348/3350!) | `read_file` dikecualikan dari `force_spillover` (`tool_name != "read_file"`) | DSH `packages/spill/spill-policy/src/index.ts:136` |
| Pruning `read_file` giliran aktif | Dipangkas intra-turn oleh `prune_old_tool_results` / `proactive_prune` | Dilindungi penuh sepanjang giliran aktif (`active_turn_start_idx`) | Hermes `agent/context_compressor_prune.py::_keep_running_turn` |
| Pagu perjalanan subagent | `CHILD_MAX_STEPS = 10`, `WORKER_MAX_STEPS = 16` | `CHILD_MAX_STEPS = 30`, `WORKER_MAX_STEPS = 50` | Hermes `tools/delegate_tool_config.py` (`delegation.max_iterations = 50`) |

### 2. Bukti Sebelum vs Sesudah pada Pola Nyata Sesi `c5c312cc`

| Pola Nyata Sesi `c5c312cc` | Hasil di Binary Lama (`v0.5.37`, Rekaman DB) | Hasil di Binary Baru (`v0.5.38`, `tests/v0538_anti_stall_overhaul.rs`) |
|---|---|---|
| **T28 (17:07 WIB, msg 3256–3259):** 5× `read_file` paralel ke `/data/workspace/selen-webui/...` ditolak gerbang folder | **GAGAL / MATI:** `stagnated = true` di langkah 1 (18 dtk, 0 edit, `"Gagal: pagu langkah habis"`) | **LULUS (`replay_t28_five_parallel_folder_denials_never_trigger_stagnation_brake`):** 0 hitungan stagnasi, giliran lanjut ke langkah 2–3, pesan galat mengajar `/workspace add` |
| **T30 (17:18 WIB, msg 3348–3353):** 57 aksi sukses + 1× baca spillover + 4× `edit_file` paralel gagal (`selen.ts`, `selenConfig.ts`, `sessionStore.ts`, `selenBridge.ts`) | **GAGAL / MATI:** `read_file` 2 KB di-spill, spillover ditolak, 4 `edit_file` tanpa hint, `LoopGuard` berbohong *"argumen identik 3×"*, giliran 92% sukses dibunuh | **LULUS (`replay_t30_mixed_57_ok_5_err_spillover_isolation_and_one_step_recovery`):** tidak stagnasi, spillover sesi aktif terbaca (sesi lain ditolak), `selen.ts` 1-baris memberi `Maksudmu baris ...` segar & pulih dalam 1 langkah |
| **T32 (17:35 WIB, msg 3545–3547):** 4× `edit_file` paralel pada komponen Web UI (`ApprovalDialog`, `ImprovementBanner`, `Sidebar` ×2) sesudah `read_file` diringkas | **GAGAL / MATI:** 4 kegagalan paralel dalam 1 ronde langsung menutup giliran dengan `"Batas langkah tercapai"` | **LULUS (`replay_t32_active_turn_read_file_protected_and_four_parallel_edit_failures_recover`):** `read_file` giliran aktif dilindungi dari pruning, 4 `edit_file` gagal tidak memutus giliran, baris segar ditampilkan & model pulih via `indent_preserving` |

---

## Tabel Regresi

| Metrik | Sebelum (v0.5.37) | Sesudah (v0.5.38) | Status |
|---|---:|---:|---|
| Unit & integration test CI Linux (`cargo test`) | 70 suite (330 tes lulus) | 71 suite (335 tes lulus, 0 gagal) | LULUS |
| Unit & integration test CI Windows x64 (`cargo test`) | 60 suite lulus | 61 suite (lulus, 0 gagal) | LULUS |
| Uji replay sesi nyata `c5c312cc` (`v0538_anti_stall_overhaul`) | 0 tes | 5 tes replay & verifikasi (5 lulus, 0 gagal) | LULUS |
| Pagu estimasi token awal tugas ringan (`token_efficiency_progressive` + `v0538`) | < 2.000 token | < 2.000 token (lulus, 0 regresi) | LULUS |
| Kriteria #1 live — berkas riset Fase 1 + inventaris `c5c312cc` + ketelusuran Fase 2 | belum ada | pengukuran penerimaan oleh Muse (berkas `docs/research/RISET-ANTI-MACET.md` sudah ada di repo) | Menunggu verifikasi Muse |
| Kriteria #2 live — edit bergeser whitespace berhasil (strategi tercatat) + edit mustahil pulih 1 koreksi | 25/50 `edit_file` gagal, 15/25 tanpa hint | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Kriteria #3 live — skenario campuran (sukses diselingi gagal pulih) tidak divonis stagnasi | T30 (57/62 sukses) & T32 dibunuh rem | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Kriteria #4 live — penolakan gerbang harness beruntun tidak memicu rem | T28 (5× `read_file` ditolak) mati 18 dtk | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Kriteria #5 live — spillover sesi aktif terbaca `read_file`; sesi lain ditolak | T30 `read_file` spillover ditolak | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Kriteria #6 live — regresi A+B (≤ 5.000 token/panggilan) & Resume E | baseline v0.5.37 | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |

- Tidak diukur — Kriteria #1 live — berkas riset Fase 1 + inventaris `c5c312cc` + ketelusuran Fase 2: pengukuran penerimaan oleh Muse (dokumen lengkap di `docs/research/RISET-ANTI-MACET.md`).
- Tidak diukur — Kriteria #2 live — edit bergeser whitespace berhasil (strategi tercatat) + edit mustahil pulih 1 koreksi: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0538_anti_stall_overhaul::hermes_fuzzy_strategies_*` & `replay_t30_*`/`replay_t32_*`).
- Tidak diukur — Kriteria #3 live — skenario campuran (sukses diselingi gagal pulih) tidak divonis stagnasi: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0538_anti_stall_overhaul::replay_t30_*` & `genuine_deadlock_*`).
- Tidak diukur — Kriteria #4 live — penolakan gerbang harness beruntun tidak memicu rem: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0538_anti_stall_overhaul::replay_t28_*`).
- Tidak diukur — Kriteria #5 live — spillover sesi aktif terbaca `read_file`; sesi lain ditolak: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0538_anti_stall_overhaul::replay_t30_*`).
- Tidak diukur — Kriteria #6 live — regresi A+B (≤ 5.000 token/panggilan) & Resume E: pengukuran penerimaan oleh Muse (pagu token awal `< 2.000` token diverifikasi di CI via `token_efficiency_progressive` dan `v0538_anti_stall_overhaul::genuine_deadlock_*`).

---

## Tidak Diubah

- Dinding timeout 900 detik gateway Telegram (`src/app/telegram_runner.rs`) & checkpoint pra-timeout (`v0.5.37`): dipertahankan utuh.
- Gerbang keamanan: approval, sandbox (`read-only`/`workspace-write`), redaksi rahasia, blokir file rahasia, dan penolakan path di luar workspace terdeklarasi (+ arsip spillover/pruned sesi aktif saja): tidak dilonggarkan.
- Pagar skenario uji agent utama A+B ≤ 5.000 token/panggilan dan pagu review/fork (`src/agent/review.rs`, `src/config.rs` — addendum pagu review 9.000 tetap antre terpisah): tidak disentuh.
- Mekanisme `v0.5.32`–`v0.5.37` lain (dedup bacaan, cap verifikasi berbasis `exit_code`, retry kosong berjenjang, `gateway_ingress_log`, `session_env_facts`, `extra_workspaces`, passthrough env, delegasi paralel): dipertahankan utuh.
