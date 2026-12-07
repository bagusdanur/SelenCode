# HASIL — SelenCode v0.5.78 (Paket "Bereskan Semua": Perbaikan Kecil CLI/Resume, Gerbang Skill Frontend 3/3, Standar Verifikasi UI Anti Klik Buta, Kecepatan Run & Poles Desain <= 2 Screenshot)

- **Versi target:** `v0.5.78`
- **Jumlah butir:** 10
- **Pembagian kerja (2026-11-27):** Pengembang menyelesaikan Analisis Fase 0 untuk keempat pekerjaan dalam paket (`TES-PENERIMAAN-V0577.md`, `TES-PENERIMAAN-V0575.md`, `TES-LIVE-WARUNGKU-SKILL.md` run b/c), mengimplementasikan seluruh perbaikan secara berurutan (1 → 2 → 3 → 4), menjalankan `cargo test` penuh via CI (Linux + Windows), merilis `v0.5.78`, dan menandai seluruh kriteria penerimaan live sebagai **pengukuran penerimaan oleh Muse** (biaya dilaporkan per tugas tanpa vonis pagu).

## Bab 1 — Analisis Fase 0 (Temuan Akar Masalah dari Bukti Kode & Penerimaan)

### 1. Paket Perbaikan Kecil (`TES-PENERIMAAN-V0577.md`)
- **`/undo` CLI gagal menghidupkan `lama.txt` terhapus lewat shell:** `Session::handle_undo` (`src/app/commands.rs:614`) sebelumnya memprioritaskan `UndoStack` (RAM) dan fallback `file_checkpoints` yang hanya merekam `write_file`/`edit_file`/`lsp_rename` — bukan tabel `run_changes`/`run_change_files` yang sudah dipakai Panel Web (`PreRunSnapshot` menangkap mutasi shell termasuk `rm`/`del`).
- **`selen run` selalu membuka sesi baru:** `src/main.rs:35` menanam `resume = false` secara keras pada `Commands::Run`, meskipun flag `--new` sudah ada di CLI.
- **Angka jendela Nemotron loncat `131.072` vs `128.000`:** `infer_model_context_limit("...nemotron...")` mengembalikan `131_072` (128 KiB), tetapi sebagian router `/models` mengembalikan pembulatan desimal `128000` ke tabel cache SQLite, sementara `web_runner.rs` tidak membaca cache dan `doctor.rs` tidak menampilkan jendela konteks dari penurun yang sama.

### 2. Pemicu Skill Frontend 2/3 → 3/3 (`TES-PENERIMAAN-V0575.md`)
- **Pembedahan bukti Barbershop CLI vs Kopi Senja & Kelas Debug:** `classify_required_skill_for_turn_raw` (`src/agent/loop.rs:896–1061`) hanya memiliki gerbang deterministik (`source='gate'`) untuk `test-driven-development` dan `systematic-debugging` (sehingga debug selalu 100% termuat). Kelas desain UI (`frontend-design`) belum memiliki gerbang sama sekali dan bergantung 100% pada inisiatif persuasif model membaca `<available_skills>` — pada Nemotron, 2/3 kali model memanggil `skill_view` terlebih dahulu, tetapi pada prompt singkat CLI barbershop model langsung memanggil `write_file`.
- **Pilihan mekanisme:** menambahkan **gerbang deterministik kelas desain UI** (`frontend-design` di `classify_required_skill_for_turn_raw` + `is_frontend_ui_prompt`) mengikuti pola gerbang debug yang terbukti andal. Bila model sudah memanggil `skill_view("frontend-design")` secara mandiri (`source='skill_view'`), gerbang tidak menembak ganda; bila model melompat langsung ke `write_file`/`edit_file`, gerbang menahan langkah tulis dan menyajikan `frontend-design` secara **verbatim** (`source='gate'` di `skill_usage_events`), sambil menjaga **0 pemuatan** pada skrip non-UI (Skenario A/E) dan penolakan eksplisit pengguna.

### 3. Standar Verifikasi UI Anti Klik Buta (`TES-LIVE-WARUNGKU-SKILL.md` run b vs run c)
- **Akar masalah struktural di harness:** aksi `"click"` di `src/tools/browser.rs:818` memanggil `el.click()` lewat `eval_js` (menembus `display:none`, `visibility:hidden`, dan elemen penutup), dan `VerificationTracker::observe_tool_at_step` (`src/agent/corrector.rs:2261–2289`) langsung memberi status `passed: true` pada aspek `RuntimeWeb` untuk **setiap** keluaran `browser_exec` tanpa error — sehingga 88 klik JS buta pada run (b) Nemotron mendapat cap `LULUS` palsu.

### 4. Kecepatan Run + Poles Desain (`TES-LIVE-WARUNGKU-DEEPSEEK.md`)
- **Akar masalah 105 approval:** `ApprovalPolicy` sebelumnya hanya mengenal kategori mentah per nama tool dan `web/server.rs` tidak mengelompokkan kelas aman (`WorkspaceWrite`, `WorkspaceTestCmd`, `BrowserVerify`, `WorkspaceShell`) terpisah dari kelas destruktif/eksternal (`DestructiveOrExternal`).
- **Akar masalah 141 panggilan untuk satu berkas:** (a) `build_system_prompt` (`src/agent/context.rs:25`) masih memuat aturan lama `Skrip kompleks (>180 baris): pecah jadi modul kecil (≤150 baris/panggilan)` yang memaksa model memecah berkas besar menjadi puluhan edit mikro, dan (b) `max_output_tokens` awal tetap terkunci di `16_384` walau model aktif (DeepSeek/Gemini/Claude/Nemotron) mampu `32k–64k`.

---

## Ringkasan Vonis Per Butir

- Butir 1 — LULUS: `/undo` CLI (`Session::handle_undo` di `src/app/commands.rs`, `Store::latest_unrestored_run_changes` di `src/store.rs`) kini memakai satu sumber kebenaran `run_changes`/`run_change_files` yang identik dengan Panel Web, memulihkan berkas diubah, menghapus berkas baru (+ direktori kosong), dan menghidupkan kembali berkas terhapus lewat shell secara byte-identik.
- Butir 2 — LULUS: `selen run` (`src/main.rs`) kini melanjutkan sesi terakhir di folder kerja secara bawaan (`!cli.new`) dengan pesan pemberitahuan jelas (`Melanjutkan sesi: ... (gunakan selen run --new untuk sesi segar)`), sambil menjaga `selen run --new` dan `selen resume` utuh.
- Butir 3 — LULUS: Sumber tunggal `resolve_effective_context_limit` (`src/agent/context.rs`) dipakai bersama oleh `Session::build`, `Session::resolve_context_limit`, `web_runner.rs`, `telegram_ui.rs`, dan `doctor.rs` (menormalisasi drift router `128.000 ↔ 131.072`), sehingga banner resume, doctor, dan hitungan tekanan selalu menampilkan angka identik (`131,072` untuk Nemotron).
- Butir 4 — LULUS: Gerbang kelas desain `frontend-design` (`classify_required_skill_for_turn_raw` + `is_frontend_ui_prompt` di `src/agent/loop.rs`) menyajikan isi skill verbatim (`source='gate'`) saat model melompat langsung ke penulisan berkas UI, mencapai konsistensi 3/3 pada tugas frontend sambil menjaga 0 pemuatan untuk tugas non-UI (Skenario A/E) dan tidak memundurkan gerbang debug.
- Butir 5 — LULUS: Alat pemeriksaan jangkauan UI nyata ditambahkan di `browser_exec` (`src/tools/browser.rs`): `op: "check_reachability"`, `op: "tap"`, dan `op: "verify_flow"` (1 panggilan batch penuh dengan preset `viewport: "mobile"|"desktop"`) memeriksa keberadaan DOM, keterlihatan penuh (`display`, `visibility`, `opacity`, rantai induk, `getBoundingClientRect`), bebas tutupan lewat `document.elementFromPoint(cx, cy)`, dan mengirim ketukan koordinat nyata lewat CDP `Input.dispatchMouseEvent`.
- Butir 6 — LULUS: Gerbang verifikasi UI (`VerificationTracker` di `src/agent/corrector.rs` & dorongan 1x di `src/agent/loop.rs`) menolak bukti klik JS buta (`[BLIND_JS_CLICK]` / `el.click()` tanpa bukti jangkauan nyata): menandai verifikasi `BELUM TERVERIFIKASI` (`VerifyFailureClass::UiReachabilityUnverified` = `belum-terverifikasi-jangkauan-ui`) beserta alasan spesifik, bukan `LULUS`, sambil menjaga standar tugas non-UI tetap utuh.
- Butir 7 — LULUS: Approval berkelas & per-run (`ApprovalClass`, `classify_approval`, `ApprovalPolicy::grant_class` / `grant_all_safe_for_run` / `revoke_run_grants` di `src/security.rs`, diselaraskan di `src/web/server.rs`) memungkinkan izin menyeluruh per kelas aman atau semua kelas aman selama run (tercatat di `grant_audit_log` & dapat dicabut), sementara `DestructiveOrExternal` (`rm -rf`, `git push --force`, `../`, `.env`, dll.) selalu tetap meminta persetujuan eksplisit.
- Butir 8 — LULUS: Pengurangan putaran penulisan berkas besar: `recommended_initial_max_output_tokens` (`src/agent/context.rs`, `src/app/mod.rs`) menaikkan batas output awal ke `32_768` bagi model berkapasitas besar (DeepSeek, Gemini, Claude, Nemotron, Qwen3, GPT-5/o3/o4) dengan tangga boost `v0.5.71` (`-> 65_536`) tetap utuh, dan aturan lama pemecahan mikro `≤150 baris/panggilan` diganti arahan penulisan berkas besar yang kohesif.
- Butir 9 — LULUS: Tinjau visual terbatas untuk tugas frontend (`MAX_VISUAL_REVIEW_SCREENSHOTS = 2` di `src/tools/browser.rs`, dihitung per giliran via `Ctx::visual_review_screenshots` dengan dukungan `viewport: "mobile"` `390×844`): keras dibatasi maksimal 2 tangkapan layar per giliran untuk memoles cacat visual tanpa lingkar panjang ala Hermes, dan boleh dilewati dengan alasan tercatat bila tanpa browser.
- Butir 10 — LULUS: Suite uji integrasi `tests/v0578_bereskan_semua.rs` (4/4 lulus) memverifikasi seluruh kontrak keempat brief, dan seluruh suite regresi lama tetap hijau 100%.

## Tabel Regresi

| Metrik | Sebelum (v0.5.77) | Sesudah (v0.5.78) | Status |
|---|---|---|---|
| Test integrasi baru `v0578_bereskan_semua` lolos | 0 | 4 | LULUS |
| Sumber tunggal `/undo` CLI & panel web (`run_changes` termasuk hapus shell) | 0 | 1 | LULUS |
| `selen run` melanjutkan sesi terakhir folder kerja secara bawaan | 0 | 1 | LULUS |
| Konsistensi jendela konteks Nemotron di banner, sesi, & doctor (tok) | 128000 | 131072 | LULUS |
| Pemicu deterministik `frontend-design` pada 3 kelas tugas UI (unit/simulasi) | 0 | 3 | LULUS |
| Aksi jangkauan nyata `browser_exec` (`check_reachability`/`tap`/`verify_flow`) | 0 | 3 | LULUS |
| Penolakan klik JS buta sebagai `BELUM TERVERIFIKASI` (bukan `LULUS`) | 0 | 1 | LULUS |
| Batas awal `max_output_tokens` untuk `ds/deepseek-flash` & Nemotron (tok) | 16384 | 32768 | LULUS |
| Batas keras tangkapan layar tinjau visual per giliran (`MAX_VISUAL_REVIEW_SCREENSHOTS`) | 0 | 2 | LULUS |
| Penerimaan live 1 — Brief 1: B4 `/undo` CLI byte-identik + 2x `selen run` sesi sama + banner & doctor Nemotron identik | Tidak diukur | Tidak diukur | BELUM_DIUKUR |
| Penerimaan live 2 — Brief 2: `frontend-design` termuat 3/3 (2 CLI + 1 Web, Nemotron), Skenario A = 0, debug tetap termuat | Tidak diukur | Tidak diukur | BELUM_DIUKUR |
| Penerimaan live 3 — Brief 3: Uji jebakan klik JS buta berujung `belum terverifikasi` + UI benar berujung `LULUS` cocok uji ketuk Muse | Tidak diukur | Tidak diukur | BELUM_DIUKUR |
| Penerimaan live 4 — Brief 4: PRD WarungKu (`ds/deepseek-flash`): mutu 50/50, approval <= 9, waktu & panggilan turun berarti, tinjau visual <= 2 screenshot | Tidak diukur | Tidak diukur | BELUM_DIUKUR |

- Tidak diukur — Penerimaan live 1 — Brief 1: B4 `/undo` CLI byte-identik + 2x `selen run` sesi sama + banner & doctor Nemotron identik: pengukuran penerimaan oleh Muse (pembagian kerja 2026-11-27).
- Tidak diukur — Penerimaan live 2 — Brief 2: `frontend-design` termuat 3/3 (2 CLI + 1 Web, Nemotron), Skenario A = 0, debug tetap termuat: pengukuran penerimaan oleh Muse (pembagian kerja 2026-11-27).
- Tidak diukur — Penerimaan live 3 — Brief 3: Uji jebakan klik JS buta berujung `belum terverifikasi` + UI benar berujung `LULUS` cocok uji ketuk Muse: pengukuran penerimaan oleh Muse (pembagian kerja 2026-11-27).
- Tidak diukur — Penerimaan live 4 — Brief 4: PRD WarungKu (`ds/deepseek-flash`): mutu 50/50, approval <= 9, waktu & panggilan turun berarti, tinjau visual <= 2 screenshot: pengukuran penerimaan oleh Muse (pembagian kerja 2026-11-27).

## Tidak Diubah
- Panel Perubahan Berkas Web (`assets/webui-spa.bin`, `run_changes`, `diff`, `restore`) dari `v0.5.77` tetap utuh.
- Ekonomi konteks berbasis tekanan ala Hermes & pelaporan pemakaian token (`v0.5.76`) tidak diubah.
- Pengiriman isi skill verbatim penuh & indeks 60-char (`v0.5.75`) tidak diubah.
- Perilaku `selen resume`, gerbang verifikasi tugas non-UI, dan blokir keras perintah terlarang (`is_forbidden_command`) tetap utuh.
