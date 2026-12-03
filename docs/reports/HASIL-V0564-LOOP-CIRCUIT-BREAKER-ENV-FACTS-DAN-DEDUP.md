# Laporan Rilis SelenCode v0.5.64 — Hard Circuit-Breaker `LoopGuard`, Fix False Positive `env_facts`, Dedup User Re-Send, & Hard Read-Block Selena Improvement

- **Versi rilis:** `v0.5.64`
- **Jumlah butir:** 3
- **Pembagian kerja:** pengembang menyelesaikan 4+1 perbaikan forensik langsung dari audit database produksi `selen-termux_(4).db` (sesi KasKu `f24a8ebc`, Pasang skills `a7834a9c`, & Bedah helbi.id `d62b3a8d`) dengan **0 pemborosan token awal**: (1) pada `src/agent/corrector.rs`, menambahkan `shell_output_has_nonzero_exit` agar `run_shell` dengan `exit code != 0` dihitung sebagai kegagalan ronde (tidak lagi mereset `no_progress_rounds = 0`), sekaligus memasang hard circuit-breaker `MAX_CONSECUTIVE_IDENTICAL_STAGNATION = 6` untuk memutus pengulangan `(tool, args, result)` identik berturut-turut (mencegah kebocoran 4,63 juta token seperti 15x `awk exit code: 2` dan 10x `update_plan` identik) sambil tetap mengecualikan poller sah, gerbang harness, & kemajuan MCP; (2) pada `src/tools/env_facts.rs`, mengecualikan shell builtins/probe (`command`, `which`, `type`, `test`, `echo`, dll.) di `is_shell_builtin_or_probe` dan melarang fallback `first_command_binary` pada perintah berantai (`;`/`&&`/`||`/`|`) tanpa teks `not found` eksplisit (memperbaiki fakta palsu `missing_cmd:command` yang menambah `+122` token sampah di `d62b3a8d`), pada `src/agent/loop.rs` & `src/agent/mod.rs` menambahkan `is_duplicate_unanswered_user_msg` untuk mendeduplikasi pesan `Role::User` berturut-turut pasca cancel/interupsi (`#2292`/`#2293` KasKu), pada `src/agent/review.rs` menambahkan `is_review_read_only_tool_call` yang memblokir keras tool baca pada langkah terakhir review setelah `REVIEW_FINAL_STEP_BUDGET_HINT` disuntikkan, serta pada `src/tools/file.rs` menambahkan fallback `edit_file` ke `old`/`new` top-level bila model mengirim `edits` dummy bersamaan dengan `old`/`new` valid (`#2320` KasKu); dan (3) menambahkan suite uji deterministik `tests/v0564_forensic_loop_guard_env_facts_dedup_and_review_block.rs` (5 tes) beserta pagar `< 2.000` token awal; **seluruh sel pengukuran penerimaan live pada mesin produksi adalah pengukuran penerimaan oleh Muse**.

---

## Ringkasan Vonis Butir

- Butir 1 — LULUS: Hard circuit-breaker `LoopGuard` (`shell_output_has_nonzero_exit` + `MAX_CONSECUTIVE_IDENTICAL_STAGNATION = 6`) memutus loop `run_shell exit code != 0` dan `update_plan` identik tepat di ronde ke-6 tanpa mengganggu poller sah maupun penolakan gerbang harness.
- Butir 2 — LULUS: Perbaikan `SessionEnvFacts` (`is_shell_builtin_or_probe` + larangan tebak biner pada rantai shell), deduplikasi `Role::User` belum terjawab (`is_duplicate_unanswered_user_msg`), hard read-block langkah terakhir review (`is_review_read_only_tool_call`), dan fallback top-level `old`/`new` pada `edit_file` seluruhnya aktif tanpa regresi.
- Butir 3 — LULUS: Suite uji `tests/v0564_forensic_loop_guard_env_facts_dedup_and_review_block.rs` (5 tes) dan seluruh suite regresi Linux & Windows x64 lulus penuh di CI dengan pagar `< 2.000` token awal tetap terjaga.

---

## Tabel Regresi

| Metrik | Sebelum (v0.5.63) | Sesudah (v0.5.64) | Status |
|---|---:|---:|---|
| Unit & integration test CI Linux (`cargo test`) | 95 suite lulus | 96 suite (seluruh tes lulus, 0 gagal) | LULUS |
| Unit & integration test CI Windows x64 (`cargo test`) | 85 suite lulus | 86 suite (seluruh tes lulus, 0 gagal) | LULUS |
| Suite uji v0.5.64 (`v0564_forensic_loop_guard_env_facts_dedup_and_review_block`) | 0 tes | 5 tes (`LoopGuard` circuit-breaker `run_shell` & `update_plan`, `SessionEnvFacts` anti-`missing_cmd:command`, dedup user re-send, hard read-block review, & fallback `edit_file` + `< 2.000` token) | LULUS |
| Pagu estimasi token awal tugas ringan (`token_efficiency_progressive` + `v0.5.64`) | < 2.000 token | < 2.000 token (lulus, 0 regresi) | LULUS |
| Penerimaan live #1 — Loop salah ketik `run_shell` / `update_plan` identik berhenti otomatis di ronde #6 & tidak ada `missing_cmd:command` pada sesi Termux nyata | 15x `awk` gagal membakar 4,63M token + fakta palsu `missing_cmd:command` | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Penerimaan live #2 — Selena Improvement di langkah terakhir menolak tool baca bandel dan langsung menyelesaikan penulisan `memory`/`skill_manage` | Model tetap memanggil tool baca hingga pagu 27K habis | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |

- Tidak diukur — Penerimaan live #1 — Loop salah ketik `run_shell` / `update_plan` identik berhenti otomatis di ronde #6 & tidak ada `missing_cmd:command` pada sesi Termux nyata: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0564_loop_guard_breaks_shell_nonzero_exit_and_identical_update_plan_loops` & `v0564_env_facts_never_marks_shell_builtin_command_as_missing`).
- Tidak diukur — Penerimaan live #2 — Selena Improvement di langkah terakhir menolak tool baca bandel dan langsung menyelesaikan penulisan `memory`/`skill_manage`: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0564_review_final_step_blocks_read_only_tools_after_hint`).

---

## Tidak Diubah

- Fix muat sesi awal Web UI, auto-clear todo selesai + tombol `×`, & sinyal langkah terakhir Selena Improvement (`v0.5.63`), Live Todo Panel & `ask_user` interaktif Web UI serta 4 perbaikan imutabilitas cache ala Hermes (`v0.5.62`), `browser_exec` Chromium CDP (`v0.5.61`), dan fitur versi sebelumnya: dipertahankan utuh.
- Pagar agent utama A+B <= 5.000 token/panggilan, mode TUI, Plain REPL, `selen web`, dan Telegram Gateway: tetap utuh tanpa regresi.
