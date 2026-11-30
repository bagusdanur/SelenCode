# Laporan Rilis SelenCode v0.5.36 — Selena Improvement: Perilaku Disamakan dengan Hermes, Nama Tetap Selen

- **Versi rilis:** `v0.5.36`
- **Jumlah butir:** 6
- **Pembagian kerja:** pengembang membangun, menjalankan `cargo test` & CI, menulis laporan, dan merilis; pengukuran penerimaan live sepenuhnya dilakukan oleh Muse.

---

## Ringkasan Vonis Butir

- Butir 1 — LULUS: Review diubah menjadi fork agent berperkakas nyata (`ALLOWED_REVIEW_TOOLS` / `review_fork_tool_specs` di `src/agent/review.rs:43-50`, `1322-1384`; loop multi-langkah & dispatch-side whitelist di `src/agent/review.rs:1507-2447`, `2449-3472`) dengan awalan beku sadar-cache (`FROZEN_REVIEW_SYSTEM_PROMPT`, ~1.125 token) dan pagu keras `<= 5.000` token/panggilan termasuk skema tool & overhead gateway `ag/*`.
- Butir 2 — LULUS: Penulisan skill (`create`, `patch`, `edit`, `write_file` pada skill pengguna, proyek, maupun `selena-improvement`) dan memory (`add`/`replace`) kini direct commit dengan cadangan byte-for-byte di `review_backups` (`file_existed_before` di `src/store.rs:350`, `2009-2035`) sehingga `/review undo` (`rollback_direct_review_patch`, `src/agent/review.rs:3546-3599`) memulihkan berkas edit maupun menghapus berkas ciptaan baru secara persis.
- Butir 3 — LULUS: Aturan patch in-place tetap keras pada jalur fork (`skill_manage(action="patch")` menolak `old_text` kosong/tak cocok dan menolak tempelan `"UPDATE:"`/`"Catatan:"`), fallback JSON, maupun foreground `skill_edit` (`replace_snippet_in_place`, `src/agent/review.rs:1256-1293`, `src/tools/skill.rs:583-599`).
- Butir 4 — LULUS: Format laporan mengikuti struktur satu baris bergabung ` · ` dengan nama referensi dalam kurung memakai merek Selen murni (`💾 Selena improvement: Skill '<nama>' patched`, `... created`, `... patched (references/<berkas>)`, `Memory updated` di `src/agent/review.rs:3474-3544`, tanpa nama Hermes/Self-improvement review), sementara review diam wajib mencatat `no_change_reason` non-kosong di `review_runs` (`src/store.rs:330`, `458`, `1894-1940`, `src/agent/review.rs:1426-1486`).
- Butir 5 — LULUS: Paritas foreground diselaraskan lewat panduan proaktif pada system prompt (`src/agent/context.rs:27`), dukungan patch in-place `old_text`/`new_text` di `skill_edit`, penghapusan redaksi ragu pada deskripsi `skill_create`/`skill_edit`, serta pencatatan cadangan otomatis ke `review_backups` pada setiap penulisan foreground (`src/tools/skill.rs:389`, `549`, `649`, `780`).
- Butir 6 — LULUS: Trigger & alasan skip terlihat, cooldown 10 menit (`cooldown_mins = 10`), interval 5 giliran, `min_tool_calls = 4`, rantai `pending_review_signal`, pagu `<= 5.000` token/panggilan, dan pencatatan `review_runs` per panggilan dipertahankan utuh (dengan penyempurnaan eksplisit pada `has_valuable_review_signal` agar giliran 1 pemakai `skill_view` tidak membakar cooldown sebelum koreksi giliran 2 tiba) serta diverifikasi oleh 6 tes integrasi baru (`tests/v0536_hermes_parity_review_fork.rs`) dan seluruh suite CI Linux (69 suite / 320 tes) & Windows x64 (59 suite).

---

## Rincian Riset & Arsitektur

### 1. Berkas Acuan Sumber Hermes Agent (`NousResearch/hermes-agent`, `main`)

*(Catatan lingkungan pengembangan: host Windows lokal tidak memiliki `~/.hermes/hermes-agent/`, sehingga sumber resmi `NousResearch/hermes-agent` cabang `main` diambil dan dibaca langsung sebelum menulis kode.)*

1. **`agent/background_review.py`**:
   - `build_cache_parity_fork` (baris 1067–1157) & `_run_review_fork` (baris 1286–1348): menjalankan fork agent terisolasi yang mewarisi runtime/prefix cache induk tanpa memutasi transkrip sesi utama di DB.
   - `_review_tool_whitelist` (baris 1212–1252): membatasi eksekusi tool secara dispatch-side ke tool skill, memory, dan baca-saja.
   - `_LESSON_LAYER_BLOCK`, `_SKILL_REVIEW_PROMPT`, `_COMBINED_REVIEW_PROMPT` (baris 477–655): sikap aktif, read-before-write, patch in-place tanpa `"UPDATE:"`, dan pembaruan skill langsung lintas asal-usul skill.
   - `summarize_background_review_actions` (baris 794–828), `_action_lines` (baris 753–792), `_publish_review_summary` (baris 1350–1356): menyusun ringkasan 1 baris bergabung ` · ` dari hasil tool yang benar-benar berhasil dengan path referensi dalam kurung.
2. **`tools/skill_manager_tool.py` & `tools/skill_manager_guards.py`**:
   - `mark_background_review_skill_read` (baris 57–66) & `_background_review_read_before_write_guard` (baris 213–223): penegakan read-before-write di dalam giliran review.
   - `_background_review_delete_guard` (baris 166–210): *"Content writes are not gated by ownership... while an archive/delete removes a skill the user relies on"*.
3. **`agent/turn_finalizer.py`** (`_mirror_turn_to_memory`, baris 621–646) & **`agent/review_signals.py`** (`skill_review_due`, baris 33–40).
4. **`agent/prompt_builder.py`** (baris 1359–1362): panduan foreground untuk langsung menambal skill yang keliru atau menyimpan prosedur baru sebelum mengakhiri tugas.

### 2. Penilaian Akar Masalah (Sesudah Membaca Kedua Source & Lampiran Uji Caramel)

1. **Bentuk pengusul JSON satu-tembak (`{"actions":[...]}` tanpa tool):** memaksa model mengemas keputusan tanpa akses tool inspeksi (`skill_view`, `skills_list`, `read_session_transcript`) dan tanpa loop koreksi-diri saat `old_text` meleset — bias kuat ke daftar kosong di produksi.
2. **Gerbang staging pada skill milik pengguna:** bahkan ketika model mengenali koreksi dengan tepat (terbukti pada uji Caramel), syarat `!info.is_improvement_skill() -> must_stage` menghentikan hasil di lapisan usulan `/review approve` (dan `/review approve` sebelumnya tidak menulis `review_backups`).
3. **Diam tanpa alasan tercatat:** `review_runs` sebelumnya tidak memiliki kolom alasan ketika `report_text` kosong, sehingga diam yang sah (mis. foreground sudah menambal skill) tak terbedakan dari no-op bermasalah.
4. **Ekonomi pemicu pada `has_valuable_review_signal` (temuan lampiran Caramel):** sebelumnya `has_skill_activity && tc >= 2` memicu review tengah-sesi langsung pada akhir giliran 1 hanya karena agent membaca skill (`skill_view`) — membakar cooldown 10 menit pada giliran 1 yang bersih tepat sebelum koreksi pengguna masuk di giliran 2.

### 3. Bentuk Akhir Arsitektur Review (Fork + Daftar Tool + Pagu)

- **Loop fork multi-langkah (`src/agent/review.rs:2449-3472`, `MAX_REVIEW_FORK_STEPS = 6`):**
  - Awalan beku byte-identik `FROZEN_REVIEW_SYSTEM_PROMPT` (`3.375` char ≈ `1.125` token) untuk prefix cache + pencatatan `cache_read_tokens` / `cache_write_tokens`.
  - **5 tool whitelist (`ALLOWED_REVIEW_TOOLS` / `review_fork_tool_specs`, `src/agent/review.rs:43-50`, `1322-1384`):**
    1. `read_session_transcript(offset?, limit?)` — membaca potongan transkrip sesi lebih lama (teredaksi).
    2. `skills_list()` — melihat indeks ringkas skill terpasang.
    3. `skill_view(name, path?)` — membaca isi utuh `SKILL.md` atau file pendukung (`references/`/`templates/`/`scripts/`) sekaligus mencatat tanda `read-before-write` pada `read_skill_paths`.
    4. `skill_manage(action, name, ...)` — `create` | `patch` (in-place `old_text`→`new_text`) | `edit` | `write_file` (tulis langsung + cadangan `review_backups`).
    5. `memory(action, target?, content?, selector?)` — `view` | `add` | `replace` pada wadah `memory` / `profile`.
  - **Dispatch-side whitelist (`execute_review_fork_tool`, `src/agent/review.rs:1507-2447`):** segala panggilan tool di luar 5 nama tersebut (mis. `run_shell`, `write_file`) langsung ditolak tanpa dieksekusi.
  - **Pagu keras `<= 5.000` token/panggilan:** dihitung utuh sebelum setiap langkah fork (awalan beku + skema 5 tool + riwayat fork + overhead gateway `ag/*` `+2.150`), dengan pemadatan otomatis hasil tool lama bila mendekati batas, dan pencatatan individual per panggilan pada `review_runs`.

### 4. Nasib Jalur Staging Lama & Perubahan Eksplisit Pemicu

- **Jalur staging lama (`review_proposals` / `/review pending` / `/review approve` / `/review discard`):**
  - **Dialihkan dari gerbang utama menjadi pagar khusus aksi destruktif.** Seluruh penulisan isi normal (`create`, `patch`, `edit`, `write_file` untuk skill pengguna, proyek, maupun `selena-improvement`, serta `memory` `add`/`replace`) kini **direct commit** (tulis langsung).
  - **Kelas yang tetap dipertahankan di staging (dengan alasan):** aksi penghapusan destruktif (`delete_skill`, `delete_memory`) serta kasus gagal-pengaman (penimpaan destruktif `>50%` baris hilang atau koreksi jalur fallback tanpa `old_snippet` cocok), selaras dengan `_background_review_delete_guard` Hermes karena penghapusan menghilangkan aset yang diandalkan pengguna dan lebih berisiko daripada edit bercadangan. Saat `/review approve` menyetujui `overwrite_skill`, kini juga dibuat cadangan di `review_backups` (`src/agent/review.rs:3601-3685`).
- **Perubahan eksplisit pada pemicu/kadens (tidak diam-diam):**
  - Nilai default produksi **TETAP UTUH**: `cooldown_mins = 10`, `turns_interval = 5`, `min_tool_calls = 4`, `max_tokens = 6000` (cap `<= 5.000`/call), dan pelestarian `pending_review_signal`.
  - **Dua penyempurnaan terarah:**
    1. `has_valuable_review_signal` (`src/agent/review.rs:474-487`): menghapus pemicu tengah-sesi prematur dari sekadar baca `skill_view` tanpa error/koreksi agar giliran 1 tidak membakar cooldown 10 menit sebelum koreksi giliran 2 tiba (`is_session_substantive` di `src/agent/review.rs:492-499` tetap mempertahankan `has_skill_activity && tc >= 2` sehingga akhir sesi tetap meninjau sesi pemakai skill).
    2. `has_user_correction` (`src/agent/review.rs:319-416`): menambahkan penanda pengajaran pola/prosedur baru (`"setiap kali"`, `"prosedurnya"`, `"ingat pola"`, `"ingat aturan"`, `"standar kami"`, `"aturan di sini"`, `"dari sekarang"`, `"pola baru"`, `"ajarkan"`, `"from now on"`, `"remember this"`, `"whenever you"`, `"teach you"`).
    3. Timeout task latar non-blocking pada `plain_runner.rs`, `tui_runner.rs`, dan `telegram_runner.rs` dinaikkan ke `60s` (`20s` saat shutdown TUI) agar fork multi-langkah tidak terpotong di tengah eksekusi tool.

### 5. Titik Backup & `/review undo` + Audit Alasan Diam

- **Cadangan (`review_backups`):** kolom baru `file_existed_before` (`src/store.rs:350`, `467`, `2009-2035`, migrasi aman di `src/store.rs:3483-3496`). Dicatat sebelum setiap penulisan pada jalur fork review (`src/agent/review.rs:1765`, `1949`, `2107`, `2233`), jalur fallback/approve, dan jalur foreground `skill_create` / `skill_edit` / `manage_skill` (`src/tools/skill.rs:389`, `549`, `649`, `780`).
- **Putar balik (`/review undo [id]` → `rollback_direct_review_patch`, `src/agent/review.rs:3546-3599`):** mengembalikan `previous_content` byte-for-byte jika `file_existed_before == true`, atau menghapus berkas baru beserta folder daun kosongnya jika `file_existed_before == false`.
- **Alasan diam (`review_runs.no_change_reason`):** kolom baru (`src/store.rs:330`, `458`, `1894-1940`, migrasi aman di `src/store.rs:3476`), diisi oleh `extract_no_change_reason` (`src/agent/review.rs:1426-1486`) dari baris `TIDAK_BERUBAH: ...`, field JSON `reason`, atau diagnostik terstruktur (tidak pernah kosong) dan ditampilkan di `/review status` (`src/app/commands.rs:1634-1645`).

### 6. Contoh Baris Laporan Persis (Dihasilkan & Diverifikasi di `tests/v0536_hermes_parity_review_fork.rs`)

- Patch skill tunggal:
  `💾 Selena improvement: Skill 'deploy-box' patched`
- Penciptaan skill baru:
  `💾 Selena improvement: Skill 'sqlite-safe-migration' created`
- Multi-aksi (patch + file referensi dalam kurung + memory):
  `💾 Selena improvement: Skill 'deploy-box' patched · Skill 'deploy-box' patched (references/paths.md) · Memory updated`
- Review diam tanpa perubahan: tidak mencetak baris laporan ke pengguna (`report_text = ""`), sambil menyimpan alasan internal pada `review_runs.no_change_reason`, contoh:
  `skill 'server-cfg' sudah diperbaiki agent utama pada giliran ini.`

---

## Tabel Regresi

| Metrik | Sebelum (v0.5.35) | Sesudah (v0.5.36) | Status |
|---|---:|---:|---|
| Unit & integration test CI Linux (`cargo test`) | 68 suite (314 tes lulus) | 69 suite (320 tes lulus, 0 gagal) | LULUS |
| Unit & integration test CI Windows x64 (`cargo test`) | 58 suite lulus | 59 suite (lulus, 0 gagal) | LULUS |
| Uji integrasi khusus v0.5.36 (`v0536_hermes_parity_review_fork`) | 0 tes | 6 tes (6 lulus, 0 gagal) | LULUS |
| Pagu estimasi token awal tugas ringan (`token_efficiency_progressive`) | < 2.000 token | < 2.000 token (lulus, 0 pertumbuhan prompt) | LULUS |
| Pagu estimasi token per panggilan fork review (termasuk overhead `ag/*`) | <= 5.000 token/call | <= 5.000 token/call (terverifikasi 3-langkah & 4-langkah fork) | LULUS |
| Skenario live koreksi bernama-skill (`ag/gemini-4-hydrogen-medium`, default prod) | 0/4 sandbox · 0/7 prod | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Skenario live pelajaran baru → skill tercipta (`... created`) | belum teruji | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Skenario live `/review undo` byte-for-byte pasca-patch & pasca-create | hanya patch improvement | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Skenario live review diam beralasan di `review_runs.no_change_reason` | 0 alasan tercatat | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Regresi live A+B (≤ 5.000/call), Resume E, & pagu review ≤ 5.000/call | baseline v0.5.35 | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |

- Tidak diukur — Skenario live koreksi bernama-skill (`ag/gemini-4-hydrogen-medium`, default prod): pengukuran penerimaan oleh Muse (sesuai pembagian kerja rilis, uji penerimaan live dijalankan oleh Muse).
- Tidak diukur — Skenario live pelajaran baru → skill tercipta (`... created`): pengukuran penerimaan oleh Muse.
- Tidak diukur — Skenario live `/review undo` byte-for-byte pasca-patch & pasca-create: pengukuran penerimaan oleh Muse.
- Tidak diukur — Skenario live review diam beralasan di `review_runs.no_change_reason`: pengukuran penerimaan oleh Muse.
- Tidak diukur — Regresi live A+B (≤ 5.000/call), Resume E, & pagu review ≤ 5.000/call: pengukuran penerimaan oleh Muse.

---

## Tidak Diubah

- Curator berkala 7-harian (di luar cakupan rilis ini).
- Sistem skill umum (resolusi presedensi, pemindaian direktori, salinan kerja `skill_view`).
- Dedup pembacaan `read_file` (`v0.5.32`) dan kesegaran resume deterministik (`v0.5.35`).
- Cap verifikasi akhir berbasis `exit_code` (`v0.5.33`), retry langkah model kosong (`v0.5.34`), cron, dan orchestrator.
