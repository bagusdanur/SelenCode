//! Perintah slash kustom pengguna & proyek (`.selencode/commands/*.md` & `~/.selencode/commands/*.md`, v0.5.56).
//!
//! Desain nol pemborosan token:
//! - Berkas template perintah TIDAK pernah disuntikkan ke system prompt pada giliran normal.
//! - Hanya dibaca dan diekspansi tepat ketika pengguna memanggil `/<nama> [argumen]` secara eksplisit.
//! - Mendukung frontmatter YAML opsional (`description: ...`) dan placeholder `$ARGUMENTS` / `{{args}}`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Batas maksimum ukuran 1 berkas template perintah kustom agar aman dari berkas raksasa tak sengaja.
const MAX_COMMAND_FILE_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomCommandInfo {
    /// Nama perintah tanpa awalan `/` (lowercase, mis. `"deploy"` atau `"review-pr"`).
    pub name: String,
    /// Deskripsi 1 baris singkat untuk autocomplete & `/commands`.
    pub description: String,
    /// `"project"` (prioritas #1) atau `"user"` (prioritas #2).
    pub scope: &'static str,
    pub path: PathBuf,
    /// True bila isi template memakai `$ARGUMENTS` / `{{args}}`.
    pub takes_args: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpandedCustomCommand {
    pub name: String,
    pub description: String,
    pub scope: &'static str,
    pub prompt: String,
}

fn user_commands_dir() -> Option<PathBuf> {
    if let Ok(home) = std::env::var("SELEN_HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed).join("commands"));
        }
    }
    dirs::home_dir().map(|h| h.join(".selencode").join("commands"))
}

fn is_valid_command_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 48
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        && name
            .bytes()
            .next()
            .map(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            .unwrap_or(false)
}

/// Pisahkan frontmatter YAML sederhana (`---\n...\n---`) dari body Markdown.
fn parse_frontmatter_and_body(raw: &str) -> (Option<String>, String) {
    let trimmed = raw.trim_start_matches('\u{feff}');
    let mut desc: Option<String> = None;
    let body = if let Some(rest) = trimmed
        .strip_prefix("---\n")
        .or_else(|| trimmed.strip_prefix("---\r\n"))
    {
        if let Some(end_idx) = rest.find("\n---").or_else(|| rest.find("\r\n---")) {
            let fm = &rest[..end_idx];
            for line in fm.lines() {
                if let Some((k, v)) = line.split_once(':') {
                    if k.trim().eq_ignore_ascii_case("description") {
                        let clean = v.trim().trim_matches('"').trim_matches('\'').trim();
                        if !clean.is_empty() {
                            desc = Some(clean.chars().take(72).collect());
                        }
                    }
                }
            }
            let after_marker = &rest[end_idx..];
            let after_line = after_marker
                .find('\n')
                .and_then(|i| {
                    let tail = &after_marker[i + 1..];
                    tail.find('\n').map(|j| &tail[j + 1..]).or(Some(""))
                })
                .unwrap_or("");
            after_line.trim().to_string()
        } else {
            trimmed.trim().to_string()
        }
    } else {
        trimmed.trim().to_string()
    };

    if desc.is_none() {
        let first = body
            .lines()
            .map(|l| l.trim().trim_start_matches('#').trim())
            .find(|l| !l.is_empty())
            .unwrap_or("Perintah kustom");
        desc = Some(first.chars().take(72).collect());
    }
    (desc, body)
}

fn scan_dir(
    dir: &Path,
    scope: &'static str,
    seen: &mut HashSet<String>,
    out: &mut Vec<CustomCommandInfo>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|x| x.path()))
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .and_then(|s| s.to_str())
                    .map(|ext| ext.eq_ignore_ascii_case("md"))
                    .unwrap_or(false)
        })
        .collect();
    paths.sort();

    for p in paths {
        let Ok(meta) = std::fs::metadata(&p) else {
            continue;
        };
        if meta.len() == 0 || meta.len() > MAX_COMMAND_FILE_BYTES {
            continue;
        }
        let Some(stem) = p.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let name = stem.trim().to_ascii_lowercase();
        if !is_valid_command_name(&name) || !seen.insert(name.clone()) {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&p) else {
            continue;
        };
        let (desc_opt, body) = parse_frontmatter_and_body(&raw);
        if body.is_empty() {
            continue;
        }
        let takes_args = body.contains("$ARGUMENTS") || body.contains("{{args}}");
        out.push(CustomCommandInfo {
            name,
            description: desc_opt.unwrap_or_else(|| "Perintah kustom".to_string()),
            scope,
            path: p,
            takes_args,
        });
    }
}

/// Daftarkan semua perintah kustom yang tersedia (prioritas: `.selencode/commands/` proyek lalu `~/.selencode/commands/` pengguna).
pub fn list_custom_commands(cwd: &Path) -> Vec<CustomCommandInfo> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let proj_dir = cwd.join(".selencode").join("commands");
    scan_dir(&proj_dir, "project", &mut seen, &mut out);
    if let Some(user_dir) = user_commands_dir() {
        if user_dir != proj_dir {
            scan_dir(&user_dir, "user", &mut seen, &mut out);
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Ekspansi input garis miring `/<nama> [argumen]` menjadi prompt terstruktur apabila cocok dengan
/// berkas `.selencode/commands/<nama>.md` atau `~/.selencode/commands/<nama>.md`.
pub fn expand_custom_command(cwd: &Path, raw_input: &str) -> Option<ExpandedCustomCommand> {
    let trimmed = raw_input.trim();
    let rest = trimmed.strip_prefix('/')?;
    if rest.is_empty() {
        return None;
    }
    let mut parts = rest.splitn(2, char::is_whitespace);
    let cmd_name = parts.next()?.trim().to_ascii_lowercase();
    if !is_valid_command_name(&cmd_name) {
        return None;
    }
    let args = parts.next().map(str::trim).unwrap_or("");
    let info = list_custom_commands(cwd)
        .into_iter()
        .find(|c| c.name == cmd_name)?;
    let raw = std::fs::read_to_string(&info.path).ok()?;
    let (_desc, body) = parse_frontmatter_and_body(&raw);
    if body.is_empty() {
        return None;
    }
    let prompt = if body.contains("$ARGUMENTS") || body.contains("{{args}}") {
        body.replace("$ARGUMENTS", args).replace("{{args}}", args)
    } else if !args.is_empty() {
        format!("{body}\n\nArgumen tambahan pengguna: {args}")
    } else {
        body
    };
    Some(ExpandedCustomCommand {
        name: info.name,
        description: info.description,
        scope: info.scope,
        prompt: prompt.trim().to_string(),
    })
}
