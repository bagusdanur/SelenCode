# HASIL — SelenCode v0.5.75 (Isi Skill Utuh + Addendum Indeks Skill Berdeskripsi Sesi Segar)

- **Versi target:** `v0.5.75`
- **Jumlah butir:** 10 (6 butir `BRIEF-ISI-SKILL-UTUH` + 4 butir `ADDENDUM — Indeks Skill Wajib Berdeskripsi`)
- **Pembagian kerja (2026-11-27):** Pengembang melakukan Analisis Total Fase 0 (brief induk + addendum), membangun perbaikan, menjalankan `cargo test` penuh via CI (Linux + Windows), merilis `v0.5.75`, dan menandai seluruh kriteria penerimaan live sebagai **pengukuran penerimaan oleh Muse**.

## Bab 1 — Analisis Total (Fase 0, Diverifikasi Langsung dari Kode Selen & Hermes)

### A. Brief Induk — Jalur Lengkap Hasil `skill_view` & Jalur Gerbang (`gate`) di SelenCode

Penelusuran langsung dari berkas `SKILL.md` di disk hingga pesan `Role::Tool` di prompt model (`v0.5.74` sebelum perbaikan) membuktikan ada **5 lapisan pemangkasan berbeda** yang memangkas isi skill — dan menjelaskan **mengapa kedua jalur penyajian (`skill_view` dan `gate`) sama-sama mengecilkan isi**:

1. **Lapisan 1 — `SkillView::run` (`src/tools/skill.rs:283–291`), jalur `gate` (`src/agent/loop.rs:3522, 4975`), & `/skill` (`src/app/commands.rs:2155–2159`):**
   - `SkillView::run` secara diam-diam mengganti isi `SKILL.md` dengan `build_skill_working_copy(&info.name, &content)` (memangkas turun hingga `SKILL_WORKING_COPY_MAX_CHARS = 1_500` char + daftar judul bagian) setiap kali `is_compact_methodology_skill(&info.name)` bernilai `true` (`systematic-debugging` 13.946 char, `test-driven-development`, `requesting-code-review`, `brainstorming`, `writing-plans`) ATAU untuk skill kustom/proyek apa pun dengan ukuran `> CUSTOM_SKILL_FULL_MAX_CHARS` (`12_000` char) kecuali `full=true` diberikan.
   - **Menjawab Temuan #4 Addendum (jalur `gate` hanya menyajikan 2.041 dari 13.946 karakter):** Jalur gerbang di `src/agent/loop.rs:3502/3522` (`gate_skill_*`) dan `loop.rs:4955/4975` (`gate_skill_step0`) memanggil `sv_tool.run(json!({"name": req_sk}), ctx)` **tanpa `full=true`** — sehingga ikut melewati `SkillView::run` -> `build_skill_working_copy`, menyusutkan `systematic-debugging` (13.946 char) menjadi ~1.760 char + header + catatan `[Gerbang Skill Harness]` = **2.041 karakter**! Dengan menghapus `build_skill_working_copy` dari `SkillView::run` (dan melengkapi telemetri `file_chars`/`delivered_chars` di kedua titik `gate`), **kedua jalur (`skill_view` maupun `gate`) kini sama-sama menyajikan 13.946 karakter 100% verbatim utuh**.
   - `/skill <nama>` di `src/app/commands.rs:2158` sebelumnya juga memanggil `build_skill_working_copy` untuk semua skill `> 4_500` char; kini diperbaiki menyajikan isi verbatim (dengan paginasi eksplisit bila > 24.000 char).
   - *Catatan bukti WarungKu:* `design/frontend-design/SKILL.md` (4.080 char) **lolos** Lapisan 1 karena `4.080 <= 12.000` dan bukan skill metodologi; total output header + isi + daftar referensi = **4.194 char**.
2. **Lapisan 2 — `shape_tool_output` (`src/agent/loop.rs:5322–5406`):**
   - Semua output tool melewati `shape_tool_output`: (a) `spillover_if_needed(..., budget.spillover_chars)`, (b) gerbang `turn_budget` (`if tool_name != "read_file" && ...` — tidak mengecualikan `skill_view`), dan (c) `truncate(redacted)` (`loop.rs:5392–5406`) yang memotong keras semua output non-shell pada **`16 * 1024` byte** (`"\n... (hasil dipotong 16KB)"`). Skill `>= 16.000` char UTF-8 pasti terpotong diam-diam di sini sekalipun Lapisan 1 dilepas.
3. **Lapisan 3 — `prune_old_skill_results_with_archive_protecting_turn` (`src/agent/context.rs:1540–1627`, dipanggil setiap langkah pada `src/agent/loop.rs:2284`):**
   - Mengganti hasil `skill_view` `> 400` char di luar `keep_recent_msgs = 2` menjadi stub `"[Skill \`...\` aktif — isi penuh terarsip: ...]"` untuk semua skill metodologi (`systematic-debugging` dkk.), semua skill `> 12.600` char, dan semua skill dari giliran sebelumnya.
4. **Lapisan 4 — `proactive_prune_context_with_archive_protecting_turn` Pass 2 (`src/agent/context.rs:2111–2182`, dipanggil pra-panggilan `loop.rs:2341/2352`, pasca-tool `loop.rs:4872`, dan darurat `loop.rs:3096/3146`):**
   - **Akar langsung bukti WarungKu `Hasil skill_view diringkas (4194 char)`!** Pass 2 memindai semua `Block::ToolResult` di luar ekor terlindungi (`boundary`) dan di luar 6 ronde tool terbaru giliran aktif (`LEAN_TAIL_KEEP_TOOL_ROUNDS = 6`). Tanpa pengecualian `tname == "skill_view"`, hasil `frontend-design` (4.194 char >= `1_500`) diarsipkan ke `pruned/` dan diganti persis oleh `context.rs:2177`: `"[Hasil skill_view diringkas (4194 char) — arsip: <path>] <baris pertama>"`.
5. **Lapisan 5 — `prune_oversized_pending_tool_batch_with_archive` (`context.rs:2280–2374`), `prune_old_tool_results_with_archive_protecting_turn` (`context.rs:1890–1973`), & `prune_old_tool_results` (`context.rs:2378–2408`):**
   - Ketiganya juga belum mengecualikan `skill_view` (sehingga batch `> 4.000` char langsung dipotong ke pratinjau 2.400 char saat tekanan konteks tinggi).

### B. Arsip `pruned/`, Interaksi Compaction/`lean_resume`, Mengapa Muatan #2 Lolos, & Koreksi Bukti #3

- **Arsip `pruned/` & tool non-skill:** `session_archive_dir("pruned", session_id)` mengarsipkan hasil teredaksi dari `read_file`, `run_shell`, `browser_exec`, `search_files`, `web_fetch`, dll. sebelum meringkasnya ke stub 120 char. Pemangkasan pada tool data mentah ini **disengaja dan dipertahankan penuh**; hanya `skill_view` (instruksi kerja) yang dikecualikan.
- **Compaction & `lean_resume`:** Saat compaction penuh (`compact_messages_structured`, `compact_messages_with_llm`, `compact_messages`) menggusur pesan tengah, sebelumnya (a) ringkasan tidak menandai bahwa isi skill lama hilang, dan (b) `loop.rs:2440/3118` tidak mengosongkan `loaded_skills_in_turn`. Kini keduanya ditutup dengan penanda `[SKILL_PRUNED: ... skill_view(name="...")]` + `loaded_skills_in_turn.clear()`. Pada `lean_resume` (`build_resume_snapshot_with_read_status`), giliran aktif (`idx >= last_user_idx`) dipertahankan 100% utuh, sementara skill dari giliran pra-resume yang tidak dibawa di snapshot kini ditandai dengan catatan 1 baris `[SKILL_PRUNED: ...]`.
- **Mengapa muatan #2 di WarungKu lolos utuh:** Muatan #1 jatuh di luar 6 ronde tool terlindungi saat `proactive_prune` menyala, sehingga diringkas ke `pruned/`. Muatan #2 berada di dalam 6 ronde tool terbaru DAN mesin prune sedang berada dalam landasan histeresis (`proactive_prune_rearm_tokens = after_est + runway`). Bonus bug ditemukan di `has_active_unpruned_skill_in_turn` (`loop.rs:1467`): sebelumnya mengecek `"!content.starts_with(\"[Hasil tool diringkas\")"` padahal string aktualnya `"[Hasil skill_view diringkas"` — kini diperbaiki penuh.
- **Koreksi eksplisit atas Bukti #3 brief induk:** `SkillView::run` sebenarnya **sudah** memanggil `list_skill_references` (`src/skills.rs:1231`), tetapi: (a) ketika Lapisan 4 mengganti output menjadi 1 baris `[Hasil skill_view diringkas (4194 char)]`, **daftar referensi di bagian bawah ikut terhapus**; (b) `list_skill_references` hanya memindai `references/`, `templates/`, `scripts/` dan **melewatkan `assets/`**; (c) belum menampilkan **ukuran berkas**. Ketiganya diperbaiki di `v0.5.75`.

### C. Addendum Fase 0 — Mengapa Indeks `<available_skills>` `v0.5.74` Jatuh ke Nama-Saja (2.311 Char)

Pemeriksaan langsung kode `src/skills.rs:27–29, 1134–1174` dan pengukuran katalog terpasang di box (`~/.local/share/selencode/skills`: **103 skill**) membuktikan akar masalah 100% deterministik:

1. Di `v0.5.74`, `SKILL_PROMPT_INDEX_DEFAULT_BUDGET_TOKENS` dipatok terlalu sempit di **900 token (~3.600 char)** sementara `SKILL_PROMPT_DESC_MAX_CHARS = 96`:
   - Render awal (deskripsi 96 char) untuk 103 skill = **~12.195 char (~3.048 tok)** > 900 -> gagal;
   - Tahap 1 (deskripsi 48 char) untuk 103 skill = **7.425 char (~1.857 tok)** > 900 -> gagal;
   - **Tahap 2 (`names_only_non_project = true`) = 2.311–2.369 char (~578–592 tok) <= 900 -> OTOMATIS TERPICU DI SETIAP SESI SEGAR!** Karena semua 103 skill di box ber-scope `user` (bukan `project`), **100% deskripsi terhapus** (termasuk `design/frontend-design`), menyebabkan model Nemotron tidak punya bahan menilai relevansi dan gagal 0/3 pada penerimaan `v0.5.74`.
2. Di Hermes (`~/.hermes/hermes-agent/agent/skill_utils.py:846–866` & `agent/prompt_builder.py:1303–1365`):
   - Konstanta resmi Hermes adalah **`SKILL_PROMPT_DESC_LIMIT = 60`** (`clip_skill_description`, dipotong di batas kata `_LAST_WHITESPACE_RE` + pembersihan tanda baca ekor `_CLIP_TRAIL_RE = r"[\s.,;:\-\u2013\u2014(/]+$"`).
   - Hermes **TIDAK pernah** men-demote seluruh kategori ke `[names only]` karena pagu 900 token — semua skill sesi normal selalu membawa `- name: <deskripsi terpotong 60 char>` dari frontmatter apa adanya.
3. **Pengukuran eksak di katalog 103 skill box (`v0.5.74` vs `v0.5.75`):**
   - `v0.5.74` (nama-saja): **2.311–2.369 karakter** (~578–592 token).
   - `v0.5.75` (pagu potong **`60` karakter**, parity eksak `SKILL_PROMPT_DESC_LIMIT = 60` Hermes, dengan `SKILL_PROMPT_INDEX_DEFAULT_BUDGET_TOKENS = 3_200` token): **8.510 karakter (~2.128 token)** untuk seluruh 103 skill (contoh nyata: `- frontend-design: Desain frontend/UI production-grade dengan identitas visual…`). Biaya awalan satu kali ini tercache 91–97% di prompt KV cache, sementara total Call #1 tetap di kisaran ~3.900–4.400 token (`<= 5.000` token/panggilan).
4. **Pembedaan eksplisit sesi segar vs `lean_resume` (`src/agent/loop.rs:1973`):**
   - **Sesi segar (`!is_resume_call`):** `format_skills_prompt_section` -> **wajib berdeskripsi terpotong 60 char** untuk seluruh entri.
   - **Sesi `lean_resume` (`is_resume_call` tanpa `skills_mem`):** `format_skills_prompt_section_compact_names` -> **tetap nama-saja ringkas** (~2,3k char untuk 103 skill / ~400 char untuk 14 skill) agar ekonomi Resume E (`<= 7.500` token) tetap terjaga. Sebelumnya `full_index_mode` mengecek `cur_active.contains("skills_view")` yang selalu true; kini dibersihkan menjadi `!is_resume_call || cur_active.contains("skills_mem")`.

### D. Peta Adaptasi Hermes → Selen (`~/.hermes/hermes-agent/` Diverifikasi Langsung)

Sumber dibaca langsung di box: `tools/skills_tool.py` (807 baris), `tools/skills_tool_dedup.py` (56 baris), `tools/skill_usage.py` (787 baris), `agent/prompt_builder.py` (1.785 baris), `agent/skill_utils.py` (902 baris), `agent/context_compressor.py` (L840–885, L1722–1730), `agent/context_compressor_prune.py` (L1–90), `agent/context_compressor_tail.py` (236 baris), `agent/conversation_compression.py` (L2256–2285).

| Mekanisme di Hermes (source terverifikasi) | Keputusan Adaptasi di SelenCode (`v0.5.75`) | Alasan Teknis |
|---|---|---|
| `tools/skills_tool.py::skill_view` (L634+): membaca `SKILL.md` utuh lewat `_read_skill_text` tanpa ringkasan/pangkas. | **Tiru persis + paginasi eksplisit aman:** `SkillView::run` (dan jalur `gate` + `/skill`) mengirim isi 100% verbatim hingga `SKILL_VIEW_PAGE_MAX_CHARS = 24_000` char, melewati `shape_tool_output` (bebas spillover/truncate 16KB). Di atas 24.000 char memakai paginasi eksplisit `part=1..N` yang lossless (`pages.concat() == content`). | Menutup akar utama "isi encer" di semua jalur penyajian sambil tetap melindungi konteks dari berkas raksasa ekstrem tanpa ringkasan diam-diam. |
| `agent/skill_utils.py::clip_skill_description` (`SKILL_PROMPT_DESC_LIMIT = 60`, L846–866) & `agent/prompt_builder.py::_render_skills_index` (L1303–1365). | **Tiru persis untuk sesi segar; nama-saja untuk `lean_resume`:** `SKILL_PROMPT_DESC_MAX_CHARS = 60`, pembersihan tanda baca ekor `_CLIP_TRAIL_RE`, `SKILL_PROMPT_INDEX_DEFAULT_BUDGET_TOKENS = 3_200` (103 skill = 8.510 char, 0 `[nama saja]`). Sesi `lean_resume` tetap memakai varian nama-saja ringkas. | Memberi bahan relevansi nyata untuk Nemotron/DeepSeek pada sesi segar tanpa merusak ekonomi Resume E `<= 7.500` maupun pagar A+B `<= 5.000`. |
| `tools/skills_tool.py::_skill_linked_files` (L471–482) + `usage_hint`: memindai `references`, `templates`, `assets`, `scripts` tanpa menyuntikkan isi. | **Tiru + perluas ukuran berkas:** `list_skill_references_with_sizes` memindai keempat subfolder (menolak file rahasia) dan mencetak nama + ukuran (`B`/`KB`/`MB`) + petunjuk `skill_view(name="...", path="...")`. | Menjawab Butir 3 brief induk secara eksak sambil menjaga ekonomi token. |
| `tools/skills_tool.py::_skill_view_with_bump` + `tools/skills_tool_dedup.py`: dedup berbasis digest isi, pengecualian fork review (`is_background_review()`), dan reset saat compaction. | **Tiru persis (Rust zero-dep):** `loaded_skills_in_turn` berkunci `(skill_lower, ref_path, part)` dengan sidik jari konten 128-bit + panjang byte; batal bila berkas berubah di disk atau pasca-compaction; `part=2` tidak bentrok dengan `part=1`; fork review (`src/agent/review.rs`) terisolasi dari dedup. | Menjawab Butir 6 brief induk secara akurat tanpa dependensi crate tambahan. |
| `agent/context_compressor.py` (`SKILL_PRUNED_MARKER_PREFIX = "[SKILL_PRUNED:"`) + `context_compressor_tail.py` + `conversation_compression.py` (*ghost-skill defense*). | **Diadaptasi terarah:** Seluruh lapisan tool-result prune mengecualikan `skill_view` 100% (lebih ketat dari Hermes, sesuai Butir 1 brief). Pada compaction penuh & batas giliran `lean_resume`, SelenCode memancarkan `[SKILL_PRUNED: ... skill_view(name="...")]` + mereset cache dedup. | Mencegah halusinasi dari ingatan encer setelah compaction penuh tanpa melanggar larangan prune tool-result. |
| `tools/skill_usage.py` (`.usage.json` sidecar) & inline shell preprocessing di `skill_view`. | **Disesuaikan / Ditolak:** Telemetri diperluas di SQLite `skill_usage_events` (`file_chars`, `delivered_chars`, `paginated`, `part`, `total_parts` + migrasi idempoten); eksekusi shell inline saat `skill_view` **ditolak** demi gerbang keamanan persetujuan user. | Keterauditan SQLite langsung + disiplin keamanan SelenCode. |

---

## Ringkasan Vonis Per Butir

- Butir 1 — LULUS: Hasil `skill_view` (termasuk jalur `gate`) dikecualikan dari seluruh lapisan pangkas/ringkas/spillover/truncate 16KB (`shape_tool_output`, penghapusan `prune_old_skill_results_with_archive_protecting_turn` dari loop aktif, serta pengecualian `tname == "skill_view"` di `proactive_prune`, `prune_old_tool_results`, dan `prune_oversized_pending_tool_batch`), sementara tool non-skill (`read_file`, `run_shell`, dkk.) tetap dipangkas normal. Teruji verbatim >= 16.500 char & `systematic-debugging` 13.946 char lewat `skill_view` maupun `gate`.
- Butir 2 — LULUS: Nol ringkasan diam-diam (`build_skill_working_copy` dihapus dari jalur `SkillView::run`, `gate`, dan `/skill`). Untuk berkas raksasa > `SKILL_VIEW_PAGE_MAX_CHARS` (24.000 char), `paginate_skill_text` memecah secara lossless dengan spanduk eksplisit `[Paginasi eksplisit: bagian {part} dari {total_parts} ({delivered}/{file} char) — panggil skill_view(name="...", part={next}) untuk lanjutan.]`.
- Butir 3 — LULUS: `list_skill_references_with_sizes` memindai `references/`, `templates/`, `assets/`, dan `scripts/` (menolak file rahasia) lalu mencetak nama + ukuran (`B`/`KB`/`MB`) + petunjuk `skill_view(name="...", path="...")` di akhir output tanpa menyuntikkan isi otomatis.
- Butir 4 — LULUS: Tabel SQLite `skill_usage_events` diperluas kolom `file_chars`, `delivered_chars`, `paginated`, `part`, `total_parts` dengan migrasi idempoten `migrate_skill_usage_schema` untuk DB lama `v0.5.74`, terisi akurat pada `skill_view` (normal & dedup), `gate`, `auto_load`, dan `slash_command`.
- Butir 5 — LULUS: Perintah pindai `SKILLS_SCAN_DIRECTIVE`, penyaringan kondisi frontmatter `SkillConditions`, struktur `<available_skills>`, dan seluruh tes `tests/v0574_hermes_skill_trigger_index.rs` dipertahankan utuh (hanya memperbaiki pagu & penyaluran deskripsi sesi segar sesuai Addendum).
- Butir 6 — LULUS: Muat-ulang skill byte-identik mengembalikan stub pendek `"sudah dimuat penuh pada giliran aktif ini (isi tidak berubah)"`, memuat ulang otomatis bila berkas berubah di disk atau pasca-compaction, `part=2` tidak bentrok dengan `part=1`, penanda `[SKILL_PRUNED:` dipancarkan saat compaction/resume menggusur skill lama, dan fork background review (`src/agent/review.rs`) terverifikasi dikecualikan dari dedup.
- Butir 7 — LULUS: Addendum #1 — Entri indeks `<available_skills>` sesi segar wajib berbentuk **nama + deskripsi frontmatter terpotong 60 karakter** pada batas kata (parity eksak `SKILL_PROMPT_DESC_LIMIT = 60` Hermes) dengan pagu bawaan `SKILL_PROMPT_INDEX_DEFAULT_BUDGET_TOKENS = 3_200` sehingga katalog 103 skill tidak lagi jatuh diam-diam ke `[nama saja]`.
- Butir 8 — LULUS: Addendum #2 — Varian ringkas `lean_resume` (`is_resume_call` tanpa `skills_mem`) tetap memakai `format_skills_prompt_section_compact_names` (nama-saja ringkas) dan dipisahkan eksplisit dari indeks sesi segar di `src/agent/loop.rs:1973` agar ekonomi Resume E (`<= 7.500`) terjaga.
- Butir 9 — LULUS: Addendum #3 — Pertumbuhan ukuran blok indeks segar dilaporkan eksak berdasarkan katalog box 103 skill: **2.311–2.369 char (~578–592 tok)** pada `v0.5.74` nama-saja menjadi **8.510 char (~2.128 tok)** pada `v0.5.75` berdeskripsi 60 char (biaya awalan satu kali tercache 91–97%, Call #1 tetap <= 5.000 tok).
- Butir 10 — LULUS: Addendum #4 — Bunyi perintah pindai `SKILLS_SCAN_DIRECTIVE` tidak diubah sama sekali; yang diperbaiki adalah bahan deskripsi di dalam `<available_skills>` serta jalur `gate` yang kini juga menyajikan 13.946 char utuh.

## Tabel Regresi

| Metrik | Sebelum (v0.5.74) | Sesudah (v0.5.75) | Status |
|---|---|---|---|
| Test integrasi baru `v0575_verbatim_skill_view` lolos | 0 | 7 | LULUS |
| Karakter terkirim `systematic-debugging` default via `skill_view` (`file_chars` = 13.946) | 1500 | 13946 | LULUS |
| Karakter terkirim `systematic-debugging` via jalur `gate` (`file_chars` = 13.946) | 2041 | 13946 | LULUS |
| Skill >= 16.500 char utuh melewati `shape_tool_output` + `proactive_prune` (>6 ronde) | 0 | 1 | LULUS |
| Arsip `pruned/` tercipta untuk `skill_view` | 1 | 0 | LULUS |
| Subfolder referensi terdeteksi (`references/templates/assets/scripts`) + ukuran | 3 | 4 | LULUS |
| Ukuran blok `<available_skills>` sesi segar pada katalog 103 skill box (char) | 2369 | 8510 | LULUS |
| Entri `[nama saja]` pada sesi segar katalog 103 skill (target = 0) | 103 | 0 | LULUS |
| Penerimaan live 1 — Sesi baru muat `frontend-design` & `systematic-debugging` (`delivered_chars == file_chars` di DB, `skill_view` & `gate`) | Tidak diukur | Tidak diukur | BELUM_DIUKUR |
| Penerimaan live 2 — Tugas desain kelas WarungKu (muat tepat 1x tanpa muat ulang akibat ringkasan) | Tidak diukur | Tidak diukur | BELUM_DIUKUR |
| Penerimaan live 3 — Hasil `skill_view` `frontend-design` mencantumkan `references/` + ukuran | Tidak diukur | Tidak diukur | BELUM_DIUKUR |
| Penerimaan live 4 — Addendum: uji frontend Nemotron memuat `frontend-design` atas inisiatif agent di >= 2/3 sampel (`source != 'gate'`) | Tidak diukur | Tidak diukur | BELUM_DIUKUR |
| Penerimaan live 5 — Addendum: blok indeks di DB sesi segar memuat deskripsi terpotong 60 char per entri | Tidak diukur | Tidak diukur | BELUM_DIUKUR |
| Penerimaan live 6 — Regresi pagu A+B <= 5.000, Resume E <= 7.500, pita cache sesi hangat v0.5.72, dan debug memuat skill-nya | Tidak diukur | Tidak diukur | BELUM_DIUKUR |

- Tidak diukur — Penerimaan live 1 — Sesi baru muat `frontend-design` & `systematic-debugging` (`delivered_chars == file_chars` di DB, `skill_view` & `gate`): pengukuran penerimaan oleh Muse (pembagian kerja 2026-11-27).
- Tidak diukur — Penerimaan live 2 — Tugas desain kelas WarungKu (muat tepat 1x tanpa muat ulang akibat ringkasan): pengukuran penerimaan oleh Muse (pembagian kerja 2026-11-27).
- Tidak diukur — Penerimaan live 3 — Hasil `skill_view` `frontend-design` mencantumkan `references/` + ukuran: pengukuran penerimaan oleh Muse (pembagian kerja 2026-11-27).
- Tidak diukur — Penerimaan live 4 — Addendum: uji frontend Nemotron memuat `frontend-design` atas inisiatif agent di >= 2/3 sampel (`source != 'gate'`): pengukuran penerimaan oleh Muse (pembagian kerja 2026-11-27).
- Tidak diukur — Penerimaan live 5 — Addendum: blok indeks di DB sesi segar memuat deskripsi terpotong 60 char per entri: pengukuran penerimaan oleh Muse (pembagian kerja 2026-11-27).
- Tidak diukur — Penerimaan live 6 — Regresi pagu A+B <= 5.000, Resume E <= 7.500, pita cache sesi hangat v0.5.72, dan debug memuat skill-nya: pengukuran penerimaan oleh Muse (pembagian kerja 2026-11-27).

## Tidak Diubah

- Bunyi perintah pindai berdiri `SKILLS_SCAN_DIRECTIVE`, penyaringan kondisi frontmatter `SkillConditions`, dan daftar nonaktif `disabled`/`platform_disabled` (`v0.5.74`).
- Varian ringkas nama-saja untuk `lean_resume` (`format_skills_prompt_section_compact_names`).
- Lapisan pemangkasan (`proactive_prune`, `prune_old_tool_results`, `prune_oversized_pending_tool_batch`, `spillover_if_needed`) untuk seluruh tool non-skill (`read_file`, `run_shell`, `browser_exec`, dkk.).
- Fungsi publik kompatibilitas mundur `build_skill_working_copy`, `prune_old_skill_results_with_archive`, `prune_old_skill_results_with_archive_protecting_turn`, `load_skill_with_refs`, dan `Store::record_skill_load`.
- Jalur kecepatan / approval berantai (di luar cakupan brief ini).
