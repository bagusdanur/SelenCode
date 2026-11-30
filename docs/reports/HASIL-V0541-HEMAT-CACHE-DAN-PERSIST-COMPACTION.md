# Laporan Rilis SelenCode v0.5.41 — Penghematan Token Sesi Panjang (Stabilisasi Prompt Cache Resume + Persistensi Compaction SQLite ala Hermes)

- **Versi rilis:** `v0.5.41`
- **Jumlah butir:** 3
- **Pembagian kerja:** pengembang menambal 3 temuan pemborosan token nyata yang diaudit langsung dari `selen.db` sesi produksi `c5c312cc` (cache hit jatuh ke ~32% akibat sliding prune per-langkah pada `lean_resume`, reset dedup bacaan tak perlu pada `skill_view`, serta compaction berulang pada setiap `selen resume`), menambahkan suite regresi `tests/v0541_cache_and_compaction_economy.rs`, serta memverifikasi CI Linux + Windows x64; **seluruh sel pengukuran penerimaan live pada mesin produksi adalah pengukuran penerimaan oleh Muse**.

---

## Ringkasan Vonis Butir

- Butir 1 — LULUS: Menghentikan *sliding prune* per langkah pada giliran edit/coding sesi resume (`src/agent/loop.rs`: cabang `lean_resume && step >= 2` kini hanya dijalankan untuk giliran resume baca-saja `!protect_resume_reads`, sedangkan giliran edit/coding sepenuhnya ditangani prune proaktif bergelombang dengan landasan histeresis `proactive_prune_rearm_tokens`), sehingga prefiks pesan tetap 100% byte-identik di antara gelombang prune agar prompt cache provider (Gemini/OpenAI/Anthropic) tetap menempel tinggi.
- Butir 2 — LULUS: Menghentikan reset `dedup.clear_file_reads()` dan `read_tracker.reset_generation()` yang tidak perlu ketika hanya hasil `skill_view` yang diringkas (`pruned_skills > 0` tanpa `pruned_resume_readonly > 0` di `src/agent/loop.rs`), mencegah re-read berulang atas berkas yang isinya masih utuh di konteks.
- Butir 3 — LULUS: Menambahkan `Store::replace_session_messages` (`src/store.rs`, transaksi SQLite atomik dengan redaksi rahasia + sinkronisasi indeks `messages_fts`, port Hermes `commit_compaction` / `rewrite_pruned_rows_in_place`) dan memanggilnya otomatis di `src/agent/loop.rs` setelah `compact_messages_structured` maupun gelombang prune besar (`>= 25` item), sehingga `selen resume` berikutnya langsung memuat generasi pesan terkompresi tanpa mengulang compaction dari ribuan pesan mentah.

---

## Tabel Regresi

| Metrik | Sebelum (v0.5.40) | Sesudah (v0.5.41) | Status |
|---|---:|---:|---|
| Unit & integration test CI Linux (`cargo test`) | 73 suite (345 tes lulus) | 74 suite (349 tes lulus, 0 gagal) | LULUS |
| Unit & integration test CI Windows x64 (`cargo test`) | 63 suite lulus | 64 suite (lulus, 0 gagal) | LULUS |
| Suite uji efisiensi cache & persist compaction (`v0541_cache_and_compaction_economy`) | 0 tes | 4 tes (prefiks byte-identik resume edit, `replace_session_messages` + FTS5 + redaksi, auto-persist compaction, pagar `< 2.000`) | LULUS |
| Pagu estimasi token awal tugas ringan (`token_efficiency_progressive` + `v0541`) | < 2.000 token | < 2.000 token (lulus, 0 regresi) | LULUS |
| Penerimaan live #1 — rasio cache hit & kecepatan `selen resume` pada sesi maraton panjang (`c5c312cc`) | cache hit ~32%, compaction ulang tiap resume | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Penerimaan live #2 — regresi agent utama A+B (≤ 5.000 token/panggilan), Resume E, dan Review 9.000 | lulus | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |

- Tidak diukur — Penerimaan live #1 — rasio cache hit & kecepatan `selen resume` pada sesi maraton panjang (`c5c312cc`): pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0541_cache_and_compaction_economy::resumed_edit_turn_keeps_prefix_byte_identical_across_steps_for_cache` & `compaction_in_run_turn_persists_shrunk_history_to_sqlite`).
- Tidak diukur — Penerimaan live #2 — regresi agent utama A+B (≤ 5.000 token/panggilan), Resume E, dan Review 9.000: pengukuran penerimaan oleh Muse (pagu token awal `< 2.000` token diverifikasi di CI via `token_efficiency_progressive` & `v0541_cache_and_compaction_economy::main_agent_lean_prompt_cap_unchanged_v0541`).

---

## Tidak Diubah

- Mode `selen web` native + PWA (`v0.5.40`), port pruning ekor 6 ronde & re-anchor fail-closed Hermes (`v0.5.39`), Addendum Review/Fork `9.000` / `27.000`, dan perombakan anti-macet (`v0.5.38`): dipertahankan utuh.
- Gerbang keamanan, redaksi secret SQLite/FTS5, Resume E baca-saja, serta pagar prompt awal `< 2.000` token: tidak diubah.
