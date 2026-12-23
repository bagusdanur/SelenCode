use crate::providers::{Block, Message, Role};
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone)]
struct PendingSessionMeta {
    cwd: String,
    provider: String,
    model: String,
    title: String,
}

/// Penjaga RAII in-process untuk mencegah 2 job review latar menembak serentak pada snapshot
/// `(session_id, covered_msg_count)` yang sama (Masalah 1 v0.5.25).
pub struct ReviewInFlightGuard {
    key: (String, usize),
    set: Arc<Mutex<HashSet<(String, usize)>>>,
}

impl Drop for ReviewInFlightGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.set.lock() {
            guard.remove(&self.key);
        }
    }
}

/// Sinyal belajar kelas-satu yang tertahan oleh cooldown sehingga wajib ditindaklanjuti
/// pada titik kelayakan pertama sesudah cooldown berakhir (Masalah 2 v0.5.25).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PendingReviewSignal {
    pub signal_kind: String,
    pub first_msg_idx: usize,
    pub latest_msg_idx: usize,
    pub created_at: String,
}

/// Penyimpanan sesi SQLite (Fase 3, Blueprint Bagian 9).
/// Skema persis blueprint: sessions / messages / usage.
/// content pesan = JSON Vec<Block>; TIDAK ada API key yang disimpan di sini —
/// yang disimpan adalah pesan persis seperti yang dipertahankan loop (hasil
/// tool sudah teredaksi sebelum masuk pesan, lihat agent/loop.rs).
pub struct Store {
    conn: Mutex<Connection>,
    /// Metadata sesi interaktif baru yang belum memiliki pesan (lazy persistence:
    /// baru ditulis ke SQLite saat pesan/usage pertama benar-benar disimpan).
    pending_sessions: Mutex<HashMap<String, PendingSessionMeta>>,
    /// Kunci `(session_id, covered_msg_count)` review latar yang sedang aktif di proses ini.
    in_flight_reviews: Arc<Mutex<HashSet<(String, usize)>>>,
}

#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub id: String,
    pub cwd: String,
    pub provider: String,
    pub model: String,
    pub created_at: String,
    pub title: String,
}

/// Kategori terstruktur untuk Memori Proyek (Tahap 2).
pub const MEMORY_CATEGORIES: &[(&str, &str)] = &[
    ("arch", "Struktur & Arsitektur Proyek"),
    ("commands", "Perintah Build, Test, & Lint"),
    ("conventions", "Konvensi Penamaan & Gaya Kode"),
    ("decisions", "Keputusan Teknis"),
    ("issues", "Masalah & Solusi"),
    ("tasks", "Status Tugas Belum Selesai"),
    ("general", "Catatan Umum"),
];

/// Normalisasi nama/alias kategori memori proyek ke kode kanonik.
pub fn normalize_memory_category(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "arch" | "architecture" | "arsitektur" | "struktur" => "arch",
        "commands" | "command" | "cmd" | "build" | "test" | "lint" | "perintah" => "commands",
        "conventions" | "convention" | "style" | "gaya" | "konvensi" => "conventions",
        "decisions" | "decision" | "keputusan" => "decisions",
        "issues" | "issue" | "bug" | "bugs" | "fix" | "troubleshoot" | "masalah" | "solusi" => {
            "issues"
        }
        "tasks" | "task" | "todo" | "tugas" | "wip" => "tasks",
        _ => "general",
    }
}

/// Cek apakah token pertama adalah nama/alias kategori eksplisit (bukan teks biasa).
pub fn parse_explicit_category(word: &str) -> Option<&'static str> {
    let low = word.trim().trim_end_matches(':').to_ascii_lowercase();
    match low.as_str() {
        "arch" | "architecture" | "arsitektur" | "struktur" => Some("arch"),
        "commands" | "command" | "cmd" | "build" | "test" | "lint" | "perintah" => Some("commands"),
        "conventions" | "convention" | "style" | "gaya" | "konvensi" => Some("conventions"),
        "decisions" | "decision" | "keputusan" => Some("decisions"),
        "issues" | "issue" | "bug" | "bugs" | "troubleshoot" | "masalah" | "solusi" => {
            Some("issues")
        }
        "tasks" | "task" | "todo" | "tugas" | "wip" => Some("tasks"),
        "general" | "umum" => Some("general"),
        _ => None,
    }
}

/// Label tampilan manusiawi untuk kode kategori memori.
pub fn memory_category_label(cat: &str) -> &'static str {
    let norm = normalize_memory_category(cat);
    MEMORY_CATEGORIES
        .iter()
        .find(|(k, _)| *k == norm)
        .map(|(_, label)| *label)
        .unwrap_or("Catatan Umum")
}

#[derive(Debug, Clone)]
pub struct MemoryItem {
    pub id: i64,
    pub scope: String,
    pub category: String,
    pub content: String,
    pub created_at: String,
    pub updated_at: String,
}

/// Ringkasan pemakaian token & prompt cache per model dalam satu sesi (v0.5.55).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelUsageSummary {
    pub model: String,
    pub calls: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
}

/// Laporan hasil `/undo` checkpoint berkas disk per giliran (v0.5.55).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileUndoReport {
    pub turn_id: i64,
    pub restored: Vec<String>,
    pub removed: Vec<String>,
    pub remaining_turns: usize,
}

/// Satu rekaman berkas yang telah dibaca dalam sesi untuk dedup `read_file` lintas resume (v0.5.32).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistedReadFile {
    pub dedup_key: String,
    pub rel_path: String,
    pub canonical_path: String,
    pub start_line: Option<usize>,
    pub end_line: Option<usize>,
    pub content_sha256: String,
    pub mtime_ns: u128,
    pub file_size: u64,
}

/// Satu langkah dalam Long-Horizon Task persisten lintas sesi (Tahap 5).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LongTaskStep {
    pub id: usize,
    pub title: String,
    /// Peran yang direkomendasikan: `planner` | `researcher` | `coder` | `tester` | `reviewer`
    #[serde(default = "default_step_role")]
    pub role: String,
    /// `pending` | `in_progress` | `done` | `blocked` | `failed`
    #[serde(default = "default_step_status")]
    pub status: String,
    #[serde(default)]
    pub notes: String,
}

fn default_step_role() -> String {
    "coder".to_string()
}

fn default_step_status() -> String {
    "pending".to_string()
}

/// State persisten tugas jangka panjang (Long-Horizon Task Execution, Tahap 5).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LongTaskRecord {
    pub id: String,
    pub cwd: String,
    pub goal: String,
    /// `pending` | `in_progress` | `paused` | `completed` | `failed`
    pub status: String,
    pub steps: Vec<LongTaskStep>,
    pub checkpoint_note: String,
    pub tokens_used: u64,
    pub token_budget: u64,
    pub created_at: String,
    pub updated_at: String,
}

impl LongTaskRecord {
    pub fn completed_steps(&self) -> usize {
        self.steps.iter().filter(|s| s.status == "done").count()
    }

    /// Bangun prompt pemulihan lintas sesi yang ringkas dan siap dilanjutkan agent.
    pub fn build_resume_prompt(&self) -> String {
        let mut out = format!(
            "[PEMULIHAN LONG-HORIZON TASK: {}]\n\
             Tujuan utama: {}\n\
             Status terakhir: {} ({}/{} langkah selesai)\n\
             Pemakaian token: {} / {} token\n",
            self.id,
            self.goal,
            self.status,
            self.completed_steps(),
            self.steps.len(),
            self.tokens_used,
            self.token_budget
        );
        if !self.checkpoint_note.trim().is_empty() {
            out.push_str(&format!("Catatan checkpoint terakhir: {}\n", self.checkpoint_note));
        }
        out.push_str("\nChecklist langkah:\n");
        for s in &self.steps {
            let note = if s.notes.trim().is_empty() {
                String::new()
            } else {
                format!(" — {}", s.notes.trim())
            };
            out.push_str(&format!(
                "{}. [{}] ({}) {}{}\n",
                s.id, s.status, s.role, s.title, note
            ));
        }
        out.push_str(
            "\nInstruksi: Lanjutkan dari langkah yang belum selesai (jangan mengulang langkah `done`), \
             perbarui progress dengan tool `manage_task` (action=\"checkpoint\"), dan verifikasi hasil akhir."
        );
        out
    }
}

/// Catatan performa aktual per `(route_id, task_kind)` lintas sesi & benchmark (Fase 5).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelPerfRecord {
    pub route_id: String,
    pub task_kind: String,
    pub successes: u64,
    pub failures: u64,
    pub total_latency_ms: u64,
    pub total_tokens: u64,
    pub total_cost_usd: f64,
    pub updated_at: String,
}

impl ModelPerfRecord {
    pub fn success_rate(&self) -> f64 {
        let total = self.successes + self.failures;
        if total == 0 {
            0.5
        } else {
            self.successes as f64 / total as f64
        }
    }

    pub fn avg_latency_ms(&self) -> u64 {
        let total = self.successes + self.failures;
        if total == 0 {
            0
        } else {
            self.total_latency_ms / total
        }
    }
}

/// Catatan rincian token per panggilan API provider (Tahap 0 — Instrumentasi).
#[derive(Debug, Clone, Default)]
pub struct CallTokenMetric {
    pub session_id: String,
    pub model: String,
    pub est_system_tokens: usize,
    pub est_tools_tokens: usize,
    pub est_history_tokens: usize,
    pub est_tool_results_tokens: usize,
    pub actual_input_tokens: u64,
    pub actual_output_tokens: u64,
    pub active_tools_count: usize,
    pub pruned_count: usize,
    pub deduped_count: usize,
}

/// Ringkasan metrik token agregat untuk satu sesi (dipakai `/resume info` & uji regresi).
#[derive(Debug, Clone, Default)]
pub struct SessionTokenMetricsSummary {
    pub calls: usize,
    pub avg_system_tokens: usize,
    pub avg_tools_tokens: usize,
    pub avg_history_tokens: usize,
    pub avg_tool_results_tokens: usize,
    pub total_actual_input: u64,
    pub total_actual_output: u64,
    pub total_pruned: usize,
    pub total_deduped: usize,
}

/// Proposal perubahan berbahaya/destruktif dari Background Review yang ditahan di staging (v0.5.1).
/// Hanya berlaku setelah pengguna menyetujui lewat `/review approve <id>`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewProposal {
    pub id: i64,
    pub session_id: String,
    pub cwd: String,
    /// `delete_memory` | `overwrite_memory` | `delete_skill` | `overwrite_skill`
    pub kind: String,
    /// ID memori (mis. `"12"`) atau nama skill (mis. `"raw-downloader"`).
    pub target: String,
    pub summary: String,
    pub payload_json: String,
    /// `pending` | `approved` | `discarded`
    pub status: String,
    pub created_at: String,
    pub resolved_at: String,
}

/// Catatan satu panggilan Selena Improvement (cooldown + laporan tertunda + telemetri cache + per-panggilan v0.5.27).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewRunRecord {
    pub id: i64,
    pub session_id: String,
    pub cwd: String,
    pub model: String,
    pub report_text: String,
    pub delivered: bool,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub covered_msg_count: usize,
    /// ID peristiwa review untuk mengelompokkan panggilan multi-panggilan (mis. initial + retry).
    pub event_id: String,
    /// Nomor urut panggilan 1-based di dalam peristiwa review ini (`1`, `2`, ...).
    pub call_index: usize,
    /// Total panggilan provider dalam peristiwa review ini (`1` normal, `2` bila ada retry pagar mutu).
    pub event_calls: usize,
    /// Jenis panggilan: `"initial"`, `"fork_step_N"`, atau `"correction_retry"`.
    pub call_kind: String,
    /// Alasan internal wajib tercatat ketika review berakhir diam tanpa perubahan (v0.5.36).
    #[serde(default)]
    pub no_change_reason: String,
    pub created_at: String,
}

/// Cadangan isi skill sebelum penulisan langsung Selena Improvement (untuk putar balik `/review undo`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewBackupRecord {
    pub id: i64,
    pub session_id: String,
    pub cwd: String,
    pub skill_name: String,
    pub file_path: String,
    pub previous_content: String,
    pub diff: String,
    pub reason: String,
    pub created_at: String,
    pub rolled_back: bool,
    /// True bila berkas sudah ada sebelum penulisan (undo mengembalikan `previous_content`);
    /// false bila berkas baru diciptakan (undo menghapus berkas baru tersebut, v0.5.36).
    #[serde(default = "default_true_bool")]
    pub file_existed_before: bool,
}

fn default_true_bool() -> bool {
    true
}

/// Definisi tugas terjadwal persisten (Bagian 3 v0.5.6 — berjalan selama gateway Telegram hidup).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CronJobRecord {
    pub id: i64,
    pub name: String,
    /// `every:<N>m` | `every:<N>h` | `daily:HH:MM`
    pub schedule_spec: String,
    pub prompt: String,
    pub cwd: String,
    /// Allowlist perintah shell eksplisit per job (kosong = `run_shell` tidak ditawarkan sama sekali).
    pub allowed_shell: Vec<String>,
    /// Izin tulis file eksplisit di folder `cwd` (default false = hanya tool baca).
    pub allow_write: bool,
    pub enabled: bool,
    /// Target chat Telegram pemilik (0 = kirim ke semua `allowed_users` pertama).
    pub chat_id: i64,
    pub last_run_at: String,
    pub next_run_at: String,
    pub last_status: String,
    pub last_summary: String,
    pub created_at: String,
}

/// Satu hasil pencarian lintas sesi berbasis SQLite FTS5 (Bagian 4A v0.5.6).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSearchHit {
    pub session_id: String,
    pub title: String,
    pub created_at: String,
    pub role: String,
    pub snippet: String,
    pub score: f64,
}

/// Lokasi DB: env SELENCODE_DB (dipakai tes) atau
/// ~/.local/share/selencode/selen.db (dirs::data_dir).
pub fn db_path() -> PathBuf {
    if let Ok(p) = std::env::var("SELENCODE_DB") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    let base = dirs::data_dir().unwrap_or_else(|| PathBuf::from("."));
    base.join("selencode").join("selen.db")
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS sessions (id TEXT PRIMARY KEY, cwd TEXT, provider TEXT,
                       model TEXT, created_at TEXT, title TEXT);
CREATE TABLE IF NOT EXISTS messages (id INTEGER PRIMARY KEY, session_id TEXT,
                       role TEXT, content TEXT, ts TEXT);
CREATE TABLE IF NOT EXISTS usage (id INTEGER PRIMARY KEY, session_id TEXT, model TEXT,
                    input_tokens INT, output_tokens INT, ts TEXT,
                    kind TEXT NOT NULL DEFAULT 'main',
                    cache_read_tokens INT NOT NULL DEFAULT 0,
                    cache_write_tokens INT NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS memories (id INTEGER PRIMARY KEY, scope TEXT,
                    content TEXT, ts TEXT,
                    category TEXT NOT NULL DEFAULT 'general',
                    updated_at TEXT NOT NULL DEFAULT '');
CREATE TABLE IF NOT EXISTS long_tasks (id TEXT PRIMARY KEY, cwd TEXT NOT NULL,
                    goal TEXT NOT NULL, status TEXT NOT NULL,
                    steps_json TEXT NOT NULL, checkpoint_note TEXT NOT NULL,
                    tokens_used INT NOT NULL DEFAULT 0,
                    token_budget INT NOT NULL DEFAULT 200000,
                    created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS benchmark_runs (id TEXT PRIMARY KEY, ts TEXT NOT NULL,
                    selen_version TEXT NOT NULL, provider TEXT NOT NULL, model TEXT NOT NULL,
                    task_success_rate REAL NOT NULL, test_pass_rate REAL NOT NULL,
                    regression_rate REAL NOT NULL, total_elapsed_ms INT NOT NULL,
                    report_json TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS model_perf (route_id TEXT NOT NULL, task_kind TEXT NOT NULL,
                    successes INT NOT NULL DEFAULT 0, failures INT NOT NULL DEFAULT 0,
                    total_latency_ms INT NOT NULL DEFAULT 0, total_tokens INT NOT NULL DEFAULT 0,
                    total_cost_usd REAL NOT NULL DEFAULT 0.0, updated_at TEXT NOT NULL,
                    PRIMARY KEY (route_id, task_kind));
CREATE TABLE IF NOT EXISTS prompt_history (id INTEGER PRIMARY KEY, cwd TEXT NOT NULL,
                    prompt TEXT NOT NULL, ts TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS call_token_metrics (id INTEGER PRIMARY KEY, session_id TEXT NOT NULL,
                    ts TEXT NOT NULL, model TEXT NOT NULL,
                    est_system_tokens INT NOT NULL, est_tools_tokens INT NOT NULL,
                    est_history_tokens INT NOT NULL, est_tool_results_tokens INT NOT NULL,
                    actual_input_tokens INT NOT NULL DEFAULT 0, actual_output_tokens INT NOT NULL DEFAULT 0,
                    active_tools_count INT NOT NULL DEFAULT 0,
                    pruned_count INT NOT NULL DEFAULT 0, deduped_count INT NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS review_proposals (id INTEGER PRIMARY KEY, session_id TEXT NOT NULL,
                    cwd TEXT NOT NULL, kind TEXT NOT NULL, target TEXT NOT NULL,
                    summary TEXT NOT NULL, payload_json TEXT NOT NULL,
                    status TEXT NOT NULL DEFAULT 'pending',
                    created_at TEXT NOT NULL, resolved_at TEXT NOT NULL DEFAULT '');
CREATE TABLE IF NOT EXISTS review_runs (id INTEGER PRIMARY KEY, session_id TEXT NOT NULL,
                    cwd TEXT NOT NULL, model TEXT NOT NULL,
                    report_text TEXT NOT NULL DEFAULT '',
                    delivered INTEGER NOT NULL DEFAULT 0,
                    input_tokens INT NOT NULL DEFAULT 0, output_tokens INT NOT NULL DEFAULT 0,
                    cache_read_tokens INT NOT NULL DEFAULT 0, cache_write_tokens INT NOT NULL DEFAULT 0,
                    covered_msg_count INT NOT NULL DEFAULT 0,
                    event_id TEXT NOT NULL DEFAULT '',
                    call_index INT NOT NULL DEFAULT 1,
                    event_calls INT NOT NULL DEFAULT 1,
                    call_kind TEXT NOT NULL DEFAULT 'initial',
                    no_change_reason TEXT NOT NULL DEFAULT '',
                    created_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS review_backups (id INTEGER PRIMARY KEY, session_id TEXT NOT NULL,
                    cwd TEXT NOT NULL, skill_name TEXT NOT NULL, file_path TEXT NOT NULL,
                    previous_content TEXT NOT NULL, diff TEXT NOT NULL DEFAULT '',
                    reason TEXT NOT NULL DEFAULT '', created_at TEXT NOT NULL,
                    rolled_back INTEGER NOT NULL DEFAULT 0,
                    file_existed_before INTEGER NOT NULL DEFAULT 1);
CREATE TABLE IF NOT EXISTS cron_jobs (id INTEGER PRIMARY KEY, name TEXT UNIQUE NOT NULL,
                    schedule_spec TEXT NOT NULL, prompt TEXT NOT NULL, cwd TEXT NOT NULL,
                    allowed_shell_json TEXT NOT NULL DEFAULT '[]',
                    allow_write INTEGER NOT NULL DEFAULT 0,
                    enabled INTEGER NOT NULL DEFAULT 1,
                    chat_id INTEGER NOT NULL DEFAULT 0,
                    last_run_at TEXT NOT NULL DEFAULT '',
                    next_run_at TEXT NOT NULL DEFAULT '',
                    last_status TEXT NOT NULL DEFAULT '',
                    last_summary TEXT NOT NULL DEFAULT '',
                    created_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS job_watches (id INTEGER PRIMARY KEY, label TEXT NOT NULL,
                    chat_id INTEGER NOT NULL DEFAULT 0, cwd TEXT NOT NULL,
                    check_kind TEXT NOT NULL, check_target TEXT NOT NULL,
                    done_marker TEXT NOT NULL DEFAULT '',
                    fail_marker TEXT NOT NULL DEFAULT '',
                    interval_secs INTEGER NOT NULL DEFAULT 60,
                    max_age_secs INTEGER NOT NULL DEFAULT 21600,
                    status TEXT NOT NULL DEFAULT 'active',
                    last_stage TEXT NOT NULL DEFAULT '',
                    last_progress TEXT NOT NULL DEFAULT '',
                    consecutive_errors INTEGER NOT NULL DEFAULT 0,
                    created_at TEXT NOT NULL, expires_at TEXT NOT NULL,
                    last_checked_at TEXT NOT NULL DEFAULT '',
                    final_report TEXT NOT NULL DEFAULT '',
                    delivered INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS gateway_state (key TEXT PRIMARY KEY,
                    value TEXT NOT NULL,
                    updated_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS session_read_files (
                    session_id TEXT NOT NULL,
                    dedup_key TEXT NOT NULL,
                    rel_path TEXT NOT NULL,
                    canonical_path TEXT NOT NULL,
                    start_line INTEGER,
                    end_line INTEGER,
                    content_sha256 TEXT NOT NULL,
                    mtime_ns TEXT NOT NULL DEFAULT '0',
                    file_size INTEGER NOT NULL DEFAULT 0,
                    updated_at TEXT NOT NULL,
                    PRIMARY KEY (session_id, dedup_key));
CREATE INDEX IF NOT EXISTS idx_session_read_files_session ON session_read_files(session_id);
CREATE TABLE IF NOT EXISTS session_checkpoints (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    session_id TEXT NOT NULL,
                    reason TEXT NOT NULL DEFAULT '',
                    summary TEXT NOT NULL,
                    plan_json TEXT NOT NULL DEFAULT '[]',
                    edited_files_json TEXT NOT NULL DEFAULT '[]',
                    consumed INTEGER NOT NULL DEFAULT 0,
                    created_at TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS idx_session_checkpoints_session ON session_checkpoints(session_id, consumed, id);
CREATE TABLE IF NOT EXISTS session_env_facts (
                    session_id TEXT NOT NULL,
                    fact_key TEXT NOT NULL,
                    fact_text TEXT NOT NULL,
                    updated_at TEXT NOT NULL,
                    PRIMARY KEY (session_id, fact_key));
CREATE INDEX IF NOT EXISTS idx_session_env_facts_session ON session_env_facts(session_id);
CREATE TABLE IF NOT EXISTS assistant_attempts (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    session_id TEXT NOT NULL,
                    step_idx INTEGER NOT NULL,
                    attempt_idx INTEGER NOT NULL,
                    model TEXT NOT NULL,
                    finish_reason TEXT NOT NULL DEFAULT '',
                    input_tokens INTEGER NOT NULL DEFAULT 0,
                    output_tokens INTEGER NOT NULL DEFAULT 0,
                    outcome TEXT NOT NULL,
                    backoff_ms INTEGER NOT NULL DEFAULT 0,
                    detail TEXT NOT NULL DEFAULT '',
                    created_at TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS idx_assistant_attempts_session ON assistant_attempts(session_id, id);
CREATE TABLE IF NOT EXISTS gateway_ingress_log (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    chat_id INTEGER NOT NULL,
                    user_id INTEGER NOT NULL DEFAULT 0,
                    update_id INTEGER NOT NULL DEFAULT 0,
                    message_id INTEGER NOT NULL DEFAULT 0,
                    text_preview TEXT NOT NULL DEFAULT '',
                    status TEXT NOT NULL,
                    reason TEXT NOT NULL DEFAULT '',
                    session_id TEXT NOT NULL DEFAULT '',
                    created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS idx_gateway_ingress_chat ON gateway_ingress_log(chat_id, id);
CREATE TABLE IF NOT EXISTS file_checkpoints (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    session_id TEXT NOT NULL,
                    turn_id INTEGER NOT NULL,
                    path TEXT NOT NULL,
                    rel_path TEXT NOT NULL,
                    existed INTEGER NOT NULL DEFAULT 1,
                    prev_content BLOB,
                    created_at TEXT NOT NULL,
                    UNIQUE(session_id, turn_id, path));
CREATE INDEX IF NOT EXISTS idx_file_checkpoints_session ON file_checkpoints(session_id, turn_id, id);
CREATE TABLE IF NOT EXISTS web_auth_sessions (
                    token_hash TEXT PRIMARY KEY,
                    token_gen TEXT NOT NULL,
                    created_at TEXT NOT NULL,
                    expires_at TEXT NOT NULL,
                    last_seen_at TEXT NOT NULL,
                    revoked INTEGER NOT NULL DEFAULT 0);
CREATE INDEX IF NOT EXISTS idx_web_auth_sessions_gen ON web_auth_sessions(token_gen, revoked);
CREATE TABLE IF NOT EXISTS skill_usage_events (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    session_id TEXT NOT NULL,
                    skill_name TEXT NOT NULL,
                    source TEXT NOT NULL,
                    surface TEXT NOT NULL DEFAULT 'cli',
                    ref_path TEXT,
                    deduped INTEGER NOT NULL DEFAULT 0,
                    file_chars INTEGER NOT NULL DEFAULT 0,
                    delivered_chars INTEGER NOT NULL DEFAULT 0,
                    paginated INTEGER NOT NULL DEFAULT 0,
                    part INTEGER NOT NULL DEFAULT 1,
                    total_parts INTEGER NOT NULL DEFAULT 1,
                    ts TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS idx_skill_usage_session ON skill_usage_events(session_id, id);
CREATE INDEX IF NOT EXISTS idx_skill_usage_name ON skill_usage_events(skill_name, ts);
CREATE TABLE IF NOT EXISTS run_changes (
                    run_id TEXT PRIMARY KEY,
                    session_id TEXT NOT NULL,
                    turn_id INTEGER NOT NULL DEFAULT 0,
                    cwd TEXT NOT NULL,
                    file_count INTEGER NOT NULL DEFAULT 0,
                    added_lines INTEGER NOT NULL DEFAULT 0,
                    removed_lines INTEGER NOT NULL DEFAULT 0,
                    restored_at TEXT,
                    created_at TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS idx_run_changes_session ON run_changes(session_id, created_at);
CREATE TABLE IF NOT EXISTS run_change_files (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    run_id TEXT NOT NULL,
                    rel_path TEXT NOT NULL,
                    abs_path TEXT NOT NULL,
                    status TEXT NOT NULL,
                    is_binary INTEGER NOT NULL DEFAULT 0,
                    added_lines INTEGER NOT NULL DEFAULT 0,
                    removed_lines INTEGER NOT NULL DEFAULT 0,
                    before_size INTEGER NOT NULL DEFAULT 0,
                    after_size INTEGER NOT NULL DEFAULT 0,
                    before_existed INTEGER NOT NULL DEFAULT 0,
                    before_content BLOB,
                    after_content BLOB,
                    UNIQUE(run_id, rel_path));
CREATE INDEX IF NOT EXISTS idx_run_change_files_run ON run_change_files(run_id, id);
";

/// Satu rekaman telemetri pemuatan skill terstruktur per sesi (`v0.5.74`–`v0.5.75`, setara ringan
/// `tools/skill_usage.py` Hermes untuk bahan curator & pengukuran penerimaan).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillUsageEvent {
    pub id: i64,
    pub session_id: String,
    pub skill_name: String,
    /// Sumber pemuatan: `"skill_view"`, `"slash_command"`, `"auto_load"`, atau `"gate"`.
    pub source: String,
    /// Permukaan sesi: `"cli"`, `"telegram"`, atau `"web"`.
    pub surface: String,
    pub ref_path: Option<String>,
    pub deduped: bool,
    /// Panjang isi berkas skill (atau referensi) asli pada disk dalam karakter (`v0.5.75`).
    pub file_chars: usize,
    /// Panjang isi skill yang benar-benar disalurkan ke model pada pemuatan ini dalam karakter (`v0.5.75`).
    pub delivered_chars: usize,
    /// True hanya bila berkas melampaui pagu keras per-panggilan sehingga dipecah lewat paginasi eksplisit.
    pub paginated: bool,
    /// Nomor bagian 1-based saat terpaginasi (default 1).
    pub part: usize,
    /// Jumlah total bagian saat terpaginasi (default 1).
    pub total_parts: usize,
    pub ts: String,
}

fn now() -> String {
    // Presisi nanodetik tetap (UTC Z) agar pengurutan ORDER BY created_at DESC 100% deterministik.
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
}

fn role_str(r: Role) -> &'static str {
    match r {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
}

fn role_from(s: &str) -> Role {
    match s {
        "system" => Role::System,
        "assistant" => Role::Assistant,
        "tool" => Role::Tool,
        _ => Role::User,
    }
}

// Format JSON penyimpanan Block. TIDAK memakai serde derive Block langsung:
// varian newtype `Text(String)` pada enum internally-tagged serde tidak bisa
// diserialisasi ("cannot serialize tagged newtype variant containing a
// string") — ketahuan oleh tes Fase 3. Format manual ini stabil & eksplisit.
fn blocks_to_json(blocks: &[Block]) -> String {
    let arr: Vec<serde_json::Value> = blocks
        .iter()
        .map(|b| match b {
            Block::Text(t) => serde_json::json!({"type": "text", "text": t}),
            Block::Image {
                media_type,
                data_base64,
            } => serde_json::json!({"type": "image", "media_type": media_type, "data_base64": data_base64}),
            Block::ToolUse { id, name, args } => {
                serde_json::json!({"type": "tool_use", "id": id, "name": name, "args": args})
            }
            Block::ToolResult {
                id,
                content,
                is_error,
            } => serde_json::json!({"type": "tool_result", "id": id, "content": content, "is_error": is_error}),
            Block::Reasoning { content, signature } => {
                let mut v = serde_json::json!({"type": "reasoning", "content": content});
                if let Some(sig) = signature {
                    v["signature"] = serde_json::Value::String(sig.clone());
                }
                v
            }
        })
        .collect();
    serde_json::Value::Array(arr).to_string()
}

fn blocks_from_json(s: &str) -> Result<Vec<Block>> {
    let v: serde_json::Value = serde_json::from_str(s).context("isi pesan di DB bukan JSON")?;
    let arr = v.as_array().context("isi pesan di DB bukan array Block")?;
    let mut out = Vec::new();
    for b in arr {
        match b["type"].as_str() {
            Some("text") => out.push(Block::Text(
                b["text"].as_str().unwrap_or_default().to_string(),
            )),
            Some("image") => out.push(Block::Image {
                media_type: b["media_type"]
                    .as_str()
                    .unwrap_or("image/png")
                    .to_string(),
                data_base64: b["data_base64"].as_str().unwrap_or_default().to_string(),
            }),
            Some("tool_use") => out.push(Block::ToolUse {
                id: b["id"].as_str().unwrap_or_default().to_string(),
                name: b["name"].as_str().unwrap_or_default().to_string(),
                args: b["args"].clone(),
            }),
            Some("tool_result") => out.push(Block::ToolResult {
                id: b["id"].as_str().unwrap_or_default().to_string(),
                content: b["content"].as_str().unwrap_or_default().to_string(),
                is_error: b["is_error"].as_bool().unwrap_or(false),
            }),
            Some("reasoning") => out.push(Block::Reasoning {
                content: b["content"].as_str().unwrap_or_default().to_string(),
                signature: b["signature"].as_str().map(str::to_string),
            }),
            other => anyhow::bail!("tipe Block tidak dikenal di DB: {other:?}"),
        }
    }
    Ok(out)
}

impl Store {
    pub fn open() -> Result<Self> {
        Self::open_at(&db_path())
    }

    pub fn open_at(path: &std::path::Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("gagal membuat folder DB {}", parent.display()))?;
            }
        }
        let conn = Connection::open(path)
            .with_context(|| format!("gagal membuka DB sesi {}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        let _ = conn.execute_batch("PRAGMA busy_timeout = 5000;");
        let _ = conn.execute_batch("PRAGMA journal_mode = WAL;");
        conn.execute_batch(SCHEMA).context("gagal membuat skema sesi")?;
        let _ = conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_messages_session ON messages(session_id);
             CREATE INDEX IF NOT EXISTS idx_usage_session_ts ON usage(session_id, ts);
             CREATE INDEX IF NOT EXISTS idx_watches_status_chat ON job_watches(status, chat_id);",
        );
        migrate_memories_schema(&conn)?;
        migrate_usage_schema(&conn)?;
        migrate_review_schema(&conn)?;
        migrate_skill_usage_schema(&conn)?;
        init_fts_schema(&conn);
        Ok(Self {
            conn: Mutex::new(conn),
            pending_sessions: Mutex::new(HashMap::new()),
            in_flight_reviews: Arc::new(Mutex::new(HashSet::new())),
        })
    }

    /// Daftarkan sesi interaktif baru secara lazy (belum menulis row kosong ke SQLite
    /// sampai pesan/usage pertama dikirim — mencegah daftar `/resume` penuh sesi `0 msg`).
    pub fn register_lazy_session(
        &self,
        cwd: &str,
        provider: &str,
        model: &str,
        title: &str,
    ) -> String {
        let id = uuid::Uuid::new_v4().to_string();
        if let Ok(mut pending) = self.pending_sessions.lock() {
            pending.insert(
                id.clone(),
                PendingSessionMeta {
                    cwd: cwd.to_string(),
                    provider: provider.to_string(),
                    model: model.to_string(),
                    title: title.to_string(),
                },
            );
        }
        id
    }

    /// Pastikan sesi lazy sudah tercatat di tabel `sessions` sebelum menyimpan pesan/usage/judul.
    fn materialize_if_pending(&self, conn: &Connection, session_id: &str) -> Result<()> {
        let meta = self
            .pending_sessions
            .lock()
            .ok()
            .and_then(|mut map| map.remove(session_id));
        if let Some(m) = meta {
            conn.execute(
                "INSERT OR IGNORE INTO sessions (id, cwd, provider, model, created_at, title) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![session_id, m.cwd, m.provider, m.model, now(), m.title],
            )?;
        }
        Ok(())
    }

    /// Hapus 1 sesi beserta seluruh pesan & catatan usage-nya dari SQLite.
    pub fn delete_session(&self, session_id: &str) -> Result<bool> {
        if let Ok(mut pending) = self.pending_sessions.lock() {
            if pending.remove(session_id).is_some() {
                return Ok(true);
            }
        }
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let review_sid = format!("review:{session_id}");
        let signal_key = format!("pending_review_signal:{session_id}");
        tx.execute(
            "DELETE FROM messages WHERE session_id = ?1",
            rusqlite::params![session_id],
        )?;
        let _ = tx.execute(
            "DELETE FROM messages_fts WHERE session_id = ?1",
            rusqlite::params![session_id],
        );
        tx.execute(
            "DELETE FROM usage WHERE session_id = ?1 OR session_id = ?2",
            rusqlite::params![session_id, review_sid],
        )?;
        let _ = tx.execute(
            "DELETE FROM call_token_metrics WHERE session_id = ?1",
            rusqlite::params![session_id],
        );
        let _ = tx.execute(
            "DELETE FROM review_runs WHERE session_id = ?1",
            rusqlite::params![session_id],
        );
        let _ = tx.execute(
            "DELETE FROM review_proposals WHERE session_id = ?1",
            rusqlite::params![session_id],
        );
        let _ = tx.execute(
            "DELETE FROM review_backups WHERE session_id = ?1",
            rusqlite::params![session_id],
        );
        let _ = tx.execute(
            "DELETE FROM gateway_state WHERE key = ?1",
            rusqlite::params![signal_key],
        );
        let _ = tx.execute(
            "DELETE FROM session_read_files WHERE session_id = ?1",
            rusqlite::params![session_id],
        );
        let _ = tx.execute(
            "DELETE FROM session_checkpoints WHERE session_id = ?1",
            rusqlite::params![session_id],
        );
        let _ = tx.execute(
            "DELETE FROM session_env_facts WHERE session_id = ?1",
            rusqlite::params![session_id],
        );
        let _ = tx.execute(
            "DELETE FROM assistant_attempts WHERE session_id = ?1",
            rusqlite::params![session_id],
        );
        let _ = tx.execute(
            "DELETE FROM run_change_files WHERE run_id IN (SELECT run_id FROM run_changes WHERE session_id = ?1)",
            rusqlite::params![session_id],
        );
        let _ = tx.execute(
            "DELETE FROM run_changes WHERE session_id = ?1",
            rusqlite::params![session_id],
        );
        let _ = tx.execute(
            "DELETE FROM file_checkpoints WHERE session_id = ?1",
            rusqlite::params![session_id],
        );
        let n = tx.execute(
            "DELETE FROM sessions WHERE id = ?1",
            rusqlite::params![session_id],
        )?;
        tx.commit()?;
        Ok(n > 0)
    }

    /// Bersihkan sesi kosong lama (`0 msg` dengan judul placeholder) agar daftar `/resume` rapi.
    pub fn prune_empty_sessions(&self, cwd: &str, keep_session_id: &str) -> Result<usize> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let n = conn.execute(
            "DELETE FROM sessions WHERE cwd = ?1 AND id != ?2 \
             AND (title = '' OR title = '(sesi baru)') \
             AND NOT EXISTS (SELECT 1 FROM messages m WHERE m.session_id = sessions.id)",
            rusqlite::params![cwd, keep_session_id],
        )?;
        Ok(n)
    }

    /// Simpan 1 entri riwayat prompt untuk navigasi `↑`/`↓` lintas sesi di TUI.
    /// Melewati duplikat beruntun & menjaga maksimal 200 entri terbaru per folder.
    pub fn record_prompt_history(&self, cwd: &str, prompt: &str) -> Result<()> {
        let clean = prompt.trim();
        if clean.is_empty() {
            return Ok(());
        }
        // Jangan pernah simpan kredensial/token/API key atau perintah setup token di riwayat SQLite.
        let low = clean.to_ascii_lowercase();
        if low.starts_with("/telegram setup")
            || low.starts_with("/provider add")
            || low.starts_with("/provider preset")
            || crate::security::contains_secret(clean)
        {
            return Ok(());
        }
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let last: Option<String> = conn
            .query_row(
                "SELECT prompt FROM prompt_history WHERE cwd = ?1 ORDER BY id DESC LIMIT 1",
                rusqlite::params![cwd],
                |row| row.get(0),
            )
            .ok();
        if last.as_deref() == Some(clean) {
            return Ok(());
        }
        conn.execute(
            "INSERT INTO prompt_history (cwd, prompt, ts) VALUES (?1, ?2, ?3)",
            rusqlite::params![cwd, clean, now()],
        )?;
        let _ = conn.execute(
            "DELETE FROM prompt_history WHERE cwd = ?1 AND id NOT IN \
             (SELECT id FROM prompt_history WHERE cwd = ?1 ORDER BY id DESC LIMIT 200)",
            rusqlite::params![cwd],
        );
        Ok(())
    }

    /// Muat riwayat prompt tersimpan (urutan terlama -> terbaru) untuk navigasi `↑`/`↓`.
    pub fn load_prompt_history(&self, cwd: &str, limit: usize) -> Result<Vec<String>> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let mut stmt = conn.prepare(
            "SELECT prompt FROM prompt_history WHERE cwd = ?1 ORDER BY id DESC LIMIT ?2",
        )?;
        let mut rows: Vec<String> = stmt
            .query_map(rusqlite::params![cwd, limit as i64], |row| row.get(0))?
            .filter_map(|r| r.ok())
            .collect();
        rows.reverse();
        Ok(rows)
    }

    /// Catat rincian estimasi & aktual token 1 panggilan provider (Tahap 0).
    pub fn record_call_token_metric(&self, m: &CallTokenMetric) -> Result<()> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        self.materialize_if_pending(&conn, &m.session_id)?;
        conn.execute(
            "INSERT INTO call_token_metrics \
             (session_id, ts, model, est_system_tokens, est_tools_tokens, est_history_tokens, \
              est_tool_results_tokens, actual_input_tokens, actual_output_tokens, \
              active_tools_count, pruned_count, deduped_count) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            rusqlite::params![
                m.session_id,
                now(),
                m.model,
                m.est_system_tokens as i64,
                m.est_tools_tokens as i64,
                m.est_history_tokens as i64,
                m.est_tool_results_tokens as i64,
                m.actual_input_tokens as i64,
                m.actual_output_tokens as i64,
                m.active_tools_count as i64,
                m.pruned_count as i64,
                m.deduped_count as i64,
            ],
        )?;
        Ok(())
    }

    /// Tambahkan hitungan `pruned_count` dari gerbang prune pasca-tool pada baris metrik panggilan
    /// terakhir sesi ini (Masalah 4 v0.5.18) agar giliran penelanan itu sendiri tercatat > 0.
    pub fn add_latest_call_pruned_count(&self, session_id: &str, extra_pruned: usize) -> Result<()> {
        if extra_pruned == 0 {
            return Ok(());
        }
        let conn = self.conn.lock().expect("mutex store poisoned");
        conn.execute(
            "UPDATE call_token_metrics
             SET pruned_count = pruned_count + ?1
             WHERE id = (SELECT MAX(id) FROM call_token_metrics WHERE session_id = ?2)",
            rusqlite::params![extra_pruned as i64, session_id],
        )?;
        Ok(())
    }

    /// Ringkas metrik rincian token seluruh panggilan pada satu sesi (Tahap 0).
    pub fn session_token_metrics(&self, session_id: &str) -> Result<SessionTokenMetricsSummary> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let row = conn.query_row(
            "SELECT COUNT(*), \
                    COALESCE(AVG(est_system_tokens), 0), \
                    COALESCE(AVG(est_tools_tokens), 0), \
                    COALESCE(AVG(est_history_tokens), 0), \
                    COALESCE(AVG(est_tool_results_tokens), 0), \
                    COALESCE(SUM(actual_input_tokens), 0), \
                    COALESCE(SUM(actual_output_tokens), 0), \
                    COALESCE(SUM(pruned_count), 0), \
                    COALESCE(SUM(deduped_count), 0) \
             FROM call_token_metrics WHERE session_id = ?1",
            rusqlite::params![session_id],
            |r| {
                Ok(SessionTokenMetricsSummary {
                    calls: r.get::<_, i64>(0)?.max(0) as usize,
                    avg_system_tokens: r.get::<_, f64>(1)?.max(0.0).round() as usize,
                    avg_tools_tokens: r.get::<_, f64>(2)?.max(0.0).round() as usize,
                    avg_history_tokens: r.get::<_, f64>(3)?.max(0.0).round() as usize,
                    avg_tool_results_tokens: r.get::<_, f64>(4)?.max(0.0).round() as usize,
                    total_actual_input: r.get::<_, i64>(5)?.max(0) as u64,
                    total_actual_output: r.get::<_, i64>(6)?.max(0) as u64,
                    total_pruned: r.get::<_, i64>(7)?.max(0) as usize,
                    total_deduped: r.get::<_, i64>(8)?.max(0) as usize,
                })
            },
        )?;
        Ok(row)
    }

    /// Buat sesi baru; mengembalikan id sesi (uuid).
    pub fn create_session(
        &self,
        cwd: &str,
        provider: &str,
        model: &str,
        title: &str,
    ) -> Result<String> {
        let id = uuid::Uuid::new_v4().to_string();
        let conn = self.conn.lock().expect("mutex store poisoned");
        conn.execute(
            "INSERT INTO sessions (id, cwd, provider, model, created_at, title) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![id, cwd, provider, model, now(), title],
        )?;
        Ok(id)
    }

    /// Perbarui provider/model sesi (dipakai perintah /model).
    pub fn update_session_provider(&self, session_id: &str, provider: &str, model: &str) -> Result<()> {
        if let Ok(mut pending) = self.pending_sessions.lock() {
            if let Some(m) = pending.get_mut(session_id) {
                m.provider = provider.to_string();
                m.model = model.to_string();
                return Ok(());
            }
        }
        let conn = self.conn.lock().expect("mutex store poisoned");
        conn.execute(
            "UPDATE sessions SET provider = ?2, model = ?3 WHERE id = ?1",
            rusqlite::params![session_id, provider, model],
        )?;
        Ok(())
    }

    /// Perbarui judul sesi secara eksplisit atau otomatis dari konteks percakapan.
    pub fn update_session_title(&self, session_id: &str, title: &str) -> Result<()> {
        let clean = title.trim();
        if clean.is_empty() {
            return Ok(());
        }
        let conn = self.conn.lock().expect("mutex store poisoned");
        self.materialize_if_pending(&conn, session_id)?;
        conn.execute(
            "UPDATE sessions SET title = ?2 WHERE id = ?1",
            rusqlite::params![session_id, clean],
        )?;
        Ok(())
    }

    /// Hitung jumlah pesan tersimpan pada satu sesi.
    pub fn count_messages(&self, session_id: &str) -> Result<usize> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM messages WHERE session_id = ?1",
            rusqlite::params![session_id],
            |row| row.get(0),
        )?;
        Ok(n.max(0) as usize)
    }

    pub fn save_message(&self, session_id: &str, msg: &Message) -> Result<()> {
        // Redaksi secret pada seluruh blok teks/argumen tool sebelum ditulis ke SQLite & FTS5!
        let safe_blocks: Vec<Block> = msg
            .content
            .iter()
            .map(|b| match b {
                Block::Text(t) => Block::Text(crate::security::redact_secrets(t)),
                Block::ToolUse { id, name, args } => {
                    let raw = args.to_string();
                    let red = crate::security::redact_secrets(&raw);
                    let safe_args = if red == raw {
                        args.clone()
                    } else {
                        serde_json::from_str(&red).unwrap_or_else(|_| serde_json::json!({ "redacted": red }))
                    };
                    Block::ToolUse {
                        id: id.clone(),
                        name: name.clone(),
                        args: safe_args,
                    }
                }
                Block::ToolResult { id, content, is_error } => Block::ToolResult {
                    id: id.clone(),
                    content: crate::security::redact_secrets(content),
                    is_error: *is_error,
                },
                Block::Reasoning { content, signature } => Block::Reasoning {
                    content: crate::security::redact_secrets(content),
                    signature: signature.clone(),
                },
                other => other.clone(),
            })
            .collect();
        let content = blocks_to_json(&safe_blocks);
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        self.materialize_if_pending(&conn, session_id)?;
        conn.execute(
            "INSERT INTO messages (session_id, role, content, ts) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![session_id, role_str(msg.role), content, now()],
        )?;
        let msg_id = conn.last_insert_rowid();
        // Indeks FTS5 (Bagian 4A v0.5.6): bangun HANYA dari isi pesan tersimpan yang sudah teredaksi.
        if msg.role != Role::System {
            let searchable = extract_searchable_text_from_blocks(&safe_blocks);
            if !searchable.is_empty() {
                let _ = conn.execute(
                    "INSERT INTO messages_fts (session_id, message_id, role, content_text) VALUES (?1, ?2, ?3, ?4)",
                    rusqlite::params![session_id, msg_id, role_str(msg.role), searchable],
                );
            }
        }
        // Otomatis beri nama sesi sesuai konteks pesan user pertama yang substantif
        // bila judul sesi masih placeholder ("(sesi baru)" atau kosong).
        if msg.role == Role::User {
            let cur_title: Option<String> = conn
                .query_row(
                    "SELECT title FROM sessions WHERE id = ?1",
                    rusqlite::params![session_id],
                    |row| row.get(0),
                )
                .ok();
            if let Some(cur) = cur_title {
                if is_placeholder_title(&cur) {
                    if let Some(inferred) = infer_title_from_blocks(&safe_blocks) {
                        let _ = conn.execute(
                            "UPDATE sessions SET title = ?2 WHERE id = ?1",
                            rusqlite::params![session_id, inferred],
                        );
                    }
                }
            }
        }
        Ok(())
    }

    pub fn save_messages(&self, session_id: &str, msgs: &[Message]) -> Result<()> {
        for m in msgs {
            self.save_message(session_id, m)?;
        }
        Ok(())
    }

    /// Tempelkan teks penutup tambahan (mis. footer status verifikasi) ke pesan assistant
    /// terakhir milik `session_id` agar tidak menciptakan bubble/baris assistant kedua.
    pub fn append_text_to_last_assistant_message(
        &self,
        session_id: &str,
        suffix: &str,
    ) -> Result<bool> {
        let clean_suffix = crate::security::redact_secrets(suffix);
        if clean_suffix.trim().is_empty() {
            return Ok(false);
        }
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        self.materialize_if_pending(&conn, session_id)?;
        let last_row: Option<(i64, String)> = conn
            .query_row(
                "SELECT id, content FROM messages WHERE session_id = ?1 AND role = 'assistant' ORDER BY id DESC LIMIT 1",
                rusqlite::params![session_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .ok();
        let Some((msg_id, raw_json)) = last_row else {
            return Ok(false);
        };
        let mut blocks = blocks_from_json(&raw_json)?;
        match blocks.last_mut() {
            Some(Block::Text(t)) => t.push_str(&clean_suffix),
            _ => blocks.push(Block::Text(clean_suffix.trim_start_matches('\n').to_string())),
        }
        let updated_json = blocks_to_json(&blocks);
        conn.execute(
            "UPDATE messages SET content = ?2 WHERE id = ?1",
            rusqlite::params![msg_id, updated_json],
        )?;
        let _ = conn.execute(
            "DELETE FROM messages_fts WHERE message_id = ?1",
            rusqlite::params![msg_id],
        );
        let searchable = extract_searchable_text_from_blocks(&blocks);
        if !searchable.is_empty() {
            let _ = conn.execute(
                "INSERT INTO messages_fts (session_id, message_id, role, content_text) VALUES (?1, ?2, 'assistant', ?3)",
                rusqlite::params![session_id, msg_id, searchable],
            );
        }
        Ok(true)
    }

    /// Ganti isi tabel `messages` (dan sinkronkan `messages_fts`) milik `session_id` secara
    /// atomik dengan generasi riwayat hasil compaction/prune (port Hermes `commit_compaction`,
    /// v0.5.41) agar `selen resume` berikutnya tidak memuat ulang ribuan pesan mentah dan tidak
    /// mengulang compaction di setiap resume!
    pub fn replace_session_messages(&self, session_id: &str, msgs: &[Message]) -> Result<usize> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        self.materialize_if_pending(&conn, session_id)?;
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM messages WHERE session_id = ?1",
            rusqlite::params![session_id],
        )?;
        let _ = tx.execute(
            "DELETE FROM messages_fts WHERE session_id = ?1",
            rusqlite::params![session_id],
        );
        let ts = now();
        for msg in msgs {
            let safe_blocks: Vec<Block> = msg
                .content
                .iter()
                .map(|b| match b {
                    Block::Text(t) => Block::Text(crate::security::redact_secrets(t)),
                    Block::ToolUse { id, name, args } => {
                        let raw = args.to_string();
                        let red = crate::security::redact_secrets(&raw);
                        let safe_args = if red == raw {
                            args.clone()
                        } else {
                            serde_json::from_str(&red)
                                .unwrap_or_else(|_| serde_json::json!({ "redacted": red }))
                        };
                        Block::ToolUse {
                            id: id.clone(),
                            name: name.clone(),
                            args: safe_args,
                        }
                    }
                    Block::ToolResult {
                        id,
                        content,
                        is_error,
                    } => Block::ToolResult {
                        id: id.clone(),
                        content: crate::security::redact_secrets(content),
                        is_error: *is_error,
                    },
                    Block::Reasoning { content, signature } => Block::Reasoning {
                        content: crate::security::redact_secrets(content),
                        signature: signature.clone(),
                    },
                    other => other.clone(),
                })
                .collect();
            let content = blocks_to_json(&safe_blocks);
            tx.execute(
                "INSERT INTO messages (session_id, role, content, ts) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![session_id, role_str(msg.role), content, ts],
            )?;
            let msg_id = tx.last_insert_rowid();
            if msg.role != Role::System {
                let searchable = extract_searchable_text_from_blocks(&safe_blocks);
                if !searchable.is_empty() {
                    let _ = tx.execute(
                        "INSERT INTO messages_fts (session_id, message_id, role, content_text) VALUES (?1, ?2, ?3, ?4)",
                        rusqlite::params![session_id, msg_id, role_str(msg.role), searchable],
                    );
                }
            }
        }
        // v0.5.66: saat compaction atau `/rewind` menyusutkan riwayat pesan sesi,
        // sesuaikan watermark `covered_msg_count` pada `review_runs` agar tidak melebihi
        // panjang snapshot baru sehingga Selena Improvement tidak pernah terkunci permanen
        // di status `AlreadyReviewed` pasca-compaction.
        let _ = tx.execute(
            "UPDATE review_runs SET covered_msg_count = ?2 WHERE session_id = ?1 AND covered_msg_count > ?2",
            rusqlite::params![session_id, msgs.len() as i64],
        );
        tx.commit()?;
        Ok(msgs.len())
    }

    /// Buat cabang (`/fork`) sesi baru secara atomik dari `source_session_id` (`v0.5.51`).
    /// Menyalin metadata provider/model/cwd, riwayat pesan (opsional dipangkas hingga `keep_turns`
    /// giliran user sejati), indeks FTS5, serta `session_env_facts` ke sesi baru tanpa mengubah sesi sumber.
    pub fn fork_session(
        &self,
        source_session_id: &str,
        keep_turns: Option<usize>,
        new_title: Option<&str>,
    ) -> Result<(String, usize, String)> {
        let src_info = {
            let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
            self.materialize_if_pending(&conn, source_session_id)?;
            conn.query_row(
                "SELECT id, cwd, provider, model, created_at, title FROM sessions WHERE id = ?1",
                rusqlite::params![source_session_id],
                |row| {
                    Ok(SessionInfo {
                        id: row.get(0)?,
                        cwd: row.get(1)?,
                        provider: row.get(2)?,
                        model: row.get(3)?,
                        created_at: row.get(4)?,
                        title: row.get(5)?,
                    })
                },
            )
            .with_context(|| format!("sesi sumber '{source_session_id}' tidak ditemukan"))?
        };
        let loaded = self.load_messages(source_session_id)?;
        let selected = match keep_turns {
            Some(k) => crate::agent::context::slice_messages_to_turns(&loaded, k),
            None => loaded,
        };
        let title = new_title
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                let base = src_info.title.trim();
                if base.is_empty() {
                    "Cabang Sesi (fork)".to_string()
                } else if base.ends_with("(fork)") {
                    base.to_string()
                } else {
                    format!("{base} (fork)")
                }
            });
        let new_id = uuid::Uuid::new_v4().to_string();
        let ts = now();
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO sessions (id, cwd, provider, model, created_at, title) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![new_id, src_info.cwd, src_info.provider, src_info.model, ts, title],
        )?;
        for msg in &selected {
            let content = blocks_to_json(&msg.content);
            tx.execute(
                "INSERT INTO messages (session_id, role, content, ts) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![new_id, role_str(msg.role), content, ts],
            )?;
            let msg_id = tx.last_insert_rowid();
            if msg.role != Role::System {
                let searchable = extract_searchable_text_from_blocks(&msg.content);
                if !searchable.is_empty() {
                    let _ = tx.execute(
                        "INSERT INTO messages_fts (session_id, message_id, role, content_text) VALUES (?1, ?2, ?3, ?4)",
                        rusqlite::params![new_id, msg_id, role_str(msg.role), searchable],
                    );
                }
            }
        }
        // Salin fakta lingkungan terverifikasi agar sesi cabang tidak mengulang investigasi lingkungan.
        let _ = tx.execute(
            "INSERT OR IGNORE INTO session_env_facts (session_id, fact_key, fact_text, updated_at) \
             SELECT ?1, fact_key, fact_text, updated_at FROM session_env_facts WHERE session_id = ?2",
            rusqlite::params![new_id, source_session_id],
        );
        tx.commit()?;
        Ok((new_id, selected.len(), title))
    }

    /// Mundurkan sesi tersimpan di SQLite sebanyak `steps_back` giliran user sejati (`v0.5.51`).
    pub fn rewind_session(
        &self,
        session_id: &str,
        steps_back: usize,
    ) -> Result<crate::agent::context::RewindOutcome> {
        let mut msgs = self.load_messages(session_id)?;
        let outcome = crate::agent::context::rewind_messages(&mut msgs, steps_back);
        if outcome.removed_messages > 0 {
            self.replace_session_messages(session_id, &msgs)?;
        }
        Ok(outcome)
    }

    /// Muat ulang seluruh pesan sesi (urutan penyimpanan) untuk resume.
    pub fn load_messages(&self, session_id: &str) -> Result<Vec<Message>> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let mut stmt =
            conn.prepare("SELECT role, content FROM messages WHERE session_id = ?1 ORDER BY id")?;
        let rows = stmt.query_map(rusqlite::params![session_id], |row| {
            let role: String = row.get(0)?;
            let content: String = row.get(1)?;
            Ok((role, content))
        })?;
        let mut out = Vec::new();
        for r in rows {
            let (role, content) = r?;
            let blocks = blocks_from_json(&content)?;
            out.push(Message {
                role: role_from(&role),
                content: blocks,
            });
        }
        Ok(out)
    }

    fn query_sessions(&self, cwd: &str, limit: usize) -> Result<Vec<SessionInfo>> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, cwd, provider, model, created_at, title FROM sessions \
             WHERE cwd = ?1 ORDER BY created_at DESC, rowid DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(rusqlite::params![cwd, limit as i64], |row| {
            Ok(SessionInfo {
                id: row.get(0)?,
                cwd: row.get(1)?,
                provider: row.get(2)?,
                model: row.get(3)?,
                created_at: row.get(4)?,
                title: row.get(5)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Daftar sesi untuk satu cwd, terbaru dulu.
    /// Untuk sesi lama yang judulnya masih placeholder `"(sesi baru)"`, otomatis
    /// menyimpulkan judul kontekstual dari isi percakapan tersimpan & menyimpannya.
    pub fn list_sessions(&self, cwd: &str, limit: usize) -> Result<Vec<SessionInfo>> {
        let mut list = self.query_sessions(cwd, limit)?;
        for s in &mut list {
            if is_placeholder_title(&s.title) {
                if let Ok(msgs) = self.load_messages(&s.id) {
                    if let Some(inferred) = infer_session_title(&msgs) {
                        let _ = self.update_session_title(&s.id, &inferred);
                        s.title = inferred;
                    }
                }
            }
        }
        Ok(list)
    }

    /// Cari sesi berdasarkan nomor urut (`#1..=#10` atau `1..=10`) atau prefix ID sesi (termasuk prefix UUID numerik).
    pub fn resolve_session(
        &self,
        cwd: &str,
        target: &str,
        limit: usize,
    ) -> Result<SessionInfo> {
        let raw = target.trim();
        let explicit_index = raw.starts_with('#');
        let clean = raw.trim_start_matches('#').trim();
        if clean.is_empty() {
            anyhow::bail!("nomor atau ID sesi tidak boleh kosong");
        }
        let list = self.list_sessions(cwd, limit)?;
        if list.is_empty() {
            anyhow::bail!("belum ada sesi tersimpan untuk folder ini");
        }
        let is_all_digits = clean.chars().all(|c| c.is_ascii_digit());
        if is_all_digits {
            if let Ok(idx) = clean.parse::<usize>() {
                if idx >= 1 && idx <= list.len() {
                    return Ok(list[idx - 1].clone());
                }
                if explicit_index || idx == 0 {
                    anyhow::bail!(
                        "nomor sesi #{idx} di luar jangkauan (tersedia 1..={}). Ketik /resume untuk melihat daftar.",
                        list.len()
                    );
                }
            } else if explicit_index {
                anyhow::bail!("nomor sesi '{target}' tidak valid");
            }
            // P1.2: string angka panjang (mis. prefix UUID `70135330` yang kebetulan semua digit)
            // jatuh ke pencocokan prefix ID sebelum menolak!
        }
        if let Some(found) = list
            .into_iter()
            .find(|s| s.id == clean || s.id.starts_with(clean))
        {
            return Ok(found);
        }
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let escaped = clean
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let pattern = format!("{escaped}%");
        let mut stmt = conn.prepare(
            "SELECT id, cwd, provider, model, created_at, title FROM sessions \
             WHERE cwd = ?1 AND id LIKE ?2 ESCAPE '\\' ORDER BY created_at DESC, rowid DESC LIMIT 1",
        )?;
        let mut rows = stmt.query_map(rusqlite::params![cwd, pattern], |row| {
            Ok(SessionInfo {
                id: row.get(0)?,
                cwd: row.get(1)?,
                provider: row.get(2)?,
                model: row.get(3)?,
                created_at: row.get(4)?,
                title: row.get(5)?,
            })
        })?;
        if let Some(r) = rows.next() {
            return Ok(r?);
        }
        if is_all_digits {
            anyhow::bail!(
                "nomor/ID sesi '{target}' tidak ditemukan (daftar tersedia 1..={limit}). Ketik /resume untuk melihat daftar."
            );
        }
        anyhow::bail!("sesi '{target}' tidak ditemukan di folder ini. Ketik /resume untuk melihat 10 sesi terakhir.")
    }

    /// Sesi terakhir (terbaru) untuk cwd, untuk `selen resume`.
    pub fn latest_session(&self, cwd: &str) -> Result<Option<SessionInfo>> {
        Ok(self.list_sessions(cwd, 1)?.into_iter().next())
    }

    /// Cari sesi persis berdasarkan ID unik (lintas cwd / tanpa batas daftar 10 terakhir).
    pub fn session_by_id(&self, session_id: &str) -> Result<Option<SessionInfo>> {
        let clean = session_id.trim();
        if clean.is_empty() {
            return Ok(None);
        }
        let conn = self.conn.lock().expect("mutex store poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, cwd, provider, model, created_at, title FROM sessions WHERE id = ?1 LIMIT 1",
        )?;
        let mut rows = stmt.query_map(rusqlite::params![clean], |row| {
            Ok(SessionInfo {
                id: row.get(0)?,
                cwd: row.get(1)?,
                provider: row.get(2)?,
                model: row.get(3)?,
                created_at: row.get(4)?,
                title: row.get(5)?,
            })
        })?;
        match rows.next() {
            Some(r) => {
                let mut info = r?;
                drop(rows);
                drop(stmt);
                drop(conn);
                if is_placeholder_title(&info.title) {
                    if let Ok(msgs) = self.load_messages(&info.id) {
                        if let Some(inferred) = infer_session_title(&msgs) {
                            let _ = self.update_session_title(&info.id, &inferred);
                            info.title = inferred;
                        }
                    }
                }
                Ok(Some(info))
            }
            None => Ok(None),
        }
    }

    /// Daftar seluruh sesi lintas semua workspace (untuk `selen web` `/api/sessions?scope=all`),
    /// disertai jumlah pesan dan timestamp aktivitas terakhir.
    pub fn list_all_sessions_with_counts(&self, limit: usize) -> Result<Vec<(SessionInfo, usize, String)>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = conn.prepare(
            "SELECT s.id, s.cwd, s.provider, s.model, s.created_at, s.title, \
                    COUNT(m.id) AS msg_count, \
                    COALESCE(MAX(m.ts), s.created_at) AS last_ts \
             FROM sessions s \
             LEFT JOIN messages m ON m.session_id = s.id \
             GROUP BY s.id \
             ORDER BY last_ts DESC, s.rowid DESC \
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(rusqlite::params![limit as i64], |row| {
            Ok((
                SessionInfo {
                    id: row.get(0)?,
                    cwd: row.get(1)?,
                    provider: row.get(2)?,
                    model: row.get(3)?,
                    created_at: row.get(4)?,
                    title: row.get(5)?,
                },
                row.get::<_, i64>(6)?.max(0) as usize,
                row.get::<_, String>(7)?,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Ambil catatan `💾 Selena improvement: ...` non-kosong dari tabel `review_runs`
    /// untuk satu sesi tertentu (dipakai `selen web` saat memuat detail sesi).
    pub fn list_session_improvements(&self, session_id: &str) -> Result<Vec<(i64, String, String)>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = conn.prepare(
            "SELECT id, report_text, created_at FROM review_runs \
             WHERE session_id = ?1 AND trim(report_text) != '' \
             ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(rusqlite::params![session_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Ambil catatan `💾 Selena improvement: ...` beserta `covered_msg_count` agar Web UI dapat
    /// menempelkan setiap kartu improvement tepat di bawah pesan asisten pemicunya (bukan mengambang).
    pub fn list_session_improvements_with_coverage(
        &self,
        session_id: &str,
    ) -> Result<Vec<(i64, String, String, usize)>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = conn.prepare(
            "SELECT id, report_text, created_at, covered_msg_count FROM review_runs \
             WHERE session_id = ?1 AND trim(report_text) != '' \
             ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(rusqlite::params![session_id], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get::<_, i64>(3).unwrap_or(0).max(0) as usize,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Simpan sesi login Web UI server-side (hanya hash SHA-256 ID sesi + hash generasi token master).
    /// Audit S1: cookie tidak pernah memuat token master; logout & rotasi token langsung mencabut sesi.
    pub fn create_web_auth_session(
        &self,
        token_hash: &str,
        token_gen: &str,
        ttl_secs: i64,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let now_dt = chrono::Utc::now();
        let now_str = now_dt.to_rfc3339();
        let exp_str = (now_dt + chrono::Duration::seconds(ttl_secs.max(60))).to_rfc3339();
        conn.execute(
            "INSERT OR REPLACE INTO web_auth_sessions \
             (token_hash, token_gen, created_at, expires_at, last_seen_at, revoked) \
             VALUES (?1, ?2, ?3, ?4, ?3, 0)",
            rusqlite::params![token_hash, token_gen, now_str, exp_str],
        )?;
        // Bersihkan sesi kedaluwarsa/tercabut lama agar tabel tetap ramping.
        let _ = conn.execute(
            "DELETE FROM web_auth_sessions WHERE expires_at <= ?1",
            rusqlite::params![now_str],
        );
        Ok(())
    }

    /// Validasi hash cookie sesi terhadap tabel `web_auth_sessions` serta generasi token master aktif.
    pub fn validate_web_auth_session(
        &self,
        token_hash: &str,
        expected_token_gen: &str,
    ) -> Result<bool> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let row: Option<(String, String, i64)> = conn
            .query_row(
                "SELECT token_gen, expires_at, revoked FROM web_auth_sessions WHERE token_hash = ?1",
                rusqlite::params![token_hash],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .ok();
        let Some((stored_gen, expires_at, revoked)) = row else {
            return Ok(false);
        };
        if revoked != 0 || stored_gen != expected_token_gen {
            return Ok(false);
        }
        let now_dt = chrono::Utc::now();
        let valid_exp = chrono::DateTime::parse_from_rfc3339(&expires_at)
            .map(|dt| dt.with_timezone(&chrono::Utc) > now_dt)
            .unwrap_or(false);
        if !valid_exp {
            let _ = conn.execute(
                "DELETE FROM web_auth_sessions WHERE token_hash = ?1",
                rusqlite::params![token_hash],
            );
            return Ok(false);
        }
        let _ = conn.execute(
            "UPDATE web_auth_sessions SET last_seen_at = ?2 WHERE token_hash = ?1",
            rusqlite::params![token_hash, now_dt.to_rfc3339()],
        );
        Ok(true)
    }

    /// Cabut satu sesi Web UI di server (dipanggil pada `POST /api/auth/logout`).
    pub fn revoke_web_auth_session(&self, token_hash: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let changed = conn.execute(
            "UPDATE web_auth_sessions SET revoked = 1 WHERE token_hash = ?1",
            rusqlite::params![token_hash],
        )?;
        Ok(changed > 0)
    }

    /// Cabut seluruh sesi Web UI di server (dipanggil saat rotasi token akses web).
    pub fn revoke_all_web_auth_sessions(&self) -> Result<usize> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let changed = conn.execute("UPDATE web_auth_sessions SET revoked = 1 WHERE revoked = 0", [])?;
        Ok(changed)
    }

    /// Catat satu peristiwa pemuatan skill per sesi secara ringan & terstruktur (`v0.5.74`,
    /// kompatibilitas mundur — mendelegasikan ke `record_skill_load_detailed`).
    pub fn record_skill_load(
        &self,
        session_id: &str,
        skill_name: &str,
        source: &str,
        surface: &str,
        ref_path: Option<&str>,
        deduped: bool,
    ) -> Result<()> {
        self.record_skill_load_detailed(
            session_id,
            skill_name,
            source,
            surface,
            ref_path,
            deduped,
            0,
            0,
            false,
            1,
            1,
        )
    }

    /// Catat peristiwa pemuatan skill lengkap dengan `file_chars`, `delivered_chars`, dan metadata
    /// paginasi eksplisit (`v0.5.75`) agar keterutuhan isi skill terverifikasi langsung dari SQLite.
    #[allow(clippy::too_many_arguments)]
    pub fn record_skill_load_detailed(
        &self,
        session_id: &str,
        skill_name: &str,
        source: &str,
        surface: &str,
        ref_path: Option<&str>,
        deduped: bool,
        file_chars: usize,
        delivered_chars: usize,
        paginated: bool,
        part: usize,
        total_parts: usize,
    ) -> Result<()> {
        let sk = skill_name.trim();
        if sk.is_empty() {
            return Ok(());
        }
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            "INSERT INTO skill_usage_events \
             (session_id, skill_name, source, surface, ref_path, deduped, file_chars, delivered_chars, paginated, part, total_parts, ts) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            rusqlite::params![
                session_id,
                sk,
                source,
                surface,
                ref_path.filter(|p| !p.trim().is_empty()),
                if deduped { 1i64 } else { 0i64 },
                file_chars as i64,
                delivered_chars as i64,
                if paginated { 1i64 } else { 0i64 },
                part.max(1) as i64,
                total_parts.max(1) as i64,
                now()
            ],
        )?;
        Ok(())
    }

    /// Daftar peristiwa pemuatan skill pada satu sesi secara kronologis (`v0.5.74`–`v0.5.75`).
    pub fn list_session_skill_loads(&self, session_id: &str) -> Result<Vec<SkillUsageEvent>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = conn.prepare(
            "SELECT id, session_id, skill_name, source, surface, ref_path, deduped, \
                    file_chars, delivered_chars, paginated, part, total_parts, ts \
             FROM skill_usage_events WHERE session_id = ?1 ORDER BY id ASC",
        )?;
        let rows = stmt
            .query_map([session_id], |r| {
                Ok(SkillUsageEvent {
                    id: r.get(0)?,
                    session_id: r.get(1)?,
                    skill_name: r.get(2)?,
                    source: r.get(3)?,
                    surface: r.get(4)?,
                    ref_path: r.get(5)?,
                    deduped: r.get::<_, i64>(6)? != 0,
                    file_chars: r.get::<_, i64>(7)?.max(0) as usize,
                    delivered_chars: r.get::<_, i64>(8)?.max(0) as usize,
                    paginated: r.get::<_, i64>(9)? != 0,
                    part: r.get::<_, i64>(10)?.max(1) as usize,
                    total_parts: r.get::<_, i64>(11)?.max(1) as usize,
                    ts: r.get(12)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Agregat frekuensi & waktu muat terakhir tiap skill lintas sesi (bahan curator masa depan, `v0.5.74`).
    pub fn skill_usage_counts(&self) -> Result<Vec<(String, usize, String)>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = conn.prepare(
            "SELECT skill_name, COUNT(*) AS cnt, MAX(ts) AS last_ts \
             FROM skill_usage_events WHERE deduped = 0 \
             GROUP BY skill_name ORDER BY cnt DESC, skill_name ASC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?.max(0) as usize,
                    r.get::<_, String>(2)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn record_usage(
        &self,
        session_id: &str,
        model: &str,
        input_tokens: u64,
        output_tokens: u64,
    ) -> Result<()> {
        self.record_usage_with_kind(session_id, model, input_tokens, output_tokens, "main")
    }

    /// Catat pemakaian token dengan penanda jenis (`'main'`, `'fallback'`, `'review'`, `'cron'`).
    pub fn record_usage_with_kind(
        &self,
        session_id: &str,
        model: &str,
        input_tokens: u64,
        output_tokens: u64,
        kind: &str,
    ) -> Result<()> {
        self.record_usage_full(
            session_id,
            model,
            crate::providers::Usage {
                input_tokens,
                output_tokens,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            },
            kind,
        )
    }

    /// Catat pemakaian token lengkap termasuk `cache_read_tokens` & `cache_write_tokens` (Masalah 2 v0.5.19).
    pub fn record_usage_full(
        &self,
        session_id: &str,
        model: &str,
        usage: crate::providers::Usage,
        kind: &str,
    ) -> Result<()> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        if matches!(kind, "main" | "fallback") {
            self.materialize_if_pending(&conn, session_id)?;
        }
        conn.execute(
            "INSERT INTO usage (session_id, model, input_tokens, output_tokens, ts, kind, cache_read_tokens, cache_write_tokens) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            rusqlite::params![
                session_id,
                model,
                usage.input_tokens as i64,
                usage.output_tokens as i64,
                now(),
                kind,
                usage.cache_read_tokens as i64,
                usage.cache_write_tokens as i64,
            ],
        )?;
        Ok(())
    }

    /// Total `(cache_read_tokens, cache_write_tokens)` untuk satu sesi (Masalah 2 v0.5.19).
    pub fn total_cache_usage(&self, session_id: &str) -> Result<(u64, u64)> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let (cr, cw): (Option<i64>, Option<i64>) = conn.query_row(
            "SELECT SUM(cache_read_tokens), SUM(cache_write_tokens) FROM usage WHERE session_id = ?1",
            rusqlite::params![session_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        Ok((
            cr.unwrap_or(0).max(0) as u64,
            cw.unwrap_or(0).max(0) as u64,
        ))
    }

    /// Catat biaya token Selena Improvement secara TERPISAH dari jalur utama (`kind = 'review'`).
    pub fn record_review_usage(
        &self,
        orig_session_id: &str,
        model: &str,
        input_tokens: u64,
        output_tokens: u64,
    ) -> Result<()> {
        self.record_review_usage_full(
            orig_session_id,
            model,
            crate::providers::Usage {
                input_tokens,
                output_tokens,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            },
        )
    }

    /// Catat biaya token Selena Improvement lengkap beserta `cache_read_tokens` & `cache_write_tokens` (v0.5.24).
    pub fn record_review_usage_full(
        &self,
        orig_session_id: &str,
        model: &str,
        usage: crate::providers::Usage,
    ) -> Result<()> {
        let review_sid = format!("review:{orig_session_id}");
        let conn = self.conn.lock().expect("mutex store poisoned");
        conn.execute(
            "INSERT INTO usage (session_id, model, input_tokens, output_tokens, ts, kind, cache_read_tokens, cache_write_tokens) \
             VALUES (?1, ?2, ?3, ?4, ?5, 'review', ?6, ?7)",
            rusqlite::params![
                review_sid,
                model,
                usage.input_tokens as i64,
                usage.output_tokens as i64,
                now(),
                usage.cache_read_tokens as i64,
                usage.cache_write_tokens as i64
            ],
        )?;
        Ok(())
    }

    /// Ringkasan biaya token review (total_in, total_out, jumlah_jalan) untuk satu sesi asal.
    pub fn review_usage_for_session(&self, orig_session_id: &str) -> Result<(u64, u64, usize)> {
        let review_sid = format!("review:{orig_session_id}");
        let conn = self.conn.lock().expect("mutex store poisoned");
        let (i, o, n): (Option<i64>, Option<i64>, i64) = conn.query_row(
            "SELECT SUM(input_tokens), SUM(output_tokens), COUNT(*) FROM usage WHERE session_id = ?1 AND kind = 'review'",
            rusqlite::params![review_sid],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        Ok((
            i.unwrap_or(0).max(0) as u64,
            o.unwrap_or(0).max(0) as u64,
            n.max(0) as usize,
        ))
    }

    /// Daftar catatan biaya token background review terbaru dari tabel `usage` (`kind = 'review'`).
    pub fn list_review_usage(&self, limit: usize) -> Result<Vec<(String, String, u64, u64, String)>> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let mut stmt = conn.prepare(
            "SELECT session_id, model, input_tokens, output_tokens, ts FROM usage \
             WHERE kind = 'review' ORDER BY id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(rusqlite::params![limit as i64], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?.max(0) as u64,
                r.get::<_, i64>(3)?.max(0) as u64,
                r.get::<_, String>(4)?,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Total (input, output) token satu sesi.
    pub fn total_usage(&self, session_id: &str) -> Result<(u64, u64)> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let (i, o): (Option<i64>, Option<i64>) = conn.query_row(
            "SELECT SUM(input_tokens), SUM(output_tokens) FROM usage WHERE session_id = ?1",
            rusqlite::params![session_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        Ok((
            i.unwrap_or(0).max(0) as u64,
            o.unwrap_or(0).max(0) as u64,
        ))
    }

    /// Ringkasan pemakaian token & prompt cache per model dalam satu sesi (v0.5.55).
    pub fn usage_by_model(&self, session_id: &str) -> Result<Vec<ModelUsageSummary>> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let mut stmt = conn.prepare(
            "SELECT model, COUNT(*), SUM(input_tokens), SUM(output_tokens), \
                    SUM(cache_read_tokens), SUM(cache_write_tokens) \
             FROM usage WHERE session_id = ?1 \
             GROUP BY model ORDER BY SUM(input_tokens) DESC",
        )?;
        let rows = stmt.query_map(rusqlite::params![session_id], |r| {
            Ok(ModelUsageSummary {
                model: r.get::<_, String>(0)?,
                calls: r.get::<_, i64>(1)?.max(0) as usize,
                input_tokens: r.get::<_, Option<i64>>(2)?.unwrap_or(0).max(0) as u64,
                output_tokens: r.get::<_, Option<i64>>(3)?.unwrap_or(0).max(0) as u64,
                cache_read_tokens: r.get::<_, Option<i64>>(4)?.unwrap_or(0).max(0) as u64,
                cache_write_tokens: r.get::<_, Option<i64>>(5)?.unwrap_or(0).max(0) as u64,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    // ---------- Checkpoint Berkas Disk Persisten Per Giliran (/undo, v0.5.55) ----------

    /// Simpan snapshot isi berkas SEBELUM dimodifikasi oleh `write_file`/`edit_file` pada giliran aktif.
    /// Hanya menyimpan sentuhan pertama per `(session_id, turn_id, path)` agar `/undo` selalu memulihkan
    /// kondisi tepat sebelum giliran itu berjalan, meskipun berkas diedit berkali-kali dalam satu giliran.
    pub fn record_file_checkpoint(
        &self,
        session_id: &str,
        abs_path: &std::path::Path,
        rel_path: &str,
        prev_content: Option<&[u8]>,
    ) -> Result<()> {
        const MAX_CHECKPOINT_BYTES: usize = 2 * 1024 * 1024; // 2 MB per berkas
        const MAX_CHECKPOINT_TURNS: i64 = 40;
        if crate::security::is_secret_file(abs_path) {
            return Ok(());
        }
        if let Some(bytes) = prev_content {
            if bytes.len() > MAX_CHECKPOINT_BYTES {
                return Ok(());
            }
        }
        let canon = crate::security::normalize_sandbox_path(abs_path)
            .to_string_lossy()
            .to_string();
        let conn = self.conn.lock().expect("mutex store poisoned");
        let turn_id: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(id), 0) FROM messages WHERE session_id = ?1 AND role = 'user'",
                rusqlite::params![session_id],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let existed: i64 = if prev_content.is_some() { 1 } else { 0 };
        conn.execute(
            "INSERT OR IGNORE INTO file_checkpoints \
             (session_id, turn_id, path, rel_path, existed, prev_content, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            rusqlite::params![
                session_id,
                turn_id,
                canon,
                rel_path,
                existed,
                prev_content,
                now()
            ],
        )?;
        // Pangkas giliran checkpoint tertua bila melebihi 40 giliran per sesi agar SQLite tetap ramping.
        let _ = conn.execute(
            "DELETE FROM file_checkpoints \
             WHERE session_id = ?1 AND turn_id NOT IN (\
                SELECT DISTINCT turn_id FROM file_checkpoints \
                WHERE session_id = ?1 ORDER BY turn_id DESC LIMIT ?2\
             )",
            rusqlite::params![session_id, MAX_CHECKPOINT_TURNS],
        );
        Ok(())
    }

    /// Ambil ID baris pesan `user` terbaru untuk sebuah sesi (dipakai penanda `turn_id`).
    pub fn latest_user_message_id(&self, session_id: &str) -> Result<i64> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let id: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(id), 0) FROM messages WHERE session_id = ?1 AND role = 'user'",
                rusqlite::params![session_id],
                |r| r.get(0),
            )
            .unwrap_or(0);
        Ok(id)
    }

    /// Jumlah giliran checkpoint berkas disk yang masih dapat di-`/undo` untuk satu sesi.
    pub fn file_checkpoint_count(&self, session_id: &str) -> Result<usize> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let cnt: i64 = conn.query_row(
            "SELECT COUNT(DISTINCT turn_id) FROM file_checkpoints WHERE session_id = ?1",
            rusqlite::params![session_id],
            |r| r.get(0),
        )?;
        Ok(cnt.max(0) as usize)
    }

    /// Pulihkan semua berkas pada giliran checkpoint terakhir ke keadaan tepat sebelum giliran tersebut.
    /// Jika `allowed_root` diberikan, setiap target diverifikasi tetap berada di dalam workspace tersebut.
    pub fn undo_last_file_checkpoint(
        &self,
        session_id: &str,
        allowed_root: Option<&std::path::Path>,
    ) -> Result<Option<FileUndoReport>> {
        let (max_turn, rows) = {
            let conn = self.conn.lock().expect("mutex store poisoned");
            let max_turn: Option<i64> = conn.query_row(
                "SELECT MAX(turn_id) FROM file_checkpoints WHERE session_id = ?1",
                rusqlite::params![session_id],
                |r| r.get(0),
            )?;
            let Some(turn_id) = max_turn else {
                return Ok(None);
            };
            let mut stmt = conn.prepare(
                "SELECT path, rel_path, existed, prev_content FROM file_checkpoints \
                 WHERE session_id = ?1 AND turn_id = ?2 ORDER BY id DESC",
            )?;
            let mapped = stmt.query_map(rusqlite::params![session_id, turn_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)? != 0,
                    r.get::<_, Option<Vec<u8>>>(3)?,
                ))
            })?;
            let mut items = Vec::new();
            for row in mapped {
                items.push(row?);
            }
            (turn_id, items)
        };

        let root_norm = allowed_root.map(crate::security::normalize_sandbox_path);
        let mut restored = Vec::new();
        let mut removed = Vec::new();
        for (path_s, rel_path, existed, prev_content) in rows {
            let p = std::path::PathBuf::from(&path_s);
            if crate::security::is_secret_file(&p) {
                continue;
            }
            if let Some(ref root) = root_norm {
                let norm_p = crate::security::normalize_sandbox_path(&p);
                if !norm_p.starts_with(root) {
                    continue;
                }
            }
            if existed {
                if let Some(parent) = p.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                std::fs::write(&p, prev_content.unwrap_or_default())?;
                restored.push(rel_path);
            } else {
                if p.exists() {
                    let _ = std::fs::remove_file(&p);
                }
                removed.push(rel_path);
            }
        }

        let remaining_turns = {
            let conn = self.conn.lock().expect("mutex store poisoned");
            conn.execute(
                "DELETE FROM file_checkpoints WHERE session_id = ?1 AND turn_id = ?2",
                rusqlite::params![session_id, max_turn],
            )?;
            let cnt: i64 = conn.query_row(
                "SELECT COUNT(DISTINCT turn_id) FROM file_checkpoints WHERE session_id = ?1",
                rusqlite::params![session_id],
                |r| r.get(0),
            )?;
            cnt.max(0) as usize
        };

        Ok(Some(FileUndoReport {
            turn_id: max_turn,
            restored,
            removed,
            remaining_turns,
        }))
    }

    // ---------- Perubahan Berkas Per Run, Diff & Pemulihan Atomik (v0.5.77) ----------

    /// Simpan catatan perubahan berkas + snapshot sebelum/sesudah untuk satu run ke SQLite.
    /// Kebijakan retensi selaras `file_checkpoints`: maks `MAX_RUN_CHANGES_PER_SESSION` (40) run
    /// terbaru per sesi & maks `MAX_CHANGE_SNAPSHOT_BYTES` (2 MB) konten blob per berkas.
    pub fn save_run_changes(&self, record: &crate::run_changes::RunChangeRecord) -> Result<()> {
        use crate::run_changes::{MAX_CHANGE_SNAPSHOT_BYTES, MAX_RUN_CHANGES_PER_SESSION};
        if record.files.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock().expect("mutex store poisoned");
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO run_changes \
             (run_id, session_id, turn_id, cwd, file_count, added_lines, removed_lines, restored_at, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8)",
            rusqlite::params![
                record.run_id,
                record.session_id,
                record.turn_id,
                record.cwd,
                record.file_count as i64,
                record.added_lines as i64,
                record.removed_lines as i64,
                record.created_at,
            ],
        )?;
        tx.execute(
            "DELETE FROM run_change_files WHERE run_id = ?1",
            rusqlite::params![record.run_id],
        )?;
        for f in &record.files {
            let before_blob = f
                .before_content
                .as_deref()
                .filter(|b| b.len() <= MAX_CHANGE_SNAPSHOT_BYTES);
            let after_blob = f
                .after_content
                .as_deref()
                .filter(|b| b.len() <= MAX_CHANGE_SNAPSHOT_BYTES);
            tx.execute(
                "INSERT OR REPLACE INTO run_change_files \
                 (run_id, rel_path, abs_path, status, is_binary, added_lines, removed_lines, \
                  before_size, after_size, before_existed, before_content, after_content) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                rusqlite::params![
                    record.run_id,
                    f.rel_path,
                    f.abs_path,
                    f.status.as_str(),
                    if f.is_binary { 1i64 } else { 0i64 },
                    f.added_lines as i64,
                    f.removed_lines as i64,
                    f.before_size as i64,
                    f.after_size as i64,
                    if f.before_existed { 1i64 } else { 0i64 },
                    before_blob,
                    after_blob,
                ],
            )?;
        }
        // Kebijakan retensi: pangkas run tertua per sesi di luar 40 run terakhir.
        let _ = tx.execute(
            "DELETE FROM run_change_files WHERE run_id IN (\
                SELECT run_id FROM run_changes \
                WHERE session_id = ?1 AND run_id NOT IN (\
                    SELECT run_id FROM run_changes WHERE session_id = ?1 \
                    ORDER BY created_at DESC, rowid DESC LIMIT ?2\
                )\
            )",
            rusqlite::params![record.session_id, MAX_RUN_CHANGES_PER_SESSION],
        );
        let _ = tx.execute(
            "DELETE FROM run_changes \
             WHERE session_id = ?1 AND run_id NOT IN (\
                SELECT run_id FROM run_changes WHERE session_id = ?1 \
                ORDER BY created_at DESC, rowid DESC LIMIT ?2\
             )",
            rusqlite::params![record.session_id, MAX_RUN_CHANGES_PER_SESSION],
        );
        tx.commit()?;
        Ok(())
    }

    fn load_run_change_files_locked(
        conn: &Connection,
        run_id: &str,
    ) -> Result<Vec<crate::run_changes::RunFileChangeSummary>> {
        let mut stmt = conn.prepare(
            "SELECT rel_path, status, is_binary, added_lines, removed_lines, before_size, after_size \
             FROM run_change_files WHERE run_id = ?1 ORDER BY rel_path ASC",
        )?;
        let rows = stmt.query_map(rusqlite::params![run_id], |r| {
            Ok(crate::run_changes::RunFileChangeSummary {
                rel_path: r.get(0)?,
                status: crate::run_changes::FileChangeStatus::from_db(&r.get::<_, String>(1)?),
                is_binary: r.get::<_, i64>(2)? != 0,
                added_lines: r.get::<_, i64>(3)?.max(0) as usize,
                removed_lines: r.get::<_, i64>(4)?.max(0) as usize,
                before_size: r.get::<_, i64>(5)?.max(0) as u64,
                after_size: r.get::<_, i64>(6)?.max(0) as u64,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Ambil ringkasan perubahan berkas untuk satu `run_id` tertentu.
    pub fn get_run_change_summary(
        &self,
        run_id: &str,
    ) -> Result<Option<crate::run_changes::RunChangeSummary>> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let header: Option<(String, String, i64, String, i64, i64, i64, Option<String>, String)> = conn
            .query_row(
                "SELECT run_id, session_id, turn_id, cwd, file_count, added_lines, removed_lines, restored_at, created_at \
                 FROM run_changes WHERE run_id = ?1",
                rusqlite::params![run_id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                        r.get(8)?,
                    ))
                },
            )
            .optional()?;
        let Some((rid, sid, turn_id, cwd, fc, add, rem, restored_at, created_at)) = header else {
            return Ok(None);
        };
        let files = Self::load_run_change_files_locked(&conn, &rid)?;
        Ok(Some(crate::run_changes::RunChangeSummary {
            run_id: rid,
            session_id: sid,
            turn_id,
            cwd,
            file_count: fc.max(0) as usize,
            added_lines: add.max(0) as usize,
            removed_lines: rem.max(0) as usize,
            restored_at,
            created_at,
            files,
        }))
    }

    /// Daftar seluruh run perubahan berkas dalam satu sesi (terlama -> terbaru).
    pub fn list_session_run_changes(
        &self,
        session_id: &str,
    ) -> Result<Vec<crate::run_changes::RunChangeSummary>> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let mut stmt = conn.prepare(
            "SELECT run_id, session_id, turn_id, cwd, file_count, added_lines, removed_lines, restored_at, created_at \
             FROM run_changes WHERE session_id = ?1 ORDER BY created_at ASC, rowid ASC",
        )?;
        let headers: Vec<(String, String, i64, String, i64, i64, i64, Option<String>, String)> = stmt
            .query_map(rusqlite::params![session_id], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut out = Vec::with_capacity(headers.len());
        for (rid, sid, turn_id, cwd, fc, add, rem, restored_at, created_at) in headers {
            let files = Self::load_run_change_files_locked(&conn, &rid)?;
            out.push(crate::run_changes::RunChangeSummary {
                run_id: rid,
                session_id: sid,
                turn_id,
                cwd,
                file_count: fc.max(0) as usize,
                added_lines: add.max(0) as usize,
                removed_lines: rem.max(0) as usize,
                restored_at,
                created_at,
                files,
            });
        }
        Ok(out)
    }

    /// Ambil run perubahan berkas paling baru untuk sebuah sesi.
    pub fn latest_session_run_changes(
        &self,
        session_id: &str,
    ) -> Result<Option<crate::run_changes::RunChangeSummary>> {
        let latest_id: Option<String> = {
            let conn = self.conn.lock().expect("mutex store poisoned");
            conn.query_row(
                "SELECT run_id FROM run_changes WHERE session_id = ?1 ORDER BY created_at DESC, rowid DESC LIMIT 1",
                rusqlite::params![session_id],
                |r| r.get(0),
            )
            .optional()?
        };
        match latest_id {
            Some(rid) => self.get_run_change_summary(&rid),
            None => Ok(None),
        }
    }

    /// Ambil run perubahan berkas paling baru yang BELUM dipulihkan (`restored_at IS NULL`) untuk satu sesi (`v0.5.78`).
    /// Dipakai oleh `/undo` (CLI, TUI, Telegram, & Web) agar seluruh jalur pemulihan membaca
    /// satu sumber kebenaran yang identik dengan panel web (`run_changes` / `run_change_files`),
    /// termasuk memulihkan berkas yang dihapus lewat `run_shell` secara byte-identik.
    pub fn latest_unrestored_run_changes(
        &self,
        session_id: &str,
    ) -> Result<Option<crate::run_changes::RunChangeSummary>> {
        let latest_id: Option<String> = {
            let conn = self.conn.lock().expect("mutex store poisoned");
            conn.query_row(
                "SELECT run_id FROM run_changes WHERE session_id = ?1 AND restored_at IS NULL ORDER BY created_at DESC, rowid DESC LIMIT 1",
                rusqlite::params![session_id],
                |r| r.get(0),
            )
            .optional()?
        };
        match latest_id {
            Some(rid) => self.get_run_change_summary(&rid),
            None => Ok(None),
        }
    }

    /// Jumlah run perubahan berkas yang masih dapat dipulihkan (`restored_at IS NULL`) pada satu sesi (`v0.5.83`).
    pub fn unrestored_run_changes_count(&self, session_id: &str) -> Result<usize> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let cnt: i64 = conn.query_row(
            "SELECT COUNT(*) FROM run_changes WHERE session_id = ?1 AND restored_at IS NULL",
            rusqlite::params![session_id],
            |r| r.get(0),
        )?;
        Ok(cnt.max(0) as usize)
    }

    /// Hitung unified diff untuk satu berkas (`rel_path`) di dalam `run_id`.
    pub fn get_run_file_diff(
        &self,
        run_id: &str,
        rel_path: &str,
    ) -> Result<Option<crate::run_changes::RunFileDiff>> {
        let norm = rel_path
            .trim()
            .replace('\\', "/")
            .trim_start_matches("./")
            .trim_start_matches('/')
            .to_string();
        let row: Option<(String, String, i64, i64, i64, i64, i64, Option<Vec<u8>>, Option<Vec<u8>>)> = {
            let conn = self.conn.lock().expect("mutex store poisoned");
            conn.query_row(
                "SELECT rel_path, status, is_binary, added_lines, removed_lines, \
                        before_size, after_size, before_content, after_content \
                 FROM run_change_files WHERE run_id = ?1 AND rel_path = ?2",
                rusqlite::params![run_id, norm],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                        r.get(8)?,
                    ))
                },
            )
            .optional()?
        };
        let Some((rp, st_s, is_bin_i, add, rem, bsz, asz, before_c, after_c)) = row else {
            return Ok(None);
        };
        let status = crate::run_changes::FileChangeStatus::from_db(&st_s);
        let is_binary = is_bin_i != 0;
        let (diff, truncated) = if is_binary {
            (None, false)
        } else {
            crate::run_changes::build_unified_diff_for_file(
                before_c.as_deref(),
                after_c.as_deref(),
                &rp,
                status,
                crate::run_changes::DEFAULT_DIFF_MAX_CHARS,
            )
        };
        Ok(Some(crate::run_changes::RunFileDiff {
            run_id: run_id.to_string(),
            rel_path: rp,
            status,
            is_binary,
            added_lines: add.max(0) as usize,
            removed_lines: rem.max(0) as usize,
            before_size: bsz.max(0) as u64,
            after_size: asz.max(0) as u64,
            diff,
            truncated,
        }))
    }

    /// Pulihkan seluruh berkas pada `run_id` kembali byte-identik ke snapshot sebelum run berjalan:
    /// - berkas diubah (`modified`) ditulis ulang dengan `before_content`
    /// - berkas terhapus (`deleted`) dibuat ulang bersama direktori induknya dengan `before_content`
    /// - berkas baru (`added`) dihapus beserta direktori kosong buatannya di dalam workspace
    pub fn restore_run_changes(
        &self,
        run_id: &str,
        allowed_root: Option<&std::path::Path>,
    ) -> Result<crate::run_changes::RunRestoreReport> {
        let (session_id, run_cwd, already_restored, rows) = {
            let conn = self.conn.lock().expect("mutex store poisoned");
            let header: Option<(String, String, Option<String>)> = conn
                .query_row(
                    "SELECT session_id, cwd, restored_at FROM run_changes WHERE run_id = ?1",
                    rusqlite::params![run_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let Some((sid, cwd, restored_at)) = header else {
                anyhow::bail!("Catatan perubahan untuk run '{run_id}' tidak ditemukan.");
            };
            let mut stmt = conn.prepare(
                "SELECT rel_path, abs_path, status, before_existed, before_content \
                 FROM run_change_files WHERE run_id = ?1 ORDER BY rel_path ASC",
            )?;
            let mapped = stmt.query_map(rusqlite::params![run_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)? != 0,
                    r.get::<_, Option<Vec<u8>>>(4)?,
                ))
            })?;
            let mut items = Vec::new();
            for row in mapped {
                items.push(row?);
            }
            (sid, cwd, restored_at, items)
        };

        if let Some(ts) = already_restored {
            anyhow::bail!("Run '{run_id}' sudah dipulihkan sebelumnya pada {ts}.");
        }

        let effective_root = allowed_root
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(|| std::path::PathBuf::from(&run_cwd));
        let root_norm = crate::security::normalize_sandbox_path(&effective_root);

        let mut restored_files = Vec::new();
        let mut recreated_files = Vec::new();
        let mut removed_files = Vec::new();
        let mut skipped_files = Vec::new();

        for (rel_path, abs_path_s, status_s, before_existed, before_content) in rows {
            // Prioritaskan resolusi aman berbasis `effective_root.join(rel_path)` agar tidak keluar sandbox.
            let candidate = if !rel_path.is_empty() && !rel_path.contains("..") {
                effective_root.join(rel_path.replace('/', std::path::MAIN_SEPARATOR_STR))
            } else {
                std::path::PathBuf::from(&abs_path_s)
            };
            let norm_p = crate::security::normalize_sandbox_path(&candidate);
            if !norm_p.starts_with(&root_norm) || crate::security::is_secret_file(&norm_p) {
                skipped_files.push(rel_path);
                continue;
            }
            let status = crate::run_changes::FileChangeStatus::from_db(&status_s);
            if before_existed {
                let Some(bytes) = before_content else {
                    skipped_files.push(rel_path);
                    continue;
                };
                if let Some(parent) = norm_p.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&norm_p, bytes)?;
                if status == crate::run_changes::FileChangeStatus::Deleted {
                    recreated_files.push(rel_path);
                } else {
                    restored_files.push(rel_path);
                }
            } else {
                if norm_p.exists() {
                    let _ = std::fs::remove_file(&norm_p);
                }
                // Bersihkan direktori induk kosong yang dibuat selama run (berhenti sebelum `root_norm`).
                let mut cur = norm_p.parent().map(|p| p.to_path_buf());
                while let Some(dir) = cur {
                    if dir == root_norm || !dir.starts_with(&root_norm) {
                        break;
                    }
                    let is_empty = std::fs::read_dir(&dir)
                        .ok()
                        .map(|mut rd| rd.next().is_none())
                        .unwrap_or(false);
                    if is_empty {
                        let _ = std::fs::remove_dir(&dir);
                        cur = dir.parent().map(|p| p.to_path_buf());
                    } else {
                        break;
                    }
                }
                removed_files.push(rel_path);
            }
        }

        let restored_at = now();
        {
            let conn = self.conn.lock().expect("mutex store poisoned");
            conn.execute(
                "UPDATE run_changes SET restored_at = ?1 WHERE run_id = ?2",
                rusqlite::params![restored_at, run_id],
            )?;
            // Segarkan pelacak baca sesi agar giliran lanjutan membaca ulang isi hasil pemulihan.
            let _ = conn.execute(
                "DELETE FROM session_read_files WHERE session_id = ?1",
                rusqlite::params![session_id],
            );
        }

        Ok(crate::run_changes::RunRestoreReport {
            run_id: run_id.to_string(),
            restored_files,
            recreated_files,
            removed_files,
            skipped_files,
            restored_at,
        })
    }

    // ---------- Memori Proyek & Global Terstruktur (/memory, Tahap 2) ----------

    pub fn add_memory(&self, scope: &str, content: &str) -> Result<i64> {
        self.add_memory_categorized(scope, "general", content)
    }

    pub fn add_memory_categorized(
        &self,
        scope: &str,
        category: &str,
        content: &str,
    ) -> Result<i64> {
        let clean = validate_memory_content(content)?;
        let cat = normalize_memory_category(category);
        let ts = now();
        let conn = self.conn.lock().expect("mutex store poisoned");
        conn.execute(
            "INSERT INTO memories (scope, category, content, ts, updated_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![scope, cat, clean, ts, ts],
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// Perbarui isi (dan opsional kategori) memori yang sudah ada.
    pub fn update_memory(
        &self,
        id: i64,
        category: Option<&str>,
        content: &str,
    ) -> Result<bool> {
        let clean = validate_memory_content(content)?;
        let ts = now();
        let conn = self.conn.lock().expect("mutex store poisoned");
        let affected = if let Some(cat) = category {
            let norm = normalize_memory_category(cat);
            conn.execute(
                "UPDATE memories SET category = ?2, content = ?3, updated_at = ?4 WHERE id = ?1",
                rusqlite::params![id, norm, clean, ts],
            )?
        } else {
            conn.execute(
                "UPDATE memories SET content = ?2, updated_at = ?3 WHERE id = ?1",
                rusqlite::params![id, clean, ts],
            )?
        };
        Ok(affected > 0)
    }

    /// Ambil memori untuk `cwd` ini + memori `"global"`, terbaru dulu.
    pub fn list_memories(&self, cwd: &str, limit: usize) -> Result<Vec<MemoryItem>> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, scope, category, content, ts, updated_at FROM memories \
             WHERE scope = 'global' OR scope = ?1 \
             ORDER BY id DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(rusqlite::params![cwd, limit as i64], |row| {
            let ts: String = row.get(4)?;
            let upd: String = row.get::<_, String>(5).unwrap_or_default();
            Ok(MemoryItem {
                id: row.get(0)?,
                scope: row.get(1)?,
                category: row.get::<_, String>(2).unwrap_or_else(|_| "general".to_string()),
                content: row.get(3)?,
                created_at: ts.clone(),
                updated_at: if upd.is_empty() { ts } else { upd },
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Ambil memori untuk kategori tertentu (`cwd` + `"global"`).
    pub fn list_memories_by_category(
        &self,
        cwd: &str,
        category: &str,
        limit: usize,
    ) -> Result<Vec<MemoryItem>> {
        let cat = normalize_memory_category(category);
        let conn = self.conn.lock().expect("mutex store poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, scope, category, content, ts, updated_at FROM memories \
             WHERE (scope = 'global' OR scope = ?1) AND category = ?2 \
             ORDER BY id DESC LIMIT ?3",
        )?;
        let rows = stmt.query_map(rusqlite::params![cwd, cat, limit as i64], |row| {
            let ts: String = row.get(4)?;
            let upd: String = row.get::<_, String>(5).unwrap_or_default();
            Ok(MemoryItem {
                id: row.get(0)?,
                scope: row.get(1)?,
                category: row.get(2)?,
                content: row.get(3)?,
                created_at: ts.clone(),
                updated_at: if upd.is_empty() { ts } else { upd },
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn get_memory(&self, id: i64) -> Result<Option<MemoryItem>> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, scope, category, content, ts, updated_at FROM memories WHERE id = ?1",
        )?;
        let mut rows = stmt.query_map(rusqlite::params![id], |row| {
            let ts: String = row.get(4)?;
            let upd: String = row.get::<_, String>(5).unwrap_or_default();
            Ok(MemoryItem {
                id: row.get(0)?,
                scope: row.get(1)?,
                category: row.get::<_, String>(2).unwrap_or_else(|_| "general".to_string()),
                content: row.get(3)?,
                created_at: ts.clone(),
                updated_at: if upd.is_empty() { ts } else { upd },
            })
        })?;
        match rows.next() {
            Some(r) => Ok(Some(r?)),
            None => Ok(None),
        }
    }

    pub fn remove_memory(&self, id: i64) -> Result<bool> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let n = conn.execute("DELETE FROM memories WHERE id = ?1", rusqlite::params![id])?;
        Ok(n > 0)
    }

    /// Ambil seluruh entri memori lama di tabel SQLite `memories` (lintas seluruh scope, urutan kronologis)
    /// untuk migrasi satu kali ke store memori persisten v0.5.7/v0.5.9 (`memory.md`).
    pub fn list_all_legacy_memories(&self) -> Result<Vec<MemoryItem>> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, scope, category, content, ts, updated_at FROM memories ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            let ts: String = row.get(4)?;
            let upd: String = row.get::<_, String>(5).unwrap_or_default();
            Ok(MemoryItem {
                id: row.get(0)?,
                scope: row.get(1)?,
                category: row.get::<_, String>(2).unwrap_or_else(|_| "general".to_string()),
                content: row.get(3)?,
                created_at: ts.clone(),
                updated_at: if upd.is_empty() { ts } else { upd },
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    // ---------- Background Self-Improvement Review: Staging & Cooldown (v0.5.1) ----------

    pub fn create_review_proposal(
        &self,
        session_id: &str,
        cwd: &str,
        kind: &str,
        target: &str,
        summary: &str,
        payload_json: &str,
    ) -> Result<i64> {
        let safe_summary = crate::security::redact_secrets(summary.trim());
        let safe_payload = crate::security::redact_secrets(payload_json);
        let ts = now();
        let conn = self.conn.lock().expect("mutex store poisoned");
        // Hindari duplikat proposal `pending` identik untuk (cwd, kind, target).
        let existing: Option<i64> = conn
            .query_row(
                "SELECT id FROM review_proposals WHERE cwd = ?1 AND kind = ?2 AND target = ?3 AND status = 'pending' LIMIT 1",
                rusqlite::params![cwd, kind, target],
                |r| r.get(0),
            )
            .ok();
        if let Some(id) = existing {
            return Ok(id);
        }
        conn.execute(
            "INSERT INTO review_proposals (session_id, cwd, kind, target, summary, payload_json, status, created_at, resolved_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', ?7, '')",
            rusqlite::params![session_id, cwd, kind, target, safe_summary, safe_payload, ts],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn list_review_proposals(
        &self,
        cwd: Option<&str>,
        status: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ReviewProposal>> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let mut out = Vec::new();
        let mapper = |r: &rusqlite::Row<'_>| -> rusqlite::Result<ReviewProposal> {
            Ok(ReviewProposal {
                id: r.get(0)?,
                session_id: r.get(1)?,
                cwd: r.get(2)?,
                kind: r.get(3)?,
                target: r.get(4)?,
                summary: r.get(5)?,
                payload_json: r.get(6)?,
                status: r.get(7)?,
                created_at: r.get(8)?,
                resolved_at: r.get(9)?,
            })
        };
        match (cwd, status) {
            (Some(c), Some(st)) => {
                let mut stmt = conn.prepare(
                    "SELECT id, session_id, cwd, kind, target, summary, payload_json, status, created_at, resolved_at \
                     FROM review_proposals WHERE cwd = ?1 AND status = ?2 ORDER BY id DESC LIMIT ?3",
                )?;
                for r in stmt.query_map(rusqlite::params![c, st, limit as i64], mapper)? {
                    out.push(r?);
                }
            }
            (Some(c), None) => {
                let mut stmt = conn.prepare(
                    "SELECT id, session_id, cwd, kind, target, summary, payload_json, status, created_at, resolved_at \
                     FROM review_proposals WHERE cwd = ?1 ORDER BY id DESC LIMIT ?2",
                )?;
                for r in stmt.query_map(rusqlite::params![c, limit as i64], mapper)? {
                    out.push(r?);
                }
            }
            (None, Some(st)) => {
                let mut stmt = conn.prepare(
                    "SELECT id, session_id, cwd, kind, target, summary, payload_json, status, created_at, resolved_at \
                     FROM review_proposals WHERE status = ?1 ORDER BY id DESC LIMIT ?2",
                )?;
                for r in stmt.query_map(rusqlite::params![st, limit as i64], mapper)? {
                    out.push(r?);
                }
            }
            (None, None) => {
                let mut stmt = conn.prepare(
                    "SELECT id, session_id, cwd, kind, target, summary, payload_json, status, created_at, resolved_at \
                     FROM review_proposals ORDER BY id DESC LIMIT ?1",
                )?;
                for r in stmt.query_map(rusqlite::params![limit as i64], mapper)? {
                    out.push(r?);
                }
            }
        }
        Ok(out)
    }

    pub fn get_review_proposal(&self, id: i64) -> Result<Option<ReviewProposal>> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, session_id, cwd, kind, target, summary, payload_json, status, created_at, resolved_at \
             FROM review_proposals WHERE id = ?1",
        )?;
        let mut rows = stmt.query_map(rusqlite::params![id], |r| {
            Ok(ReviewProposal {
                id: r.get(0)?,
                session_id: r.get(1)?,
                cwd: r.get(2)?,
                kind: r.get(3)?,
                target: r.get(4)?,
                summary: r.get(5)?,
                payload_json: r.get(6)?,
                status: r.get(7)?,
                created_at: r.get(8)?,
                resolved_at: r.get(9)?,
            })
        })?;
        match rows.next() {
            Some(r) => Ok(Some(r?)),
            None => Ok(None),
        }
    }

    pub fn resolve_review_proposal(&self, id: i64, new_status: &str) -> Result<bool> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let n = conn.execute(
            "UPDATE review_proposals SET status = ?2, resolved_at = ?3 WHERE id = ?1 AND status = 'pending'",
            rusqlite::params![id, new_status, now()],
        )?;
        Ok(n > 0)
    }

    pub fn is_review_in_cooldown(&self, session_id: &str, cooldown_mins: u64) -> Result<bool> {
        if cooldown_mins == 0 {
            return Ok(false);
        }
        let conn = self.conn.lock().expect("mutex store poisoned");
        let last_ts: Option<String> = conn
            .query_row(
                "SELECT created_at FROM review_runs WHERE session_id = ?1 ORDER BY id DESC LIMIT 1",
                rusqlite::params![session_id],
                |r| r.get(0),
            )
            .ok();
        let Some(ts) = last_ts else {
            return Ok(false);
        };
        let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(&ts) else {
            return Ok(false);
        };
        let elapsed = chrono::Utc::now().signed_duration_since(parsed.with_timezone(&chrono::Utc));
        Ok(elapsed.num_seconds() < (cooldown_mins as i64) * 60)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_review_run(
        &self,
        session_id: &str,
        cwd: &str,
        model: &str,
        report_text: &str,
        delivered: bool,
        input_tokens: u64,
        output_tokens: u64,
    ) -> Result<i64> {
        self.record_review_run_full(
            session_id,
            cwd,
            model,
            report_text,
            delivered,
            input_tokens,
            output_tokens,
            0,
            0,
        )
    }

    /// Pesan slot eksklusif in-process untuk `(session_id, covered_msg_count)` agar 2 jalur tidak
    /// menembakkan review ganda pada snapshot akhir sesi yang sama (Masalah 1 v0.5.25).
    pub fn acquire_review_slot(
        &self,
        session_id: &str,
        covered_msg_count: usize,
    ) -> Option<ReviewInFlightGuard> {
        let key = (session_id.to_string(), covered_msg_count);
        let mut set = self.in_flight_reviews.lock().ok()?;
        if set.contains(&key) {
            return None;
        }
        set.insert(key.clone());
        Some(ReviewInFlightGuard {
            key,
            set: Arc::clone(&self.in_flight_reviews),
        })
    }

    /// Jumlah pesan yang sudah dicakup oleh review selesai TERAKHIR pada sesi ini (Masalah 1 & 2 v0.5.25).
    /// v0.5.66: memakai baris `review_runs` terbaru (`ORDER BY id DESC LIMIT 1`), bukan `MAX(...)`,
    /// agar pasca-compaction watermark tidak terjebak di angka prapemadatan yang lebih besar.
    pub fn last_reviewed_msg_count(&self, session_id: &str) -> Result<usize> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let last_cnt: i64 = conn
            .query_row(
                "SELECT covered_msg_count FROM review_runs WHERE session_id = ?1 ORDER BY id DESC LIMIT 1",
                rusqlite::params![session_id],
                |r| r.get(0),
            )
            .unwrap_or(0);
        Ok(last_cnt.max(0) as usize)
    }

    /// Cek apakah ada pesan sesi yang ditulis SESUDAH waktu review terakhir selesai (v0.5.66).
    /// Dipakai sebagai pengaman untuk sesi lama yang sudah sempat ter-compaction di DB sebelum `v0.5.66`
    /// sehingga `covered_msg_count` lama lebih besar daripada `messages.len()` saat ini.
    pub fn has_messages_newer_than_last_review(&self, session_id: &str) -> Result<bool> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let last_review_ts: Option<String> = conn
            .query_row(
                "SELECT created_at FROM review_runs WHERE session_id = ?1 ORDER BY id DESC LIMIT 1",
                rusqlite::params![session_id],
                |r| r.get(0),
            )
            .ok();
        let Some(rev_ts) = last_review_ts else {
            return Ok(true);
        };
        let last_msg_ts: Option<String> = conn
            .query_row(
                "SELECT ts FROM messages WHERE session_id = ?1 ORDER BY id DESC LIMIT 1",
                rusqlite::params![session_id],
                |r| r.get(0),
            )
            .ok();
        let Some(msg_ts) = last_msg_ts else {
            return Ok(false);
        };
        match (
            chrono::DateTime::parse_from_rfc3339(&msg_ts),
            chrono::DateTime::parse_from_rfc3339(&rev_ts),
        ) {
            (Ok(m), Ok(r)) => Ok(m.with_timezone(&chrono::Utc) > r.with_timezone(&chrono::Utc)),
            _ => Ok(msg_ts > rev_ts),
        }
    }

    /// Catat sinyal belajar kelas-satu (koreksi pengguna / kegagalan pulih) secara persisten per sesi
    /// sehingga tidak pernah ditelan oleh cooldown (Masalah 2 v0.5.25).
    pub fn record_pending_review_signal(
        &self,
        session_id: &str,
        signal_kind: &str,
        msg_idx: usize,
    ) -> Result<()> {
        let key = format!("pending_review_signal:{session_id}");
        let existing = self.get_pending_review_signal(session_id).ok().flatten();
        let merged = match existing {
            Some(mut prev) => {
                if !prev
                    .signal_kind
                    .split(',')
                    .any(|s| s.trim() == signal_kind.trim())
                {
                    if !prev.signal_kind.is_empty() {
                        prev.signal_kind.push(',');
                    }
                    prev.signal_kind.push_str(signal_kind.trim());
                }
                prev.first_msg_idx = prev.first_msg_idx.min(msg_idx);
                prev.latest_msg_idx = prev.latest_msg_idx.max(msg_idx);
                prev
            }
            None => PendingReviewSignal {
                signal_kind: signal_kind.trim().to_string(),
                first_msg_idx: msg_idx,
                latest_msg_idx: msg_idx,
                created_at: now(),
            },
        };
        let payload = serde_json::to_string(&merged)?;
        self.set_gateway_state(&key, &payload)
    }

    /// Baca sinyal belajar tertunda untuk sesi tertentu (Masalah 2 v0.5.25).
    pub fn get_pending_review_signal(
        &self,
        session_id: &str,
    ) -> Result<Option<PendingReviewSignal>> {
        let key = format!("pending_review_signal:{session_id}");
        let Some((raw, _)) = self.get_gateway_state(&key)? else {
            return Ok(None);
        };
        if raw.trim().is_empty() {
            return Ok(None);
        }
        Ok(serde_json::from_str::<PendingReviewSignal>(&raw).ok())
    }

    /// Bersihkan sinyal belajar tertunda sesudah review benar-benar menindaklanjutinya.
    pub fn clear_pending_review_signal(&self, session_id: &str) -> Result<()> {
        let key = format!("pending_review_signal:{session_id}");
        let conn = self.conn.lock().expect("mutex store poisoned");
        conn.execute(
            "DELETE FROM gateway_state WHERE key = ?1",
            rusqlite::params![key],
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_review_run_full(
        &self,
        session_id: &str,
        cwd: &str,
        model: &str,
        report_text: &str,
        delivered: bool,
        input_tokens: u64,
        output_tokens: u64,
        cache_read_tokens: u64,
        cache_write_tokens: u64,
    ) -> Result<i64> {
        self.record_review_run_with_coverage(
            session_id,
            cwd,
            model,
            report_text,
            delivered,
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens,
            0,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_review_run_with_coverage(
        &self,
        session_id: &str,
        cwd: &str,
        model: &str,
        report_text: &str,
        delivered: bool,
        input_tokens: u64,
        output_tokens: u64,
        cache_read_tokens: u64,
        cache_write_tokens: u64,
        covered_msg_count: usize,
    ) -> Result<i64> {
        self.record_review_call(
            session_id,
            cwd,
            model,
            report_text,
            delivered,
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens,
            covered_msg_count,
            "",
            1,
            1,
            "initial",
        )
    }

    /// Catat SATU panggilan provider review secara individual di `review_runs` (v0.5.27 Masalah 2)
    /// agar kepatuhan pagu `<= 5.000 token/panggilan` terbaca langsung per baris tanpa agregasi antar-panggilan.
    #[allow(clippy::too_many_arguments)]
    pub fn record_review_call(
        &self,
        session_id: &str,
        cwd: &str,
        model: &str,
        report_text: &str,
        delivered: bool,
        input_tokens: u64,
        output_tokens: u64,
        cache_read_tokens: u64,
        cache_write_tokens: u64,
        covered_msg_count: usize,
        event_id: &str,
        call_index: usize,
        event_calls: usize,
        call_kind: &str,
    ) -> Result<i64> {
        self.record_review_call_with_reason(
            session_id,
            cwd,
            model,
            report_text,
            delivered,
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens,
            covered_msg_count,
            event_id,
            call_index,
            event_calls,
            call_kind,
            "",
        )
    }

    /// Varian `record_review_call` yang juga mencatat `no_change_reason` (alasan internal saat review
    /// berakhir diam tanpa perubahan, v0.5.36).
    #[allow(clippy::too_many_arguments)]
    pub fn record_review_call_with_reason(
        &self,
        session_id: &str,
        cwd: &str,
        model: &str,
        report_text: &str,
        delivered: bool,
        input_tokens: u64,
        output_tokens: u64,
        cache_read_tokens: u64,
        cache_write_tokens: u64,
        covered_msg_count: usize,
        event_id: &str,
        call_index: usize,
        event_calls: usize,
        call_kind: &str,
        no_change_reason: &str,
    ) -> Result<i64> {
        let safe_report = crate::security::redact_secrets(report_text.trim());
        let safe_reason = crate::security::redact_secrets(no_change_reason.trim());
        let del_int: i64 = if delivered || safe_report.is_empty() { 1 } else { 0 };
        let conn = self.conn.lock().expect("mutex store poisoned");
        conn.execute(
            "INSERT INTO review_runs (session_id, cwd, model, report_text, delivered, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, covered_msg_count, event_id, call_index, event_calls, call_kind, no_change_reason, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
            rusqlite::params![
                session_id,
                cwd,
                model,
                safe_report,
                del_int,
                input_tokens as i64,
                output_tokens as i64,
                cache_read_tokens as i64,
                cache_write_tokens as i64,
                covered_msg_count as i64,
                event_id,
                call_index.max(1) as i64,
                event_calls.max(1) as i64,
                if call_kind.trim().is_empty() { "initial" } else { call_kind.trim() },
                safe_reason,
                now()
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// Tandai satu baris `review_runs` sudah benar-benar terkirim ke permukaan pengguna (TUI/Telegram).
    pub fn mark_review_run_delivered(&self, id: i64) -> Result<()> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        conn.execute(
            "UPDATE review_runs SET delivered = 1 WHERE id = ?1",
            rusqlite::params![id],
        )?;
        Ok(())
    }

    /// Catat alasan terakhir Selena improvement dilewati agar selalu terlihat di `/doctor` & `/review status`.
    pub fn set_last_review_skip(&self, reason: &str, detail: &str) -> Result<()> {
        let payload = serde_json::json!({
            "reason": reason,
            "detail": detail,
            "ts": now(),
        })
        .to_string();
        self.set_gateway_state("last_review_skip", &payload)
    }

    /// Baca catatan alasan terakhir Selena improvement dilewati (`(reason, detail, ts)`).
    pub fn get_last_review_skip(&self) -> Result<Option<(String, String, String)>> {
        let Some((raw, ts)) = self.get_gateway_state("last_review_skip")? else {
            return Ok(None);
        };
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
            let r = v.get("reason").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let d = v.get("detail").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let t = v
                .get("ts")
                .and_then(|x| x.as_str())
                .map(|s| s.to_string())
                .unwrap_or(ts);
            if !r.is_empty() {
                return Ok(Some((r, d, t)));
            }
        }
        Ok(None)
    }

    /// Simpan salinan isi skill sebelum patch langsung diterapkan oleh Selena improvement (untuk `/review undo`).
    #[allow(clippy::too_many_arguments)]
    pub fn record_review_backup(
        &self,
        session_id: &str,
        cwd: &str,
        skill_name: &str,
        file_path: &str,
        previous_content: &str,
        diff: &str,
        reason: &str,
    ) -> Result<i64> {
        self.record_review_backup_with_existed(
            session_id,
            cwd,
            skill_name,
            file_path,
            previous_content,
            diff,
            reason,
            true,
        )
    }

    /// Simpan cadangan penulisan skill (baik edit berkas lama maupun penciptaan berkas baru, v0.5.36)
    /// sehingga `/review undo` dapat memulihkan berkas lama byte-for-byte atau menghapus berkas baru.
    #[allow(clippy::too_many_arguments)]
    pub fn record_review_backup_with_existed(
        &self,
        session_id: &str,
        cwd: &str,
        skill_name: &str,
        file_path: &str,
        previous_content: &str,
        diff: &str,
        reason: &str,
        file_existed_before: bool,
    ) -> Result<i64> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        conn.execute(
            "INSERT INTO review_backups (session_id, cwd, skill_name, file_path, previous_content, diff, reason, created_at, rolled_back, file_existed_before) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9)",
            rusqlite::params![
                session_id,
                cwd,
                skill_name,
                file_path,
                previous_content,
                diff,
                reason,
                now(),
                if file_existed_before { 1i64 } else { 0i64 }
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn list_review_backups(&self, limit: usize) -> Result<Vec<ReviewBackupRecord>> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, session_id, cwd, skill_name, file_path, previous_content, diff, reason, created_at, rolled_back, file_existed_before \
             FROM review_backups ORDER BY id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(rusqlite::params![limit as i64], |r| {
            Ok(ReviewBackupRecord {
                id: r.get(0)?,
                session_id: r.get(1)?,
                cwd: r.get(2)?,
                skill_name: r.get(3)?,
                file_path: r.get(4)?,
                previous_content: r.get(5)?,
                diff: r.get(6)?,
                reason: r.get(7)?,
                created_at: r.get(8)?,
                rolled_back: r.get::<_, i64>(9).unwrap_or(0) != 0,
                file_existed_before: r.get::<_, i64>(10).unwrap_or(1) != 0,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn get_review_backup(&self, id: i64) -> Result<Option<ReviewBackupRecord>> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, session_id, cwd, skill_name, file_path, previous_content, diff, reason, created_at, rolled_back, file_existed_before \
             FROM review_backups WHERE id = ?1",
        )?;
        let mut rows = stmt.query_map(rusqlite::params![id], |r| {
            Ok(ReviewBackupRecord {
                id: r.get(0)?,
                session_id: r.get(1)?,
                cwd: r.get(2)?,
                skill_name: r.get(3)?,
                file_path: r.get(4)?,
                previous_content: r.get(5)?,
                diff: r.get(6)?,
                reason: r.get(7)?,
                created_at: r.get(8)?,
                rolled_back: r.get::<_, i64>(9).unwrap_or(0) != 0,
                file_existed_before: r.get::<_, i64>(10).unwrap_or(1) != 0,
            })
        })?;
        match rows.next() {
            Some(r) => Ok(Some(r?)),
            None => Ok(None),
        }
    }

    pub fn mark_review_backup_rolled_back(&self, id: i64) -> Result<bool> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let n = conn.execute(
            "UPDATE review_backups SET rolled_back = 1 WHERE id = ?1 AND rolled_back = 0",
            rusqlite::params![id],
        )?;
        Ok(n > 0)
    }

    /// Ambil semua laporan review latar yang belum sempat ditampilkan ke CLI/TUI dan tandai sudah terkirim.
    pub fn take_undelivered_review_reports(&self, cwd: &str) -> Result<Vec<String>> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, report_text FROM review_runs \
             WHERE cwd = ?1 AND delivered = 0 AND report_text != '' ORDER BY id ASC LIMIT 10",
        )?;
        let rows: Vec<(i64, String)> = stmt
            .query_map(rusqlite::params![cwd], |r| Ok((r.get(0)?, r.get(1)?)))?
            .filter_map(|r| r.ok())
            .collect();
        drop(stmt);
        let mut out = Vec::new();
        for (id, text) in rows {
            let _ = conn.execute(
                "UPDATE review_runs SET delivered = 1 WHERE id = ?1",
                rusqlite::params![id],
            );
            out.push(text);
        }
        Ok(out)
    }

    pub fn list_recent_review_runs(&self, cwd: &str, limit: usize) -> Result<Vec<ReviewRunRecord>> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, session_id, cwd, model, report_text, delivered, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, covered_msg_count, event_id, call_index, event_calls, call_kind, no_change_reason, created_at \
             FROM review_runs WHERE cwd = ?1 ORDER BY id DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(rusqlite::params![cwd, limit as i64], |r| {
            Ok(ReviewRunRecord {
                id: r.get(0)?,
                session_id: r.get(1)?,
                cwd: r.get(2)?,
                model: r.get(3)?,
                report_text: r.get(4)?,
                delivered: r.get::<_, i64>(5).unwrap_or(0) != 0,
                input_tokens: r.get::<_, i64>(6).unwrap_or(0).max(0) as u64,
                output_tokens: r.get::<_, i64>(7).unwrap_or(0).max(0) as u64,
                cache_read_tokens: r.get::<_, i64>(8).unwrap_or(0).max(0) as u64,
                cache_write_tokens: r.get::<_, i64>(9).unwrap_or(0).max(0) as u64,
                covered_msg_count: r.get::<_, i64>(10).unwrap_or(0).max(0) as usize,
                event_id: r.get::<_, String>(11).unwrap_or_default(),
                call_index: r.get::<_, i64>(12).unwrap_or(1).max(1) as usize,
                event_calls: r.get::<_, i64>(13).unwrap_or(1).max(1) as usize,
                call_kind: r
                    .get::<_, String>(14)
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "initial".to_string()),
                no_change_reason: r.get::<_, String>(15).unwrap_or_default(),
                created_at: r.get(16)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    // ---------- Tugas Terjadwal / Cron Persisten (v0.5.6 Bagian 3) ----------

    #[allow(clippy::too_many_arguments)]
    pub fn add_cron_job(
        &self,
        name: &str,
        schedule_spec: &str,
        prompt: &str,
        cwd: &str,
        allowed_shell: &[String],
        allow_write: bool,
        chat_id: i64,
        next_run_at: &str,
    ) -> Result<CronJobRecord> {
        let clean_name = name.trim().to_string();
        if clean_name.is_empty() {
            anyhow::bail!("nama job tidak boleh kosong");
        }
        let safe_prompt = crate::security::redact_secrets(prompt.trim());
        if safe_prompt.is_empty() {
            anyhow::bail!("prompt job tidak boleh kosong");
        }
        // Validasi pintu masuk (v0.5.32): tolak metakarakter shell di allowlist sebelum INSERT
        // agar tidak ada satu pun permukaan masuk yang dapat menyimpan entri berbahaya.
        let validated_shell = crate::cron::validate_cron_allowlist(allowed_shell)?;
        let shell_json = serde_json::to_string(&validated_shell)?;
        let ts = now();
        let conn = self.conn.lock().expect("mutex store poisoned");
        conn.execute(
            "INSERT INTO cron_jobs (name, schedule_spec, prompt, cwd, allowed_shell_json, allow_write, enabled, chat_id, last_run_at, next_run_at, last_status, last_summary, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, '', ?8, 'terjadwal', '', ?9)",
            rusqlite::params![
                clean_name,
                schedule_spec,
                safe_prompt,
                cwd,
                shell_json,
                if allow_write { 1i64 } else { 0i64 },
                chat_id,
                next_run_at,
                ts
            ],
        )
        .with_context(|| format!("gagal menyimpan cron job '{clean_name}' (mungkin nama sudah dipakai)"))?;
        let id = conn.last_insert_rowid();
        Ok(CronJobRecord {
            id,
            name: clean_name,
            schedule_spec: schedule_spec.to_string(),
            prompt: safe_prompt,
            cwd: cwd.to_string(),
            allowed_shell: validated_shell,
            allow_write,
            enabled: true,
            chat_id,
            last_run_at: String::new(),
            next_run_at: next_run_at.to_string(),
            last_status: "terjadwal".to_string(),
            last_summary: String::new(),
            created_at: ts,
        })
    }

    pub fn list_cron_jobs(&self) -> Result<Vec<CronJobRecord>> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, name, schedule_spec, prompt, cwd, allowed_shell_json, allow_write, enabled, chat_id, last_run_at, next_run_at, last_status, last_summary, created_at \
             FROM cron_jobs ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([], row_to_cron_job)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn get_cron_job(&self, name_or_id: &str) -> Result<Option<CronJobRecord>> {
        let key = name_or_id.trim().trim_start_matches('#');
        if key.is_empty() {
            return Ok(None);
        }
        let conn = self.conn.lock().expect("mutex store poisoned");
        if let Ok(id) = key.parse::<i64>() {
            let mut stmt = conn.prepare(
                "SELECT id, name, schedule_spec, prompt, cwd, allowed_shell_json, allow_write, enabled, chat_id, last_run_at, next_run_at, last_status, last_summary, created_at \
                 FROM cron_jobs WHERE id = ?1",
            )?;
            let mut rows = stmt.query_map(rusqlite::params![id], row_to_cron_job)?;
            if let Some(r) = rows.next() {
                return Ok(Some(r?));
            }
        }
        let mut stmt = conn.prepare(
            "SELECT id, name, schedule_spec, prompt, cwd, allowed_shell_json, allow_write, enabled, chat_id, last_run_at, next_run_at, last_status, last_summary, created_at \
             FROM cron_jobs WHERE LOWER(name) = LOWER(?1)",
        )?;
        let mut rows = stmt.query_map(rusqlite::params![key], row_to_cron_job)?;
        let found = match rows.next() {
            Some(r) => Some(r?),
            None => None,
        };
        Ok(found)
    }

    pub fn remove_cron_job(&self, name_or_id: &str) -> Result<bool> {
        let Some(job) = self.get_cron_job(name_or_id)? else {
            return Ok(false);
        };
        let conn = self.conn.lock().expect("mutex store poisoned");
        let n = conn.execute("DELETE FROM cron_jobs WHERE id = ?1", rusqlite::params![job.id])?;
        Ok(n > 0)
    }

    pub fn set_cron_job_enabled(&self, name_or_id: &str, enabled: bool, next_run_at: Option<&str>) -> Result<Option<CronJobRecord>> {
        let Some(mut job) = self.get_cron_job(name_or_id)? else {
            return Ok(None);
        };
        let conn = self.conn.lock().expect("mutex store poisoned");
        let next_s = next_run_at.unwrap_or(&job.next_run_at);
        conn.execute(
            "UPDATE cron_jobs SET enabled = ?2, next_run_at = ?3 WHERE id = ?1",
            rusqlite::params![job.id, if enabled { 1i64 } else { 0i64 }, next_s],
        )?;
        job.enabled = enabled;
        job.next_run_at = next_s.to_string();
        Ok(Some(job))
    }

    pub fn update_cron_job_run(
        &self,
        id: i64,
        last_run_at: &str,
        next_run_at: &str,
        last_status: &str,
        last_summary: &str,
    ) -> Result<()> {
        let safe_sum = crate::security::redact_secrets(last_summary.trim());
        let cut: String = safe_sum.chars().take(240).collect();
        let conn = self.conn.lock().expect("mutex store poisoned");
        conn.execute(
            "UPDATE cron_jobs SET last_run_at = ?2, next_run_at = ?3, last_status = ?4, last_summary = ?5 WHERE id = ?1",
            rusqlite::params![id, last_run_at, next_run_at, last_status, cut],
        )?;
        Ok(())
    }

    // ---------- Pencarian Lintas Sesi FTS5 (v0.5.6 Bagian 4A) ----------

    /// Backfill satu kali (atau inkremental) dari tabel `messages` yang sudah ada ke `messages_fts`
    /// tanpa mengubah skema `messages`. Mengembalikan `(jumlah_diindeks, durasi_ms)`.
    pub fn backfill_fts_if_needed(&self) -> Result<(usize, u128)> {
        let started = std::time::Instant::now();
        let conn = self.conn.lock().expect("mutex store poisoned");
        let max_msg: i64 = conn
            .query_row("SELECT COALESCE(MAX(id), 0) FROM messages", [], |r| r.get(0))
            .unwrap_or(0);
        if max_msg == 0 {
            return Ok((0, started.elapsed().as_millis()));
        }
        let max_indexed: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(CAST(message_id AS INTEGER)), 0) FROM messages_fts",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if max_indexed >= max_msg {
            return Ok((0, started.elapsed().as_millis()));
        }
        let mut stmt = conn.prepare(
            "SELECT id, session_id, role, content FROM messages WHERE id > ?1 AND role != 'system' ORDER BY id ASC",
        )?;
        let rows: Vec<(i64, String, String, String)> = stmt
            .query_map(rusqlite::params![max_indexed], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .filter_map(|r| r.ok())
            .collect();
        drop(stmt);

        let mut indexed = 0usize;
        let _ = conn.execute_batch("BEGIN IMMEDIATE;");
        for (mid, sid, role, raw_json) in rows {
            if let Ok(blocks) = blocks_from_json(&raw_json) {
                let text = extract_searchable_text_from_blocks(&blocks);
                if !text.is_empty() {
                    if conn
                        .execute(
                            "INSERT INTO messages_fts (session_id, message_id, role, content_text) VALUES (?1, ?2, ?3, ?4)",
                            rusqlite::params![sid, mid, role, text],
                        )
                        .is_ok()
                    {
                        indexed += 1;
                    }
                }
            }
        }
        let _ = conn.execute_batch("COMMIT;");
        Ok((indexed, started.elapsed().as_millis()))
    }

    /// Cari lintas sesi memakai SQLite FTS5 dengan cuplikan pendek (maks 180 char) & maks `limit` (<= 10).
    pub fn search_sessions_fts(
        &self,
        query: &str,
        cwd: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SessionSearchHit>> {
        let fts_query = build_safe_fts_query(query);
        if fts_query.is_empty() {
            return Ok(Vec::new());
        }
        let lim = limit.clamp(1, 10) as i64;
        let conn = self.conn.lock().expect("mutex store poisoned");
        let mut raw_hits: Vec<SessionSearchHit> = Vec::new();
        let sql = if cwd.is_some() {
            "SELECT f.session_id, COALESCE(s.title, '(tanpa judul)'), COALESCE(s.created_at, ''), f.role, \
                    snippet(messages_fts, 3, '', '', '…', 24), bm25(messages_fts) \
             FROM messages_fts f \
             LEFT JOIN sessions s ON s.id = f.session_id \
             WHERE messages_fts MATCH ?1 AND s.cwd = ?2 \
             ORDER BY bm25(messages_fts) ASC LIMIT ?3"
        } else {
            "SELECT f.session_id, COALESCE(s.title, '(tanpa judul)'), COALESCE(s.created_at, ''), f.role, \
                    snippet(messages_fts, 3, '', '', '…', 24), bm25(messages_fts) \
             FROM messages_fts f \
             LEFT JOIN sessions s ON s.id = f.session_id \
             WHERE messages_fts MATCH ?1 \
             ORDER BY bm25(messages_fts) ASC LIMIT ?2"
        };
        let mut stmt = conn.prepare(sql)?;
        let fetch_limit = (lim * 4).min(40);
        let mapper = |r: &rusqlite::Row<'_>| -> rusqlite::Result<SessionSearchHit> {
            let snip: String = r.get::<_, String>(4).unwrap_or_default();
            let clean_snip: String = snip
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(180)
                .collect();
            Ok(SessionSearchHit {
                session_id: r.get(0)?,
                title: r.get(1)?,
                created_at: r.get(2)?,
                role: r.get(3)?,
                snippet: clean_snip,
                score: r.get::<_, f64>(5).unwrap_or(0.0),
            })
        };
        if let Some(c) = cwd {
            for r in stmt.query_map(rusqlite::params![fts_query, c, fetch_limit], mapper)? {
                raw_hits.push(r?);
            }
        } else {
            for r in stmt.query_map(rusqlite::params![fts_query, fetch_limit], mapper)? {
                raw_hits.push(r?);
            }
        }
        // Ambil 1 cuplikan paling relevan per sesi agar daftar hasil tidak didominasi 1 sesi saja.
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for h in raw_hits {
            if seen.insert(h.session_id.clone()) {
                out.push(h);
                if out.len() >= lim as usize {
                    break;
                }
            }
        }
        Ok(out)
    }

    // ---------- Long-Horizon Task Persistence Lintas Sesi (/task, Tahap 5) ----------

    pub fn create_long_task(
        &self,
        cwd: &str,
        goal: &str,
        steps: &[LongTaskStep],
        token_budget: u64,
    ) -> Result<LongTaskRecord> {
        let clean_goal = crate::security::redact_secrets(goal.trim());
        if clean_goal.is_empty() {
            anyhow::bail!("tujuan (goal) tugas tidak boleh kosong");
        }
        let short_uuid = uuid::Uuid::new_v4().simple().to_string();
        let id = format!("task-{}", &short_uuid[..8]);
        let ts = now();
        let budget = if token_budget == 0 { 200_000 } else { token_budget };
        let steps_vec = if steps.is_empty() {
            default_long_task_steps(&clean_goal)
        } else {
            steps.to_vec()
        };
        let steps_json = serde_json::to_string(&steps_vec)?;
        let conn = self.conn.lock().expect("mutex store poisoned");
        conn.execute(
            "INSERT INTO long_tasks (id, cwd, goal, status, steps_json, checkpoint_note, tokens_used, token_budget, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            rusqlite::params![
                id,
                cwd,
                clean_goal,
                "pending",
                steps_json,
                "Tugas dibuat — siap dimulai",
                0i64,
                budget as i64,
                ts,
                ts
            ],
        )?;
        Ok(LongTaskRecord {
            id,
            cwd: cwd.to_string(),
            goal: clean_goal,
            status: "pending".to_string(),
            steps: steps_vec,
            checkpoint_note: "Tugas dibuat — siap dimulai".to_string(),
            tokens_used: 0,
            token_budget: budget,
            created_at: ts.clone(),
            updated_at: ts,
        })
    }

    pub fn get_long_task(&self, id: &str) -> Result<Option<LongTaskRecord>> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, cwd, goal, status, steps_json, checkpoint_note, tokens_used, token_budget, created_at, updated_at \
             FROM long_tasks WHERE id = ?1",
        )?;
        let mut rows = stmt.query_map(rusqlite::params![id.trim()], row_to_long_task)?;
        match rows.next() {
            Some(r) => Ok(Some(r?)),
            None => Ok(None),
        }
    }

    pub fn list_long_tasks(&self, cwd: &str, limit: usize) -> Result<Vec<LongTaskRecord>> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, cwd, goal, status, steps_json, checkpoint_note, tokens_used, token_budget, created_at, updated_at \
             FROM long_tasks WHERE cwd = ?1 ORDER BY updated_at DESC, rowid DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(rusqlite::params![cwd, limit as i64], row_to_long_task)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn save_long_task_checkpoint(
        &self,
        id: &str,
        status: Option<&str>,
        steps: Option<&[LongTaskStep]>,
        checkpoint_note: Option<&str>,
        add_tokens: u64,
    ) -> Result<Option<LongTaskRecord>> {
        let Some(mut rec) = self.get_long_task(id)? else {
            return Ok(None);
        };
        if let Some(st) = status.map(str::trim).filter(|s| !s.is_empty()) {
            let norm = match st.to_ascii_lowercase().as_str() {
                "pending" | "in_progress" | "paused" | "completed" | "failed" => {
                    st.to_ascii_lowercase()
                }
                "done" => "completed".to_string(),
                _ => rec.status.clone(),
            };
            rec.status = norm;
        }
        if let Some(new_steps) = steps {
            rec.steps = new_steps.to_vec();
        }
        if let Some(note) = checkpoint_note.map(str::trim).filter(|s| !s.is_empty()) {
            rec.checkpoint_note = crate::security::redact_secrets(note);
        }
        rec.tokens_used = rec.tokens_used.saturating_add(add_tokens);
        rec.updated_at = now();
        let steps_json = serde_json::to_string(&rec.steps)?;
        let conn = self.conn.lock().expect("mutex store poisoned");
        conn.execute(
            "UPDATE long_tasks SET status = ?2, steps_json = ?3, checkpoint_note = ?4, tokens_used = ?5, updated_at = ?6 WHERE id = ?1",
            rusqlite::params![
                rec.id,
                rec.status,
                steps_json,
                rec.checkpoint_note,
                rec.tokens_used as i64,
                rec.updated_at
            ],
        )?;
        Ok(Some(rec))
    }

    pub fn delete_long_task(&self, id: &str) -> Result<bool> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let n = conn.execute("DELETE FROM long_tasks WHERE id = ?1", rusqlite::params![id.trim()])?;
        Ok(n > 0)
    }

    // ---------- Benchmark History Persistence (Fase 4) ----------

    pub fn save_benchmark_run(&self, report: &crate::benchmark::BenchRunReport) -> Result<()> {
        let json = serde_json::to_string(report)?;
        let conn = self.conn.lock().expect("mutex store poisoned");
        conn.execute(
            "INSERT OR REPLACE INTO benchmark_runs \
             (id, ts, selen_version, provider, model, task_success_rate, test_pass_rate, regression_rate, total_elapsed_ms, report_json) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            rusqlite::params![
                report.run_id,
                report.timestamp,
                report.selen_version,
                report.provider,
                report.model,
                report.task_success_rate,
                report.test_pass_rate,
                report.regression_rate,
                report.total_elapsed_ms as i64,
                json
            ],
        )?;
        Ok(())
    }

    pub fn list_benchmark_runs(&self, limit: usize) -> Result<Vec<crate::benchmark::BenchRunReport>> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let mut stmt = conn.prepare(
            "SELECT report_json FROM benchmark_runs ORDER BY ts DESC, rowid DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(rusqlite::params![limit as i64], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            let s = r?;
            if let Ok(rep) = serde_json::from_str::<crate::benchmark::BenchRunReport>(&s) {
                out.push(rep);
            }
        }
        Ok(out)
    }

    // ---------- Persistent Model Performance Registry (Fase 5) ----------

    pub fn record_model_outcome(
        &self,
        route_id: &str,
        task_kind: &str,
        succeeded: bool,
        latency_ms: u64,
        tokens: u64,
        cost_usd: f64,
    ) -> Result<()> {
        let succ_inc: i64 = if succeeded { 1 } else { 0 };
        let fail_inc: i64 = if succeeded { 0 } else { 1 };
        let ts = now();
        let conn = self.conn.lock().expect("mutex store poisoned");
        conn.execute(
            "INSERT INTO model_perf (route_id, task_kind, successes, failures, total_latency_ms, total_tokens, total_cost_usd, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
             ON CONFLICT(route_id, task_kind) DO UPDATE SET \
               successes = successes + excluded.successes, \
               failures = failures + excluded.failures, \
               total_latency_ms = total_latency_ms + excluded.total_latency_ms, \
               total_tokens = total_tokens + excluded.total_tokens, \
               total_cost_usd = total_cost_usd + excluded.total_cost_usd, \
               updated_at = excluded.updated_at",
            rusqlite::params![
                route_id,
                task_kind,
                succ_inc,
                fail_inc,
                latency_ms as i64,
                tokens as i64,
                cost_usd,
                ts
            ],
        )?;
        Ok(())
    }

    pub fn load_model_perf(&self) -> Result<Vec<ModelPerfRecord>> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let mut stmt = conn.prepare(
            "SELECT route_id, task_kind, successes, failures, total_latency_ms, total_tokens, total_cost_usd, updated_at \
             FROM model_perf ORDER BY (successes + failures) DESC, route_id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(ModelPerfRecord {
                route_id: row.get(0)?,
                task_kind: row.get(1)?,
                successes: row.get::<_, i64>(2).unwrap_or(0).max(0) as u64,
                failures: row.get::<_, i64>(3).unwrap_or(0).max(0) as u64,
                total_latency_ms: row.get::<_, i64>(4).unwrap_or(0).max(0) as u64,
                total_tokens: row.get::<_, i64>(5).unwrap_or(0).max(0) as u64,
                total_cost_usd: row.get::<_, f64>(6).unwrap_or(0.0).max(0.0),
                updated_at: row.get(7)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    // ---------- Perbaikan 3 (v0.5.7): Job Watches (pemantau tugas asinkron persisten) ----------

    #[allow(clippy::too_many_arguments)]
    pub fn add_job_watch(
        &self,
        label: &str,
        chat_id: i64,
        cwd: &str,
        check_kind: &str,
        check_target: &str,
        done_marker: &str,
        fail_marker: &str,
        interval_secs: u64,
        max_age_secs: u64,
        expires_at: &str,
    ) -> Result<crate::watch::JobWatchRecord> {
        // Validasi pintu masuk store-level (v0.5.32): pastikan perintah shell watch tidak mengandung metakarakter.
        let safe_target = if check_kind == "shell" {
            crate::watch::validate_readonly_watch_command(check_target)?
        } else {
            check_target.to_string()
        };
        let conn = self.conn.lock().expect("mutex store poisoned");
        let ts = now();
        conn.execute(
            "INSERT INTO job_watches \
             (label, chat_id, cwd, check_kind, check_target, done_marker, fail_marker, \
              interval_secs, max_age_secs, status, last_stage, last_progress, consecutive_errors, \
              created_at, expires_at, last_checked_at, final_report, delivered) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'active', '', '', 0, ?10, ?11, '', '', 0)",
            rusqlite::params![
                label,
                chat_id,
                cwd,
                check_kind,
                safe_target,
                done_marker,
                fail_marker,
                interval_secs as i64,
                max_age_secs as i64,
                ts,
                expires_at,
            ],
        )?;
        let id = conn.last_insert_rowid();
        Ok(crate::watch::JobWatchRecord {
            id,
            label: label.to_string(),
            chat_id,
            cwd: cwd.to_string(),
            check_kind: check_kind.to_string(),
            check_target: safe_target,
            done_marker: done_marker.to_string(),
            fail_marker: fail_marker.to_string(),
            interval_secs,
            max_age_secs,
            status: "active".to_string(),
            last_stage: String::new(),
            last_progress: String::new(),
            consecutive_errors: 0,
            created_at: ts,
            expires_at: expires_at.to_string(),
            last_checked_at: String::new(),
            final_report: String::new(),
            delivered: false,
        })
    }

    pub fn count_active_job_watches(&self, chat_id: i64) -> Result<usize> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM job_watches WHERE status = 'active' AND chat_id = ?1",
            rusqlite::params![chat_id],
            |row| row.get(0),
        )?;
        Ok(n.max(0) as usize)
    }

    pub fn list_job_watches(&self, chat_id_filter: Option<i64>, active_only: bool) -> Result<Vec<crate::watch::JobWatchRecord>> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let mut out = Vec::new();
        let sql = match (chat_id_filter, active_only) {
            (Some(_), true) => {
                "SELECT id, label, chat_id, cwd, check_kind, check_target, done_marker, fail_marker, \
                 interval_secs, max_age_secs, status, last_stage, last_progress, consecutive_errors, \
                 created_at, expires_at, last_checked_at, final_report, delivered \
                 FROM job_watches WHERE chat_id = ?1 AND status = 'active' ORDER BY id ASC"
            }
            (Some(_), false) => {
                "SELECT id, label, chat_id, cwd, check_kind, check_target, done_marker, fail_marker, \
                 interval_secs, max_age_secs, status, last_stage, last_progress, consecutive_errors, \
                 created_at, expires_at, last_checked_at, final_report, delivered \
                 FROM job_watches WHERE chat_id = ?1 ORDER BY id DESC LIMIT 20"
            }
            (None, true) => {
                "SELECT id, label, chat_id, cwd, check_kind, check_target, done_marker, fail_marker, \
                 interval_secs, max_age_secs, status, last_stage, last_progress, consecutive_errors, \
                 created_at, expires_at, last_checked_at, final_report, delivered \
                 FROM job_watches WHERE status = 'active' ORDER BY id ASC"
            }
            (None, false) => {
                "SELECT id, label, chat_id, cwd, check_kind, check_target, done_marker, fail_marker, \
                 interval_secs, max_age_secs, status, last_stage, last_progress, consecutive_errors, \
                 created_at, expires_at, last_checked_at, final_report, delivered \
                 FROM job_watches ORDER BY id DESC LIMIT 20"
            }
        };
        let mut stmt = conn.prepare(sql)?;
        if let Some(cid) = chat_id_filter {
            let rows = stmt.query_map(rusqlite::params![cid], row_to_job_watch)?;
            for r in rows {
                out.push(r?);
            }
        } else {
            let rows = stmt.query_map([], row_to_job_watch)?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }

    pub fn update_job_watch_poll(
        &self,
        id: i64,
        status: &str,
        stage: &str,
        progress: &str,
        consecutive_errors: u32,
        checked_at: &str,
        final_report: Option<&str>,
        delivered: bool,
    ) -> Result<()> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        conn.execute(
            "UPDATE job_watches \
             SET status = ?1, last_stage = ?2, last_progress = ?3, consecutive_errors = ?4, \
                 last_checked_at = ?5, final_report = COALESCE(?6, final_report), \
                 delivered = CASE WHEN ?7 = 1 THEN 1 ELSE delivered END \
             WHERE id = ?8",
            rusqlite::params![
                status,
                stage,
                progress,
                consecutive_errors as i64,
                checked_at,
                final_report,
                if delivered { 1i64 } else { 0i64 },
                id
            ],
        )?;
        Ok(())
    }

    pub fn cancel_job_watch(&self, id: i64, chat_id_filter: Option<i64>) -> Result<bool> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let n = match chat_id_filter {
            Some(cid) => conn.execute(
                "UPDATE job_watches SET status = 'cancelled' WHERE id = ?1 AND chat_id = ?2 AND status = 'active'",
                rusqlite::params![id, cid],
            )?,
            None => conn.execute(
                "UPDATE job_watches SET status = 'cancelled' WHERE id = ?1 AND status = 'active'",
                rusqlite::params![id],
            )?,
        };
        Ok(n > 0)
    }

    // ---------- Pelacak Bacaan Berkas per Sesi (`session_read_files`, v0.5.32) ----------

    pub fn upsert_session_read_file(&self, session_id: &str, entry: &PersistedReadFile) -> Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        self.materialize_if_pending(&conn, session_id)?;
        let ts = now();
        conn.execute(
            "INSERT INTO session_read_files \
             (session_id, dedup_key, rel_path, canonical_path, start_line, end_line, content_sha256, mtime_ns, file_size, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10) \
             ON CONFLICT(session_id, dedup_key) DO UPDATE SET \
               rel_path = excluded.rel_path, \
               canonical_path = excluded.canonical_path, \
               start_line = excluded.start_line, \
               end_line = excluded.end_line, \
               content_sha256 = excluded.content_sha256, \
               mtime_ns = excluded.mtime_ns, \
               file_size = excluded.file_size, \
               updated_at = excluded.updated_at",
            rusqlite::params![
                session_id,
                entry.dedup_key,
                entry.rel_path,
                entry.canonical_path,
                entry.start_line.map(|v| v as i64),
                entry.end_line.map(|v| v as i64),
                entry.content_sha256,
                entry.mtime_ns.to_string(),
                entry.file_size as i64,
                ts,
            ],
        )?;
        Ok(())
    }

    pub fn load_session_read_files(&self, session_id: &str) -> Result<Vec<PersistedReadFile>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = conn.prepare(
            "SELECT dedup_key, rel_path, canonical_path, start_line, end_line, content_sha256, mtime_ns, file_size \
             FROM session_read_files WHERE session_id = ?1 ORDER BY updated_at ASC",
        )?;
        let rows = stmt.query_map(rusqlite::params![session_id], |r| {
            let start_line: Option<i64> = r.get(3)?;
            let end_line: Option<i64> = r.get(4)?;
            let mtime_str: String = r.get(6)?;
            let file_size: i64 = r.get(7)?;
            Ok(PersistedReadFile {
                dedup_key: r.get(0)?,
                rel_path: r.get(1)?,
                canonical_path: r.get(2)?,
                start_line: start_line.filter(|&v| v > 0).map(|v| v as usize),
                end_line: end_line.filter(|&v| v > 0).map(|v| v as usize),
                content_sha256: r.get(5)?,
                mtime_ns: mtime_str.parse::<u128>().unwrap_or(0),
                file_size: file_size.max(0) as u64,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn delete_session_read_file_path(&self, session_id: &str, canonical_path: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            "DELETE FROM session_read_files WHERE session_id = ?1 AND canonical_path = ?2",
            rusqlite::params![session_id, canonical_path],
        )?;
        Ok(())
    }

    /// Ambil laporan watch terminal yang selesai saat sesi CLI tidak aktif, lalu tandai terkirim.
    pub fn take_undelivered_watch_reports(&self) -> Result<Vec<(i64, String, String)>> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, label, final_report FROM job_watches \
             WHERE chat_id = 0 AND status IN ('done', 'failed', 'expired') AND delivered = 0 AND final_report != '' \
             ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        for (id, _, _) in &out {
            let _ = conn.execute(
                "UPDATE job_watches SET delivered = 1 WHERE id = ?1",
                rusqlite::params![id],
            );
        }
        Ok(out)
    }

    /// Ambil laporan watch terminal tertunda khusus untuk folder kerja `normalized_cwd` (v0.5.9 Perbaikan 2),
    /// lalu tandai `delivered = 1` agar tidak pernah dilaporkan dua kali (baik oleh CLI maupun gateway).
    pub fn take_undelivered_watch_reports_for_cwd(
        &self,
        normalized_cwd: &str,
    ) -> Result<Vec<(i64, String, String)>> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, label, cwd, final_report FROM job_watches \
             WHERE status IN ('done', 'failed', 'expired') AND delivered = 0 AND final_report != '' \
             ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            let (id, label, row_cwd, rep) = r?;
            if crate::watch::normalize_watch_cwd(&row_cwd) == normalized_cwd {
                out.push((id, label, rep));
            }
        }
        for (id, _, _) in &out {
            let _ = conn.execute(
                "UPDATE job_watches SET delivered = 1 WHERE id = ?1",
                rusqlite::params![id],
            );
        }
        Ok(out)
    }

    // ---------- Perbaikan 1 (v0.5.10): Persistensi state & pemulihan watchdog Gateway ----------

    pub fn set_gateway_state(&self, key: &str, value: &str) -> Result<()> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let ts = now();
        conn.execute(
            "INSERT INTO gateway_state (key, value, updated_at) VALUES (?1, ?2, ?3) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            rusqlite::params![key, value, ts],
        )?;
        Ok(())
    }

    pub fn get_gateway_state(&self, key: &str) -> Result<Option<(String, String)>> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let mut stmt = conn.prepare("SELECT value, updated_at FROM gateway_state WHERE key = ?1")?;
        let mut rows = stmt.query_map(rusqlite::params![key], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        match rows.next() {
            Some(r) => Ok(Some(r?)),
            None => Ok(None),
        }
    }

    pub fn delete_gateway_state(&self, key: &str) -> Result<()> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        conn.execute("DELETE FROM gateway_state WHERE key = ?1", rusqlite::params![key])?;
        Ok(())
    }

    const MODEL_CONTEXT_CACHE_KEY: &'static str = "model_context_cache";

    /// Muat cache persisten kapasitas context window model AI hasil deteksi API `/models`
    /// agar TUI, CLI, Plain REPL, Telegram, dan compaction langsung mengetahui limit akurat lintas restart.
    pub fn load_model_context_cache(&self) -> std::collections::HashMap<String, usize> {
        let Ok(Some((raw, _))) = self.get_gateway_state(Self::MODEL_CONTEXT_CACHE_KEY) else {
            return std::collections::HashMap::new();
        };
        serde_json::from_str::<std::collections::HashMap<String, usize>>(&raw)
            .unwrap_or_default()
            .into_iter()
            .filter(|(k, v)| !k.trim().is_empty() && *v >= 1024)
            .collect()
    }

    /// Simpan cache kapasitas context window model AI ke SQLite (`gateway_state`),
    /// dibatasi maks 512 entri agar tetap ringan.
    pub fn save_model_context_cache(
        &self,
        cache: &std::collections::HashMap<String, usize>,
    ) -> Result<()> {
        let mut entries: Vec<(&String, &usize)> = cache
            .iter()
            .filter(|(k, v)| !k.trim().is_empty() && **v >= 1024)
            .collect();
        entries.sort_by(|a, b| a.0.cmp(b.0));
        if entries.len() > 512 {
            entries.truncate(512);
        }
        let capped: std::collections::BTreeMap<&str, usize> =
            entries.into_iter().map(|(k, v)| (k.as_str(), *v)).collect();
        let json = serde_json::to_string(&capped)?;
        self.set_gateway_state(Self::MODEL_CONTEXT_CACHE_KEY, &json)
    }

    /// Gabungkan hasil deteksi context window baru `(model_id, context_limit)` ke cache persisten SQLite.
    pub fn upsert_model_context_cache(
        &self,
        new_entries: &[(String, usize)],
    ) -> Result<std::collections::HashMap<String, usize>> {
        let mut merged = self.load_model_context_cache();
        let mut changed = false;
        for (id, limit) in new_entries {
            let key = id.trim();
            if key.is_empty() || *limit < 1024 {
                continue;
            }
            if merged.get(key).copied() != Some(*limit) {
                merged.insert(key.to_string(), *limit);
                changed = true;
            }
        }
        if changed {
            self.save_model_context_cache(&merged)?;
        }
        Ok(merged)
    }

    /// Penanda bahwa user secara eksplisit menjalankan `/new` (atau `--new`) dan belum mengirim pesan,
    /// sehingga restart sebelum pesan pertama tetap menghormati sesi baru yang bersih.
    pub const SESSION_POINTER_NEW: &'static str = "__new__";

    fn cli_session_state_key(cwd: &str) -> String {
        let norm = cwd.trim_end_matches(['/', '\\']);
        let norm = if norm.is_empty() { cwd } else { norm };
        format!("cli_last_session:{norm}")
    }

    fn telegram_session_state_key(chat_id: i64) -> String {
        format!("tg_chat_session:{chat_id}")
    }

    /// Ambil pointer sesi aktif terakhir untuk terminal (CLI/TUI) di folder kerja `cwd`.
    pub fn get_cli_last_session(&self, cwd: &str) -> Result<Option<String>> {
        Ok(self
            .get_gateway_state(&Self::cli_session_state_key(cwd))?
            .map(|(v, _)| v))
    }

    /// Simpan pointer sesi aktif terakhir untuk terminal (CLI/TUI) di folder kerja `cwd`.
    pub fn set_cli_last_session(&self, cwd: &str, session_id: &str) -> Result<()> {
        self.set_gateway_state(&Self::cli_session_state_key(cwd), session_id)
    }

    /// Ambil pointer sesi aktif terakhir untuk `chat_id` Telegram tertentu (persisten lintas restart/idle).
    pub fn get_telegram_chat_session(&self, chat_id: i64) -> Result<Option<String>> {
        Ok(self
            .get_gateway_state(&Self::telegram_session_state_key(chat_id))?
            .map(|(v, _)| v))
    }

    /// Simpan pointer sesi aktif terakhir untuk `chat_id` Telegram tertentu.
    pub fn set_telegram_chat_session(&self, chat_id: i64, session_id: &str) -> Result<()> {
        self.set_gateway_state(&Self::telegram_session_state_key(chat_id), session_id)
    }

    /// Tentukan sesi yang harus dilanjutkan saat terminal (`selen`) dibuka kembali di `cwd`.
    /// - Jika `explicit_resume == false` (auto-resume saat `selen` biasa) dan pointer == `__new__`,
    ///   mengembalikan `Ok(None)` agar `/new` / `--new` yang belum berisi pesan tetap dihormati.
    /// - Jika pointer menunjuk ID sesi yang valid di SQLite, mengembalikan sesi tersebut (termasuk
    ///   sesi lama yang terakhir dipilih via `/resume`).
    /// - Jika pointer belum ada atau sesinya sudah dihapus, fallback ke `latest_session(cwd)`.
    pub fn resolve_cli_resume_session(
        &self,
        cwd: &str,
        explicit_resume: bool,
    ) -> Result<Option<SessionInfo>> {
        if let Some(ptr) = self.get_cli_last_session(cwd)? {
            if ptr == Self::SESSION_POINTER_NEW {
                if !explicit_resume {
                    return Ok(None);
                }
            } else if let Some(info) = self.session_by_id(&ptr)? {
                return Ok(Some(info));
            }
        }
        self.latest_session(cwd)
    }

    /// Tentukan sesi yang harus dilanjutkan untuk `chat_id` Telegram saat gateway restart atau
    /// sesudah sesi di-evict karena idle.
    /// - Jika pointer == `__new__`, kembalikan `Ok(None)` (menghormati `/new` terakhir user).
    /// - Jika pointer menunjuk ID sesi valid di SQLite, kembalikan sesi tersebut.
    /// - Jika belum ada pointer (mis. baru upgrade dari versi lama) atau sesi terhapus,
    ///   fallback ke `latest_session(cwd)` agar percakapan terakhir tetap nyambung!
    pub fn resolve_telegram_resume_session(
        &self,
        chat_id: i64,
        cwd: &str,
    ) -> Result<Option<SessionInfo>> {
        if let Some(ptr) = self.get_telegram_chat_session(chat_id)? {
            if ptr == Self::SESSION_POINTER_NEW {
                return Ok(None);
            }
            if let Some(info) = self.session_by_id(&ptr)? {
                return Ok(Some(info));
            }
        }
        self.latest_session(cwd)
    }

    /// Catat penanda bahwa gateway keluar karena watchdog agar saat bangun kembali
    /// ia mengirim 1 catatan pemulihan dan memproses pesan tertahan (tanpa `skip_backlog`).
    pub fn record_gateway_recovery(&self, chat_id: i64, reason: &str) -> Result<()> {
        let payload = serde_json::json!({
            "chat_id": chat_id,
            "reason": reason,
            "ts": now(),
        })
        .to_string();
        self.set_gateway_state("pending_recovery", &payload)
    }

    /// Ambil dan langsung hapus penanda pemulihan watchdog (tepat sekali pakai, anti-loop restart).
    pub fn take_gateway_recovery(&self) -> Result<Option<(i64, String, String)>> {
        let Some((raw, updated_at)) = self.get_gateway_state("pending_recovery")? else {
            return Ok(None);
        };
        let _ = self.delete_gateway_state("pending_recovery");
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
            let chat_id = v.get("chat_id").and_then(|x| x.as_i64()).unwrap_or(0);
            let reason = v
                .get("reason")
                .and_then(|x| x.as_str())
                .unwrap_or("watchdog macet")
                .to_string();
            let ts = v
                .get("ts")
                .and_then(|x| x.as_str())
                .unwrap_or(&updated_at)
                .to_string();
            return Ok(Some((chat_id, reason, ts)));
        }
        Ok(Some((0, raw, updated_at)))
    }

    pub fn save_gateway_offset(&self, offset: i64) -> Result<()> {
        self.set_gateway_state("last_update_offset", &offset.to_string())
    }

    pub fn load_gateway_offset(&self) -> Result<Option<i64>> {
        Ok(self
            .get_gateway_state("last_update_offset")?
            .and_then(|(v, _)| v.trim().parse::<i64>().ok()))
    }

    // ---------- Perbaikan 7 (v0.5.7): Laporan `/usage` langsung dari tabel `usage` ----------

    pub fn usage_report(&self, session_id: &str, today_utc_prefix: &str) -> Result<UsageReportSummary> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let review_sid = format!("review:{session_id}");
        let mut session_rows = Vec::new();
        {
            let mut stmt = conn.prepare(
                "SELECT model, kind, COUNT(*), COALESCE(SUM(input_tokens), 0), COALESCE(SUM(output_tokens), 0), \
                        COALESCE(SUM(cache_read_tokens), 0), COALESCE(SUM(cache_write_tokens), 0) \
                 FROM usage WHERE session_id = ?1 OR session_id = ?2 \
                 GROUP BY model, kind ORDER BY kind ASC, model ASC",
            )?;
            let rows = stmt.query_map(rusqlite::params![session_id, review_sid], |row| {
                Ok(UsageBreakdownRow {
                    model: row.get(0)?,
                    kind: row.get(1)?,
                    calls: row.get::<_, i64>(2).unwrap_or(0).max(0) as u64,
                    input_tokens: row.get::<_, i64>(3).unwrap_or(0).max(0) as u64,
                    output_tokens: row.get::<_, i64>(4).unwrap_or(0).max(0) as u64,
                    cache_read_tokens: row.get::<_, i64>(5).unwrap_or(0).max(0) as u64,
                    cache_write_tokens: row.get::<_, i64>(6).unwrap_or(0).max(0) as u64,
                })
            })?;
            for r in rows {
                session_rows.push(r?);
            }
        }
        let like_prefix = format!("{today_utc_prefix}%");
        let mut today_rows = Vec::new();
        {
            let mut stmt = conn.prepare(
                "SELECT model, kind, COUNT(*), COALESCE(SUM(input_tokens), 0), COALESCE(SUM(output_tokens), 0), \
                        COALESCE(SUM(cache_read_tokens), 0), COALESCE(SUM(cache_write_tokens), 0) \
                 FROM usage WHERE ts LIKE ?1 \
                 GROUP BY model, kind ORDER BY kind ASC, model ASC",
            )?;
            let rows = stmt.query_map(rusqlite::params![like_prefix], |row| {
                Ok(UsageBreakdownRow {
                    model: row.get(0)?,
                    kind: row.get(1)?,
                    calls: row.get::<_, i64>(2).unwrap_or(0).max(0) as u64,
                    input_tokens: row.get::<_, i64>(3).unwrap_or(0).max(0) as u64,
                    output_tokens: row.get::<_, i64>(4).unwrap_or(0).max(0) as u64,
                    cache_read_tokens: row.get::<_, i64>(5).unwrap_or(0).max(0) as u64,
                    cache_write_tokens: row.get::<_, i64>(6).unwrap_or(0).max(0) as u64,
                })
            })?;
            for r in rows {
                today_rows.push(r?);
            }
        }
        Ok(UsageReportSummary {
            session_id: session_id.to_string(),
            today_date: today_utc_prefix.to_string(),
            session_rows,
            today_rows,
        })
    }

    // ---------- Checkpoint Giliran Persisten (v0.5.37 — Masalah 1) ----------

    pub fn save_session_checkpoint(
        &self,
        session_id: &str,
        reason: &str,
        summary: &str,
        plan_json: &str,
        edited_files_json: &str,
    ) -> Result<i64> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        self.materialize_if_pending(&conn, session_id)?;
        conn.execute(
            "INSERT INTO session_checkpoints (session_id, reason, summary, plan_json, edited_files_json, consumed, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6)",
            rusqlite::params![session_id, reason, summary, plan_json, edited_files_json, now()],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn latest_unconsumed_checkpoint(
        &self,
        session_id: &str,
    ) -> Result<Option<SessionCheckpointRecord>> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, session_id, reason, summary, plan_json, edited_files_json, consumed, created_at \
             FROM session_checkpoints \
             WHERE session_id = ?1 AND consumed = 0 \
             ORDER BY id DESC LIMIT 1",
        )?;
        let mut rows = stmt.query_map(rusqlite::params![session_id], |r| {
            Ok(SessionCheckpointRecord {
                id: r.get(0)?,
                session_id: r.get(1)?,
                reason: r.get(2)?,
                summary: r.get(3)?,
                plan_json: r.get(4)?,
                edited_files_json: r.get(5)?,
                consumed: r.get::<_, i64>(6).unwrap_or(0) != 0,
                created_at: r.get(7)?,
            })
        })?;
        match rows.next() {
            Some(Ok(rec)) => Ok(Some(rec)),
            Some(Err(e)) => Err(e.into()),
            None => Ok(None),
        }
    }

    pub fn mark_checkpoint_consumed(&self, checkpoint_id: i64) -> Result<()> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        conn.execute(
            "UPDATE session_checkpoints SET consumed = 1 WHERE id = ?1",
            rusqlite::params![checkpoint_id],
        )?;
        Ok(())
    }

    // ---------- Fakta Lingkungan Sesi Persisten (v0.5.37 — Masalah 9) ----------

    pub fn upsert_session_env_fact(
        &self,
        session_id: &str,
        fact_key: &str,
        fact_text: &str,
    ) -> Result<()> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        self.materialize_if_pending(&conn, session_id)?;
        conn.execute(
            "INSERT INTO session_env_facts (session_id, fact_key, fact_text, updated_at) \
             VALUES (?1, ?2, ?3, ?4) \
             ON CONFLICT(session_id, fact_key) DO UPDATE SET fact_text = excluded.fact_text, updated_at = excluded.updated_at",
            rusqlite::params![session_id, fact_key, fact_text, now()],
        )?;
        Ok(())
    }

    pub fn delete_session_env_fact(&self, session_id: &str, fact_key: &str) -> Result<()> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        conn.execute(
            "DELETE FROM session_env_facts WHERE session_id = ?1 AND fact_key = ?2",
            rusqlite::params![session_id, fact_key],
        )?;
        Ok(())
    }

    pub fn load_session_env_facts(&self, session_id: &str) -> Result<Vec<(String, String)>> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let mut stmt = conn.prepare(
            "SELECT fact_key, fact_text FROM session_env_facts WHERE session_id = ?1 ORDER BY updated_at ASC",
        )?;
        let rows = stmt.query_map(rusqlite::params![session_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    // ---------- Jejak Audit Percobaan Model (`assistant/attempt`, v0.5.37 — Masalah 7) ----------

    pub fn record_assistant_attempt(&self, rec: &AssistantAttemptRecord) -> Result<i64> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        self.materialize_if_pending(&conn, &rec.session_id)?;
        let ts = if rec.created_at.is_empty() {
            now()
        } else {
            rec.created_at.clone()
        };
        conn.execute(
            "INSERT INTO assistant_attempts \
             (session_id, step_idx, attempt_idx, model, finish_reason, input_tokens, output_tokens, outcome, backoff_ms, detail, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            rusqlite::params![
                rec.session_id,
                rec.step_idx as i64,
                rec.attempt_idx as i64,
                rec.model,
                rec.finish_reason,
                rec.input_tokens as i64,
                rec.output_tokens as i64,
                rec.outcome,
                rec.backoff_ms as i64,
                crate::security::redact_secrets(&rec.detail),
                ts,
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn list_assistant_attempts(
        &self,
        session_id: &str,
        limit: usize,
    ) -> Result<Vec<AssistantAttemptRecord>> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, session_id, step_idx, attempt_idx, model, finish_reason, input_tokens, output_tokens, outcome, backoff_ms, detail, created_at \
             FROM assistant_attempts WHERE session_id = ?1 ORDER BY id ASC LIMIT ?2",
        )?;
        let rows = stmt.query_map(rusqlite::params![session_id, limit as i64], |r| {
            Ok(AssistantAttemptRecord {
                id: r.get(0)?,
                session_id: r.get(1)?,
                step_idx: r.get::<_, i64>(2).unwrap_or(0).max(0) as usize,
                attempt_idx: r.get::<_, i64>(3).unwrap_or(0).max(0) as usize,
                model: r.get(4)?,
                finish_reason: r.get(5)?,
                input_tokens: r.get::<_, i64>(6).unwrap_or(0).max(0) as u64,
                output_tokens: r.get::<_, i64>(7).unwrap_or(0).max(0) as u64,
                outcome: r.get(8)?,
                backoff_ms: r.get::<_, i64>(9).unwrap_or(0).max(0) as u64,
                detail: r.get(10)?,
                created_at: r.get(11)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    // ---------- Jejak Penerimaan Pesan Gateway (`gateway_ingress_log`, v0.5.37 — Masalah 8) ----------

    pub fn record_gateway_ingress(
        &self,
        chat_id: i64,
        user_id: i64,
        update_id: i64,
        message_id: i64,
        text_preview: &str,
    ) -> Result<i64> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let ts = now();
        let safe_preview: String = crate::security::redact_secrets(text_preview)
            .replace(['\r', '\n'], " ")
            .chars()
            .take(160)
            .collect();
        conn.execute(
            "INSERT INTO gateway_ingress_log \
             (chat_id, user_id, update_id, message_id, text_preview, status, reason, session_id, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, 'received', '', '', ?6, ?6)",
            rusqlite::params![chat_id, user_id, update_id, message_id, safe_preview, ts],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn update_gateway_ingress(
        &self,
        ingress_id: i64,
        status: &str,
        reason: &str,
        session_id: &str,
    ) -> Result<()> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let safe_reason: String = crate::security::redact_secrets(reason)
            .chars()
            .take(240)
            .collect();
        conn.execute(
            "UPDATE gateway_ingress_log SET status = ?2, reason = ?3, session_id = ?4, updated_at = ?5 WHERE id = ?1",
            rusqlite::params![ingress_id, status, safe_reason, session_id, now()],
        )?;
        Ok(())
    }

    pub fn list_gateway_ingress(
        &self,
        chat_id: Option<i64>,
        limit: usize,
    ) -> Result<Vec<GatewayIngressRecord>> {
        let conn = self.conn.lock().expect("mutex store poisoned");
        let mut out = Vec::new();
        if let Some(cid) = chat_id {
            let mut stmt = conn.prepare(
                "SELECT id, chat_id, user_id, update_id, message_id, text_preview, status, reason, session_id, created_at, updated_at \
                 FROM gateway_ingress_log WHERE chat_id = ?1 ORDER BY id DESC LIMIT ?2",
            )?;
            let rows = stmt.query_map(rusqlite::params![cid, limit as i64], row_to_gateway_ingress)?;
            for r in rows {
                out.push(r?);
            }
        } else {
            let mut stmt = conn.prepare(
                "SELECT id, chat_id, user_id, update_id, message_id, text_preview, status, reason, session_id, created_at, updated_at \
                 FROM gateway_ingress_log ORDER BY id DESC LIMIT ?1",
            )?;
            let rows = stmt.query_map(rusqlite::params![limit as i64], row_to_gateway_ingress)?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }
}

fn row_to_gateway_ingress(r: &rusqlite::Row<'_>) -> rusqlite::Result<GatewayIngressRecord> {
    Ok(GatewayIngressRecord {
        id: r.get(0)?,
        chat_id: r.get(1)?,
        user_id: r.get(2)?,
        update_id: r.get(3)?,
        message_id: r.get(4)?,
        text_preview: r.get(5)?,
        status: r.get(6)?,
        reason: r.get(7)?,
        session_id: r.get(8)?,
        created_at: r.get(9)?,
        updated_at: r.get(10)?,
    })
}

/// Rekaman checkpoint penutup giliran persisten (v0.5.37 — Masalah 1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCheckpointRecord {
    pub id: i64,
    pub session_id: String,
    pub reason: String,
    pub summary: String,
    pub plan_json: String,
    pub edited_files_json: String,
    pub consumed: bool,
    pub created_at: String,
}

/// Rekaman percobaan panggilan model per-attempt (`assistant/attempt`, v0.5.37 — Masalah 7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssistantAttemptRecord {
    pub id: i64,
    pub session_id: String,
    pub step_idx: usize,
    pub attempt_idx: usize,
    pub model: String,
    pub finish_reason: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub outcome: String,
    pub backoff_ms: u64,
    pub detail: String,
    pub created_at: String,
}

/// Rekaman jejak penerimaan pesan gateway Telegram (v0.5.37 — Masalah 8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayIngressRecord {
    pub id: i64,
    pub chat_id: i64,
    pub user_id: i64,
    pub update_id: i64,
    pub message_id: i64,
    pub text_preview: String,
    pub status: String,
    pub reason: String,
    pub session_id: String,
    pub created_at: String,
    pub updated_at: String,
}

/// Rincian 1 kelompok baris `usage` berdasarkan `(model, kind)` untuk `/usage` (Perbaikan 7 v0.5.7 + cache v0.5.19).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageBreakdownRow {
    pub model: String,
    pub kind: String,
    pub calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
}

/// Ringkasan lengkap `/usage` (sesi berjalan + total hari ini) langsung dari SQLite `usage`.
#[derive(Debug, Clone)]
pub struct UsageReportSummary {
    pub session_id: String,
    pub today_date: String,
    pub session_rows: Vec<UsageBreakdownRow>,
    pub today_rows: Vec<UsageBreakdownRow>,
}

fn row_to_job_watch(row: &rusqlite::Row<'_>) -> rusqlite::Result<crate::watch::JobWatchRecord> {
    Ok(crate::watch::JobWatchRecord {
        id: row.get(0)?,
        label: row.get(1)?,
        chat_id: row.get(2)?,
        cwd: row.get(3)?,
        check_kind: row.get(4)?,
        check_target: row.get(5)?,
        done_marker: row.get(6)?,
        fail_marker: row.get(7)?,
        interval_secs: row.get::<_, i64>(8).unwrap_or(60).max(30) as u64,
        max_age_secs: row.get::<_, i64>(9).unwrap_or(21600).max(60) as u64,
        status: row.get(10)?,
        last_stage: row.get(11)?,
        last_progress: row.get(12)?,
        consecutive_errors: row.get::<_, i64>(13).unwrap_or(0).max(0) as u32,
        created_at: row.get(14)?,
        expires_at: row.get(15)?,
        last_checked_at: row.get(16)?,
        final_report: row.get(17)?,
        delivered: row.get::<_, i64>(18).unwrap_or(0) != 0,
    })
}

fn default_long_task_steps(goal: &str) -> Vec<LongTaskStep> {
    let short: String = goal.chars().take(60).collect();
    vec![
        LongTaskStep {
            id: 1,
            title: format!("Rencanakan pemecahan tugas: {short}"),
            role: "planner".to_string(),
            status: "pending".to_string(),
            notes: String::new(),
        },
        LongTaskStep {
            id: 2,
            title: "Telusuri kode, simbol, & ketergantungan terkait".to_string(),
            role: "researcher".to_string(),
            status: "pending".to_string(),
            notes: String::new(),
        },
        LongTaskStep {
            id: 3,
            title: "Implementasikan perubahan kode seminimal & sebersih mungkin".to_string(),
            role: "coder".to_string(),
            status: "pending".to_string(),
            notes: String::new(),
        },
        LongTaskStep {
            id: 4,
            title: "Jalankan build, test, & cek regresi".to_string(),
            role: "tester".to_string(),
            status: "pending".to_string(),
            notes: String::new(),
        },
        LongTaskStep {
            id: 5,
            title: "Tinjau git diff, keamanan, & validasi akhir".to_string(),
            role: "reviewer".to_string(),
            status: "pending".to_string(),
            notes: String::new(),
        },
    ]
}

fn row_to_long_task(row: &rusqlite::Row<'_>) -> rusqlite::Result<LongTaskRecord> {
    let steps_json: String = row.get(4)?;
    let steps: Vec<LongTaskStep> = serde_json::from_str(&steps_json).unwrap_or_default();
    Ok(LongTaskRecord {
        id: row.get(0)?,
        cwd: row.get(1)?,
        goal: row.get(2)?,
        status: row.get(3)?,
        steps,
        checkpoint_note: row.get(5)?,
        tokens_used: row.get::<_, i64>(6).unwrap_or(0).max(0) as u64,
        token_budget: row.get::<_, i64>(7).unwrap_or(200_000).max(0) as u64,
        created_at: row.get(8)?,
        updated_at: row.get(9)?,
    })
}

/// Migrasi aman tabel `memories` dari database SelenCode versi lama.
fn migrate_memories_schema(conn: &Connection) -> Result<()> {
    let mut stmt = conn.prepare("PRAGMA table_info(memories)")?;
    let cols: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .filter_map(|r| r.ok())
        .collect();
    if !cols.iter().any(|c| c == "category") {
        conn.execute(
            "ALTER TABLE memories ADD COLUMN category TEXT NOT NULL DEFAULT 'general'",
            [],
        )
        .context("gagal migrasi kolom category pada tabel memories")?;
    }
    if !cols.iter().any(|c| c == "updated_at") {
        conn.execute(
            "ALTER TABLE memories ADD COLUMN updated_at TEXT NOT NULL DEFAULT ''",
            [],
        )
        .context("gagal migrasi kolom updated_at pada tabel memories")?;
    }
    Ok(())
}

/// Migrasi aman tabel `usage` untuk menambahkan kolom `kind` (`'main'` | `'review'` | dll.).
fn migrate_usage_schema(conn: &Connection) -> Result<()> {
    let mut stmt = conn.prepare("PRAGMA table_info(usage)")?;
    let cols: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .filter_map(|r| r.ok())
        .collect();
    if !cols.iter().any(|c| c == "kind") {
        conn.execute(
            "ALTER TABLE usage ADD COLUMN kind TEXT NOT NULL DEFAULT 'main'",
            [],
        )
        .context("gagal migrasi kolom kind pada tabel usage")?;
    }
    if !cols.iter().any(|c| c == "cache_read_tokens") {
        conn.execute(
            "ALTER TABLE usage ADD COLUMN cache_read_tokens INT NOT NULL DEFAULT 0",
            [],
        )
        .context("gagal migrasi kolom cache_read_tokens pada tabel usage")?;
    }
    if !cols.iter().any(|c| c == "cache_write_tokens") {
        conn.execute(
            "ALTER TABLE usage ADD COLUMN cache_write_tokens INT NOT NULL DEFAULT 0",
            [],
        )
        .context("gagal migrasi kolom cache_write_tokens pada tabel usage")?;
    }
    Ok(())
}

/// Migrasi aman tabel `review_runs` untuk menambahkan kolom telemetri cache (`cache_read_tokens` & `cache_write_tokens`).
fn migrate_review_schema(conn: &Connection) -> Result<()> {
    let mut stmt = conn.prepare("PRAGMA table_info(review_runs)")?;
    let cols: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .filter_map(|r| r.ok())
        .collect();
    if !cols.iter().any(|c| c == "cache_read_tokens") {
        conn.execute(
            "ALTER TABLE review_runs ADD COLUMN cache_read_tokens INT NOT NULL DEFAULT 0",
            [],
        )
        .context("gagal migrasi kolom cache_read_tokens pada tabel review_runs")?;
    }
    if !cols.iter().any(|c| c == "cache_write_tokens") {
        conn.execute(
            "ALTER TABLE review_runs ADD COLUMN cache_write_tokens INT NOT NULL DEFAULT 0",
            [],
        )
        .context("gagal migrasi kolom cache_write_tokens pada tabel review_runs")?;
    }
    if !cols.iter().any(|c| c == "covered_msg_count") {
        conn.execute(
            "ALTER TABLE review_runs ADD COLUMN covered_msg_count INT NOT NULL DEFAULT 0",
            [],
        )
        .context("gagal migrasi kolom covered_msg_count pada tabel review_runs")?;
    }
    if !cols.iter().any(|c| c == "event_id") {
        conn.execute(
            "ALTER TABLE review_runs ADD COLUMN event_id TEXT NOT NULL DEFAULT ''",
            [],
        )
        .context("gagal migrasi kolom event_id pada tabel review_runs")?;
    }
    if !cols.iter().any(|c| c == "call_index") {
        conn.execute(
            "ALTER TABLE review_runs ADD COLUMN call_index INT NOT NULL DEFAULT 1",
            [],
        )
        .context("gagal migrasi kolom call_index pada tabel review_runs")?;
    }
    if !cols.iter().any(|c| c == "event_calls") {
        conn.execute(
            "ALTER TABLE review_runs ADD COLUMN event_calls INT NOT NULL DEFAULT 1",
            [],
        )
        .context("gagal migrasi kolom event_calls pada tabel review_runs")?;
    }
    if !cols.iter().any(|c| c == "call_kind") {
        conn.execute(
            "ALTER TABLE review_runs ADD COLUMN call_kind TEXT NOT NULL DEFAULT 'initial'",
            [],
        )
        .context("gagal migrasi kolom call_kind pada tabel review_runs")?;
    }
    if !cols.iter().any(|c| c == "no_change_reason") {
        conn.execute(
            "ALTER TABLE review_runs ADD COLUMN no_change_reason TEXT NOT NULL DEFAULT ''",
            [],
        )
        .context("gagal migrasi kolom no_change_reason pada tabel review_runs")?;
    }
    let mut bstmt = conn.prepare("PRAGMA table_info(review_backups)")?;
    let bcols: Vec<String> = bstmt
        .query_map([], |row| row.get::<_, String>(1))?
        .filter_map(|r| r.ok())
        .collect();
    if !bcols.iter().any(|c| c == "file_existed_before") {
        conn.execute(
            "ALTER TABLE review_backups ADD COLUMN file_existed_before INTEGER NOT NULL DEFAULT 1",
            [],
        )
        .context("gagal migrasi kolom file_existed_before pada tabel review_backups")?;
    }
    Ok(())
}

/// Migrasi idempoten kolom metrik karakter & paginasi pada tabel `skill_usage_events` (`v0.5.75`)
/// agar DB produksi lama (`v0.5.74`) ter-upgrade mulus tanpa kehilangan data.
fn migrate_skill_usage_schema(conn: &Connection) -> Result<()> {
    let mut stmt = conn.prepare("PRAGMA table_info(skill_usage_events)")?;
    let cols: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .filter_map(|r| r.ok())
        .collect();
    for (col, ddl) in [
        (
            "file_chars",
            "ALTER TABLE skill_usage_events ADD COLUMN file_chars INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "delivered_chars",
            "ALTER TABLE skill_usage_events ADD COLUMN delivered_chars INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "paginated",
            "ALTER TABLE skill_usage_events ADD COLUMN paginated INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "part",
            "ALTER TABLE skill_usage_events ADD COLUMN part INTEGER NOT NULL DEFAULT 1",
        ),
        (
            "total_parts",
            "ALTER TABLE skill_usage_events ADD COLUMN total_parts INTEGER NOT NULL DEFAULT 1",
        ),
    ] {
        if !cols.iter().any(|c| c == col) {
            conn.execute(ddl, [])
                .with_context(|| format!("gagal migrasi kolom {col} pada tabel skill_usage_events"))?;
        }
    }
    Ok(())
}

/// Inisialisasi tabel bayangan FTS5 untuk pencarian lintas sesi tanpa menyentuh tabel `messages`.
fn init_fts_schema(conn: &Connection) {
    let _ = conn.execute_batch(
        "CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(\
            session_id UNINDEXED, \
            message_id UNINDEXED, \
            role UNINDEXED, \
            content_text, \
            tokenize='unicode61'\
        );",
    );
}

fn extract_searchable_text_from_blocks(blocks: &[Block]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for b in blocks {
        match b {
            Block::Text(t) if !t.trim().is_empty() => {
                let cut: String = t.trim().chars().take(4000).collect();
                parts.push(cut);
            }
            Block::ToolUse { name, args, .. } => {
                let a: String = args.to_string().chars().take(200).collect();
                parts.push(format!("[tool:{name}] {a}"));
            }
            Block::ToolResult { content, .. } if !content.trim().is_empty() => {
                let first: String = content.lines().take(3).collect::<Vec<_>>().join(" ");
                let cut: String = first.chars().take(400).collect();
                parts.push(cut);
            }
            _ => {}
        }
    }
    parts.join("\n")
}

/// Ubah kueri pengguna bebas menjadi ekspresi FTS5 yang aman dari syntax error (tanda hubung/kutip).
fn build_safe_fts_query(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let tokens: Vec<String> = trimmed
        .split_whitespace()
        .map(|tok| {
            tok.chars()
                .filter(|c| !c.is_control() && *c != '"' && *c != '\0')
                .collect::<String>()
        })
        .filter(|tok| !tok.is_empty())
        .take(16)
        .map(|tok| format!("\"{tok}\""))
        .collect();
    tokens.join(" AND ")
}

fn row_to_cron_job(row: &rusqlite::Row<'_>) -> rusqlite::Result<CronJobRecord> {
    let shell_json: String = row.get(5)?;
    let allowed_shell: Vec<String> = serde_json::from_str(&shell_json).unwrap_or_default();
    Ok(CronJobRecord {
        id: row.get(0)?,
        name: row.get(1)?,
        schedule_spec: row.get(2)?,
        prompt: row.get(3)?,
        cwd: row.get(4)?,
        allowed_shell,
        allow_write: row.get::<_, i64>(6).unwrap_or(0) != 0,
        enabled: row.get::<_, i64>(7).unwrap_or(1) != 0,
        chat_id: row.get(8)?,
        last_run_at: row.get(9)?,
        next_run_at: row.get(10)?,
        last_status: row.get(11)?,
        last_summary: row.get(12)?,
        created_at: row.get(13)?,
    })
}

/// Guard keamanan Project Memory: tolak isi kosong atau yang mengandung rahasia/token/password.
pub fn validate_memory_content(content: &str) -> Result<String> {
    let clean = content.trim();
    if clean.is_empty() {
        anyhow::bail!("isi memori tidak boleh kosong");
    }
    if crate::security::contains_secret(clean) {
        anyhow::bail!(
            "ditolak: memori proyek tidak boleh menyimpan rahasia, token, password, private key, atau API key"
        );
    }
    Ok(clean.to_string())
}

/// Apakah judul sesi masih placeholder default yang boleh diperbarui otomatis dari konteks?
pub fn is_placeholder_title(title: &str) -> bool {
    let t = title.trim();
    t.is_empty() || t == "(sesi baru)"
}

fn is_trivial_filler(text: &str) -> bool {
    let clean: String = text
        .trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || c.is_whitespace())
        .collect();
    let norm = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    matches!(
        norm.as_str(),
        "" | "halo"
            | "hai"
            | "hi"
            | "hello"
            | "hey"
            | "p"
            | "ping"
            | "ok"
            | "oke"
            | "okay"
            | "ya"
            | "iya"
            | "siap"
            | "lanjut"
            | "lanjutkan"
            | "lanjutt"
            | "tes"
            | "test"
            | "thanks"
            | "makasih"
            | "terima kasih"
            | "selamat pagi"
            | "selamat siang"
            | "selamat sore"
            | "selamat malam"
    )
}

/// Ringkas teks prompt menjadi judul sesi yang bersih, ringkas, & sesuai konteks (maks ~56 karakter).
pub fn summarize_prompt_title(raw: &str) -> String {
    // Kasus khusus: prompt pemulihan Long-Horizon Task -> ambil baris "Tujuan utama:".
    for line in raw.lines() {
        if let Some(rest) = line.trim().strip_prefix("Tujuan utama:") {
            let goal = rest.trim();
            if !goal.is_empty() {
                return truncate_title_words(goal, 56);
            }
        }
    }

    // Ambil baris substantif pertama di luar blok kode ```...``` dan tag sistem `[...]`.
    let mut in_fence = false;
    let mut chosen = String::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            continue;
        }
        let cleaned = trimmed.trim_start_matches(['#', '>', '-', '*', '•', ' ']);
        if !cleaned.is_empty() {
            chosen = cleaned.to_string();
            break;
        }
    }
    if chosen.is_empty() {
        chosen = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    } else {
        chosen = chosen.split_whitespace().collect::<Vec<_>>().join(" ");
    }

    // Pangkas kalimat pembuka basa-basi agar topik inti langsung terbaca di daftar /resume.
    const FILLER_PREFIXES: &[&str] = &[
        "halo selena,",
        "halo selena",
        "hai selena,",
        "hai selena",
        "hey selena,",
        "hey selena",
        "hi selena,",
        "hi selena",
        "selena,",
        "selena ",
        "tolong bantu aku ",
        "tolong bantu saya ",
        "tolong bantu ",
        "tolong ",
        "bisa tolong bantu ",
        "bisa tolong ",
        "bisa bantu ",
        "bantu aku ",
        "bantu saya ",
        "bantu ",
        "coba tolong ",
        "coba ",
        "mohon ",
        "please help me ",
        "please ",
        "can you please ",
        "can you ",
        "could you ",
        "help me ",
    ];
    let mut working = chosen.trim().to_string();
    for _ in 0..3 {
        let lower = working.to_ascii_lowercase();
        let mut stripped = false;
        for pref in FILLER_PREFIXES {
            if lower.starts_with(pref) {
                let candidate = working[pref.len()..].trim_start_matches([',', ':', '-', ' ']);
                if candidate.chars().count() >= 4 {
                    working = candidate.to_string();
                    stripped = true;
                    break;
                }
            }
        }
        if !stripped {
            break;
        }
    }

    // Jika ada lebih dari satu kalimat panjang, ambil kalimat pertama yang utuh.
    if working.chars().count() > 60 {
        if let Some(pos) = working.find(". ").or_else(|| working.find("? ")) {
            if pos >= 12 {
                working.truncate(pos);
            }
        }
    }

    let trimmed = working
        .trim()
        .trim_end_matches(['.', '?', '!', ',', ':', ';'])
        .trim();
    if trimmed.is_empty() {
        return "(sesi baru)".to_string();
    }

    // Kapitalisasi huruf awal bila kata biasa (bukan path/command seperti `/resume` atau `src/`).
    let formatted = if trimmed.starts_with('/')
        || trimmed.starts_with('.')
        || trimmed.starts_with("src/")
        || trimmed.starts_with("tests/")
    {
        trimmed.to_string()
    } else {
        let mut chars = trimmed.chars();
        match chars.next() {
            Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
            None => String::new(),
        }
    };

    truncate_title_words(&formatted, 56)
}

fn truncate_title_words(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out = String::new();
    for word in s.split_whitespace() {
        let next_len = if out.is_empty() {
            word.chars().count()
        } else {
            out.chars().count() + 1 + word.chars().count()
        };
        if next_len + 1 > max_chars {
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    if out.is_empty() {
        let cut: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{cut}…")
    } else {
        format!("{out}…")
    }
}

fn extract_blocks_text(blocks: &[Block]) -> String {
    blocks
        .iter()
        .filter_map(|b| match b {
            Block::Text(t) if !t.trim().is_empty() => Some(t.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Hasilkan judul sesi kontekstual dari 1 pesan user; kembalikan `None` bila pesan cuma basa-basi singkat.
pub fn infer_title_from_blocks(blocks: &[Block]) -> Option<String> {
    let text = extract_blocks_text(blocks);
    if text.trim().is_empty() || is_trivial_filler(&text) {
        return None;
    }
    let title = summarize_prompt_title(&text);
    if is_placeholder_title(&title) {
        None
    } else {
        Some(title)
    }
}

/// Simpulkan judul sesi kontekstual dari seluruh riwayat pesan sesi (lewati sapaan singkat di awal).
pub fn infer_session_title(messages: &[Message]) -> Option<String> {
    let mut fallback: Option<String> = None;
    for m in messages {
        if m.role != Role::User {
            continue;
        }
        if let Some(title) = infer_title_from_blocks(&m.content) {
            return Some(title);
        }
        if fallback.is_none() {
            let text = extract_blocks_text(&m.content);
            if !text.trim().is_empty() {
                let s = summarize_prompt_title(&text);
                if !is_placeholder_title(&s) {
                    fallback = Some(s);
                }
            }
        }
    }
    fallback
}
