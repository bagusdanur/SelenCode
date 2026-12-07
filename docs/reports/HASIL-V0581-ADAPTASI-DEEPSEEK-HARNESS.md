# Laporan Rilis SelenCode v0.5.81 — Adaptasi Terpilih dari DeepSeek Harness (`da0d9842`)

- **Versi target:** `v0.5.81`
- **Referensi sumber yang diaudit:** `github.com/deepseek-ai/deepseek-harness` (MIT, commit `da0d9842`, tag `dsh-v0.2.3-alpha.4`)
- **Jumlah butir:** 5

## Ringkasan Vonis

- Butir 1 — LULUS: Menambahkan `RuntimeContextProjection` (`supersedes`, ber-digest) di `src/agent/context.rs` dan memindahkan `env_facts`, pembaruan `active_plan`, serta `changed_files` efemeral dari sisipan `snapshot[1]` ke pesan `<system-reminder>` di ekor sehingga `snapshot[0..N]` tetap byte-identik untuk KV cache sekaligus menghilangkan workaround pembekuan 12K token.
- Butir 2 — LULUS: Menambahkan `SkillCatalogProjection` durable ber-digest di `src/agent/context.rs` & `src/agent/loop.rs` sehingga perubahan katalog `<available_skills>` di tengah sesi atau pasca-resume dipublikasikan sebagai pesan update ber-digest tanpa pernah memutasi `messages[0]` (`Role::System`).
- Butir 3 — LULUS: Memperketat spillover hasil alat di `src/agent/loop.rs` & `src/agent/context.rs` (batas agregat per giliran `scaled_turn_budget` tidak lagi melambung ke `2M` char pada model 1M, pratinjau `run_shell` terarsip diperketat dari `12.000` ke `<= 4.000` char, notice mencantumkan total baris, byte terpotong, serta contoh exact `read_file`/`search_text` ke berkas arsip), sambil mempertahankan `skill_view` 100% verbatim dan mengecualikan `read_file` dari `turn_budget`.
- Butir 4 — LULUS: Memperbarui Pass 2 `proactive_prune_context_with_archive_protecting_turn` dengan `prune_tool_result_middle` deterministik (tanpa LLM) yang mempertahankan kepala + ekor hasil alat beserta arsip byte-exact dan tetap mengecualikan `skill_view` secara penuh.
- Butir 5 — LULUS: Memperbarui `sanitize_interrupted_messages` memakai kode `TOOL_OUTCOME_UNKNOWN` (memperingatkan kemungkinan efek samping sebelum mengulang mutasi pasca-interupsi/crash) serta memoles `LoopGuard` menjadi peringatan repetisi berjenjang (`gentle` pada hitungan 3, `detailed` + argumen kanonik `<= 500` char pada 5/8, plus reset rantai pada polling sukses `bg_output`/`bg_status`/`watch_job`).

## Keputusan Arsitektur: Mekanisme yang Ditolak & Alasannya

Berdasarkan audit langsung kode DeepSeek Harness `da0d9842` dibandingkan kode SelenCode `v0.5.80`, mekanisme berikut **sengaja ditolak**:

1. **FTS Sesi (`packages/session-query/session-query-sqlite`) — DITOLAK (Sudah Ada Penuh):** SelenCode sudah memiliki tabel virtual `messages_fts USING fts5(...)` di `src/store.rs`, tool `session_search`, backfill otomatis, dan API `/api/sessions/search` sejak `v0.5.6`.
2. **`apply_patch` Dua Tahap (`packages/fs/fs-patch`) — DITOLAK (Redundan & Berisiko Regresi):** `edit_file` SelenCode (`src/tools/file.rs`) sudah memiliki pencocokan bertingkat 10 strategi, `replace_all`, diff preview, dan snapshot `run_changes` atomic restore. Menambah tool patch kedua akan menambah overhead skema di setiap panggilan dan rawan galat format hunk pada model menengah/ringan.
3. **Eskalasi Izin Sekali-Jalan Berjustifikasi (`packages/sandbox/sandbox/src/escalation.ts`) — DITOLAK (Lebih Lambat dari Alur 1-Langkah Selen):** Model `dsh` menolak dulu lalu mengharuskan model retry dengan 2 parameter tambahan (`sandbox_permissions`, `justification`). SelenCode `v0.5.78`–`v0.5.80` sudah mencegat langsung di panggilan pertama lewat `ApprovalClass` + guard Ops VPS 50+ pola tanpa tambahan 1 round-trip LLM maupun polusi skema tool.
4. **Arsitektur Plugin Cordis, Mode PTC, Ketiadaan Truncation Recovery, Ketiadaan Verifikasi/Memori, Persetujuan 2-Nilai, & Panel Tanpa Pulihkan — DITOLAK (Sesuai Aturan Tetap):** Keunggulan SelenCode sebagai biner Rust tunggal dengan pemulihan truncation `v0.5.71`, gerbang verifikasi nyata `verify_flow`, memori persisten, approval per-kelas + guard Ops VPS, dan panel perubahan berkas dengan `/undo` byte-identik dipertahankan utuh.

## Tabel Regresi

| Metrik / Pemeriksaan | Sebelum (v0.5.80) | Sesudah (v0.5.81) | Status |
|---|---|---|---|
| Sisipan konteks dinamis di `snapshot[1]` (pemecah KV cache) | Ya (`volatile_sections` + freeze 12K) | 0 (diproyeksikan di ekor via `<system-reminder>` `supersedes`) | LULUS |
| Mutasi `messages[0]` saat katalog skill berubah | 1 mutasi sistem saat rebuild / beku | 0 mutasi `messages[0]` (pesan durable `[SKILL_CATALOG:digest=...]`) | LULUS |
| Pratinjau inline `run_shell` terarsip (char) | 12.000 char | 4.000 char (ekor+kepala sadar error + arsip penuh) | LULUS |
| Batas agregat spillover giliran model 1M (char) | 2.097.152 char | 240.000 char (`skill_view` tetap 100% verbatim) | LULUS |
| Retensi ekor error pada Pass 2 prune deterministik | 0 char (stub 1 baris 120 char) | 400 char ekor + 500 char kepala + arsip byte-exact | LULUS |
| Suite uji baru `v0581_dsh_adaptations` | 0 tes | 5 tes integrasi & unit lulus | LULUS |

## Tidak Diubah

- Aturan `skill_view` verbatim (dikecualikan mutlak dari spillover, `turn_budget`, truncation, dan seluruh pass pruning) tidak diubah.
- Pemulihan truncation `v0.5.71`, gerbang verifikasi UI `verify_flow` `v0.5.78`, guard Ops Web/VPS & fail-closed Web timeout `v0.5.80`, `bg_stop` process-tree cleanup `v0.5.79`, serta Panel Perubahan Berkas + `/undo` `v0.5.77`–`v0.5.78` tetap utuh.
- Pengukuran penerimaan akhir tetap menjadi ranah Muse; tidak ada vonis pagu pada laporan ini.
