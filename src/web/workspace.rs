//! Allowlist workspace tervalidasi kanonis (`fs::canonicalize` / anti path-traversal)
//! untuk `selen web`.

use crate::security::normalize_sandbox_path;
use serde::Serialize;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AllowedWorkspace {
    pub path: String,
    pub name: String,
    pub label: String,
    pub source: String,
    pub is_default: bool,
}

fn dir_label(p: &Path) -> String {
    p.file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| p.to_string_lossy().to_string())
}

/// Susun daftar workspace yang diizinkan dari direktori default, `extra_workspaces` di config,
/// dan env `SELEN_ALLOWED_WORKSPACES` (dipisah koma / titik koma).
pub fn discover_allowed_workspaces(
    default_dir: &Path,
    extra_workspaces: &[String],
    env_allowed: Option<&str>,
) -> Vec<AllowedWorkspace> {
    let mut out = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();

    let mut push_dir = |candidate: &Path, source: &str, is_default: bool| {
        if !candidate.exists() || !candidate.is_dir() {
            return;
        }
        let canon = normalize_sandbox_path(candidate);
        if seen.insert(canon.clone()) {
            let lbl = dir_label(&canon);
            out.push(AllowedWorkspace {
                path: canon.to_string_lossy().to_string(),
                name: lbl.clone(),
                label: lbl,
                source: source.to_string(),
                is_default,
            });
        }
    };

    push_dir(default_dir, "sandbox", true);

    for raw in extra_workspaces {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            push_dir(Path::new(trimmed), "config", false);
        }
    }

    if let Some(env_raw) = env_allowed {
        for part in env_raw.split([',', ';']) {
            let trimmed = part.trim();
            if !trimmed.is_empty() {
                push_dir(Path::new(trimmed), "env", false);
            }
        }
    }

    out
}

/// Validasi path `raw_path` terhadap daftar `allowed`:
/// - Menolak path kosong, `..` escape, maupun symlink yang mengarah ke luar direktori allowlist.
/// - Menerima tepat salah satu root di `allowed` ATAU subdirektori nyata di dalamnya.
pub fn resolve_allowed_workspace(
    raw_path: &str,
    allowed: &[AllowedWorkspace],
) -> Result<PathBuf, String> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Err("path workspace kosong".to_string());
    }
    let candidate = Path::new(trimmed);
    if !candidate.exists() || !candidate.is_dir() {
        return Err(format!("direktori workspace tidak ditemukan: {trimmed}"));
    }
    let canon = normalize_sandbox_path(candidate);
    for entry in allowed {
        let root = normalize_sandbox_path(Path::new(&entry.path));
        if canon == root || canon.starts_with(&root) {
            return Ok(canon);
        }
    }
    Err(format!(
        "akses workspace ditolak (di luar allowlist): {trimmed}"
    ))
}
