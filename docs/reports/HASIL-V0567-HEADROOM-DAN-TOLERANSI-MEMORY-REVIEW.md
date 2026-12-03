# Laporan Rilis SelenCode v0.5.67 — Optimasi Headroom Fork Review & Toleransi Memory Selena Improvement

- **Versi rilis:** `v0.5.67`
- **Jumlah butir:** 3
- **Pembagian kerja:** dari verifikasi live **`v0.5.66`** pada sesi `f24a8ebc` (`ds/deepseek-v4.1-flash`), background review terbukti sudah terbuka pasca-compaction dan memakai model sesi aktif (`review_runs #36–#38`), namun model membakar pagu `27.000` token dalam 3 panggilan sebelum sempat menulis perubahan; pengembang lalu menutup celah terakhir tersebut pada `src/agent/review.rs`: (1) menaikkan headroom Call #1 menjadi `3.000` token saat `raw_available >= 6.500` agar Call #1 lebih ramping (`~5.400` estimasi / `~6.000` aktual) dan cukup untuk 4 langkah dalam pagu `27.000`, serta menegaskan di footer prompt user bahwa indeks skill & isi memory di atas sudah lengkap (menghindari panggilan ganda `skills_list`/`memory(view)` tanpa memutasi `FROZEN_REVIEW_SYSTEM_PROMPT`); (2) memotong bersih entri `memory(add/replace)` yang melebihi 320 karakter di batas kata via `clamp_review_memory_entry` serta mendukung alias aksi natural (`save`/`write`/`append` dan `new`/`update`); dan (3) menambahkan suite uji deterministik `tests/v0567_review_headroom_and_memory_clamp.rs`.

---

## Ringkasan Vonis Butir

- Butir 1 — LULUS: Headroom Call #1 `3.000` token (`src/agent/review.rs`) dan instruksi anti-ulang `skills_list`/`memory(view)` di footer prompt menjaga Call #1 ramping sementara `FROZEN_REVIEW_SYSTEM_PROMPT` tetap utuh.
- Butir 2 — LULUS: `clamp_review_memory_entry` memangkas catatan memory `> 320` karakter di batas kata dan menerima alias aksi natural (`save`/`write`/`append`/`new`/`update`) tanpa gagal di langkah terakhir.
- Butir 3 — LULUS: Suite uji `tests/v0567_review_headroom_and_memory_clamp.rs` beserta seluruh regresi CI Linux & Windows x64 lulus penuh (0 gagal).

---

## Tabel Regresi

| Metrik | Sebelum (v0.5.66) | Sesudah (v0.5.67) | Status |
|---|---:|---:|---|
| Unit & integration test CI Linux (`cargo test`) | 98 suite lulus | 99 suite (seluruh tes lulus, 0 gagal) | LULUS |
| Unit & integration test CI Windows x64 (`cargo test`) | 88 suite lulus | 89 suite (seluruh tes lulus, 0 gagal) | LULUS |
| Suite uji v0.5.67 (`v0567_review_headroom_and_memory_clamp`) | 0 tes | 1 tes (`memory(save)` >320 char dipangkas bersih & footer prompt + `FROZEN_REVIEW_SYSTEM_PROMPT` utuh) | LULUS |
| Penerimaan live #1 — `💾 Selena improvement:` live di Web UI pada sesi pasca-compaction `f24a8ebc` | Mentok `pagu token total` di Call #3 (`27.295` token) | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |

- Tidak diukur — Penerimaan live #1 — `💾 Selena improvement:` live di Web UI pada sesi pasca-compaction `f24a8ebc`: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `review_memory_save_alias_and_long_entry_clamp_commit_cleanly`).

---

## Tidak Diubah

- Perbaikan `v0.5.66` (`make_review_provider` hormati model sesi aktif, penyesuaian watermark `covered_msg_count` di `replace_session_messages`, fallback pasca-compaction, diagnostik `provider_error`), adaptasi Hermes `_keep_running_turn` (`v0.5.65`), `LoopGuard` (`v0.5.64`), dan auto-clear todo (`v0.5.63`): dipertahankan utuh.
- Pagar pagu token review `<= 9.000` per panggilan & `<= 27.000` per event, imutabilitas `FROZEN_REVIEW_SYSTEM_PROMPT`, mode TUI, Plain REPL, `selen web`, dan Telegram Gateway: tetap utuh tanpa regresi.
