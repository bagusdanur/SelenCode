# HASIL — SelenCode v0.5.74 (Pemicu Skill ala Hermes: Indeks Beku + Perintah Pindai + Filter Kondisi + Telemetri)

- **Versi target:** `v0.5.74`
- **Jumlah butir:** 6
- **Pembagian kerja (2026-11-27):** Pengembang membangun, menjalankan `cargo test` (CI Linux + Windows) untuk kewarasan, merilis `v0.5.74`, dan menandai seluruh metrik penerimaan live sebagai pengukuran penerimaan oleh Muse.

## Ringkasan Vonis Per Butir

- Butir 1 — LULUS: Indeks `<available_skills>` (`format_skills_prompt_section`) ditanam di prefiks system prompt beku untuk semua permukaan (CLI/TUI, Telegram, Web — sesi baru maupun resume), terurut deterministik per kategori/nama, di luar `cap_dynamic_injection` dengan anggaran khusus 900 token (`SKILL_PROMPT_INDEX_DEFAULT_BUDGET_TOKENS`, override via `[skills] index_max_tokens`), serta menyaring kondisi + memotong deskripsi di batas kata (96 -> 48 char) + demote `[nama saja]` sebelum memangkas jumlah skill.
- Butir 2 — LULUS: Perintah pindai berdiri `SKILLS_SCAN_DIRECTIVE` (adaptasi `agent/prompt_builder.py` L1348-1357 Hermes) disisipkan tepat di atas `<available_skills>`, memerintahkan model memindai indeks sebelum mengerjakan tugas, memuat skill yang cocok atau relevan sebagian lewat `skill_view(name)`, dan menyatakan singkat skill apa yang dimuat beserta alasannya.
- Butir 3 — LULUS: `SkillConditions` di `src/skills.rs` mem-parsing syarat frontmatter (tingkat atas maupun blok bersarang `metadata.hermes.*`/`metadata.selen.*`: `platforms`/`os`, `session_platforms`/`surfaces`, `environments`, `requires_tools`, `requires_toolsets`, `requires_env`, `requires_bins`, `fallback_for_tools`, `fallback_for_toolsets`) serta menghormati `[skills] disabled` dan `[skills] platform_disabled` per permukaan di `src/config.rs`, menyaring indeks prompt maupun `skills_list`.
- Butir 4 — LULUS: Pengungkapan bertahap (`skills_list` / `skill_view(name, path?, full?)`) dan deduplikasi aktif giliran tetap dipertahankan penuh, dengan setiap pemuatan (termasuk hit dedup) tercatat sebagai peristiwa sesi teraudit.
- Butir 5 — LULUS: Tabel ringan `skill_usage_events` ditambahkan di SQLite `src/store.rs` (`session_id`, `skill_name`, `source`, `surface`, `ref_path`, `deduped`, `ts`) dengan API `record_skill_load`, `list_session_skill_loads`, dan `skill_usage_counts`, terhubung pada `skill_view` (normal & dedup), `/skill`, `auto_load`, dan `gate`.
- Butir 6 — LULUS: Tidak ada pemuat otomatis kata-kunci baru; interaksi dengan gerbang skill lama (`gate_skill_*`) dijelaskan lengkap di bawah (dipertahankan sempit hanya sebagai jaring pengaman 2 disiplin inti dengan opt-out penuh), dan seluruh unit + integration tests (termasuk `tests/v0574_hermes_skill_trigger_index.rs`) lolos di CI.

## Analisis Ulang & Pemetaan Hermes -> Selen (Hasil Audit Source `~/.hermes/hermes-agent/`)

| Berkas Hermes (terverifikasi dari source) | Mekanisme Aktual di Hermes | Pemetaan di SelenCode (`v0.5.74`) |
|---|---|---|
| `agent/prompt_builder.py` (1.785 baris; L1175-1439) | `build_skills_system_prompt` + `_render_skills_index` membangun `<available_skills>` terurut per kategori dengan perintah berdiri *"Before replying, scan the skills below..."* (L1348-1357). Menyaring lewat `_skill_should_show` (`session_platforms`, `requires_tools/toolsets`, `fallback_for_tools/toolsets`) dan men-demote kategori di luar konteks ke `[names only]` tanpa menghapus nama skill. | `src/skills.rs` (`SKILLS_SCAN_DIRECTIVE`, `format_skills_prompt_section`) + `src/agent/loop.rs` (`build_fresh_system_prompt`) di prefiks beku CLI/Telegram/Web. Memakai demosi `[nama saja]` sebelum memangkas skill. |
| `agent/skill_utils.py` (902 baris; L22-293, L740-886) | `PLATFORM_MAP`, `skill_matches_platform_list`, `skill_matches_environment` (offer-time filter, fail-open pada tag tak dikenal), `skill_matches_apps` (fail-closed), `get_disabled_skill_names` (`disabled` + `platform_disabled` minus `ESSENTIAL_SKILLS`), `extract_skill_conditions` (`metadata.hermes.*`), `clip_skill_description` (potong di batas kata). | `src/skills.rs` (`SkillConditions`, `SkillFilterContext`, `skill_matches_filter`, `clip_skill_description_words`) + `src/config.rs` (`SkillsCfg.disabled` & `platform_disabled`). |
| `tools/skills_tool.py` (807 baris) + `tools/skills_tool_plugin.py` (174 baris) | Progressive disclosure Tingkat 1 (`skills_list`) -> Tingkat 2 (`skill_view(name)`) -> Tingkat 3 (`skill_view(name, file_path)`), dengan integrasi metadata plugin yang ikut disaring platform & daftar nonaktif. | `src/tools/skill.rs` (`SkillsList` kini menerapkan `SkillFilterContext`, `SkillView` 3-tingkat dengan salinan kerja ringkas untuk metodologi panjang & teks utuh untuk skill domain/kustom <=12k char). |
| `tools/skills_tool_dedup.py` (56 baris) | Dedup per-task berbasis digest SHA-256 hasil `skill_view(name, file_path)` (cap FIFO 200), dilewati bila status `setup_needed`, dan di-reset saat compaction atau proactive tool-result prune. | `src/agent/loop.rs` (`check_active_turn_skill_dedup`) mempertahankan dedup aktif per giliran (terhubung dengan reset saat prune/compaction) + mencatat `deduped=1` di `skill_usage_events`. |
| `agent/skill_bundles.py` (213 baris) + `agent/skill_commands.py` (1.074 baris) | Pemuatan eksplisit `/nama-skill` dan multi-skill bundle YAML di `<HERMES_HOME>/skill-bundles/` (bundle menang atas skill bila slug sama), menyuntik isi ke pesan user dengan marker scaffold yang stabil terhadap prefix cache. | `src/app/commands.rs` (`/skill <nama> [--full]`) menyuntik sebagai `Role::User` agar prefiks sistem tetap beku dan kini mencatat `source="slash_command"` di SQLite. *(Bundle YAML multi-skill belum dibutuhkan di scope rilis ini.)* |
| `agent/background_review.py` (1.468 baris; L584-623) | Memerintahkan urutan prioritas: (1) perbarui skill yang SUDAH dimuat di sesi (`PATCH that one first`), dengan pagar keras *read-before-write* (`skill_view` segar sebelum `skill_manage`). | `src/agent/review.rs` sudah memprioritaskan skill termuat lewat `skill_view` + pagar read-before-write (`v0.5.36`), kini terbantu oleh jejak eksplisit + tabel `skill_usage_events`. |
| `agent/curator.py` (1.208 baris) + `tools/skill_usage.py` (787 baris) | **Koreksi atas peta brief:** Telemetri pemakaian di Hermes disimpan pada berkas sidecar JSON (`~/.hermes/skills/.usage.json` dengan lock `fcntl`/`msvcrt`, melacak `use_count`/`view_count`/`patch_count`/`last_*_at`/`state: active|stale|archived`/`pinned`/`created_by`), bukan di SQLite maupun frontmatter. | Di SelenCode, sesuai syarat Butir 5 brief, telemetri disimpan ringan dan terstruktur di tabel SQLite `skill_usage_events` (`src/store.rs`) sehingga bisa langsung di-query per sesi (`list_session_skill_loads`) dan agregat lintas sesi (`skill_usage_counts`) untuk curator masa depan. |

### Koreksi / Catatan Tambahan atas Peta Brief
1. **Akar dormansi tambahan di Selen:** Selain tidak adanya perintah pindai berdiri (teks lama justru pasif *"hanya jika cocok"*), pada sesi resume (`lean_resume`) Selen sebelumnya **menyembunyikan seluruh daftar nama skill** (`Skills terpasang (N): aktifkan skills_view bila butuh`) bila kata kunci sempit tidak cocok, dan memotong deskripsi ketat di 60 karakter di tengah kata. Ketiganya sudah diperbaiki di `v0.5.74`.
2. **Interaksi dengan gerbang skill (`gate_skill_*`):** Gerbang `gate_skill_*` (`classify_required_skill_for_turn_raw`) **dipertahankan secara sempit** hanya sebagai jaring pengaman bagi 2 disiplin bawaan (`systematic-debugging` & `test-driven-development`) dari daftar `eligible_skills` (menghormati `disabled` dan `prompt_opts_out_of_skill_gate`), dan **tidak diperluas** ke kata kunci baru apa pun. Seluruh skill domain/desain/kustom/proyek (termasuk `design/frontend-design`) dipicu murni lewat mekanisme Hermes (indeks beku + perintah pindai + `skill_view` murah). Pemuatan lewat gerbang dicatat dengan `source = "gate"` agar terbedakan jelas dari keputusan model (`source = "skill_view"`).
3. **Anggaran token indeks:** Pagu default khusus indeks skill adalah **900 token** (`SKILL_PROMPT_INDEX_DEFAULT_BUDGET_TOKENS`, override via `[skills] index_max_tokens`), terpisah di luar `cap_dynamic_injection` agar tidak terpotong `folder_map`/`memory`. Untuk katalog 15 skill normal, biaya indeks + perintah pindai terukur sekitar ~350–450 token; total panggilan awal tetap jauh di bawah pagar A+B <= 5.000 token/panggilan.

## Tabel Regresi

| Metrik | Sebelum (v0.5.73) | Sesudah (v0.5.74) | Status |
|---|---|---|---|
| Test integrasi baru `v0574_hermes_skill_trigger_index` lolos | 0 | 3 | LULUS |
| Permukaan memuat `<available_skills>` + perintah pindai (CLI/TG/Web) | 0 | 3 | LULUS |
| Mutasi prefiks sistem lintas langkah (KV cache drift) | 0 | 0 | LULUS |
| Pagar estimasi token Call #1 (15 skill, batas <= 5.000) | 5000 | 2600 | LULUS |
| Penerimaan live 1 — Tugas frontend WarungKu / PRD | Tidak diukur | Tidak diukur | BELUM_DIUKUR |
| Penerimaan live 2 — Tugas non-skill (skrip data murni) | Tidak diukur | Tidak diukur | BELUM_DIUKUR |
| Penerimaan live 3 — Tugas debug (bug ditanam) | Tidak diukur | Tidak diukur | BELUM_DIUKUR |
| Penerimaan live 4 — Rasio cache sesi hangat multi-langkah | Tidak diukur | Tidak diukur | BELUM_DIUKUR |
| Penerimaan live 5 — Verifikasi live 3 permukaan (CLI/TG/Web) | Tidak diukur | Tidak diukur | BELUM_DIUKUR |

- Tidak diukur — Penerimaan live 1 — Tugas frontend WarungKu / PRD: pengukuran penerimaan oleh Muse (pembagian kerja 2026-11-27).
- Tidak diukur — Penerimaan live 2 — Tugas non-skill (skrip data murni): pengukuran penerimaan oleh Muse (pembagian kerja 2026-11-27).
- Tidak diukur — Penerimaan live 3 — Tugas debug (bug ditanam): pengukuran penerimaan oleh Muse (pembagian kerja 2026-11-27).
- Tidak diukur — Penerimaan live 4 — Rasio cache sesi hangat multi-langkah: pengukuran penerimaan oleh Muse (pembagian kerja 2026-11-27).
- Tidak diukur — Penerimaan live 5 — Verifikasi live 3 permukaan (CLI/TG/Web): pengukuran penerimaan oleh Muse (pembagian kerja 2026-11-27).

## Tidak Diubah

- Fungsi kompatibilitas mundur `format_skills_index`, `format_skills_index_budgeted`, dan `truncate_index_desc` (60 karakter) beserta seluruh kontrak tes `tests/skills_system.rs`.
- Perilaku opt-out eksplisit pengguna (`prompt_opts_out_of_skill_gate`, `SKILL_GATE_SKIPPED_NOTE`) dan batas jaring pengaman 2 skill inti pada `classify_required_skill_for_turn`.
- Seluruh stabilisasi prompt KV cache `v0.5.72` dan timeline progres streaming `selen web` `v0.5.73`.
