//! Pelacak fakta lingkungan terverifikasi per sesi (v0.5.37 — Masalah 9).
//!
//! Keluarga mekanisme yang sama dengan `ReadFileTracker` (v0.5.32, terinspirasi pola
//! pelacakan sesi Hermes `file_tools_read_tracking.py`): mengingat fakta lingkungan
//! negatif/positif yang sudah terbukti dari keluaran tool di sesi ini (mis. folder X
//! bukan repositori Git `exit code: 128`, perintah Y tidak terpasang `exit code: 127`)
//! agar model tidak membuang langkah & anggaran giliran untuk mengulangi kegagalan identik.

use crate::security::normalize_sandbox_path;
use std::collections::BTreeMap;
use std::path::Path;

/// Jenis fakta lingkungan yang terdeteksi deterministik dari hasil eksekusi tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvFact {
    pub key: String,
    pub description: String,
}

/// Pelacak fakta lingkungan dalam memori per sesi (disinkronkan opsional ke SQLite
/// `session_env_facts` agar selamat dari `/resume`).
#[derive(Debug, Default, Clone)]
pub struct EnvFactTracker {
    facts: BTreeMap<String, String>,
    hydrated_session: Option<String>,
}

impl EnvFactTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.facts.is_empty()
    }

    pub fn len(&self) -> usize {
        self.facts.len()
    }

    pub fn clear(&mut self) {
        self.facts.clear();
        self.hydrated_session = None;
    }

    pub fn all_facts(&self) -> Vec<EnvFact> {
        self.facts
            .iter()
            .map(|(k, v)| EnvFact {
                key: k.clone(),
                description: v.clone(),
            })
            .collect()
    }

    /// Hidrasi fakta lingkungan tersimpan dari SQLite (tepat 1× per `session_id`).
    pub fn hydrate_from_store(&mut self, store: &crate::store::Store, session_id: &str) {
        if self.hydrated_session.as_deref() == Some(session_id) {
            return;
        }
        self.hydrated_session = Some(session_id.to_string());
        if let Ok(rows) = store.load_session_env_facts(session_id) {
            for (k, v) in rows {
                self.facts.entry(k).or_insert(v);
            }
        }
    }

    fn not_git_key(dir: &Path) -> String {
        let norm = normalize_sandbox_path(dir);
        format!("not_git_repo:{}", norm.to_string_lossy())
    }

    fn missing_cmd_key(cmd_bin: &str) -> String {
        format!("missing_cmd:{}", cmd_bin.trim().to_ascii_lowercase())
    }

    /// Apakah direktori ini sudah terbukti BUKAN repositori Git dalam sesi berjalan?
    pub fn is_known_not_git_repo(&self, dir: &Path) -> bool {
        self.facts.contains_key(&Self::not_git_key(dir))
    }

    /// Apakah perintah biner ini sudah terbukti tidak terpasang pada sesi berjalan?
    pub fn is_known_missing_command(&self, cmd_bin: &str) -> bool {
        self.facts.contains_key(&Self::missing_cmd_key(cmd_bin))
    }

    /// Amati keluaran tool (`run_shell`, `git_status`, `git_diff`, `git_commit`) untuk
    /// merekam fakta lingkungan baru atau menghapus fakta lama bila lingkungan berubah
    /// (mis. `git init` berhasil dijalankan).
    /// Mengembalikan `(daftar_kunci_ditambah_atau_diubah, daftar_kunci_dihapus)`.
    pub fn observe_tool_result(
        &mut self,
        tool_name: &str,
        args: &serde_json::Value,
        output: &str,
        cwd: &Path,
    ) -> (Vec<(String, String)>, Vec<String>) {
        let mut upserts = Vec::new();
        let mut removals = Vec::new();
        let low = output.to_ascii_lowercase();

        // Tentukan direktori target efektif dari perintah (mendukung `cd /path && git ...` atau `git -C /path ...`).
        let cmd_str = args
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let target_dir = infer_effective_dir(cmd_str, cwd);
        let exit_code = parse_exit_code_simple(output);

        // 1. Deteksi `not a git repository` (exit code 128 atau error git tool).
        let is_git_not_repo = low.contains("not a git repository")
            || low.contains("bukan repositori git")
            || (exit_code == Some(128) && low.contains("fatal:") && low.contains("git"));
        if is_git_not_repo
            && matches!(
                tool_name,
                "run_shell" | "git_status" | "git_diff" | "git_commit" | "delegate"
            )
        {
            let key = Self::not_git_key(&target_dir);
            let norm_display = normalize_sandbox_path(&target_dir).display().to_string();
            let desc = format!(
                "Folder `{norm_display}` BUKAN repositori Git (terbukti gagal exit 128) — JANGAN ulangi perintah git di folder ini kecuali sudah `git init`."
            );
            if self.facts.get(&key).map(|v| v != &desc).unwrap_or(true) {
                self.facts.insert(key.clone(), desc.clone());
                upserts.push((key, desc));
            }
        } else if tool_name == "run_shell" && exit_code == Some(0) {
            // Invalidasi otomatis bila `git init` berhasil atau perintah git biasa kini sukses di folder itu.
            let cmd_low = cmd_str.to_ascii_lowercase();
            if is_git_command(&cmd_low) {
                let key = Self::not_git_key(&target_dir);
                if self.facts.remove(&key).is_some() {
                    removals.push(key);
                }
            }
        }

        // 2. Deteksi biner/perintah tidak terpasang (`exit code: 127` / `command not found` / Windows `not recognized`).
        if tool_name == "run_shell" {
            let is_missing = exit_code == Some(127)
                || exit_code == Some(9009)
                || low.contains("command not found")
                || low.contains("is not recognized as an internal or external command");
            if is_missing {
                if let Some(bin) = extract_missing_binary(cmd_str, output) {
                    let key = Self::missing_cmd_key(&bin);
                    let desc = format!(
                        "Perintah `{bin}` tidak terpasang / tidak ada di PATH mesin ini (terbukti gagal exit 127) — jangan ulangi pemanggilan `{bin}` sebelum dipasang."
                    );
                    if self.facts.get(&key).map(|v| v != &desc).unwrap_or(true) {
                        self.facts.insert(key.clone(), desc.clone());
                        upserts.push((key, desc));
                    }
                }
            } else if exit_code == Some(0) {
                if let Some(bin) = first_command_binary(cmd_str) {
                    let key = Self::missing_cmd_key(&bin);
                    if self.facts.remove(&key).is_some() {
                        removals.push(key);
                    }
                }
            }
        }

        (upserts, removals)
    }

    /// Cek apakah pemanggilan tool ini pasti mengulangi kegagalan lingkungan yang sudah terbukti
    /// (mis. `git status`/`git diff`/`git log` di folder yang sudah terbukti bukan repo Git).
    /// Mengembalikan `Some(pesan_short_circuit)` untuk menghemat langkah & anggaran giliran.
    pub fn check_doomed_call(
        &self,
        tool_name: &str,
        args: &serde_json::Value,
        cwd: &Path,
    ) -> Option<String> {
        if matches!(tool_name, "git_status" | "git_diff" | "git_commit")
            && self.is_known_not_git_repo(cwd)
        {
            let norm = normalize_sandbox_path(cwd).display().to_string();
            return Some(format!(
                "[Fakta Lingkungan Sesi] Folder `{norm}` sudah terbukti BUKAN repositori Git pada sesi ini (exit 128 sebelumnya). \
                 Tool `{tool_name}` dilewati agar tidak membuang langkah; gunakan `list_files`/`read_file` atau jalankan `git init` bila memang diminta."
            ));
        }

        if tool_name == "run_shell" {
            let cmd_str = args
                .get("command")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let cmd_low = cmd_str.to_ascii_lowercase();
            // Izinkan `git init`, `git clone`, `git --version`!
            if is_doomed_git_inspection_cmd(&cmd_low) {
                let target_dir = infer_effective_dir(cmd_str, cwd);
                if self.is_known_not_git_repo(&target_dir) {
                    let norm = normalize_sandbox_path(&target_dir).display().to_string();
                    return Some(format!(
                        "[Fakta Lingkungan Sesi] Folder `{norm}` sudah terbukti BUKAN repositori Git pada sesi ini (exit 128 sebelumnya). \
                         Perintah `{cmd_str}` dilewati untuk menghemat waktu giliran — lanjutkan tanpa bergantung pada git."
                    ));
                }
            }
        }
        None
    }

    /// Format blok ringkas untuk disisipkan ke snapshot konteks dinamis HANYA bila ada fakta.
    /// Mengembalikan `None` saat kosong (0 byte / 0 token pada sesi bersih, A+B, & Resume E).
    pub fn format_for_snapshot(&self) -> Option<String> {
        if self.facts.is_empty() {
            return None;
        }
        let mut out = String::new();
        for desc in self.facts.values().take(12) {
            out.push_str("- ");
            out.push_str(desc);
            out.push('\n');
        }
        Some(out.trim_end().to_string())
    }
}

fn parse_exit_code_simple(output: &str) -> Option<i32> {
    let first = output.lines().next()?.trim();
    first
        .strip_prefix("exit code:")
        .and_then(|rest| rest.trim().parse::<i32>().ok())
}

fn is_git_command(cmd_low: &str) -> bool {
    cmd_low == "git"
        || cmd_low.starts_with("git ")
        || cmd_low.contains("&& git ")
        || cmd_low.contains("; git ")
}

fn is_doomed_git_inspection_cmd(cmd_low: &str) -> bool {
    // Hanya short-circuit perintah git murni yang butuh repo aktif (bukan `git init`, `git clone`, `git --version`,
    // dan bukan rantai perintah kompleks yang juga mengerjakan aksi lain).
    if cmd_low.contains('|') || cmd_low.contains('>') {
        return false;
    }
    // Ambil sub-perintah terakhir setelah `&&` atau `;` bila didahului `cd ...`
    let tail = cmd_low
        .rsplit("&&")
        .next()
        .unwrap_or(cmd_low)
        .rsplit(';')
        .next()
        .unwrap_or(cmd_low)
        .trim();
    let tokens: Vec<&str> = tail.split_whitespace().collect();
    if tokens.first().copied() != Some("git") {
        return false;
    }
    // Skip flag `-C <dir>`
    let mut i = 1usize;
    while i < tokens.len() {
        if tokens[i] == "-c" || tokens[i] == "-C" || tokens[i] == "--git-dir" || tokens[i] == "--work-tree" {
            i += 2;
            continue;
        }
        if tokens[i].starts_with('-') {
            if tokens[i] == "--version" || tokens[i] == "--help" {
                return false;
            }
            i += 1;
            continue;
        }
        break;
    }
    let Some(&sub) = tokens.get(i) else {
        return false;
    };
    matches!(
        sub,
        "status" | "diff" | "log" | "branch" | "rev-parse" | "show" | "ls-files" | "stash" | "tag"
    )
}

fn infer_effective_dir(cmd: &str, default_cwd: &Path) -> std::path::PathBuf {
    let trimmed = cmd.trim();
    // Pola 1: `cd <dir> && ...` atau `cd <dir>; ...`
    if let Some(rest) = trimmed.strip_prefix("cd ") {
        let dir_part = rest
            .split("&&")
            .next()
            .unwrap_or(rest)
            .split(';')
            .next()
            .unwrap_or(rest)
            .trim()
            .trim_matches('"')
            .trim_matches('\'');
        if !dir_part.is_empty() && !dir_part.contains('$') {
            let p = Path::new(dir_part);
            if p.is_absolute() {
                return p.to_path_buf();
            }
            return default_cwd.join(p);
        }
    }
    // Pola 2: `git -C <dir> ...`
    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    for pair in tokens.windows(2) {
        if pair[0] == "-C" {
            let dir_part = pair[1].trim_matches('"').trim_matches('\'');
            if !dir_part.is_empty() && !dir_part.contains('$') {
                let p = Path::new(dir_part);
                if p.is_absolute() {
                    return p.to_path_buf();
                }
                return default_cwd.join(p);
            }
        }
    }
    default_cwd.to_path_buf()
}

fn is_shell_builtin_or_probe(bin: &str) -> bool {
    matches!(
        bin,
        "cd" | "sh"
            | "bash"
            | "zsh"
            | "cmd"
            | "env"
            | "command"
            | "which"
            | "type"
            | "hash"
            | "test"
            | "["
            | "echo"
            | "printf"
            | "true"
            | "false"
            | "export"
            | "unset"
            | "set"
            | "local"
            | "source"
            | "."
            | "eval"
            | "exec"
            | "if"
            | "for"
            | "while"
            | "until"
            | "case"
    )
}

fn first_command_binary(cmd: &str) -> Option<String> {
    // Abaikan assignment env di awal seperti `FOO=1 bar ...`
    for tok in cmd.split_whitespace() {
        if tok.contains('=') && !tok.starts_with('-') {
            continue;
        }
        let clean = tok.trim_matches(['"', '\'', ';', '&']);
        if clean.is_empty() || is_shell_builtin_or_probe(clean) {
            return None;
        }
        if clean
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        {
            return Some(clean.to_string());
        }
        return None;
    }
    None
}

fn extract_missing_binary(cmd: &str, output: &str) -> Option<String> {
    // Cari pola umum Unix: `sh: 1: foo: not found` atau `bash: foo: command not found`
    for line in output.lines() {
        let low = line.to_ascii_lowercase();
        if low.contains("command not found") || low.contains(": not found") {
            let parts: Vec<&str> = line.split(':').map(str::trim).collect();
            if parts.len() >= 2 {
                let cand = parts[parts.len() - 2];
                let clean = cand.trim_matches(['\'', '"', '`']);
                if !clean.is_empty()
                    && clean.len() <= 48
                    && clean
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
                    && !is_shell_builtin_or_probe(clean)
                    && !matches!(clean, "1" | "line 1")
                {
                    return Some(clean.to_string());
                }
            }
        }
        if let Some(idx) = low.find("' is not recognized") {
            let head = &line[..idx];
            if let Some(start) = head.rfind('\'') {
                let cand = head[start + 1..].trim();
                if !cand.is_empty()
                    && cand.len() <= 48
                    && cand
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
                    && !is_shell_builtin_or_probe(cand)
                {
                    return Some(cand.to_string());
                }
            }
        }
    }
    // v0.5.64: bila perintah berbentuk rantai (`;`, `&&`, `||`, `|`, multi-baris) dan output tidak
    // menyebut nama biner `not found` secara eksplisit (mis. `command -v node; command -v jq`),
    // dilarang menebak dari token pertama agar tidak mencemari `session_env_facts` (mis. `missing_cmd:command`).
    if cmd.contains(';')
        || cmd.contains("&&")
        || cmd.contains("||")
        || cmd.contains('|')
        || cmd.contains('\n')
    {
        return None;
    }
    first_command_binary(cmd)
}
