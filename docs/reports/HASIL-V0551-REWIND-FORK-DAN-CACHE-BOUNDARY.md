# Laporan Rilis SelenCode v0.5.51 — `/rewind` & `/fork` Lintas Permukaan, Prompt Cache Boundary, & Jam TTL Cache

- **Versi rilis:** `v0.5.51`
- **Jumlah butir:** 3
- **Pembagian kerja:** pengembang mengimplementasikan Tahap 2 paket paritas Hermes/DeepSeek Harness: (1) `/rewind [n]` & `/fork [judul]` atomik di SQLite (`Store::fork_session`, `Store::rewind_session`, `rewind_messages`, `slice_messages_to_turns`) yang aktif di Plain REPL, TUI, Telegram, dan Web UI (`POST /api/sessions/:id/fork`, `POST /api/sessions/:id/rewind`, serta tombol `Fork` & `Rewind` di header sesi SvelteKit SPA), (2) Prompt Cache Boundary eksplisit di `src/agent/loop.rs` & `src/providers/anthropic.rs` yang memisahkan prefiks statis `snapshot[0]` dari konteks dinamis/volatile (`env_facts` & `changed_files_sec` di pesan `Role::System` indeks 1) sehingga penemuan fakta lingkungan atau perubahan berkas di tengah giliran tidak pernah menghanguskan cache prefiks statis, dan (3) Jam TTL Prompt Cache (`PROMPT_CACHE_TTL_SECS = 300` detik) di bingkai TUI (`App::cache_ttl_remaining_secs`) serta payload SSE `done` + indikator countdown live di Web UI; **seluruh sel pengukuran penerimaan live pada mesin produksi adalah pengukuran penerimaan oleh Muse**.

---

## Ringkasan Vonis Butir

- Butir 1 — LULUS: `/fork` dan `/rewind` bekerja atomik pada SQLite (menyalin pesan, indeks FTS5, & `session_env_facts` tanpa menyentuh sesi sumber; memundurkan `n` giliran user sejati tanpa menghapus `Role::System` dan melewati pesan sintetis) lintas Plain REPL, TUI, Telegram, dan Web UI.
- Butir 2 — LULUS: Prompt Cache Boundary pada `src/agent/loop.rs` dan `src/providers/anthropic.rs` menjaga `snapshot[0]` 100% byte-identik saat `EnvFact` baru ditemukan di tengah giliran serta hanya memberi `cache_control: ephemeral` pada blok statis `system[0]` (blok dinamis `system[1]` bebas berubah tanpa cache miss).
- Butir 3 — LULUS: Jam TTL Prompt Cache 300 detik tampil di TUI & Web UI (dikemas ulang ke `assets/webui-spa.bin`), dan suite uji `tests/v0551_rewind_fork_cache_boundary_ttl.rs` (4 tes integrasi) lulus di CI Linux & Windows x64 dengan pagar prompt awal `< 2.000` token tetap terjaga.

---

## Tabel Regresi

| Metrik | Sebelum (v0.5.50) | Sesudah (v0.5.51) | Status |
|---|---:|---:|---|
| Unit & integration test CI Linux (`cargo test`) | 83 suite (381 tes lulus) | 84 suite (385 tes lulus, 0 gagal) | LULUS |
| Unit & integration test CI Windows x64 (`cargo test`) | 73 suite lulus | 74 suite (lulus, 0 gagal) | LULUS |
| Suite uji v0.5.51 (`v0551_rewind_fork_cache_boundary_ttl`) | 0 tes | 4 tes (SQLite fork/rewind isolasi sumber, Prompt Cache Boundary byte-identik + Anthropic 2-blok, Web `/fork`+`/rewind`+TTL SSE, `/rewind`+`/fork`+pagar `< 2.000` token) | LULUS |
| Pagu estimasi token awal tugas ringan (`token_efficiency_progressive` + `v0551`) | < 2.000 token | < 2.000 token (lulus, 0 regresi) | LULUS |
| Penerimaan live #1 — aksi `Fork` & `Rewind` serta jam countdown `Cache` di `selen.ryukomik.com` | Belum tersedia | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Penerimaan live #2 — rasio cache hit saat `EnvFact` baru muncul di tengah giliran & regresi agent utama A+B (≤ 5.000 token/panggilan) | `env_facts` ikut memutasi `snapshot[0]` | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |

- Tidak diukur — Penerimaan live #1 — aksi `Fork` & `Rewind` serta jam countdown `Cache` di `selen.ryukomik.com`: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `web_session_fork_and_rewind_endpoints_and_cache_ttl_clock`).
- Tidak diukur — Penerimaan live #2 — rasio cache hit saat `EnvFact` baru muncul di tengah giliran & regresi agent utama A+B (≤ 5.000 token/panggilan): pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `prompt_cache_boundary_keeps_static_system_prefix_byte_identical_across_env_facts` & `slash_commands_rewind_fork_and_lean_prompt_cap_v0551`).

---

## Tidak Diubah

- Reasoning Replay & kontrol `/think`, Mid-Turn Steering, serta Login Rate Limiting + FIFO Downloads (`v0.5.50`), stabilitas prefiks `update_plan` (`v0.5.49`), retensi penuh skill custom (`v0.5.48`), dan kontrak `v0537_webui_harvest`: dipertahankan utuh.
- Pagar agent utama A+B ≤ 5.000 token/panggilan, mode TUI, Plain REPL, dan Telegram Gateway: tetap utuh tanpa regresi.
