# Laporan Rilis SelenCode v0.5.37 — Panen Sesi Web UI: Giliran Panjang, Folder Kerja, Subagent Paralel, Keandalan Gateway

- **Versi rilis:** `v0.5.37`
- **Jumlah butir:** 9
- **Pembagian kerja:** pengembang membangun, menjalankan `cargo test` & GitHub Actions CI (Linux + Windows x64 + Clippy), menulis laporan ini, dan menerbitkan rilis `v0.5.37`; **seluruh sel pengukuran penerimaan live pada mesin produksi adalah pengukuran penerimaan oleh Muse**.

---

## Ringkasan Vonis Butir

- Butir 1 — LULUS: Harness kini menutup giliran panjang secara aman menjelang batas waktu jam-dinding (`Ctx::turn_deadline` + jendela wrap-up lunak 90 dtk sebelum timeout 900 dtk tanpa menghidupkan `max_steps`), menyusun & menyimpan ringkasan checkpoint bertanda `[CHECKPOINT GILIRAN]` ke tabel SQLite `session_checkpoints` (`src/agent/loop.rs`, `src/store.rs`, `src/app/telegram_runner.rs`), dan menyuntikkannya otomatis ke giliran sambungan berikutnya hingga ditandai `consumed`.
- Butir 2 — LULUS: Klasifikasi deterministik `is_large_multistage_task` (`src/agent/loop.rs`) otomatis mengaktifkan toolset `plan` (`update_plan`) dan menyuntikkan kewajiban pemecahan bertahap pada tugas besar, dilengkapi eskalasi tengah giliran (`>= 8` panggilan tool tulis tanpa todo) serta preservasi rencana aktif lintas langkah/kompresi (`format_active_plan_for_injection`).
- Butir 3 — LULUS: Pembaruan progres berkala Telegram (`TelegramCfg::progress_update_secs = 45`, `format_telegram_long_progress_html` + `extract_active_plan_stage` di `src/telegram.rs` & `src/app/telegram_runner.rs`) menampilkan tahap aktif todo, aksi/subagent berjalan, dan waktu elapsed dalam HTML Telegram bersih tanpa markdown mentah, sementara `is_status_only_query` + `is_status_query_blocked_tool` menegakkan disiplin melapor-dulu pada pertanyaan status murni.
- Butir 4 — LULUS: Sesi dapat mendeklarasikan folder proyek/workspace tambahan secara eksplisit via `[sandbox] extra_workspaces` maupun perintah `/workspace add|list|rm` (`resolve_in_workspaces` di `src/security.rs`, `Ctx::add_extra_workspace` di `src/tools/mod.rs`, terhubung ke `read_file`/`edit_file`/`write_file`/`list_files`/`search_text`/`outline`/`send_file` & audit log), sementara path dan symlink di luar folder terdeklarasi tetap ditolak keras.
- Butir 5 — LULUS: Warisan env sempit & teraudit ditambahkan melalui izin dua-kunci: daftar boleh-teruskan pemilik (`[shell] env_passthrough` / `/env allow|list|rm`) ditambah opt-in eksplisit per perintah (`env_passthrough: [...]` pada `run_shell`/`bg_start`), tetap menyaring seluruh env sensitif lain seperti audit v0.5.31, memblokir permanen token kendali bot (`SELENCODE_TELEGRAM_TOKEN`), mencatat nama variabel (tanpa nilai) di `audit.jsonl`, dan menyaring `shell.env_passthrough` dari `./selencode.toml` tak tepercaya.
- Butir 6 — LULUS: Tool `delegate` ditingkatkan dengan konfigurasi `[delegation] max_concurrent_children` (selaras `agent.max_parallel_subagents`), argumen opsional `context`/`dir` per subtugas, pencatatan usage eksplisit per anak (`kind='delegate'` / `'delegate_work'`), serta live log append-only teredaksi per anak (`DelegationLiveLog` di `src/tools/delegation_log.rs`) yang meneruskan progres paralel ke induk/Telegram tanpa menyentuh `orchestrate`.
- Butir 7 — LULUS: Jalur retry langkah model kosong ditingkatkan dari 1× menjadi tangga retry berjenjang (`MAX_EMPTY_REPLY_RETRIES = 3`, `GuardCfg::empty_reply_max_retries`), backoff jitter berjenjang, deteksi `is_deterministic_empty_streak`, suntikan request-only retry nudge mulai percobaan ke-2 (tidak mencemari riwayat DB), serta pencatatan durable per percobaan pada tabel SQLite `assistant_attempts` + `audit.jsonl`; verifikasi pada rute provider asli `ag/*` merupakan pengukuran penerimaan oleh Muse.
- Butir 8 — LULUS: Setiap pesan masuk Telegram kini direkam persisten di tabel SQLite `gateway_ingress_log` (`received -> turn_created | command_handled | ask_reply | superseded | rejected | error`) lewat `GatewayIngressTracker`, token batal diisolasi per generasi giliran (`PerChatCancelRegistry`), error giliran ikut menyimpan catatan asisten ke riwayat/SQLite (mencegah `Role::User` yatim 0,0 dtk / 0 balasan), dan akar sebab kejadian #16 ditelusuri lengkap di bawah.
- Butir 9 — LULUS: `EnvFactTracker` (`src/tools/env_facts.rs`) + tabel SQLite `session_env_facts` mengingat fakta lingkungan terverifikasi per sesi (mis. folder bukan repo Git `exit code: 128`, biner tak terpasang `exit code: 127`), menyajikannya kembali di snapshot konteks dinamis, dan melakukan short-circuit pada perintah git yang pasti gagal, sambil mempertahankan pagu estimasi token awal tugas ringan `< 2.000` token (regresi live A+B dan Resume E: pengukuran penerimaan oleh Muse).

---

## Rincian Riset & Rancangan per Masalah

*(Catatan lingkungan pengembangan: host Windows lokal tidak memiliki `~/.hermes/hermes-agent/`, sehingga sumber resmi `NousResearch/hermes-agent` cabang `main` dan dokumentasi arsitektur `deepseek-ai/deepseek-harness` cabang `master` diambil dan ditelusuri langsung sebelum menulis kode.)*

### Masalah 1 — Giliran mati di timeout 900 detik tanpa penutup

- **Sumber yang ditelusuri:**
  - Hermes Agent: `agent/conversation_loop.py` (penutupan akhir giliran yang rapi saat interupsi/batas) dan `tools/todo_tool.py` (`TodoStore::format_for_injection` untuk menjaga kelangsungan daftar tugas aktif).
  - DeepSeek Harness: `docs/architecture/2026-06-14-session-persistence.md` (log sesi append-only sebagai sumber kebenaran, tidak memotong/menghapus riwayat giliran terputus) dan `docs/architecture/2026-06-15-turn-enclosure-invariant.md` (setiap giliran wajib ditutup dengan penutup terstruktur).
  - SelenCode: `src/app/telegram_runner.rs:2261-2396` (`tokio::select!` timeout keras `turn_timeout_secs = 900` yang langsung memutus `run_turn_ui` di tengah jalan) dan `src/agent/loop.rs:3119-3194` (jalur ringkasan penutup `forced_stop_reason`).
- **Rancangan yang dipilih & bedanya dari acuan:**
  - Menambahkan batas waktu lunak jam-dinding `Ctx::turn_deadline` + `Ctx::turn_wrapup_window_secs` (`src/tools/mod.rs`, `src/app/telegram_runner.rs`: jendela wrap-up `(turn_timeout_secs / 6).clamp(15, 90)` = 90 dtk sebelum pagu 900 dtk) — **sama sekali bukan `max_steps`** (`max_steps` tetap `0` / tak terbatas).
  - Sebelum memulai langkah baru dalam jendela wrap-up, `run_turn_inner` (`src/agent/loop.rs`) berhenti memanggil tool baru, meminta ringkasan checkpoint terstruktur (`[CHECKPOINT GILIRAN]`: selesai, belum selesai, langkah berikutnya) dengan `tools = &[]` dan fallback deterministik `build_time_budget_checkpoint_summary` dari `plan_state` + `corrector.edited_files` + `turn_actions`, lalu menyimpannya ke tabel SQLite `session_checkpoints` (`src/store.rs`) dan `messages`.
  - Giliran sambungan ("Lanjutkan") otomatis memuat checkpoint terakhir yang belum `consumed` ke snapshot konteks dinamis dan menandainya `consumed = 1` sesudah giliran selesai normal.
  - Jalur fallback keras `TurnOutcome::TimedOut` di `telegram_runner.rs` (bila 1 panggilan HTTP tunggal macet menembus 900s) juga ikut menyusun dan menyimpan `session_checkpoints`.
- **Yang sengaja tidak diambil & alasannya:**
  - *Auto-resume* otomatis tanpa perintah pemilik (seperti sebagian daemon agent) sengaja tidak diambil agar tidak memicu giliran tak terkendali dan tetap menghormati kendali biaya pemilik; pemilik menyambung sadar lewat pesan berikutnya dari checkpoint yang jelas.
  - Tidak menghidupkan `max_steps` dalam bentuk apa pun (sesuai keputusan pemilik sejak v0.5.18).

### Masalah 2 — Tugas besar tidak dipecah bertahap (pasangan Masalah 1)

- **Sumber yang ditelusuri:**
  - Hermes Agent: `tools/todo_tool.py` (`TodoStore`, `TODO_INJECTION_HEADER`, `format_for_injection` yang mempertahankan item `pending`/`in_progress` lintas kompresi konteks tanpa memutasi system prompt permanen).
  - SelenCode: `src/tools/plan.rs` (`UpdatePlan`, `PlanStep`, `render_plan`), `src/tools/toolsets.rs` (toolset `plan`).
- **Rancangan yang dipilih & bedanya dari acuan:**
  - Menambahkan `is_large_multistage_task(prompt)` (`src/agent/loop.rs`): hanya aktif pada prompt berstruktur multi-tahap (`>= 3` butir bernomor/bullet, penanda fase/tahap/end-to-end, atau permintaan bangun/refactor besar multi-komponen), sehingga **0 overhead** pada tugas ringan A+B dan Resume E.
  - Saat aktif pada agent induk (`registry.get("update_plan").is_some()`), harness otomatis mengaktifkan toolset `plan` dan menyisipkan arahan kondisional `[DISIPLIN TUGAS BERTAHAP (WAJIB)]` ke snapshot.
  - Eskalasi otomatis tengah giliran: bila giliran tulis sudah mencapai `>= 8` panggilan tool sementara `plan_state` masih kosong, harness mengaktifkan `plan` dan menyisipkan pengingat satu kali agar sisa pekerjaan dipecah dengan `update_plan`.
  - `format_active_plan_for_injection` menyuntikkan status tahap aktif ke snapshot lintas langkah dan pasca-kompresi (mirip `TodoStore.format_for_injection`), lalu dihubungkan ke Masalah 1 (bahan checkpoint) dan Masalah 3 (tahap aktif progres Telegram).
- **Yang sengaja tidak diambil & alasannya:**
  - Subtask bersarang (`parent` tree) dan revisi monotonik JSON seperti `TodoStore` penuh di Hermes sengaja tidak diambil karena `PlanStep { text, status }` SelenCode sudah cukup ringkas untuk layar HP Telegram dan hemat token; `PlanStep` hanya ditambah derive `Serialize`/`Deserialize` untuk persistensi checkpoint.

### Masalah 3 — Chat diam selama giliran panjang; pertanyaan status dijawab dengan bekerja

- **Sumber yang ditelusuri:**
  - Hermes Agent: `tools/delegation_live_log.py` (`LiveTranscriptWriter`, `observe()` pemformatan aktivitas live per langkah/tool).
  - SelenCode: `src/app/telegram_runner.rs:2106-2250` (`collector_guard`, `stall_tick`, `progress_msg_id`), `src/telegram.rs:2564-2622` (`format_telegram_progress_html`, `escape_telegram_html`).
- **Rancangan yang dipilih & bedanya dari acuan:**
  - **(3a) Progres berkala Telegram:** Menambahkan `TelegramCfg::progress_update_secs` (default `45`, `0` = nonaktif) di `src/config.rs`, serta `extract_active_plan_stage`, `format_elapsed_short`, dan `format_telegram_long_progress_html` di `src/telegram.rs`. Di `collector_guard` (`src/app/telegram_runner.rs`), gelembung progres kini menampilkan tahap aktif dari `UiEvent::PlanUpdated`, aksi tool/subagent (`✦ [subagent...]`), jumlah aksi selesai, dan waktu elapsed (`45 dtk` / `2m 15d`) dalam HTML Telegram bersih (tanpa markdown mentah) yang ikut diperbarui berkala pada `stall_tick`.
  - **(3b) Disiplin melapor-dulu:** Menambahkan `is_status_only_query(prompt)` dan `is_status_query_blocked_tool(name)` di `src/agent/loop.rs`. Pada pertanyaan status murni ("Sampai mana", "Udah selesai belum", "Statusnya gimana") tanpa verba aksi lanjutan, harness menyuntikkan `[DISIPLIN MELAPOR-DULU]` dan secara keras menahan tool kerja berat/mutasi (`edit_file`, `write_file`, `run_shell`, `bg_start`, `git_commit`, `lsp_rename`, `delegate`, `orchestrate`, `manage_cron`), sehingga agent wajib melapor keadaan saat ini dulu dan menunggu perintah lanjutan.
- **Yang sengaja tidak diambil & alasannya:**
  - Mengirim pesan Telegram *baru* setiap 45 detik (spam gelembung chat) sengaja tidak diambil; gelembung progres sementara tunggal diedit in-place agar riwayat chat tetap bersih seperti konvensi Telegram Selen, dan jawaban akhir tetap dikirim sebagai pesan baru.

### Masalah 4 — Tool berkas terkunci folder sesi; agent dipersempit dari dua sisi

- **Sumber yang ditelusuri:**
  - Hermes Agent: `tools/file_tools.py` (resolusi path lintas direktori kerja).
  - DeepSeek Harness: `docs/architecture/2026-06-17-filesystem-capability-seam.md` (memisahkan `cwd` dasar dari batas kebijakan containment filesystem secara eksplisit).
  - SelenCode: `src/security.rs:101-212` (`resolve_in_sandbox`), `src/tools/file.rs`, `src/tools/search.rs`, `src/tools/outline.rs`, `src/tools/send_file.rs`, `src/app/session.rs` (`handle_cd`).
- **Rancangan yang dipilih & bedanya dari acuan:**
  - Menambahkan `resolve_in_workspaces(cwd, extra_workspaces, path)` dan `display_path_in_workspaces` di `src/security.rs` (termasuk normalisasi path 8.3 `RUNNER~1` non-symlink pada Windows), tetap mempertahankan `resolve_in_sandbox` 100% kompatibel mundur.
  - Menambahkan `SandboxCfg::extra_workspaces` (`src/config.rs`, disaring otomatis pada `./selencode.toml` tak tepercaya), `Ctx::extra_workspaces` + `add_extra_workspace`/`remove_extra_workspace`/`resolve_path` (`src/tools/mod.rs`, tercatat di `audit.jsonl`), serta perintah `/workspace [list | add <folder> | rm <folder>]` di CLI, TUI, dan Telegram (`src/repl.rs`, `src/app/session.rs`, `plain_runner.rs`, `tui_runner.rs`, `telegram_runner.rs`).
  - Seluruh tool berkas (`read_file`, `edit_file`, `write_file`, `list_files`, `search_text`, `outline`, `send_file`) serta `--bind` pada `bwrap` Linux dan batas `/cd` kini memakai daftar workspace terdeklarasi; path di luar `cwd` dan `extra_workspaces` (serta symlink/dangling symlink keluar dan file rahasia `.env`/`*.key`) tetap ditolak keras.
- **Yang sengaja tidak diambil & alasannya:**
  - Membuka akses filesystem global ala Hermes tanpa gerbang containment (seperti akses bebas ke seluruh `$HOME`) sengaja **tidak diambil** karena bertentangan dengan model keamanan sandbox SelenCode; hanya folder yang dideklarasikan eksplisit yang dibuka.

### Masalah 5 — Proses anak yang sah tidak bisa menerima env rahasia

- **Sumber yang ditelusuri:**
  - Hermes Agent: `tools/env_passthrough.py` (`register_env_passthrough`, `get_env_passthrough`, `is_env_passthrough`, konfigurasi `terminal.env_passthrough`) dan `tools/environments/local_secret_handoff.py` (nilai rahasia tidak pernah ditulis ke disk/log).
  - SelenCode: `src/sandbox.rs:142-238, 452-602` (`is_sensitive_env_key`, `prepare_shell_command`), `src/tools/shell.rs`, `src/tools/bg.rs`, `src/config.rs` (`ShellCfg`, `sanitize_untrusted_local_toml`).
- **Rancangan yang dipilih & bedanya dari acuan:**
  - Model dua-kunci sempit dan teraudit (`prepare_shell_command_with_passthrough` di `src/sandbox.rs`):
    1. Pemilik mendeklarasikan **nama** variabel yang boleh diteruskan lewat `[shell] env_passthrough = [...]` (config global) atau `/env allow <NAMA>` (per sesi; nilai tidak pernah dicetak).
    2. Perintah anak tertentu (`run_shell` / `bg_start`) harus secara eksplisit meminta `env_passthrough: ["NAMA_VAR"]` — perintah biasa tanpa field ini tetap menerima lingkungan tersaring penuh seperti audit v0.5.31.
  - Fail-closed: nama variabel yang tidak valid, tidak ada di allowlist pemilik, atau termasuk daftar blokir permanen (`SELENCODE_TELEGRAM_TOKEN`, `TELEGRAM_BOT_TOKEN`, `SELENCODE_TRUST_LOCAL_CONFIG`) ditolak sebelum eksekusi; permintaan `env_passthrough` selalu memerlukan approval (`needs_approval = true`).
  - Setiap passthrough dicatat di `audit.jsonl` dengan `action = "env_passthrough"` dan hanya memuat daftar nama variabel (`forwarded=[...] (nilai tidak dicatat)`). `sanitize_untrusted_local_toml` juga memblokir `shell.env_passthrough` dari repo tak tepercaya.
- **Yang sengaja tidak diambil & alasannya:**
  - Mekanisme pipe FD snapshot shell persisten ala Hermes `local_secret_handoff.py` (`os.pipe` + `declare -p` lintas perintah bash) sengaja tidak diambil karena spesifik POSIX/persistent-shell dan tidak portabel ke satu binary lintas Linux/Termux/Windows `cmd.exe`; SelenCode meneruskan env langsung ke `tokio::process::Command::env` di memori proses anak tanpa pernah menyentuh disk.

### Masalah 6 — Delegasi subagent paralel (FOKUS: subagent ≠ orchestrator)

- **Sumber yang ditelusuri:**
  - Hermes Agent: `tools/delegate_tool.py` (eksekusi batch paralel dengan konteks anak terisolasi & agregasi hasil), `tools/delegate_tool_config.py` (`delegation.max_concurrent_children`), `tools/delegation_live_log.py` (`LiveTranscriptWriter` append-only teredaksi per anak).
  - DeepSeek Harness: `docs/architecture/2026-06-11-microkernel-event-taxonomy.md` (atribusi event paralel) dan `2026-06-18-agent-lifecycle-and-ownership-contracts.md` (kepemilikan & teardown bersih subagent).
  - SelenCode: `src/tools/delegate.rs`, `src/agent/subagent.rs`, `src/agent/loop.rs` (`run_turn_counted`).
- **Rancangan yang dipilih & bedanya dari acuan:**
  - Menambahkan `[delegation] max_concurrent_children` (`DelegationCfg` di `src/config.rs`, terintegrasi dengan `agent.max_parallel_subagents`), argumen opsional `context` dan `dir` (tervalidasi `ctx.resolve_path`) per subtugas di `delegate`, serta mempertahankan batas konkurensi `Semaphore` + `join_all` berurutan input.
  - Membuat `DelegationLiveLog` (`src/tools/delegation_log.rs`) dan `run_turn_counted_with_ui` (`src/agent/loop.rs`) + `run_subagent_with_log` / `run_worktree_subagent_with_log` (`src/agent/subagent.rs`): setiap anak menulis log append-only teredaksi ke `<data_dir>/selencode/delegation/live/<delegation_id>/task-<n>.log` (`0600` di Unix) dan meneruskan pulse `✦ [subagent i/N] ...` ke `ctx.ui_tx` induk (terhubung langsung ke tampilan progres Telegram Masalah 3).
  - Mencatat token setiap anak secara eksplisit di tabel SQLite `usage` memakai `record_usage_full` dengan `kind = "delegate"` (mode `read`) dan `kind = "delegate_work"` (mode `work`), bukan tercampur sebagai `main`, sekaligus menampilkan rincian token & path log live di keluaran agregat.
  - Isolasi worktree Git per anak sudah tersedia penuh pada `delegate(mode="work")` untuk repositori Git; pada folder non-Git, `mode="read"` mendukung paralel penuh lintas direktori dan `mode="work"` menolak dengan pesan eksplisit agar tidak terjadi balapan tulis paralel tanpa worktree.
- **Yang sengaja tidak diambil & alasannya:**
  - `src/tools/orchestrate.rs` / `orchestrate` sengaja **tidak disentuh** (bukan cakupan brief; subagent ≠ orchestrator).
  - Penulisan paralel ke folder non-Git tanpa Git worktree (isolasi copy-on-write/rsync temporer) sengaja tidak diambil pada rilis ini agar tidak menimbulkan korupsi berkas atau overhead salin repo besar; paralel non-Git difokuskan pada `mode="read"` dengan penulisan terkoordinasi di induk.

### Masalah 7 — Respons model kosong kambuh di provider asli

- **Sumber yang ditelusuri:**
  - Hermes Agent: `agent/turn_empty_response.py` (`_retry_empty`, `add_empty_response_retry_hint`, `_terminal_empty`) dan `agent/empty_response_guard.py` (`EmptyAttempt`, `record_empty_attempt`, `deterministic_empty`, `DEFAULT_EMPTY_RETRY_BUDGET = 3`).
  - DeepSeek Harness: `docs/architecture/2026-06-14-session-persistence.md` (pencatatan durable `assistant/attempt` untuk setiap percobaan gagal/kosong agar 100% dapat diaudit).
  - SelenCode: `src/agent/loop.rs:156-168, 1585-1652, 1840-1909` (sebelumnya `MAX_EMPTY_REPLY_RETRIES = 1`, tanpa backoff, tanpa retry nudge, tanpa tabel percobaan).
- **Rancangan yang dipilih & bedanya dari acuan:**
  - Menaikkan pagu bawaan menjadi `MAX_EMPTY_REPLY_RETRIES = 3` (`GuardCfg::empty_reply_max_retries = 3`) dengan tangga retry berjenjang:
    - Retry 1: jeda jitter pendek (`<= 1.000 ms`), payload snapshot identik (menjaga prompt cache).
    - Retry 2+: jeda jitter berjenjang (`<= 2.500 ms` / `<= 5.000 ms`) + suntikan **request-only** retry nudge (tidak pernah disimpan ke `messages`/DB) untuk memutus pola berhenti kosong beruntun pada proxy `ag/*`.
    - Pengaman `is_deterministic_empty_streak`: bila `>= 2` percobaan beruntun bertanda tangan `(model, finish_reason)` identik terbukti `output_tokens == 0` DAN percobaan dengan retry nudge juga tetap kosong, hentikan dini tanpa membakar percobaan sia-sia.
  - Menambahkan tabel SQLite `assistant_attempts` (`record_assistant_attempt`, `list_assistant_attempts` di `src/store.rs`) + entri `audit.jsonl` (`empty_reply_retry` / `empty_reply_terminal`) yang mencatat setiap percobaan (`step_idx`, `attempt_idx`, `model`, `finish_reason`, `input_tokens`, `output_tokens`, `outcome`: `empty_retry` | `empty_recovered` | `empty_terminal`, `backoff_ms`, `detail`).
  - **Catatan pembuktian rute asli `ag/*`:** Sesuai pembagian kerja rilis (pengembang tidak menjalankan panggilan LLM live/berbayar), uji CI memverifikasi ledakan 2× kosong beruntun → pulih di percobaan ke-3 via server HTTP SSE OpenAI-compatible nyata (`tests/v0537_webui_harvest.rs::m7_*`), sedangkan pembuktian langsung pada rute produksi `ag/*` adalah **pengukuran penerimaan oleh Muse** (dapat diaudit langsung lewat `SELECT * FROM assistant_attempts WHERE session_id = ... ORDER BY id` dan `audit.jsonl`).
- **Yang sengaja tidak diambil & alasannya:**
  - Pagu retry berbasis estimasi harga USD (`cost_threshold_usd = $0.25` di Hermes `empty_response_guard.py`) sengaja tidak diambil karena banyak rute lokal/proxy (`ag/*`, 9Router) tidak memiliki harga USD tetap di config; kontrol biaya tetap ditegakkan oleh batas `empty_reply_max_retries = 3` dan pemutus dini `is_deterministic_empty_streak`.

### Masalah 8 — Satu pesan pemilik hilang tanpa respons dan tanpa jejak

- **Sumber yang ditelusuri:**
  - Hermes Agent: `gateway/session_ingress.py` (`admit_message`, pelacakan penerimaan sebelum eksekusi & balasan eksplisit saat ditolak/konflik agar pesan tak pernah lenyap diam).
  - DeepSeek Harness: `docs/architecture/2026-06-14-session-persistence.md` & `2026-06-15-turn-enclosure-invariant.md` (jejak siklus hidup append-only dan penutupan giliran wajib).
  - SelenCode: `src/app/telegram_runner.rs:307-313, 505-1051, 1493-1507, 2321-2408` dan `src/gateway_health.rs`.
- **Hasil penelusuran sebab paling mungkin kejadian pesan hilang (#16, 30 Nov 12:56:18 WIB, durasi 0,0 dtk, 0 balasan) dari kode gateway sebelum v0.5.37:**
  1. **Tidak ada tabel/jejak ingress sama sekali:** `telegram_runner.rs:506, 1048` menyimpan `offset = upd.update_id + 1` segera sesudah `tokio::spawn`, sebelum task chat benar-benar berjalan atau mencatat apa pun ke SQLite.
  2. **Token batal `cancel_tokens` bersama antar generasi (`telegram_runner.rs:309, 950-985`):** satu `Arc<tokio::sync::Notify>` dipakai bersama oleh seluruh giliran pada `chat_id` yang sama. Saat giliran #15 masih dalam fase bersih-bersih akhir (masih tercatat di `busy_chats` hingga baris 1021), pesan #16 memicu `was_busy == true` → `cancel_notify.notify_waiters()`, atau bersaing dengan pembatalan/event lain; selain itu pada baris `1494-1506` bila `gen_counter != my_gen`, task menghapus gelembung progres dan `return Ok(())` **diam-diam tanpa balasan maupun log DB**.
  3. **Jalur `TurnOutcome::Finished(Err(e))` meninggalkan `Role::User` yatim 0,0 dtk (`telegram_runner.rs:2398-2407, 1034-1042`):** `run_turn_inner` menyimpan pesan `Role::User` ke SQLite pada baris 1197 *sebelum* memanggil provider. Jika panggilan awal langsung gagal/dibatalkan, tidak ada pesan `Role::Assistant` yang ditulis ke DB (sehingga analisis DB membaca giliran berdurasi `0,0 dtk` dengan `0` balasan!), dan pengiriman teks `"Error: ..."` di baris 1039 memakai `let _ = tg_clone.send_long_markdown(...)` yang menelan kegagalan kirim Telegram secara diam-diam.
  4. **Penangkapan senyap oleh `ask_hub` (`telegram_runner.rs:941-948`):** pesan bebas apa pun saat ada `ask_user` tertunda langsung dikonsumsi tanpa membuat giliran dan tanpa jejak ingress.
- **Rancangan yang dipilih & bedanya dari acuan:**
  - Menambahkan tabel SQLite durable `gateway_ingress_log` (`record_gateway_ingress`, `update_gateway_ingress`, `list_gateway_ingress` di `src/store.rs`) dan `GatewayIngressTracker` (`src/gateway_health.rs`): **setiap** pesan masuk langsung dicatat berstatus `received` (dengan `text_preview` teredaksi rahasianya) sebelum validasi/disposisi, lalu diperbarui pada setiap cabang keluar (`turn_created`, `command_handled`, `ask_reply`, `superseded`, `rejected`, `error` + alasan).
  - Mengganti `cancel_tokens` bersama menjadi `PerChatCancelRegistry` (`src/gateway_health.rs`) yang memetakan `(chat_id -> (generation, Arc<Notify>))` sehingga membatalkan generasi `G` **mustahil** membangunkan atau membatalkan generasi `G + 1`.
  - Pada `TurnOutcome::Finished(Err(e))` di `telegram_runner.rs`, menyimpan pesan penutup `[Giliran gagal] ...` sebagai `Role::Assistant` ke `messages`/SQLite (menghilangkan pesan user yatim 0,0 dtk) serta menambahkan fallback kirim `send_message` bila `send_long_markdown` gagal.
- **Yang sengaja tidak diambil & alasannya:**
  - Antrean *coalescing* pesan beruntun berbasis jendela debounce (menahan setiap pesan user 2–3 detik untuk digabung seperti sebagian bot) sengaja tidak diambil karena menaikkan latensi respons pesan tunggal dan mengubah perilaku interupsi cepat yang sudah biasa dipakai pemilik; gantinya, setiap transisi interupsi/superseded tercatat penuh di `gateway_ingress_log` dan terisolasi per generasi.

### Masalah 9 — Langkah terbuang berulang: fakta lingkungan tidak diingat dalam sesi

- **Sumber yang ditelusuri:**
  - Hermes Agent: `tools/file_tools_read_tracking.py` (pelacakan observasi terverifikasi per sesi agar aksi gagal/bacaan identik tidak diulang).
  - SelenCode: `src/tools/read_tracker.rs` (dedup pembacaan berkas v0.5.32 yang bertahan lintas resume) dan `src/agent/loop.rs:2473-2493` (pengamatan hasil `run_shell`).
- **Rancangan yang dipilih & bedanya dari acuan:**
  - Membuat `EnvFactTracker` (`src/tools/env_facts.rs`) + tabel SQLite `session_env_facts` (`src/store.rs`) yang mengamati keluaran `run_shell`/`git_*`/`delegate` untuk merekam fakta terbukti: `not_git_repo:<dir>` (dari `exit code: 128` / `not a git repository`) dan `missing_cmd:<bin>` (dari `exit code: 127` / `9009` / `command not found`), dengan invalidasi otomatis bila `git init` atau biner tersebut kelak keluar `exit code: 0`.
  - Fakta disuntikkan ke snapshot dinamis (`--- Fakta Lingkungan Sesi Terverifikasi ---`) **hanya bila non-kosong** (0 byte pada sesi bersih, A+B, dan Resume E), bertahan lintas `/resume`, dan melakukan short-circuit instan pada perintah inspeksi git (`git status`/`diff`/`log`/`branch`/`rev-parse`) di folder yang sudah terbukti bukan repo Git.
- **Yang sengaja tidak diambil & alasannya:**
  - Cache fakta global lintas semua sesi/hari sengaja tidak diambil karena lingkungan mesin dapat berubah antar hari (mis. pemilik menjalankan `git init` atau memasang paket di luar sesi); cakupan per-sesi (+ invalidasi saat sukses) akurat dan aman dari fakta basi.

---

## Tabel Regresi

| Metrik | Sebelum (v0.5.36) | Sesudah (v0.5.37) | Status |
|---|---:|---:|---|
| Unit & integration test CI Linux (`cargo test`) | 69 suite (320 tes lulus) | 70 suite (330 tes lulus, 0 gagal) | LULUS |
| Unit & integration test CI Windows x64 (`cargo test`) | 59 suite lulus | 60 suite (lulus, 0 gagal) | LULUS |
| Uji integrasi khusus v0.5.37 (`v0537_webui_harvest`) | 0 tes | 10 tes (10 lulus, 0 gagal) | LULUS |
| Pagu estimasi token awal tugas ringan (`token_efficiency_progressive` + `v0537`) | < 2.000 token | < 2.000 token (lulus, 0 regresi prompt) | LULUS |
| Kriteria #1 live — penutupan checkpoint sebelum 900 dtk + sambungan | 3/19 giliran mati senyap di 900 dtk | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Kriteria #2 live — prompt besar pecah todo terlihat & tutup per tahap | 0 penutup per tahap pada giliran panjang | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Kriteria #3 live — progres berkala Telegram & pertanyaan status melapor-dulu | diam + 454,5 dtk / 37 tool saat ditanya status | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Kriteria #4 live — extra workspace `read_file`/`edit_file` + luar tetap ditolak | >= 12 penolakan & 87,5% `run_shell` | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Kriteria #5 live — child terima env allowlist teraudit, nilai tak tercetak | `SELENCODE_ROUTER_KEY` tersaring penuh | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Kriteria #6 live — delegasi >= 2 subagent paralel + usage per anak | belum ada live log & kind `delegate` | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Kriteria #7 live — penanganan kosong beruntun pada rute asli `ag/*` | kambuh 30 Nov di v0.5.35 tanpa jejak attempt | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Kriteria #8 live — urutan pesan uji gateway tanpa hilang senyap + jejak ingress | giliran #16 0,0 dtk / 0 balasan / 0 jejak | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Kriteria #9 live — regresi A+B (<= 5.000 token/panggilan) & Resume E | baseline v0.5.36 | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |

- Tidak diukur — Kriteria #1 live — penutupan checkpoint sebelum 900 dtk + sambungan: pengukuran penerimaan oleh Muse (pengembang tidak menjalankan uji LLM live; diverifikasi di CI via `v0537_webui_harvest::m1_*`).
- Tidak diukur — Kriteria #2 live — prompt besar pecah todo terlihat & tutup per tahap: pengukuran penerimaan oleh Muse (diverifikasi di CI via `v0537_webui_harvest::m2_*`).
- Tidak diukur — Kriteria #3 live — progres berkala Telegram & pertanyaan status melapor-dulu: pengukuran penerimaan oleh Muse (diverifikasi di CI via `v0537_webui_harvest::m3_*`).
- Tidak diukur — Kriteria #4 live — extra workspace `read_file`/`edit_file` + luar tetap ditolak: pengukuran penerimaan oleh Muse (diverifikasi di CI via `v0537_webui_harvest::m4_*`).
- Tidak diukur — Kriteria #5 live — child terima env allowlist teraudit, nilai tak tercetak: pengukuran penerimaan oleh Muse (diverifikasi di CI via `v0537_webui_harvest::m5_*`).
- Tidak diukur — Kriteria #6 live — delegasi >= 2 subagent paralel + usage per anak: pengukuran penerimaan oleh Muse (diverifikasi di CI via `v0537_webui_harvest::m6_*`).
- Tidak diukur — Kriteria #7 live — penanganan kosong beruntun pada rute asli `ag/*`: pengukuran penerimaan oleh Muse (uji SSE HTTP mock kosong beruntun diverifikasi via `v0537_webui_harvest::m7_*`; rute produksi `ag/*` diaudit Muse melalui tabel `assistant_attempts` dan `audit.jsonl`).
- Tidak diukur — Kriteria #8 live — urutan pesan uji gateway tanpa hilang senyap + jejak ingress: pengukuran penerimaan oleh Muse (diverifikasi di CI via `v0537_webui_harvest::m8_*`).
- Tidak diukur — Kriteria #9 live — regresi A+B (<= 5.000 token/panggilan) & Resume E: pengukuran penerimaan oleh Muse (pagu token awal `< 2.000` token diverifikasi di CI via `token_efficiency_progressive` dan `v0537_webui_harvest::regression_*`).

---

## Tidak Diubah

- Wilayah Selena Improvement / background review (`v0.5.36` — `src/agent/review.rs`, `/review undo`, `review_runs.no_change_reason`): tidak dikerjakan ulang.
- Tool `orchestrate` (`src/tools/orchestrate.rs`) dan dormansinya: tidak diubah (subagent `delegate` terpisah dari orchestrator; hanya meneruskan field `Ctx` baru di `child_ctx_for_role` agar kompilasi utuh).
- Penghapusan `max_steps` (`v0.5.18`): tidak dihidupkan kembali dalam bentuk apa pun; giliran utama tetap `max_steps = 0`.
- Bug sisi proyek Selen Agent Web UI (B1–B3): di luar cakupan SelenCode.
- Dedup pembacaan `read_file` (`v0.5.32`), cap verifikasi berbasis `exit_code` (`v0.5.33`), kesegaran resume deterministik (`v0.5.35`), dan scrubbing env bawaan (`v0.5.31`): dipertahankan utuh.
