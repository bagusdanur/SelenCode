# Laporan Rilis SelenCode v0.5.49 — Penutupan Kebocoran Prompt Cache Prefiks pada `update_plan` & Eskalasi Toolset Tengah Giliran

- **Versi rilis:** `v0.5.49`
- **Jumlah butir:** 3
- **Pembagian kerja:** pengembang menutup dua kebocoran prompt cache nyata yang tertangkap pada profil `call_token_metrics`/`usage` sesi produksi (`v0.5.48` 10-call PPT: Call #5/#6/#9 mengalami `cache_read = 0` sebesar ~95K token): (1) membekukan `turn_frozen_plan_block` dan `turn_inject_multistage_directive` sekali di awal giliran pada `src/agent/loop.rs` (hanya disegarkan ulang jika benar-benar terjadi `overflow_compactions > 0`), sehingga pemanggilan `update_plan` di tengah giliran (`pending` → `in_progress` → `done`) tidak lagi mengubah 1 byte pun `Role::System` (`snapshot[0]`), serta (2) menghentikan mutasi diam-diam array `tools` di tengah giliran pada eskalasi `tool_calls_executed >= 8` bila toolset `plan` belum aktif sejak awal giliran (menjaga daftar schema `tools` tetap 100% stabil sepanjang giliran); **seluruh sel pengukuran penerimaan live pada mesin produksi adalah pengukuran penerimaan oleh Muse**.

---

## Ringkasan Vonis Butir

- Butir 1 — LULUS: Pembekuan prefiks `Role::System` terhadap perubahan `plan_state` dan direktif multi-tahap (`src/agent/loop.rs`) menjaga `snapshot[0]` 100% byte-identik melintasi seluruh panggilan `update_plan` dalam satu giliran (sambil tetap menyegarkan rencana bila terjadi kompresi overflow).
- Butir 2 — LULUS: Penghapusan mutasi diam-diam array `tools` tengah giliran (`tool_calls_executed >= 8` di `src/agent/loop.rs`) mencegah cache miss 25K+ token saat giliran panjang berjalan tanpa mengaktifkan toolset baru.
- Butir 3 — LULUS: Suite uji `tests/v0549_plan_prompt_cache_stability.rs` (3 tes: byte-identik `Role::System` melintasi 3 `update_plan` beruntun, stabilitas jumlah `tools` melintasi 9 `write_file`, dan pagar prompt awal `< 2.000` token) lulus di CI Linux & Windows x64 tanpa menambah crate baru.

---

## Tabel Regresi

| Metrik | Sebelum (v0.5.48) | Sesudah (v0.5.49) | Status |
|---|---:|---:|---|
| Unit & integration test CI Linux (`cargo test`) | 81 suite (371 tes lulus) | 82 suite (374 tes lulus, 0 gagal) | LULUS |
| Unit & integration test CI Windows x64 (`cargo test`) | 71 suite lulus | 72 suite (lulus, 0 gagal) | LULUS |
| Suite uji stabilitas cache prefiks (`v0549_plan_prompt_cache_stability`) | 0 tes | 3 tes (prefiks `Role::System` byte-identik melintasi `update_plan`, `tools` stabil >8 aksi, pagar `< 2.000` token) | LULUS |
| Pagu estimasi token awal tugas ringan (`token_efficiency_progressive` + `v0549`) | < 2.000 token | < 2.000 token (lulus, 0 regresi) | LULUS |
| Penerimaan live #1 — rasio `cache_read` pada sesi tugas panjang/PPT di produksi (`est_system` & `active_tools` tidak lagi bermutasi tengah giliran) | 3 cache miss tengah giliran (~95K token hangus di Call #5/#6/#9) | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Penerimaan live #2 — regresi agent utama A+B (≤ 5.000 token/panggilan), Resume E, dan Review 9.000 | lulus | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |

- Tidak diukur — Penerimaan live #1 — rasio `cache_read` pada sesi tugas panjang/PPT di produksi (`est_system` & `active_tools` tidak lagi bermutasi tengah giliran): pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0549_plan_prompt_cache_stability`).
- Tidak diukur — Penerimaan live #2 — regresi agent utama A+B (≤ 5.000 token/panggilan), Resume E, dan Review 9.000: pengukuran penerimaan oleh Muse (pagu token awal `< 2.000` token diverifikasi di CI via `token_efficiency_progressive` & `v0549_plan_prompt_cache_stability::main_agent_lean_prompt_cap_unchanged_v0549`).

---

## Tidak Diubah

- Retensi penuh skill custom aktif & pemulihan slow-drop (`v0.5.48`), fitur kirim/unduh berkas Web UI + modal izin sticky + ketahanan refresh (`v0.5.47`), hardening keamanan & lantai output reasoning `32768` (`v0.5.46`), serta kontrak `v0537_webui_harvest` (`M1`/`M2`/`M3`/`M9`): dipertahankan utuh.
- Pagar agent utama A+B ≤ 5.000 token/panggilan, mode TUI, Plain REPL, dan Telegram Gateway: tetap utuh tanpa regresi.
