# Laporan Rilis SelenCode v0.5.82 — Pemulihan Otomatis `selen web` saat `network error` / SSE Terputus

- **Versi target:** `v0.5.82`
- **Jumlah butir:** 2

## Ringkasan Vonis

- Butir 1 — LULUS: Memperbaiki `bt()`, `Ye()`, dan `Qr()` pada bundle WebUI (`assets/webui-spa.bin` via `scripts/pack_webui_reconnect.py`, lulus `node --check`) agar gangguan jaringan (`network error` / `Load failed`) maupun penutupan SSE dini oleh proxy otomatis menyambung ulang ke `/api/runs/:id/stream` (8 percobaan dengan backoff + tanggap event `online`), melakukan hidrasi sesi dari `/api/sessions/:id` bila run sudah selesai, serta mempertahankan teks parsial & daftar tool bila server benar-benar tak terjangkau.
- Butir 2 — LULUS: Memperbesar kapasitas kanal siaran SSE `ActiveRun` di `src/web/server.rs` dari `256` menjadi `2048` frame agar koneksi lambat/seluler tidak menjatuhkan potongan delta beruntun, diverifikasi uji putus-TCP-tengah-stream dan reattach pasca-selesai di `tests/v0582_webui_sse_reconnect.rs`.

## Detail Perubahan

### 1. Perbaikan 1 — Auto-Reattach & Hidrasi Sesi WebUI (`scripts/pack_webui_reconnect.py`, `assets/webui-spa.bin`)
- Menambahkan `__selenRecoverStream` dan `__selenHydrateSession` di `/_app/immutable/nodes/2.CsDuP7Aq.js`.
- Saat `fetch("/api/chat/stream")` atau pembacaan stream `ut()` melempar galat jaringan (bukan `AbortError` dari tombol Stop dan bukan HTTP 4xx/5xx) atau stream berakhir dini sebelum event `done`: UI **tidak lagi langsung mematikan `isRunning`** maupun menghapus bubble live; sebaliknya UI menampilkan status menyambung ulang dan menyambung ke `/api/runs/:runId/stream` (atau mencari run aktif di `/api/runs/active`).
- Saat `run_start` (`p.reattached`) diterima, buffer live (`ie`/`he`/`W`) di-reset tepat sebelum replay penuh dari server tiba sehingga tidak terjadi duplikasi teks maupun kedipan layar kosong; pengecekan prompt user memakai `startsWith` agar prompt >240 karakter tidak terduplikasi.
- Jika seluruh percobaan gagal namun sesi tersimpan di SQLite, `__selenHydrateSession` memuat hasil akhir dari `/api/sessions/:id`; jika server benar-benar tidak dapat dijangkau, teks parsial & tool timeline yang sempat masuk tetap disimpan ke daftar pesan.

### 2. Perbaikan 2 — Kapasitas Kanal Siaran SSE & Uji Putus TCP Nyata (`src/web/server.rs`, `tests/v0582_webui_sse_reconnect.rs`)
- Meningkatkan `broadcast::channel::<BroadcastFrame>(256)` → `2048` di `handle_chat_stream`.
- Menambahkan uji integrasi TCP drop nyata (`v0582_mid_stream_tcp_drop_recovers_full_answer_on_reattach_and_post_done`) yang memutus koneksi di tengah streaming dan memverifikasi reattach baik saat run berjalan maupun sesudah selesai.

## Tabel Regresi

| Metrik / Pemeriksaan | Sebelum (v0.5.81) | Sesudah (v0.5.82) | Status |
|---|---|---|---|
| Percobaan auto-reattach otomatis di `bt()` saat `network error` | 0 percobaan (langsung wipe bubble) | 8 percobaan backoff + event `online` + hidrasi SQLite | LULUS |
| Retensi jawaban/proses saat retry habis | 0% (bubble lenyap) | 100% teks parsial & tool timeline dipertahankan | LULUS |
| Kapasitas buffer siaran SSE per run (`BroadcastFrame`) | 256 frame | 2048 frame | LULUS |
| Uji integrasi putus TCP & asset SPA (`v0582_webui_sse_reconnect`) | 0 tes | 2 tes lulus + `node --check` lulus | LULUS |

## Tidak Diubah

- Protokol autentikasi WebUI (`SELEN_WEBUI_TOKEN`, CSRF origin, rate limit login), approval per-kelas + fail-closed timeout 300 detik (`v0.5.80`), Panel Perubahan Berkas + pulihkan (`v0.5.77`), dan seluruh perilaku CLI/Telegram tetap utuh.
