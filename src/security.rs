use anyhow::{anyhow, Result};
use std::collections::HashSet;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Buang prefiks verbatim Windows (`\\?\C:\...` -> `C:\...`, `\\?\UNC\srv\sh` -> `\\srv\sh`)
/// agar `strip_prefix`, `starts_with`, `cmd.exe`, dan SQLite `cwd` selalu konsisten lintas OS.
pub fn strip_windows_verbatim(p: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let s = p.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    p.to_path_buf()
}

/// Normalisasi path sandbox (kanonisasi bila ada + buang prefiks verbatim Windows + bersihkan `.`/`..`).
pub fn normalize_sandbox_path(p: &Path) -> PathBuf {
    let base = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    normalize(&strip_windows_verbatim(&base))
}

/// Apakah nama file termasuk rahasia (tidak boleh dibaca/dikirim ke provider)?
/// Tahan terhadap perbedaan huruf besar/kecil (Windows/macOS), NTFS Alternate Data Stream (`:`),
/// dan melindungi file config/database/audit milik SelenCode sendiri.
pub fn is_secret_file(path: &Path) -> bool {
    let Some(raw_name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    // Tolak NTFS Alternate Data Streams (mis. `.env::$DATA`, `server.key:stream`)
    let base_name = raw_name.split(':').next().unwrap_or(raw_name);
    let trimmed = base_name.trim_end_matches(['.', ' ']);
    let name = trimmed.to_ascii_lowercase();
    if name.is_empty() {
        return false;
    }
    // Jika file memiliki ADS (`:` selain drive letter — di sini sudah file_name), blokir bila dasarnya rahasia
    // atau mengandung `::$data`.
    if raw_name.contains(':') {
        let lower_raw = raw_name.to_ascii_lowercase();
        if lower_raw.contains("::$data") {
            return true;
        }
    }
    name == ".env"
        || name.starts_with(".env.")
        || name.ends_with(".env")
        || name == ".git-credentials"
        || name == ".credentials"
        || name == "web_token"
        || name.ends_with(".key")
        || name.ends_with(".pem")
        || name.ends_with(".p12")
        || name.ends_with(".pfx")
        || name == "id_rsa"
        || name.starts_with("id_rsa.")
        || name.starts_with("id_rsa_")
        || name == "id_ed25519"
        || name.starts_with("id_ed25519.")
        || name == ".netrc"
        || name == ".npmrc"
        || name == ".pypirc"
        || name == "selencode.toml"
        || name == "selen.db"
        || name == "selen.db-wal"
        || name == "selen.db-shm"
        || name == "selencode.db"
        || name == "selencode.db-wal"
        || name == "selencode.db-shm"
        || name == "audit.jsonl"
        || name == "audit.log"
        || (name == "config.toml"
            && path
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .map(|p| p.eq_ignore_ascii_case("selencode"))
                .unwrap_or(false))
}

/// Normalisasi leksikal (tanpa menyentuh FS): buang `.`, proses `..` dengan pop.
fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Selesaikan path relatif terhadap cwd project dan PASTIKAN tetap di dalamnya.
/// Menolak `..` keluar, path absolut di luar cwd, dangling symlink keluar, dan
/// mengembalikan path kanonis agar symlink ke `.env` selalu tertangkap `is_secret_file`.
pub fn resolve_in_sandbox(cwd: &Path, path: &Path) -> Result<PathBuf> {
    resolve_in_workspaces(cwd, &[], path)
}

fn canonicalize_non_symlink_prefix(lex: &Path) -> PathBuf {
    let mut probe = lex.to_path_buf();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        match std::fs::symlink_metadata(&probe) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return lex.to_path_buf();
                }
                if let Ok(real) = probe.canonicalize() {
                    let mut out = normalize(&strip_windows_verbatim(&real));
                    for seg in tail.into_iter().rev() {
                        out.push(seg);
                    }
                    return normalize(&out);
                }
                return lex.to_path_buf();
            }
            Err(_) => {
                if let Some(name) = probe.file_name() {
                    tail.push(name.to_os_string());
                }
                if !probe.pop() {
                    return lex.to_path_buf();
                }
            }
        }
    }
}

/// Selesaikan target symlink secara iteratif (maks 16 hop, fail-closed bila siklik/terlalu dalam)
/// dan kanonisasi prefiks induk yang sudah ada di disk agar chained symlink (`a -> b -> /outside`)
/// maupun dangling symlink menuju `.env` tidak bisa lolos sandbox.
fn resolve_symlink_iteratively(start: &Path, fallback_root: &Path) -> Result<PathBuf> {
    let mut current = start.to_path_buf();
    for _ in 0..16 {
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                if let Ok(real) = current.canonicalize() {
                    return Ok(normalize(&strip_windows_verbatim(&real)));
                }
                let target = std::fs::read_link(&current).map_err(|_| {
                    anyhow!(
                        "path '{}' ditolak: symlink tidak dapat diverifikasi di dalam sandbox",
                        start.display()
                    )
                })?;
                let next = if target.is_absolute() {
                    normalize(&strip_windows_verbatim(&target))
                } else {
                    let parent = current.parent().unwrap_or(fallback_root);
                    let parent_real = parent
                        .canonicalize()
                        .map(|r| normalize(&strip_windows_verbatim(&r)))
                        .unwrap_or_else(|_| parent.to_path_buf());
                    normalize(&parent_real.join(&target))
                };
                let mut probe = next.clone();
                let mut tail: Vec<std::ffi::OsString> = Vec::new();
                let mut resolved_step = next;
                loop {
                    match std::fs::symlink_metadata(&probe) {
                        Ok(pm) => {
                            if pm.file_type().is_symlink() {
                                if let Ok(real_p) = probe.canonicalize() {
                                    let mut joined = normalize(&strip_windows_verbatim(&real_p));
                                    for seg in tail.into_iter().rev() {
                                        joined.push(seg);
                                    }
                                    resolved_step = normalize(&joined);
                                } else {
                                    let sub_t = std::fs::read_link(&probe).map_err(|_| {
                                        anyhow!("symlink berantai tidak dapat diverifikasi")
                                    })?;
                                    let sub_next = if sub_t.is_absolute() {
                                        normalize(&strip_windows_verbatim(&sub_t))
                                    } else {
                                        let pp = probe.parent().unwrap_or(fallback_root);
                                        normalize(&pp.join(sub_t))
                                    };
                                    let mut joined = sub_next;
                                    for seg in tail.into_iter().rev() {
                                        joined.push(seg);
                                    }
                                    resolved_step = normalize(&joined);
                                }
                                break;
                            }
                            if let Ok(real_p) = probe.canonicalize() {
                                let mut joined = normalize(&strip_windows_verbatim(&real_p));
                                for seg in tail.into_iter().rev() {
                                    joined.push(seg);
                                }
                                resolved_step = normalize(&joined);
                            }
                            break;
                        }
                        Err(_) => {
                            if let Some(name) = probe.file_name() {
                                tail.push(name.to_os_string());
                            }
                            if !probe.pop() {
                                break;
                            }
                        }
                    }
                }
                current = resolved_step;
            }
            Ok(_) => {
                if let Ok(real) = current.canonicalize() {
                    return Ok(normalize(&strip_windows_verbatim(&real)));
                }
                return Ok(normalize(&current));
            }
            Err(_) => {
                return Ok(normalize(&current));
            }
        }
    }
    Err(anyhow!(
        "path '{}' ditolak: rantai symlink terlalu dalam atau siklik",
        start.display()
    ))
}

/// Selesaikan path terhadap `cwd` ATAU daftar workspace tambahan yang dideklarasikan eksplisit
/// (v0.5.37 — Masalah 4, pola DeepSeek Harness `2026-06-17-filesystem-capability-seam.md`:
/// memisahkan `cwd` dasar dari daftar root containment yang sah).
/// Path di luar `cwd` maupun seluruh `extra_workspaces` — termasuk via `..` atau symlink/dangling
/// symlink keluar — TETAP ditolak keras (`ditolak: di luar folder project`).
pub fn resolve_in_workspaces(
    cwd: &Path,
    extra_workspaces: &[PathBuf],
    path: &Path,
) -> Result<PathBuf> {
    let cwd_abs = normalize_sandbox_path(cwd);
    let mut allowed_roots: Vec<PathBuf> = Vec::with_capacity(1 + extra_workspaces.len());
    allowed_roots.push(cwd_abs.clone());
    for extra in extra_workspaces {
        if !extra.as_os_str().is_empty() {
            let norm = normalize_sandbox_path(extra);
            if !allowed_roots.contains(&norm) {
                allowed_roots.push(norm);
            }
        }
    }
    let is_inside_any = |candidate: &Path| -> bool {
        allowed_roots.iter().any(|root| candidate.starts_with(root))
    };
    let roots_label = || -> String {
        if allowed_roots.len() == 1 {
            cwd_abs.display().to_string()
        } else {
            allowed_roots
                .iter()
                .map(|r| r.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        }
    };

    let clean_req = strip_windows_verbatim(path);
    let joined = if clean_req.is_absolute() {
        let lex = normalize(&clean_req);
        canonicalize_non_symlink_prefix(&lex)
    } else {
        normalize(&cwd_abs.join(&clean_req))
    };
    if !is_inside_any(&joined) {
        return Err(anyhow!(
            "path '{}' ditolak: di luar folder project ({}). \
             Gunakan path di dalam folder yang diizinkan, atau deklarasikan folder target via `/workspace add <folder>` (atau `[sandbox] extra_workspaces`).",
            path.display(),
            roots_label()
        ));
    }
    // Cek semua komponen yang ada di FS (termasuk dangling symlink via `symlink_metadata`)
    // agar tidak bisa menulis lewat symlink putus keluar workspace atau membaca symlink -> `.env`.
    let mut probe = joined.clone();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        match std::fs::symlink_metadata(&probe) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    // Symlink yang ada (termasuk dangling & berantai 2-hop!): selesaikan iteratif (fail-closed!).
                    let real = resolve_symlink_iteratively(&probe, &cwd_abs)?;
                    if !is_inside_any(&real) {
                        return Err(anyhow!(
                            "path '{}' ditolak: symlink mengarah keluar folder project",
                            path.display()
                        ));
                    }
                    let mut final_path = real;
                    for seg in tail.into_iter().rev() {
                        final_path.push(seg);
                    }
                    let final_norm = normalize(&final_path);
                    if !is_inside_any(&final_norm) {
                        return Err(anyhow!(
                            "path '{}' ditolak: symlink mengarah keluar folder project",
                            path.display()
                        ));
                    }
                    return Ok(final_norm);
                } else {
                    let real = probe.canonicalize().map_err(|e| {
                        anyhow!(
                            "path '{}' ditolak: gagal memverifikasi path kanonis ({e})",
                            path.display()
                        )
                    })?;
                    let real_norm = normalize(&strip_windows_verbatim(&real));
                    if !is_inside_any(&real_norm) {
                        return Err(anyhow!(
                            "path '{}' ditolak: symlink mengarah keluar folder project",
                            path.display()
                        ));
                    }
                    let mut final_path = real_norm;
                    for seg in tail.into_iter().rev() {
                        final_path.push(seg);
                    }
                    let final_norm = normalize(&final_path);
                    if !is_inside_any(&final_norm) {
                        return Err(anyhow!(
                            "path '{}' ditolak: di luar folder project ({}). \
                             Gunakan path di dalam folder yang diizinkan, atau deklarasikan folder target via `/workspace add <folder>` (atau `[sandbox] extra_workspaces`).",
                            path.display(),
                            roots_label()
                        ));
                    }
                    return Ok(final_norm);
                }
            }
            Err(_) => {
                if let Some(name) = probe.file_name() {
                    tail.push(name.to_os_string());
                }
                if !probe.pop() {
                    break;
                }
            }
        }
    }
    Ok(joined)
}

/// Cek apakah `path` berada di dalam direktori arsip spillover atau pruned milik `active_session_id`
/// (Fase 2 #4 v0.5.38 — pola DeepSeek Harness `spillStore` terikat `owner: { sessionId }` +
/// Hermes `cache/pruned/`).
/// - `Ok(Some(canon))`: sah untuk dibaca read-only karena tepat di bawah `<data_dir>/selencode/{spillover,pruned}/<active_session_id>/`.
/// - `Err(...)`: secara eksplisit menyentuh arsip milik sesi LAIN atau mencoba keluar via `..`/symlink (ditolak keras!).
/// - `Ok(None)`: bukan path direktori arsip spillover/pruned sama sekali (caller lanjut mengembalikan error workspace biasa).
pub fn resolve_in_session_archive(
    active_session_id: &str,
    path: &Path,
) -> Result<Option<PathBuf>> {
    let sid = active_session_id.trim();
    if sid.is_empty() {
        return Ok(None);
    }
    let clean_req = strip_windows_verbatim(path);
    if !clean_req.is_absolute() {
        return Ok(None);
    }
    let joined = {
        let lex = normalize(&clean_req);
        canonicalize_non_symlink_prefix(&lex)
    };

    let kinds = ["spillover", "pruned"];
    let mut allowed_session_dirs: Vec<PathBuf> = Vec::with_capacity(kinds.len());
    let mut parent_archive_roots: Vec<PathBuf> = Vec::with_capacity(kinds.len());
    for kind in kinds {
        let sess_dir = crate::agent::context::session_archive_dir(kind, sid);
        let norm_sess = normalize_sandbox_path(&sess_dir);
        if let Some(parent) = norm_sess.parent() {
            parent_archive_roots.push(normalize_sandbox_path(parent));
        }
        allowed_session_dirs.push(norm_sess);
    }

    let in_active = allowed_session_dirs
        .iter()
        .any(|root| joined.starts_with(root));
    if !in_active {
        let in_other_session_archive = parent_archive_roots
            .iter()
            .any(|parent| joined.starts_with(parent));
        if in_other_session_archive {
            return Err(anyhow!(
                "path '{}' ditolak: arsip spillover/pruned milik sesi lain — hanya arsip sesi aktif ('{}') yang diizinkan dibaca.",
                path.display(),
                sid
            ));
        }
        return Ok(None);
    }

    // Verifikasi symlink & kanonisasi komponen yang ada di FS agar symlink keluar dari direktori
    // arsip sesi aktif tetap diblokir.
    let mut probe = joined.clone();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        match std::fs::symlink_metadata(&probe) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    let resolved_target = resolve_symlink_iteratively(
                        &probe,
                        probe.parent().unwrap_or(&probe),
                    )?;
                    let mut final_cand = resolved_target;
                    for seg in tail.into_iter().rev() {
                        final_cand.push(seg);
                    }
                    let final_cand = normalize(&final_cand);
                    if !allowed_session_dirs
                        .iter()
                        .any(|root| final_cand.starts_with(root))
                    {
                        return Err(anyhow!(
                            "path '{}' ditolak: symlink keluar dari direktori arsip sesi aktif",
                            path.display()
                        ));
                    }
                    return Ok(Some(final_cand));
                }
                if let Ok(real) = probe.canonicalize() {
                    let mut out = normalize(&strip_windows_verbatim(&real));
                    for seg in tail.into_iter().rev() {
                        out.push(seg);
                    }
                    let out = normalize(&out);
                    if !allowed_session_dirs
                        .iter()
                        .any(|root| out.starts_with(root))
                    {
                        return Err(anyhow!(
                            "path '{}' ditolak: keluar dari direktori arsip sesi aktif",
                            path.display()
                        ));
                    }
                    return Ok(Some(out));
                }
                break;
            }
            Err(_) => {
                if let Some(name) = probe.file_name() {
                    tail.push(name.to_os_string());
                }
                if !probe.pop() {
                    break;
                }
            }
        }
    }
    Ok(Some(joined))
}

/// Format path tampilan untuk hasil `list_files`/`search_text`: relatif terhadap `cwd`
/// jika berada di dalam `cwd`, atau path kanonis bersih jika berasal dari workspace tambahan.
pub fn display_path_in_workspaces(path: &Path, cwd: &Path) -> PathBuf {
    let cwd_norm = normalize_sandbox_path(cwd);
    let ep = strip_windows_verbatim(path);
    if let Ok(rel) = ep.strip_prefix(&cwd_norm) {
        return rel.to_path_buf();
    }
    if let Ok(rel) = ep.strip_prefix(cwd) {
        return rel.to_path_buf();
    }
    ep
}

/// Mode persetujuan tool pada sesi aktif.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ApprovalMode {
    /// Tanya setiap aksi tulis/shell/web/mcp (kecuali kategori yang sudah diizinkan sesi ini).
    #[default]
    Ask,
    /// Otomatis izinkan `edit_file` & `write_file`; tetap tanya untuk shell/git_commit/web/mcp.
    AutoEdits,
    /// Otomatis izinkan semua aksi (perintah destruktif & file rahasia `.env` tetap diblokir keras).
    AutoAll,
}

impl ApprovalMode {
    pub fn from_config(approval: &str, yes_flag: bool) -> Self {
        if yes_flag || approval.eq_ignore_ascii_case("auto") {
            Self::AutoAll
        } else if approval.eq_ignore_ascii_case("edits") {
            Self::AutoEdits
        } else {
            Self::Ask
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Ask => "ask (tanya per aksi)",
            Self::AutoEdits => "edits (otomatis edit/tulis file, tanya shell/git/web)",
            Self::AutoAll => "auto (otomatis semua aksi aman)",
        }
    }
}

/// Kelas persetujuan per-run (`v0.5.78` Brief 4.1):
/// memungkinkan pemilik menyetujui satu kelas aman (mis. tulis berkas di folder kerja, perintah uji)
/// atau semua kelas aman untuk seluruh sisa run — sementara aksi destruktif / di luar folder kerja
/// (`DestructiveOrExternal`) SELALU tetap meminta persetujuan eksplisit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ApprovalClass {
    /// `write_file`, `edit_file`, `lsp_rename` di dalam folder kerja.
    WorkspaceWrite,
    /// Perintah uji / build / lint / verifikasi aman di dalam folder kerja.
    WorkspaceTestCmd,
    /// Otomasi browser lokal (`browser_exec`) untuk verifikasi/tinjau UI.
    BrowserVerify,
    /// Perintah shell non-destruktif lainnya di dalam folder kerja.
    WorkspaceShell,
    /// Aksi destruktif, keluar folder kerja, menyentuh rahasia, atau perubahan git berbahaya.
    DestructiveOrExternal,
}

impl ApprovalClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WorkspaceWrite => "workspace_write",
            Self::WorkspaceTestCmd => "workspace_test",
            Self::BrowserVerify => "browser_verify",
            Self::WorkspaceShell => "workspace_shell",
            Self::DestructiveOrExternal => "destructive_or_external",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::WorkspaceWrite => "tulis berkas di folder kerja",
            Self::WorkspaceTestCmd => "perintah uji & verifikasi",
            Self::BrowserVerify => "verifikasi browser lokal",
            Self::WorkspaceShell => "perintah shell aman di folder kerja",
            Self::DestructiveOrExternal => "destruktif / di luar folder kerja",
        }
    }

    pub fn is_safe_for_run_grant(self) -> bool {
        !matches!(self, Self::DestructiveOrExternal)
    }
}

/// Deteksi apakah sebuah perintah shell menyentuh aksi mutasi/destruktif Ops Web & VPS
/// (setara lapisan `DANGEROUS_PATTERNS` Hermes, namun tetap membedakan perintah baca-saja
/// seperti `systemctl status`, `pm2 list/logs`, `docker ps/logs`, `nginx -t`, `ufw status`,
/// `iptables -L`, `crontab -l`, dan `SELECT` agar tidak menimbulkan false positive).
pub fn is_ops_vps_mutating_command(command: &str) -> bool {
    let lower = command.to_ascii_lowercase();
    let trimmed = lower.trim();
    if trimmed.is_empty() {
        return false;
    }

    // 1. Pola SQL destruktif & migrasi DB live pada teks perintah utuh.
    let db_danger_phrases = [
        "drop table",
        "drop database",
        "drop schema",
        "drop index",
        "drop view",
        "truncate table",
        "delete from ",
        "alter table ",
        "grant all ",
        "revoke ",
        "prisma migrate deploy",
        "prisma migrate reset",
        "prisma db push",
        "alembic upgrade",
        "alembic downgrade",
        "knex migrate",
        "sequelize db:migrate",
        "manage.py migrate",
        "rails db:migrate",
        "diesel migration run",
        "sqlx migrate run",
        "goose up",
        "goose down",
        "flyway migrate",
        "flyway clean",
    ];
    if db_danger_phrases.iter().any(|p| lower.contains(p)) {
        return true;
    }

    // 2. Analisis per segmen perintah berantai (`&&`, `||`, `;`, `|`, newline).
    for raw_segment in split_shell_segments(command) {
        let orig_tokens: Vec<String> = raw_segment
            .split_whitespace()
            .map(|t| t.trim_matches(|c| matches!(c, '\'' | '"' | '`' | '(' | ')')).to_string())
            .filter(|t| !t.is_empty())
            .collect();
        if orig_tokens.is_empty() {
            continue;
        }
        let raw_tokens: Vec<String> = orig_tokens
            .iter()
            .map(|t| t.to_ascii_lowercase())
            .collect();

        // Lewati prefix wrapper (`VAR=VAL`, `env`, `command`, `exec`, `nohup`, `timeout <dur>`, `run_shell:`).
        let mut idx = 0usize;
        while idx < raw_tokens.len() {
            let tok = raw_tokens[idx].as_str();
            if tok.ends_with(':') && matches!(tok, "run_shell:" | "shell_session:" | "bg_start:") {
                idx += 1;
                continue;
            }
            if tok.contains('=') && !tok.starts_with('-') && !tok.starts_with('/') {
                idx += 1;
                continue;
            }
            if matches!(tok, "env" | "command" | "exec" | "nohup" | "sudo") {
                idx += 1;
                continue;
            }
            if tok == "timeout" {
                idx += 1;
                if idx < raw_tokens.len() {
                    idx += 1; // lewati argumen durasi timeout
                }
                continue;
            }
            break;
        }
        if idx >= raw_tokens.len() {
            continue;
        }

        let cmd_clean = raw_tokens[idx].replace('\\', "");
        let bin = cmd_clean.rsplit('/').next().unwrap_or(&cmd_clean);
        let args: Vec<&str> = raw_tokens[idx + 1..].iter().map(String::as_str).collect();
        let orig_args: Vec<&str> = orig_tokens[idx + 1..].iter().map(String::as_str).collect();
        let first_sub = args
            .iter()
            .copied()
            .find(|a| !a.starts_with('-'))
            .unwrap_or("");

        // A. Systemd & SysV service control
        if bin == "systemctl" {
            if args.iter().any(|a| {
                matches!(
                    *a,
                    "stop"
                        | "restart"
                        | "reload"
                        | "try-restart"
                        | "reload-or-restart"
                        | "start"
                        | "enable"
                        | "disable"
                        | "mask"
                        | "unmask"
                        | "daemon-reload"
                        | "daemon-reexec"
                        | "kill"
                        | "reset-failed"
                        | "reboot"
                        | "poweroff"
                        | "halt"
                )
            }) {
                return true;
            }
        }
        if bin == "service" {
            // `service <name> <action>`
            if let Some(&action) = args.iter().filter(|a| !a.starts_with('-')).nth(1) {
                if matches!(action, "stop" | "restart" | "reload" | "force-reload" | "start") {
                    return true;
                }
            }
        }

        // B. Process managers (PM2 / Supervisor) & kill proses
        if bin == "pm2" {
            if matches!(
                first_sub,
                "restart"
                    | "reload"
                    | "gracefulreload"
                    | "stop"
                    | "delete"
                    | "del"
                    | "kill"
                    | "start"
                    | "scale"
                    | "save"
                    | "flush"
                    | "reset"
                    | "resurrect"
                    | "startup"
                    | "unstartup"
                    | "update"
                    | "deploy"
            ) {
                return true;
            }
        }
        if bin == "supervisorctl" {
            if matches!(
                first_sub,
                "restart"
                    | "stop"
                    | "start"
                    | "reread"
                    | "update"
                    | "reload"
                    | "shutdown"
                    | "remove"
                    | "add"
                    | "clear"
            ) {
                return true;
            }
        }
        if matches!(bin, "killall" | "pkill" | "taskkill") {
            return true;
        }
        if bin == "kill" {
            // Izinkan `kill -0 <pid>` (hanya cek hidup/mati proses tanpa mematikan).
            let is_probe_only = args.iter().any(|a| *a == "-0")
                && !args.iter().any(|a| a.starts_with('-') && *a != "-0");
            if !is_probe_only && !args.is_empty() {
                return true;
            }
        }

        // C. Docker & Docker Compose mutations
        if bin == "docker" {
            if args.contains(&"compose") {
                if args.iter().any(|a| {
                    matches!(
                        *a,
                        "up" | "down"
                            | "restart"
                            | "stop"
                            | "start"
                            | "rm"
                            | "kill"
                            | "exec"
                            | "push"
                            | "scale"
                    )
                }) {
                    return true;
                }
            } else if matches!(
                first_sub,
                "rm" | "rmi"
                    | "stop"
                    | "kill"
                    | "restart"
                    | "pause"
                    | "unpause"
                    | "start"
                    | "run"
                    | "exec"
                    | "push"
                    | "deploy"
                    | "swarm"
                    | "stack"
                    | "service"
                    | "secret"
                    | "config"
            ) {
                return true;
            } else if matches!(first_sub, "system" | "container" | "image" | "volume" | "network") {
                if args.iter().skip(1).any(|a| {
                    matches!(
                        *a,
                        "prune" | "rm" | "stop" | "kill" | "restart" | "disconnect" | "create"
                    )
                }) {
                    return true;
                }
            }
        }
        if bin == "docker-compose" {
            if args.iter().any(|a| {
                matches!(
                    *a,
                    "up" | "down"
                        | "restart"
                        | "stop"
                        | "start"
                        | "rm"
                        | "kill"
                        | "exec"
                        | "push"
                        | "scale"
                )
            }) {
                return true;
            }
        }

        // D. Web server / Reverse proxy / SSL
        if bin == "nginx" && args.contains(&"-s") {
            return true;
        }
        if bin == "caddy"
            && matches!(
                first_sub,
                "stop" | "reload" | "start" | "run" | "trust" | "untrust"
            )
        {
            return true;
        }
        if matches!(bin, "apache2ctl" | "apachectl")
            && matches!(
                first_sub,
                "stop" | "restart" | "graceful" | "graceful-stop" | "start"
            )
        {
            return true;
        }
        if bin == "certbot"
            && matches!(
                first_sub,
                "certonly"
                    | "run"
                    | "renew"
                    | "delete"
                    | "revoke"
                    | "install"
                    | "enhance"
                    | "register"
                    | "unregister"
            )
        {
            return true;
        }

        // E. Firewall, Cron, Disk, Power, & Administrasi user
        if bin == "ufw"
            && matches!(
                first_sub,
                "enable"
                    | "disable"
                    | "allow"
                    | "deny"
                    | "reject"
                    | "limit"
                    | "delete"
                    | "reset"
                    | "reload"
                    | "default"
                    | "insert"
                    | "route"
            )
        {
            return true;
        }
        if matches!(bin, "iptables" | "ip6tables")
            && (orig_args.iter().any(|a| {
                // Flag pendek iptables bersifat case-sensitive: `-N` (new-chain) & `-P` (policy)
                // bersifat mutatif, sedangkan `-n` (numeric pada `iptables -L -n`) bersifat baca-saja.
                matches!(*a, "-A" | "-D" | "-I" | "-R" | "-F" | "-X" | "-P" | "-N" | "-Z")
            }) || args.iter().any(|a| {
                matches!(
                    *a,
                    "--append"
                        | "--delete"
                        | "--insert"
                        | "--replace"
                        | "--flush"
                        | "--policy"
                        | "--new-chain"
                        | "--delete-chain"
                        | "--zero"
                )
            }))
        {
            return true;
        }
        if bin == "nft"
            && (matches!(
                first_sub,
                "add" | "delete" | "flush" | "replace" | "insert" | "create" | "destroy"
            ) || args.contains(&"-f"))
        {
            return true;
        }
        if bin == "crontab" && !args.contains(&"-l") && !args.is_empty() {
            return true;
        }
        if matches!(
            bin,
            "reboot"
                | "shutdown"
                | "poweroff"
                | "halt"
                | "telinit"
                | "fdisk"
                | "parted"
                | "mount"
                | "umount"
                | "swapoff"
                | "useradd"
                | "userdel"
                | "usermod"
                | "groupadd"
                | "groupdel"
                | "passwd"
                | "visudo"
        ) || bin == "mkfs"
            || bin.starts_with("mkfs.")
        {
            return true;
        }
        if bin == "dd" && args.iter().any(|a| a.starts_with("of=") || a.starts_with("if=")) {
            return true;
        }

        // F. Redis destructive CLI
        if bin == "redis-cli"
            && args.iter().any(|a| {
                matches!(
                    *a,
                    "flushall" | "flushdb" | "shutdown" | "del" | "unlink" | "config"
                )
            })
        {
            // Khusus `config`, hanya blokir bila `config set` / `config rewrite`.
            let is_config_read = args.contains(&"config")
                && args.contains(&"get")
                && !args.contains(&"set")
                && !args.contains(&"rewrite")
                && !args.iter().any(|a| matches!(*a, "flushall" | "flushdb" | "shutdown" | "del" | "unlink"));
            if !is_config_read {
                return true;
            }
        }

        // G. Akses remote host (SSH/SCP/SFTP/Rsync remote)
        if matches!(bin, "ssh" | "scp" | "sftp" | "ssh-copy-id") {
            return true;
        }
        if bin == "rsync"
            && args.iter().any(|a| {
                if a.starts_with('-') {
                    return false;
                }
                if a.contains('@') {
                    return true;
                }
                // Remote `host:path` (bukan drive Windows `c:\...` atau `c:/...`).
                match a.find(':') {
                    Some(pos) if pos >= 2 => true,
                    _ => false,
                }
            })
        {
            return true;
        }
    }

    false
}

fn split_shell_segments(s: &str) -> Vec<&str> {
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b';' || b == b'\n' || b == b'\r' || b == b'|' {
            if i > start {
                out.push(&s[start..i]);
            }
            if b == b'|' && i + 1 < bytes.len() && bytes[i + 1] == b'|' {
                i += 2;
            } else {
                i += 1;
            }
            start = i;
        } else if b == b'&' && i + 1 < bytes.len() && bytes[i + 1] == b'&' {
            if i > start {
                out.push(&s[start..i]);
            }
            i += 2;
            start = i;
        } else {
            i += 1;
        }
    }
    if start < bytes.len() {
        out.push(&s[start..]);
    }
    out
}

/// Deteksi apakah judul/detail approval mengandung aksi destruktif, berbahaya, Ops VPS mutatif,
/// atau keluar workspace.
pub fn is_destructive_or_external_action(title: &str, detail: &str) -> bool {
    let cat = tool_category_from_title(title);
    let is_file_edit = matches!(cat.as_str(), "write_file" | "edit_file" | "lsp_rename");

    // Khusus tool tulis/edit berkas: evaluasi target path di `title` (jangan salah blokir
    // isi diff kode/skrip/migrasi yang sah di dalam workspace).
    if is_file_edit {
        let low_title = title.to_ascii_lowercase();
        let file_danger_paths = [
            "../",
            "..\\",
            "/etc/",
            "/root/",
            "/var/spool/cron",
            "c:\\windows",
            ".env",
            "id_rsa",
            ".ssh/",
            ".ssh\\",
            "authorized_keys",
        ];
        return file_danger_paths.iter().any(|p| low_title.contains(p));
    }

    let combined_raw = format!("{title}\n{detail}");
    let combined = combined_raw.to_ascii_lowercase();
    if is_forbidden_command(&combined) || is_ops_vps_mutating_command(&combined_raw) {
        return true;
    }
    let danger_patterns = [
        "rm -rf",
        "rm -fr",
        "del /s /q",
        "rmdir /s",
        "remove-item -recurse -force",
        "git push --force",
        "git push -f",
        "git reset --hard",
        "git clean -fd",
        "sudo ",
        "chmod 777",
        "chown -r",
        "curl ",
        "wget ",
        "| sh",
        "| bash",
        "../",
        "..\\",
        "/etc/",
        "c:\\windows",
        ".env",
        "id_rsa",
    ];
    // Khusus `curl`/`wget`: hanya dianggap eksternal/destruktif bila mengarah ke host non-localhost atau dipipa ke shell.
    for pat in danger_patterns {
        if matches!(pat, "curl " | "wget ") {
            if combined.contains(pat)
                && !combined.contains("127.0.0.1")
                && !combined.contains("localhost")
            {
                return true;
            }
            continue;
        }
        if combined.contains(pat) {
            return true;
        }
    }
    false
}

/// Klasifikasikan permintaan approval ke `ApprovalClass` deterministik (`v0.5.78`).
pub fn classify_approval(title: &str, detail: &str) -> ApprovalClass {
    let cat = tool_category_from_title(title);
    if is_destructive_or_external_action(title, detail) {
        return ApprovalClass::DestructiveOrExternal;
    }
    match cat.as_str() {
        "write_file" | "edit_file" | "lsp_rename" => ApprovalClass::WorkspaceWrite,
        "browser_exec" | "visual_preview" => ApprovalClass::BrowserVerify,
        "run_shell" | "shell_session" | "verify_project" => {
            let low = format!("{title} {detail}").to_ascii_lowercase();
            let is_test_or_verify = [
                "pytest",
                "npm test",
                "npm run build",
                "npm run lint",
                "npm run check",
                "cargo test",
                "cargo check",
                "cargo build",
                "playwright",
                "vitest",
                "jest",
                "node --check",
                "python -m unittest",
                "python -m http.server",
                "tsc ",
                "eslint",
                "verify_project",
            ]
            .iter()
            .any(|k| low.contains(k));
            if is_test_or_verify {
                ApprovalClass::WorkspaceTestCmd
            } else {
                ApprovalClass::WorkspaceShell
            }
        }
        "git_commit" => ApprovalClass::DestructiveOrExternal,
        _ => ApprovalClass::WorkspaceShell,
    }
}

/// Kebijakan persetujuan bersama antara `Approver`, UI TUI (tombol `[a]`), Web UI, dan `/approve`.
#[derive(Debug, Default)]
pub struct ApprovalPolicy {
    pub mode: ApprovalMode,
    /// Kategori tool yang diizinkan user untuk seluruh sisa sesi via `[a]`.
    pub session_allowed: HashSet<String>,
    /// Kelas aksi aman yang diizinkan untuk seluruh sisa run (`v0.5.78` Brief 4.1).
    pub run_allowed_classes: HashSet<ApprovalClass>,
    /// Izinkan seluruh kelas aman (kecuali `DestructiveOrExternal`) untuk seluruh sisa run (`v0.5.78`).
    pub run_allow_all_safe: bool,
    /// Jejak audit pemberian & pencabutan izin per-run.
    pub grant_audit_log: Vec<String>,
}

impl ApprovalPolicy {
    pub fn new(mode: ApprovalMode) -> Self {
        Self {
            mode,
            session_allowed: HashSet::new(),
            run_allowed_classes: HashSet::new(),
            run_allow_all_safe: false,
            grant_audit_log: Vec::new(),
        }
    }

    pub fn is_auto_allowed(&self, category: &str) -> bool {
        let by_mode = match self.mode {
            ApprovalMode::AutoAll => true,
            ApprovalMode::AutoEdits => matches!(category, "edit_file" | "write_file"),
            ApprovalMode::Ask => false,
        };
        by_mode || self.session_allowed.contains(category)
    }

    /// Evaluasi persetujuan berbasis kelas + jaring pengaman aksi destruktif (`v0.5.78`):
    /// `DestructiveOrExternal` TIDAK PERNAH diizinkan otomatis oleh izin per-kelas atau `run_allow_all_safe`.
    pub fn is_auto_allowed_for(&self, title: &str, detail: &str) -> bool {
        let cls = classify_approval(title, detail);
        if cls == ApprovalClass::DestructiveOrExternal {
            return self.mode == ApprovalMode::AutoAll;
        }
        if self.run_allow_all_safe || self.run_allowed_classes.contains(&cls) {
            return true;
        }
        let category = tool_category_from_title(title);
        self.is_auto_allowed(&category)
    }

    pub fn allow_category(&mut self, category: impl Into<String>) {
        let c = category.into();
        self.grant_audit_log
            .push(format!("grant_category:{c}"));
        self.session_allowed.insert(c);
    }

    /// Berikan izin per-run untuk satu kelas aman (`DestructiveOrExternal` ditolak).
    pub fn grant_class(&mut self, cls: ApprovalClass) -> bool {
        if !cls.is_safe_for_run_grant() {
            return false;
        }
        self.run_allowed_classes.insert(cls);
        self.grant_audit_log
            .push(format!("grant_class:{}", cls.as_str()));
        true
    }

    /// Berikan izin per-run untuk seluruh kelas aman (tidak pernah mencakup `DestructiveOrExternal`).
    pub fn grant_all_safe_for_run(&mut self) {
        self.run_allow_all_safe = true;
        self.grant_audit_log.push("grant_all_safe_for_run".into());
    }

    /// Cabut seluruh izin kelas & per-run yang diberikan sebelumnya.
    pub fn revoke_run_grants(&mut self) {
        self.run_allowed_classes.clear();
        self.run_allow_all_safe = false;
        self.grant_audit_log.push("revoke_run_grants".into());
    }

    pub fn granted_class_names(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .run_allowed_classes
            .iter()
            .map(|c| c.as_str().to_string())
            .collect();
        if self.run_allow_all_safe {
            out.push("all_safe".to_string());
        }
        out.sort();
        out
    }
}

/// Ekstrak kategori ringkas dari judul approval (mis. `"edit_file src/a.rs"` -> `"edit_file"`,
/// `"run_shell: cargo build"` -> `"run_shell"`, `"mcp: fs/read"` -> `"mcp:fs/read"`).
pub fn tool_category_from_title(title: &str) -> String {
    let t = title.trim();
    if let Some(rest) = t.strip_prefix("mcp:") {
        let target = rest
            .trim()
            .split_whitespace()
            .next()
            .unwrap_or("mcp")
            .trim();
        return format!("mcp:{target}");
    }
    t.split(|c: char| c.is_whitespace() || c == ':')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("tool")
        .to_string()
}

/// Permintaan persetujuan yang dikirim ke UI (Fase 4, mode TUI):
/// UI menampilkan popup lalu menjawab lewat `reply` (true = setuju).
#[derive(Debug)]
pub struct ApprovalRequest {
    pub title: String,
    pub detail: String,
    pub reply: tokio::sync::oneshot::Sender<bool>,
}

/// Penanya persetujuan dengan dukungan mode (`ask` / `edits` / `auto`) serta
/// izin per kategori selama sesi (`[a]` — agar tidak terus-terusan minta izin).
#[derive(Debug, Clone)]
pub enum Approver {
    Stdin {
        policy: Arc<Mutex<ApprovalPolicy>>,
    },
    Channel {
        policy: Arc<Mutex<ApprovalPolicy>>,
        tx: tokio::sync::mpsc::Sender<ApprovalRequest>,
    },
}

impl Approver {
    pub fn new(auto_yes: bool) -> Self {
        let mode = if auto_yes {
            ApprovalMode::AutoAll
        } else {
            ApprovalMode::Ask
        };
        Approver::Stdin {
            policy: Arc::new(Mutex::new(ApprovalPolicy::new(mode))),
        }
    }

    /// Varian Stdin dengan kebijakan bersama (dipakai mode polos + `/approve`).
    pub fn stdin_with_policy(policy: Arc<Mutex<ApprovalPolicy>>) -> Self {
        Approver::Stdin { policy }
    }

    /// Varian TUI: approval diminta lewat channel ke UI.
    pub fn channel(auto_yes: bool, tx: tokio::sync::mpsc::Sender<ApprovalRequest>) -> Self {
        let mode = if auto_yes {
            ApprovalMode::AutoAll
        } else {
            ApprovalMode::Ask
        };
        Approver::Channel {
            policy: Arc::new(Mutex::new(ApprovalPolicy::new(mode))),
            tx,
        }
    }

    /// Varian TUI dengan kebijakan bersama (dipakai tombol `[a]` & `/approve`).
    pub fn channel_with_policy(
        policy: Arc<Mutex<ApprovalPolicy>>,
        tx: tokio::sync::mpsc::Sender<ApprovalRequest>,
    ) -> Self {
        Approver::Channel { policy, tx }
    }

    /// Varian yang selalu menolak semua permintaan persetujuan tanpa blokir (dipakai cron job, v0.5.6).
    pub fn deny_all() -> Self {
        let (tx, _rx_dropped) = tokio::sync::mpsc::channel::<ApprovalRequest>(1);
        Approver::Channel {
            policy: Arc::new(Mutex::new(ApprovalPolicy::new(ApprovalMode::Ask))),
            tx,
        }
    }

    pub fn policy(&self) -> Arc<Mutex<ApprovalPolicy>> {
        match self {
            Approver::Stdin { policy } | Approver::Channel { policy, .. } => policy.clone(),
        }
    }

    pub fn auto_yes(&self) -> bool {
        let policy = self.policy();
        let yes = policy
            .lock()
            .map(|p| p.mode == ApprovalMode::AutoAll)
            .unwrap_or(false);
        yes
    }

    /// Minta persetujuan. true = disetujui.
    pub async fn ask(&self, title: &str, detail: &str) -> bool {
        let cls = classify_approval(title, detail);
        let allowed = {
            let policy = self.policy();
            let ok = policy
                .lock()
                .map(|p| p.is_auto_allowed_for(title, detail))
                .unwrap_or(false);
            ok
        };
        if allowed {
            if matches!(self, Approver::Stdin { .. }) {
                println!("[auto-approve] {title}");
            }
            return true;
        }
        match self {
            Approver::Stdin { policy } => {
                println!("\n--- PERLU PERSETUJUAN: {title} [{}] ---", cls.label());
                if !detail.is_empty() {
                    println!("{detail}");
                }
                if cls.is_safe_for_run_grant() {
                    print!(
                        "Jalankan? [y] sekali / [c] izinkan '{}' selama run / [a] izinkan semua aman selama run / [N] tolak: ",
                        cls.label()
                    );
                } else {
                    print!("Aksi destruktif/eksternal — jalankan sekali ini saja? [y] setuju / [N] tolak: ");
                }
                let _ = std::io::stdout().flush();
                let mut line = String::new();
                if std::io::stdin().read_line(&mut line).is_err() {
                    return false;
                }
                match line.trim().to_lowercase().as_str() {
                    "y" | "yes" => true,
                    "c" | "class" if cls.is_safe_for_run_grant() => {
                        if let Ok(mut p) = policy.lock() {
                            p.grant_class(cls);
                        }
                        true
                    }
                    "a" | "always" if cls.is_safe_for_run_grant() => {
                        if let Ok(mut p) = policy.lock() {
                            p.grant_all_safe_for_run();
                        }
                        true
                    }
                    _ => false,
                }
            }
            Approver::Channel { tx, .. } => {
                let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                let req = ApprovalRequest {
                    title: title.to_string(),
                    detail: detail.to_string(),
                    reply: reply_tx,
                };
                if tx.send(req).await.is_err() {
                    return false; // UI sudah mati — tolak demi keamanan
                }
                reply_rx.await.unwrap_or(false)
            }
        }
    }
}

// ---------- Fase 2: perintah terlarang + redaksi rahasia ----------

/// Perintah yang SELALU ditolak walau user menyetujui (Blueprint Bagian 6):
/// pola destruktif tingkat sistem (Unix & Windows). Pengecekan token-based dengan normalisasi
/// tanda kutip/escape agar tahan diselipkan di tengah rantai perintah (`;`, `&&`, `|`).
pub fn is_forbidden_command(command: &str) -> bool {
    let lower = command.to_lowercase();
    // Fork bomb: :(){ :|:& };: atau variasi nama fungsi lain f(){ f|f& };f
    let squashed: String = lower.chars().filter(|c| !c.is_whitespace()).collect();
    if squashed.contains(":(){") || (squashed.contains("(){") && squashed.contains("|") && squashed.contains("&};")) {
        return true;
    }
    // Tulis langsung ke disk mentah (Unix, Android /dev/block, & Windows physical drive).
    if lower.contains("/dev/sd")
        || lower.contains("/dev/nvme")
        || lower.contains("/dev/vd")
        || lower.contains("/dev/mmcblk")
        || lower.contains("/dev/block/")
        || lower.contains(r"\\.\physicaldrive")
    {
        return true;
    }
    let tokens: Vec<String> = lower
        .split(|c: char| {
            c.is_whitespace() || matches!(c, ';' | '&' | '|' | '(' | ')' | '`' | '\n' | '\r')
        })
        .map(|t| {
            t.replace(['\'', '"'], "")
                .replace('\\', "/")
                .trim_end_matches('\\')
                .to_string()
        })
        .filter(|t| !t.is_empty())
        .collect();
    let has_word = |w: &str| {
        tokens.iter().any(|t| {
            t == w
                || t == &format!("{w}.exe")
                || t.ends_with(&format!("/{w}"))
                || t.ends_with(&format!("/{w}.exe"))
        })
    };
    if tokens.iter().any(|t| {
        let base = t.rsplit('/').next().unwrap_or(t);
        base.starts_with("mkfs")
    }) {
        return true;
    }
    if has_word("shutdown")
        || has_word("reboot")
        || has_word("poweroff")
        || has_word("halt")
        || has_word("diskpart")
    {
        return true;
    }
    // dd if=... (baca/timpa perangkat mentah)
    if has_word("dd") && lower.contains("if=") {
        return true;
    }
    // rm rekursif+paksa ke /, /*, /., /./, ///, ~, $HOME, atau $PREFIX (Termux)
    if has_word("rm") {
        let has_r = tokens.iter().any(|t| {
            t == "--recursive" || (t.starts_with('-') && !t.starts_with("--") && t.contains('r'))
        });
        let has_f = tokens.iter().any(|t| {
            t == "--force" || (t.starts_with('-') && !t.starts_with("--") && t.contains('f'))
        });
        let danger_target = tokens.iter().any(|t| {
            let norm = t.trim_end_matches('/');
            let collapsed = if norm.is_empty() && t.starts_with('/') {
                "/"
            } else {
                t.as_str()
            };
            matches!(
                collapsed,
                "/" | "/*"
                    | "/."
                    | "/./"
                    | "/./*"
                    | "//"
                    | "~"
                    | "~/"
                    | "~/*"
                    | "$home"
                    | "$home/"
                    | "$home/*"
                    | "${home}"
                    | "${home}/"
                    | "${home}/*"
                    | "$prefix"
                    | "$prefix/"
                    | "$prefix/*"
                    | "${prefix}"
                    | "${prefix}/"
                    | "${prefix}/*"
            ) || (t.starts_with('/')
                && t.chars().all(|c| c == '/' || c == '.' || c == '*'))
        });
        if has_r && has_f && danger_target {
            return true;
        }
    }
    // Perintah destruktif Windows (`rd /s /q C:\`, `rd /s/q C:\`, `del /f/s/q C:\`, `format C:`, PowerShell `Remove-Item -Recurse -Force`)
    if has_word("format")
        && tokens
            .iter()
            .any(|t| t.len() == 2 && t.ends_with(':') && t.as_bytes()[0].is_ascii_alphabetic())
    {
        return true;
    }
    let has_win_flag = |flag: &str| {
        let needle = format!("/{flag}");
        tokens.iter().any(|t| {
            t == &needle
                || (t.starts_with('/')
                    && t.split('/').skip(1).any(|seg| seg == flag))
        })
    };
    let has_win_root = tokens.iter().any(|t| {
        let s = t.as_str();
        matches!(s, "c:" | "c:/" | "c:/*" | "d:" | "d:/" | "/" | "/*")
            || (s.len() <= 4 && s.as_bytes().get(1) == Some(&b':'))
    });
    if (has_word("rd") || has_word("rmdir"))
        && has_win_flag("s")
        && has_win_flag("q")
        && has_win_root
    {
        return true;
    }
    if has_word("del")
        && has_win_flag("s")
        && (has_win_flag("f") || has_win_flag("q"))
        && has_win_root
    {
        return true;
    }
    if (has_word("remove-item") || has_word("ri"))
        && tokens.iter().any(|t| t == "-recurse" || t == "-r")
        && tokens.iter().any(|t| t == "-force" || t == "-fo")
        && (has_win_root || tokens.iter().any(|t| matches!(t.as_str(), "~" | "$home")))
    {
        return true;
    }
    false
}

fn secret_regexes() -> &'static Vec<(regex::Regex, &'static str)> {
    use std::sync::OnceLock;
    static RES: OnceLock<Vec<(regex::Regex, &'static str)>> = OnceLock::new();
    RES.get_or_init(|| {
        let pats: Vec<(&str, &'static str)> = vec![
            // Blok private key (multiline — termasuk yang terpotong tanpa baris END)
            (
                r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?(?:-----END [A-Z0-9 ]*PRIVATE KEY-----|$)",
                "[REDACTED]",
            ),
            // Header Authorization: Bearer / Basic ...
            (r"(?i)(authorization:\s*(?:bearer|basic)\s+)\S+", "${1}[REDACTED]"),
            // Bearer token lepas
            (r"(?i)(bearer\s+)[A-Za-z0-9._\-]{16,}", "${1}[REDACTED]"),
            // Kredensial dalam URL (`scheme://user:pass@host`)
            (r"(?i)([a-z][a-z0-9+\-.]*://[^/\s:@]+:)([^/\s@]+)(@)", "${1}[REDACTED]${3}"),
            // Token bergaya OpenAI / GitHub / AWS / Google Gemini / Slack / GitLab / Square / Telegram
            (r"sk-[A-Za-z0-9_\-]{8,}", "[REDACTED]"),
            (r"gh[pousr]_[A-Za-z0-9]{16,}", "[REDACTED]"),
            (r"github_pat_[A-Za-z0-9_]{16,}", "[REDACTED]"),
            (r"(?:AKIA|ASIA)[0-9A-Z]{16}", "[REDACTED]"),
            (r"AIzaSy[A-Za-z0-9_\-]{20,}", "[REDACTED]"),
            (r"xox[baprs]-[A-Za-z0-9\-]{10,}", "[REDACTED]"),
            (r"glpat-[A-Za-z0-9_\-]{16,}", "[REDACTED]"),
            (r"sq0csp-[A-Za-z0-9_\-]{16,}", "[REDACTED]"),
            (r"\b\d{8,10}:[A-Za-z0-9_\-]{30,}\b", "[REDACTED]"),
            // JWT 3-bagian (eyJ...)
            (r"\beyJ[A-Za-z0-9_\-]{10,}\.eyJ[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}\b", "[REDACTED]"),
            // NAME=VALUE dengan nama mengandung KEY/TOKEN/SECRET/PASSWORD/PASSWD (nilai >= 8)
            (
                r#"(?i)([A-Za-z0-9_.\-]*(?:KEY|TOKEN|SECRET|PASSWORD|PASSWD)[A-Za-z0-9_.\-]*\s*=\s*["']?)([^\s"']{8,})"#,
                "${1}[REDACTED]",
            ),
            // Gaya JSON/YAML berkutip: "api_key": "value"
            (
                r#"(?i)([A-Za-z0-9_.\-]*(?:KEY|TOKEN|SECRET|PASSWORD|PASSWD)[A-Za-z0-9_.\-]*["']?\s*:\s*["'])([^"']{8,})"#,
                "${1}[REDACTED]",
            ),
            // Gaya YAML/HTTP header tanpa kutip: api_key: value / X-Api-Key: value / password: value / secret: value
            (
                r#"(?i)([A-Za-z0-9_.\-]*(?:API[_-]?KEY|ACCESS[_-]?TOKEN|AUTH[_-]?TOKEN|BOT[_-]?TOKEN|REFRESH[_-]?TOKEN|PRIVATE[_-]?KEY|SECRET[_-]?KEY|CLIENT[_-]?SECRET|SECRET|PASSWORD|PASSWD)[A-Za-z0-9_.\-]*\s*:\s*)([^\s"',;{}\[\]]{8,})"#,
                "${1}[REDACTED]",
            ),
        ];
        pats.into_iter()
            .map(|(p, r)| (regex::Regex::new(p).expect("pola redaksi valid"), r))
            .collect()
    })
}

/// Ganti pola yang tampak seperti rahasia dengan `[REDACTED]` sebelum teks
/// dikirim ke provider. Konservatif: lebih baik kelebihan redaksi daripada bocor.
pub fn redact_secrets(text: &str) -> String {
    let mut out = text.to_string();
    for (re, repl) in secret_regexes() {
        out = re.replace_all(&out, *repl).into_owned();
    }
    out
}

/// Deteksi apakah teks mengandung rahasia/token/password/private key (dipakai
/// guard Project Memory agar kredensial TIDAK PERNAH tersimpan di memori proyek).
pub fn contains_secret(text: &str) -> bool {
    if redact_secrets(text) != text {
        return true;
    }
    use std::sync::OnceLock;
    static EXTRA: OnceLock<Vec<regex::Regex>> = OnceLock::new();
    let extra = EXTRA.get_or_init(|| {
        [
            r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----",
            r"xox[baprs]-[A-Za-z0-9\-]{10,}",
            r"AIzaSy[A-Za-z0-9_\-]{20,}",
            r"\b\d{8,10}:[A-Za-z0-9_\-]{30,}\b", // Telegram bot token
            r"glpat-[A-Za-z0-9_\-]{16,}",
            r"sq0csp-[A-Za-z0-9_\-]{16,}",
            r"(?i)\b(?:password|passwd|secret|api_key|apikey|access_token|private_key)\b\s*(?:is|adalah|=|:)\s*\S{6,}",
        ]
        .iter()
        .map(|p| regex::Regex::new(p).expect("pola deteksi secret valid"))
        .collect()
    });
    extra.iter().any(|re| re.is_match(text))
}
