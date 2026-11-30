# Riset Fase 1 — Rombak Total Anti-Macet SelenCode (`v0.5.38`)

**Tanggal:** 30 November 2026  
**Dasar:** Perintah pemilik (`fhr`) melalui Brief v0.5.38 untuk merombak total kompleks anti-macet SelenCode (rem stagnasi, pagu langkah, penutup paksa, kerapuhan `edit_file`, kontradiksi kompresi-vs-ketepatan, dan isolasi spillover) berdasarkan **pembelajaran tuntas sesi produksi box `c5c312cc-63b2-4dbe-b7e0-ae48c94f6163`** serta **riset sumber primer** terhadap **Hermes Agent** (box `/data/home/.hermes/hermes-agent/`, rev `ae2a81ccc0` / `NousResearch/hermes-agent`) dan **DeepSeek Harness** (`deepseek-ai/deepseek-harness`).

---

## 1. Forensik Sesi Produksi Box `c5c312cc-63b2-4dbe-b7e0-ae48c94f6163`

Pembacaan *read-only* terhadap `/data/home/.local/share/selencode/selen.db` (URI `mode=ro`) pada sesi `c5c312cc-63b2-4dbe-b7e0-ae48c94f6163` (`cwd=/data/workspace/selencode`, model `ag/gemini-4-neon-high`, rentang 30 Nov 2026 09:04–17:55 WIB):

### 1.1 Angka Kunci Utuh (33 Giliran: T01–T19 di v0.5.35, T20–T33 di v0.5.37)

| Metrik | Nilai Terukur (DB Read-Only) |
|---|---|
| Total pesan (`messages`) | **1.666** (33 giliran pengguna: T01–T19 pra-v0.5.37, T20–T33 pasca-v0.5.37) |
| Total panggilan provider (`usage`) | **824** panggilan (**21.478.388** input / **688.204** output token) |
| Total hasil tool (`tool_result`) | **1.145** (`run_shell` 753, `read_file` 292, `edit_file` 50, `search_text` 13, `write_file` 9, `activate_toolset` 7, `skill_view` 6, `update_plan` 6, `session_search` 4, `manage_task` 3) |
| Hasil tool tumpah ke spillover | **345 / 1.145 (30,1%)** |
| Percobaan baca berkas spillover | **36×** (di T30 `read_file` ditolak gerbang folder; di T05–T31 terpaksa memakai `run_shell` `python3`/`grep` untuk membaca arsip spillover sendiri!) |
| Kegagalan `edit_file` (`'old' tidak ditemukan`) | **25 / 50 (50,0% gagal!)** — semuanya terjadi di T30–T33 sesudah `extra_workspaces` dibuka |
| Penolakan path gerbang folder (`di luar folder project`) | **46×** (`T01`, `T06`, `T10`, `T12`, `T14`, `T25`, `T28`, dan `T30` spillover) |
| Alarm `LoopGuard` (`Self-Correction / Deteksi Loop/Stagnasi`) | **36×** |
| Giliran dihentikan paksa oleh rem stagnasi | **8×** (`T06`, `T10`, `T12`, `T14` di v0.5.35; **`T25`, `T28`, `T30`, `T32` di v0.5.37!**) |
| Giliran terpotong dinding waktu 900 dtk | **3×** di v0.5.35 (`T07`, `T08`, `T13`); **0×** mati senyap di v0.5.37 (`T27` 14m41s & `T31` 14m12s menutup dengan **2 `session_checkpoints`** persisten!) |
| Respons model kosong (`[Respons model kosong]`) | **1×** (T17, 12:59 WIB di v0.5.35); **0×** di T20–T33 (v0.5.37) |
| Jejak `gateway_ingress_log` (v0.5.37) | **14** entri tercatat lengkap di T20–T33, 0 pesan hilang |
| Fakta lingkungan persisten (`session_env_facts`, v0.5.37) | **2** fakta tercatat (`missing_cmd:dig`, `not_git_repo:/data/workspace/selen-webui`); `exit 128` git **berhenti kambuh** sesudah T26! |
| `review_runs` | **4×** (input 4.057–4.140, `cache_read=0`, `report_text=""`) — wilayah v0.5.36 & addendum 9.000 |

### 1.2 Inventaris Masalah LENGKAP dari Sesi `c5c312cc`

| # | Masalah (Bukti Nyata dari DB `c5c312cc`) | Status | Masuk Fase 2? | Alasan & Analisis Akar Masalah |
|---|---|---|---|---|
| **M1** | **Batch paralel 4–5 tool gagal membunuh giliran seketika (`T06`, `T10`, `T12`, `T14`, `T25`, `T28`, `T30`, `T32`)** — 8 dari 8 kematian stagnasi terjadi karena `LoopGuard::MAX_CONSECUTIVE_ERRORS = 4` menghitung *per panggilan tool* di dalam 1 batch paralel, bukan *per ronde LLM*, sehingga model dibunuh sebelum sempat melihat error sekali pun. | **KAMBUH SESUDAH PERBAIKAN** (tidak disentuh 0.5.37; terjadi 4× di v0.5.37: T25, T28, T30, T32) | **YA (INTI)** | Kontradiksi keras: system prompt menyuruh model mem-batch baca/edit paralel, lalu 1 batch 4–5 error langsung menaikkan `consecutive_errors` dari `0 → 4/5` dalam 1 langkah dan mengeksekusi `break` fatal di `src/agent/loop.rs:3736`. |
| **M2** | **Penolakan gerbang harness dihitung sebagai stagnasi model (`T06`, `T10`, `T12`, `T14`, `T25`, `T28`, `T30`)** — 6 dari 8 kematian stagnasi dipicu penolakan `ditolak: di luar folder project` (4–5 `read_file` paralel). Pada T28 (17:07 WIB), giliran mati dalam 18 detik dengan `0 edit` dan `"Gagal: pagu langkah habis sebelum ada perubahan apa pun dibuat"`. | **KAMBUH SESUDAH PERBAIKAN** (setelah pemilik menambah `extra_workspaces`, folder proyek terbuka di T29+, tetapi penolakan spillover di T30 tetap dihitung error stagnasi!) | **YA (INTI)** | Penolakan gerbang konfigurasi/sandbox/spillover adalah kebijakan lingkungan/harness, BUKAN ketidakmampuan model berpikir. Menghitungnya ke stagnasi membuat harness membunuh agent karena pagarnya sendiri. |
| **M3** | **Giliran 92% sukses (57/62 di T30, 39/44 di T32) divonis stagnasi + `LoopGuard` berbohong soal "argumen identik"** — Di T30 (`10:18:05`), 3 `edit_file` pada 3 berkas berbeda (`selen.ts`, `selenConfig.ts`, `sessionStore.ts`) memicu pesan palsu *"Kamu sudah memanggil tool `edit_file` dengan argumen identik sebanyak 3 kali"*. Di T31, `tool_fail_counts["edit_file"]` tidak pernah di-reset walau ada 135 aksi sukses di antaranya, hingga menyentuh klaim palsu *"argumen identik sebanyak 9 kali"*. | **BARU** (terungkap di T30–T33 v0.5.37 saat `edit_file` mulai aktif dipakai pada `selen-webui`) | **YA (INTI)** | `src/agent/corrector.rs:552-578`: `tool_fail_counts` bersifat kumulatif seumur giliran tanpa reset saat sukses, lalu memancarkan varian `LoopWarning::RepeatedCall` yang berbunyi *"argumen identik"*. |
| **M4** | **50% `edit_file` gagal (`25/50` di T30–T33) & `closest_window_hint` BUTA pada 15/25 kegagalan** — Misalnya T30 `#01` (`export type ApprovalPolicy = ...` vs aktual `export type ApprovalMode = ...`), T30 `#02–#04`, T31 `#06–#08, #10, #12`, T32 `#19–#22` keluar tanpa satu pun baris terdekat. | **BARU** (terungkap di T30–T33) | **YA (INTI)** | `src/tools/file.rs:978-988` memakai `TextDiff::from_lines().ratio()` dengan ambang `0.45`. Pada `old` 1 baris (atau beberapa baris yang semua berubah 1 token), diff tingkat-baris mengembalikan rasio **0,00**, sehingga `closest_window_hint` mengembalikan `None`! Selain itu rantai fuzzy Selen baru punya 4 strategi (kurang `whitespace_normalized`, `indentation_flexible`, `escape_normalized`, `trimmed_boundary`, `whitespace_collapsed`, `block_anchor`, `context_aware`, stripping gutter `N|`, dan `is_already_applied`). |
| **M5** | **Kontradiksi Kompresi-vs-Ketepatan (`T32` 17:35 WIB & `T30` msg 3348/3350 — TEMUAN KRITIS BARU)** — Dua mekanisme harness menghancurkan hasil `read_file` di ingatan model sebelum `edit_file`: (a) `shape_tool_output` (`src/agent/loop.rs:4047`) memaksa spillover (`threshold = 1`!) untuk **SEMUA `read_file` > 2.000 char** begitu `turn_tool_chars_used > turn_budget` (60.000 char), sehingga di T30 `msg 3348` (`read_file` 2.027 char) dan `msg 3350` (`read_file` 2.649 char) dipotong tengahnya menjadi `(Catatan: bagian tengah tidak ditampilkan)`; (b) `prune_old_tool_results_with_archive` di `src/agent/loop.rs:1703` & `proactive_prune_context_with_archive` di `:1733` memangkas hasil `read_file` di dalam giliran berjalan yang sama. Model lalu menebak teks `old` dari ingatan (`ApprovalPolicy` vs `ApprovalMode`, `allow_session` vs `approve_all`, `t.timeJustNow` vs `t.justNow`) dan `edit_file` menolaknya secara kaku! | **BARU** (teridentifikasi di T30 & T32 v0.5.37) | **YA (INTI)** | Harness secara aktif memotong/meringkas `read_file` yang baru dibaca model, lalu menghukum model ketika `edit_file` tidak cocok persis dengan berkas asli. |
| **M6** | **Arsip spillover sesi aktif DITOLAK oleh `read_file` (`T30` `10:18:05` & 36× percobaan baca spillover)** — Harness menyuruh model membaca `/data/home/.local/share/selencode/spillover/<sid>/...`, tetapi `Ctx::resolve_path` menolaknya (`di luar folder project`), memaksa model memakai `run_shell` (`python3`/`grep`) atau gagal dan memperparah stagnasi. | **BARU** (terbukti di T05–T31, langsung memicu kematian T30) | **YA (INTI)** | Folder arsip spillover & pruned milik sesi aktif (`~/.local/share/selencode/{spillover,pruned}/<active_sid>`) tidak pernah masuk daftar izin baca `read_file`. |
| **M7** | **Pesan galat tool lain masih terlalu miskin / buta** — (a) `resolve_in_workspaces` menolak path tanpa menyebutkan daftar workspace yang diizinkan atau cara menambahkannya; (b) `read_file` gagal `No such file or directory` (`T10` `src/tui/moonlit.rs`, `T33` `ChatMessage.svelte`) tanpa daftar berkas saudara terdekat; (c) `read_file` `start=221 melebihi jumlah baris 67` (`T26`) tanpa anjuran rentang sah; (d) `skill_edit` gagal `old_text tidak ditemukan` tanpa baris terdekat. | **BARU** (terbukti di T10, T26, T28, T33) | **YA** | Prinsip Fase 2 #1: setiap pesan galat tool utama harus membawa konteks pemulihan satu langkah. |
| **M8** | **Giliran mati di dinding 900 detik tanpa penutup (`T07`, `T08`, `T13`)** | **SUDAH DIPERBAIKI 0.5.37** (terbukti berhenti kambuh: `T27` 14m41s & `T31` 14m12s menutup rapi lewat `session_checkpoints` #1 & #2 sebelum 900s!) | Tidak (pertahankan + jaga tidak mundur) | Mekanisme checkpoint pra-timeout v0.5.37 terbukti bekerja nyata di produksi. |
| **M9** | **Tool berkas terkunci folder sesi (`read_file` hanya 7,4% di T01–T19, 38 heredoc shell > 5.000 char)** | **SUDAH DIPERBAIKI 0.5.37** (terbukti membaik drastis setelah `extra_workspaces` diisi pasca-T28: `read_file` naik ke 292 total & `edit_file` naik ke 50 di T29–T33; penolakan folder proyek berhenti 0× sejak T29!) | Tidak (pertahankan gerbang keamanan) | Mekanisme `extra_workspaces` bekerja sesuai desain; yang tersisa hanya M2 (penolakan gerbang ≠ stagnasi) & M6 (spillover sesi aktif). |
| **M10** | **Fakta lingkungan berulang (`exit code: 128` git 6× di T01–T19)** | **SUDAH DIPERBAIKI 0.5.37** (terbukti berhenti kambuh: `session_env_facts` merekam `missing_cmd:dig` & `not_git_repo:/data/workspace/selen-webui`, nol pengulangan sesudahnya!) | Tidak | Berfungsi persis sesuai rancangan v0.5.37. |
| **M11** | **Respons model kosong kambuh (`T17` 12:59 WIB di v0.5.35)** | **SUDAH DIPERBAIKI 0.5.37** (0 kejadian di T20–T33 v0.5.37) | Tidak | Retry berjenjang + `assistant_attempts` aktif. |
| **M12** | **Pesan pemilik hilang tanpa jejak (`T16` 12:56 WIB di v0.5.35)** | **SUDAH DIPERBAIKI 0.5.37** (`gateway_ingress_log` merekam 14/14 pesan di T20–T33 tanpa satu pun hilang) | Tidak | Jejak penerimaan gateway terbukti aktif. |
| **M13** | **Proses anak kehilangan `SELENCODE_ROUTER_KEY` & delegasi subagent paralel** | **SUDAH DIPERBAIKI 0.5.37** (tidak kambuh di T20–T33) | Evaluasi pagu iterasi subagent di Fase 2 #3 | Mekanisme passthrough env & batch `delegate` sudah masuk v0.5.37; Fase 2 #3 menyelaraskan pagu iterasi subagent ke pola perjalanan Hermes. |
| **M14** | **Review/Improvement diam 4/4 & cache 0 (`review_runs` #13–#16)** | **DI LUAR CAKUPAN** | Tidak | Wilayah v0.5.36 & Addendum Pagu Review 9.000 (antre terpisah sesuai instruksi brief). |
| **M15** | **Redaksi berlebihan pada konstanta JS `STORAGE_KEY = '[REDACTED]'` (`T30` msg 3348)** | **DI LUAR CAKUPAN** (catatan temuan) | Tidak | Menjaga prinsip keras: tidak melonggarkan gerbang keamanan/redaksi rahasia pada brief ini. |

---

## 2. Riset Sumber Primer: Hermes Agent vs DeepSeek Harness

Seluruh temuan berikut dibaca langsung dari kode sumber primer (bukan ringkasan pihak ketiga):
- **Hermes Agent** (`/data/home/.hermes/hermes-agent/`, rev `ae2a81ccc0` & `NousResearch/hermes-agent`):
  - `tools/fuzzy_match.py` (856 baris)
  - `tools/file_tools.py` & `tools/file_operations.py`
  - `agent/conversation_loop.py` & `run_agent.py`
  - `agent/iteration_budget.py` (59 baris)
  - `agent/context_compressor.py` & `agent/context_compressor_prune.py` (461 baris)
  - `agent/background_review.py` & `tools/delegate_tool_config.py`
- **DeepSeek Harness** (`deepseek-ai/deepseek-harness`):
  - `docs/agent-lifecycle.md`
  - `packages/guard/repeat-tool-reminder/src/index.ts` (245 baris)
  - `packages/guard/timeout-policy/src/index.ts`
  - `packages/spill/spill-policy/src/index.ts` (157 baris)
  - `packages/fs/tool-fs/src/edit.ts` & `packages/fs/tool-fs/src/error.ts`
  - `packages/fs/fs-observation-policy/src/index.ts`
  - `packages/compaction/compaction-tool-result-pruner/src/index.ts` (185 baris)
  - `packages/llm/llm/src/retry-policy.ts` & `packages/boot/app-boot/src/profile.ts`

### 2.1 Temuan Kunci Sumber Primer

1. **Edit Toleran & Galat Mengajar (Hermes `tools/fuzzy_match.py`):**
   - Rantai **10 strategi berurutan** dari presisi tinggi ke keserupaan (`STRATEGIES`, baris 312–322):
     1. `exact`
     2. `line_trimmed`
     3. `whitespace_normalized` (kolaps `[ \t]+` → `' '` dengan pemetaan span kembali ke byte asli)
     4. `indentation_flexible` (abaikan indentasi awal saat cocok + `_reindent_replacement` mengadopsi indentasi berkas target)
     5. `escape_normalized` (tangani `\n`/`\t`/`\r` literal yang ter-double-escape, dijaga `_detect_escape_drift`)
     6. `trimmed_boundary` (pangkas spasi baris pertama & terakhir saja)
     7. `unicode_normalized` (`UNICODE_MAP` lengkap 23 karakter tipografi + Zs space separators, melestarikan tipografi berkas asli)
     8. `whitespace_collapsed` (teks *hard-wrapped* `\s+` → `' '`, ditolak bila `old` berujung spasi)
     9. `block_anchor` (jangkar baris pertama+terakhir persis + kemiripan tengah `>= 0.50` unik / `>= 0.70` jamak; dilarang untuk `replace_all`)
     10. `context_aware` (jangkar `>= 0.80` + setiap baris non-kosong `>= 0.80`; dilarang untuk `replace_all`)
   - **Pemulihan gutter `N|` dari `read_file`** (`_gutter_stripped_old`, baris 497–559): bila model tak sengaja menyalin awalan `42| ...` dari keluaran `read_file`, gutter dikupas sebelum pencocokan presisi.
   - **Idempotensi `is_already_applied`** (baris 355–360): jika `new_string` (`>= 8` char) sudah ada persis di berkas dan `old_string` sudah tiada, anggap sukses no-op, bukan error!
   - **Catatan jujur batas aproksimasi (`boundary_note`, baris 332–350):** hanya strategi tier keserupaan (`block_anchor`, `context_aware`) yang menambahkan catatan agar model memeriksa diff; strategi normalisasi presisi melaporkan nama strategi bersih.
   - **Diagnostik `find_closest_lines` (baris 806–856):** memakai `SequenceMatcher` **tingkat karakter** terhadap baris jangkar (`anchor`), ambang **> 0.30**, mengembalikan hingga **3 potongan bernomor** (`±2` baris konteks), ditambah visualisasi whitespace eksplisit (`→` = tab, `·` = spasi) ketika isi tanpa spasi cocok tetapi indentasi meleset.
   - **DeepSeek Harness (`packages/fs/tool-fs/src/error.ts`):** `remediateFsError` menjamin pesan galat selalu memuat aksi koreksi eksplisit (mis. *read the file, then retry*).

2. **Loop & Penanganan Kegagalan Tool (Hermes `conversation_loop.py` + DeepSeek Harness `repeat-tool-reminder`):**
   - **Hermes TIDAK MEMILIKI rem hard-kill stagnasi error beruntun!** Di `agent/conversation_loop.py` & `run_agent.py`, kegagalan tool dikembalikan sebagai `tool_result` berformat jelas agar model memperbaiki sendiri; loop hanya dibatasi oleh `IterationBudget` (default agent utama: `max_iterations = sys.maxsize`, tak terbatas) dan `run_budget_seconds` (dengan satu kali `RUN_BUDGET_WRAPUP_NOTICE` pada 80% waktu).
   - **DeepSeek Harness (`packages/guard/repeat-tool-reminder/src/index.ts`):** penjaga pengulangan bersifat **ADVISORY SAJA** (*"Observe-and-enrich, never veto"*), hanya menghitung **pengulangan berturut-turut dengan `(toolName, canonicalArguments)` IDENTIK persis** (ambang bawaan `[3, 5, 8]`: pengingat halus di 3, detail di 5 & 8), di-reset oleh pesan user maupun `restartCountAfter` (tool pengubah status/polling sukses). **TIDAK PERNAH** memvonis stagnasi karena beberapa argumen berbeda gagal dalam satu batch paralel, dan **TIDAK PERNAH** membunuh giliran yang sedang berjalan.
   - **Catatan percobaan & request beku saat retry (`docs/agent-lifecycle.md` + `packages/llm/llm/src/retry-policy.ts`):** kegagalan request LLM dicatat sebagai `assistant/attempt` (bukan menghukum sesi/langkah) dan dicoba ulang memakai assembly request beku hingga `DEFAULT_MAX_RETRIES = 5` dengan exponential backoff + jitter.

3. **Kompresi Konteks & Perlindungan Giliran Berjalan (Hermes `context_compressor_prune.py` + DeepSeek Harness `spill-policy`):**
   - **Hermes `agent/context_compressor_prune.py:75-92` (`_keep_running_turn`):** *"The post-tool site runs between tool rounds of a live turn; a count-only tail let a long tool loop stub its own earlier calls, so the model re-ran them or answered blind."* Hermes **mengembalikan utuh seluruh pesan sejak `turn_start` (pesan user giliran aktif)** sehingga hasil `read_file` pada giliran berjalan **tidak pernah dipangkas** di tengah pekerjaan! Selain itu setiap hasil yang dipangkas dari giliran lama **wajib diarsipkan ke disk terlebih dahulu** sebelum diganti stub.
   - **Hermes `agent/context_compressor.py:2684`:** ambang kompresi LLM bawaan adalah `threshold_percent = 0.50` dari jendela konteks model (bukan pagar per panggilan); `protect_last_n = 20`.
   - **DeepSeek Harness `packages/spill/spill-policy/src/index.ts:136`:**
     ```ts
     if (decision.kind !== 'accept' || Object.hasOwn(decision, 'value') || exec.name === 'read') return decision
     ```
     DeepSeek Harness **secara eksplisit mengecualikan tool `read` (`read_file`) dari spillover**, karena `read` sudah memiliki paginasi baris dan pemotongan tengah isi kode sumber merusak akurasi `edit`!

4. **Tata Kelola Langkah & Batas Perjalanan (Hermes `iteration_budget.py`, `background_review.py`, `delegate_tool_config.py` + DeepSeek Harness `profile.ts`):**
   - Hermes memisahkan batas per permukaan:
     - Agent utama: `max_iterations = sys.maxsize` (tak terbatas; dibatasi dinding waktu `run_budget_seconds` dengan wrap-up di 80%).
     - Subagent delegasi (`tools/delegate_tool_config.py`): `delegation.max_iterations = 50`, `max_concurrent_children = 10`, `MAX_DEPTH = 1`.
     - Review fork (`agent/background_review.py`): `_REVIEW_MAX_ITERATIONS = 16`, `_review_input_token_budget()` agregat per event (75% context window / nilai konfigurasi).
   - DeepSeek Harness (`packages/boot/app-boot/src/profile.ts`): seluruh batas dinyatakan di lapisan konfigurasi/profil (`cordis.patch.yml`), bukan hard-kill tersembunyi di driver loop inti.

---

## 3. Tabel Pemetaan Titik Cekikan Selen → Hermes → DeepSeek Harness → Keputusan Fase 2

| Titik Cekikan SelenCode Saat Ini (v0.5.37) | Cara Hermes Agent | Cara DeepSeek Harness | Keputusan | Alasan Kelayakan Rust / Binary Statis |
|---|---|---|---|---|
| **1. `edit_file` kaku (4 strategi) & `closest_window_hint` buta (15/25 gagal tanpa hint karena `TextDiff::from_lines` = 0 pada diff 1 baris)** (`src/tools/file.rs:969-1185`) | 10 strategi `fuzzy_match.py` (presisi → keserupaan), kupas gutter `N\|`, `is_already_applied`, `boundary_note`, `find_closest_lines` char-level `> 0.30` + top-3 + visualisasi `→`/`·`. | Literal exact edit + `remediateFsError` yang selalu menyertakan resep koreksi (`read then retry`). | **ADOPSI PENUH (Hermes) + ADAPTASI (DSH)** | Murni algoritma string di Rust (0 dependensi baru, memakai `similar::TextDiff::from_chars` yang sudah ada di `Cargo.toml`, deterministik & < 5 ms per file). |
| **2. Kontradiksi kompresi-vs-ketepatan: `shape_tool_output` memaksa spillover `read_file` > 2 KB (`turn_budget`) & prune giliran aktif meringkas `read_file` baru** (`src/agent/loop.rs:1703,1733,4047`) | `_keep_running_turn()` melindungi seluruh giliran berjalan dari pruning; kompresi hanya di 50% jendela konteks dengan `protect_last_n = 20`. | `spill-policy/src/index.ts:136` **tidak pernah men-spill `read`** (`exec.name === 'read'`); pruner hanya menyentuh node lama saat tekanan konteks. | **ADOPSI KEDUANYA + VERIFIKASI BERKAS SEGAR** | Di Rust: (a) kecualikan `read_file` dari `force_spillover` `turn_budget_chars` (tetap bounded oleh `DEFAULT_FILE_READ_LINES=250`/`MAX_CHARS=16KB`); (b) lindungi `read_file` giliran aktif dari pruning intra-turn (sambil menjaga `lean_resume` untuk Resume E); (c) `edit_file` selalu membaca & memverifikasi terhadap isi berkas **SEGAR di disk** dan menyertakan cuplikan baris segar saat gagal. |
| **3. Rem stagnasi membunuh batch paralel (`MAX_CONSECUTIVE_ERRORS=4` per-call) & giliran 92% sukses (`T30`, `T32`)** (`src/agent/corrector.rs:445-602`, `src/agent/loop.rs:3736`) | Tidak ada rem hard-kill stagnasi error beruntun; hanya `IterationBudget` + dinding waktu `run_budget_seconds` (wrap-up 80%). | `repeat-tool-reminder`: advisory-only, hanya menghitung `(tool, canonical_args)` identik berturut-turut di ambang `[3, 5, 8]`, tidak pernah veto/kill; reset saat aksi perubahan/user. | **ADAPTASI (DSH + Hermes)** | Hapus penghitung error per-call dalam 1 batch & hapus `tool_fail_limit` kumulatif yang berbohong "argumen identik". Ganti menjadi: (a) **pengingat advisory** ala DSH pada `(tool, canonical_args)` identik di `[3, 5, 8]`; (b) evaluasi stagnasi **per ronde LLM** (1 batch paralel = maks 1 ronde gagal), **di-reset segera oleh setiap aksi sukses**; (c) rem keras hanya untuk **buntu sungguhan**: `>= 6` ronde berturut-turut nol kemajuan sama sekali (bukan 4 call dalam 1 batch!). |
| **4. Penolakan gerbang harness (`di luar folder project`, spillover, approval, sandbox) dihitung sebagai stagnasi model (`T06`..`T28`, `T30`)** (`src/agent/corrector.rs:546`, `src/agent/loop.rs:3274`) | Penolakan kebijakan dikembalikan sebagai `tool_error` informatif, tidak pernah memicu kill-switch stagnasi. | Penolakan sandbox dipetakan ke penanda `[sandbox: …]` dengan panduan eskalasi; `repeat-tool-reminder` tetap advisory-only. | **ADAPTASI (Klasifikasi Eksplisit)** | Tambahkan `is_harness_gate_denial(output)` di `corrector.rs`: penolakan path/workspace, spillover, approval user, mode `read-only`, dan pola terlarang shell **dikecualikan total** dari penghitung stagnasi/error model. |
| **5. Spillover sesi aktif ditolak `read_file` (`T30` & 36× percobaan)** (`src/tools/mod.rs:271`, `src/tools/file.rs:661`) | Arsip `cache/pruned/` milik sesi dapat dibaca ulang oleh tool baca file; stub selalu menyebut path arsip valid. | `spillStore` terikat ke `owner: { sessionId }` sehingga hanya sesi pemilik yang bisa membaca referensi spillover-nya. | **ADOPSI (Hermes + DSH)** | Tambahkan `Ctx::resolve_read_path()` untuk `read_file`/`search_text`: izinkan baca-saja ke `session_archive_dir("spillover" | "pruned", active_sid)` dengan validasi kanonik anti-traversal; sesi lain tetap ditolak keras. |
| **6. Tata kelola langkah & batas permukaan (agent utama vs subagent vs review)** (`src/agent/loop.rs`, `src/agent/subagent.rs`, `src/config.rs`) | `IterationBudget` per agen: utama `sys.maxsize` + `run_budget_seconds` (wrap-up 80%); subagent `50`; review `16` + `_review_input_token_budget()` agregat. | Agent utama tanpa step-cap paksa; batas dideklarasikan di konfigurasi profil/bundle. | **ADAPTASI (Hermes)** | Pertahankan `max_steps = 0` (tak terbatas) + checkpoint dinding waktu 900s untuk agent utama; naikkan pagu perjalanan subagent (`READ_SUBAGENT_MAX_STEPS: 16 → 30`, `WRITE_SUBAGENT_MAX_STEPS: 24 → 50`, menyamai Hermes `delegation.max_iterations = 50`); pada `max_steps > 0` eksplisit, pakai wrap-up 80% & penutup parsial jujur (tidak pernah melabeli "Gagal: pagu langkah habis" bila sudah ada kemajuan nyata). |
| **7. Pesan galat tool lain yang buta (`security.rs`, `read_file`, `search_text`, `skill_edit`)** | Error terstruktur dengan hint konkret & path teresolusi. | `remediateFsError` selalu memberi langkah pemulihan tunggal. | **ADOPSI PRINSIP** | Perkaya pesan galat: `resolve_in_workspaces` menampilkan daftar workspace sah + `/workspace add`; `read_file` ENOENT menampilkan berkas saudara terdekat & batas baris sah saat `start > total_lines`; `skill_edit` menampilkan `find_closest_lines` segar dari `SKILL.md`. |
| **8. `ContextCompressor` LLM-based full compaction + Cordis plugin runtime + `execute_code` refund** | Kompresi LLM ringkasan pada 50% context + refund iterasi `execute_code`. | Runtime plugin Cordis dinamis (Node/TS) + `assistant/attempt` event-sourced stream. | **TOLAK (runtime plugin/kompresi baru)** | SelenCode adalah satu binary statis Rust tanpa runtime plugin JS, sudah memiliki `assistant_attempts` (v0.5.37) & pagar A+B ≤ 5.000 token / Resume E yang harus dijaga tanpa regresi. Yang diambil adalah prinsip desainnya, bukan arsitektur runtime JS. |

---

## 4. Fixture Sesi Nyata yang Diekstrak dari `c5c312cc` untuk Pengujian Fase 2

Seluruh pola kegagalan nyata berikut diambil langsung dari `messages` DB sesi `c5c312cc-63b2-4dbe-b7e0-ae48c94f6163` dan akan diputar ulang sebagai tes deterministik di `tests/v0538_anti_stall_overhaul.rs`:

1. **Fixture T28 (30 Nov 17:07 WIB, msg `3256–3259`):** 5 `read_file` paralel ke `/data/workspace/selen-webui/{src/app.css, src/lib/i18n.ts, src/lib/modelFormat.ts, src/lib/components/Sidebar.svelte, src/lib/components/StatusBar.svelte}` yang ditolak gerbang folder (`/data/workspace/selencode`).
   - *Binary lama (v0.5.37):* mati dalam 18 detik dengan `stagnated = true` dan `"Gagal: pagu langkah habis sebelum ada perubahan apa pun dibuat"`.
   - *Target binary baru (v0.5.38):* 0 hitungan stagnasi, giliran lanjut dan pesan galat menyebut daftar workspace sah + cara penanganannya.
2. **Fixture T30 (30 Nov 17:18 WIB, msg `3348–3353`):** giliran campuran **57 aksi sukses** disusul 1× `read_file` ke spillover sesi aktif (`/data/home/.local/share/selencode/spillover/c5c312cc-...`) + 4× `edit_file` paralel pada `selen.ts` (`export type ApprovalPolicy = ...` vs aktual `export type ApprovalMode = ...`), `selenConfig.ts`, `sessionStore.ts`, `selenBridge.ts`, termasuk `read_file` 2.027 & 2.649 char yang sempat di-spillover paksa.
   - *Binary lama (v0.5.37):* `read_file` 2 KB di-spill, baca spillover ditolak, 4 `edit_file` gagal tanpa baris terdekat, `LoopGuard` berbohong "argumen identik 3×" lalu membunuh giliran 92% sukses sebagai `stagnasi beruntun`.
   - *Target binary baru (v0.5.38):* `read_file` 2 KB tidak pernah di-spillover paksa; spillover sesi aktif terbaca (sesi lain ditolak); setiap `edit_file` gagal memuat baris segar terdekat dari disk; giliran campuran 57 sukses + 5 gagal TIDAK divonis stagnasi dan pulih dalam 1 langkah!
3. **Fixture T32 (30 Nov 17:35 WIB, msg `3545–3547`):** 4× `edit_file` paralel gagal pada komponen Web UI (`ApprovalDialog.svelte`, `ImprovementBanner.svelte`, `Sidebar.svelte` ×2) akibat `read_file` sebelumnya diringkas kompresi sehingga teks `old` sedikit bergeser (`allow_session` vs `approve_all`, `t.timeJustNow` vs `t.justNow`, spasi/indentasi & gutter `N|`).
   - *Binary lama (v0.5.37):* 4 kegagalan dalam 1 batch langsung membunuh giliran (`Batas langkah tercapai`).
   - *Target binary baru (v0.5.38):* hasil `read_file` giliran aktif tidak dipangkas di tengah jalan; variasi whitespace/indentasi/gutter `N|` langsung berhasil via strategi fuzzy tercatat jujur; mismatch semantik (seperti `t.timeJustNow` vs `t.justNow`) menampilkan baris segar terdekat dari disk (`43| function formatRelativeTime...`) sehingga model pulih dalam 1 langkah koreksi, dan batch gagal tunggal tidak pernah memicu rem stagnasi.
