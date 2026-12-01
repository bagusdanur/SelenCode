//! Tool `send_file` (Perbaikan 4 v0.5.7): kirim berkas hasil kerja (ZIP, laporan, gambar)
//! langsung sebagai lampiran pesan Telegram dari sesi gateway.
//!
//! Keamanan & batas:
//! - Berkas WAJIB berada di dalam wilayah sandbox (`cwd` proyek atau direktori data SelenCode)
//!   dan bukan berkas rahasia (`.env`, `*.key`, `id_rsa`).
//! - Batas ukuran mengikuti Telegram Bot API (50 MB): berkas > 50 MB ditolak jelas dengan
//!   saran jalur lama (tautan Google Drive), tidak gagal diam dan tidak dipotong.
//! - Di sesi CLI/TUI (non-gateway), menjawab sopan bahwa lampiran hanya tersedia via Telegram
//!   beserta path lokal berkasnya.

use super::{schema, str_arg, Ctx, Tool};
use crate::providers::ToolSpec;
use crate::security::{is_secret_file, resolve_in_sandbox};
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// Batas ukuran unggahan Telegram Bot API standar: 50 MB.
pub const TELEGRAM_MAX_FILE_BYTES: u64 = 50 * 1024 * 1024;

/// Direktori data SelenCode (`<data_dir>/selencode`, menghormati `SELENCODE_DATA_DIR`).
pub fn selen_data_root() -> Option<PathBuf> {
    if let Ok(custom) = std::env::var("SELENCODE_DATA_DIR") {
        let t = custom.trim();
        if !t.is_empty() {
            return Some(PathBuf::from(t).join("selencode"));
        }
    }
    dirs::data_dir().map(|d| d.join("selencode"))
}

/// Direktori skill konfigurasi lama (`<config_dir>/selencode/skills/`) untuk pengiriman `SKILL.md`
/// secara baca-saja tanpa pernah membuka akses ke `config.toml`.
pub fn selen_config_skills_root() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("selencode").join("skills"))
}

/// Tebak MIME type berkas unduhan berdasarkan ekstensi.
pub fn guess_download_mime(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "gz" | "tgz" => "application/gzip",
        "tar" => "application/x-tar",
        "7z" => "application/x-7z-compressed",
        "md" | "markdown" => "text/markdown; charset=utf-8",
        "txt" | "log" | "csv" | "toml" | "yaml" | "yml" => "text/plain; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        _ => "application/octet-stream",
    }
}

/// Metadata berkas yang disiapkan oleh `send_file` untuk diunduh langsung di `selen web`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebDeliveredFile {
    pub id: String,
    pub name: String,
    pub size_bytes: u64,
    pub mime_type: String,
    pub is_image: bool,
    pub download_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
    #[serde(skip)]
    pub canonical_path: PathBuf,
}

/// Validasi path & ukuran berkas untuk `send_file` (murni & mudah diuji unit).
/// Mengembalikan `(canonical_path, size_bytes, is_image)` atau error yang jelas.
pub fn validate_send_file_target(
    raw_path: &str,
    cwd: &Path,
    data_root: Option<&Path>,
    max_bytes: u64,
) -> Result<(PathBuf, u64, bool)> {
    validate_send_file_target_in_workspaces(raw_path, cwd, &[], data_root, max_bytes)
}

pub fn validate_send_file_target_in_workspaces(
    raw_path: &str,
    cwd: &Path,
    extra_workspaces: &[PathBuf],
    data_root: Option<&Path>,
    max_bytes: u64,
) -> Result<(PathBuf, u64, bool)> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("argumen 'path' wajib diisi"));
    }
    let req = Path::new(trimmed);
    // 1. Coba resolve di sandbox `cwd` + `extra_workspaces` terlebih dahulu.
    let resolved = match crate::security::resolve_in_workspaces(cwd, extra_workspaces, req) {
        Ok(p) => p,
        Err(cwd_err) => {
            // 2. Izinkan juga berkas yang berada di dalam direktori data SelenCode atau direktori skills user.
            let mut extra_allowed_roots: Vec<PathBuf> = Vec::new();
            if let Some(droot) = data_root {
                extra_allowed_roots.push(droot.to_path_buf());
            }
            if let Some(skills_cfg) = selen_config_skills_root() {
                extra_allowed_roots.push(skills_cfg);
            }
            let mut matched: Option<PathBuf> = None;
            for root in &extra_allowed_roots {
                if !root.exists() {
                    continue;
                }
                let root_canon = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
                let cand = if req.is_absolute() {
                    req.canonicalize().ok()
                } else {
                    resolve_in_sandbox(&root_canon, req).ok()
                };
                if let Some(p) = cand {
                    if p.starts_with(&root_canon) {
                        matched = Some(p);
                        break;
                    }
                }
            }
            match matched {
                Some(p) => p,
                None => {
                    return Err(anyhow!(
                        "berkas '{}' ditolak: berada di luar wilayah sandbox workspace/skills/data SelenCode ({cwd_err})",
                        trimmed
                    ));
                }
            }
        }
    };

    if is_secret_file(&resolved) {
        return Err(anyhow!(
            "berkas '{}' ditolak: file rahasia/konfigurasi/database dilarang dikirim ke chat",
            trimmed
        ));
    }
    // Lindungi file internal SelenCode (memori, database, config, audit) dari eksfiltrasi via data_root.
    if let Some(droot) = data_root {
        let droot_norm = crate::security::normalize_sandbox_path(droot);
        let res_norm = crate::security::normalize_sandbox_path(&resolved);
        if let Ok(rel_data) = res_norm.strip_prefix(&droot_norm) {
            let rel_low = rel_data.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
            let fname_low = resolved
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if rel_low.starts_with("memory/")
                || matches!(
                    fname_low.as_str(),
                    "memory.md" | "profile.md" | "config.toml" | "selencode.toml"
                )
                || fname_low.ends_with(".db")
                || fname_low.ends_with(".db-wal")
                || fname_low.ends_with(".db-shm")
                || fname_low.ends_with(".sqlite")
                || fname_low.ends_with(".sqlite3")
            {
                return Err(anyhow!(
                    "berkas '{}' ditolak: berkas internal/memori/database SelenCode dilarang dikirim ke chat",
                    trimmed
                ));
            }
        }
    }
    if !resolved.is_file() {
        return Err(anyhow!(
            "berkas '{}' tidak ditemukan atau bukan file biasa",
            trimmed
        ));
    }
    let meta = std::fs::metadata(&resolved)
        .map_err(|e| anyhow!("gagal membaca metadata berkas '{}': {e}", trimmed))?;
    let size = meta.len();
    if size == 0 {
        return Err(anyhow!("berkas '{}' kosong (0 byte)", trimmed));
    }
    if size > max_bytes {
        let mb = size as f64 / (1024.0 * 1024.0);
        let cap_mb = max_bytes as f64 / (1024.0 * 1024.0);
        return Err(anyhow!(
            "BATAS_UKURAN_TELEGRAM: berkas '{}' berukuran {:.1} MB (melebihi batas Telegram Bot API {:.0} MB). \
             Beri tahu pengguna dengan jelas bahwa berkas terlalu besar untuk lampiran langsung Telegram dan gunakan jalur tautan Google Drive / cloud seperti biasa.",
            trimmed,
            mb,
            cap_mb
        ));
    }
    let ext = resolved
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_image = matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp") && size <= 10 * 1024 * 1024;
    Ok((resolved, size, is_image))
}

/// Handle pengirim berkas Telegram yang dipasang pada `Ctx` khusus di sesi gateway Telegram.
#[derive(Clone)]
pub struct TgFileSender {
    pub client: crate::telegram::TelegramClient,
    pub chat_id: i64,
}

pub struct SendFile;

#[async_trait]
impl Tool for SendFile {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "send_file".into(),
            description: "Kirim berkas hasil kerja (PPTX, ZIP, SKILL.md, laporan, gambar, maks 50 MB) sebagai lampiran Telegram atau kartu unduh langsung di Web UI.".into(),
            parameters: schema(
                json!({
                    "path": {
                        "type": "string",
                        "description": "Path berkas di dalam workspace atau folder data SelenCode"
                    },
                    "caption": {
                        "type": "string",
                        "description": "Keterangan singkat opsional untuk lampiran (maks 1 emoji)"
                    }
                }),
                &["path"],
            ),
        }
    }

    fn needs_approval(&self, _args: &Value) -> bool {
        true
    }

    async fn run(&self, args: Value, ctx: &Ctx) -> Result<String> {
        let raw_path = str_arg(&args, "path")
            .ok_or_else(|| anyhow!("argumen 'path' wajib diisi"))?;
        let caption = str_arg(&args, "caption").map(|s| s.trim()).filter(|s| !s.is_empty());

        let data_root = selen_data_root();
        let extras = ctx.extra_workspaces_snapshot();
        let (canonical, size, is_image) = validate_send_file_target_in_workspaces(
            raw_path,
            &ctx.cwd,
            &extras,
            data_root.as_deref(),
            TELEGRAM_MAX_FILE_BYTES,
        )?;

        let file_name = canonical
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("berkas")
            .to_string();

        if let Some(sender) = &ctx.tg_file_sender {
            if !ctx
                .approver
                .ask(
                    &format!("send_file: {file_name}"),
                    &format!(
                        "Kirim berkas {} ({:.1} KB) ke chat Telegram",
                        canonical.display(),
                        size as f64 / 1024.0
                    ),
                )
                .await
            {
                return Ok(format!("Ditolak user — berkas '{file_name}' TIDAK dikirim."));
            }
            if is_image {
                sender
                    .client
                    .send_photo(sender.chat_id, &canonical, caption)
                    .await?;
            } else {
                sender
                    .client
                    .send_document(sender.chat_id, &canonical, caption)
                    .await?;
            }
            return Ok(format!(
                "OK: berkas '{}' ({:.1} KB) berhasil dikirim ke chat Telegram sebagai lampiran tersendiri.",
                file_name,
                size as f64 / 1024.0
            ));
        }

        if let Some(web_tx) = &ctx.web_file_tx {
            if !ctx
                .approver
                .ask(
                    &format!("send_file: {file_name}"),
                    &format!(
                        "Siapkan berkas {} ({:.1} KB) sebagai kartu unduh di Web UI",
                        canonical.display(),
                        size as f64 / 1024.0
                    ),
                )
                .await
            {
                return Ok(format!("Ditolak user — berkas '{file_name}' TIDAK dikirim."));
            }
            let dl_id = format!("dl-{}", uuid::Uuid::new_v4().simple());
            let download_url = format!("/api/files/download?id={dl_id}");
            let delivered = WebDeliveredFile {
                id: dl_id,
                name: file_name.clone(),
                size_bytes: size,
                mime_type: guess_download_mime(&canonical).to_string(),
                is_image,
                download_url: download_url.clone(),
                caption: caption.map(str::to_string),
                canonical_path: canonical.clone(),
            };
            if web_tx.send(delivered).await.is_err() {
                return Err(anyhow!("kanal pengiriman berkas Web UI sudah tertutup"));
            }
            return Ok(format!(
                "OK: berkas '{}' ({:.1} KB) berhasil disiapkan sebagai tombol unduh langsung di Web UI ({}).",
                file_name,
                size as f64 / 1024.0,
                download_url
            ));
        }

        Ok(format!(
            "Pengiriman lampiran langsung tersedia pada sesi Telegram Gateway (`selen telegram`) dan Web UI (`selen web`). \
             Berkas siap di lokasi lokal: {} ({:.1} KB).",
            canonical.display(),
            size as f64 / 1024.0
        ))
    }
}
