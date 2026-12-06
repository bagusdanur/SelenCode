# Laporan Rilis SelenCode v0.5.69 — Perbaikan `selen web` Run Zombie (Z1) & Cancel Idempoten Tanpa Duplikasi Pesan (Z2)

- **Versi rilis:** `v0.5.69`
- **Jumlah butir:** 2
- **Pembagian kerja:** pengembang menyelesaikan kedua cacat yang ditemukan pada uji penerimaan `selen web` v0.5.68: (1) **Z1 — Run Zombie Mengunci Pemilih Model**: menghapus deadlock permanen kanal `mpsc::channel::<StreamEvent>` berkapasitas terbatas (5 lokasi di `src/agent/review.rs` & `src/agent/loop.rs` yang mengikat receiver tak terbaca `_rx`/`_rrx`/`_srx` sehingga `tx.send().await` di provider macet selamanya ketika model mengalirkan >32 chunk token), memisahkan `run_background_review` di `src/app/web_runner.rs` agar `WebStreamEvent::Done` dikirim segera setelah giliran utama tuntas (review berjalan benar-benar di latar lewat `tokio::spawn` dengan timeout keras 90 detik tanpa pernah menahan `/api/runs/active` atau mengunci pemilih model), serta memastikan `coord_handle` di `src/web/server.rs` langsung menutup run & memancarkan frame terminal saat `ev_rx` tertutup tanpa `Done`/`Error`; (2) **Z2 — Cancel Tidak Menggandakan Pesan Tuntas**: `handle_cancel` di `src/web/server.rs` kini memeriksa `s.finished` (selama masa tenggang 120 detik) dan `is_assistant_reply_already_persisted` terhadap SQLite (celah race antara `persist_message` dan `Done`) sehingga cancel pada run yang sudah selesai bersifat idempoten tanpa menulis pesan duplikat atau penanda `[Dibatalkan oleh pengguna]` palsu, sementara cancel pada run yang benar-benar masih berjalan tetap menyimpan parsial + penanda batal sesuai B2. Pengukuran penerimaan akhir di instans uji terisolasi (Playwright) sepenuhnya bagian Muse.

---

## Ringkasan Vonis Butir

- Butir 1 — LULUS: Z1 selesai — deadlock kanal `_rx` di `src/agent/review.rs` (3 lokasi) dan `src/agent/loop.rs` (2 lokasi) dihilangkan (`let (tx, _) = mpsc::channel(1)`), `NativeWebExecutor::run_chat` mengirim `WebStreamEvent::Done` segera sebelum menjalankan `run_background_review` di `tokio::spawn` berbatas waktu 90 detik, dan `coord_handle` langsung menutup siklus hidup run ketika `ev_rx` tertutup (`v0569_z1_background_review_many_stream_chunks_never_deadlocks`, `v0569_z1_early_exit_executor_closes_run_and_clears_active_runs`).
- Butir 2 — LULUS: Z2 selesai — `handle_cancel` mengabaikan penulisan DB saat `s.finished == true` maupun saat balasan asisten akhir sudah tersimpan di SQLite (`is_assistant_reply_already_persisted`), menjaga jumlah & isi pesan sesi tetap identik tanpa penanda batal palsu, sambil mempertahankan penyimpanan parsial B2 untuk cancel sah di tengah streaming (`v0569_z2_cancel_on_completed_run_never_duplicates_message_in_db`, `v0569_z2_cancel_after_db_persist_before_done_never_duplicates_message`, `v0569_z2_legitimate_mid_stream_cancel_still_persists_partial_with_marker`).

---

## Tabel Regresi

| Metrik | Sebelum (v0.5.68) | Sesudah (v0.5.69) | Status |
|---|---:|---:|---|
| Unit & integration test CI Linux (`cargo test`) | 100 suite lulus | 101 suite (seluruh tes lulus, 0 gagal) | LULUS |
| Unit & integration test CI Windows x64 (`cargo test`) | 90 suite lulus | 91 suite (seluruh tes lulus, 0 gagal) | LULUS |
| Suite uji v0.5.69 (`v0569_web_zombie_run_and_cancel_idempotency`) | 0 tes | 5 tes (Z1 review 150 chunk tanpa deadlock, Z1 early-exit executor, Z2 cancel pasca-Done, Z2 cancel celah race pasca-persist DB, Z2 cancel sah B2) | LULUS |
| Penerimaan live Z1 — giliran tool tuntas mengosongkan `/api/runs/active` <= +60s & pemilih model bebas (Playwright) | Run zombie ≥14 menit di `/api/runs/active`, pemilih model `disabled` | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Penerimaan live Z2 — cancel pada run tuntas tidak menggandakan pesan DB & cancel sah B2 tetap bekerja (Playwright) | Cancel menambah pesan asisten duplikat 86 char berpenanda batal palsu | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |

- Tidak diukur — Penerimaan live Z1 — giliran tool tuntas mengosongkan `/api/runs/active` <= +60s & pemilih model bebas (Playwright): pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0569_z1_background_review_many_stream_chunks_never_deadlocks` & `v0569_z1_early_exit_executor_closes_run_and_clears_active_runs`).
- Tidak diukur — Penerimaan live Z2 — cancel pada run tuntas tidak menggandakan pesan DB & cancel sah B2 tetap bekerja (Playwright): pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0569_z2_cancel_on_completed_run_never_duplicates_message_in_db`, `v0569_z2_cancel_after_db_persist_before_done_never_duplicates_message`, & `v0569_z2_legitimate_mid_stream_cancel_still_persists_partial_with_marker`).

---

## Tidak Diubah

- Seluruh 11 butir penerimaan v0.5.68 yang sudah LULUS (kontrak `/api/*` nol-404, halaman `/login` mandiri Moonlit, sesi server-side S1, rate limit S2, cookie `Secure` 7 hari S3, header keamanan S4, HTTP 413 S6, B1 Trace nol "Berjalan" yatim, B2/B2b Stop simpan parsial & sesi tidak terbelah, Selena Improvement inline): dipertahankan utuh tanpa regresi.
- Gateway Telegram produksi (`selencode-telegram.service`), mode TUI, Plain REPL, dan mekanisme reattach reload di tengah run: tidak diubah.
