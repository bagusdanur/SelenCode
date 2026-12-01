# Laporan Rilis SelenCode v0.5.48 — Retensi Skill Aktif (Anti-Amnesia Skill), Disiplin Modularitas Antigravity, & Pemulihan Slow-Drop Proxy

- **Versi rilis:** `v0.5.48`
- **Jumlah butir:** 3
- **Pembagian kerja:** pengembang menyelaraskan pola retensi skill dan disiplin eksekusi SelenCode dengan Antigravity tanpa melanggar pagu token awal `< 2.000` maupun kontrak tes lama (`v0.5.9`–`v0.5.13`): (1) `SkillView` memuat utuh seluruh skill custom/domain pengguna & proyek hingga `CUSTOM_SKILL_FULL_MAX_CHARS` (`12.000` char) tanpa memangkas palet warna/font/tabel/contoh kode, dan `prune_old_skill_results_with_archive_protecting_turn` melindungi skill custom yang dimuat di giliran aktif (`i >= current_turn_start_idx`) agar TIDAK dihapus menjadi stub 2 baris setelah 1 tool call (mencegah "amnesia skill" sekaligus menjaga prompt cache prefiks tetap 100% utuh), (2) penyempurnaan disiplin eksekusi di `build_system_prompt` (`context.rs`) agar model mematuhi persis spesifikasi skill aktif & memecah skrip/generator kompleks (`>180` baris) menjadi modul kecil (`≤150` baris/panggilan), serta (3) deteksi pemulihan `empty_retry_slow_drop` (`loop.rs`) saat panggilan LLM kosong/terputus setelah jeda panjang (`>= 45` detik, `finish_reason` kosong akibat batas idle proxy/Cloudflare) untuk langsung memicu nudge pemecahan modul pada percobaan ulang pertama; **seluruh sel pengukuran penerimaan live pada mesin produksi adalah pengukuran penerimaan oleh Muse**.

---

## Ringkasan Vonis Butir

- Butir 1 — LULUS: Retensi penuh skill custom/domain pada giliran aktif (`src/tools/skill.rs`, `src/agent/context.rs`, `src/agent/loop.rs`) melindungi `SKILL.md` pengguna/proyek (≤12.000 char) agar tidak diringkas maupun dipangkas menjadi stub di tengah pengerjaan, sambil tetap mengarsipkan skill dari giliran lama dan mempertahankan kontrak ringkas skill metodologi bawaan (`systematic-debugging`, dll.).
- Butir 2 — LULUS: Disiplin eksekusi modular di `build_system_prompt` (`src/agent/context.rs`) dan pemulihan `empty_retry_slow_drop` (`src/agent/loop.rs`) mendorong pemecahan generator kompleks menjadi modul kecil (≤150 baris/panggilan) serta mencegah retry buta berulang saat proxy/stream terputus.
- Butir 3 — LULUS: Suite uji `tests/v0548_antigravity_skill_retention.rs` (2 tes komprehensif: retensi penuh `ppt-master-builder` melintasi 4 langkah giliran aktif + arsip bersih di giliran berikutnya, serta pagar prompt awal `< 2.000` token) lulus di CI Linux & Windows x64 tanpa menambah crate baru.

---

## Tabel Regresi

| Metrik | Sebelum (v0.5.47) | Sesudah (v0.5.48) | Status |
|---|---:|---:|---|
| Unit & integration test CI Linux (`cargo test`) | 80 suite (369 tes lulus) | 81 suite (371 tes lulus, 0 gagal) | LULUS |
| Unit & integration test CI Windows x64 (`cargo test`) | 70 suite lulus | 71 suite (lulus, 0 gagal) | LULUS |
| Suite uji retensi skill aktif & modularitas (`v0548_antigravity_skill_retention`) | 0 tes | 2 tes (skill custom utuh melintasi giliran aktif + arsip giliran lama + pagar `< 2.000` token) | LULUS |
| Pagu estimasi token awal tugas ringan (`token_efficiency_progressive` + `v0548`) | < 2.000 token | < 2.000 token (lulus, 0 regresi) | LULUS |
| Penerimaan live #1 — kepatuhan penuh skill `ppt-master-builder` (`LAYOUT_WIDE`, Georgia + Segoe UI, palet Ivory/Forest Green/Terracotta) & anti-timeout modul kecil | skill ter-prune setelah 1 tool call -> melenceng ke `Calibri`/`LAYOUT_16x9` | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Penerimaan live #2 — regresi agent utama A+B (≤ 5.000 token/panggilan), Resume E, dan Review 9.000 | lulus | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |

- Tidak diukur — Penerimaan live #1 — kepatuhan penuh skill `ppt-master-builder` (`LAYOUT_WIDE`, Georgia + Segoe UI, palet Ivory/Forest Green/Terracotta) & anti-timeout modul kecil: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0548_antigravity_skill_retention`).
- Tidak diukur — Penerimaan live #2 — regresi agent utama A+B (≤ 5.000 token/panggilan), Resume E, dan Review 9.000: pengukuran penerimaan oleh Muse (pagu token awal `< 2.000` token diverifikasi di CI via `token_efficiency_progressive` & `v0548_antigravity_skill_retention::main_agent_lean_prompt_cap_unchanged_v0548`).

---

## Tidak Diubah

- Fitur kirim & unduh berkas Web UI, modal izin scrollable sticky, dan ketahanan refresh (`v0.5.47`), hardening keamanan & batas output reasoning `32768` (`v0.5.46`), unggah berkas Web UI (`v0.5.45`), serta kontrak arsip dini `systematic-debugging` (`v0.5.9`–`v0.5.13`): dipertahankan utuh.
- Pagar agent utama A+B ≤ 5.000 token/panggilan, mode TUI, Plain REPL, dan Telegram Gateway: tetap utuh tanpa regresi.
