# HASIL — SelenCode v0.5.75 (Isi Skill Terkirim Utuh: `skill_view` Verbatim, Paginasi Eksplisit, Referensi + Ukuran, Telemetri Karakter)

- **Versi target:** `v0.5.75`
- **Jumlah butir:** 6
- **Pembagian kerja (2026-11-27):** Pengembang melakukan Analisis Total Fase 0, membangun perbaikan, menjalankan `cargo test` penuh via CI (Linux + Windows), merilis `v0.5.75`, dan menandai seluruh kriteria penerimaan live sebagai **pengukuran penerimaan oleh Muse**.

## Bab 1 — Analisis Total (Fase 0, Diverifikasi Langsung dari Kode Selen & Hermes)

### 1. Jalur Lengkap Hasil `skill_view` di SelenCode & 5 Lapisan Pemangkasan yang Ditemukan

Penelusuran langsung dari berkas `SKILL.md` di disk hingga pesan `Role::Tool` di prompt model (`v0.5.74` sebelum perbaikan) membuktikan ada **5 lapisan berbeda** yang bisa memangkas atau meringkas isi skill:

1. **Lapisan 1 — `SkillView::run` (`src/tools/skill.rs:283–291`) & `/skill` (`src/app/commands.rs:2155–2159`):**
   - `SkillView::run` secara diam-diam mengganti isi `SKILL.md` dengan `build_skill_working_copy(&info.name, &content)` (memangkas turun hingga `SKILL_WORKING_COPY_MAX_CHARS = 1_500` char) setiap kali `is_compact_methodology_skill(&info.name)` bernilai `true` (`systematic-debugging` 13.946 char, `test-driven-development`, `requesting-code-review`, `brainstorming`, `writing-plans`) ATAU untuk skill kustom/proyek apa pun dengan ukuran `> CUSTOM_SKILL_FULL_MAX_CHARS` (`12_000` char) kecuali `full=true` diberikan.
   - `/skill <nama>` di `src/app/commands.rs:2158` bahkan meringkas **semua** skill `> 4_500` char kecuali `--full` diberikan.
   - *Catatan bukti WarungKu:* `design/frontend-design/SKILL.md` (4.080 char) **lolos** Lapisan 1 karena `4.080 <= 12.000` dan bukan skill metodologi; total output header + isi + daftar referensi = **4.194 char**.
2. **Lapisan 2 — `shape_tool_output` (`src/agent/loop.rs:5322–5406`):**
   - Segera sesudah `SkillView::run` kembali, `loop.rs` melewati semua output tool melalui `shape_tool_output`:
     - `spillover_if_needed(..., budget.spillover_chars)` (bawaan 50.000 char);
     - Gerbang `turn_budget`: `if tool_name != "read_file" && *turn_tool_chars_used + char_len > turn_budget && char_len > 2_000` — hanya mengecualikan `read_file`, **tidak mengecualikan `skill_view`**, sehingga `skill_view` di pertengahan giliran bisa tumpah ke spillover dengan pratinjau 1 karakter;
     - `truncate(redacted)` (`src/agent/loop.rs:5385, 5392–5406`): memotong keras **semua** output non-shell pada **`16 * 1024` byte** (`"\n... (hasil dipotong 16KB)"`)! Artinya skill `>= 16.000` karakter UTF-8 pasti terpotong diam-diam di sini sekalipun Lapisan 1 dilepas.
3. **Lapisan 3 — `prune_old_skill_results_with_archive_protecting_turn` (`src/agent/context.rs:1540–1627`, dipanggil setiap langkah pada `src/agent/loop.rs:2284`):**
   - Berjalan tanpa syarat sebelum setiap panggilan LLM (`keep_recent_msgs = 2`), mengganti hasil `skill_view` `> 400` char menjadi stub `"[Skill \`...\` aktif — isi penuh terarsip: ...]"` untuk semua skill metodologi (`systematic-debugging` dkk.), semua skill `> 12.600` char (bahkan di giliran aktif), serta semua skill dari giliran sebelumnya.
4. **Lapisan 4 — `proactive_prune_context_with_archive_protecting_turn` Pass 2 (`src/agent/context.rs:2111–2182`, dipanggil pra-panggilan di `loop.rs:2341/2352`, pasca-tool di `loop.rs:4872`, dan darurat di `loop.rs:3096/3146`):**
   - **Akar langsung bukti WarungKu `Hasil skill_view diringkas (4194 char)`!**
   - Saat `anchored_tokens >= proactive_trigger` dan `anchored_tokens >= proactive_prune_rearm_tokens`, Pass 2 memindai semua `Block::ToolResult` di luar ekor terlindungi (`boundary = messages.len() - keep_tail_msgs`) dan di luar 6 ronde tool terbaru giliran aktif (`LEAN_TAIL_KEEP_TOOL_ROUNDS = 6`).
   - Karena **tidak ada pengecualian untuk `tname == "skill_view"`**, hasil `frontend-design` (4.194 char >= `LEAN_TAIL_DEMOTE_MIN_CHARS = 1_500`) diarsipkan ke `pruned/{idx}_p_skill_view_{id}.txt` dan diganti dengan string persis pada `context.rs:2177`:
     `"[Hasil skill_view diringkas (4194 char) — arsip: <path>] <baris pertama>"`.
5. **Lapisan 5 — `prune_oversized_pending_tool_batch_with_archive` (`src/agent/context.rs:2280–2374`, dipanggil di `loop.rs:4886`), `prune_old_tool_results_with_archive_protecting_turn` (`context.rs:1890–1973`), & `prune_old_tool_results` (`context.rs:2378–2408`):**
   - Ketiganya juga memproses semua `Role::Tool` tanpa mengecualikan `skill_view`. Khususnya `prune_oversized_pending_tool_batch_with_archive` langsung memangkas hasil `> 4.000` char menjadi pratinjau 2.400 char begitu mendarat bila `est_after_old >= proactive_trigger`.

### 2. Cara Kerja Arsip `pruned/` & Alat Lain yang Terkena

- `session_archive_dir(session_id)` menyimpan arsip teredaksi per sesi (`{idx:04}_p_{tool}_{id}.txt` atau `{idx:04}_batch_{tool}_{id}.txt`) secara atomik sebelum mengganti `Block::ToolResult.content` menjadi stub 1 baris + cuplikan 120 char + path arsip.
- Lapisan pangkas yang sama memproses **semua** `Block::ToolResult` dari alat lain (`read_file`, `run_shell`, `browser_exec`, `search_files`, `web_fetch`, dll.) yang melampaui ambang karakter (`>= 1_500` char di luar 6 ronde aktif, `> 600` char di giliran lama, atau `> 4_000` char pada batch pasca-tool bertekanan tinggi).
- Perlakuan pangkas pada tool-result data mentah (`read_file`, `run_shell`, `browser_exec`, dkk.) **memang disengaja dan tetap dipertahankan** karena hasil data mentah besar (HTML DOM, log build, berkas sumber) dapat dibaca ulang sebagian bila diperlukan dan merupakan penggerak utama penghematan konteks; yang keliru adalah ikut memangkas `skill_view` (instruksi kerja).

### 3. Interaksi dengan Kompaksi Konteks & `lean_resume`

- **Compaction (`compact_messages_structured` `context.rs:2558`, `compact_messages_with_llm` `context.rs:2624`, `compact_messages` `context.rs:2828`):** Saat total konteks melewati `compaction_threshold_tokens` (50% batas konteks, maks 200k token), pesan tengah (`head_end..tail_start`) diringkas menjadi 1 pesan `[RINGKASAN KONTEKS]`. Sebelum `v0.5.75`, ada **2 celah** di sini: (a) ringkasan tidak memberi tahu model bahwa isi skill lama ikut terkompresi keluar; (b) `loop.rs:2440` & `3118` hanya memanggil `dedup.clear_file_reads()` dan **tidak mengosongkan `loaded_skills_in_turn`**, sehingga muat ulang berisiko terhambat state lama.
- **`lean_resume` (`build_resume_snapshot_with_read_status` `context.rs:230–520`):** Pesan pada giliran aktif (`idx >= last_user_idx`) dipertahankan **100% utuh**. Pesan `Role::Tool` dari giliran **sebelum** resume (`idx < last_user_idx`) memang sengaja dilepas agar sesi resume mulai ramping (`< 3.000` char). Pada `v0.5.75`, bila giliran pra-resume memuat `skill_view`, snapshot kini menyematkan catatan 1 baris `[SKILL_PRUNED: isi skill '<nama>' dari giliran sebelumnya tidak dibawa di snapshot resume — panggil skill_view(name="<nama>") bila masih relevan]` agar model selalu sadar dan bisa memuat ulang bersih di giliran baru.

### 4. Mengapa Muatan Kedua di Bukti WarungKu Lolos Utuh (dan Koreksi atas Bukti #3)

- **Mengapa muatan kedua lolos utuh:** Muatan pertama `frontend-design` (4.194 char) terjadi di awal giliran; setelah melewati >6 ronde tool (`LEAN_TAIL_KEEP_TOOL_ROUNDS = 6`) dan total token menyentuh `proactive_trigger`, Lapisan 4 (`proactive_prune` Pass 2) meringkasnya ke `pruned/`. Ketika model memuat ulang untuk kedua kalinya, hasil muatan kedua berada **di dalam 6 ronde tool terbaru yang dilindungi** DAN mesin prune sedang berada dalam **landasan histeresis** (`proactive_prune_rearm_tokens = after_est + runway`), sehingga tidak dipangkas lagi sampai giliran selesai.
- **Bug bonus yang ditemukan pada `has_active_unpruned_skill_in_turn` (`src/agent/loop.rs:1467`):** Sebelum `v0.5.75`, fungsi ini mengecek `!content.starts_with("[Hasil tool diringkas")`, padahal format aktual Pass 2 adalah `"[Hasil skill_view diringkas (...)"`! Sudah diperbaiki di `v0.5.75` dengan memeriksa `!content.starts_with("[Hasil ")`, `!content.contains("diringkas — arsip:")`, `!content.contains("isi penuh terarsip:")`, dan `!content.contains("[SKILL_PRUNED:")`.
- **Koreksi eksplisit atas Bukti #3 di brief:** `SkillView::run` sebenarnya **sudah** memanggil `list_skill_references` (`src/skills.rs:1231`) dan mencetak `- {r}` di akhir output. Alasan daftar `references/` tidak pernah terlihat/dipakai model di run WarungKu adalah kombinasi 3 cacat nyata: (a) ketika Lapisan 4 mengganti output `skill_view` menjadi 1 baris `[Hasil skill_view diringkas (4194 char) — arsip: ...] <baris pertama>`, **daftar referensi di bagian bawah ikut terhapus total**; (b) `list_skill_references` hanya memindai `references/`, `templates/`, `scripts/` dan **melewatkan `assets/`**; (c) daftar hanya mencetak path **tanpa ukuran berkas** (kini menampilkan nama + ukuran seperti `- references/palette.md (2.4 KB)`).

### 5. & 6. Audit Kode Hermes (`~/.hermes/hermes-agent/`) & Peta Adaptasi Hermes → Selen

Sumber yang dibaca langsung di box: `tools/skills_tool.py` (807 baris), `tools/skills_tool_dedup.py` (56 baris), `tools/skill_usage.py` (787 baris), `agent/prompt_builder.py` (1.785 baris), `agent/context_compressor.py` (L840–885, L1722–1730), `agent/context_compressor_prune.py` (L1–90), `agent/context_compressor_tail.py` (236 baris), dan `agent/conversation_compression.py` (L2256–2285).

| Mekanisme di Hermes (terverifikasi dari source) | Keputusan Adaptasi di SelenCode (`v0.5.75`) | Alasan Teknis |
|---|---|---|
| `tools/skills_tool.py::skill_view` (L634+): membaca `SKILL.md` utuh lewat `_read_skill_text` tanpa pagu karakter/ringkasan; hanya memotong deskripsi pada indeks katalog (`skills_list` / `prompt_builder.py`). | **Tiru persis + paginasi eksplisit aman:** `SkillView::run` mengirim isi 100% verbatim utuh hingga `SKILL_VIEW_PAGE_MAX_CHARS = 24_000` char (mengakomodasi `frontend-design` 4k, `systematic-debugging` 13,9k, dan uji `>= 16k` dalam 1 panggilan) + melewati `shape_tool_output` (bebas spillover/truncate 16KB). Di atas 24.000 char memakai paginasi eksplisit `part=1..N` yang lossless (`pages.concat() == content`), nol ringkasan diam-diam. | Menutup akar utama "isi encer" sambil tetap memiliki pagar keras eksplisit untuk berkas raksasa ekstrem agar tidak meledakkan konteks. |
| `tools/skills_tool.py::_skill_linked_files` (L471–482) + `usage_hint`: memindai 4 subfolder (`references`, `templates`, `assets`, `scripts`), hanya daftar file, tidak menyuntikkan isi otomatis. | **Tiru + perluas dengan ukuran berkas:** `list_skill_references_with_sizes` di `src/skills.rs` memindai keempat subfolder (`references`, `templates`, `assets`, `scripts`), menolak file rahasia (`.env`, kunci), dan `format_skill_references_footer` menampilkan nama + ukuran (`B`/`KB`/`MB`) + petunjuk `skill_view(name="...", path="...")`. | Menjawab Butir 3 brief secara eksak tanpa membakar token untuk isi referensi yang tidak dibutuhkan. |
| `tools/skills_tool.py::_skill_view_with_bump` + `tools/skills_tool_dedup.py` (56 baris): dedup per-task memakai digest konten (SHA-256), `dedup_task_id = None if is_background_review() else task_id` (mengecualikan fork review), dan `reset_skill_view_dedup()` saat compaction / prune. | **Tiru persis (disesuaikan tipe Rust):** `loaded_skills_in_turn` kini berkunci `(skill_lower, ref_path, part)` dengan sidik jari konten 128-bit + panjang byte (`skill_content_fingerprint`, nol dependensi crate baru). Muat ulang byte-identik mengembalikan stub pendek `"sudah dimuat penuh ... (isi tidak berubah)"`; perubahan berkas di disk membatalkan dedup otomatis; `part=2` tidak pernah bentrok dengan `part=1`; `loaded_skills_in_turn.clear()` dipanggil pada setiap compaction; fork review (`src/agent/review.rs`) terisolasi penuh dan tidak memakai dedup. | Menjawab Butir 6 brief dengan akurasi penuh (bukan sekadar cek nama skill). |
| `agent/context_compressor.py` (`_sum_skill_view`, `SKILL_PRUNED_MARKER_PREFIX = "[SKILL_PRUNED:"`) + `context_compressor_tail.py::with_pruned_row_skill_safety_rule` + `conversation_compression.py::_pruned_skill_reload_notice`: saat kompresi konteks membuang `skill_view` lama, Hermes menempelkan penanda `[SKILL_PRUNED: ...]` + instruksi muat ulang sebelum bertindak agar model tidak bekerja dari salinan encer (*ghost-skill defense*). | **Diadaptasi terarah:** Untuk lapisan **tool-result prune** (proactive/old/pending batch), SelenCode **mengecualikan `skill_view` 100%** (lebih ketat dari Hermes yang masih bisa men-demote skill lama saat prune, sesuai syarat keras Butir 1 brief). Pada lapisan **compaction penuh** (`compact_messages_structured`, `compact_messages_with_llm`, `compact_messages`) dan batas giliran **`lean_resume`**, SelenCode mengadaptasi *ghost-skill defense* Hermes dengan memancarkan `[SKILL_PRUNED: ... skill_view(name="...")]` + mengosongkan cache dedup. | Menggabungkan jaminan keras Butir 1 (nol prune tool-result untuk skill) dengan pertahanan anti-halusinasi saat sesi sangat panjang mengalami compaction penuh. |
| `tools/skill_usage.py` (`.usage.json` sidecar + flock) & *template/inline shell preprocessing* di `skill_view`. | **Disesuaikan / Ditolak:** (a) Telemetri tetap di SQLite `skill_usage_events` (diperluas kolom `file_chars`, `delivered_chars`, `paginated`, `part`, `total_parts` + migrasi idempoten) sesuai arsitektur Selen & syarat Butir 4; (b) eksekusi shell inline saat `skill_view` **ditolak** demi disiplin keamanan persetujuan SelenCode (skrip hanya dibaca sebagai teks, dijalankan lewat `run_shell` dengan izin user). | Menjaga keamanan eksekusi dan keterauditan langsung di SQLite. |

---

## Ringkasan Vonis Per Butir

- Butir 1 — LULUS: Hasil `skill_view` dikecualikan dari seluruh lapisan pemangkasan/spillover/truncate tool-result (`shape_tool_output` melewati spillover, `turn_budget`, & `truncate` 16KB; pemanggilan `prune_old_skill_results_with_archive_protecting_turn` dihapus dari loop aktif; `proactive_prune_context_with_archive_protecting_turn`, `prune_old_tool_results_with_archive_protecting_turn`, `prune_oversized_pending_tool_batch_with_archive`, dan `prune_old_tool_results` semuanya melewatkan `tname == "skill_view"`), sementara tool non-skill (`read_file`, `run_shell`, dkk.) tetap dipangkas normal. Teruji verbatim hingga >= 16.500 karakter di `tests/v0575_verbatim_skill_view.rs`.
- Butir 2 — LULUS: Ringkasan diam-diam (`build_skill_working_copy`) dihapus total dari jalur `SkillView::run` dan `/skill`. Untuk berkas skill/referensi raksasa di atas `SKILL_VIEW_PAGE_MAX_CHARS` (24.000 char), `paginate_skill_text` memecah secara lossless pada batas paragraf/baris dengan spanduk eksplisit `[Paginasi eksplisit: bagian {part} dari {total_parts} ({delivered}/{file} char) — panggil skill_view(name="...", part={next}) untuk lanjutan.]`.
- Butir 3 — LULUS: `list_skill_references_with_sizes` memindai `references/`, `templates/`, `assets/`, dan `scripts/` (menolak file rahasia), dan `SkillView::run` mencantumkan nama + ukuran (`B`/`KB`/`MB`) beserta petunjuk `skill_view(name="...", path="...")` di akhir output tanpa menyuntikkan isi file referensi otomatis.
- Butir 4 — LULUS: Tabel SQLite `skill_usage_events` diperluas kolom `file_chars`, `delivered_chars`, `paginated`, `part`, `total_parts` dengan migrasi idempoten `migrate_skill_usage_schema` untuk DB lama `v0.5.74`, terisi akurat pada `skill_view` (normal & dedup), `gate`, `auto_load`, dan `/skill` (`slash_command`).
- Butir 5 — LULUS: Indeks `v0.5.74` (`<available_skills>`, `SKILLS_SCAN_DIRECTIVE`, `SkillConditions`, `format_skills_prompt_section`, dan varian lean-resume `< 1.800` char) sama sekali tidak disentuh; seluruh tes `tests/v0574_hermes_skill_trigger_index.rs` tetap lolos utuh.
- Butir 6 — LULUS: Muat-ulang skill byte-identik mengembalikan stub pendek (`"sudah dimuat penuh pada giliran aktif ini (isi tidak berubah)"`), batal otomatis bila berkas berubah di disk atau pasca-compaction, `part=2` tidak bentrok dengan `part=1`, penanda `[SKILL_PRUNED:` dipancarkan saat compaction/resume menggusur skill lama, dan fork background review (`src/agent/review.rs`) terverifikasi dikecualikan dari dedup.

## Tabel Regresi

| Metrik | Sebelum (v0.5.74) | Sesudah (v0.5.75) | Status |
|---|---|---|---|
| Test integrasi baru `v0575_verbatim_skill_view` lolos | 0 | 5 | LULUS |
| Karakter terkirim `systematic-debugging` default (`file_chars` = 13.946) | 1500 | 13946 | LULUS |
| Skill >= 16.500 char utuh melewati `shape_tool_output` + `proactive_prune` (>6 ronde) | 0 | 1 | LULUS |
| Arsip `pruned/` tercipta untuk `skill_view` | 1 | 0 | LULUS |
| Subfolder referensi terdeteksi (`references/templates/assets/scripts`) + ukuran | 3 | 4 | LULUS |
| Penerimaan live 1 — Sesi baru muat `frontend-design` & `systematic-debugging` (`delivered_chars == file_chars` di DB) | Tidak diukur | Tidak diukur | BELUM_DIUKUR |
| Penerimaan live 2 — Tugas desain kelas WarungKu (muat tepat 1x tanpa muat ulang akibat ringkasan) | Tidak diukur | Tidak diukur | BELUM_DIUKUR |
| Penerimaan live 3 — Hasil `skill_view` `frontend-design` mencantumkan `references/` + ukuran | Tidak diukur | Tidak diukur | BELUM_DIUKUR |
| Penerimaan live 4 — Regresi pagu A+B <= 5.000 token/panggilan & pita cache sesi hangat v0.5.72 | Tidak diukur | Tidak diukur | BELUM_DIUKUR |

- Tidak diukur — Penerimaan live 1 — Sesi baru muat `frontend-design` & `systematic-debugging` (`delivered_chars == file_chars` di DB): pengukuran penerimaan oleh Muse (pembagian kerja 2026-11-27).
- Tidak diukur — Penerimaan live 2 — Tugas desain kelas WarungKu (muat tepat 1x tanpa muat ulang akibat ringkasan): pengukuran penerimaan oleh Muse (pembagian kerja 2026-11-27).
- Tidak diukur — Penerimaan live 3 — Hasil `skill_view` `frontend-design` mencantumkan `references/` + ukuran: pengukuran penerimaan oleh Muse (pembagian kerja 2026-11-27).
- Tidak diukur — Penerimaan live 4 — Regresi pagu A+B <= 5.000 token/panggilan & pita cache sesi hangat v0.5.72: pengukuran penerimaan oleh Muse (pembagian kerja 2026-11-27).

## Tidak Diubah

- Indeks skill `v0.5.74` (`<available_skills>`, `SKILLS_SCAN_DIRECTIVE`, `SkillConditions`, `format_skills_prompt_section`, `format_skills_prompt_section_compact_names`, filter platform/permukaan/disabled).
- Lapisan pemangkasan (`proactive_prune`, `prune_old_tool_results`, `prune_oversized_pending_tool_batch`, `spillover_if_needed`) untuk seluruh tool non-skill (`read_file`, `run_shell`, `browser_exec`, dkk.).
- Fungsi publik kompatibilitas mundur `build_skill_working_copy`, `prune_old_skill_results_with_archive`, `prune_old_skill_results_with_archive_protecting_turn`, `load_skill_with_refs`, dan `Store::record_skill_load`.
- Jalur kecepatan / approval berantai (di luar cakupan brief ini).
