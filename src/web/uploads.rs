//! Unggah berkas aman untuk `selen web` (v0.5.45 — setara jalur dokumen Telegram v0.5.26):
//! - Menerima dokumen teks, Markdown/SKILL.md, kode sumber, PDF, dan gambar via `POST /api/uploads`.
//! - Sanitasi nama berkas ketat anti path-traversal (`../../`, `..\`, drive Windows, dotfiles `.env`).
//! - Disimpan aman di `<workspace>/.selencode/web_uploads/web_<stamp>_<nama>` (batas 10 MB).
//! - Memformat referensi lampiran untuk prompt agent (`@<rel_path>` untuk gambar multimodal,
//!   dan petunjuk `read_file` untuk `.md`/dokumen/kode — persis gaya Telegram).

use crate::security::normalize_sandbox_path;
use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Batas ukuran unggahan Web UI (15 MB raw bytes — cukup untuk arsip .zip, .md, dokumen, kode, & gambar).
pub const WEB_UPLOAD_MAX_BYTES: usize = 15 * 1024 * 1024;
/// Batas retensi berkas unggahan Web UI (7 hari) agar penyimpanan HP/Termux tidak menumpuk.
pub const WEB_UPLOAD_MAX_AGE_SECS: u64 = 7 * 24 * 60 * 60;
/// Batas maksimum berkas unggahan aktif di `.selencode/web_uploads/` per workspace.
pub const WEB_UPLOAD_MAX_FILES: usize = 100;

/// Caption default netral jika user mengirim berkas tanpa mengetik teks tambahan.
pub const DEFAULT_WEB_UPLOAD_CAPTION: &str =
    "Tolong baca dan analisis berkas yang aku kirim ini.";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WebAttachmentRef {
    pub name: String,
    pub rel_path: String,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub size_bytes: usize,
    #[serde(default)]
    pub is_image: bool,
    #[serde(default)]
    pub is_skill: bool,
    #[serde(default)]
    pub is_archive: bool,
}

/// Cek apakah berkas adalah gambar berdasarkan MIME type atau ekstensi nama berkas.
pub fn is_web_image_file(mime_type: Option<&str>, file_name: Option<&str>) -> bool {
    if let Some(m) = mime_type {
        if m.trim().to_ascii_lowercase().starts_with("image/") {
            return true;
        }
    }
    if let Some(fname) = file_name {
        let low = fname.trim().to_ascii_lowercase();
        if low.ends_with(".png")
            || low.ends_with(".jpg")
            || low.ends_with(".jpeg")
            || low.ends_with(".webp")
            || low.ends_with(".gif")
        {
            return true;
        }
    }
    false
}

/// Cek apakah nama berkas tampak seperti berkas definisi skill (`.md` dengan nama skill).
pub fn is_web_skill_markdown(file_name: Option<&str>) -> bool {
    let Some(name) = file_name else {
        return false;
    };
    let low = name.trim().to_ascii_lowercase();
    low.ends_with(".md") && low.contains("skill")
}

/// Cek apakah berkas adalah arsip terkompresi (`.zip`, `.tar.gz`, `.tgz`, `.tar`, `.gz`, `.7z`, `.rar`).
pub fn is_web_archive_file(mime_type: Option<&str>, file_name: Option<&str>) -> bool {
    if let Some(m) = mime_type {
        let low = m.trim().to_ascii_lowercase();
        if low.contains("zip")
            || low.contains("gzip")
            || low.contains("x-tar")
            || low.contains("7z")
            || low.contains("rar")
        {
            return true;
        }
    }
    if let Some(fname) = file_name {
        let low = fname.trim().to_ascii_lowercase();
        if low.ends_with(".zip")
            || low.ends_with(".tar.gz")
            || low.ends_with(".tgz")
            || low.ends_with(".tar")
            || low.ends_with(".gz")
            || low.ends_with(".7z")
            || low.ends_with(".rar")
        {
            return true;
        }
    }
    false
}

fn mime_to_default_ext(mime_type: Option<&str>) -> &'static str {
    let Some(raw) = mime_type else {
        return "bin";
    };
    let low = raw
        .split(';')
        .next()
        .unwrap_or(raw)
        .trim()
        .to_ascii_lowercase();
    match low.as_str() {
        "text/markdown" => "md",
        "text/plain" => "txt",
        "application/json" => "json",
        "application/pdf" => "pdf",
        "application/zip" | "application/x-zip-compressed" => "zip",
        "application/gzip" | "application/x-gzip" => "gz",
        "application/x-tar" => "tar",
        "application/x-7z-compressed" => "7z",
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "text/csv" => "csv",
        "text/html" => "html",
        _ => "bin",
    }
}

/// Sanitasi nama berkas agar selalu aman tersimpan di `.selencode/web_uploads/web_<stamp>_<nama>`.
pub fn sanitize_web_upload_rel_path(
    stamp: &str,
    file_name: Option<&str>,
    mime_type: Option<&str>,
) -> String {
    let mut base = String::new();
    if let Some(raw) = file_name.map(str::trim).filter(|s| !s.is_empty()) {
        let last_seg = raw
            .rsplit(['/', '\\'])
            .find(|seg| !seg.trim().is_empty())
            .unwrap_or("");
        let no_drive = last_seg.rsplit(':').next().unwrap_or(last_seg);
        for ch in no_drive.chars() {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
                base.push(ch);
            } else {
                base.push('_');
            }
        }
        while base.contains("..") {
            base = base.replace("..", "_");
        }
        base = base
            .trim_matches(|c: char| c == '.' || c == '_' || c == '-')
            .to_string();
    }

    if base.is_empty() {
        let ext = mime_to_default_ext(mime_type);
        base = format!("file.{ext}");
    } else if !base.contains('.') {
        let ext = mime_to_default_ext(mime_type);
        if ext != "bin" {
            base.push('.');
            base.push_str(ext);
        }
    }

    if base.len() > 80 {
        if let Some((stem, ext)) = base.rsplit_once('.') {
            let keep_ext = &ext[..ext.len().min(12)];
            let max_stem = 80usize.saturating_sub(keep_ext.len() + 1);
            let keep_stem = &stem[..stem.len().min(max_stem)];
            base = format!("{keep_stem}.{keep_ext}");
        } else {
            base.truncate(80);
        }
    }

    let clean_stamp: String = stamp
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(32)
        .collect();
    let eff_stamp = if clean_stamp.is_empty() {
        "upload".to_string()
    } else {
        clean_stamp
    };
    format!(".selencode/web_uploads/web_{eff_stamp}_{base}")
}

/// Decoder Base64 murni Rust (mendukung standar `+/` & URL-safe `-_`, opsional prefix data URI).
pub fn decode_base64_std(input: &str) -> Result<Vec<u8>> {
    let trimmed = input.trim();
    let payload = match trimmed.find(";base64,") {
        Some(idx) if trimmed.starts_with("data:") => &trimmed[idx + 8..],
        _ => trimmed,
    };

    let approx_max = (payload.len() / 4).saturating_mul(3) + 3;
    if approx_max > WEB_UPLOAD_MAX_BYTES + 1024 {
        bail!(
            "Ukuran berkas melebihi batas unggahan Web UI ({} MB).",
            WEB_UPLOAD_MAX_BYTES / (1024 * 1024)
        );
    }

    let mut out = Vec::with_capacity(approx_max.min(WEB_UPLOAD_MAX_BYTES));
    let mut quad = [0u8; 4];
    let mut qlen = 0usize;
    let mut pad = 0usize;

    for b in payload.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            pad += 1;
            quad[qlen] = 0;
            qlen += 1;
        } else {
            if pad > 0 {
                bail!("Data base64 tidak valid (karakter setelah padding '=').");
            }
            let val = match b {
                b'A'..=b'Z' => b - b'A',
                b'a'..=b'z' => b - b'a' + 26,
                b'0'..=b'9' => b - b'0' + 52,
                b'+' | b'-' => 62,
                b'/' | b'_' => 63,
                _ => bail!("Data base64 mengandung karakter tidak valid."),
            };
            quad[qlen] = val;
            qlen += 1;
        }
        if qlen == 4 {
            let n = ((quad[0] as u32) << 18)
                | ((quad[1] as u32) << 12)
                | ((quad[2] as u32) << 6)
                | (quad[3] as u32);
            out.push(((n >> 16) & 0xFF) as u8);
            if pad < 2 {
                out.push(((n >> 8) & 0xFF) as u8);
            }
            if pad == 0 {
                out.push((n & 0xFF) as u8);
            }
            if pad > 2 {
                bail!("Padding base64 tidak valid.");
            }
            qlen = 0;
            pad = 0;
            if out.len() > WEB_UPLOAD_MAX_BYTES {
                bail!(
                    "Ukuran berkas melebihi batas unggahan Web UI ({} MB).",
                    WEB_UPLOAD_MAX_BYTES / (1024 * 1024)
                );
            }
        }
    }

    if qlen != 0 {
        if qlen == 1 {
            bail!("Panjang data base64 tidak valid.");
        }
        let n = ((quad[0] as u32) << 18)
            | ((quad[1] as u32) << 12)
            | ((quad[2] as u32) << 6)
            | (quad[3] as u32);
        out.push(((n >> 16) & 0xFF) as u8);
        if qlen == 3 {
            out.push(((n >> 8) & 0xFF) as u8);
        }
    }

    Ok(out)
}

/// Simpan byte berkas unggahan secara aman ke `<cwd>/.selencode/web_uploads/`.
pub fn save_web_upload_bytes(
    cwd: &Path,
    file_name: Option<&str>,
    mime_type: Option<&str>,
    bytes: &[u8],
) -> Result<WebAttachmentRef> {
    if bytes.len() > WEB_UPLOAD_MAX_BYTES {
        let mb = (bytes.len() as f64) / (1024.0 * 1024.0);
        bail!(
            "Berkas ({mb:.1} MB) melebihi batas unggahan Web UI {} MB.",
            WEB_UPLOAD_MAX_BYTES / (1024 * 1024)
        );
    }
    let short_id = &uuid::Uuid::new_v4().simple().to_string()[..6];
    let stamp = format!("{}_{short_id}", chrono::Utc::now().timestamp_millis());
    let rel_path = sanitize_web_upload_rel_path(&stamp, file_name, mime_type);
    let uploads_dir = cwd.join(".selencode").join("web_uploads");
    std::fs::create_dir_all(&uploads_dir)?;
    let full = cwd.join(&rel_path);
    if full.parent() != Some(uploads_dir.as_path()) {
        bail!("path simpan unggahan keluar dari .selencode/web_uploads/");
    }
    std::fs::write(&full, bytes)?;
    let _ = prune_stale_web_uploads(cwd, WEB_UPLOAD_MAX_AGE_SECS, WEB_UPLOAD_MAX_FILES);

    let display_name = file_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            s.rsplit(['/', '\\'])
                .find(|seg| !seg.trim().is_empty())
                .unwrap_or(s)
                .to_string()
        })
        .unwrap_or_else(|| {
            Path::new(&rel_path)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "file".to_string())
        });
    let is_image = is_web_image_file(mime_type, Some(&rel_path));
    let is_skill = is_web_skill_markdown(Some(&display_name));
    let is_archive = is_web_archive_file(mime_type, Some(&rel_path));

    Ok(WebAttachmentRef {
        name: display_name,
        rel_path,
        mime_type: mime_type.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
        size_bytes: bytes.len(),
        is_image,
        is_skill,
        is_archive,
    })
}

/// Bersihkan berkas unggahan `web_*` di `<cwd>/.selencode/web_uploads/` yang lebih tua dari
/// `max_age_secs` atau melebihi batas jumlah `max_files` (menghapus yang paling lama dulu).
pub fn prune_stale_web_uploads(cwd: &Path, max_age_secs: u64, max_files: usize) -> usize {
    let uploads_dir = cwd.join(".selencode").join("web_uploads");
    let Ok(entries) = std::fs::read_dir(&uploads_dir) else {
        return 0;
    };
    let now = SystemTime::now();
    let max_age = Duration::from_secs(max_age_secs);
    let mut kept: Vec<(SystemTime, PathBuf)> = Vec::new();
    let mut removed = 0usize;

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !fname.starts_with("web_") {
            continue;
        }
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let too_old = max_age_secs > 0
            && now
                .duration_since(mtime)
                .map(|age| age > max_age)
                .unwrap_or(false);
        if too_old {
            if std::fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        } else {
            kept.push((mtime, path));
        }
    }

    if max_files > 0 && kept.len() > max_files {
        // Urutkan dari yang paling lama dulu agar berkas terbaru tetap terjaga.
        kept.sort_by_key(|(mtime, _)| *mtime);
        let excess = kept.len() - max_files;
        for (_, path) in kept.into_iter().take(excess) {
            if std::fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
    }

    removed
}

/// Verifikasi bahwa `rel_path` lampiran benar-benar menunjuk berkas valid di dalam `<cwd>/.selencode/web_uploads/`.
pub fn validate_web_upload_rel_path(cwd: &Path, rel_path: &str) -> Result<PathBuf> {
    let trimmed = rel_path.trim();
    if !trimmed.starts_with(".selencode/web_uploads/")
        || trimmed.contains("..")
        || trimmed.contains('\\')
    {
        return Err(anyhow!(
            "path lampiran tidak valid (harus di dalam .selencode/web_uploads/): {trimmed}"
        ));
    }
    let uploads_root = normalize_sandbox_path(&cwd.join(".selencode").join("web_uploads"));
    let full = cwd.join(trimmed);
    if !full.is_file() {
        return Err(anyhow!("berkas lampiran tidak ditemukan: {trimmed}"));
    }
    let canon = normalize_sandbox_path(&full);
    if !canon.starts_with(&uploads_root) {
        return Err(anyhow!(
            "path lampiran melampaui batas folder unggahan: {trimmed}"
        ));
    }
    Ok(canon)
}

/// Susun prompt giliran agent yang menyertakan referensi berkas unggahan (setara jalur Telegram).
pub fn format_web_attachments_prompt(
    attachments: &[WebAttachmentRef],
    user_text: &str,
) -> String {
    let clean = user_text.trim();
    if attachments.is_empty() {
        return clean.to_string();
    }
    let mut parts: Vec<String> = Vec::with_capacity(attachments.len() + 1);
    for att in attachments {
        let is_img =
            att.is_image || is_web_image_file(att.mime_type.as_deref(), Some(&att.rel_path));
        let is_arch =
            att.is_archive || is_web_archive_file(att.mime_type.as_deref(), Some(&att.rel_path));
        if is_img {
            if att.size_bytes <= 6 * 1024 * 1024 {
                parts.push(format!("@{}", att.rel_path));
            } else {
                parts.push(format!(
                    "@{} [berkas gambar diterima: {} — tersimpan di `{}`]",
                    att.rel_path, att.name, att.rel_path
                ));
            }
        } else if is_arch {
            parts.push(format!(
                "[berkas arsip diterima: {} — tersimpan di `{}` — periksa atau ekstrak isinya terlebih dahulu secara aman di workspace sebelum membaca/memasang]",
                att.name, att.rel_path
            ));
        } else {
            parts.push(format!(
                "[berkas diterima: {} — tersimpan di `{}` — baca isinya memakai tool `read_file` atau tool baca yang sesuai sebelum menjawab]",
                att.name, att.rel_path
            ));
        }
    }
    let caption = if clean.is_empty() {
        DEFAULT_WEB_UPLOAD_CAPTION
    } else {
        clean
    };
    parts.push(caption.to_string());
    parts.join("\n")
}
