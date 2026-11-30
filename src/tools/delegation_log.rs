//! Live transcript log teredaksi per subagent (v0.5.37 — Masalah 6 & Masalah 3).
//!
//! Diadaptasi dari Hermes `tools/delegation_live_log.py` (`LiveTranscriptWriter`):
//! setiap subagent yang dijalankan lewat `delegate` menulis log append-only ke
//! `<data_dir>/selencode/delegation/live/<delegation_id>/task-<n>.log` (mode `0600` di Unix),
//! seluruh baris melewati `redact_secrets`, dan meneruskan ringkasan progres berkala
//! ke channel `UiEvent` induk (bila tersedia) untuk tampilan progres Telegram.

use crate::agent::ui::UiEvent;
use crate::security::redact_secrets;
use std::io::Write;
use std::path::{Path, PathBuf};
use tokio::sync::mpsc;

/// Direktori dasar log live delegasi subagent (menghormati `SELENCODE_DATA_DIR` untuk tes).
pub fn delegation_live_root() -> PathBuf {
    if let Ok(custom) = std::env::var("SELENCODE_DATA_DIR") {
        let t = custom.trim();
        if !t.is_empty() {
            return PathBuf::from(t)
                .join("selencode")
                .join("delegation")
                .join("live");
        }
    }
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("selencode")
        .join("delegation")
        .join("live")
}

/// Penulis transkrip append-only teredaksi untuk 1 subagent anak dalam batch `delegate`.
#[derive(Debug, Clone)]
pub struct DelegationLiveLog {
    path: PathBuf,
    task_idx: usize,
    total_tasks: usize,
}

impl DelegationLiveLog {
    /// Siapkan berkas log live untuk anak `task_idx` (1-based) di bawah `delegation_id`.
    pub fn open(
        delegation_id: &str,
        task_idx: usize,
        total_tasks: usize,
        mode: &str,
        prompt: &str,
    ) -> Self {
        let safe_id: String = delegation_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
            .take(36)
            .collect();
        let folder = delegation_live_root().join(if safe_id.is_empty() {
            "batch".to_string()
        } else {
            safe_id
        });
        let _ = std::fs::create_dir_all(&folder);
        let path = folder.join(format!("task-{task_idx}.log"));
        let this = Self {
            path,
            task_idx,
            total_tasks,
        };
        let short_p: String = prompt
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .chars()
            .take(160)
            .collect();
        this.append_line(&format!(
            "START task={task_idx}/{total_tasks} mode={mode} prompt=\"{short_p}\""
        ));
        this
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Tulis 1 baris teredaksi secara append-only ke berkas log anak.
    pub fn append_line(&self, raw: &str) {
        let ts = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let safe = redact_secrets(raw).replace(['\r', '\n'], " ");
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        if let Ok(mut f) = opts.open(&self.path) {
            let _ = writeln!(f, "[{ts}] {safe}");
        }
    }

    /// Amati `UiEvent` anak, catat ke berkas log, dan opsional kirim pulse ringkas ke induk.
    pub async fn observe_event(
        &self,
        ev: &UiEvent,
        parent_ui: Option<&mpsc::Sender<UiEvent>>,
    ) {
        match ev {
            UiEvent::Step { current, max, .. } => {
                self.append_line(&format!("STEP {current}/{max}"));
            }
            UiEvent::ToolStart { name, args } => {
                let preview: String = args.chars().take(80).collect();
                self.append_line(&format!("TOOL_START {name} {preview}"));
                if let Some(tx) = parent_ui {
                    let msg = format!(
                        "✦ [subagent {}/{}] {name} {}",
                        self.task_idx,
                        self.total_tasks,
                        redact_secrets(&preview)
                    );
                    let _ = tx.try_send(UiEvent::Info(msg));
                }
            }
            UiEvent::ToolDone {
                name,
                summary,
                is_error,
            } => {
                let status = if *is_error { "ERR" } else { "OK" };
                let preview: String = summary.chars().take(120).collect();
                self.append_line(&format!("TOOL_DONE {name} [{status}] {preview}"));
            }
            UiEvent::Info(info) => {
                self.append_line(&format!("INFO {info}"));
            }
            UiEvent::TurnDone { usage } => {
                if let Some(u) = usage {
                    self.append_line(&format!(
                        "TURN_DONE input_tokens={} output_tokens={}",
                        u.input_tokens, u.output_tokens
                    ));
                } else {
                    self.append_line("TURN_DONE");
                }
            }
            _ => {}
        }
    }

    pub fn finish(&self, status: &str, usage: Option<crate::providers::Usage>) {
        if let Some(u) = usage {
            self.append_line(&format!(
                "END status={status} input_tokens={} output_tokens={}",
                u.input_tokens, u.output_tokens
            ));
        } else {
            self.append_line(&format!("END status={status}"));
        }
    }
}
