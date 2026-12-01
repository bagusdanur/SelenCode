# Laporan Rilis SelenCode v0.5.50 — Reasoning Replay, Mid-Turn Steering, Kontrol `/think`, & Hardening Web UI

- **Versi rilis:** `v0.5.50`
- **Jumlah butir:** 3
- **Pembagian kerja:** pengembang mengimplementasikan Tahap 1 paket paritas Hermes/DeepSeek Harness & hardening Web UI: (1) Reasoning/Thinking Replay (`Block::Reasoning` & `StreamEvent::Reasoning` di `src/providers/`, `messages_to_openai` yang meneruskan `reasoning_content` + `extra_content.google.thought_signature` hanya di giliran aktif dan memangkasnya otomatis pada giliran lama, dukungan Anthropic `thinking` bertanda tangan, serta kontrol `reasoning_effort` lewat `[agent].reasoning_effort`, perintah `/think [auto|low|medium|high|off]`, dan pill `Think` di Web UI), (2) Mid-Turn Steering (`Ctx.steer_rx` + `POST /api/runs/:runId/steer` + SSE `steer_queued` + penyuntikan `[Koreksi Pengguna di Tengah Proses]` tanpa membatalkan giliran atau menggeser jangkar `reanchor_current_turn_user_idx` maupun memecah prompt cache, ditambah komposer Web UI yang tetap aktif menerima koreksi saat streaming), dan (3) Hardening `selen web` berupa rate limiting brute-force login per-IP (`LoginRateLimiter`: maks 8 gagal/60 dtk → `429 Too Many Requests` + `Retry-After`) serta eviksi FIFO deterministik (`DownloadRegistry`) pada registri berkas unduhan; **seluruh sel pengukuran penerimaan live pada mesin produksi adalah pengukuran penerimaan oleh Muse**.

---

## Ringkasan Vonis Butir

- Butir 1 — LULUS: Reasoning/Thinking Replay (`Block::Reasoning`, `StreamEvent::Reasoning`, `messages_to_openai` aktif-saja, Anthropic `thinking` bertanda tangan) dan kontrol `reasoning_effort` (`config.toml`, `/think`, Web UI `Think` pill) terpasang utuh tanpa memutus 223 literal tes `AssistantReply`.
- Butir 2 — LULUS: Mid-Turn Steering end-to-end (`Ctx.steer_rx`, `src/agent/loop.rs`, `POST /api/runs/:runId/steer`, SSE `steer_queued`, dan komposer Web UI non-blocking yang dikemas ulang ke `assets/webui-spa.bin`) menyuntikkan koreksi pengguna di tengah eksekusi tool tanpa membatalkan run dan tanpa menggeser jangkar giliran aktif.
- Butir 3 — LULUS: Hardening Web UI (`LoginRateLimiter` 8 kegagalan/60 dtk per IP → `429` + `Retry-After` dengan perlindungan anti-spoofing `X-Forwarded-For` non-loopback, serta `DownloadRegistry` FIFO 200 entri) dan suite uji `tests/v0550_reasoning_steering_login_ratelimit.rs` (5 tes integrasi + 2 unit test `server.rs`) lulus di CI Linux & Windows x64 dengan pagar prompt awal `< 2.000` token tetap terjaga.

---

## Tabel Regresi

| Metrik | Sebelum (v0.5.49) | Sesudah (v0.5.50) | Status |
|---|---:|---:|---|
| Unit & integration test CI Linux (`cargo test`) | 82 suite (374 tes lulus) | 83 suite (381 tes lulus, 0 gagal) | LULUS |
| Unit & integration test CI Windows x64 (`cargo test`) | 72 suite lulus | 73 suite (lulus, 0 gagal) | LULUS |
| Suite uji v0.5.50 (`v0550_reasoning_steering_login_ratelimit`) | 0 tes | 5 tes integrasi + 2 unit test (reasoning replay, mid-turn steering, endpoint `/steer`, login 429 rate-limit, FIFO download, `/think`, pagar `< 2.000` token) | LULUS |
| Pagu estimasi token awal tugas ringan (`token_efficiency_progressive` + `v0550`) | < 2.000 token | < 2.000 token (lulus, 0 regresi) | LULUS |
| Penerimaan live #1 — replay reasoning + mid-turn steering pada sesi produksi (`selen.ryukomik.com` & model reasoning) | Belum tersedia | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Penerimaan live #2 — rate-limit login `429` & regresi agent utama A+B (≤ 5.000 token/panggilan), Resume E, dan Review 9.000 | Login belum dibatasi | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |

- Tidak diukur — Penerimaan live #1 — replay reasoning + mid-turn steering pada sesi produksi (`selen.ryukomik.com` & model reasoning): pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0550_reasoning_steering_login_ratelimit`).
- Tidak diukur — Penerimaan live #2 — rate-limit login `429` & regresi agent utama A+B (≤ 5.000 token/panggilan), Resume E, dan Review 9.000: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `web_login_rate_limiter_blocks_after_8_failures_and_resets_on_valid_login` & `think_slash_command_config_and_lean_prompt_cap_v0550`).

---

## Tidak Diubah

- Stabilitas prefiks prompt cache pada `update_plan` & toolset (`v0.5.49`), retensi penuh skill custom aktif (`v0.5.48`), kirim/unduh berkas Web UI + modal izin sticky + ketahanan refresh (`v0.5.47`), serta kontrak `v0537_webui_harvest`: dipertahankan utuh.
- Pagar agent utama A+B ≤ 5.000 token/panggilan, mode TUI, Plain REPL, dan Telegram Gateway: tetap utuh tanpa regresi.
