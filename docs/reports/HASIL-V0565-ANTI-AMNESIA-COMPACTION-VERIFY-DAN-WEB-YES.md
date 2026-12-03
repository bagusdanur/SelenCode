# Laporan Rilis SelenCode v0.5.65 — Adaptasi Hermes Anti-Amnesia Compaction, Guard Skrip Inspeksi Verifikasi, & Fix `selen web --yes`

- **Versi rilis:** `v0.5.65`
- **Jumlah butir:** 3
- **Pembagian kerja:** pengembang menyelesaikan 3 bug nyata yang tertangkap langsung saat pengujian live `selen web v0.5.64` pada sesi redesign KasKu (`f24a8ebc`) dengan **0 pemborosan token awal**: (1) adaptasi langsung prinsip Hermes `_keep_running_turn` pada `src/agent/context.rs` (`compact_messages_structured`, `compact_messages_with_llm`, & `format_structured_summary_deterministic`): pesan `Role::User` terakhir milik giliran aktif (non-sintetis) kini **wajib selalu dipertahankan verbatim** tepat sesudah `[RINGKASAN KONTEKS]` meski giliran berjalan sudah melampaui `KEEP_TAIL = 20` pesan sehingga model tidak pernah lagi mengalami amnesia prompt aktif di tengah sesi panjang, sekaligus mengubah ringkasan goal & keputusan deterministik agar menyimpan **4 butir terbaru** (bukan 4 terlama) dan mengabaikan pesan sintetis; (2) pada `src/agent/corrector.rs` (`is_ephemeral_inspection_script` & `VerificationTracker::observe_tool_at_step`), mengabaikan penulisan skrip inspeksi sementara (`_check-*`, `_verify*`, `_inspect*`, `_tmp*`, `tmp_*`, `temp_*`) agar status `LULUS` dari `npm run build` / `cargo test` sebelumnya tidak dicap salah `BELUM TERVERIFIKASI (BASI)`; (3) pada `src/web/server.rs`, `src/app/web_runner.rs`, & `src/main.rs`, meneruskan flag CLI `selen web --yes` sebagai `default_auto_approve` di `NativeWebExecutor` serta menerima alias JSON `"autoApprove": true` pada `POST /api/chat/stream`; dan menambahkan suite uji deterministik `tests/v0565_hermes_anti_amnesia_compaction_verify_and_web_yes.rs` (3 tes) beserta pagar `< 2.000` token awal; **seluruh sel pengukuran penerimaan live pada mesin produksi adalah pengukuran penerimaan oleh Muse**.

---

## Ringkasan Vonis Butir

- Butir 1 — LULUS: Adaptasi Hermes `_keep_running_turn` pada `compact_messages_structured` & `compact_messages_with_llm` mempertahankan pesan `Role::User` aktif secara verbatim melintasi batas `KEEP_TAIL = 20` serta menyimpan 4 goal terbaru di `format_structured_summary_deterministic`.
- Butir 2 — LULUS: `is_ephemeral_inspection_script` di `VerificationTracker` mencegah skrip inspeksi sementara (`_check-css.mjs`, dll.) membatalkan hasil verifikasi `LULUS`, dan `selen web --yes` + `"autoApprove": true` kini aktif penuh.
- Butir 3 — LULUS: Suite uji `tests/v0565_hermes_anti_amnesia_compaction_verify_and_web_yes.rs` (3 tes) dan seluruh suite regresi Linux & Windows x64 lulus penuh di CI dengan pagar `< 2.000` token awal tetap terjaga.

---

## Tabel Regresi

| Metrik | Sebelum (v0.5.64) | Sesudah (v0.5.65) | Status |
|---|---:|---:|---|
| Unit & integration test CI Linux (`cargo test`) | 96 suite lulus | 97 suite (seluruh tes lulus, 0 gagal) | LULUS |
| Unit & integration test CI Windows x64 (`cargo test`) | 86 suite lulus | 87 suite (seluruh tes lulus, 0 gagal) | LULUS |
| Suite uji v0.5.65 (`v0565_hermes_anti_amnesia_compaction_verify_and_web_yes`) | 0 tes | 3 tes (anti-amnesia prompt aktif saat compaction + 4 goal terbaru, guard skrip inspeksi sementara di `VerificationTracker`, & `autoApprove: true` Web UI + `< 2.000` token) | LULUS |
| Pagu estimasi token awal tugas ringan (`token_efficiency_progressive` + `v0.5.65`) | < 2.000 token | < 2.000 token (lulus, 0 regresi) | LULUS |
| Penerimaan live #1 — Sesi panjang KasKu (`325+` pesan) saat compaction tetap ingat prompt aktif Claymorphism sampai tuntas | Prompt Claymorphism terhapus di langkah ke-13 dan model mengerjakan bug lama | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Penerimaan live #2 — `selen web --yes` berjalan otomatis tanpa tersangkut approval & build lulus tidak dicap salah `BELUM TERVERIFIKASI` | Tersangkut approval + cap salah `BELUM TERVERIFIKASI` pasca `_check-css.mjs` | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |

- Tidak diukur — Penerimaan live #1 — Sesi panjang KasKu (`325+` pesan) saat compaction tetap ingat prompt aktif Claymorphism sampai tuntas: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0565_hermes_compaction_preserves_active_user_prompt_verbatim_and_keeps_latest_goals`).
- Tidak diukur — Penerimaan live #2 — `selen web --yes` berjalan otomatis tanpa tersangkut approval & build lulus tidak dicap salah `BELUM TERVERIFIKASI`: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0565_verification_tracker_ignores_ephemeral_inspection_scripts_after_green_build` & `v0565_web_chat_stream_accepts_auto_approve_boolean_and_lean_prompt_under_2000`).

---

## Tidak Diubah

- Hard circuit-breaker `LoopGuard`, guard builtin `env_facts`, dedup user re-send, hard read-block review, & fallback `edit_file` (`v0.5.64`), fix muat sesi awal Web UI & auto-clear todo selesai (`v0.5.63`), Live Todo Panel & `ask_user` Web UI serta imutabilitas cache ala Hermes (`v0.5.62`), dan fitur versi sebelumnya: dipertahankan utuh.
- Pagar agent utama A+B <= 5.000 token/panggilan, mode TUI, Plain REPL, `selen web`, dan Telegram Gateway: tetap utuh tanpa regresi.
