# Laporan Rilis SelenCode v0.5.34 — Retry Otomatis Satu Kali untuk Langkah Model Kosong

- **Versi rilis:** `v0.5.34`
- **Jumlah butir:** 1
- **Pembagian kerja:** pengembang membangun, menjalankan `cargo test` & CI, menulis laporan, dan merilis; pengukuran penerimaan live sepenuhnya dilakukan oleh Muse.

---

## Ringkasan Vonis Butir

- Butir 1 — LULUS: Memasang retry otomatis tepat satu kali (`MAX_EMPTY_REPLY_RETRIES = 1`) di dalam inner API recovery loop agent (`src/agent/loop.rs:1441-1616`) untuk penyelesaian model kosong murni nol-konten (`is_empty_zero_content_reply`: tanpa teks, tanpa panggilan tool, dan bukan terpotong `finish_reason=length`/`max_tokens`) dengan konteks identik tanpa mencemari riwayat percakapan, mempertahankan cap `[Respons model kosong]` persis seperti semula bila retry kedua tetap kosong, mencatat kedua percobaan secara jujur di `usage` + `call_token_metrics` serta jejak `UiEvent::Info`/stderr/`audit.jsonl`, dan diverifikasi oleh 4 tes integrasi termasuk mock HTTP OpenAI-compatible nyata (`tests/v0534_empty_reply_retry.rs`).

---

## Rincian Teknis

### 1. Titik Pasang Retry di Loop Agent (`file:baris`)
- **`src/agent/loop.rs:156-168`:** mendefinisikan `EMPTY_REPLY_RETRY_NOTE_PREFIX`, `MAX_EMPTY_REPLY_RETRIES = 1`, dan predikat `is_empty_zero_content_reply(reply)` yang hanya bernilai `true` ketika `reply.tool_calls.is_empty() && reply.text.trim().is_empty() && !is_output_length_truncated(reply.finish_reason.as_deref())`.
- **`src/agent/loop.rs:1441-1616`:** di dalam `run_turn_inner` pada inner loop pemulihan panggilan API (sejajar langsung dengan pemulihan `StreamStaleOrDrop`, `ContextOverflow`, dan `TransientServerOrRateLimit` sehingga berlaku seragam untuk semua provider dan semua permukaan: CLI, TUI, Plain REPL, headless, dan Telegram):
  - Counter `empty_reply_retries: usize = 0` diinisialisasi per langkah (`step`).
  - Saat `Ok(r)` memenuhi `is_empty_zero_content_reply(&r) && empty_reply_retries < MAX_EMPTY_REPLY_RETRIES`, `empty_reply_retries` dinaikkan ke `1`, akuntansi + jejak dicatat, lalu `continue` mengulang langkah yang sama dengan `snapshot` identik.
  - Pada percobaan kedua, `empty_reply_retries == 1 == MAX_EMPTY_REPLY_RETRIES`, sehingga tidak ada retry kedua; bila tetap kosong, eksekusi keluar dari inner loop menuju penutup `[Respons model kosong]` yang sudah ada di **`src/agent/loop.rs:1787-1855`** tanpa mengubah teks maupun bentuk cap.
- **`src/agent/loop.rs:1494`:** syarat pengiriman `UiEvent::ContextInfo` / `UiEvent::Step` dijaga `api_retry_count == 0 && overflow_compactions == 0 && empty_reply_retries == 0` agar indikator langkah tidak terduplikasi.
- **`src/app/telegram_runner.rs:2199-2201`:** meneruskan `UiEvent::Info` berawalan `✦ Respons model kosong` ke stderr/log gateway (`[telegram] chat=<id> ...`).

### 2. Bentuk Jejak Pencatatan & Akuntansi Jujur
1. **Log / Info pemulihan:** `✦ Respons model kosong (langkah <N>) — mencoba ulang otomatis (1/1)…` — dikirim via `UiEvent::Info` di TUI, dicetak `[selen] ...` ke stderr di CLI/headless, dan `[telegram] chat=<id> ...` ke stderr/journald di gateway Telegram.
2. **Audit terstruktur (`audit.jsonl`):** `ctx.sandbox.record_audit("empty_reply_retry", "session=<sid> step=<N>", true, "attempt=1/1 model=<model>")`.
3. **Akuntansi SQLite:** percobaan pertama yang kosong tetap dicatat lewat `persist_usage_kind` (bila provider melaporkan `Usage`, ikut dijumlahkan ke `turn_usage`) dan `store.record_call_token_metric` (sehingga 2 panggilan pada langkah yang di-retry menghasilkan tepat 2 baris pada `call_token_metrics`).

### 3. Penalaran Tanpa Efek Samping Ganda
- Penyelesaian kosong nol-konten secara definisi tidak memiliki `tool_calls` (`reply.tool_calls.is_empty()`) maupun teks (`reply.text.trim().is_empty()`), sehingga pada percobaan pertama **tidak ada tool yang dieksekusi**, tidak ada berkas yang dimodifikasi, dan tidak ada pesan assistant atau pesan pengguna palsu yang ditulis ke `messages` atau DB.
- Retry dilakukan memakai `continue` di dalam inner API loop untuk langkah `step` yang aktif saja (`for step in 0usize.. { let (reply, breakdown) = loop { ... }; ... }`), sehingga langkah-langkah sebelumnya (`0..step`) beserta seluruh aksi tool yang telah dijalankan sebelumnya tidak pernah diulang.
- Generasi terpotong (`finish_reason=length`/`max_tokens`) tidak memenuhi `is_empty_zero_content_reply`, sehingga tetap ditangani oleh penutup terpotong tanpa retry; kegagalan HTTP/provider tetap lewat jalur fallback yang sudah ada.

---

## Tabel Regresi

| Metrik | Sebelum (v0.5.33) | Sesudah (v0.5.34) | Status |
|---|---:|---:|---|
| Unit & integration test CI Linux (`cargo test`) | 66 suite (305 tes lulus) | 67 suite (309 tes lulus, 0 gagal) | LULUS |
| Unit & integration test CI Windows x64 (`cargo test`) | 56 suite lulus | 57 suite (lulus, 0 gagal) | LULUS |
| Uji integrasi khusus v0.5.34 (`v0534_empty_reply_retry`) | 0 tes | 4 tes (4 lulus, 0 gagal; mencakup mock HTTP OpenAI-compatible) | LULUS |
| Penerimaan mock OpenAI-compatible (kosong→normal & selalu kosong = 2 req) | 0 retry (langsung cap di req #1) | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Regresi A+B & Resume E live (≤ 5.000 token/panggilan, penutup tunggal) | baseline v0.5.33 | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |

- Tidak diukur — Penerimaan mock OpenAI-compatible (kosong→normal & selalu kosong = 2 req): pengukuran penerimaan oleh Muse (sesuai pembagian kerja rilis, uji penerimaan live dijalankan oleh Muse).
- Tidak diukur — Regresi A+B & Resume E live (≤ 5.000 token/panggilan, penutup tunggal): pengukuran penerimaan oleh Muse.

---

## Tidak Diubah

- Rilis `v0.5.33` (kesegaran resume + cap verifikasi akhir) tetap terpisah dan tidak dicampur.
- Jalur generasi terpotong (`finish_reason=length`/`max_tokens`), jalur fallback HTTP/provider, teks & format cap `[Respons model kosong]`, sistem review, dedup pembacaan `read_file`, validasi cron, dan orchestrator tidak diubah.
