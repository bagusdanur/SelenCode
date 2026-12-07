pub mod ask;
pub mod bg;
pub mod browser;
pub mod cron;
pub mod delegate;
pub mod delegation_log;
pub mod env_facts;
pub mod file;
pub mod git;
pub mod lsp;
pub mod memory;
pub mod orchestrate;
pub mod outline;
pub mod plan;
pub mod read_tracker;
pub mod retrieve;
pub mod search;
pub mod send_file;
pub mod session_search;
pub mod shell;
pub mod shell_session;
pub mod skill;
pub mod task;
pub mod toolsets;
pub mod undo;
pub mod verify;
pub mod visual_preview;
pub mod watch;
pub mod web;

use crate::config::ShellCfg;
use crate::providers::ToolSpec;
use crate::security::Approver;
use anyhow::Result;
use async_trait::async_trait;
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// Batas ukuran output tool (30 KB, Blueprint Bagian 6).
pub const MAX_TOOL_OUTPUT: usize = 30 * 1024;

/// Konteks eksekusi tool: folder project (sandbox) + penanya persetujuan.
#[derive(Clone)]
pub struct Ctx {
    pub cwd: PathBuf,
    pub approver: Arc<Approver>,
    /// Batas estimasi token konteks untuk compaction (Fase 2).
    pub context_limit_tokens: usize,
    /// Store sesi SQLite + id sesi aktif (Fase 3). None = tanpa persistensi
    /// (dipakai tes & jalur lama); loop menyimpan pesan + usage bila terisi.
    pub store: Option<Arc<crate::store::Store>>,
    pub session_id: Option<String>,
    /// Checklist update_plan bersama (Fase 6). Diclone per Ctx — Arc yang
    /// sama menunjuk state yang sama untuk seluruh sesi.
    pub plan_state: Arc<std::sync::Mutex<Vec<plan::PlanStep>>>,
    /// Riwayat snapshot edit file untuk `/undo` dan `/redo`.
    pub undo_stack: Arc<std::sync::Mutex<undo::UndoStack>>,
    /// Indeks repositori inkremental bersama untuk Smart Context Retrieval (Tahap 2).
    /// Kosong saat dibuat (tanpa I/O) dan diperbarui secara inkremental saat diminta.
    pub repo_index: Arc<std::sync::Mutex<crate::context_index::RepoIndex>>,
    /// Manajer proses latar belakang milik SelenCode (Tahap 3: `bg_start`/`bg_output`/`bg_status`/`bg_stop`).
    pub bg_manager: Arc<bg::BgManager>,
    /// Manajer sesi shell persisten bernama (`shell_session_*`, v0.5.52 — menjaga `cwd`/`env`/`venv`).
    pub shell_sessions: Arc<shell_session::ShellSessionManager>,
    /// Manajer sesi browser headless Chromium via CDP (`browser_exec`, v0.5.61 — adaptasi Hermes).
    pub browser_sessions: Arc<browser::BrowserSessionManager>,
    /// Manajer LSP hibrida + fallback Tree-sitter (Tahap 4: diagnostics, definition, references, hover, rename).
    pub lsp_manager: Arc<crate::lsp::LspManager>,
    /// Kebijakan Security Sandbox v2 (mode izin, env scrubbing, isolasi OS, & audit log).
    pub sandbox: Arc<crate::sandbox::SandboxController>,
    /// Custom Hooks (`pre_tool` & `post_tool`) dari `selencode.toml`.
    pub hooks: Arc<crate::hooks::HookEngine>,
    /// Pengaturan dedup, loop guard, & rem Self-correction (`[guard]`).
    pub guard: crate::config::GuardCfg,
    /// Pengaturan anggaran hasil tool (`[tool_budget]`: cap shell 40/60, spillover, turn budget).
    pub tool_budget: crate::config::ToolBudgetCfg,
    /// Pengaturan Skills System SelenCode (`[skills]`: `index_max_tokens`, `auto_load`).
    pub skills: crate::config::SkillsCfg,
    /// Aktifkan review self-improvement otomatis pasca-giliran kompleks.
    /// Default false di Ctx::new agar tes mock tidak memicu panggilan ekstra;
    /// Session::build mengisinya dari `cfg.agent.auto_skills` (default true).
    pub auto_skills: bool,
    /// Aktifkan Self-Correction Engine & Automatic Verification Gate setelah edit kode
    /// (Tahap 1). Default false di Ctx::new agar tes mock lama tidak berubah;
    /// Session::build mengisinya dari `cfg.agent.self_correct` (default true).
    pub self_correct: bool,
    /// Pengelola pertanyaan klarifikasi `ask_user` (v0.5.6 Bagian 2 — terpisah total dari `approver`).
    pub asker: Arc<ask::UserAsker>,
    /// Batas waktu tunggu `ask_user` dalam detik (`[ask] timeout_secs`, default 600).
    pub ask_timeout_secs: u64,
    /// Telemetri bersama router fallback agar loop mencatat model aktual & notifikasi sekali (v0.5.6 Bagian 1).
    pub router_telemetry: Option<Arc<std::sync::Mutex<crate::providers::router::RouterTelemetry>>>,
    /// Konfigurasi pagu memori persisten & profil pemilik (`[memory]`, Perbaikan 5 v0.5.7).
    pub memory_cfg: crate::config::MemoryCfg,
    /// Snapshot beku wadah `memory` + `profile` yang dimuat 1x di awal sesi (Perbaikan 5 v0.5.7).
    pub frozen_user_memory: Option<crate::user_memory::FrozenUserMemory>,
    /// True bila sesi ini dilanjutkan dari DB (`/resume` atau `selen resume`, Perbaikan 1 v0.5.7).
    pub is_resumed_session: bool,
    /// ID chat Telegram aktif untuk `watch_job` (None/0 di sesi CLI, Perbaikan 3 v0.5.7).
    pub telegram_chat_id: Option<i64>,
    /// Pengirim lampiran berkas Telegram untuk tool `send_file` (None di CLI, Perbaikan 4 v0.5.7).
    pub tg_file_sender: Option<Arc<send_file::TgFileSender>>,
    /// Kanal pengiriman berkas siap-unduh untuk tool `send_file` pada `selen web` (v0.5.47).
    pub web_file_tx: Option<tokio::sync::mpsc::Sender<send_file::WebDeliveredFile>>,
    /// Konfigurasi peta folder kerja otomatis (`[context]`, Perbaikan 1 Lapis A2 v0.5.8).
    pub context_cfg: crate::config::ContextCfg,
    /// Panjang maksimum pratinjau argumen utama tool (`[display]`, Perbaikan 3 v0.5.8).
    pub tool_preview_length: usize,
    /// Batas retry panggilan API transien/stream-macet dalam 1 giliran (terstruktur `turn_api_error.py`, default 3).
    pub api_max_retries: usize,
    /// Basis jeda jittered exponential backoff dalam milidetik sebelum retry API (terstruktur `retry_utils.py`, default 2000ms).
    pub api_retry_base_delay_ms: u64,
    /// Konfigurasi riset web opsional (`[web]` untuk `fetch_url` & `web_search`, v0.5.28).
    pub web_cfg: crate::config::WebCfg,
    /// Pelacak deduplikasi pembacaan berkas per sesi berbasis sidik SHA-256 (v0.5.32).
    pub read_tracker: Arc<std::sync::Mutex<read_tracker::ReadFileTracker>>,
    /// Folder proyek/workspace tambahan yang dideklarasikan eksplisit oleh pemilik (v0.5.37 — Masalah 4).
    pub extra_workspaces: Arc<std::sync::RwLock<Vec<PathBuf>>>,
    /// Daftar nama env var yang diizinkan pemilik untuk diteruskan ke perintah anak tertentu (v0.5.37 — Masalah 5).
    pub env_passthrough_allowlist: Arc<std::sync::RwLock<Vec<String>>>,
    /// Pelacak fakta lingkungan terverifikasi per sesi (v0.5.37 — Masalah 9).
    pub env_facts: Arc<std::sync::Mutex<env_facts::EnvFactTracker>>,
    /// Batas waktu jam-dinding giliran opsional untuk penutupan checkpoint aman sebelum timeout gateway (v0.5.37 — Masalah 1; BUKAN max_steps).
    pub turn_deadline: Option<std::time::Instant>,
    /// Jendela penutupan aman sebelum `turn_deadline` dalam detik (default: 90, v0.5.37 — Masalah 1).
    pub turn_wrapup_window_secs: u64,
    /// Kanal `UiEvent` induk opsional agar tool paralel seperti `delegate` dapat meneruskan progres live (v0.5.37 — Masalah 3 & 6).
    pub ui_tx: Option<tokio::sync::mpsc::Sender<crate::agent::ui::UiEvent>>,
    /// Kanal antrean pesan koreksi pengguna di tengah giliran (Mid-Turn Steering, v0.5.50).
    /// Disuntikkan di antara langkah tool sebagai pesan `Role::User` sintetis tanpa membatalkan giliran maupun memecah prompt cache.
    pub steer_rx: Option<Arc<tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<String>>>>,
    /// ID run aktif (diisi oleh Web UI runner atau otomatis dibuat di awal giliran, v0.5.77).
    pub active_run_id: Option<String>,
    /// Ringkasan perubahan berkas hasil giliran terakhir (`v0.5.77`) untuk Web SSE `done`, CLI, dan Telegram.
    pub last_run_changes: Arc<std::sync::Mutex<Option<crate::run_changes::RunChangeSummary>>>,
    /// Penghitung tangkapan layar tinjau visual pada giliran aktif (`v0.5.78`, dibatasi keras maks 2).
    pub visual_review_screenshots: Arc<std::sync::atomic::AtomicUsize>,
}

impl Ctx {
    pub fn new(cwd: PathBuf, auto_yes: bool) -> Self {
        let repo_index = Arc::new(std::sync::Mutex::new(
            crate::context_index::RepoIndex::new(cwd.clone()),
        ));
        let lsp_manager = Arc::new(crate::lsp::LspManager::new(cwd.clone()));
        Self {
            cwd,
            approver: Arc::new(Approver::new(auto_yes)),
            context_limit_tokens: 100_000,
            store: None,
            session_id: None,
            plan_state: Arc::new(std::sync::Mutex::new(Vec::new())),
            undo_stack: Arc::new(std::sync::Mutex::new(undo::UndoStack::default())),
            repo_index,
            bg_manager: Arc::new(bg::BgManager::new()),
            shell_sessions: Arc::new(shell_session::ShellSessionManager::new()),
            browser_sessions: Arc::new(browser::BrowserSessionManager::new()),
            lsp_manager,
            sandbox: Arc::new(crate::sandbox::SandboxController::default()),
            hooks: Arc::new(crate::hooks::HookEngine::default()),
            guard: crate::config::GuardCfg::default(),
            tool_budget: crate::config::ToolBudgetCfg::default(),
            skills: crate::config::SkillsCfg::default(),
            auto_skills: false,
            self_correct: false,
            asker: Arc::new(ask::UserAsker::non_interactive()),
            ask_timeout_secs: 600,
            router_telemetry: None,
            memory_cfg: crate::config::MemoryCfg::default(),
            frozen_user_memory: None,
            is_resumed_session: false,
            telegram_chat_id: None,
            tg_file_sender: None,
            web_file_tx: None,
            context_cfg: crate::config::ContextCfg::default(),
            tool_preview_length: crate::tool_display::DEFAULT_TOOL_PREVIEW_LENGTH,
            api_max_retries: 3,
            api_retry_base_delay_ms: 2_000,
            web_cfg: crate::config::WebCfg::default(),
            read_tracker: Arc::new(std::sync::Mutex::new(read_tracker::ReadFileTracker::new())),
            extra_workspaces: Arc::new(std::sync::RwLock::new(Vec::new())),
            env_passthrough_allowlist: Arc::new(std::sync::RwLock::new(Vec::new())),
            env_facts: Arc::new(std::sync::Mutex::new(env_facts::EnvFactTracker::new())),
            turn_deadline: None,
            turn_wrapup_window_secs: 90,
            ui_tx: None,
            steer_rx: None,
            active_run_id: None,
            last_run_changes: Arc::new(std::sync::Mutex::new(None)),
            visual_review_screenshots: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }
    pub fn with_turn_deadline(
        mut self,
        deadline: std::time::Instant,
        wrapup_window_secs: u64,
    ) -> Self {
        self.turn_deadline = Some(deadline);
        self.turn_wrapup_window_secs = wrapup_window_secs.max(1);
        self
    }
    pub fn with_ui_tx(
        mut self,
        tx: Option<tokio::sync::mpsc::Sender<crate::agent::ui::UiEvent>>,
    ) -> Self {
        self.ui_tx = tx;
        self
    }

    /// Identitas permukaan sesi aktif untuk penyaringan kondisi & telemetri skill (`v0.5.74`):
    /// `"telegram"`, `"web"`, atau `"cli"` (CLI/TUI/Plain).
    pub fn surface_name(&self) -> &'static str {
        if self.telegram_chat_id.is_some() || self.tg_file_sender.is_some() {
            "telegram"
        } else if self.web_file_tx.is_some() {
            "web"
        } else {
            "cli"
        }
    }
    pub fn with_extra_workspaces(mut self, dirs: Vec<PathBuf>) -> Self {
        let mut clean = Vec::new();
        for d in dirs {
            if !d.as_os_str().is_empty() {
                let norm = crate::security::normalize_sandbox_path(&d);
                if !clean.contains(&norm) {
                    clean.push(norm);
                }
            }
        }
        self.extra_workspaces = Arc::new(std::sync::RwLock::new(clean));
        self
    }
    pub fn with_env_passthrough_allowlist(mut self, names: Vec<String>) -> Self {
        let mut clean = Vec::new();
        for n in names {
            let t = n.trim().to_string();
            if crate::sandbox::is_valid_env_var_name(&t)
                && !crate::sandbox::is_hard_blocked_passthrough_env(&t)
                && !clean.iter().any(|x: &String| x.eq_ignore_ascii_case(&t))
            {
                clean.push(t);
            }
        }
        self.env_passthrough_allowlist = Arc::new(std::sync::RwLock::new(clean));
        self
    }
    /// Snapshot daftar workspace tambahan yang dideklarasikan sesi ini.
    pub fn extra_workspaces_snapshot(&self) -> Vec<PathBuf> {
        self.extra_workspaces
            .read()
            .map(|g| g.clone())
            .unwrap_or_default()
    }
    /// Tambahkan folder proyek/workspace tambahan yang sah untuk seluruh tool berkas + catat audit.
    pub fn add_extra_workspace(&self, dir: PathBuf) -> Result<PathBuf> {
        let resolved = if dir.is_absolute() {
            dir
        } else {
            self.cwd.join(dir)
        };
        if !resolved.is_dir() {
            anyhow::bail!(
                "folder workspace tambahan tidak ditemukan atau bukan direktori: {}",
                resolved.display()
            );
        }
        let norm = crate::security::normalize_sandbox_path(&resolved);
        let mut guard = self
            .extra_workspaces
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if !guard.contains(&norm) {
            guard.push(norm.clone());
        }
        self.sandbox.record_audit(
            "workspace_add",
            &norm.display().to_string(),
            true,
            "workspace tambahan dideklarasikan untuk tool berkas",
        );
        Ok(norm)
    }
    /// Hapus folder workspace tambahan dari daftar izin sesi + catat audit.
    pub fn remove_extra_workspace(&self, dir: &std::path::Path) -> bool {
        let norm = crate::security::normalize_sandbox_path(dir);
        let mut guard = self
            .extra_workspaces
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let before = guard.len();
        guard.retain(|p| p != &norm && p != dir);
        let removed = guard.len() < before;
        if removed {
            self.sandbox.record_audit(
                "workspace_remove",
                &norm.display().to_string(),
                true,
                "workspace tambahan dicabut dari sesi",
            );
        }
        removed
    }
    /// Selesaikan path terhadap `cwd` atau workspace tambahan yang dideklarasikan (Masalah 4).
    pub fn resolve_path(&self, path: &std::path::Path) -> Result<PathBuf> {
        let extras = self.extra_workspaces_snapshot();
        crate::security::resolve_in_workspaces(&self.cwd, &extras, path)
    }
    /// Selesaikan path khusus operasi BACA (`read_file`, `search_text`): selain `cwd` &
    /// `extra_workspaces`, selalu mengizinkan pembacaan arsip `spillover`/`pruned` milik sesi
    /// aktif (`self.session_id`), sambil tetap menolak keras arsip milik sesi lain (Fase 2 #4 v0.5.38).
    pub fn resolve_read_path(&self, path: &std::path::Path) -> Result<PathBuf> {
        match self.resolve_path(path) {
            Ok(p) => Ok(p),
            Err(ws_err) => {
                if let Some(sid) = self.session_id.as_deref() {
                    if let Some(archive_p) = crate::security::resolve_in_session_archive(sid, path)? {
                        return Ok(archive_p);
                    }
                }
                Err(ws_err)
            }
        }
    }
    /// Snapshot daftar nama env var yang diizinkan pemilik untuk passthrough (Masalah 5).
    pub fn env_passthrough_snapshot(&self) -> Vec<String> {
        self.env_passthrough_allowlist
            .read()
            .map(|g| g.clone())
            .unwrap_or_default()
    }
    /// Izinkan 1 nama env var di sesi ini + catat audit (nilai TIDAK PERNAH dicatat).
    pub fn allow_env_passthrough(&self, name: &str) -> Result<String> {
        let clean = name.trim().to_string();
        if !crate::sandbox::is_valid_env_var_name(&clean) {
            anyhow::bail!("nama env var tidak valid: '{clean}'");
        }
        if crate::sandbox::is_hard_blocked_passthrough_env(&clean) {
            self.sandbox.record_audit(
                "env_allow",
                &clean,
                false,
                "variabel kendali sistem dilarang masuk allowlist",
            );
            anyhow::bail!("variabel '{clean}' tidak pernah boleh masuk daftar boleh-teruskan");
        }
        let mut guard = self
            .env_passthrough_allowlist
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if !guard.iter().any(|x| x.eq_ignore_ascii_case(&clean)) {
            guard.push(clean.clone());
        }
        self.sandbox.record_audit(
            "env_allow",
            &clean,
            true,
            "nama env ditambahkan ke daftar boleh-teruskan sesi (nilai tidak dicatat)",
        );
        Ok(clean)
    }
    /// Cabut 1 nama env var dari daftar passthrough sesi + catat audit.
    pub fn revoke_env_passthrough(&self, name: &str) -> bool {
        let clean = name.trim();
        let mut guard = self
            .env_passthrough_allowlist
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let before = guard.len();
        guard.retain(|x| !x.eq_ignore_ascii_case(clean));
        let removed = guard.len() < before;
        if removed {
            self.sandbox.record_audit(
                "env_revoke",
                clean,
                true,
                "nama env dicabut dari daftar boleh-teruskan sesi",
            );
        }
        removed
    }
    pub fn with_web_cfg(mut self, cfg: crate::config::WebCfg) -> Self {
        self.web_cfg = cfg;
        self
    }
    pub fn with_api_retry(mut self, max_retries: usize, base_delay_ms: u64) -> Self {
        self.api_max_retries = max_retries;
        self.api_retry_base_delay_ms = base_delay_ms;
        self
    }
    pub fn with_context_cfg(mut self, cfg: crate::config::ContextCfg) -> Self {
        self.context_cfg = cfg;
        self
    }
    pub fn with_tool_preview_length(mut self, len: usize) -> Self {
        self.tool_preview_length = len.max(12);
        self
    }
    pub fn with_memory_cfg(mut self, cfg: crate::config::MemoryCfg) -> Self {
        self.memory_cfg = cfg;
        self
    }
    pub fn with_frozen_user_memory(mut self, snap: crate::user_memory::FrozenUserMemory) -> Self {
        self.frozen_user_memory = Some(snap);
        self
    }
    pub fn with_resumed_session(mut self, resumed: bool) -> Self {
        self.is_resumed_session = resumed;
        self
    }
    pub fn with_telegram_context(
        mut self,
        chat_id: i64,
        client: crate::telegram::TelegramClient,
    ) -> Self {
        self.telegram_chat_id = Some(chat_id);
        self.tg_file_sender = Some(Arc::new(send_file::TgFileSender { client, chat_id }));
        self
    }
    pub fn with_asker(mut self, asker: Arc<ask::UserAsker>, timeout_secs: u64) -> Self {
        self.asker = asker;
        self.ask_timeout_secs = timeout_secs.max(1);
        self
    }
    pub fn with_ask_timeout_only(mut self, timeout_secs: u64) -> Self {
        self.ask_timeout_secs = timeout_secs.max(1);
        self
    }
    pub fn with_router_telemetry(
        mut self,
        tel: Arc<std::sync::Mutex<crate::providers::router::RouterTelemetry>>,
    ) -> Self {
        self.router_telemetry = Some(tel);
        self
    }
    pub fn with_sandbox(mut self, sandbox: Arc<crate::sandbox::SandboxController>) -> Self {
        self.sandbox = sandbox;
        self
    }
    pub fn with_hooks(mut self, hooks: Arc<crate::hooks::HookEngine>) -> Self {
        self.hooks = hooks;
        self
    }
    pub fn with_guard(mut self, guard: crate::config::GuardCfg) -> Self {
        self.guard = guard;
        self
    }
    pub fn with_tool_budget(mut self, tool_budget: crate::config::ToolBudgetCfg) -> Self {
        self.tool_budget = tool_budget;
        self
    }
    pub fn with_skills(mut self, skills: crate::config::SkillsCfg) -> Self {
        self.skills = skills;
        self
    }
    pub fn with_auto_skills(mut self, enabled: bool) -> Self {
        self.auto_skills = enabled;
        self
    }
    pub fn with_self_correct(mut self, enabled: bool) -> Self {
        self.self_correct = enabled;
        self
    }
    /// Ganti approver (Fase 4: mode TUI memakai approver berbasis channel).
    pub fn with_approver(mut self, approver: Arc<Approver>) -> Self {
        self.approver = approver;
        self
    }
    pub fn with_store(mut self, store: Arc<crate::store::Store>, session_id: String) -> Self {
        self.store = Some(store);
        self.session_id = Some(session_id);
        self
    }
    pub fn with_context_limit(mut self, n: usize) -> Self {
        if n > 0 {
            self.context_limit_tokens = n;
        }
        self
    }
}

/// Batas keras tangkapan stdout/stderr per pipa dalam `run_timed` (2 MB per stream = maks 4 MB di RAM,
/// Perbaikan 1 #5 v0.5.10) agar proses anak yang mencetak puluhan/ratusan MB tidak memicu puncak RAM berlebih.
pub const MAX_RUN_TIMED_PIPE_BYTES: usize = 2 * 1024 * 1024;

async fn read_bounded_pipe<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    max_bytes: usize,
) -> Vec<u8> {
    use tokio::io::AsyncReadExt;
    let mut kept = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut overflowed = false;
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => {
                if kept.len() < max_bytes {
                    let take = n.min(max_bytes - kept.len());
                    kept.extend_from_slice(&chunk[..take]);
                    if take < n {
                        overflowed = true;
                    }
                } else {
                    overflowed = true;
                }
            }
            Err(_) => break,
        }
    }
    if overflowed {
        kept.extend_from_slice(b"\n[output stream dipotong batas memori 2MB]\n");
    }
    kept
}

/// Jalankan command sampai selesai dengan timeout; gabungkan stdout+stderr secara terikat memori.
/// Error timeout berbunyi "timeout setelah N detik" (disengaja: jelas di log).
/// Command harus sudah di-set `kill_on_drop(true)` oleh pemanggil.
pub async fn run_timed(
    cmd: &mut tokio::process::Command,
    timeout_secs: u64,
) -> Result<(Option<i32>, String)> {
    use std::process::Stdio;
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let mut out_task = tokio::spawn(async move {
        match stdout_pipe {
            Some(r) => read_bounded_pipe(r, MAX_RUN_TIMED_PIPE_BYTES).await,
            None => Vec::new(),
        }
    });
    let mut err_task = tokio::spawn(async move {
        match stderr_pipe {
            Some(r) => read_bounded_pipe(r, MAX_RUN_TIMED_PIPE_BYTES).await,
            None => Vec::new(),
        }
    });
    let status = match tokio::time::timeout(
        Duration::from_secs(timeout_secs.max(1)),
        child.wait(),
    )
    .await
    {
        Ok(r) => r?,
        Err(_) => {
            let _ = child.kill().await;
            out_task.abort();
            err_task.abort();
            anyhow::bail!("timeout setelah {timeout_secs} detik");
        }
    };
    // Beri jeda drain singkat (2 detik) agar proses cucu yang mewarisi stdout/stderr
    // tidak pernah membuat `run_timed` hang permanen sesudah shell induk selesai.
    let stdout_bytes = match tokio::time::timeout(Duration::from_secs(2), &mut out_task).await {
        Ok(Ok(b)) => b,
        _ => {
            out_task.abort();
            Vec::new()
        }
    };
    let stderr_bytes = match tokio::time::timeout(Duration::from_secs(2), &mut err_task).await {
        Ok(Ok(b)) => b,
        _ => {
            err_task.abort();
            Vec::new()
        }
    };
    let mut s = String::from_utf8_lossy(&stdout_bytes).into_owned();
    s.push_str(&String::from_utf8_lossy(&stderr_bytes));
    Ok((status.code(), s))
}

/// Potong output di batas `max` byte (aman UTF-8) + penanda "[output dipotong]".
pub(crate) fn truncate_output(s: String, max: usize) -> String {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = s[..end].to_string();
    out.push_str("\n[output dipotong]");
    out
}

/// Kontrak tool (Blueprint Bagian 5).
#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    fn needs_approval(&self, _args: &Value) -> bool {
        false
    }
    async fn run(&self, args: Value, ctx: &Ctx) -> Result<String>;
}

pub struct Registry {
    tools: HashMap<String, Arc<dyn Tool>>,
    order: Vec<String>,
}

impl Registry {
    pub fn new() -> Self {
        Self {
            tools: HashMap::new(),
            order: Vec::new(),
        }
    }
    pub fn register(mut self, t: Arc<dyn Tool>) -> Self {
        let name = t.spec().name;
        self.order.push(name.clone());
        self.tools.insert(name, t);
        self
    }
    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }
    pub fn specs(&self) -> Vec<ToolSpec> {
        self.order
            .iter()
            .filter_map(|n| self.tools.get(n).map(|t| t.spec()))
            .collect()
    }
    /// Specs yang namanya lolos predikat (Fase 6: plan mode hanya baca-saja).
    pub fn specs_where(&self, keep: impl Fn(&str) -> bool) -> Vec<ToolSpec> {
        self.order
            .iter()
            .filter(|n| keep(n))
            .filter_map(|n| self.tools.get(n).map(|t| t.spec()))
            .collect()
    }
    pub fn names(&self) -> Vec<String> {
        self.order.clone()
    }
}

impl Default for Registry {
    fn default() -> Self {
        Self::new()
    }
}

/// Registry default: config shell bawaan (allowlist kosong, timeout 120 dtk).
pub fn default_registry() -> Registry {
    default_registry_with_shell(&ShellCfg::default())
}

/// Registry: tool file + search + shell + git + web (fetch_url, Fase 3).
pub fn default_registry_with_shell(shell_cfg: &ShellCfg) -> Registry {
    Registry::new()
        .register(Arc::new(file::ListFiles))
        .register(Arc::new(file::ReadFile))
        .register(Arc::new(file::WriteFile))
        .register(Arc::new(file::EditFile))
        .register(Arc::new(search::SearchText))
        .register(Arc::new(outline::Outline))
        .register(Arc::new(retrieve::RetrieveContext))
        .register(Arc::new(lsp::LspDiagnostics))
        .register(Arc::new(lsp::LspDefinition))
        .register(Arc::new(lsp::LspReferences))
        .register(Arc::new(lsp::LspHover))
        .register(Arc::new(lsp::LspRename))
        .register(Arc::new(shell::RunShell::new(
            shell_cfg.allowlist.clone(),
            shell_cfg.timeout_secs,
        )))
        .register(Arc::new(bg::BgStart))
        .register(Arc::new(bg::BgOutput))
        .register(Arc::new(bg::BgStatus))
        .register(Arc::new(bg::BgStop))
        .register(Arc::new(shell_session::ShellSessionOpen))
        .register(Arc::new(shell_session::ShellSessionExec))
        .register(Arc::new(shell_session::ShellSessionList))
        .register(Arc::new(shell_session::ShellSessionClose))
        .register(Arc::new(visual_preview::VisualPreview))
        .register(Arc::new(browser::BrowserExec))
        .register(Arc::new(git::GitStatus))
        .register(Arc::new(git::GitDiff))
        .register(Arc::new(git::GitCommit))
        .register(Arc::new(web::FetchUrl))
        .register(Arc::new(web::WebSearch))
        .register(Arc::new(cron::ManageCron))
        .register(Arc::new(plan::UpdatePlan))
        .register(Arc::new(skill::SkillsList))
        .register(Arc::new(skill::SkillView))
        .register(Arc::new(skill::SkillCreate))
        .register(Arc::new(skill::SkillEdit))
        .register(Arc::new(skill::ManageSkill))
        .register(Arc::new(memory::UserMemoryTool))
        .register(Arc::new(task::ManageTask))
        .register(Arc::new(verify::VerifyProject::new(shell_cfg.timeout_secs)))
        .register(Arc::new(ask::AskUser))
        .register(Arc::new(session_search::SessionSearch))
        .register(Arc::new(watch::WatchJob))
        .register(Arc::new(send_file::SendFile))
}

/// Registry PEKERJA TERISOLASI untuk `delegate` `mode: "work"` (Perbaikan 6 v0.5.7):
/// boleh baca/tulis/edit/shell/git-status di dalam Git worktree miliknya sendiri,
/// TANPA `delegate`/`orchestrate`/`watch_job`/`send_file` (rekursi mustahil secara konstruksi).
pub fn worker_registry(shell_cfg: &ShellCfg) -> Registry {
    Registry::new()
        .register(Arc::new(file::ListFiles))
        .register(Arc::new(file::ReadFile))
        .register(Arc::new(file::WriteFile))
        .register(Arc::new(file::EditFile))
        .register(Arc::new(search::SearchText))
        .register(Arc::new(shell::RunShell::new(
            shell_cfg.allowlist.clone(),
            shell_cfg.timeout_secs,
        )))
        .register(Arc::new(git::GitStatus))
        .register(Arc::new(git::GitDiff))
}

/// Registry BACA-SAJA (Fase 6): persis daftar agent::plan::READ_ONLY_TOOLS.
/// Dipakai subagent `delegate` — tanpa tool menulis, tanpa shell, tanpa
/// delegate/update_plan (rekursi mustahil secara konstruksi).
pub fn read_only_registry() -> Registry {
    Registry::new()
        .register(Arc::new(file::ListFiles))
        .register(Arc::new(file::ReadFile))
        .register(Arc::new(search::SearchText))
        .register(Arc::new(outline::Outline))
        .register(Arc::new(retrieve::RetrieveContext))
        .register(Arc::new(lsp::LspDiagnostics))
        .register(Arc::new(lsp::LspDefinition))
        .register(Arc::new(lsp::LspReferences))
        .register(Arc::new(lsp::LspHover))
        .register(Arc::new(git::GitStatus))
        .register(Arc::new(git::GitDiff))
        .register(Arc::new(web::FetchUrl))
        .register(Arc::new(web::WebSearch))
        .register(Arc::new(skill::SkillsList))
        .register(Arc::new(skill::SkillView))
        .register(Arc::new(session_search::SessionSearch))
}

pub(crate) fn str_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(|v| v.as_str())
}

pub(crate) fn schema(props: Value, required: &[&str]) -> Value {
    serde_json::json!({
        "type": "object",
        "properties": props,
        "required": required,
    })
}
