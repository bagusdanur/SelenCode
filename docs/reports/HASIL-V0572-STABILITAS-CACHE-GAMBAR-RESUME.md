# HASIL — SelenCode v0.5.72 (Stabilitas Prompt KV Cache Gambar, `lean_resume`, & Verifikasi RuntimeWeb)

- **Versi target:** `v0.5.72`
- **Jumlah butir:** 6
- **Basis audit:** `selen-termux.db` sesi `39ecdf11-6a00-4289-a0e9-98f348c379b1` (`ds/deepseek-flash`, 280 call) + uji live `selen 0.5.72` di atas salinan isolasi DB & sesi yang sama (64 call).

## Ringkasan Vonis Per Butir

- Butir 1 — LULUS: `messages_to_openai` di `src/providers/openai.rs` kini memakai `reanchor_current_turn_user_idx` agar lampiran gambar sintetis `[Lampiran gambar dari read_file: ...]` tidak menghapus `reasoning_content` giliran aktif dan tidak memecah prompt KV cache (terbukti di uji live: cache tetap 93.5%–95.7% saat membaca 2 screenshot PNG baru).
- Butir 2 — LULUS: `strip_old_images_cache_stable` di `src/agent/context.rs` dan `src/agent/loop.rs` memangkas gambar dari giliran lama sejak langkah 0 sementara gambar di dalam giliran aktif dipertahankan byte-identik hingga >6 gambar lalu disapu episodik per batch (sisakan 2), menghentikan mutasi prefiks setiap 2 langkah.
- Butir 3 — LULUS: `cache_aware_proactive_min_reclaim` di `src/agent/context.rs` dan `src/agent/loop.rs` mensyaratkan penghematan minimal 20% konteks pada konteks hangat >=20k token (kecuali >=95% ambang compaction), mencegah prune kecil 6.1k yang memecah cache 45k (terbukti 0 prune palsu di 42k–50.5k pada uji live).
- Butir 4 — LULUS: `lean_resume` di `src/agent/loop.rs` kini mengukur tekanan compaction dan delta prune proaktif terhadap ukuran snapshot aktual (`last_provider_prompt_tokens` + `last_raw_messages_est_at_call`) bukan `messages` mentah pra-resume, serta mengunci (`latch`) `turn_frozen_env_facts` saat melewati 12k token tanpa revert ke langkah 0.
- Butir 5 — LULUS: `src/agent/corrector.rs` memperbaiki `is_inline_helper_shell_cmd` (tidak salah menandai `head -c` / `grep -e`), mengenali `SyntaxError` `node -e` berantai sebagai `gagal-jalan-di-shell`, membebaskan `local_http` dari `narrow_bypass`, dan mencatat `browser_exec` lulus pada aspek `RuntimeWeb`.
- Butir 6 — LULUS: `activate_toolset` di `src/tools/toolsets.rs` menambahkan panduan aktivasi sekaligus 1 panggilan agar hemat prompt cache, dan seluruh unit + integration tests lulus 2/2 di GitHub Actions CI (Linux + Windows x64, run `#47661784134`).

## Tabel Regresi

| Metrik | Sebelum (v0.5.71) | Sesudah (v0.5.72) | Status |
|---|---|---|---|
| Cache hit saat baca screenshot `*.png` | 8.0% | 94.4% | LULUS |
| Prune proaktif buang cache di 45k–50k | 1 | 0 | LULUS |
| Unit tests regresi baru lulus | 0 | 5 | LULUS |
| GitHub Actions CI (`cargo test` Linux + Windows) | 2 | 2 | LULUS |
| Total call uji live fitur anggaran (`ds/deepseek-flash`) | 247 | 64 | LULUS |
| Cache hit uji live fitur anggaran (`ds/deepseek-flash`) | 84.2% | 87.0% | LULUS |

## Tidak Diubah

- Protokol penyimpanan SQLite, skema tabel `messages`/`usage`/`call_token_metrics`, serta kompatibilitas mundur fungsi publik `strip_old_image_blocks_in_snapshot` dan `needs_compaction`.
- Default `proactive_prune_tokens` (96.000) dan `proactive_prune_min_reclaim_tokens` (4.096) pada `ToolBudgetCfg`.
- Daftar toolset bawaan (`CORE_TOOLS`, `RESUME_CORE_TOOLS`) serta arsitektur daemon `selencode-web` dan `selencode-telegram`.
