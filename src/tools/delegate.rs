//! Tool `delegate` (Fase 6): tugaskan 1-5 penjelajahan INDEPENDEN ke
//! subagent baca-saja yang berjalan PARALEL (dibatasi semaphore).
//!
//! Rekursi mustahil secara konstruksi: registry anak (dibangun di
//! tools::read_only_registry) tidak memuat `delegate` maupun `update_plan`.
//! Hasil digabung dengan urutan SESUAI urutan input, bukan urutan selesai;
//! kegagalan satu anak tidak menggagalkan yang lain.

use super::delegation_log::DelegationLiveLog;
use super::{schema, Ctx, Registry, Tool};
use crate::agent::subagent::{run_subagent_with_log, run_worktree_subagent_with_log};
use crate::config::ShellCfg;
use crate::providers::{Provider, ToolSpec};
use crate::worktree::{apply_worktree_to_main, discard_worktree, is_git_repo};
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use tokio::sync::Semaphore;

pub const MAX_DELEGATE_TASKS: usize = 5;

pub struct Delegate {
    provider: Arc<RwLock<Arc<dyn Provider>>>,
    child_registry: Arc<Registry>,
    max_parallel: usize,
    shell_cfg: ShellCfg,
}

impl Delegate {
    /// Konstruktor publik agar bisa dibangun & dites terpisah dari main.
    /// `child_registry` WAJIB registry baca-saja (tools::read_only_registry).
    pub fn new(
        provider: Arc<dyn Provider>,
        child_registry: Arc<Registry>,
        max_parallel: usize,
    ) -> Self {
        Self::new_shared(Arc::new(RwLock::new(provider)), child_registry, max_parallel)
    }

    /// Konstruktor dengan handle provider bersama agar pergantian `/model` di sesi induk
    /// otomatis ikut memperbarui provider subagent `delegate` (P2.2).
    pub fn new_shared(
        provider: Arc<RwLock<Arc<dyn Provider>>>,
        child_registry: Arc<Registry>,
        max_parallel: usize,
    ) -> Self {
        Self {
            provider,
            child_registry,
            max_parallel: max_parallel.max(1),
            shell_cfg: ShellCfg::default(),
        }
    }

    pub fn with_shell_cfg(mut self, shell_cfg: ShellCfg) -> Self {
        self.shell_cfg = shell_cfg;
        self
    }
}

fn short_prompt(p: &str) -> String {
    let first = p.lines().next().unwrap_or("").trim();
    let mut out: String = first.chars().take(80).collect();
    if first.chars().count() > 80 {
        out.push('…');
    }
    out
}

#[async_trait]
impl Tool for Delegate {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "delegate".into(),
            description: "Tugaskan 1-5 tugas paralel ke subagent. Default mode='read' (baca-saja). Mode='work' menjalankan pekerja di Git worktree terisolasi (boleh write/edit/run_shell), mengembalikan diff lengkap, dan baru menerapkan ke pohon utama sesudah persetujuan user."
                .into(),
            parameters: schema(
                json!({
                    "mode": {
                        "type": "string",
                        "enum": ["read", "work"],
                        "description": "'read' (default, baca-saja) atau 'work' (pekerja di Git worktree terisolasi + diff + approval)"
                    },
                    "tasks": {"type": "array", "minItems": 1, "maxItems": 5, "items": {
                        "type": "object",
                        "properties": {
                            "prompt": {"type": "string"},
                            "context": {"type": "string"},
                            "dir": {"type": "string"}
                        },
                        "required": ["prompt"]
                    }}
                }),
                &["tasks"],
            ),
        }
    }

    async fn run(&self, args: Value, ctx: &Ctx) -> Result<String> {
        let mode = args
            .get("mode")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "read".to_string());
        if mode != "read" && mode != "work" {
            return Err(anyhow!(
                "mode '{mode}' tidak dikenal — gunakan 'read' (baca-saja) atau 'work' (worktree terisolasi)"
            ));
        }

        let arr = args
            .get("tasks")
            .and_then(|v| v.as_array())
            .ok_or_else(|| anyhow!("argumen 'tasks' wajib berupa array"))?;
        if arr.is_empty() {
            return Err(anyhow!("tasks kosong — beri 1 sampai {MAX_DELEGATE_TASKS} tugas"));
        }
        if arr.len() > MAX_DELEGATE_TASKS {
            return Err(anyhow!(
                "terlalu banyak tugas: {} (maks {MAX_DELEGATE_TASKS} per delegate)",
                arr.len()
            ));
        }
        struct TaskSpec {
            prompt: String,
            cwd_override: Option<PathBuf>,
        }
        let mut specs: Vec<TaskSpec> = Vec::with_capacity(arr.len());
        for (i, t) in arr.iter().enumerate() {
            let mut p = t
                .get("prompt")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow!("tasks[{i}].prompt wajib string non-kosong"))?;
            if let Some(extra_ctx) = t
                .get("context")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                p = format!("{p}\n\nKonteks tambahan:\n{extra_ctx}");
            }
            let cwd_override = match t
                .get("dir")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(d) => {
                    let resolved = ctx.resolve_path(std::path::Path::new(d))?;
                    if !resolved.is_dir() {
                        return Err(anyhow!(
                            "tasks[{i}].dir '{}' bukan direktori valid",
                            resolved.display()
                        ));
                    }
                    Some(resolved)
                }
                None => None,
            };
            specs.push(TaskSpec {
                prompt: p,
                cwd_override,
            });
        }

        let delegation_id = format!("dlg-{}", &uuid::Uuid::new_v4().to_string()[..8]);
        let total_tasks = specs.len();
        let active_provider = self
            .provider
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        if let Some(tx) = &ctx.ui_tx {
            let _ = tx.try_send(crate::agent::ui::UiEvent::Info(format!(
                "✦ [subagent] menjalankan {total_tasks} tugas paralel (mode={mode}, maks konkuren={})",
                self.max_parallel
            )));
        }

        if mode == "work" {
            ctx.sandbox.check_write_allowed("delegate_work", "worktree")?;
            if !is_git_repo(&ctx.cwd) {
                return Err(anyhow!(
                    "delegate mode='work' ditolak: folder '{}' bukan repositori Git — pekerja terisolasi membutuhkan Git worktree. Gunakan mode='read' untuk penjelajahan paralel di folder non-Git.",
                    ctx.cwd.display()
                ));
            }
            let semaphore = Arc::new(Semaphore::new(self.max_parallel));
            let mut futs = Vec::new();
            let mut log_paths: Vec<PathBuf> = Vec::with_capacity(total_tasks);
            for (idx, spec) in specs.iter().enumerate() {
                let provider = active_provider.clone();
                let ctx_c = ctx.clone();
                let shell_c = self.shell_cfg.clone();
                let sem = semaphore.clone();
                let prompt = spec.prompt.clone();
                let live_log =
                    DelegationLiveLog::open(&delegation_id, idx + 1, total_tasks, "work", &prompt);
                log_paths.push(live_log.path().to_path_buf());
                futs.push(async move {
                    let _permit = sem.acquire_owned().await.expect("semaphore delegate work");
                    run_worktree_subagent_with_log(
                        &provider,
                        &ctx_c,
                        &shell_c,
                        &prompt,
                        Some(live_log),
                    )
                    .await
                });
            }
            let results = futures::future::join_all(futs).await;

            let mut out = String::new();
            for (i, ((spec, log_path), res)) in specs
                .iter()
                .zip(log_paths.iter())
                .zip(results)
                .enumerate()
            {
                if i > 0 {
                    out.push_str("\n\n");
                }
                match res {
                    Ok(worker) => {
                        let usage_note = if let Some(u) = worker.usage {
                            if let (Some(store), Some(sid)) = (&ctx.store, &ctx.session_id) {
                                let _ = store.record_usage_full(
                                    sid,
                                    active_provider.model_name(),
                                    u,
                                    "delegate_work",
                                );
                            }
                            format!(" (token: in={}, out={})", u.input_tokens, u.output_tokens)
                        } else {
                            String::new()
                        };
                        let has_changes = !worker.preview.changed_files.is_empty()
                            || !worker.preview.deleted_files.is_empty();
                        let diff_block = if worker.preview.diff_text.trim().is_empty() {
                            "(tidak ada perubahan file di worktree)".to_string()
                        } else {
                            worker.preview.diff_text.clone()
                        };
                        let apply_status = if !has_changes {
                            let _ = discard_worktree(&ctx.cwd, &worker.worktree_id);
                            "Tidak ada perubahan file untuk diterapkan.".to_string()
                        } else if !worker.preview.user_dirty_conflicts.is_empty() {
                            let _ = discard_worktree(&ctx.cwd, &worker.worktree_id);
                            format!(
                                "TIDAK diterapkan: bentrok dengan file yang sedang dimodifikasi di workspace utama ({}).",
                                worker.preview.user_dirty_conflicts.join(", ")
                            )
                        } else {
                            let title = format!(
                                "delegate_work apply {} ({} ubah, {} hapus)",
                                worker.worktree_id,
                                worker.preview.changed_files.len(),
                                worker.preview.deleted_files.len()
                            );
                            if ctx.approver.ask(&title, &diff_block).await {
                                match apply_worktree_to_main(
                                    &ctx.cwd,
                                    &worker.worktree_id,
                                    &ctx.undo_stack,
                                ) {
                                    Ok(rep) => {
                                        let _ = discard_worktree(&ctx.cwd, &worker.worktree_id);
                                        format!(
                                            "DISETUJUI & DITERAPKAN ke workspace utama (checkpoint #{}, {} file diubah, {} dihapus).",
                                            rep.checkpoint_id,
                                            rep.applied_files.len(),
                                            rep.deleted_files.len()
                                        )
                                    }
                                    Err(e) => {
                                        let _ = discard_worktree(&ctx.cwd, &worker.worktree_id);
                                        format!("GAGAL diterapkan ke workspace utama: {e}")
                                    }
                                }
                            } else {
                                let _ = discard_worktree(&ctx.cwd, &worker.worktree_id);
                                "DITOLAK user — perubahan TIDAK diterapkan ke workspace utama (worktree dibersihkan)."
                                    .to_string()
                            }
                        };
                        out.push_str(&format!(
                            "### Pekerja {} [worktree {}]{usage_note}: {}\nLog live: {}\nRingkasan:\n{}\n\nStatus penerapan: {}\n\nDiff:\n```diff\n{}\n```",
                            i + 1,
                            worker.worktree_id,
                            short_prompt(&spec.prompt),
                            log_path.display(),
                            if worker.summary.trim().is_empty() {
                                "(selesai tanpa ringkasan teks)"
                            } else {
                                worker.summary.trim()
                            },
                            apply_status,
                            diff_block
                        ));
                    }
                    Err(e) => {
                        out.push_str(&format!(
                            "### Pekerja {}: {}\nLog live: {}\nERROR: subagent pekerja gagal: {e}",
                            i + 1,
                            short_prompt(&spec.prompt),
                            log_path.display()
                        ));
                    }
                }
            }
            return Ok(out);
        }

        let semaphore = Arc::new(Semaphore::new(self.max_parallel));
        let mut futs = Vec::new();
        let mut log_paths: Vec<PathBuf> = Vec::with_capacity(total_tasks);
        for (idx, spec) in specs.iter().enumerate() {
            let provider = active_provider.clone();
            let registry = self.child_registry.clone();
            let ctx = ctx.clone();
            let sem = semaphore.clone();
            let prompt = spec.prompt.clone();
            let cwd_override = spec.cwd_override.clone();
            let live_log =
                DelegationLiveLog::open(&delegation_id, idx + 1, total_tasks, "read", &prompt);
            log_paths.push(live_log.path().to_path_buf());
            futs.push(async move {
                // Permit ditahan selama anak berjalan; join_all tetap
                // menjadwalkan semua, semaphore yang membatasi paralelnya.
                let _permit = sem.acquire_owned().await.expect("semaphore delegate");
                run_subagent_with_log(
                    &provider,
                    &registry,
                    &ctx,
                    &prompt,
                    cwd_override,
                    Some(live_log),
                )
                .await
            });
        }
        // join_all mempertahankan urutan input pada hasil.
        let results = futures::future::join_all(futs).await;

        let mut out = String::new();
        for (i, ((spec, log_path), res)) in specs
            .iter()
            .zip(log_paths.iter())
            .zip(results)
            .enumerate()
        {
            if i > 0 {
                out.push_str("\n\n");
            }
            let (usage_note, body) = match res {
                Ok((text, usage)) => {
                    // Agregasi usage anak ke sesi induk (SQLite `usage`, kind='delegate' agar terukur per anak!).
                    let u_note = if let Some(u) = usage {
                        if let (Some(store), Some(sid)) = (&ctx.store, &ctx.session_id) {
                            let _ = store.record_usage_full(
                                sid,
                                active_provider.model_name(),
                                u,
                                "delegate",
                            );
                        }
                        format!(" (token: in={}, out={})", u.input_tokens, u.output_tokens)
                    } else {
                        String::new()
                    };
                    let body_txt = if text.trim().is_empty() {
                        "(subagent selesai tanpa teks jawaban)".to_string()
                    } else {
                        text
                    };
                    (u_note, body_txt)
                }
                Err(e) => (String::new(), format!("ERROR: subagent gagal: {e}")),
            };
            out.push_str(&format!(
                "### Tugas {}{usage_note}: {}\nLog live: {}\n{}",
                i + 1,
                short_prompt(&spec.prompt),
                log_path.display(),
                body
            ));
        }
        Ok(out)
    }
}
