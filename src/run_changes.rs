//! Pelacakan perubahan berkas per run/giliran, diff terstruktur, snapshot bayangan pra-run,
//! serta pemulihan atomik (`v0.5.77` — adaptasi pola Hermes `tools/checkpoint_manager.py`
//! secara native tanpa menyentuh repositori `.git` pengguna).
//!
//! Cara kerja:
//! 1. Di awal giliran/run (`PreRunSnapshot::capture`), Selen mengambil snapshot bayangan ringan
//!    seluruh berkas proyek aktif di luar direktori derau (`.git`, `node_modules`, `target`,
//!    `.selencode`, berkas rahasia) — sehingga berkas yang dibuat, diubah, maupun **dihapus**
//!    lewat `write_file`, `edit_file`, `lsp_rename`, maupun `run_shell` semuanya tertangkap utuh.
//! 2. Di akhir giliran (`diff_against_disk`), keadaan sesudah dibandingkan byte-per-byte terhadap
//!    snapshot sebelum untuk menghitung status (`added`/`modified`/`deleted`), deteksi biner,
//!    statistik baris `+N -M` (`similar::TextDiff::from_lines`), dan menyimpan snapshot sebelum
//!    + sesudah ke SQLite (`run_changes` & `run_change_files`) mengikuti kebijakan retensi
//!    checkpoint (`MAX_CHANGE_SNAPSHOT_BYTES = 2 MB/berkas`, `MAX_RUN_CHANGES_PER_SESSION = 40`).
//! 3. Pemulihan (`Store::restore_run_changes`) mengembalikan seluruh folder proyek secara
//!    byte-identik ke keadaan pra-run: berkas diubah dipulihkan, berkas dihapus dihidupkan kembali,
//!    dan berkas baru dihapus beserta direktori kosong buatannya.

use serde::{Deserialize, Serialize};
use similar::{ChangeTag, TextDiff};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Batas ukuran konten snapshot per berkas (2 MB — selaras `MAX_CHECKPOINT_BYTES` pada `file_checkpoints`).
pub const MAX_CHANGE_SNAPSHOT_BYTES: usize = 2 * 1024 * 1024;
/// Batas jumlah run perubahan yang disimpan per sesi di SQLite (selaras `MAX_CHECKPOINT_TURNS = 40`).
pub const MAX_RUN_CHANGES_PER_SESSION: i64 = 40;
/// Batas jumlah berkas yang dipindai saat snapshot bayangan pra-run (jaring pengaman patologi monorepo).
pub const MAX_SNAPSHOT_FILES: usize = 6_000;
/// Batas total RAM konten snapshot bayangan untuk 1 run aktif (48 MB).
pub const MAX_SNAPSHOT_TOTAL_BYTES: usize = 48 * 1024 * 1024;
/// Batas karakter default tampilan unified diff untuk API / CLI agar tetap responsif.
pub const DEFAULT_DIFF_MAX_CHARS: usize = 160_000;
/// Jumlah maksimum baris berkas yang ditampilkan di ringkasan CLI & Telegram sebelum dilipat.
pub const DEFAULT_SUMMARY_MAX_FILES: usize = 10;

/// Direktori derau/build yang selalu dilewati saat pemindaian snapshot bayangan workspace.
const IGNORED_DIRS: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    "node_modules",
    "target",
    ".next",
    ".nuxt",
    ".svelte-kit",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".venv",
    "venv",
    ".selencode",
    ".cache",
    ".parcel-cache",
    ".turbo",
    ".ruff_cache",
    ".worktrees",
    "chrome_cdp_profile",
    ".idea",
    ".vscode",
    ".9router",
    ".hermes",
    ".config",
    ".pm2",
    ".npm",
    ".npm-global",
    ".local",
    ".ssh",
    ".gnupg",
    ".cargo",
    ".rustup",
    "backups",
    "deploy-backups",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FileChangeStatus {
    Added,
    Modified,
    Deleted,
}

impl FileChangeStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Added => "added",
            Self::Modified => "modified",
            Self::Deleted => "deleted",
        }
    }

    pub fn from_db(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "added" | "new" | "baru" => Self::Added,
            "deleted" | "removed" | "dihapus" => Self::Deleted,
            _ => Self::Modified,
        }
    }

    pub fn label_id(&self) -> &'static str {
        match self {
            Self::Added => "baru",
            Self::Modified => "diubah",
            Self::Deleted => "dihapus",
        }
    }

    pub fn symbol(&self) -> &'static str {
        match self {
            Self::Added => "+",
            Self::Modified => "~",
            Self::Deleted => "-",
        }
    }
}

/// Detail lengkap satu berkas yang berubah dalam sebuah run (termasuk blob sebelum/sesudah untuk DB).
#[derive(Debug, Clone)]
pub struct RunFileChange {
    pub rel_path: String,
    pub abs_path: String,
    pub status: FileChangeStatus,
    pub is_binary: bool,
    pub added_lines: usize,
    pub removed_lines: usize,
    pub before_size: u64,
    pub after_size: u64,
    pub before_existed: bool,
    pub before_content: Option<Vec<u8>>,
    pub after_content: Option<Vec<u8>>,
}

/// Rekaman lengkap satu run perubahan untuk disimpan ke SQLite.
#[derive(Debug, Clone)]
pub struct RunChangeRecord {
    pub run_id: String,
    pub session_id: String,
    pub turn_id: i64,
    pub cwd: String,
    pub file_count: usize,
    pub added_lines: usize,
    pub removed_lines: usize,
    pub created_at: String,
    pub files: Vec<RunFileChange>,
}

/// Ringkasan ringan satu berkas (tanpa blob isi) untuk API JSON, SSE `done`, CLI, dan Telegram.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunFileChangeSummary {
    pub rel_path: String,
    pub status: FileChangeStatus,
    pub is_binary: bool,
    pub added_lines: usize,
    pub removed_lines: usize,
    pub before_size: u64,
    pub after_size: u64,
}

/// Ringkasan satu run perubahan berkas (tanpa blob isi) untuk panel Web UI, CLI, dan Telegram.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunChangeSummary {
    pub run_id: String,
    pub session_id: String,
    pub turn_id: i64,
    pub cwd: String,
    pub file_count: usize,
    pub added_lines: usize,
    pub removed_lines: usize,
    pub restored_at: Option<String>,
    pub created_at: String,
    pub files: Vec<RunFileChangeSummary>,
}

impl RunChangeRecord {
    pub fn to_summary(&self) -> RunChangeSummary {
        RunChangeSummary {
            run_id: self.run_id.clone(),
            session_id: self.session_id.clone(),
            turn_id: self.turn_id,
            cwd: self.cwd.clone(),
            file_count: self.file_count,
            added_lines: self.added_lines,
            removed_lines: self.removed_lines,
            restored_at: None,
            created_at: self.created_at.clone(),
            files: self
                .files
                .iter()
                .map(|f| RunFileChangeSummary {
                    rel_path: f.rel_path.clone(),
                    status: f.status,
                    is_binary: f.is_binary,
                    added_lines: f.added_lines,
                    removed_lines: f.removed_lines,
                    before_size: f.before_size,
                    after_size: f.after_size,
                })
                .collect(),
        }
    }
}

/// Diff satu berkas dalam sebuah run untuk drawer Web UI & perintah `/diff <berkas>`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunFileDiff {
    pub run_id: String,
    pub rel_path: String,
    pub status: FileChangeStatus,
    pub is_binary: bool,
    pub added_lines: usize,
    pub removed_lines: usize,
    pub before_size: u64,
    pub after_size: u64,
    pub diff: Option<String>,
    pub truncated: bool,
}

/// Laporan hasil pemulihan satu run ke snapshot sebelum run berjalan.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunRestoreReport {
    pub run_id: String,
    pub restored_files: Vec<String>,
    pub recreated_files: Vec<String>,
    pub removed_files: Vec<String>,
    pub skipped_files: Vec<String>,
    pub restored_at: String,
}

#[derive(Debug, Clone)]
struct CapturedEntry {
    abs_path: PathBuf,
    size: u64,
    mtime_ns: i128,
    bytes: Option<Vec<u8>>,
}

/// Snapshot bayangan workspace yang diambil tepat sebelum giliran/run dimulai.
#[derive(Debug, Clone)]
pub struct PreRunSnapshot {
    cwd: PathBuf,
    entries: BTreeMap<String, CapturedEntry>,
}

impl PreRunSnapshot {
    /// Ambil snapshot bayangan seluruh berkas proyek di `cwd` (di luar direktori derau & rahasia).
    pub fn capture(cwd: &Path) -> Self {
        let mut entries = BTreeMap::new();
        let mut total_bytes = 0usize;
        if cwd.is_dir() {
            walk_workspace(cwd, cwd, &mut entries, &mut total_bytes);
        }
        Self {
            cwd: cwd.to_path_buf(),
            entries,
        }
    }

    /// Bandingkan keadaan disk saat ini terhadap snapshot pra-run untuk menyusun `RunChangeRecord`.
    /// `extra_before_snapshots`: daftar `(abs_path, before_bytes_opt)` dari tool `write_file`/`edit_file`/`lsp_rename`
    /// dalam giliran yang sama agar berkas di luar filter default atau > 2 MB tetap terdeteksi.
    pub fn diff_against_disk(
        &self,
        run_id: &str,
        session_id: &str,
        turn_id: i64,
        extra_before_snapshots: &[(PathBuf, Option<Vec<u8>>)],
    ) -> RunChangeRecord {
        let mut after_entries = BTreeMap::new();
        let mut after_total = 0usize;
        if self.cwd.is_dir() {
            walk_workspace(&self.cwd, &self.cwd, &mut after_entries, &mut after_total);
        }

        let mut before_map = self.entries.clone();
        let canon_cwd = crate::security::normalize_sandbox_path(&self.cwd);

        // Gabungkan sentuhan eksplisit dari UndoStack/tool (sentuhan pertama menang sebagai `before`).
        for (abs, maybe_before) in extra_before_snapshots {
            if crate::security::is_secret_file(abs) {
                continue;
            }
            let norm_abs = crate::security::normalize_sandbox_path(abs);
            let Ok(rel_path_buf) = norm_abs.strip_prefix(&canon_cwd) else {
                continue;
            };
            let rel = normalize_rel_path(rel_path_buf);
            if rel.is_empty() || is_ephemeral_db_file(&rel) {
                continue;
            }
            if !before_map.contains_key(&rel) {
                if let Some(b) = maybe_before {
                    before_map.insert(
                        rel.clone(),
                        CapturedEntry {
                            abs_path: norm_abs.clone(),
                            size: b.len() as u64,
                            mtime_ns: 0,
                            bytes: if b.len() <= MAX_CHANGE_SNAPSHOT_BYTES {
                                Some(b.clone())
                            } else {
                                None
                            },
                        },
                    );
                }
            }
            if !after_entries.contains_key(&rel) && norm_abs.is_file() {
                if let Ok(meta) = std::fs::metadata(&norm_abs) {
                    let sz = meta.len();
                    let bytes = if (sz as usize) <= MAX_CHANGE_SNAPSHOT_BYTES {
                        std::fs::read(&norm_abs).ok()
                    } else {
                        None
                    };
                    after_entries.insert(
                        rel,
                        CapturedEntry {
                            abs_path: norm_abs,
                            size: sz,
                            mtime_ns: file_mtime_ns(&meta),
                            bytes,
                        },
                    );
                }
            }
        }

        let mut all_keys: BTreeSet<String> = BTreeSet::new();
        all_keys.extend(before_map.keys().cloned());
        all_keys.extend(after_entries.keys().cloned());

        let mut files = Vec::new();
        let mut total_added = 0usize;
        let mut total_removed = 0usize;

        for rel in all_keys {
            let before = before_map.get(&rel);
            let after = after_entries.get(&rel);
            match (before, after) {
                (None, Some(a)) => {
                    let is_bin = a.bytes.as_deref().map(is_likely_binary).unwrap_or(true);
                    let (add, rem) = if is_bin {
                        (0, 0)
                    } else {
                        count_diff_lines(None, a.bytes.as_deref())
                    };
                    total_added += add;
                    total_removed += rem;
                    files.push(RunFileChange {
                        rel_path: rel,
                        abs_path: a.abs_path.to_string_lossy().to_string(),
                        status: FileChangeStatus::Added,
                        is_binary: is_bin,
                        added_lines: add,
                        removed_lines: rem,
                        before_size: 0,
                        after_size: a.size,
                        before_existed: false,
                        before_content: None,
                        after_content: a.bytes.clone(),
                    });
                }
                (Some(b), None) => {
                    let is_bin = b.bytes.as_deref().map(is_likely_binary).unwrap_or(true);
                    let (add, rem) = if is_bin {
                        (0, 0)
                    } else {
                        count_diff_lines(b.bytes.as_deref(), None)
                    };
                    total_added += add;
                    total_removed += rem;
                    files.push(RunFileChange {
                        rel_path: rel,
                        abs_path: b.abs_path.to_string_lossy().to_string(),
                        status: FileChangeStatus::Deleted,
                        is_binary: is_bin,
                        added_lines: add,
                        removed_lines: rem,
                        before_size: b.size,
                        after_size: 0,
                        before_existed: true,
                        before_content: b.bytes.clone(),
                        after_content: None,
                    });
                }
                (Some(b), Some(a)) => {
                    let unchanged = match (&b.bytes, &a.bytes) {
                        (Some(bb), Some(ab)) => bb == ab,
                        _ => b.size == a.size && b.mtime_ns == a.mtime_ns,
                    };
                    if unchanged {
                        continue;
                    }
                    let is_bin = b.bytes.as_deref().map(is_likely_binary).unwrap_or(true)
                        || a.bytes.as_deref().map(is_likely_binary).unwrap_or(true);
                    let (add, rem) = if is_bin {
                        (0, 0)
                    } else {
                        count_diff_lines(b.bytes.as_deref(), a.bytes.as_deref())
                    };
                    total_added += add;
                    total_removed += rem;
                    files.push(RunFileChange {
                        rel_path: rel,
                        abs_path: a.abs_path.to_string_lossy().to_string(),
                        status: FileChangeStatus::Modified,
                        is_binary: is_bin,
                        added_lines: add,
                        removed_lines: rem,
                        before_size: b.size,
                        after_size: a.size,
                        before_existed: true,
                        before_content: b.bytes.clone(),
                        after_content: a.bytes.clone(),
                    });
                }
                (None, None) => {}
            }
        }

        RunChangeRecord {
            run_id: run_id.to_string(),
            session_id: session_id.to_string(),
            turn_id,
            cwd: self.cwd.to_string_lossy().to_string(),
            file_count: files.len(),
            added_lines: total_added,
            removed_lines: total_removed,
            created_at: chrono::Utc::now().to_rfc3339(),
            files,
        }
    }
}

fn is_ignored_dir_name(name: &str) -> bool {
    IGNORED_DIRS.iter().any(|d| d.eq_ignore_ascii_case(name))
}

fn is_ephemeral_db_file(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    let file_name = lower.rsplit('/').next().unwrap_or(&lower);
    file_name == "selen.db"
        || file_name == "selencode.db"
        || file_name.ends_with(".db-wal")
        || file_name.ends_with(".db-shm")
        || file_name.ends_with(".db-journal")
        || file_name.ends_with(".sqlite-wal")
        || file_name.ends_with(".sqlite-shm")
        || file_name.ends_with(".sqlite-journal")
        || file_name.ends_with(".log")
}

fn normalize_rel_path(p: &Path) -> String {
    p.to_string_lossy()
        .replace('\\', "/")
        .trim_start_matches("./")
        .trim_start_matches('/')
        .to_string()
}

fn file_mtime_ns(meta: &std::fs::Metadata) -> i128 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0)
}

fn walk_workspace(
    root: &Path,
    dir: &Path,
    out: &mut BTreeMap<String, CapturedEntry>,
    total_bytes: &mut usize,
) {
    if out.len() >= MAX_SNAPSHOT_FILES {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<std::fs::DirEntry> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        if out.len() >= MAX_SNAPSHOT_FILES {
            break;
        }
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        // Jangan ikuti symlink agar tidak keluar sandbox atau terjebak lingkar direktori.
        if ft.is_symlink() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if ft.is_dir() {
            if is_ignored_dir_name(&name) {
                continue;
            }
            walk_workspace(root, &path, out, total_bytes);
            continue;
        }
        if !ft.is_file() {
            continue;
        }
        if crate::security::is_secret_file(&path) {
            continue;
        }
        let Ok(rel_buf) = path.strip_prefix(root) else {
            continue;
        };
        let rel = normalize_rel_path(rel_buf);
        if rel.is_empty() || is_ephemeral_db_file(&rel) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let sz = meta.len();
        let bytes = if (sz as usize) <= MAX_CHANGE_SNAPSHOT_BYTES
            && total_bytes.saturating_add(sz as usize) <= MAX_SNAPSHOT_TOTAL_BYTES
        {
            match std::fs::read(&path) {
                Ok(b) => {
                    *total_bytes = total_bytes.saturating_add(b.len());
                    Some(b)
                }
                Err(_) => None,
            }
        } else {
            None
        };
        out.insert(
            rel,
            CapturedEntry {
                abs_path: crate::security::normalize_sandbox_path(&path),
                size: sz,
                mtime_ns: file_mtime_ns(&meta),
                bytes,
            },
        );
    }
}

/// Deteksi apakah byte berkas bersifat biner (mengandung byte NUL pada 8 KB pertama atau bukan UTF-8 valid).
pub fn is_likely_binary(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    let probe = &bytes[..bytes.len().min(8192)];
    if probe.contains(&0u8) {
        return true;
    }
    std::str::from_utf8(bytes).is_err()
}

/// Hitung statistik baris `(+added, -removed)` dari dua buffer UTF-8 memakai `similar::TextDiff::from_lines`.
pub fn count_diff_lines(before: Option<&[u8]>, after: Option<&[u8]>) -> (usize, usize) {
    let old_s = before
        .and_then(|b| std::str::from_utf8(b).ok())
        .unwrap_or("");
    let new_s = after
        .and_then(|b| std::str::from_utf8(b).ok())
        .unwrap_or("");
    if old_s == new_s {
        return (0, 0);
    }
    let diff = TextDiff::from_lines(old_s, new_s);
    let mut added = 0usize;
    let mut removed = 0usize;
    for change in diff.iter_all_changes() {
        match change.tag() {
            ChangeTag::Insert => added += 1,
            ChangeTag::Delete => removed += 1,
            ChangeTag::Equal => {}
        }
    }
    (added, removed)
}

/// Bangun unified diff standar untuk satu berkas (`added`, `modified`, `deleted`).
/// Mengembalikan `(None, false)` untuk berkas biner.
pub fn build_unified_diff_for_file(
    before: Option<&[u8]>,
    after: Option<&[u8]>,
    rel_path: &str,
    status: FileChangeStatus,
    max_chars: usize,
) -> (Option<String>, bool) {
    let bin = before.map(is_likely_binary).unwrap_or(false)
        || after.map(is_likely_binary).unwrap_or(false);
    if bin {
        return (None, false);
    }
    let old_s = before
        .and_then(|b| std::str::from_utf8(b).ok())
        .unwrap_or("");
    let new_s = after
        .and_then(|b| std::str::from_utf8(b).ok())
        .unwrap_or("");
    let (header_old, header_new) = match status {
        FileChangeStatus::Added => ("/dev/null".to_string(), format!("b/{rel_path}")),
        FileChangeStatus::Deleted => (format!("a/{rel_path}"), "/dev/null".to_string()),
        FileChangeStatus::Modified => (format!("a/{rel_path}"), format!("b/{rel_path}")),
    };
    let diff = TextDiff::from_lines(old_s, new_s);
    let rendered = diff
        .unified_diff()
        .context_radius(3)
        .header(&header_old, &header_new)
        .to_string();
    let full = if rendered.is_empty() {
        format!("--- {header_old}\n+++ {header_new}\n")
    } else {
        rendered
    };
    if max_chars > 0 && full.chars().count() > max_chars {
        let clipped: String = full.chars().take(max_chars).collect();
        (
            Some(format!("{clipped}\n… (diff dipotong pada {max_chars} karakter)")),
            true,
        )
    } else {
        (Some(full), false)
    }
}

/// Format ukuran berkas ringkas (`420 B`, `12.4 KB`, `1.8 MB`) untuk berkas biner.
pub fn format_human_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", (bytes as f64) / 1024.0)
    } else {
        format!("{:.1} MB", (bytes as f64) / (1024.0 * 1024.0))
    }
}

/// Format blok ringkasan perubahan berkas yang ringkas untuk akhir giliran Terminal (CLI / TUI / Plain).
/// Dibatasi `max_files` baris (bawaan 10), sisanya dilipat menjadi `…dan N berkas lain`,
/// dilengkapi petunjuk `/diff <berkas>`.
pub fn format_cli_changes_block(
    summary: &RunChangeSummary,
    max_files: usize,
) -> Option<String> {
    if summary.file_count == 0 || summary.files.is_empty() {
        return None;
    }
    let cap = max_files.max(1);
    let mut lines = Vec::new();
    let short_run: String = summary.run_id.chars().take(8).collect();
    let restored_note = if summary.restored_at.is_some() {
        " · sudah dipulihkan"
    } else {
        ""
    };
    lines.push(format!(
        "✦ Perubahan berkas ({} berkas · +{} −{}{restored_note}) [run: {short_run}]:",
        summary.file_count, summary.added_lines, summary.removed_lines
    ));
    for f in summary.files.iter().take(cap) {
        if f.is_binary {
            let sz = match f.status {
                FileChangeStatus::Deleted => format_human_bytes(f.before_size),
                _ => format_human_bytes(f.after_size),
            };
            lines.push(format!(
                "  {} {}  [{} · biner {sz}]",
                f.status.symbol(),
                f.rel_path,
                f.status.label_id()
            ));
        } else {
            lines.push(format!(
                "  {} {}  +{} −{}",
                f.status.symbol(),
                f.rel_path,
                f.added_lines,
                f.removed_lines
            ));
        }
    }
    if summary.files.len() > cap {
        lines.push(format!("  …dan {} berkas lain", summary.files.len() - cap));
    }
    lines.push(
        "  Ketik `/diff <berkas>` untuk diff berkas tertentu, `/diff` untuk semua, atau `/undo` untuk pulihkan."
            .to_string(),
    );
    Some(lines.join("\n"))
}

/// Format ringkasan teks polos untuk Telegram sesudah run yang mengubah berkas (tanpa lampiran diff).
pub fn format_telegram_changes_summary(
    summary: &RunChangeSummary,
    max_files: usize,
) -> Option<String> {
    if summary.file_count == 0 || summary.files.is_empty() {
        return None;
    }
    let cap = max_files.max(1);
    let mut lines = Vec::new();
    lines.push(format!(
        "Perubahan berkas: {} berkas (+{} -{})",
        summary.file_count, summary.added_lines, summary.removed_lines
    ));
    for f in summary.files.iter().take(cap) {
        if f.is_binary {
            let sz = match f.status {
                FileChangeStatus::Deleted => format_human_bytes(f.before_size),
                _ => format_human_bytes(f.after_size),
            };
            lines.push(format!(
                "- [{}] {} (biner {})",
                f.status.label_id(),
                f.rel_path,
                sz
            ));
        } else {
            lines.push(format!(
                "- [{}] {} (+{} -{})",
                f.status.label_id(),
                f.rel_path,
                f.added_lines,
                f.removed_lines
            ));
        }
    }
    if summary.files.len() > cap {
        lines.push(format!("...dan {} berkas lain", summary.files.len() - cap));
    }
    Some(lines.join("\n"))
}
