//! Persistent Shell Session (`shell_session_open`, `shell_session_exec`,
//! `shell_session_list`, `shell_session_close`, v0.5.52).
//!
//! Mempertahankan state shell antar pemanggilan (`cwd`, `export` variabel lingkungan,
//! virtual environment `venv`/`conda`, fungsi/alias shell) tanpa bergantung pada crate PTY berat.
//! Seluruh sesi dilindungi sandbox (`check_write_allowed`, `is_forbidden_command`, `safe_path`),
//! approval interaktif, redaksi rahasia, batas kapasitas sesi aktif (maks 6), serta pembersihan
//! otomatis proses anak pada `Drop`.

use super::{schema, str_arg, Ctx, Tool};
use crate::providers::ToolSpec;
use crate::security::{is_forbidden_command, redact_secrets, resolve_in_sandbox};
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, Mutex};

const MAX_PERSISTENT_SESSIONS: usize = 6;
const MAX_EXEC_OUTPUT_BYTES: usize = 128 * 1024;
const DEFAULT_EXEC_TIMEOUT_SECS: u64 = 30;
const MAX_EXEC_TIMEOUT_SECS: u64 = 300;

struct PersistentShell {
    name: String,
    initial_cwd: PathBuf,
    shell_program: String,
    started_at: Instant,
    commands_run: usize,
    stdin: ChildStdin,
    lines_rx: mpsc::UnboundedReceiver<String>,
    child: Child,
}

impl PersistentShell {
    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn kill_now(&mut self) {
        let _ = self.child.start_kill();
    }
}

impl Drop for PersistentShell {
    fn drop(&mut self) {
        self.kill_now();
    }
}

/// Snapshot baca-saja dari satu sesi shell persisten.
#[derive(Debug, Clone)]
pub struct ShellSessionInfo {
    pub name: String,
    pub cwd: String,
    pub shell: String,
    pub alive: bool,
    pub commands_run: usize,
    pub age_secs: u64,
}

/// Manajer sesi shell persisten bersama per `Ctx` (v0.5.52).
#[derive(Default)]
pub struct ShellSessionManager {
    sessions: Mutex<HashMap<String, Arc<Mutex<PersistentShell>>>>,
}

impl ShellSessionManager {
    pub fn new() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
        }
    }

    fn validate_session_name(raw: &str) -> Result<String> {
        let clean = raw.trim();
        if clean.is_empty() || clean.len() > 40 {
            return Err(anyhow!(
                "nama sesi shell harus 1..=40 karakter (huruf, angka, '-', '_')"
            ));
        }
        if !clean
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(anyhow!(
                "nama sesi shell '{clean}' tidak valid (hanya a-z, A-Z, 0-9, '-', '_')"
            ));
        }
        Ok(clean.to_string())
    }

    fn spawn_shell_process(cwd: &PathBuf, scrub_env: bool) -> Result<(String, Child)> {
        #[cfg(windows)]
        let (prog, args): (&str, &[&str]) = (
            "powershell",
            &["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", "-"],
        );
        #[cfg(not(windows))]
        let (prog, args): (&str, &[&str]) = if std::path::Path::new("/bin/bash").is_file() {
            ("/bin/bash", &["--noprofile", "--norc"])
        } else {
            ("/bin/sh", &[])
        };

        let mut cmd = Command::new(prog);
        cmd.args(args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        if scrub_env {
            cmd.env_clear();
            for key in [
                "PATH",
                "HOME",
                "USER",
                "LOGNAME",
                "SHELL",
                "TERM",
                "LANG",
                "LC_ALL",
                "TMPDIR",
                "TEMP",
                "TMP",
                "PREFIX",
                "SystemRoot",
                "ComSpec",
                "USERPROFILE",
                "APPDATA",
                "LOCALAPPDATA",
                "PATHEXT",
                "WINDIR",
                "SYSTEMDRIVE",
                "ProgramFiles",
                "ProgramFiles(x86)",
                "PSModulePath",
                "OS",
                "COMPUTERNAME",
            ] {
                if let Ok(val) = std::env::var(key) {
                    cmd.env(key, val);
                }
            }
        }

        let child = cmd
            .spawn()
            .map_err(|e| anyhow!("gagal menjalankan shell persisten '{prog}': {e}"))?;
        Ok((prog.to_string(), child))
    }

    /// Buka sesi shell persisten baru (atau kembalikan info sesi yang sudah hidup dengan nama sama).
    pub async fn open_session(
        &self,
        raw_name: &str,
        cwd: PathBuf,
        scrub_env: bool,
    ) -> Result<(ShellSessionInfo, bool)> {
        let name = Self::validate_session_name(raw_name)?;
        let mut guard = self.sessions.lock().await;

        if let Some(existing) = guard.get(&name).cloned() {
            let mut sh = existing.lock().await;
            if sh.is_alive() {
                let info = ShellSessionInfo {
                    name: sh.name.clone(),
                    cwd: sh.initial_cwd.display().to_string(),
                    shell: sh.shell_program.clone(),
                    alive: true,
                    commands_run: sh.commands_run,
                    age_secs: sh.started_at.elapsed().as_secs(),
                };
                return Ok((info, false));
            }
            drop(sh);
            guard.remove(&name);
        }

        // Bersihkan sesi mati terlebih dahulu sebelum mengecek batas kapasitas.
        let mut dead_names = Vec::new();
        for (k, v) in guard.iter() {
            if let Ok(mut sh) = v.try_lock() {
                if !sh.is_alive() {
                    dead_names.push(k.clone());
                }
            }
        }
        for k in dead_names {
            guard.remove(&k);
        }

        if guard.len() >= MAX_PERSISTENT_SESSIONS {
            return Err(anyhow!(
                "batas maksimum {MAX_PERSISTENT_SESSIONS} sesi shell persisten aktif tercapai — tutup salah satu via `shell_session_close`"
            ));
        }

        let (shell_program, mut child) = Self::spawn_shell_process(&cwd, scrub_env)?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("stdin shell persisten tidak tersedia"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("stdout shell persisten tidak tersedia"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| anyhow!("stderr shell persisten tidak tersedia"))?;

        let (tx, rx) = mpsc::unbounded_channel::<String>();
        let tx_out = tx.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                if tx_out.send(line).is_err() {
                    break;
                }
            }
        });
        tokio::spawn(async move {
            let mut reader = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });

        let handle = PersistentShell {
            name: name.clone(),
            initial_cwd: cwd.clone(),
            shell_program: shell_program.clone(),
            started_at: Instant::now(),
            commands_run: 0,
            stdin,
            lines_rx: rx,
            child,
        };
        let info = ShellSessionInfo {
            name: name.clone(),
            cwd: cwd.display().to_string(),
            shell: shell_program,
            alive: true,
            commands_run: 0,
            age_secs: 0,
        };
        guard.insert(name, Arc::new(Mutex::new(handle)));
        Ok((info, true))
    }

    /// Jalankan satu perintah pada sesi persisten bernama `raw_name` dengan batas waktu `timeout_secs`.
    pub async fn exec_in_session(
        &self,
        raw_name: &str,
        command: &str,
        timeout_secs: u64,
    ) -> Result<(Option<i32>, String)> {
        let name = Self::validate_session_name(raw_name)?;
        let handle = {
            let guard = self.sessions.lock().await;
            guard.get(&name).cloned()
        }
        .ok_or_else(|| {
            anyhow!(
                "sesi shell '{name}' belum dibuka — panggil `shell_session_open` terlebih dahulu"
            )
        })?;

        let mut sh = handle.lock().await;
        if !sh.is_alive() {
            return Err(anyhow!(
                "sesi shell '{name}' sudah berhenti; buka ulang dengan `shell_session_open`"
            ));
        }

        // Kuras sisa baris lama sebelum perintah baru dikirim.
        while sh.lines_rx.try_recv().is_ok() {}

        let sentinel = format!("__SELEN_DONE_{}__", uuid::Uuid::new_v4().simple());
        let sentinel_prefix = format!("{sentinel}:");

        #[cfg(windows)]
        let script = format!(
            "$global:LASTEXITCODE = 0\n{command}\n$__selen_rc = if ($null -ne $LASTEXITCODE -and $LASTEXITCODE -ne 0) {{ $LASTEXITCODE }} elseif ($?) {{ 0 }} else {{ 1 }}\nWrite-Output (\"{sentinel}:\" + $__selen_rc)\n\n"
        );
        #[cfg(not(windows))]
        let script = format!(
            "{command}\n__selen_rc=$?\nprintf '\\n{sentinel}:%d\\n' \"$__selen_rc\"\n"
        );

        sh.stdin
            .write_all(script.as_bytes())
            .await
            .map_err(|e| anyhow!("gagal menulis perintah ke sesi '{name}': {e}"))?;
        sh.stdin
            .flush()
            .await
            .map_err(|e| anyhow!("gagal flush stdin sesi '{name}': {e}"))?;
        sh.commands_run += 1;

        let clamped_timeout = timeout_secs.clamp(1, MAX_EXEC_TIMEOUT_SECS);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(clamped_timeout);
        let mut out_lines: Vec<String> = Vec::new();
        let mut collected_bytes = 0usize;
        let mut truncated = false;
        let mut exit_code: Option<i32> = None;

        loop {
            match tokio::time::timeout_at(deadline, sh.lines_rx.recv()).await {
                Ok(Some(line)) => {
                    if let Some(pos) = line.find(&sentinel_prefix) {
                        let before = &line[..pos];
                        if !before.is_empty() && collected_bytes < MAX_EXEC_OUTPUT_BYTES {
                            out_lines.push(before.to_string());
                        }
                        let code_str = line[pos + sentinel_prefix.len()..].trim();
                        exit_code = code_str.parse::<i32>().ok();
                        break;
                    }
                    if collected_bytes + line.len() + 1 <= MAX_EXEC_OUTPUT_BYTES {
                        collected_bytes += line.len() + 1;
                        out_lines.push(line);
                    } else {
                        truncated = true;
                    }
                }
                Ok(None) => {
                    // Proses shell keluar (mis. user mengetik `exit`).
                    let st = sh.child.try_wait().ok().flatten();
                    exit_code = st.and_then(|s| s.code());
                    break;
                }
                Err(_) => {
                    return Err(anyhow!(
                        "perintah di sesi shell '{name}' melewati timeout {clamped_timeout} detik (sesi tetap hidup atau tutup lewat `shell_session_close`)"
                    ));
                }
            }
        }

        let mut combined = out_lines.join("\n");
        if truncated {
            combined.push_str("\n[output dipotong pada 128 KB]");
        }
        Ok((exit_code, redact_secrets(&combined)))
    }

    pub async fn list_sessions(&self) -> Vec<ShellSessionInfo> {
        let guard = self.sessions.lock().await;
        let mut out = Vec::new();
        for v in guard.values() {
            let mut sh = v.lock().await;
            let alive = sh.is_alive();
            out.push(ShellSessionInfo {
                name: sh.name.clone(),
                cwd: sh.initial_cwd.display().to_string(),
                shell: sh.shell_program.clone(),
                alive,
                commands_run: sh.commands_run,
                age_secs: sh.started_at.elapsed().as_secs(),
            });
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    pub async fn close_session(&self, raw_name: &str) -> Result<usize> {
        let clean = raw_name.trim();
        let mut guard = self.sessions.lock().await;
        if clean.eq_ignore_ascii_case("all") {
            let count = guard.len();
            for (_, v) in guard.drain() {
                let mut sh = v.lock().await;
                sh.kill_now();
            }
            return Ok(count);
        }
        let name = Self::validate_session_name(clean)?;
        if let Some(v) = guard.remove(&name) {
            let mut sh = v.lock().await;
            sh.kill_now();
            Ok(1)
        } else {
            Ok(0)
        }
    }
}

/// Tool `shell_session_open`: buka atau pakai ulang sesi shell persisten bernama.
pub struct ShellSessionOpen;

#[async_trait]
impl Tool for ShellSessionOpen {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "shell_session_open".into(),
            description: "Buka (atau pakai ulang) sesi shell persisten bernama agar `cwd`, variabel env, dan `venv`/`conda` tetap terjaga antar perintah.".into(),
            parameters: schema(
                json!({
                    "name": { "type": "string", "description": "Nama sesi (mis. 'dev', 'py', 'build'; huruf/angka/-/_)" },
                    "cwd": { "type": "string", "description": "Subfolder kerja awal opsional di dalam workspace" }
                }),
                &["name"],
            ),
        }
    }

    fn needs_approval(&self, _args: &Value) -> bool {
        true
    }

    async fn run(&self, args: Value, ctx: &Ctx) -> Result<String> {
        let name = str_arg(&args, "name")
            .ok_or_else(|| anyhow!("argumen 'name' wajib"))?
            .trim()
            .to_string();
        let target_cwd = match str_arg(&args, "cwd").map(str::trim).filter(|s| !s.is_empty()) {
            Some(rel) => resolve_in_sandbox(&ctx.cwd, std::path::Path::new(rel))?,
            None => ctx.cwd.clone(),
        };
        if !target_cwd.is_dir() {
            return Err(anyhow!(
                "folder kerja tidak ditemukan: {}",
                target_cwd.display()
            ));
        }
        ctx.sandbox
            .check_write_allowed("shell_session_open", &target_cwd.display().to_string())?;
        if !ctx
            .approver
            .ask(
                &format!("shell_session_open: {name}"),
                &format!("cwd: {}", target_cwd.display()),
            )
            .await
        {
            return Ok(format!(
                "Ditolak user — sesi shell '{name}' TIDAK dibuka."
            ));
        }

        let (info, created) = ctx
            .shell_sessions
            .open_session(&name, target_cwd, ctx.sandbox.scrub_env_enabled())
            .await?;
        let verb = if created {
            "dibuka"
        } else {
            "sudah aktif (dipakai ulang)"
        };
        Ok(format!(
            "Sesi shell persisten '{}' {verb} (shell: {}, cwd awal: {}). Gunakan `shell_session_exec` untuk menjalankan perintah.",
            info.name, info.shell, info.cwd
        ))
    }
}

/// Tool `shell_session_exec`: jalankan perintah pada sesi shell persisten dengan state terjaga.
pub struct ShellSessionExec;

#[async_trait]
impl Tool for ShellSessionExec {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "shell_session_exec".into(),
            description: "Jalankan perintah di dalam sesi shell persisten yang sudah dibuka (`cwd`, `export`, dan `venv` bertahan antar panggilan).".into(),
            parameters: schema(
                json!({
                    "name": { "type": "string", "description": "Nama sesi shell persisten" },
                    "command": { "type": "string", "description": "Perintah shell yang dijalankan di dalam sesi" },
                    "timeout_secs": { "type": "integer", "description": "Batas waktu detik opsional (default 30, maks 300)" }
                }),
                &["name", "command"],
            ),
        }
    }

    fn needs_approval(&self, _args: &Value) -> bool {
        true
    }

    async fn run(&self, args: Value, ctx: &Ctx) -> Result<String> {
        let name = str_arg(&args, "name")
            .ok_or_else(|| anyhow!("argumen 'name' wajib"))?
            .trim()
            .to_string();
        let command = str_arg(&args, "command")
            .ok_or_else(|| anyhow!("argumen 'command' wajib"))?
            .trim()
            .to_string();
        if command.is_empty() {
            return Err(anyhow!("perintah kosong"));
        }
        if is_forbidden_command(&command) {
            return Err(anyhow!(
                "perintah ditolak demi keamanan (pola terlarang): {command}"
            ));
        }
        ctx.sandbox
            .check_write_allowed("shell_session_exec", &command)?;
        if !ctx
            .approver
            .ask(&format!("shell_session_exec[{name}]: {command}"), "")
            .await
        {
            return Ok(format!(
                "Ditolak user — perintah di sesi '{name}' TIDAK dijalankan."
            ));
        }

        let timeout_secs = args
            .get("timeout_secs")
            .and_then(|v| v.as_u64())
            .unwrap_or(DEFAULT_EXEC_TIMEOUT_SECS);
        let (code, output) = ctx
            .shell_sessions
            .exec_in_session(&name, &command, timeout_secs)
            .await?;
        Ok(format!(
            "[sesi:{name}] exit code: {}\n{output}",
            code.map(|c| c.to_string()).unwrap_or_else(|| "?".into())
        ))
    }
}

/// Tool `shell_session_list`: lihat daftar sesi shell persisten aktif.
pub struct ShellSessionList;

#[async_trait]
impl Tool for ShellSessionList {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "shell_session_list".into(),
            description: "Daftar seluruh sesi shell persisten aktif beserta status, shell, dan jumlah perintah.".into(),
            parameters: schema(json!({}), &[]),
        }
    }

    async fn run(&self, _args: Value, ctx: &Ctx) -> Result<String> {
        let list = ctx.shell_sessions.list_sessions().await;
        if list.is_empty() {
            return Ok("Tidak ada sesi shell persisten aktif.".into());
        }
        let mut out = String::from("Sesi shell persisten:\n");
        for s in list {
            let st = if s.alive { "alive" } else { "exited" };
            out.push_str(&format!(
                "- {} [{}] · shell={} · cmds={} · age={}s · cwd={}\n",
                s.name, st, s.shell, s.commands_run, s.age_secs, s.cwd
            ));
        }
        Ok(out.trim_end().to_string())
    }
}

/// Tool `shell_session_close`: tutup satu atau semua sesi shell persisten.
pub struct ShellSessionClose;

#[async_trait]
impl Tool for ShellSessionClose {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "shell_session_close".into(),
            description: "Tutup & hentikan sesi shell persisten berdasarkan nama (atau 'all' untuk menutup semua).".into(),
            parameters: schema(
                json!({
                    "name": { "type": "string", "description": "Nama sesi atau 'all'" }
                }),
                &["name"],
            ),
        }
    }

    async fn run(&self, args: Value, ctx: &Ctx) -> Result<String> {
        let name = str_arg(&args, "name")
            .ok_or_else(|| anyhow!("argumen 'name' wajib"))?
            .trim()
            .to_string();
        let closed = ctx.shell_sessions.close_session(&name).await?;
        if closed == 0 {
            Ok(format!("Sesi shell '{name}' tidak ditemukan atau sudah tutup."))
        } else {
            Ok(format!("Menutup {closed} sesi shell persisten ('{name}')."))
        }
    }
}
