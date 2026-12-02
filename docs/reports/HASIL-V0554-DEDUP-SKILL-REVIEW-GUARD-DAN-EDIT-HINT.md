# Laporan Rilis SelenCode v0.5.54 — Dedup Skill Giliran Aktif, Auto-Toolset Pra-Call #1, Guard Review Latar, & Diagnostik `edit_file`

- **Versi rilis:** `v0.5.54`
- **Jumlah butir:** 3
- **Pembagian kerja:** pengembang menindaklanjuti 4 temuan lanjutan dari audit forensik database nyata Termux (`selen-termux.db`): (1) menambahkan dedup aktif untuk `skill_view` (termasuk panggilan ulang `full=true` maupun duplikat batch paralel) serta `read_file(".../skills/<nama>/SKILL.md")` pada `src/agent/loop.rs` selama isi skill masih hadir utuh pada giliran berjalan — menghilangkan pemuatan ulang `ppt-master-builder` 5x dan pembacaan `SKILL.md` 12x yang dulu memboroskan 18–25 ribu karakter konteks; (2) memperluas aktivasi otomatis `tg_files` di `src/tools/toolsets.rs` untuk frasa alami (`"Kirim kesini"`, `"kirim filenya dong"`, `"link downloadnya"`, `"send here"`) serta menambahkan `prompt_mentions_installed_skill` agar `skills_view` aktif sebelum Call #1 saat prompt menyebut nama skill terpasang — mencegah cache bust `activate_toolset` di tengah giliran (yang dulu menjatuhkan DeepSeek cache hit dari 99,5% menjadi 0%); dan (3) menambahkan penjaga `ReviewSkipReason::IncompleteTurn` pada `src/agent/review.rs` untuk langsung melewati Background Review (0 token LLM) pada giliran terpotong `OUTPUT_TRUNCATION_HEADER` atau `[Respons model kosong]`, menyisihkan headroom token Call #2 (~1.800–2.200 token di dalam `MAX_REVIEW_CALL_INPUT_TOKENS = 9.000`) agar review tidak lagi gagal `"pagu token per panggilan tercapai sebelum perubahan ditulis"`, serta memperkuat `find_closest_lines` di `src/tools/file.rs` dengan jangkar baris sekunder dan fallback irisan identifier unik agar galat `'old' tidak ditemukan` selalu mengembalikan cuplikan bernomor segar dari disk; **seluruh sel pengukuran penerimaan live pada mesin produksi adalah pengukuran penerimaan oleh Muse**.

---

## Ringkasan Vonis Butir

- Butir 1 — LULUS: Dedup `skill_view` & `read_file(".../SKILL.md")` dalam giliran aktif (`src/agent/loop.rs`, termasuk invalidasi otomatis bila berkas skill diedit) dan auto-aktivasi `tg_files` + `skills_view` sebelum Call #1 (`src/tools/toolsets.rs`) terbukti memangkas bacaan skill duplikat serta menjaga stabilitas prompt cache.
- Butir 2 — LULUS: Background Review kini langsung dilewati (0 token) pada giliran tidak tuntas (`ReviewSkipReason::IncompleteTurn`) dan menyisakan ruang napas Call #2 di bawah pagu 9.000 token/panggilan (`src/agent/review.rs`) sehingga aksi tulis `skill_edit`/`memory` tidak lagi terpental sebelum menulis.
- Butir 3 — LULUS: Diagnostik `'old' tidak ditemukan` pada `edit_file` (`src/tools/file.rs::find_closest_lines`) kini memiliki jangkar baris sekunder & fallback irisan token identifier unik, serta suite uji `tests/v0554_skill_dedup_toolsets_review_and_edit_hint.rs` (5 tes) lulus di CI Linux & Windows x64 dengan pagar `< 2.000` token tetap terjaga.

---

## Tabel Regresi

| Metrik | Sebelum (v0.5.53) | Sesudah (v0.5.54) | Status |
|---|---:|---:|---|
| Unit & integration test CI Linux (`cargo test`) | 86 suite (393 tes lulus) | 87 suite (398 tes lulus, 0 gagal) | LULUS |
| Unit & integration test CI Windows x64 (`cargo test`) | 76 suite lulus | 77 suite (lulus, 0 gagal) | LULUS |
| Suite uji v0.5.54 (`v0554_skill_dedup_toolsets_review_and_edit_hint`) | 0 tes | 5 tes (dedup `skill_view`/`SKILL.md`, auto-toolset `tg_files` & `skills_view`, `IncompleteTurn` + headroom Call #2 review, jangkar sekunder & identifier `find_closest_lines`, pagar `< 2.000` token) | LULUS |
| Pagu estimasi token awal tugas ringan (`token_efficiency_progressive` + `v0554`) | < 2.000 token | < 2.000 token (lulus, 0 regresi) | LULUS |
| Penerimaan live #1 — nol pemuatan ulang `SKILL.md` duplikat & cache hit tetap tinggi saat `"Kirim kesini"` pada sesi nyata Termux/Web UI | Skill dimuat 5–12x & cache jatuh 0% saat `"Kirim kesini"` | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Penerimaan live #2 — nol review gagal pagu token setelah giliran terpotong & pemulihan `edit_file` lebih cepat | 6/13 `review_runs` mentok pagu & 29% `edit_file` gagal | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |

- Tidak diukur — Penerimaan live #1 — nol pemuatan ulang `SKILL.md` duplikat & cache hit tetap tinggi saat `"Kirim kesini"` pada sesi nyata Termux/Web UI: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `active_turn_skill_dedup_blocks_duplicate_skill_view_and_skill_md_reads` & `auto_activate_tg_files_and_matching_skills_view_before_call_1`).
- Tidak diukur — Penerimaan live #2 — nol review gagal pagu token setelah giliran terpotong & pemulihan `edit_file` lebih cepat: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `background_review_skips_incomplete_turns_and_preserves_call2_headroom` & `edit_file_hint_recovers_with_secondary_anchor_and_identifier_overlap`).

---

## Tidak Diubah

- Pemulihan `length` 1x, lantai 32K model reasoning, Web UI slash commands `/` & kartu unduh tanpa emoji (`v0.5.53`), `shell_session` & `visual_preview` (`v0.5.52`), `/rewind` & `/fork` & Prompt Cache Boundary (`v0.5.51`), serta Reasoning Replay & Steering (`v0.5.50`): dipertahankan utuh.
- Pagar agent utama A+B ≤ 5.000 token/panggilan, mode TUI, Plain REPL, `selen web`, dan Telegram Gateway: tetap utuh tanpa regresi.
