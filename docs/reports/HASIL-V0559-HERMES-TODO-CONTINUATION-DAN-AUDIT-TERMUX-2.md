# Laporan Rilis SelenCode v0.5.59 — Adaptasi Hermes Todo/Plan Continuity & Perbaikan 4 Celah Audit Termux #2

- **Versi rilis:** `v0.5.59`
- **Jumlah butir:** 3
- **Pembagian kerja:** pengembang menyelesaikan audit forensik `selen-termux_(2).db` sekaligus mengadaptasi kontinuitas todo/plan dari Hermes Agent dengan **0 pemborosan token tambahan**: (1) adaptasi persistensi todo/plan Hermes (`hydrate_plan_state_from_messages` + fallback `pending_checkpoint.plan_json` di `src/agent/loop.rs`, dukungan alias Hermes `content`/`completed` pada `parse_plan_steps_from_value` di `src/tools/plan.rs`, detektor `is_continuation_prompt` untuk `"Lanjutkan"`/`"Kerjakan"`/`"Teruskan"`/`"Continue"` yang otomatis mengaktifkan toolset `plan` + menyuntikkan checklist aktif `[x]`/`[>]`/`[ ]` ke `turn_frozen_plan_block` sehingga baik `"Lanjutkan"` maupun `"Sampai mana"` selalu menyambung pekerjaan lama tanpa kehilangan daftar tahap lintas restart/Web UI); (2) perbaikan 4 celah forensik Termux #2 plus header anti-cache Web UI: alias argumen `edit_file` (`old_text`/`new_text`, `old_string`/`new_string`, `old_str`/`new_str` di top-level & `edits[]` pada `src/tools/file.rs`), perlindungan hasil bacaan `protect_resume_reads` saat `continuation_turn` (`src/agent/loop.rs`) untuk memutus siklus sawtooth prune & baca-ulang 9x, disiplin ukuran `changed_files_section` (0 suntikan pada `is_pure_delivery_prompt` seperti `"Mana kirim kesini"`, pagu 2.000 char pada `status_only_turn` `"Sampai mana"`, dan 6.000 char pada `lean_resume`), kalibrasi `provider_base_overhead_tokens` (`1_800` token untuk `nous/*` & `oc/*` di `src/agent/review.rs`), serta `Cache-Control: no-cache, no-store, must-revalidate` pada HTML & `sw.js` Web UI (`src/web/http.rs`, `src/web/server.rs`); dan (3) menambahkan suite uji deterministik `tests/v0559_hermes_todo_continuation_edit_aliases_and_token_guards.rs` (5 tes) yang memverifikasi seluruh perbaikan plus pagar prompt awal `< 2.000` token; **seluruh sel pengukuran penerimaan live pada mesin produksi adalah pengukuran penerimaan oleh Muse**.

---

## Ringkasan Vonis Butir

- Butir 1 — LULUS: Adaptasi Hermes `TodoStore` (`hydrate_plan_state_from_messages`, `parse_plan_steps_from_value` dengan alias `content`/`completed`, `is_continuation_prompt`) menghidrasi `ctx.plan_state` lintas giliran/restart dan menjaga kontinuitas `"Lanjutkan"` & `"Sampai mana"` pada `turn_frozen_plan_block` dengan 0 overhead pada sesi baru.
- Butir 2 — LULUS: Seluruh 4 perbaikan audit Termux #2 (`edit_file` alias `old_text`/`new_text`/`old_string`/`new_string`, `protect_resume_reads` pada `continuation_turn`, pagar `changed_files_section` pada delivery/status/resume, overhead review `nous/*` & `oc/*` = `1_800`) dan `Cache-Control: no-cache, no-store, must-revalidate` pada HTML & `sw.js` Web UI diterapkan bersih tanpa regresi.
- Butir 3 — LULUS: Suite uji `tests/v0559_hermes_todo_continuation_edit_aliases_and_token_guards.rs` (5 tes) terdaftar di CI Linux & Windows x64 dan lulus penuh bersama seluruh suite regresi dengan pagar `< 2.000` token tetap terjaga.

---

## Tabel Regresi

| Metrik | Sebelum (v0.5.58) | Sesudah (v0.5.59) | Status |
|---|---:|---:|---|
| Unit & integration test CI Linux (`cargo test`) | 90 suite lulus | 91 suite (seluruh tes lulus, 0 gagal) | LULUS |
| Unit & integration test CI Windows x64 (`cargo test`) | 80 suite lulus | 81 suite (seluruh tes lulus, 0 gagal) | LULUS |
| Suite uji v0.5.59 (`v0559_hermes_todo_continuation_edit_aliases_and_token_guards`) | 0 tes | 5 tes (alias `edit_file`, hidrasi & kontinuitas todo Hermes, proteksi sawtooth `lean_resume`, pagar `changed_files_section`, overhead review `nous/oc` + `no-store` HTML + `< 2.000` token) | LULUS |
| Pagu estimasi token awal tugas ringan (`token_efficiency_progressive` + `v0.5.59`) | < 2.000 token | < 2.000 token (lulus, 0 regresi) | LULUS |
| Penerimaan live #1 — perintah `"Lanjutkan"` & `"Sampai mana"` pada sesi lanjutan langsung merujuk todo `[x]`/`[>]`/`[ ]` tanpa mengulang baca 9x | Todo hilang pasca restart & sawtooth prune | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Penerimaan live #2 — `edit_file` pada model `nous/upstage/solar-mini4:free` & `Cache-Control: no-store` pada `selen.ryukomik.com` | Gagal 5x `argumen 'old' wajib` & HTML `no-cache` | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |

- Tidak diukur — Penerimaan live #1 — perintah `"Lanjutkan"` & `"Sampai mana"` pada sesi lanjutan langsung merujuk todo `[x]`/`[>]`/`[ ]` tanpa mengulang baca 9x: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0559_hermes_plan_hydrates_across_turns_and_guides_lanjutkan_and_sampai_mana` & `v0559_lean_resume_lanjutkan_protects_reads_from_sawtooth_prune`).
- Tidak diukur — Penerimaan live #2 — `edit_file` pada model `nous/upstage/solar-mini4:free` & `Cache-Control: no-store` pada `selen.ryukomik.com`: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0559_edit_file_accepts_old_text_old_string_and_edits_aliases` & `v0559_review_overhead_html_cache_control_and_lean_initial_prompt`).

---

## Tidak Diubah

- SPA statis murni Web UI (`v0.5.58`), Smart Error-Aware Shell Compactor & Termux API (`v0.5.57`), manajemen sesi Web UI & Custom Slash Commands (`v0.5.56`), checkpoint disk `/undo` & Live Reasoning (`v0.5.55`), serta dedup skill & guard review (`v0.5.54`): dipertahankan utuh.
- Konstanta publik `DEFAULT_REFRESH_PER_FILE_MAX_CHARS` & `MAX_TOTAL_REFRESH_INJECT_CHARS` (`v0.5.35`), kontrak konsumsi checkpoint (`v0.5.37`), serta pagar agent utama A+B <= 5.000 token/panggilan: tetap utuh tanpa regresi.
