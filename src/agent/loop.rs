use crate::providers::{Block, Message, Provider, Role, StreamEvent, Usage};
use crate::security::redact_secrets;
use crate::tools::{Ctx, Registry};
use anyhow::Result;
use std::io::Write;
use std::sync::Arc;
use tokio::sync::mpsc;

use super::context::{
    analyze_token_breakdown, annotate_stale_reads_in_snapshot, auto_outline, build_folder_map,
    build_resume_snapshot_with_read_status, build_resume_system_prompt, build_system_prompt,
    cache_aware_proactive_min_reclaim, cap_dynamic_injection, compact_messages_structured,
    compaction_threshold_tokens_for_model, estimate_tokens, expand_at_mentions,
    proactive_prune_context_with_archive, proactive_prune_context_with_archive_protecting_turn,
    proactive_prune_pressure_threshold, prune_oversized_pending_tool_batch_with_archive,
    reanchor_current_turn_user_idx, session_archive_dir, should_use_lean_resume,
    spillover_if_needed, spillover_with_preview, strip_old_images_cache_stable,
    RuntimeContextProjection, RuntimeContextSection, SkillCatalogProjection,
    DEFAULT_COMPACTION_THRESHOLD_PERCENT,
};
use crate::tool_display::{
    build_template_closing_summary_with_status, format_tool_event_from_preview,
    prepare_tool_preview, short_error_reason, ToolActionEvent,
};
use super::corrector::{
    can_run_tool_batch_in_parallel, detect_tooling_config_error_hint,
    is_dedup_passed_verify_output, is_vendor_or_dependency_path, is_verification_shell_cmd,
    LoopGuard, ToolDedupCache, VerificationTracker,
};
use super::plan::{is_read_only, TurnMode, PLAN_NOTE};
use super::ui::UiEvent;

/// Simpan 1 pesan ke store sesi bila persistensi aktif (Fase 3).
/// Urutan penting: pesan ToolResult yang sampai ke titik simpan ini sudah
/// melewati redact_secrets di bawah, jadi yang tersimpan di DB adalah versi
/// teredaksi — tidak ada rahasia mentah / API key di DB.
/// Deteksi apakah pesan `Role::User` baru identik dengan pesan `Role::User` terakhir yang
/// belum sempat dibalas assistant (terjadi saat giliran sebelumnya di-cancel/interupsi lalu
/// pengguna mengirim ulang prompt yang sama, seperti `#2292`/`#2293` pada sesi KasKu, v0.5.64).
pub fn is_duplicate_unanswered_user_msg(
    prev: &Message,
    incoming: &Message,
    raw_prompt: &str,
) -> bool {
    if prev.role != Role::User || incoming.role != Role::User {
        return false;
    }
    let raw = raw_prompt.trim();
    if raw.is_empty() {
        return false;
    }
    let img_count = |m: &Message| {
        m.content
            .iter()
            .filter(|b| matches!(b, Block::Image { .. }))
            .count()
    };
    if img_count(prev) != img_count(incoming) {
        return false;
    }
    let p_txt = prev.plain_text();
    let p_trim = p_txt.trim();
    let i_txt = incoming.plain_text();
    let i_trim = i_txt.trim();
    if p_trim == i_trim {
        return true;
    }
    let matches_base = |full: &str| -> bool {
        if let Some(rest) = full.strip_prefix(raw) {
            let r = rest.trim_start();
            r.is_empty() || r.starts_with("[Konteks relevan otomatis")
        } else {
            false
        }
    };
    matches_base(p_trim) && matches_base(i_trim)
}

fn persist_message(ctx: &Ctx, msg: &Message) {
    if let (Some(store), Some(sid)) = (&ctx.store, &ctx.session_id) {
        if let Err(e) = store.save_message(sid, msg) {
            eprintln!("[selen] gagal menyimpan pesan sesi: {e}");
        }
    }
}

fn persist_usage_kind(ctx: &Ctx, model: &str, usage: Option<Usage>, kind: &str) {
    if let (Some(store), Some(sid), Some(u)) = (&ctx.store, &ctx.session_id, usage) {
        if let Err(e) = store.record_usage_full(sid, model, u, kind) {
            eprintln!("[selen] gagal mencatat usage: {e}");
        }
    }
}

/// Jalankan 1 giliran (mode polos Fase 0-3): token dicetak langsung ke
/// stdout, aktivitas tool ke stderr. Perilaku TIDAK berubah dari sebelumnya.
pub async fn run_turn(
    provider: Arc<dyn Provider>,
    registry: &Registry,
    ctx: &Ctx,
    messages: &mut Vec<Message>,
    user_prompt: &str,
    max_steps: usize,
) -> Result<String> {
    Ok(run_turn_inner(
        provider,
        registry,
        ctx,
        messages,
        user_prompt,
        max_steps,
        None,
        TurnMode::Execute,
    )
    .await?
    .0)
}

/// Jalankan 1 giliran dengan mode eksplisit (Fase 6: plan mode).
pub async fn run_turn_mode(
    provider: Arc<dyn Provider>,
    registry: &Registry,
    ctx: &Ctx,
    messages: &mut Vec<Message>,
    user_prompt: &str,
    max_steps: usize,
    mode: TurnMode,
) -> Result<String> {
    Ok(run_turn_inner(provider, registry, ctx, messages, user_prompt, max_steps, None, mode)
        .await?
        .0)
}

/// Jalankan 1 giliran (mode TUI Fase 4): semua keluaran dikirim sebagai
/// UiEvent lewat `ui` — stdout/stderr tidak disentuh sama sekali.
pub async fn run_turn_ui(
    provider: Arc<dyn Provider>,
    registry: &Registry,
    ctx: &Ctx,
    messages: &mut Vec<Message>,
    user_prompt: &str,
    max_steps: usize,
    ui: mpsc::Sender<UiEvent>,
) -> Result<String> {
    Ok(run_turn_inner(
        provider,
        registry,
        ctx,
        messages,
        user_prompt,
        max_steps,
        Some(ui),
        TurnMode::Execute,
    )
    .await?
    .0)
}

/// Varian TUI dengan mode eksplisit (Fase 6: plan mode di TUI).
pub async fn run_turn_ui_mode(
    provider: Arc<dyn Provider>,
    registry: &Registry,
    ctx: &Ctx,
    messages: &mut Vec<Message>,
    user_prompt: &str,
    max_steps: usize,
    ui: mpsc::Sender<UiEvent>,
    mode: TurnMode,
) -> Result<String> {
    Ok(run_turn_inner(provider, registry, ctx, messages, user_prompt, max_steps, Some(ui), mode)
        .await?
        .0)
}

/// Jalankan 1 giliran TANPA mencetak apa pun ke terminal (UiEvent dibuang)
/// dan kembalikan juga usage giliran. Dipakai subagent (Fase 6): banyak
/// anak berjalan paralel — keluaran mereka tidak boleh mengacak stdout.
pub async fn run_turn_counted(
    provider: Arc<dyn Provider>,
    registry: &Registry,
    ctx: &Ctx,
    messages: &mut Vec<Message>,
    user_prompt: &str,
    max_steps: usize,
) -> Result<(String, Option<Usage>)> {
    let (tx, rx) = mpsc::channel::<UiEvent>(256);
    drop(rx); // semua send di loop gagal diam-diam (diabaikan dengan let _)
    run_turn_counted_with_ui(provider, registry, ctx, messages, user_prompt, max_steps, tx).await
}

/// Varian `run_turn_counted` yang meneruskan seluruh `UiEvent` anak ke pemantau live log
/// subagent (v0.5.37 — Masalah 6 & 3, acuan Hermes `tools/delegation_live_log.py`).
pub async fn run_turn_counted_with_ui(
    provider: Arc<dyn Provider>,
    registry: &Registry,
    ctx: &Ctx,
    messages: &mut Vec<Message>,
    user_prompt: &str,
    max_steps: usize,
    ui: mpsc::Sender<UiEvent>,
) -> Result<(String, Option<Usage>)> {
    run_turn_inner(
        provider,
        registry,
        ctx,
        messages,
        user_prompt,
        max_steps,
        Some(ui),
        TurnMode::Execute,
    )
    .await
}

/// Penanda info/log untuk retry otomatis saat model mengembalikan langkah kosong (v0.5.34 / v0.5.37).
pub const EMPTY_REPLY_RETRY_NOTE_PREFIX: &str = "✦ Respons model kosong";

/// Batas retry berjenjang bawaan untuk langkah model kosong nol-konten (v0.5.37 — acuan Hermes `DEFAULT_EMPTY_RETRY_BUDGET = 3`).
pub const MAX_EMPTY_REPLY_RETRIES: usize = 3;

/// Penanda baku penutupan checkpoint aman menjelang batas waktu giliran (v0.5.37 — Masalah 1; BUKAN max_steps).
pub const TURN_CHECKPOINT_HEADER: &str = "[CHECKPOINT GILIRAN]";

/// Deteksi penyelesaian kosong murni nol-konten (tanpa teks, tanpa panggilan tool, dan bukan
/// generasi terpotong `finish_reason=length`/`max_tokens`) yang layak dicoba ulang (v0.5.34 / v0.5.37).
pub fn is_empty_zero_content_reply(reply: &crate::providers::AssistantReply) -> bool {
    reply.tool_calls.is_empty()
        && reply.text.trim().is_empty()
        && !is_output_length_truncated(reply.finish_reason.as_deref())
}

/// Deteksi apakah pesan pengguna murni menanyakan status/progres pekerjaan yang sedang atau telah
/// berjalan (v0.5.37 — Masalah 3b, disiplin melapor-dulu).
/// Mengembalikan `false` bila pesan juga mengandung perintah aksi eksplisit (mis. "sampai mana? lanjutkan ya").
pub fn is_status_only_query(prompt: &str) -> bool {
    let norm = normalize_ws_ascii_lower(prompt);
    if norm.is_empty() || norm.chars().count() > 220 {
        return false;
    }
    // Bila ada verba aksi/lanjutan eksplisit, ini BUKAN sekadar tanya status.
    const ACTION_OVERRIDES: &[&str] = &[
        "lanjutkan",
        "lanjutin",
        "teruskan",
        "kerjakan",
        "selesaikan",
        "perbaiki",
        "benerin",
        "betulkan",
        "buat ",
        "buatkan ",
        "tulis ",
        "ubah ",
        "edit ",
        "hapus ",
        "jalankan",
        "mulai ",
        "commit",
        "deploy",
        "install",
        "pasang ",
        "fix ",
        "continue",
        "proceed",
        "implement",
        "build ",
        "run ",
        "restart",
        "ulangi",
        "retry",
    ];
    if ACTION_OVERRIDES.iter().any(|kw| norm.contains(kw)) {
        return false;
    }
    const STATUS_PHRASES: &[&str] = &[
        "sampai mana",
        "sampe mana",
        "udah selesai belum",
        "sudah selesai belum",
        "udah belum",
        "sudah belum",
        "udah kelar belum",
        "sudah kelar belum",
        "gimana progres",
        "bagaimana progres",
        "progresnya",
        "progressnya",
        "progress nya",
        "statusnya",
        "status nya",
        "cek status",
        "cek lagi status",
        "lagi ngapain",
        "masih jalan",
        "masih proses",
        "udah beres belum",
        "sudah beres belum",
        "sudah sampai mana",
        "udah sampai mana",
        "where are we",
        "how far along",
        "are you done",
        "is it done",
        "status update",
        "any update",
    ];
    STATUS_PHRASES.iter().any(|p| norm.contains(p))
}

/// Tool yang diblokir pada giliran pertanyaan status murni (disiplin melapor-dulu, Masalah 3b).
pub fn is_status_query_blocked_tool(name: &str) -> bool {
    matches!(
        name,
        "edit_file"
            | "write_file"
            | "run_shell"
            | "bg_start"
            | "git_commit"
            | "lsp_rename"
            | "delegate"
            | "orchestrate"
            | "manage_cron"
            | "browser_exec"
    )
}

/// Deteksi deterministik apakah prompt merupakan pekerjaan besar / multi-tahap yang wajib dipecah
/// menjadi todo terlihat (`update_plan`) dan ditutup per tahap (v0.5.37 — Masalah 2).
/// Mengembalikan `false` pada tugas singkat, tanya-jawab, edit 1 file, serta skenario regresi A+B & Resume E.
pub fn is_large_multistage_task(prompt: &str) -> bool {
    let trimmed = prompt.trim();
    if trimmed.is_empty() || is_status_only_query(trimmed) {
        return false;
    }
    let norm = normalize_ws_ascii_lower(trimmed);
    let char_len = trimmed.chars().count();

    // Hitung butir bernomor/bullet pada prompt (mis. `1. ...`, `- ...`, `Tahap 1`, `Fase 1`).
    let bullet_lines = trimmed
        .lines()
        .filter(|line| {
            let l = line.trim_start();
            l.starts_with("- ")
                || l.starts_with("* ")
                || (l.len() >= 3
                    && l.as_bytes()[0].is_ascii_digit()
                    && (l.as_bytes()[1] == b'.' || l.as_bytes()[1] == b')'))
        })
        .count();
    if bullet_lines >= 3 && char_len >= 120 {
        return true;
    }

    let explicit_phase_cues = [
        "tahap 1",
        "fase ",
        "phase ",
        "milestone",
        "roadmap",
        "bertahap",
        "per tahap",
        "end-to-end",
        "end to end",
        "dari nol",
        "from scratch",
    ]
    .iter()
    .any(|kw| norm.contains(kw));
    if explicit_phase_cues && char_len >= 120 {
        return true;
    }

    if char_len >= 260 && prompt_requests_file_change(trimmed) {
        let multi_scope_cues = [
            "web ui",
            "frontend",
            "backend",
            "dashboard",
            "halaman",
            "endpoint",
            "modul",
            "komponen",
            "arsitektur",
            "refactor",
            "migrasi",
            "seluruh",
            "semua ",
            "beberapa ",
            "bangun ",
            "aplikasi",
            "sistem ",
        ]
        .iter()
        .filter(|kw| norm.contains(**kw))
        .count();
        if multi_scope_cues >= 2 {
            return true;
        }
    }
    false
}

/// Format daftar langkah `update_plan` yang masih aktif untuk injeksi konteks lintas langkah /
/// pasca-kompresi (v0.5.37 — Masalah 2, diadaptasi dari Hermes `tools/todo_tool.py::format_for_injection`).
/// Mengembalikan `None` bila kosong atau seluruh langkah sudah `done`.
pub fn format_active_plan_for_injection(
    steps: &[crate::tools::plan::PlanStep],
) -> Option<String> {
    if steps.is_empty() || steps.iter().all(|s| s.status == "done") {
        return None;
    }
    let done = steps.iter().filter(|s| s.status == "done").count();
    let mut lines = vec![format!("Progres rencana: {done}/{} tahap selesai", steps.len())];
    for (idx, s) in steps.iter().enumerate() {
        let mark = match s.status.as_str() {
            "done" => "[x]",
            "in_progress" => "[>]",
            _ => "[ ]",
        };
        lines.push(format!("{}. {mark} {} ({})", idx + 1, s.text, s.status));
    }
    Some(lines.join("\n"))
}

/// Hidrasi daftar todo/rencana aktif (`PlanStep`) dari riwayat `messages` sesi (diadaptasi dari
/// Hermes `TodoStore` / `tools/todo_tool.py`, v0.5.59) dengan menelusuri panggilan `update_plan`
/// terbaru secara mundur. Mengembalikan vektor kosong bila belum ada rencana di riwayat.
pub fn hydrate_plan_state_from_messages(
    messages: &[Message],
) -> Vec<crate::tools::plan::PlanStep> {
    for msg in messages.iter().rev() {
        if msg.role != Role::Assistant {
            continue;
        }
        for blk in msg.content.iter().rev() {
            if let Block::ToolUse { name, args, .. } = blk {
                if name == "update_plan" || name == "todo" {
                    if let Ok(steps) = crate::tools::plan::parse_plan_steps_from_value(args) {
                        if !steps.is_empty() {
                            return steps;
                        }
                    }
                }
            }
        }
    }
    Vec::new()
}

/// Deteksi deterministik apakah prompt adalah perintah lanjutan singkat ("Lanjutkan", "Kerjakan",
/// "Teruskan", "Continue", "Resume", dll.) pada sesi yang sudah memiliki riwayat pekerjaan (v0.5.59).
pub fn is_continuation_prompt(prompt: &str) -> bool {
    let trimmed = prompt.trim();
    if trimmed.is_empty() || is_status_only_query(trimmed) {
        return false;
    }
    let norm = normalize_ws_ascii_lower(trimmed);
    let clean = norm
        .trim_end_matches(|c: char| matches!(c, '!' | '.' | ',' | '?' | '…' | '~'))
        .trim();
    if clean.is_empty() {
        return false;
    }
    let char_len = clean.chars().count();
    const LEAD_PREFIXES: &[&str] = &[
        "lanjutkan ",
        "lanjutin ",
        "lanjut ",
        "teruskan ",
        "terusin ",
        "sambungkan ",
        "sambung ",
        "continue ",
        "resume ",
        "proceed ",
    ];
    if char_len <= 180 && LEAD_PREFIXES.iter().any(|p| clean.starts_with(p)) {
        return true;
    }
    if char_len > 100 {
        return false;
    }
    const CONTINUATION_PHRASES: &[&str] = &[
        "lanjutkan",
        "lanjutin",
        "lanjut",
        "teruskan",
        "terusin",
        "sambung",
        "sambungkan",
        "kerjakan",
        "kerjain",
        "selesaikan",
        "bereskan",
        "eksekusi",
        "gas",
        "gasin",
        "gaskeun",
        "continue",
        "proceed",
        "resume",
        "go ahead",
        "keep going",
        "carry on",
        "finish it",
        "do it",
    ];
    let contains_standalone = |haystack: &str, phrase: &str| -> bool {
        let is_ident = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '/' | '.');
        let mut start = 0usize;
        while let Some(pos) = haystack[start..].find(phrase) {
            let abs = start + pos;
            let end = abs + phrase.len();
            let before_ok = abs == 0
                || !haystack[..abs]
                    .chars()
                    .next_back()
                    .map(is_ident)
                    .unwrap_or(false);
            let after_ok = end >= haystack.len()
                || !haystack[end..]
                    .chars()
                    .next()
                    .map(is_ident)
                    .unwrap_or(false);
            if before_ok && after_ok {
                return true;
            }
            start = abs + phrase.len();
        }
        false
    };
    CONTINUATION_PHRASES
        .iter()
        .any(|phrase| contains_standalone(clean, phrase))
}

/// Batas maksimum nudge lanjutan otomatis dalam 1 giliran ketika model berhenti di tengah jalan
/// padahal masih ada item `update_plan` berstatus `in_progress`/`pending` (adaptasi Hermes todo
/// continuity, v0.5.60). Mencegah loop tak terbatas sekaligus menuntaskan pekerjaan bertahap.
pub const MAX_INCOMPLETE_TODO_NUDGES: usize = 2;

/// Deteksi apakah pengguna secara eksplisit meminta agent berhenti di tahap parsial tertentu
/// (mis. "selesaikan tahap 1 saja dulu lalu berhenti"). Bila `true`, auto-nudge todo TIDAK aktif.
pub fn prompt_requests_partial_stop(prompt: &str) -> bool {
    let norm = normalize_ws_ascii_lower(prompt);
    if norm.is_empty() {
        return false;
    }
    const PARTIAL_STOP_CUES: &[&str] = &[
        "saja dulu",
        "aja dulu",
        "lalu berhenti",
        "terus berhenti",
        "kemudian berhenti",
        "berhenti dulu",
        "berhenti di sini",
        "berhenti setelah",
        "stop dulu",
        "stop after",
        "stop here",
        "stop at ",
        "hanya tahap",
        "cuma tahap",
        "cukup tahap",
        "satu tahap dulu",
        "1 tahap dulu",
        "only stage",
        "only step",
        "jangan lanjut",
        "do not continue",
        "don't continue",
    ];
    PARTIAL_STOP_CUES.iter().any(|kw| norm.contains(kw))
}

/// Deteksi apakah balasan asisten saat berhenti sedang menunggu klarifikasi/konfirmasi pengguna
/// atau melaporkan hambatan nyata (blocker), sehingga harness tidak boleh memaksa lanjut otomatis.
pub fn reply_awaits_user_or_blocked(reply_text: &str) -> bool {
    let trimmed = reply_text.trim();
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.ends_with('?') {
        return true;
    }
    let norm = normalize_ws_ascii_lower(trimmed);
    const WAIT_OR_BLOCK_CUES: &[&str] = &[
        "apakah anda ingin",
        "apakah kamu ingin",
        "mau saya lanjut",
        "ingin saya lanjut",
        "silakan pilih",
        "pilih salah satu",
        "mohon konfirmasi",
        "butuh konfirmasi",
        "mohon klarifikasi",
        "butuh izin",
        "diminta berhenti",
        "please confirm",
        "would you like",
        "which option",
        "let me know if",
        "permission denied",
        "tidak memiliki akses",
        "tidak dapat dilanjutkan",
        "cannot proceed",
        "blocked by",
    ];
    WAIT_OR_BLOCK_CUES.iter().any(|kw| norm.contains(kw))
}

/// Susun pesan nudge lanjutan ringkas (adaptasi Hermes todo continuity, v0.5.60) ketika masih ada
/// langkah `update_plan` berstatus `in_progress`/`pending`. Mengembalikan `None` bila semua `done`.
pub fn build_incomplete_todo_nudge(steps: &[crate::tools::plan::PlanStep]) -> Option<String> {
    let remaining: Vec<&crate::tools::plan::PlanStep> =
        steps.iter().filter(|s| s.status != "done").collect();
    if remaining.is_empty() {
        return None;
    }
    let total = steps.len();
    let rem_count = remaining.len();
    let mut out = format!(
        "[LANJUTKAN TODO BELUM SELESAI] Masih ada {rem_count}/{total} tahap rencana yang belum selesai:"
    );
    for s in remaining.iter().take(6) {
        out.push_str(&format!("\n{} {}", s.marker(), s.text));
    }
    if rem_count > 6 {
        out.push_str(&format!("\n... (+{} tahap lainnya)", rem_count - 6));
    }
    out.push_str(
        "\nLanjutkan eksekusi dan verifikasi tahap tersisa sekarang, lalu perbarui status tiap tahap \
         menjadi `done` lewat `update_plan` sebelum menutup jawaban (berhenti lebih awal hanya bila \
         butuh keputusan pengguna atau menemui hambatan nyata).",
    );
    Some(out)
}

/// Deteksi apakah pesan pengguna murni meminta pengiriman berkas hasil ke chat saat ini
/// (mis. "Mana kirim kesini", "Kirim filenya") tanpa meminta edit/kode baru (v0.5.59).
/// Menghindari suntikan ulang puluhan KB berkas kode lama ke `Role::System` saat hanya mengirim file.
pub fn is_pure_delivery_prompt(prompt: &str) -> bool {
    let trimmed = prompt.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 80 {
        return false;
    }
    if prompt_requests_file_change(trimmed) {
        return false;
    }
    let norm = normalize_ws_ascii_lower(trimmed);
    const DELIVERY_CUES: &[&str] = &[
        "kirim kesini",
        "kirim ke sini",
        "kirim sini",
        "kirim filenya",
        "kirim file nya",
        "kirim berkasnya",
        "kirim pptnya",
        "kirim ppt nya",
        "kirim pdfnya",
        "kirim pdf nya",
        "kirim hasil",
        "mana kirim",
        "mana filenya",
        "mana file nya",
        "send here",
        "send it here",
        "send the file",
        "send file",
    ];
    DELIVERY_CUES.iter().any(|kw| norm.contains(kw))
}

/// Bangun ringkasan checkpoint deterministik saat giliran ditutup aman menjelang batas waktu
/// (fallback bila panggilan ringkasan model gagal/habis waktu, v0.5.37 — Masalah 1).
pub fn build_time_budget_checkpoint_summary(
    reason: &str,
    plan_steps: &[crate::tools::plan::PlanStep],
    edited_files: &[String],
    actions: &[ToolActionEvent],
) -> String {
    let mut out = format!(
        "{TURN_CHECKPOINT_HEADER} Giliran ditutup aman sebelum batas waktu ({reason}) agar progres tersimpan dan mudah dilanjutkan.\n"
    );
    let done_steps: Vec<&str> = plan_steps
        .iter()
        .filter(|s| s.status == "done")
        .map(|s| s.text.as_str())
        .collect();
    let remaining_steps: Vec<String> = plan_steps
        .iter()
        .filter(|s| s.status != "done")
        .map(|s| format!("{} [{}]", s.text, s.status))
        .collect();

    out.push_str("\n**Yang sudah selesai:**\n");
    if !done_steps.is_empty() {
        for s in &done_steps {
            out.push_str(&format!("- {s}\n"));
        }
    }
    if !edited_files.is_empty() {
        out.push_str(&format!(
            "- Berkas yang diubah ({}): {}\n",
            edited_files.len(),
            edited_files.join(", ")
        ));
    }
    if done_steps.is_empty() && edited_files.is_empty() {
        out.push_str(&format!(
            "- {} aksi tool telah dijalankan pada giliran ini.\n",
            actions.len()
        ));
    }

    out.push_str("\n**Yang belum selesai:**\n");
    if !remaining_steps.is_empty() {
        for s in &remaining_steps {
            out.push_str(&format!("- {s}\n"));
        }
    } else {
        out.push_str("- Pekerjaan lanjutan serta verifikasi akhir masih perlu dituntaskan.\n");
    }

    out.push_str("\n**Langkah berikutnya:**\n");
    if let Some(next_step) = plan_steps.iter().find(|s| s.status != "done") {
        out.push_str(&format!(
            "- Balas \"Lanjutkan\" untuk meneruskan langsung dari tahap: {}\n",
            next_step.text
        ));
    } else {
        out.push_str("- Balas \"Lanjutkan\" untuk menyambung dari checkpoint ini tanpa mengulang langkah selesai.\n");
    }
    out.trim_end().to_string()
}

/// Evaluasi deteksi `deterministic_empty` (v0.5.37 — diadaptasi dari Hermes `agent/empty_response_guard.py`):
/// true bila terdapat >= 2 percobaan kosong beruntun dengan tanda tangan `(model, finish_reason)` identik
/// yang semuanya terbukti output 0 token (baik lewat usage maupun tanpa konten).
pub fn is_deterministic_empty_streak(attempts: &[(String, String, bool, bool)]) -> bool {
    if attempts.len() < 2 {
        return false;
    }
    let first = &attempts[0];
    let same_sig = attempts
        .iter()
        .all(|a| a.0 == first.0 && a.1 == first.1);
    let usage_zero = attempts.iter().all(|a| a.2 && a.3);
    let absent_zero = attempts.iter().all(|a| !a.2 && a.3);
    same_sig && (usage_zero || absent_zero)
}

/// Catatan terlihat yang direkam di transkrip & log sesi saat pengguna menonaktifkan gerbang skill
/// secara eksplisit pada giliran berjalan (Perbaikan 1 v0.5.13).
pub const SKILL_GATE_SKIPPED_NOTE: &str = "[gerbang-skill] dilewati: instruksi pengguna";

fn normalize_ws_ascii_lower(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

fn contains_word_phrase(haystack: &str, phrase: &str) -> bool {
    let mut start = 0usize;
    while let Some(pos) = haystack[start..].find(phrase) {
        let abs = start + pos;
        let end = abs + phrase.len();
        let before_ok = abs == 0
            || !haystack[..abs]
                .chars()
                .next_back()
                .map(|c| c.is_alphanumeric() || c == '_')
                .unwrap_or(false);
        let after_ok = end >= haystack.len()
            || !haystack[end..]
                .chars()
                .next()
                .map(|c| c.is_alphanumeric() || c == '_')
                .unwrap_or(false);
        if before_ok && after_ok {
            return true;
        }
        start = abs + phrase.len();
    }
    false
}

/// Deteksi apakah pengguna secara eksplisit melarang pemuatan/pemakaian skill pada giliran berjalan.
pub fn prompt_explicitly_forbids_skill(prompt: &str) -> bool {
    let norm = normalize_ws_ascii_lower(prompt);
    if norm.is_empty() {
        return false;
    }
    const EXPLICIT_SKILL_OPTOUTS: &[&str] = &[
        "jangan muat skill",
        "jangan memuat skill",
        "jangan load skill",
        "jangan pakai skill",
        "jangan memakai skill",
        "jangan gunakan skill",
        "jangan menggunakan skill",
        "jangan panggil skill",
        "jangan buka skill",
        "jangan aktifkan skill",
        "jangan jalankan skill",
        "jangan pakai gerbang skill",
        "tidak usah muat skill",
        "tak usah muat skill",
        "gak usah muat skill",
        "ga usah muat skill",
        "nggak usah muat skill",
        "tidak usah pakai skill",
        "tak usah pakai skill",
        "gak usah pakai skill",
        "ga usah pakai skill",
        "nggak usah pakai skill",
        "tidak perlu muat skill",
        "tidak perlu memuat skill",
        "tak perlu muat skill",
        "tak perlu memuat skill",
        "tidak perlu pakai skill",
        "tidak perlu skill",
        "tak perlu skill",
        "tanpa muat skill",
        "tanpa memuat skill",
        "tanpa pakai skill",
        "tanpa memakai skill",
        "tanpa menggunakan skill",
        "tanpa skill",
        "tanpa gerbang skill",
        "lewati skill",
        "abaikan skill",
        "matikan gerbang skill",
        "don't load skill",
        "dont load skill",
        "do not load skill",
        "don't load any skill",
        "do not load any skill",
        "don't use skill",
        "dont use skill",
        "do not use skill",
        "don't use any skill",
        "do not use any skill",
        "without skill",
        "without any skill",
        "without loading skill",
        "without loading any skill",
        "skip skill",
        "skip skills",
        "disable skill gate",
        "bypass skill gate",
    ];
    if EXPLICIT_SKILL_OPTOUTS.iter().any(|p| norm.contains(p)) {
        return true;
    }
    contains_word_phrase(&norm, "no skill") || contains_word_phrase(&norm, "no skills")
}

/// Deteksi apakah instruksi pengguna pada giliran berjalan meminta melewati gerbang skill
/// (baik penolakan eksplisit skill maupun instruksi langsung eksekusi seperti "langsung saja kerjakan").
pub fn prompt_opts_out_of_skill_gate(prompt: &str) -> bool {
    if prompt_explicitly_forbids_skill(prompt) {
        return true;
    }
    let norm = normalize_ws_ascii_lower(prompt);
    const DIRECT_EXEC_OPTOUTS: &[&str] = &[
        "langsung saja kerjakan",
        "kerjakan langsung saja",
        "langsung kerjakan saja",
        "langsung saja perbaiki",
        "langsung perbaiki saja",
        "langsung eksekusi saja",
    ];
    DIRECT_EXEC_OPTOUTS.iter().any(|p| norm.contains(p))
}

/// Klasifikasi jenis tugas deterministik di level harness (Perbaikan 2 v0.5.11 + Perbaikan 1 v0.5.13):
/// menentukan apakah giliran ini memerlukan penegakan pemuatan skill sebelum aksi pengubah berkas
/// (`systematic-debugging` untuk bug/perbaikan/kegagalan; `test-driven-development` untuk fitur+tes/TDD).
/// - Berdasarkan jenis tugas, BUKAN redaksi prompt tertentu (berlaku baik untuk redaksi terbuka maupun kanonik).
/// - Tugas trivial, tanya-jawab, dan pembuatan skrip sederhana (mis. `rekap.py`, `calc.js` dengan
///   spesifikasi `"cetak error ke stderr"`) mengembalikan `None` (zero spam skill).
/// - Instruksi penolakan eksplisit dari pengguna (`prompt_opts_out_of_skill_gate`) selalu menang
///   dan mengembalikan `None`.
pub fn classify_required_skill_for_turn(
    prompt: &str,
    installed_skills: &[crate::skills::SkillInfo],
) -> Option<String> {
    if prompt_opts_out_of_skill_gate(prompt) {
        return None;
    }
    classify_required_skill_for_turn_raw(prompt, installed_skills)
}

fn classify_required_skill_for_turn_raw(
    prompt: &str,
    installed_skills: &[crate::skills::SkillInfo],
) -> Option<String> {
    let trimmed = prompt.trim();
    if trimmed.is_empty() || installed_skills.is_empty() {
        return None;
    }
    let has_skill = |target: &str| -> bool {
        installed_skills
            .iter()
            .any(|s| s.name.eq_ignore_ascii_case(target))
    };
    let low = trimmed.to_ascii_lowercase();

    // 1. Fitur baru lengkap dengan tes / TDD -> `test-driven-development`
    if has_skill("test-driven-development") {
        let explicit_tdd = [
            "tdd",
            "test-driven",
            "test driven",
            "tes dulu",
            "test first",
        ]
        .iter()
        .any(|kw| low.contains(kw));
        let has_feature_verb = [
            "fitur",
            "feature",
            "implement",
            "tulis ",
            "buat fungsi",
            "buat modul",
            "buat kelas",
            "buat class",
            "tambah fungsi",
            "tambah fitur",
            "tambahkan ",
        ]
        .iter()
        .any(|kw| low.contains(kw));
        let has_test_req = [
            "lengkap dengan tes",
            "lengkap dengan test",
            "beserta tes",
            "beserta test",
            "dengan tesnya",
            "dengan testnya",
            "dengan tes",
            "dengan test",
            "unit test",
            "integration test",
            "tes otomatis",
            "test otomatis",
            "tulis tes",
            "tulis test",
            "buat tes",
            "buat test",
            "tesnya",
            "testnya",
        ]
        .iter()
        .any(|kw| low.contains(kw));
        if explicit_tdd || (has_feature_verb && has_test_req) {
            return Some("test-driven-development".to_string());
        }
    }

    // 2. Bug / perbaikan / error / diagnosis+jawaban benar -> `systematic-debugging`
    if has_skill("systematic-debugging") {
        // Saring frasa spesifikasi error-handling pada tugas pembuatan fitur baru (mis. "div 0 cetak error ke stderr")
        // agar proyek greenfield biasa tidak salah dikira laporan bug.
        let mut sanitized = low.clone();
        for benign in [
            "cetak error",
            "pesan error",
            "tampilkan error",
            "kembalikan error",
            "lempar error",
            "throw error",
            "return error",
            "error handling",
            "handle error",
            "handling error",
            "error message",
            "on error",
            "kalau error",
            "jika error",
            "bila error",
        ] {
            sanitized = sanitized.replace(benign, " ");
        }

        let is_trivial_qa = [
            "jelaskan ",
            "apa itu ",
            "ringkas ",
            "balas ",
            "tulis satu kalimat",
            "sapa ",
            "sebutkan kata sandi",
            "apa kode rahasia",
        ]
        .iter()
        .any(|p| low.starts_with(p));
        let is_pure_status_query = [
            "cek status",
            "cek lagi status",
            "udah belum",
            "sudah belum",
            "sampai mana",
        ]
        .iter()
        .any(|p| low.starts_with(p))
            && !["perbaiki", "benerin", "retry", "ulang", "fix ", "bug"]
                .iter()
                .any(|kw| low.contains(kw));
        if is_pure_status_query {
            return None;
        }

        let direct_debug = [
            "bug",
            "debug",
            "diagnos",
            "akar masalah",
            "akar penyebab",
            "perbaiki",
            "benerin",
            "fix ",
            "fixing",
            "traceback",
            "stack trace",
            "panic",
            "crash",
            "gagal",
            "failed",
            "salah hitung",
            "hasilnya salah",
            "keliru",
            "tidak sesuai",
            "broken",
            "wrong output",
            "wrong result",
            "error",
        ]
        .iter()
        .any(|kw| sanitized.contains(kw));

        let mismatch_diagnosis = ["seharusnya", "harusnya", "expected", "bukannya", "malah"]
            .iter()
            .any(|kw| low.contains(kw))
            && [
                ".js", ".py", ".rs", ".ts", ".go", "hitung", "fungsi", "skrip", "script", "kode",
                "output", "hasil", "koreksi", "ubah",
            ]
            .iter()
            .any(|kw| low.contains(kw));

        if (!is_trivial_qa && direct_debug) || mismatch_diagnosis {
            return Some("systematic-debugging".to_string());
        }
    }

    // 3. Bangun / ubah antarmuka web / frontend UI -> `frontend-design` (v0.5.78 — gerbang kelas desain)
    // Menjamin pemuatan konsisten 3/3 (bukan hanya persuasif dari indeks) sambil menjaga 0 pemuatan
    // pada tugas non-UI (skrip Python/CLI/CSV, tanya-jawab, atau penolakan eksplisit pengguna).
    if has_skill("frontend-design") && is_frontend_ui_prompt(trimmed) {
        return Some("frontend-design".to_string());
    }

    None
}

/// Deteksi deterministik apakah instruksi pengguna termasuk kelas tugas bangun/poles antarmuka web (UI/frontend).
/// Dipakai bersama oleh:
/// - Gerbang skill `frontend-design` (`v0.5.78` Brief 2)
/// - Standar verifikasi jangkauan UI (`v0.5.78` Brief 3)
/// - Tinjau visual terbatas <= 2 tangkapan layar (`v0.5.78` Brief 4)
pub fn is_frontend_ui_prompt(prompt: &str) -> bool {
    let low = prompt.trim().to_ascii_lowercase();
    if low.is_empty() {
        return false;
    }
    let is_trivial_qa = [
        "jelaskan ",
        "apa itu ",
        "ringkas ",
        "balas ",
        "tulis satu kalimat",
        "sapa ",
        "sebutkan ",
        "apa kata sandi",
        "apa kode rahasia",
        "cek status",
        "sampai mana",
        "sudah belum",
        "udah belum",
    ]
    .iter()
    .any(|p| low.starts_with(p));
    if is_trivial_qa {
        return false;
    }

    let explicit_ui_artifact = [
        "landing page",
        "halaman web",
        "website",
        "situs web",
        "web app",
        "webapp",
        "aplikasi web",
        "frontend",
        "front-end",
        "dashboard",
        "antarmuka",
        "ui/ux",
        "desain ui",
        "desain web",
        "tampilan web",
        "halaman utama",
        "halaman login",
        "halaman profil",
        "index.html",
        ".html",
        ".css",
        ".svelte",
        ".jsx",
        ".tsx",
        "tailwind",
        "mockup",
        "company profile",
        "profil usaha",
        "toko online",
        "katalog digital",
        "menu digital",
        "aplikasi kasir",
        "pos web",
        "single-page",
        "single page",
        "spa ",
        "responsive",
        "responsif",
    ]
    .iter()
    .any(|kw| low.contains(kw));

    let has_ui_build_verb = [
        "buat",
        "bikin",
        "bangun",
        "rancang",
        "desain",
        "design",
        "build",
        "create",
        "redesign",
        "poles",
        "percantik",
        "tulis ",
        "implement",
        "ubah tampilan",
        "perbaiki tampilan",
        "kembangkan",
    ]
    .iter()
    .any(|kw| low.contains(kw));

    let has_page_or_ui_noun = [
        "halaman ",
        " web ",
        " web.",
        " web,",
        " ui ",
        " ui.",
        " ui,",
        "tampilan",
        "layout",
        "portofolio",
        "portfolio",
        "barbershop",
        "kafe",
        "kedai kopi",
        "restoran",
        "warung",
        "salon",
        "klinik",
        "toko ",
    ]
    .iter()
    .any(|kw| low.contains(kw));

    // Saring skrip CLI / pengolahan data murni (mis. `rekap.py`, `nilai.csv`, `calc.js`) bila tidak ada
    // sinyal artefak UI/HTML/website yang tegas.
    let pure_cli_or_data_script = [
        ".py",
        "python",
        "csv",
        "stdin",
        "stdout",
        "stderr",
        "skrip ",
        "script ",
        "cli ",
        "kalkulator cli",
        "unit test",
    ]
    .iter()
    .any(|kw| low.contains(kw));
    if pure_cli_or_data_script && !explicit_ui_artifact {
        return false;
    }

    if explicit_ui_artifact && (has_ui_build_verb || low.len() >= 18) {
        return true;
    }
    // Frasa singkat alami seperti "buat web barbershop" atau "bikin tampilan portofolio"
    let has_web_or_visual_cue = [
        "web",
        "halaman",
        "tampilan",
        "layout",
        "ui",
        "html",
        "css",
        "desain",
        "design",
        "estetik",
        "redesign",
    ]
    .iter()
    .any(|kw| low.contains(kw));
    has_ui_build_verb && has_page_or_ui_noun && has_web_or_visual_cue
}

fn is_file_mutating_tool(name: &str) -> bool {
    matches!(name, "edit_file" | "write_file" | "lsp_rename")
}

/// Baris pembuka kegagalan baku saat giliran berakhir paksa di pagu tanpa satu pun mutasi berkas
/// (Perbaikan 2 v0.5.15 — ditegakkan secara programatis pasca-generasi, tidak boleh bergantung pada model).
pub const ZERO_EDIT_FAILURE_HEADER: &str =
    "Gagal: pagu langkah habis sebelum ada perubahan apa pun dibuat.";

/// Hitung langkah (1-based) pemicu konvergensi belum-ada-edit untuk mode berpagu (`max_steps > 0`):
/// - Rumus inti (v0.5.15): sisa <= 5 langkah ATAU pemakaian >= 85%, mana yang tercapai lebih dulu
///   (`max_steps = 15` -> langkah `10`; `max_steps = 25` -> langkah `20`; `max_steps = 100` -> langkah `85`).
/// - Lantai eksplorasi bermakna (Perbaikan 3 v0.5.16): minimal 50% pagu dan minimal 3 langkah
///   sebelum konvergensi boleh menembak (dibatasi `max_steps - 1`), sehingga pada pagu kecil (<= 6)
///   notice tidak pernah menembak prematur di langkah 1–2 (`max_steps = 6` -> langkah `3`).
pub fn compute_convergence_step(max_steps: usize) -> usize {
    if max_steps == 0 {
        return 0;
    }
    let by_remaining = max_steps.saturating_sub(5);
    let by_ratio = ((max_steps as f64) * 0.85).ceil() as usize;
    let raw = by_remaining.min(by_ratio);
    let min_explore = (max_steps / 2).max(3);
    let cap = max_steps.saturating_sub(1).max(1);
    raw.max(min_explore).min(cap)
}

/// Tegakkan kalimat kegagalan baku secara programatis PASCA-GENERASI (Perbaikan 2 v0.5.15):
/// bila `zero_edit_failure` bernilai `true`, kalimat baku SELALU ditempel di baris pembuka
/// di depan teks model/templat apa pun; di luar kondisi itu teks tidak disentuh.
pub fn enforce_zero_edit_failure_header(closing_text: &str, zero_edit_failure: bool) -> String {
    let trimmed = closing_text.trim();
    if !zero_edit_failure {
        return trimmed.to_string();
    }
    if trimmed.starts_with(ZERO_EDIT_FAILURE_HEADER) {
        return trimmed.to_string();
    }
    if trimmed.is_empty() {
        ZERO_EDIT_FAILURE_HEADER.to_string()
    } else {
        format!("{ZERO_EDIT_FAILURE_HEADER}\n\n{trimmed}")
    }
}

/// Deteksi apakah giliran pengguna meminta perubahan kode/berkas (Perbaikan 1 v0.5.14 +
/// Perbaikan 2 v0.5.15 + Perbaikan 2 v0.5.16: mengenali bentuk verba, pasif, maupun nomina
/// Indonesia seperti "ada perbaikan yang harus dilakukan", "perlu perubahan", "butuh penambahan",
/// sambil menolak kontrol negatif diskusi/penjelasan seperti "apa perbaikan terbaik...?",
/// "jelaskan perubahan...", dan "kenapa perbaikan kemarin gagal?").
pub fn prompt_requests_file_change(prompt: &str) -> bool {
    let norm = normalize_ws_ascii_lower(prompt);
    if norm.is_empty() {
        return false;
    }
    let explicitly_readonly = [
        "jangan ubah",
        "tanpa mengubah",
        "read-only",
        "read only",
        "baca saja",
        "hanya baca",
    ]
    .iter()
    .any(|kw| norm.contains(kw));
    if explicitly_readonly {
        return false;
    }

    // Verba aksi imperatif / pasif langsung yang menandakan permintaan eksekusi perubahan nyata
    // (tetap menang walau diawali pertanyaan, mis. "Kenapa salah? Tolong perbaiki sekalian.").
    let imperative_action_verbs = [
        "perbaiki",
        "diperbaiki",
        "benerin",
        "dibenerin",
        "betulkan",
        "dibetulkan",
        "ubah ",
        "diubah",
        "ganti ",
        "diganti",
        "edit ",
        "diedit",
        "tulis ",
        "ditulis",
        "buat ",
        "buatkan ",
        "dibuat",
        "tambah ",
        "tambahkan ",
        "ditambah",
        "ditambahkan",
        "hapus ",
        "dihapus",
        "sesuaikan",
        "disesuaikan",
        "perbarui",
        "diperbarui",
        "selesaikan",
        "diselesaikan",
        "lengkapi",
        "dilengkapi",
        "rapikan",
        "dirapikan",
        "koreksi",
        "dikoreksi",
        "terapkan",
        "diterapkan",
        "refactor",
        "implement",
        "fix",
        "patch",
        "resolve",
        "solve ",
        "update ",
        "modify ",
        "change ",
        "write ",
        "create ",
        "add ",
        "remove ",
        "delete ",
    ];
    let has_imperative_action = imperative_action_verbs.iter().any(|kw| norm.contains(kw));

    // Kontrol negatif wajib (Perbaikan 2 #2 v0.5.16): pertanyaan diskusi/penjelasan/analisis tentang
    // perubahan ("apa perbaikan terbaik...?", "jelaskan perubahan...", "kenapa perbaikan kemarin gagal?")
    // BUKAN tugas perubahan selama tidak disertai instruksi aksi perubahan eksplisit.
    let discussion_prefixes = [
        "apa ",
        "apakah ",
        "kenapa ",
        "mengapa ",
        "bagaimana ",
        "gimana ",
        "jelaskan ",
        "ceritakan ",
        "uraikan ",
        "ringkas ",
        "rangkum ",
        "bandingkan ",
        "sebutkan ",
        "balas ",
        "tulis satu kalimat",
        "sapa ",
        "cek status",
        "cek lagi status",
        "udah belum",
        "sudah belum",
        "sampai mana",
        "daftar file",
        "menurutmu ",
        "kira-kira ",
        "what is ",
        "what are ",
        "why did ",
        "why is ",
        "how does ",
        "explain ",
        "summarize ",
        "describe ",
    ];
    if discussion_prefixes.iter().any(|p| norm.starts_with(p)) && !has_imperative_action {
        return false;
    }

    if has_imperative_action {
        return true;
    }

    // Bentuk nomina perubahan Indonesia + konstruksi kebutuhan/permintaan yang lazim (Perbaikan 2 #1 v0.5.16):
    // mis. "ada perbaikan yang harus dilakukan", "perlu perubahan", "butuh penambahan", "sekalian perbaikannya".
    let change_nouns = [
        "perbaikan",
        "perubahan",
        "penambahan",
        "penghapusan",
        "pembaruan",
        "penyesuaian",
        "pembenahan",
        "perapian",
        "pembetulan",
        "penggantian",
        "pembuatan",
        "penerapan",
        "penyelesaian",
        "revisi",
        "modifikasi",
    ];
    let nominal_demand_cues = [
        "ada ",
        "perlu ",
        "butuh ",
        "harus ",
        "wajib ",
        "minta ",
        "tolong ",
        "mohon ",
        "bantu ",
        "coba ",
        "silakan ",
        "sekalian ",
        "lakukan ",
        "dilakukan",
        "kerjakan ",
        "dikerjakan",
        "eksekusi ",
        "diperlukan",
        "dibutuhkan",
        "ingin ",
        "mau ",
    ];
    let has_nominal_request = change_nouns.iter().any(|n| norm.contains(n))
        && nominal_demand_cues.iter().any(|c| norm.contains(c));
    if has_nominal_request {
        // Jika seluruh prompt murni pertanyaan tanpa permintaan tindakan (berakhir `?` tanpa cue permintaan/kewajiban), tolak.
        let is_pure_question = norm.ends_with('?')
            && !["harus ", "tolong ", "mohon ", "bantu ", "sekalian ", "lakukan ", "kerjakan ", "dilakukan"]
                .iter()
                .any(|c| norm.contains(c));
        if !is_pure_question {
            return true;
        }
    }

    // Sinyal laporan bug / issue teknis (mis. problem_statement SWE-bench Lite tanpa verba imperatif langsung).
    let problem_signals = [
        "bug",
        "error",
        "crash",
        "traceback",
        "stack trace",
        "exception",
        "raises",
        "fail",
        "gagal",
        "salah hitung",
        "seharusnya",
        "expected",
        "instead of",
        "incorrect",
        "wrong",
        "should ",
        "broken",
        "issue",
        "problem",
        "regression",
    ];
    let is_pure_question_without_action = norm.ends_with('?') && !has_nominal_request;
    if !is_pure_question_without_action && problem_signals.iter().any(|kw| norm.contains(kw)) {
        return true;
    }

    false
}

/// Batas rentetan stream macet beruntun lintas langkah sebelum circuit breaker berhenti bersih
/// (angka sendiri `3` untuk interaktivitas cepat, terinspirasi mekanisme `_consecutive_stale_streams`
/// di SelenCode `agent/chat_completion_helpers.py` & `stale_giveup()` di `agent/chat_completion_local.py`).
pub const STALE_STREAM_GIVEUP_LIMIT: usize = 3;

/// Penanda baku penutupan jujur saat generasi model terpotong `max_output_tokens` (Masalah 2 v0.5.18).
pub const OUTPUT_TRUNCATION_HEADER: &str = "[GENERASI TERPOTONG BATAS TOKEN KELUARAN]";

/// Cek apakah `finish_reason` menandakan generasi terpotong batas token keluaran
/// (`"length"` OpenAI/9Router, `"max_tokens"` Anthropic, `"MAX_TOKENS"` Gemini).
pub fn is_output_length_truncated(finish_reason: Option<&str>) -> bool {
    let Some(fr) = finish_reason else {
        return false;
    };
    matches!(
        fr.trim().to_ascii_lowercase().as_str(),
        "length" | "max_tokens" | "max_output_tokens"
    )
}

/// Cek apakah balasan model memuat tool call yang terpotong/rusak JSON-nya (mis. `_raw` karena
/// parse gagal, atau `finish_reason` menyentuh batas panjang di tengah pemanggilan tool).
/// Tool call terpotong TIDAK BOLEH dieksekusi agar tidak terjadi penulisan sebagian yang senyap.
pub fn has_truncated_tool_call(reply: &crate::providers::AssistantReply) -> bool {
    crate::agent::truncation::detect_truncated_tool_calls(reply)
}

/// Susun pesan penutup yang terlihat, jujur, dan tersimpan saat generasi terpotong batas token keluaran
/// (Masalah 2 v0.5.18 + v0.5.71: jalan terakhir sesudah pemulihan otomatis habis; TIDAK lagi menyuruh
/// pemilik mengedit config `[agent] max_output_tokens`).
pub fn build_output_truncation_closing_message(
    finish_reason: Option<&str>,
    truncated_tools: &[String],
    edited_files: &[String],
    prior_text: &str,
) -> String {
    let fr = finish_reason.unwrap_or("length");
    let applied_line = if edited_files.is_empty() {
        "belum ada perubahan berkas yang diterapkan".to_string()
    } else {
        edited_files.join(", ")
    };
    let not_applied_line = if truncated_tools.is_empty() {
        "aksi penulisan/lanjutan pada langkah terakhir belum sempat dijalankan (tidak ada penerapan sebagian)".to_string()
    } else {
        format!(
            "tool call terpotong DIBATALKAN dan tidak diterapkan sebagian: {}",
            truncated_tools.join(", ")
        )
    };
    let body = format!(
        "{OUTPUT_TRUNCATION_HEADER} Generasi model mencapai batas max_output_tokens (finish_reason: {fr}) di tengah aksi sehingga giliran dihentikan aman setelah pemulihan otomatis di giliran ini tidak berhasil menuntaskannya.\n\
         - Sudah diterapkan di giliran ini: {applied_line}\n\
         - Belum diterapkan: {not_applied_line}\n\
         - Saran lanjut: lanjutkan dengan memecah perubahan menjadi beberapa bagian kecil bertahap (`write_file` kerangka singkat lalu `edit_file` per bagian)."
    );
    let trimmed_prior = prior_text.trim();
    if trimmed_prior.is_empty() {
        body
    } else {
        format!("{trimmed_prior}\n\n{body}")
    }
}

/// Ekstrak nama skill (lowercase) bila jalur berkas menunjuk ke `.../skills/<nama>/SKILL.md`
/// (mis. `.selencode/skills/ppt-master-builder/SKILL.md` atau `~/.selencode/skills/.../SKILL.md`, v0.5.54).
pub fn extract_skill_md_name_from_path(path: &str) -> Option<String> {
    let norm = path.trim().replace('\\', "/");
    let parts: Vec<&str> = norm.split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() < 3 {
        return None;
    }
    if !parts.last()?.eq_ignore_ascii_case("skill.md") {
        return None;
    }
    let skill_name = parts[parts.len() - 2].trim();
    if skill_name.is_empty() || skill_name.eq_ignore_ascii_case("skills") {
        return None;
    }
    // Pastikan memang berada di bawah folder `skills/` (bukan file sembarang bernama SKILL.md).
    let has_skills_ancestor = parts[..parts.len() - 2]
        .iter()
        .any(|seg| seg.eq_ignore_ascii_case("skills"));
    if !has_skills_ancestor {
        return None;
    }
    Some(skill_name.to_ascii_lowercase())
}

/// Kunci dedup `skill_view` pada giliran aktif (`v0.5.75`, adaptasi Hermes `skills_tool_dedup.py`):
/// membedakan nama skill, file referensi (`path`), dan nomor halaman (`part`) sehingga paginasi
/// (`part=2`) maupun file referensi berbeda tidak pernah terblokir salah.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct LoadedSkillKey {
    skill_lower: String,
    ref_path: Option<String>,
    part: usize,
}

/// Catatan isi skill yang sudah tersaji utuh pada giliran aktif beserta sidik jari byte-identik.
#[derive(Debug, Clone)]
struct LoadedSkillEntry {
    fingerprint: String,
    file_chars: usize,
    paginated: bool,
    total_parts: usize,
}

fn normalize_skill_ref_path(raw: Option<&str>) -> Option<String> {
    raw.map(|s| s.trim().replace('\\', "/"))
        .filter(|s| !s.is_empty())
}

fn extract_skill_part_arg(args: &serde_json::Value) -> usize {
    args.get("part")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize)
        .unwrap_or(1)
        .max(1)
}

/// Pastikan isi skill `<skill_name_lower>` (beserta `ref_path` & `part` yang cocok) masih hadir
/// secara utuh (belum dipangkas/terkompresi) pada pesan giliran aktif saat ini (`messages[turn_start..]`).
fn has_active_unpruned_skill_in_turn(
    messages: &[Message],
    turn_start: Option<usize>,
    skill_name_lower: &str,
    ref_path: Option<&str>,
    part: usize,
) -> bool {
    let start = turn_start.unwrap_or(0).min(messages.len());
    let mut matching_ids: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for m in &messages[start..] {
        if m.role == Role::Assistant {
            for b in &m.content {
                if let Block::ToolUse { id, name, args } = b {
                    let is_match = if name == "skill_view" {
                        let call_ref = normalize_skill_ref_path(
                            args.get("path").and_then(|v| v.as_str()),
                        );
                        let call_part = extract_skill_part_arg(args);
                        call_ref.as_deref() == ref_path
                            && call_part == part
                            && args
                                .get("name")
                                .and_then(|v| v.as_str())
                                .map(|n| n.trim().eq_ignore_ascii_case(skill_name_lower))
                                .unwrap_or(false)
                    } else if name == "read_file" && ref_path.is_none() && part == 1 {
                        args.get("path")
                            .and_then(|v| v.as_str())
                            .and_then(extract_skill_md_name_from_path)
                            .as_deref()
                            == Some(skill_name_lower)
                    } else {
                        false
                    };
                    if is_match {
                        matching_ids.insert(id.as_str());
                    }
                }
            }
        }
    }
    if matching_ids.is_empty() {
        return false;
    }
    for m in &messages[start..] {
        if m.role == Role::Tool {
            for b in &m.content {
                if let Block::ToolResult {
                    id,
                    content,
                    is_error,
                } = b
                {
                    if !is_error
                        && matching_ids.contains(id.as_str())
                        && content.len() >= 40
                        && !content.starts_with("[Hasil ")
                        && !content.starts_with("[Konteks lama diringkas")
                        && !content.starts_with("[skill_view diringkas")
                        && !content.contains("diringkas — arsip:")
                        && !content.contains("isi penuh terarsip:")
                        && !content.contains(super::context::SKILL_PRUNED_MARKER_PREFIX)
                        && !content.contains("sudah dimuat")
                    {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Cegah pemuatan ulang `skill_view(name, path?, part?)` atau `read_file(".../skills/<name>/SKILL.md")`
/// ketika isinya masih hadir utuh di transkrip giliran aktif DAN byte-identik dengan berkas di disk
/// (`v0.5.75`, adaptasi Hermes `_skill_view_with_bump` + `dedup_skill_view`).
/// Catatan: fork background review (`src/agent/review.rs`) TIDAK melewati fungsi ini sehingga
/// selalu membaca berkas segar dari disk.
fn check_active_turn_skill_dedup(
    call_name: &str,
    call_args: &serde_json::Value,
    cwd: &std::path::Path,
    messages: &[Message],
    turn_start: Option<usize>,
    loaded_skills: &std::collections::HashMap<LoadedSkillKey, LoadedSkillEntry>,
) -> Option<String> {
    if call_name == "skill_view" {
        let sk = call_args
            .get("name")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())?;
        let ref_path = normalize_skill_ref_path(call_args.get("path").and_then(|v| v.as_str()));
        let part = extract_skill_part_arg(call_args);
        let key = LoadedSkillKey {
            skill_lower: sk.clone(),
            ref_path: ref_path.clone(),
            part,
        };
        let prev = loaded_skills.get(&key)?;
        if !has_active_unpruned_skill_in_turn(messages, turn_start, &sk, ref_path.as_deref(), part) {
            return None;
        }
        // Verifikasi byte-identik terhadap disk (bila berkas diubah di disk, muat ulang utuh!).
        let unchanged = crate::tools::skill::render_skill_view_with_meta(
            cwd,
            &sk,
            ref_path.as_deref(),
            part,
        )
        .map(|r| r.fingerprint == prev.fingerprint)
        .unwrap_or(false);
        if !unchanged {
            return None;
        }
        return Some(match (&ref_path, part) {
            (Some(rp), 1) => format!(
                "[Referensi `{rp}` skill `{sk}` sudah dimuat pada giliran aktif ini (isi tidak berubah) — langsung ikuti isi di atas tanpa memuat ulang.]"
            ),
            (Some(rp), p) => format!(
                "[Referensi `{rp}` skill `{sk}` bagian {p} sudah dimuat pada giliran aktif ini (isi tidak berubah) — langsung ikuti isi di atas tanpa memuat ulang.]"
            ),
            (None, 1) => format!(
                "[Skill `{sk}` sudah dimuat penuh pada giliran aktif ini (isi tidak berubah) — langsung ikuti instruksi skill di atas tanpa memuat ulang.]"
            ),
            (None, p) => format!(
                "[Skill `{sk}` bagian {p} sudah dimuat pada giliran aktif ini (isi tidak berubah) — langsung ikuti instruksi skill di atas tanpa memuat ulang.]"
            ),
        });
    }
    if call_name == "read_file" {
        let is_full_range =
            call_args.get("start_line").is_none() && call_args.get("end_line").is_none();
        if !is_full_range {
            return None;
        }
        let path = call_args.get("path").and_then(|v| v.as_str())?;
        let sk = extract_skill_md_name_from_path(path)?;
        let key = LoadedSkillKey {
            skill_lower: sk.clone(),
            ref_path: None,
            part: 1,
        };
        let prev = loaded_skills.get(&key)?;
        if prev.paginated {
            return None;
        }
        if !has_active_unpruned_skill_in_turn(messages, turn_start, &sk, None, 1) {
            return None;
        }
        let unchanged = crate::tools::skill::render_skill_view_with_meta(cwd, &sk, None, 1)
            .map(|r| r.fingerprint == prev.fingerprint)
            .unwrap_or(false);
        if unchanged {
            return Some(format!(
                "[Skill `{sk}` (`SKILL.md`) sudah dimuat penuh pada giliran aktif ini (isi tidak berubah) — langsung ikuti instruksi skill di atas tanpa membaca ulang berkas `SKILL.md`.]"
            ));
        }
    }
    None
}

/// Format baris pelaporan penutup pemakaian token & jumlah panggilan LLM per tugas (`v0.5.76` Butir 5):
/// pelaporan transparan menggantikan penolakan/pemotongan berbasis angka mati.
pub fn format_turn_usage_summary_line(calls: usize, usage: &Usage) -> String {
    let total = usage.input_tokens.saturating_add(usage.output_tokens);
    let cache_part = if usage.input_tokens > 0 && usage.cache_read_tokens > 0 {
        let pct = (usage.cache_read_tokens.saturating_mul(100)) / usage.input_tokens;
        format!(" ({pct}% cache)")
    } else {
        String::new()
    };
    format!(
        "✦ Pemakaian tugas: {calls} panggilan · {} in{cache_part} · {} out · total {total} token",
        usage.input_tokens, usage.output_tokens
    )
}

/// Klasifikasi kegagalan panggilan API dalam giliran aktif untuk menentukan jalur pemulihan
/// (desain internal SelenCode).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnApiErrorKind {
    /// Stream berhenti mengalir / terputus di tengah / timeout jaringan — layak dipulihkan dengan
    /// prune ringan + retry + circuit breaker rentetan macet.
    StreamStaleOrDrop,
    /// HTTP 429 rate-limit atau 5xx / server overload sementara — retry dengan jittered backoff.
    TransientServerOrRateLimit,
    /// HTTP 413 / konteks melebihi batas provider — kompresi darurat lalu retry di giliran yang sama.
    ContextOverflow,
    /// Error deterministik (400 format, 401/403 auth, 404 model mati, batal user, lokal) — hentikan segera.
    NonRetryable,
}

/// Klasifikasi deterministik pesan error panggilan model pada giliran berjalan.
pub fn classify_turn_api_error(err_msg: &str) -> TurnApiErrorKind {
    let low = err_msg.to_ascii_lowercase();
    if [
        "ditolak user",
        "dibatalkan",
        "cancelled",
        "canceled",
        "belum dikonfigurasi",
        "batas biaya routing",
        "401",
        "403",
        "unauthorized",
        "forbidden",
        "404",
        "model_not_found",
        "model not found",
        "insufficient_quota",
        "billing",
    ]
    .iter()
    .any(|kw| low.contains(kw))
    {
        return TurnApiErrorKind::NonRetryable;
    }
    if [
        "413",
        "payload too large",
        "request entity too large",
        "request_too_large",
        "request exceeds the maximum size",
        "context_length_exceeded",
        "context length exceeded",
        "maximum context length",
        "too many tokens",
        "prompt is too long",
        "input is too long",
    ]
    .iter()
    .any(|kw| low.contains(kw))
    {
        return TurnApiErrorKind::ContextOverflow;
    }
    if [
        "ketidakaktifan",
        "tidak ada data selama",
        "stream provider macet",
        "stream anthropic macet",
        "stream gemini macet",
        "stream terputus",
        "stream provider terputus",
        "stream anthropic terputus",
        "stream gemini terputus",
        "unexpected eof",
        "connection reset",
        "broken pipe",
        "timeout total panggilan",
        "menunggu respons awal",
        "tidak merespons",
        "timeout",
        "timed out",
    ]
    .iter()
    .any(|kw| low.contains(kw))
    {
        return TurnApiErrorKind::StreamStaleOrDrop;
    }
    if [
        "429",
        "rate limit",
        "rate_limit",
        "too many requests",
        "500",
        "502",
        "503",
        "504",
        "overloaded",
        "temporarily unavailable",
        "bad gateway",
        "service unavailable",
        "connection refused",
        "error sending request",
    ]
    .iter()
    .any(|kw| low.contains(kw))
    {
        return TurnApiErrorKind::TransientServerOrRateLimit;
    }
    TurnApiErrorKind::NonRetryable
}

/// Hitung jeda exponential backoff + uniform jitter `[0, delay/2]` dalam milidetik
/// (desain internal SelenCode).
/// `attempt` bersifat 1-based (`1, 2, 3, ...`).
pub fn jittered_backoff_ms(attempt: usize, base_ms: u64, max_ms: u64) -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    if base_ms == 0 || max_ms == 0 {
        return 0;
    }
    static JITTER_TICK: AtomicU64 = AtomicU64::new(0);
    let tick = JITTER_TICK.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
    let shift = attempt.saturating_sub(1).min(16) as u32;
    let delay = base_ms.saturating_mul(1u64 << shift).min(max_ms);
    let half = delay / 2;
    if half == 0 {
        return delay;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let seed = (nanos ^ tick.wrapping_mul(0x9E37_79B9)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    let jitter = seed % (half + 1);
    delay.saturating_add(jitter)
}

/// Loop (Blueprint Bagian 2): provider → tool_call? → jalankan → ToolResult →
/// ulangi, sampai tidak ada tool_call atau max_steps tercapai.
/// Error tool menjadi ToolResult is_error=true — tidak pernah crash.
async fn run_turn_inner(
    provider: Arc<dyn Provider>,
    registry: &Registry,
    ctx: &Ctx,
    messages: &mut Vec<Message>,
    user_prompt: &str,
    max_steps: usize,
    ui: Option<mpsc::Sender<UiEvent>>,
    mode: TurnMode,
) -> Result<(String, Option<Usage>)> {
    // Sisipkan kanal `ui_tx` pada salinan lokal `Ctx` agar tool delegasi paralel (`delegate`)
    // dapat meneruskan progres live ke induk/Telegram tanpa mengubah tanda tangan fungsi (Masalah 3 & 6).
    let run_ctx = ctx.clone().with_ui_tx(ui.clone());
    let ctx = &run_ctx;
    // v0.5.57: tahan Android wake-lock secara otomatis hanya saat berjalan di Termux (0 biaya di OS lain).
    let _termux_wakelock = crate::termux_api::TermuxWakeLockGuard::acquire();
    let turn_wall_start = std::time::Instant::now();

    // Hidrasi fakta lingkungan terverifikasi dari SQLite (Masalah 9 — selamat dari `/resume`).
    if let (Some(store), Some(sid)) = (&ctx.store, &ctx.session_id) {
        if let Ok(mut ef) = ctx.env_facts.lock() {
            ef.hydrate_from_store(store, sid);
        }
    }
    // Muat checkpoint giliran sebelumnya yang belum selesai bila ada (Masalah 1).
    let pending_checkpoint = if let (Some(store), Some(sid)) = (&ctx.store, &ctx.session_id) {
        store.latest_unconsumed_checkpoint(sid).ok().flatten()
    } else {
        None
    };

    // v0.5.59 (adaptasi Hermes `TodoStore` persistence): hidrasi `ctx.plan_state` dari riwayat
    // `messages` (panggilan `update_plan` terakhir) atau `pending_checkpoint.plan_json` bila memori
    // rencana di Ctx masih kosong (mis. pasca restart Termux, `/resume`, atau request Web UI baru).
    if let Ok(mut plan) = ctx.plan_state.lock() {
        if plan.is_empty() {
            let mut hydrated = hydrate_plan_state_from_messages(messages);
            if hydrated.is_empty() {
                if let Some(ref cp) = pending_checkpoint {
                    if let Ok(cp_steps) =
                        serde_json::from_str::<Vec<crate::tools::plan::PlanStep>>(&cp.plan_json)
                    {
                        if !cp_steps.is_empty() {
                            hydrated = cp_steps;
                        }
                    }
                }
            }
            if !hydrated.is_empty() {
                *plan = hydrated;
            }
        }
    }
    if let Some(tx) = &ui {
        let snap_steps = ctx
            .plan_state
            .lock()
            .ok()
            .map(|st| st.clone())
            .unwrap_or_default();
        // Hanya pancarkan todo terhidrasi di awal giliran bila masih ada tahap yang belum `done`
        // (todo lama yang sudah 100% selesai tidak dimunculkan ulang pada topik baru, v0.5.63).
        if snap_steps.iter().any(|s| s.status != "done") {
            let _ = tx.send(UiEvent::PlanSteps(snap_steps)).await;
        }
    }

    // Klasifikasi disiplin melapor-dulu (Masalah 3b), lanjutan pekerjaan lama (Hermes v0.5.59),
    // & pemecahan bertahap wajib (Masalah 2).
    // `large_multistage_turn` hanya aktif bila registry memiliki `update_plan` (agent induk, bukan subagent/worker).
    let status_only_turn = mode == TurnMode::Execute && is_status_only_query(user_prompt);
    let pure_delivery_turn = mode == TurnMode::Execute && is_pure_delivery_prompt(user_prompt);
    let continuation_turn =
        mode == TurnMode::Execute && !messages.is_empty() && is_continuation_prompt(user_prompt);
    let large_multistage_turn = mode == TurnMode::Execute
        && !status_only_turn
        && registry.get("update_plan").is_some()
        && is_large_multistage_task(user_prompt);

    // Progressive Disclosure (tiered toolsets + MCP >15 on-demand index + Skills System + Lean Resume v0.5.7):
    // Pada sesi RESUME (`ctx.is_resumed_session && !messages.is_empty()`), pakai toolset awal super-ramping
    // agar lantai token resume turun drastis sementara seluruh tool tetap dapat diaktifkan di giliran yang sama.
    let has_mcp = registry.names().iter().any(|n| n.starts_with("mcp__"));
    let installed_skills = crate::skills::list_skills(&ctx.cwd);
    let surface_name = ctx.surface_name();
    let os_platform = crate::skills::current_os_platform();
    let available_tool_names: std::collections::HashSet<String> =
        registry.names().into_iter().collect();
    let available_toolset_names: std::collections::HashSet<String> =
        crate::tools::toolsets::EXTENDED_TOOLSETS
            .iter()
            .map(|(name, _, _)| (*name).to_string())
            .collect();
    let disabled_skills = ctx.skills.disabled_set_for_surface(surface_name);
    let skill_filter_ctx = crate::skills::SkillFilterContext {
        os_platform,
        surface: surface_name,
        cwd: Some(&ctx.cwd),
        available_tools: Some(&available_tool_names),
        available_toolsets: Some(&available_toolset_names),
        disabled: &disabled_skills,
    };
    let eligible_skills =
        crate::skills::filter_skills_for_index(&installed_skills, &skill_filter_ctx);
    let provider_max_output_tokens = provider.configured_max_output_tokens() as usize;
    // v0.5.76 (ekonomi konteks berbasis tekanan ala Hermes):
    // - `is_resumed` mempertahankan pemilihan toolset lazy saat sesi dilanjutkan (`select_resume_initial_toolsets`).
    // - `lean_resume` (pemadatan riwayat pra-resume & pengetatan indeks/refresh) HANYA aktif bila tekanan
    //   konteks melampaui >= 25% jendela efektif model aktif, bukan aktif tanpa syarat pada konteks longgar!
    let is_resumed = ctx.is_resumed_session && !messages.is_empty();
    let lean_resume = is_resumed
        && should_use_lean_resume(messages, ctx.context_limit_tokens, provider_max_output_tokens);
    // Perbaikan 2 (v0.5.11) + Perbaikan 1 (v0.5.13) + v0.5.74: jaring pengaman sempit gerbang skill
    // hanya untuk 2 disiplin inti (`systematic-debugging` & `test-driven-development`) dari daftar
    // `eligible_skills` (menghormati daftar nonaktif & kondisi); instruksi opt-out pengguna selalu menang.
    let raw_required_skill = if mode == TurnMode::Execute && ctx.guard.enabled && !status_only_turn {
        classify_required_skill_for_turn_raw(user_prompt, &eligible_skills)
    } else {
        None
    };
    let skill_gate_opted_out = if mode == TurnMode::Execute && ctx.guard.enabled {
        prompt_explicitly_forbids_skill(user_prompt)
            || (raw_required_skill.is_some() && prompt_opts_out_of_skill_gate(user_prompt))
    } else {
        false
    };
    let required_skill = if skill_gate_opted_out {
        None
    } else {
        raw_required_skill
    };
    let mut active_toolsets = if is_resumed {
        let mut s = crate::tools::toolsets::select_resume_initial_toolsets(
            user_prompt,
            &ctx.cwd,
            has_mcp,
            mode,
        );
        if required_skill.is_some()
            || crate::tools::toolsets::prompt_mentions_installed_skill(user_prompt, &eligible_skills)
        {
            s.insert("skills_view".to_string());
        }
        if large_multistage_turn
            || (continuation_turn && registry.get("update_plan").is_some())
        {
            s.insert("plan".to_string());
        }
        if skill_gate_opted_out {
            s.remove("skills_view");
        }
        s
    } else {
        let mut s =
            crate::tools::toolsets::select_initial_toolsets(user_prompt, &ctx.cwd, has_mcp, mode);
        if !eligible_skills.is_empty() && !skill_gate_opted_out {
            s.insert("skills_view".to_string());
        }
        if large_multistage_turn
            || (continuation_turn && registry.get("update_plan").is_some())
        {
            s.insert("plan".to_string());
        }
        if skill_gate_opted_out {
            s.remove("skills_view");
        }
        s
    };
    let mut loaded_mcp_tools: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut tools = crate::tools::toolsets::active_tool_specs_for_turn(
        registry,
        &active_toolsets,
        &loaded_mcp_tools,
        mode,
        is_resumed,
    );

    // Helper lokal untuk menyusun System Prompt + Konteks Sesi (Snapshot Awal).
    // Pada sesi baru (`is_resume_call == false`): perilaku identik 100% dengan v0.5.10.
    // Pada giliran RESUME (`is_resume_call == true`, Perbaikan 1 v0.5.11): pakai prompt resume padat
    // (`build_resume_system_prompt`) dan hanya kirim katalog 14 skill penuh bila toolset skill aktif
    // (menghemat ~1.000+ token di SETIAP panggilan giliran resume tanpa mengurangi kemampuan apa pun!).
    let build_fresh_system_prompt = |cur_tools: &[crate::providers::ToolSpec],
                                     cur_active: &std::collections::HashSet<String>,
                                     include_folder_map: bool,
                                     is_resume_call: bool,
                                     changed_files_section: Option<&str>|
     -> String {
        let mut sys = if is_resume_call {
            build_resume_system_prompt(&ctx.cwd, cur_tools)
        } else {
            build_system_prompt(&ctx.cwd, cur_tools)
        };
        // Sentuhan prompt ringan khusus konteks Telegram (CLI/TUI/plain tidak tersentuh sama sekali!).
        if ctx.telegram_chat_id.is_some() {
            sys.push_str(
                "Format Telegram: jawaban dirender ke HTML Telegram untuk layar HP — tulis ringkas, hindari tabel lebar, dan blok kode panjang otomatis dikirim sebagai berkas.\n",
            );
        }
        let mut dynamic_snapshot = String::new();
        let hint = crate::tools::toolsets::inactive_toolsets_hint(registry, cur_active);
        if !hint.is_empty() {
            dynamic_snapshot.push_str(&hint);
            dynamic_snapshot.push('\n');
        }
        let dyn_cap = ctx.tool_budget.dynamic_inject_max_tokens;
        let skill_idx_budget = ctx
            .skills
            .index_max_tokens
            .unwrap_or(crate::skills::SKILL_PROMPT_INDEX_DEFAULT_BUDGET_TOKENS);
        // Perbaikan 1 Lapis A2 (v0.5.8): peta folder kerja + simbol kunci (pagu ~300 token)
        // disiapkan oleh harness pada awal sesi baru bila `[context] folder_map = true`.
        if include_folder_map && ctx.context_cfg.folder_map {
            let fmap = build_folder_map(&ctx.cwd, ctx.context_cfg.folder_map_max_tokens);
            if !fmap.is_empty() {
                dynamic_snapshot.push_str(&fmap);
                dynamic_snapshot.push('\n');
            }
        }
        // Perbaikan 5 (v0.5.7) & Perbaikan 3 (v0.5.9): SATU sumber kebenaran memori persisten —
        // hanya snapshot beku wadah `memory` + `profile` yang dimuat 1x di awal sesi (tanpa store SQLite ganda).
        if let Some(frozen) = &ctx.frozen_user_memory {
            let frozen_block = frozen.format_for_prompt();
            if !frozen_block.is_empty() {
                dynamic_snapshot.push_str(&frozen_block);
            }
        }
        if !dynamic_snapshot.trim().is_empty() {
            let capped = cap_dynamic_injection(dynamic_snapshot.trim(), dyn_cap);
            sys.push_str("\n--- Konteks Sesi (Snapshot Awal) ---\n");
            sys.push_str(&capped);
            sys.push('\n');
        }
        // v0.5.74–v0.5.75 (Pemicu Skill ala Hermes — `agent/prompt_builder.py`):
        // - Sesi segar (`!is_resume_call`): indeks `<available_skills>` WAJIB berdeskripsi terpotong
        //   (60 char batas kata, parity Hermes `SKILL_PROMPT_DESC_LIMIT = 60`) di prefiks sistem beku.
        // - Sesi `lean_resume` (`is_resume_call` tanpa `skills_mem`): varian ringkas nama-saja untuk
        //   menjaga ekonomi resume (Resume E <= 7.500 token).
        if !eligible_skills.is_empty() {
            let full_index_mode = !is_resume_call || cur_active.contains("skills_mem");
            let skills_sec = if full_index_mode {
                crate::skills::format_skills_prompt_section(
                    &eligible_skills,
                    &skill_filter_ctx,
                    skill_idx_budget,
                )
            } else {
                crate::skills::format_skills_prompt_section_compact_names(
                    &eligible_skills,
                    &skill_filter_ctx,
                )
            };
            if !skills_sec.is_empty() {
                sys.push('\n');
                sys.push_str(&skills_sec);
                sys.push('\n');
            }
        }
        // Masalah 1 (v0.5.33): daftar berkas terlacak yang berubah/terhapus sejak terakhir dibaca
        // ditempatkan di luar `cap_dynamic_injection` agar tidak pernah terpotong.
        // Bila tidak ada perubahan (`None`), nol byte ditambahkan (hemat token A+B & Resume E).
        if let Some(changed_sec) = changed_files_section {
            if !changed_sec.trim().is_empty() {
                sys.push_str("\n--- Perubahan Berkas Sejak Terakhir Dibaca ---\n");
                sys.push_str(changed_sec.trim());
                sys.push('\n');
            }
        }
        // Perbaikan 1 (v0.5.23): Indeks MCP ditempatkan terpisah di luar pagu `dyn_cap` 1.500 token
        // agar server MCP ke-2+ tidak pernah terpotong ekornya secara diam-diam.
        if let Some(mcp_idx) = crate::tools::toolsets::build_mcp_compact_index(registry) {
            sys.push_str("\n--- Indeks MCP ---\n");
            sys.push_str(&mcp_idx);
            sys.push('\n');
        }
        sys
    };

    // Tahap 3 & Tahap 6 & Skills Tahap 2: Bekukan System Prompt statis di awal sesi (byte-identik),
    // diikuti snapshot blok dinamis (toolsets + peta folder kerja + indeks skills + indeks MCP + memori beku).
    let had_prior_messages = !messages.is_empty();
    let mut auto_loaded_skill_msgs: Vec<Message> = Vec::new();
    if messages.is_empty() {
        let sys = build_fresh_system_prompt(&tools, &active_toolsets, true, false, None);
        let sys_msg = Message::text(Role::System, sys);
        persist_message(ctx, &sys_msg);
        messages.push(sys_msg);

        // Tahap 5: Auto-load HANYA aktif jika user secara eksplisit mengonfigurasi `[skills] auto_load = [...]`
        // (bawaan kosong = nol skill dimuat otomatis!).
        for sk_name in &ctx.skills.auto_load {
            let trimmed = sk_name.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok((info, content)) = crate::skills::load_skill(&ctx.cwd, trimmed) {
                let chars = content.chars().count();
                if let (Some(store), Some(sid)) = (&ctx.store, &ctx.session_id) {
                    let _ = store.record_skill_load_detailed(
                        sid,
                        &info.name,
                        "auto_load",
                        surface_name,
                        None,
                        false,
                        chars,
                        chars,
                        false,
                        1,
                        1,
                    );
                }
                auto_loaded_skill_msgs.push(Message::text(
                    Role::User,
                    format!("[Skill auto_load: {}]\n{content}", info.name),
                ));
            }
        }
        for sm in auto_loaded_skill_msgs.drain(..) {
            persist_message(ctx, &sm);
            messages.push(sm);
        }
    }
    // Lampiran eksplisit `@path/to/file` (ala OpenCode) + konteks pintar auto-outline
    // (hanya untuk prompt substantif >= 25 karakter agar pertanyaan singkat `/resume` super hemat!).
    let mut user_text = user_prompt.to_string();
    let (at_block, attached_files) = expand_at_mentions(&ctx.cwd, user_prompt);
    if !at_block.is_empty() {
        user_text.push_str("\n\n");
        user_text.push_str(&at_block);
        let note = format!("Melampirkan @file: {}", attached_files.join(", "));
        match &ui {
            Some(tx) => {
                let _ = tx.send(UiEvent::Info(note)).await;
            }
            None => eprintln!("[selen] {note}"),
        }
    } else if user_prompt.trim().chars().count() >= 25 {
        let auto = auto_outline(&ctx.cwd, user_prompt);
        if !auto.is_empty() {
            user_text.push_str("\n\n");
            user_text.push_str(&auto);
        } else if ctx.self_correct {
            // Tahap 2: Smart Context Retrieval otomatis (hanya saat skor simbol/path tinggi >= 35,
            // budget ketat 2 KB agar hemat token & tidak mengganggu sapaan biasa).
            let hits = ctx
                .repo_index
                .lock()
                .ok()
                .map(|mut idx| idx.query(user_prompt, 3, 2048))
                .unwrap_or_default();
            if hits.first().map(|h| h.score >= 35).unwrap_or(false) {
                let smart_block = crate::context_index::format_hits_for_prompt(&hits, 2048);
                if !smart_block.is_empty() {
                    user_text.push_str("\n\n[Konteks relevan otomatis (Smart Index)]\n");
                    user_text.push_str(&smart_block);
                }
            }
        }
    }
    let (image_blocks, attached_images) = extract_at_images(&ctx.cwd, user_prompt);
    if !attached_images.is_empty() {
        let note = format!("Melampirkan gambar: {}", attached_images.join(", "));
        match &ui {
            Some(tx) => {
                let _ = tx.send(UiEvent::Info(note)).await;
            }
            None => eprintln!("[selen] {note}"),
        }
    }
    if skill_gate_opted_out {
        match &ui {
            Some(tx) => {
                let _ = tx
                    .send(UiEvent::Info(SKILL_GATE_SKIPPED_NOTE.to_string()))
                    .await;
            }
            None => eprintln!("{SKILL_GATE_SKIPPED_NOTE}"),
        }
        user_text.push_str("\n\n");
        user_text.push_str(SKILL_GATE_SKIPPED_NOTE);
    }
    let mut user_blocks = vec![Block::Text(user_text)];
    user_blocks.extend(image_blocks);
    let user_msg = Message {
        role: Role::User,
        content: user_blocks,
    };
    // v0.5.64: hindari duplikasi pesan `Role::User` berturut-turut (termasuk blok Smart Index ganda)
    // bila giliran sebelumnya dibatalkan sebelum assistant sempat menjawab lalu user mengirim ulang prompt sama.
    let is_dup_unanswered = messages
        .last()
        .map(|prev| is_duplicate_unanswered_user_msg(prev, &user_msg, user_prompt))
        .unwrap_or(false);
    if is_dup_unanswered {
        if let Some(last) = messages.last_mut() {
            *last = user_msg;
        }
    } else {
        persist_message(ctx, &user_msg);
        messages.push(user_msg);
    }
    let turn_user_msg_idx = messages.len().saturating_sub(1);
    let mut trunc_state = crate::agent::truncation::TurnTruncationState::default();
    let mut last_text = String::new();
    let mut turn_usage = Usage::default();
    let mut have_usage = false;
    let mut turn_llm_calls: usize = 0;
    let mut tool_calls_executed = 0usize;
    let mut skill_touched_in_turn = false;
    let turn_checkpoint_id = if ctx.self_correct && mode == TurnMode::Execute {
        let short_label: String = user_prompt.trim().chars().take(40).collect();
        let label = if short_label.is_empty() {
            "giliran agent".to_string()
        } else {
            format!("giliran: {short_label}")
        };
        ctx.undo_stack.lock().ok().map(|mut st| st.begin_checkpoint(label))
    } else {
        None
    };
    // v0.5.77: snapshot bayangan pra-run untuk melacak perubahan berkas (+N -M, baru/diubah/dihapus)
    // beserta isi-sebelum untuk diff & pemulihan atomik tanpa menyentuh `.git` pengguna.
    if let Ok(mut slot) = ctx.last_run_changes.lock() {
        *slot = None;
    }
    ctx.visual_review_screenshots
        .store(0, std::sync::atomic::Ordering::SeqCst);
    let undo_start_mark = ctx.undo_stack.lock().map(|st| st.undo_len()).unwrap_or(0);
    let mut pre_run_guard = RunChangesDropGuard {
        snapshot: (mode == TurnMode::Execute)
            .then(|| crate::run_changes::PreRunSnapshot::capture(&ctx.cwd)),
        store: ctx.store.clone(),
        undo_stack: Arc::clone(&ctx.undo_stack),
        last_run_changes: Arc::clone(&ctx.last_run_changes),
        run_id: ctx.active_run_id.clone(),
        session_id: ctx.session_id.clone(),
        undo_start_mark,
    };
    let mut loop_guard = if ctx.guard.enabled {
        LoopGuard::with_default_guards()
    } else {
        LoopGuard::new()
    };
    let mut dedup = ToolDedupCache::new();
    // v0.5.32 + v0.5.33 + v0.5.35 + v0.5.59: hidrasi pelacak bacaan berkas dari SQLite + riwayat `messages`,
    // lalu periksa & segarkan secara deterministik isi berkas terlacak yang berubah di disk.
    // Disiplin anggaran v0.5.59:
    // - `pure_delivery_turn` ("Mana kirim kesini"): lewati suntikan berkas kode (0 token tambahan!).
    // - `status_only_turn` ("Sampai mana"): pagu ketat 1.500/file & 2.000 total (berkas status kecil
    //   tetap segar, tetapi berkas kode 29 KB tidak lagi meledakkan System Prompt +8.000 token!).
    // - `lean_resume`: pagu ramping 4.000/file & 6.000 total agar sesi lanjut tetap hemat.
    let base_per_file_cap = if ctx.tool_budget.file_read_max_chars > 0 {
        ctx.tool_budget
            .file_read_max_chars
            .min(crate::tools::read_tracker::DEFAULT_REFRESH_PER_FILE_MAX_CHARS)
    } else {
        crate::tools::read_tracker::DEFAULT_REFRESH_PER_FILE_MAX_CHARS
    };
    let (refresh_per_file_cap, refresh_total_cap) = if status_only_turn {
        (base_per_file_cap.min(1_500), 2_000usize)
    } else if lean_resume {
        (base_per_file_cap.min(4_000), 6_000usize)
    } else {
        (
            base_per_file_cap,
            crate::tools::read_tracker::MAX_TOTAL_REFRESH_INJECT_CHARS,
        )
    };
    let freshness = if let Ok(mut tracker) = ctx.read_tracker.lock() {
        if let (Some(store), Some(sid)) = (&ctx.store, &ctx.session_id) {
            tracker.hydrate_from_store(store, sid);
        }
        tracker.hydrate_from_messages(&ctx.cwd, messages);
        if had_prior_messages && !pure_delivery_turn {
            tracker.check_and_refresh_tracked_files(
                &ctx.cwd,
                ctx.store.as_deref(),
                ctx.session_id.as_deref(),
                refresh_per_file_cap,
                refresh_total_cap,
            )
        } else {
            crate::tools::read_tracker::TurnFreshnessResult::default()
        }
    } else {
        crate::tools::read_tracker::TurnFreshnessResult::default()
    };
    let mut turn_read_statuses = freshness.statuses;
    let mut turn_refreshed_files = freshness.refreshed_files;
    // RAII guard: pastikan saat giliran berakhir (normal maupun early return), sidik berkas yang
    // telah disegarkan penuh oleh harness aktif penuh di `in_current_generation` agar giliran
    // berikutnya mendeteksi `Unchanged` tanpa penyegaran ulang (tepat 1× per perubahan).
    struct FinalizeRefreshGuard {
        tracker: Arc<std::sync::Mutex<crate::tools::read_tracker::ReadFileTracker>>,
        canons: Vec<String>,
    }
    impl Drop for FinalizeRefreshGuard {
        fn drop(&mut self) {
            if !self.canons.is_empty() {
                if let Ok(mut tr) = self.tracker.lock() {
                    tr.finalize_refreshed_entries(&self.canons);
                }
            }
        }
    }
    let _finalize_refresh_guard = FinalizeRefreshGuard {
        tracker: ctx.read_tracker.clone(),
        canons: freshness.refreshed_full_canons,
    };
    let mut corrector = VerificationTracker::new(turn_checkpoint_id);
    let sid_for_archive = ctx
        .session_id
        .clone()
        .unwrap_or_else(|| "ephemeral".to_string());
    let prune_dir = session_archive_dir("pruned", &sid_for_archive);
    let mut turn_tool_chars_used = 0usize;
    // v0.5.76 + v0.5.81 (adaptasi dsh `spill-policy`): jaring pengaman patologi per giliran
    // membatasi akumulasi hasil alat non-`read_file` agar model jendela 1M tidak menumpuk
    // ratusan ribu token mentah di dalam satu giliran (sebelumnya `context_limit * 2` = 2M char).
    let scaled_turn_budget = ctx
        .tool_budget
        .turn_budget_chars
        .max(120_000)
        .min(240_000);
    let mut last_step_deduped = 0usize;
    let mut last_announced_fallback_model: Option<String> = None;
    let mut unconfirmed_search_calls: usize = 0;
    let mut anti_spin_reminded = false;
    let mut turn_actions: Vec<ToolActionEvent> = Vec::new();
    let mut forced_stop_reason: Option<String> = None;
    let mut is_time_budget_checkpoint = false;
    let mut large_plan_reminded = false;
    let mut loaded_skills_in_turn: std::collections::HashMap<LoadedSkillKey, LoadedSkillEntry> =
        std::collections::HashMap::new();
    let mut skill_gate_fired = false;
    // v0.5.17 Masalah 1 (SelenCode `agent/chat_completion_helpers.py`): pelacak rentetan stream macet
    // lintas langkah — direset ke 0 setiap kali panggilan model berhasil.
    let mut consecutive_stale_streams: usize = 0;
    // v0.5.17 Masalah 2 (SelenCode `agent/usage_anchor.py`): jangkar token aktual terakhir dari provider
    // agar pemangkasan proaktif menyala berdasarkan ukuran riil, bukan hanya perkiraan kasar.
    let mut last_provider_prompt_tokens: usize = 0;
    let mut last_est_tokens_at_call: usize = 0;
    let mut last_raw_messages_est_at_call: usize = 0;
    // v0.5.19 Masalah 2 (desain internal SelenCode): landasan histeresis agar prune proaktif tidak
    // memotong prefiks berulang-ulang di setiap panggilan sehingga prompt cache provider tetap menempel.
    let mut proactive_prune_rearm_tokens: usize = 0;
    // v0.5.72: offset episodik pemangkasan gambar di dalam giliran aktif agar prefiks KV cache
    // tetap byte-identik saat membaca screenshot tanpa mutasi setiap 2 langkah.
    let mut active_turn_image_strip_offset: usize = 0;
    // v0.5.19 Masalah 1: pelacak pengulangan perintah verifikasi yang sudah hijau tanpa edit baru.
    let mut green_verify_dedup_hits: usize = 0;
    let mut verified_convergence_stop = false;
    // v0.5.20 Masalah 2: pengaman bacaan berulang di dalam `node_modules/`/vendor & panduan pemulihan config 1x.
    let mut vendor_reads_in_turn: usize = 0;
    let mut tooling_hint_injected = false;
    // Perbaikan 1 (v0.5.14 + v0.5.15): kesadaran anggaran langkah.
    // `max_steps == 0` berarti TANPA BATAS terstruktur (tidak ada pagu tersembunyi);
    // `max_steps > 0` berlaku sebagai pagu keras dengan checkpoint rasio + konvergensi tepat spesifikasi.
    let has_step_cap = max_steps > 0;
    let budget_ratio = ctx.guard.budget_warning_ratio.clamp(0.1, 0.95);
    let max_before_last = max_steps.saturating_sub(1).max(1);
    let checkpoint_step = if has_step_cap {
        ((max_steps as f64) * budget_ratio)
            .round()
            .clamp(1.0, max_before_last as f64) as usize
    } else {
        0
    };
    let convergence_step = if has_step_cap {
        compute_convergence_step(max_steps)
    } else {
        ctx.guard.no_edit_convergence_steps.max(1)
    };
    let mut budget_checkpoint_injected = false;
    let mut convergence_notice_injected = false;
    let mut incomplete_todo_nudges: usize = 0;
    let mut last_todo_nudge_tool_calls: usize = 0;
    let turn_requests_partial_stop = prompt_requests_partial_stop(user_prompt);
    let turn_requests_edit = mode == TurnMode::Execute && prompt_requests_file_change(user_prompt);
    // v0.5.49: bekukan blok rencana & direktif multi-tahap di awal giliran agar panggilan
    // `update_plan` di tengah giliran TIDAK memutasi `Role::System` (pesan #0).
    // v0.5.81 (adaptasi dsh `runtime-context.ts` + `tool-skill`): perubahan `env_facts`,
    // `active_plan`, maupun katalog skill diproyeksikan sebagai pesan `<system-reminder>`
    // ber-digest dengan semantik `supersedes` di EKOR percakapan sehingga prefiks KV cache
    // (`snapshot[0..N]`) tetap 100% byte-identik tanpa perlu workaround beku 12K token!
    let mut turn_frozen_plan_block: Option<String> = ctx
        .plan_state
        .lock()
        .ok()
        .and_then(|st| format_active_plan_for_injection(&st));
    let mut runtime_ctx_proj = RuntimeContextProjection::from_messages(messages);
    let initial_skill_catalog_digest: Option<String> = messages
        .first()
        .filter(|m| m.role == Role::System)
        .map(|m| m.plain_text())
        .and_then(|txt| {
            extract_available_skills_block(&txt)
                .map(SkillCatalogProjection::digest_catalog)
        });
    let mut skill_catalog_proj =
        SkillCatalogProjection::from_messages_and_initial(messages, initial_skill_catalog_digest.clone());
    let turn_inject_multistage_directive =
        large_multistage_turn && turn_frozen_plan_block.is_none();

    for step in 0usize.. {
        if has_step_cap && step >= max_steps {
            break;
        }
        // Masalah 1 (v0.5.37): penutupan checkpoint aman menjelang batas waktu giliran jam-dinding
        // (BUKAN max_steps!) agar giliran panjang tidak pernah mati senyap di pagu gateway 900s.
        if step > 0 {
            if let Some(deadline) = ctx.turn_deadline {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining <= std::time::Duration::from_secs(ctx.turn_wrapup_window_secs) {
                    is_time_budget_checkpoint = true;
                    forced_stop_reason = Some(format!(
                        "mendekati batas waktu giliran (sisa ~{} detik)",
                        remaining.as_secs()
                    ));
                    let info_note = format!(
                        "✦ Mendekati batas waktu giliran (sisa ~{} dtk) — menyimpan checkpoint & menyusun ringkasan penutup…",
                        remaining.as_secs()
                    );
                    match &ui {
                        Some(tx) => {
                            let _ = tx.send(UiEvent::Info(info_note)).await;
                        }
                        None => eprintln!("[selen] {info_note}"),
                    }
                    break;
                }
            }
        }
        // v0.5.75: hasil `skill_view` DIKECUALIKAN total dari pemangkasan dini maupun proaktif —
        // isi skill adalah instruksi kerja yang harus tetap utuh sepanjang giliran aktif dan menjaga
        // prefiks KV cache tetap byte-identik.
        let current_turn_start_idx = reanchor_current_turn_user_idx(messages);
        let mut pruned_now: usize = 0;
        // v0.5.17 Masalah 2 + v0.5.19 Masalah 2 + v0.5.38–v0.5.39 (port Hermes `reanchor_current_turn_user_idx`
        // + `_LEAN_TAIL_KEEP_TOOL_ROUNDS = 6` + `_LEAN_TAIL_DEMOTE_MIN_CHARS = 1_500`):
        // Pemangkasan proaktif 3-pass berdasarkan tekanan token riil, hanya menyala saat melewati
        // ambang pemicu DAN landasan rearm agar prefiks tetap stabil byte-identik di antara gelombang.
        if ctx.tool_budget.proactive_prune_tokens > 0 {
            let est_pre = analyze_token_breakdown(messages, &tools, registry.names().len()).total_tokens();
            // v0.5.72: pada `lean_resume`, `messages` mentah masih memuat ratusan pesan pra-resume
            // yang sudah diringkas di `snapshot`. Gunakan delta atas `last_raw_messages_est_at_call`
            // (bukan membandingkan `messages` mentah dengan `breakdown` snapshot!) agar prune tidak
            // menyala palsu saat snapshot baru 7k token.
            let anchored_tokens = if lean_resume {
                if last_provider_prompt_tokens > 0 {
                    last_provider_prompt_tokens
                        .saturating_add(est_pre.saturating_sub(last_raw_messages_est_at_call))
                } else {
                    let active_slice = current_turn_start_idx
                        .map(|ts| &messages[ts.min(messages.len())..])
                        .unwrap_or(messages.as_slice());
                    analyze_token_breakdown(active_slice, &tools, registry.names().len())
                        .total_tokens()
                }
            } else if last_provider_prompt_tokens > 0 {
                est_pre.max(
                    last_provider_prompt_tokens
                        .saturating_add(est_pre.saturating_sub(last_est_tokens_at_call)),
                )
            } else {
                est_pre
            };
            let proactive_trigger = proactive_prune_pressure_threshold(
                ctx.context_limit_tokens,
                provider_max_output_tokens,
                ctx.tool_budget.proactive_prune_tokens,
            );
            let effective_min_reclaim = cache_aware_proactive_min_reclaim(
                ctx.tool_budget.proactive_prune_min_reclaim_tokens,
                anchored_tokens,
                ctx.context_limit_tokens,
            );
            if anchored_tokens >= proactive_trigger
                && anchored_tokens >= proactive_prune_rearm_tokens
            {
                let pres = if let Some(ts) = current_turn_start_idx {
                    let mut p = proactive_prune_context_with_archive_protecting_turn(
                        messages,
                        &prune_dir,
                        anchored_tokens,
                        proactive_trigger,
                        effective_min_reclaim,
                        4,
                        false,
                        Some(ts),
                    );
                    if p.pruned_count == 0 && anchored_tokens >= proactive_trigger.saturating_mul(3) / 2 {
                        p = proactive_prune_context_with_archive_protecting_turn(
                            messages,
                            &prune_dir,
                            anchored_tokens,
                            proactive_trigger,
                            effective_min_reclaim,
                            2,
                            false,
                            Some(ts),
                        );
                    }
                    p
                } else {
                    // Fail-closed Hermes `prune:running_turn_unknown`: tidak ada baris User yang tersisa.
                    Default::default()
                };
                if pres.pruned_count > 0 {
                    pruned_now += pres.pruned_count;
                    dedup.clear_file_reads();
                    if let Ok(mut tracker) = ctx.read_tracker.lock() {
                        tracker.reset_generation();
                    }
                    let after_est =
                        analyze_token_breakdown(messages, &tools, registry.names().len())
                            .total_tokens();
                    // v0.5.20 Masalah 4 (desain internal SelenCode):
                    // landasan rearm penuh `after + max(reclaimed, proactive_trigger, min_reclaim)` agar
                    // pemangkasan bersifat episodik dan prefiks prompt cache tidak cepat patah ulang.
                    let runway = pres
                        .reclaimed_tokens
                        .max(proactive_trigger)
                        .max(ctx.tool_budget.proactive_prune_min_reclaim_tokens);
                    proactive_prune_rearm_tokens = after_est.saturating_add(runway);
                    last_provider_prompt_tokens =
                        last_provider_prompt_tokens.saturating_sub(pres.reclaimed_tokens);
                    last_est_tokens_at_call = after_est;
                    last_raw_messages_est_at_call = after_est;
                    // v0.5.41 (port Hermes `rewrite_pruned_rows_in_place` / `commit_compaction`):
                    // bila gelombang prune besar (>= 25 item) membersihkan riwayat panjang, tulis balik
                    // ke SQLite secara atomik agar resume berikutnya tidak mengulang pemangkasan ribuan baris!
                    if pres.pruned_count >= 25 {
                        if let (Some(store), Some(sid)) = (&ctx.store, &ctx.session_id) {
                            let _ = store.replace_session_messages(sid, messages);
                        }
                    }
                    let note = format!(
                        "✦ Prune proaktif konteks: {} item diringkas (~{} token dibebaskan, arsip tersimpan)",
                        pres.pruned_count, pres.reclaimed_tokens
                    );
                    match &ui {
                        Some(tx) => {
                            let _ = tx.send(UiEvent::Info(note)).await;
                        }
                        None => eprintln!("[selen] {note}"),
                    }
                }
            }
        }
        // Kompresi dua tahap: hanya ringkas jika MASIH > 50% sesudah Tahap 1 prune!
        // Kompresi dua tahap berbasis tekanan jendela konteks model aktif (`v0.5.76`, port Hermes
        // `_compute_threshold_tokens`): hanya menyala bila konteks riil melampaui 50% jendela efektif
        // (`limit - max_output_tokens`), tanpa angka mati `.min(200_000)`.
        let compaction_thresh = compaction_threshold_tokens_for_model(
            ctx.context_limit_tokens,
            provider_max_output_tokens,
            DEFAULT_COMPACTION_THRESHOLD_PERCENT,
        );
        let should_compact = if compaction_thresh == 0 {
            false
        } else if lean_resume {
            last_provider_prompt_tokens > compaction_thresh
        } else {
            estimate_tokens(messages) > compaction_thresh
        };
        if should_compact {
            match &ui {
                Some(tx) => {
                    let _ = tx
                        .send(UiEvent::Info("compaction dua tahap dijalankan".into()))
                        .await;
                }
                None => eprintln!("[selen] compaction dua tahap dijalankan"),
            }
            *messages = compact_messages_structured(messages);
            // v0.5.41 (port Hermes `commit_compaction`): simpan generasi pesan terkompresi secara
            // atomik ke SQLite agar `selen resume` berikutnya langsung ramping tanpa mengulang compaction!
            if let (Some(store), Some(sid)) = (&ctx.store, &ctx.session_id) {
                let _ = store.replace_session_messages(sid, messages);
            }
            proactive_prune_rearm_tokens = 0;
            active_turn_image_strip_offset = 0;
            last_provider_prompt_tokens = 0;
            last_est_tokens_at_call = 0;
            last_raw_messages_est_at_call = 0;
            dedup.clear_file_reads();
            // v0.5.75 (adaptasi Hermes `reset_skill_view_dedup`): compaction bisa menggusur
            // hasil `skill_view` lama — kosongkan cache dedup skill agar muat ulang berjalan bersih!
            loaded_skills_in_turn.clear();
            if let Ok(mut tracker) = ctx.read_tracker.lock() {
                tracker.reset_generation();
            }
        }
        // Provider dipindah ke task agar StreamEvent bisa dikonsumsi sambil jalan.
        // Bungkus dalam `AbortOnDrop` (v0.5.10 Perbaikan 1) agar saat giliran dibatalkan
        // (timeout / `/cancel` / interupsi), soket HTTPS provider LANGSUNG ditutup, bukan dibiarkan
        // menggantung ESTABLISHED di latar belakang!
        struct AbortOnDrop<T>(Option<tokio::task::JoinHandle<T>>);
        impl<T> Drop for AbortOnDrop<T> {
            fn drop(&mut self) {
                if let Some(h) = self.0.take() {
                    h.abort();
                }
            }
        }
        // v0.5.17 Masalah 1 + v0.5.34 + v0.5.37 Masalah 7:
        // Loop pemulihan panggilan API di dalam langkah yang sama (stream macet, putus jaringan,
        // 429/5xx, 413 overflow, serta tangga retry berjenjang untuk respons model kosong beruntun
        // dengan jejak audit `assistant_attempts` per percobaan ala DeepSeek Harness & deteksi
        // deterministic-empty + request-only retry nudge ala Hermes `turn_empty_response.py`).
        let mut api_retry_count: usize = 0;
        let mut overflow_compactions: usize = 0;
        let mut empty_reply_retries: usize = 0;
        let mut empty_retry_nudge = false;
        let mut empty_retry_slow_drop = false;
        let mut truncation_abort_kind: Option<&'static str> = None;
        let mut truncation_window_filled: Option<(usize, usize)> = None;
        let mut empty_attempt_sigs: Vec<(String, String, bool, bool)> = Vec::new();
        let empty_retry_limit = ctx.guard.empty_reply_max_retries;
        let mut call_reasoning: Option<(String, Option<String>)> = None;
        // v0.5.81 (adaptasi dsh `runtime-context.ts` & `tool-skill`):
        // 1. Proyeksikan fakta lingkungan (`env_facts`) & pembaruan rencana aktif ke pesan
        //    `<system-reminder>` ber-digest (`supersedes`) di EKOR `messages` HANYA bila berubah —
        //    tidak pernah memutasi `snapshot[0]`/`snapshot[1]` sehingga KV cache utuh 100%!
        {
            let mut durable_rt_sections: Vec<RuntimeContextSection> = Vec::new();
            if let Some(ef_block) = ctx
                .env_facts
                .lock()
                .ok()
                .and_then(|ef| ef.format_for_snapshot())
            {
                durable_rt_sections.push(RuntimeContextSection {
                    name: "env_facts".to_string(),
                    text: format!("--- Fakta Lingkungan Sesi Terverifikasi ---\n{ef_block}"),
                });
            }
            let live_plan_block = ctx
                .plan_state
                .lock()
                .ok()
                .and_then(|st| format_active_plan_for_injection(&st));
            if live_plan_block != turn_frozen_plan_block {
                if let Some(ref pb) = live_plan_block {
                    durable_rt_sections.push(RuntimeContextSection {
                        name: "active_plan".to_string(),
                        text: format!("--- Rencana Tahap Aktif (Diperbarui) ---\n{pb}"),
                    });
                }
            }
            if let Some(rt_msg) = runtime_ctx_proj.project(&durable_rt_sections) {
                persist_message(ctx, &rt_msg);
                messages.push(rt_msg);
            }
        }
        // 2. Proyeksikan pembaruan katalog skill durable ber-digest bila isi `<available_skills>`
        //    berubah di disk (mis. setelah `skill_create`/`skill_edit` atau pada resume sesi).
        if step > 0 || (had_prior_messages && !lean_resume && initial_skill_catalog_digest.is_some()) {
            let skill_idx_budget = ctx
                .skills
                .index_max_tokens
                .unwrap_or(crate::skills::SKILL_PROMPT_INDEX_DEFAULT_BUDGET_TOKENS);
            let live_installed = crate::skills::list_skills(&ctx.cwd);
            let live_eligible =
                crate::skills::filter_skills_for_index(&live_installed, &skill_filter_ctx);
            let live_skills_sec = if live_eligible.is_empty() {
                String::new()
            } else {
                crate::skills::format_skills_prompt_section(
                    &live_eligible,
                    &skill_filter_ctx,
                    skill_idx_budget,
                )
            };
            let live_catalog_body = extract_available_skills_block(&live_skills_sec)
                .unwrap_or(live_skills_sec.as_str());
            if !live_catalog_body.is_empty() || skill_catalog_proj.last_digest().is_some() {
                if let Some(cat_msg) = skill_catalog_proj.project_update(live_catalog_body) {
                    persist_message(ctx, &cat_msg);
                    messages.push(cat_msg);
                }
            }
        }
        let (reply, breakdown) = loop {
            // Perbaikan 1 (v0.5.7 & v0.5.11): untuk sesi RESUME, bangun snapshot ramping (system prompt
            // resume padat tanpa folder_map/katalog skill penuh + ringkas riwayat pra-resume) tanpa mengubah DB!
            let changed_files_sec =
                crate::tools::read_tracker::format_refreshed_files_snapshot_section(
                    &turn_read_statuses,
                    &turn_refreshed_files,
                    refresh_per_file_cap,
                    refresh_total_cap,
                );
            let mut snapshot = if lean_resume {
                let fresh_sys = build_fresh_system_prompt(
                    &tools,
                    &active_toolsets,
                    false,
                    true,
                    changed_files_sec.as_deref(),
                );
                build_resume_snapshot_with_read_status(
                    messages,
                    Some(&fresh_sys),
                    &turn_read_statuses,
                )
            } else {
                let mut snap = messages.clone();
                annotate_stale_reads_in_snapshot(&mut snap, &turn_read_statuses);
                snap
            };
            // v0.5.46 + v0.5.72: pangkas payload `Block::Image` base64 secara stabil terhadap KV cache —
            // gambar dari giliran sebelumnya selalu dipangkas sejak langkah 0, sementara gambar di dalam
            // giliran aktif dipertahankan utuh hingga >6 gambar lalu disapu secara episodik (sisakan 2).
            let _ = strip_old_images_cache_stable(
                &mut snapshot,
                &mut active_turn_image_strip_offset,
                6,
                2,
            );
            // Suntikan kondisional snapshot-only (v0.5.37 + v0.5.51 + v0.5.81):
            // - Bagian STABIL giliran (`extra_ws`, `turn_frozen_plan_block`, `pending_checkpoint`,
            //   `turn_inject_multistage_directive`, `status_only_turn`) tetap di prefiks `snapshot[0]`
            //   agar 100% byte-identik sepanjang giliran.
            // - Fakta dinamis durable (`env_facts`, `active_plan` berubah, katalog skill berubah)
            //   sudah diproyeksikan di ekor `messages` via `RuntimeContextProjection`/`SkillCatalogProjection`.
            // - Catatan efemeral `changed_files_sec` (pada non-lean_resume) ditempel di EKOR `snapshot`
            //   sebagai `<system-reminder>` (`supersedes`) tanpa memutasi `snapshot[0]`/`snapshot[1]`
            //   dan tanpa mencemari riwayat permanen `messages`!
            let mut cond_sections: Vec<String> = Vec::new();
            let extra_ws = ctx.extra_workspaces_snapshot();
            if !extra_ws.is_empty() {
                let list: Vec<String> = extra_ws.iter().map(|p| p.display().to_string()).collect();
                cond_sections.push(format!(
                    "--- Workspace Tambahan Terdeklarasi ---\nTool berkas (`read_file`, `edit_file`, `write_file`, `list_files`, `search_text`) sah mengakses folder berikut selain `cwd`: {}",
                    list.join(", ")
                ));
            }
            if overflow_compactions > 0 {
                turn_frozen_plan_block = ctx
                    .plan_state
                    .lock()
                    .ok()
                    .and_then(|st| format_active_plan_for_injection(&st));
            }
            if let Some(ref plan_block) = turn_frozen_plan_block {
                let mut sec = format!("--- Rencana Tahap Aktif ---\n{plan_block}");
                if continuation_turn {
                    sec.push_str(
                        "\n[LANJUTKAN DARI TODO] Teruskan langsung dari tahap [>]/[ ] berikutnya \
                         tanpa mengulang tahap [x] yang sudah selesai; perbarui status lewat `update_plan`.",
                    );
                }
                cond_sections.push(sec);
            } else if continuation_turn && pending_checkpoint.is_none() {
                cond_sections.push(
                    "[LANJUTKAN PEKERJAAN SEBELUMNYA] Pengguna meminta melanjutkan pekerjaan \
                     terakhir di sesi ini. Rujuk riwayat/berkas yang sudah ada, catat sisa langkah \
                     konkret lewat `update_plan` bila masih multi-langkah, lalu lanjutkan eksekusi \
                     langsung tanpa mengulang bagian yang sudah selesai."
                        .to_string(),
                );
            }
            if let Some(ref cp) = pending_checkpoint {
                let cp_clip: String = cp.summary.chars().take(1200).collect();
                cond_sections.push(format!(
                    "--- Checkpoint Giliran Sebelumnya (Sambung Dari Sini) ---\n{cp_clip}"
                ));
            }
            if turn_inject_multistage_directive {
                cond_sections.push(
                    "[DISIPLIN TUGAS BERTAHAP (WAJIB)] Pekerjaan ini terdeteksi besar/multi-tahap. \
                     WAJIB pecah dulu menjadi daftar tahap terlihat memakai `update_plan` (\"ini dulu, ini dulu\") \
                     sebelum eksekusi panjang, perbarui status tiap tahap (`in_progress` -> `done`), dan tutup \
                     setiap tahap dengan ringkasan singkat hasil tahap sebelum lanjut ke tahap berikut."
                        .to_string(),
                );
            }
            if status_only_turn {
                let bg_running = ctx.bg_manager.running_count();
                let mut status_directive = String::from(
                    "[DISIPLIN MELAPOR-DULU (PERTANYAAN STATUS)] Pengguna hanya menanyakan status/progres saat ini. \
                     JAWAB LANGSUNG dengan laporan ringkas keadaan terakhir (apa yang sudah selesai, tahap aktif saat ini, \
                     dan apa yang tersisa) TANPA menjalankan pekerjaan baru, edit berkas, atau perintah shell berat. \
                     Pekerjaan lanjutan HANYA dilakukan bila pengguna mengirim perintah lanjutan berikutnya.",
                );
                if bg_running > 0 {
                    status_directive.push_str(&format!(
                        "\nCatatan: ada {bg_running} proses latar aktif di `bg_manager` (boleh cek baca-saja via `bg_status`/`bg_output` bila perlu)."
                    ));
                }
                cond_sections.push(status_directive);
            }
            if !cond_sections.is_empty() {
                let extra_block = cond_sections.join("\n\n");
                if let Some(first_sys) = snapshot.first_mut().filter(|m| m.role == Role::System) {
                    if let Some(Block::Text(t)) = first_sys.content.first_mut() {
                        t.push_str("\n\n");
                        t.push_str(&extra_block);
                    } else {
                        first_sys.content.push(Block::Text(extra_block));
                    }
                } else {
                    snapshot.insert(0, Message::text(Role::System, extra_block));
                }
            }
            // Sisipkan perubahan berkas efemeral di EKOR snapshot (`supersedes`, v0.5.81)
            // agar prefiks KV cache `snapshot[0..N]` tetap utuh 100% dan `messages` tidak tercemar.
            if !lean_resume {
                if let Some(ref sec) = changed_files_sec {
                    if !sec.trim().is_empty() {
                        snapshot.push(Message::text(
                            Role::User,
                            format!(
                                "<system-reminder>\n[RUNTIME_CONTEXT:ephemeral=changed_files]\nKonteks berkas terkini (menggantikan pembacaan sebelumnya / supersedes):\n\n--- Perubahan Berkas Sejak Terakhir Dibaca ---\n{}\n</system-reminder>",
                                sec.trim()
                            ),
                        ));
                    }
                }
            }
            // PLAN_NOTE hanya disisipkan sementara pada snapshot giliran Plan (tidak
            // disimpan ke riwayat/DB) agar giliran Execute berikutnya tidak ikut
            // terlarang menulis.
            if mode == TurnMode::Plan {
                let pos = if snapshot.first().map(|m| m.role == Role::System).unwrap_or(false) {
                    1
                } else {
                    0
                };
                snapshot.insert(pos, Message::text(Role::System, PLAN_NOTE));
            }
            // Request-only retry nudge (tidak pernah disimpan ke riwayat `messages`/DB — acuan Hermes
            // `turn_empty_response.py::add_empty_response_retry_hint`) saat terjadi kosong beruntun >= 2.
            if empty_retry_nudge {
                let nudge_text = if empty_retry_slow_drop {
                    "[Lanjutkan — Pecah Jadi Modul Kecil] Respons sebelumnya terputus/kosong setelah jeda panjang \
                     (kemungkinan satu panggilan tool terlalu besar untuk batas idle stream/proxy). \
                     JANGAN menulis seluruh skrip panjang dalam satu panggilan tool; pecah menjadi beberapa file modul kecil \
                     (maks ~120–150 baris per panggilan tool) secara bertahap agar cepat, lengkap, dan tidak terputus."
                } else {
                    "[Lanjutkan] Respons sebelumnya kosong tanpa teks atau panggilan tool. \
                     Berikan jawaban langsung yang ringkas atau panggil tool yang diperlukan untuk melangkah maju."
                };
                snapshot.push(Message::text(Role::User, nudge_text.to_string()));
            } else if let Some(ref tool_nudge) = trunc_state.pending_tool_nudge {
                snapshot.push(Message::text(Role::User, tool_nudge.clone()));
            }
            // Tahap 0 — Instrumentasi rincian estimasi token per komponen dari snapshot AKTUAL yang dikirim!
            let breakdown = analyze_token_breakdown(&snapshot, &tools, registry.names().len());
            if api_retry_count == 0 && overflow_compactions == 0 && empty_reply_retries == 0 {
                if let Some(tx) = &ui {
                    let est = breakdown.total_tokens();
                    let pct = calc_context_pct(est, ctx.context_limit_tokens);
                    let _ = tx
                        .send(UiEvent::ContextInfo {
                            used_tokens: est,
                            limit_tokens: ctx.context_limit_tokens,
                        })
                        .await;
                    let _ = tx
                        .send(UiEvent::Step {
                            current: step + 1,
                            max: max_steps,
                            context_pct: pct,
                        })
                        .await;
                }
            }
            let call_started = std::time::Instant::now();
            let (tx, mut rx) = mpsc::channel::<StreamEvent>(128);
            let p = provider.clone();
            let tools_c = tools.clone();
            let max_out_override = trunc_state.ephemeral_max_output_tokens;
            let mut handle_guard = AbortOnDrop(Some(tokio::spawn(async move {
                p.stream_chat_with_max_tokens(&snapshot, &tools_c, tx, max_out_override)
                    .await
            })));
            call_reasoning = None;
            let mut printed = false;
            while let Some(ev) = rx.recv().await {
                match ev {
                    StreamEvent::Token(t) => match &ui {
                        Some(utx) => {
                            let _ = utx.send(UiEvent::Token(t)).await;
                        }
                        None => {
                            print!("{t}");
                            let _ = std::io::stdout().flush();
                            printed = true;
                        }
                    },
                    StreamEvent::Reasoning { content, signature } => {
                        if !content.is_empty() {
                            if let Some(utx) = &ui {
                                let _ = utx.send(UiEvent::ReasoningDelta(content.clone())).await;
                            }
                        }
                        match &mut call_reasoning {
                            Some((acc, sig)) => {
                                acc.push_str(&content);
                                if sig.is_none() && signature.is_some() {
                                    *sig = signature;
                                }
                            }
                            None => {
                                if !content.is_empty() || signature.is_some() {
                                    call_reasoning = Some((content, signature));
                                }
                            }
                        }
                    }
                }
            }
            let call_res = handle_guard
                .0
                .take()
                .expect("handle provider tersedia")
                .await
                .map_err(|e| anyhow::anyhow!("task provider panik: {e}"))
                .and_then(|r| r);
            if printed {
                println!();
            }
            match call_res {
                Ok(r) => {
                    consecutive_stale_streams = 0;
                    // v0.5.34 + v0.5.37 Masalah 7: Tangga retry berjenjang untuk langkah model kosong nol-konten
                    // dengan catatan `assistant_attempts` per percobaan (DeepSeek Harness `assistant/attempt`)
                    // + deteksi deterministic-empty & request-only retry nudge (Hermes `turn_empty_response.py`
                    // & `empty_response_guard.py`).
                    if is_empty_zero_content_reply(&r) {
                        let (served_opt, was_fb, _) = ctx
                            .router_telemetry
                            .as_ref()
                            .and_then(|t| t.lock().ok().map(|mut g| g.take_last_call_info()))
                            .unwrap_or((None, false, None));
                        let empty_model = served_opt
                            .as_deref()
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or_else(|| provider.model_name());
                        let fr_str = r.finish_reason.clone().unwrap_or_default();
                        let (act_in, act_out) = r
                            .usage
                            .map(|u| (u.input_tokens, u.output_tokens))
                            .unwrap_or((0, 0));
                        let usage_present = r.usage.is_some() && act_in > 0;
                        let zero_output = act_out == 0;
                        empty_attempt_sigs.push((
                            empty_model.to_string(),
                            fr_str.clone(),
                            usage_present,
                            zero_output,
                        ));
                        let det_empty = is_deterministic_empty_streak(&empty_attempt_sigs);
                        // Jika sudah mencapai batas retry ATAU deterministic-empty sudah dicoba dengan nudge,
                        // hentikan retry dan biarkan jalur terminal di bawah memasang penutup teraudit.
                        let can_retry = empty_reply_retries < empty_retry_limit
                            && !(det_empty && empty_retry_nudge);
                        if can_retry {
                            empty_reply_retries += 1;
                            let empty_kind = if was_fb { "fallback" } else { "main" };
                            persist_usage_kind(ctx, empty_model, r.usage, empty_kind);
                            // Jeda backoff berjenjang dengan jitter (0ms bila `api_retry_base_delay_ms == 0`).
                            let backoff_ms = if ctx.api_retry_base_delay_ms == 0 {
                                0
                            } else {
                                let tier_base = match empty_reply_retries {
                                    1 => (ctx.api_retry_base_delay_ms / 2).clamp(250, 1_000),
                                    2 => ctx.api_retry_base_delay_ms.min(2_500),
                                    _ => ctx.api_retry_base_delay_ms.saturating_mul(2).min(5_000),
                                };
                                jittered_backoff_ms(1, tier_base, 5_000)
                            };
                            let slow_drop = call_started.elapsed()
                                >= std::time::Duration::from_secs(45)
                                && fr_str.is_empty();
                            if slow_drop {
                                empty_retry_slow_drop = true;
                            }
                            let use_nudge_next =
                                empty_reply_retries >= 2 || det_empty || slow_drop;
                            empty_retry_nudge = use_nudge_next;
                            let detail_str = format!(
                                "attempt={empty_reply_retries}/{empty_retry_limit} model={empty_model} finish={fr_str} det_empty={det_empty} nudge_next={use_nudge_next} backoff_ms={backoff_ms}"
                            );
                            if let (Some(store), Some(sid)) = (&ctx.store, &ctx.session_id) {
                                let _ = store.record_call_token_metric(&crate::store::CallTokenMetric {
                                    session_id: sid.clone(),
                                    model: empty_model.to_string(),
                                    est_system_tokens: breakdown.system_tokens,
                                    est_tools_tokens: breakdown.tools_tokens,
                                    est_history_tokens: breakdown.conversation_tokens,
                                    est_tool_results_tokens: breakdown.tool_results_tokens,
                                    actual_input_tokens: act_in,
                                    actual_output_tokens: act_out,
                                    active_tools_count: breakdown.active_tools,
                                    pruned_count: pruned_now,
                                    deduped_count: last_step_deduped,
                                });
                                let _ = store.record_assistant_attempt(
                                    &crate::store::AssistantAttemptRecord {
                                        id: 0,
                                        session_id: sid.clone(),
                                        step_idx: step + 1,
                                        attempt_idx: empty_reply_retries,
                                        model: empty_model.to_string(),
                                        finish_reason: fr_str.clone(),
                                        input_tokens: act_in,
                                        output_tokens: act_out,
                                        outcome: "empty_retry".to_string(),
                                        backoff_ms,
                                        detail: detail_str.clone(),
                                        created_at: String::new(),
                                    },
                                );
                            }
                            if let Some(u) = r.usage {
                                turn_usage.input_tokens += u.input_tokens;
                                turn_usage.output_tokens += u.output_tokens;
                                turn_usage.cache_read_tokens += u.cache_read_tokens;
                                turn_usage.cache_write_tokens += u.cache_write_tokens;
                                have_usage = true;
                            }
                            ctx.sandbox.record_audit(
                                "empty_reply_retry",
                                &format!("session={sid_for_archive} step={}", step + 1),
                                true,
                                &detail_str,
                            );
                            let note = format!(
                                "{EMPTY_REPLY_RETRY_NOTE_PREFIX} (langkah {}) — mencoba ulang otomatis ({empty_reply_retries}/{empty_retry_limit})…",
                                step + 1
                            );
                            match &ui {
                                Some(tx) => {
                                    let _ = tx.send(UiEvent::Info(note)).await;
                                }
                                None => eprintln!("[selen] {note}"),
                            }
                            if backoff_ms > 0 {
                                tokio::time::sleep(std::time::Duration::from_millis(backoff_ms))
                                    .await;
                            }
                            continue;
                        }
                    } else if empty_reply_retries > 0 {
                        // Pemulihan berhasil setelah 1+ percobaan kosong — catat bukti `empty_recovered`!
                        if let (Some(store), Some(sid)) = (&ctx.store, &ctx.session_id) {
                            let (act_in, act_out) = r
                                .usage
                                .map(|u| (u.input_tokens, u.output_tokens))
                                .unwrap_or((0, 0));
                            let _ = store.record_assistant_attempt(
                                &crate::store::AssistantAttemptRecord {
                                    id: 0,
                                    session_id: sid.clone(),
                                    step_idx: step + 1,
                                    attempt_idx: empty_reply_retries + 1,
                                    model: provider.model_name().to_string(),
                                    finish_reason: r.finish_reason.clone().unwrap_or_default(),
                                    input_tokens: act_in,
                                    output_tokens: act_out,
                                    outcome: "empty_recovered".to_string(),
                                    backoff_ms: 0,
                                    detail: format!(
                                        "pulih sesudah {empty_reply_retries} retry (nudge={empty_retry_nudge})"
                                    ),
                                    created_at: String::new(),
                                },
                            );
                        }
                    }
                    // v0.5.71 (adaptasi penuh Hermes `turn_truncation.py` + `turn_tool_validation.py` + `repetition_guard.py`):
                    // 1. Tool call terpotong (`finish_reason=length` atau `_raw` JSON putus termasuk saat router
                    //    menyamarkan `length` -> `tool_calls`): JANGAN tutup giliran! Batalkan tool call secara utuh,
                    //    naikkan `max_output_tokens` otomatis di dalam giliran (`boosted_output_cap`), dan kirim
                    //    instruksi korektif yang MENINGKAT (<=400 -> <=250 -> <=150 -> <=100 baris) hingga 4x.
                    // 2. Teks terpotong: penjaga luapan konteks (<512 sisa), kehabisan reasoning (0 teks tampak),
                    //    dan repetition guard (`is_repetition_dominated`); bila aman, lanjutkan maks 4x via nudge
                    //    sintetis lalu collapse & dedupe sambungan menjadi 1 pesan utuh.
                    if has_truncated_tool_call(&r) {
                        let (act_in, act_out) = r
                            .usage
                            .map(|u| (u.input_tokens, u.output_tokens))
                            .unwrap_or((0, 0));
                        let fr_str = r.finish_reason.clone().unwrap_or_else(|| "length".into());
                        let trunc_names: Vec<String> = r
                            .tool_calls
                            .iter()
                            .map(|c| {
                                if let Some(p) = c.args.get("path").and_then(|v| v.as_str()) {
                                    format!("{}({p})", c.name)
                                } else {
                                    c.name.clone()
                                }
                            })
                            .collect();
                        if trunc_state.consecutive_tool_truncations_without_progress
                            < crate::agent::truncation::MAX_TRUNCATED_TOOL_CALL_RETRIES
                        {
                            trunc_state.truncated_tool_call_retries += 1;
                            trunc_state.consecutive_tool_truncations_without_progress += 1;
                            let attempt_n =
                                trunc_state.consecutive_tool_truncations_without_progress;
                            let base_cap = provider.configured_max_output_tokens();
                            let boosted = crate::agent::truncation::boosted_output_cap(
                                base_cap,
                                trunc_state.ephemeral_max_output_tokens,
                                attempt_n,
                                None,
                            );
                            trunc_state.ephemeral_max_output_tokens = Some(boosted);
                            trunc_state.auto_boost_count += 1;
                            trunc_state.pending_tool_nudge = Some(
                                crate::agent::truncation::build_escalating_tool_truncation_nudge(
                                    attempt_n,
                                    &trunc_names,
                                    boosted,
                                ),
                            );
                            if let Some(u) = r.usage {
                                turn_usage.input_tokens += u.input_tokens;
                                turn_usage.output_tokens += u.output_tokens;
                                turn_usage.cache_read_tokens += u.cache_read_tokens;
                                turn_usage.cache_write_tokens += u.cache_write_tokens;
                                have_usage = true;
                            }
                            persist_usage_kind(ctx, provider.model_name(), r.usage, "main");
                            if let (Some(store), Some(sid)) = (&ctx.store, &ctx.session_id) {
                                let _ = store.record_assistant_attempt(
                                    &crate::store::AssistantAttemptRecord {
                                        id: 0,
                                        session_id: sid.clone(),
                                        step_idx: step + 1,
                                        attempt_idx: attempt_n,
                                        model: provider.model_name().to_string(),
                                        finish_reason: fr_str,
                                        input_tokens: act_in,
                                        output_tokens: act_out,
                                        outcome: "length_tool_retry".to_string(),
                                        backoff_ms: 0,
                                        detail: format!(
                                            "auto-recovery tool-call terpotong ({attempt_n}/{}, max_output_tokens otomatis -> {boosted})",
                                            crate::agent::truncation::MAX_TRUNCATED_TOOL_CALL_RETRIES
                                        ),
                                        created_at: String::new(),
                                    },
                                );
                            }
                            let note = format!(
                                "✦ Tool call terpotong batas output (langkah {}) — menaikkan pagu otomatis ke {boosted} token & memecah jadi bagian lebih kecil ({attempt_n}/{})…",
                                step + 1,
                                crate::agent::truncation::MAX_TRUNCATED_TOOL_CALL_RETRIES
                            );
                            match &ui {
                                Some(tx) => {
                                    let _ = tx.send(UiEvent::Info(note)).await;
                                }
                                None => eprintln!("[selen] {note}"),
                            }
                            continue;
                        }
                        trunc_state.pending_tool_nudge = None;
                        break (r, breakdown);
                    }

                    if r.tool_calls.is_empty()
                        && is_output_length_truncated(r.finish_reason.as_deref())
                    {
                        let prompt_toks = r
                            .usage
                            .map(|u| u.input_tokens as usize)
                            .filter(|&n| n > 0)
                            .unwrap_or_else(|| breakdown.total_tokens());
                        // Penjaga 1: prompt sudah memenuhi jendela konteks (<512 sisa) -> jangan lanjutkan!
                        if let Some(wf) = crate::agent::truncation::prompt_filled_context_window(
                            prompt_toks,
                            ctx.context_limit_tokens,
                        ) {
                            if !r.text.trim().is_empty() {
                                trunc_state.text_fragments.push(r.text.clone());
                            }
                            truncation_window_filled = Some(wf);
                            truncation_abort_kind = Some("window_filled");
                            break (r, breakdown);
                        }
                        // Penjaga 2: kehabisan pagu oleh reasoning / nol teks tampak -> penutupan jujur langsung!
                        if r.text.trim().is_empty() {
                            truncation_abort_kind = Some("thinking_exhausted");
                            break (r, breakdown);
                        }
                        // Penjaga 3: fragmen didominasi pengulangan -> hentikan, jangan lanjutkan!
                        if crate::agent::truncation::is_repetition_dominated(&r.text) {
                            truncation_abort_kind = Some("repetition_dominated");
                            break (r, breakdown);
                        }
                        // Kelanjutan teks terpotong (maks 4x, adaptasi Hermes `_continue_text`).
                        trunc_state.text_fragments.push(r.text.clone());
                        if trunc_state.text_continuation_retries
                            < crate::agent::truncation::MAX_TEXT_CONTINUATION_RETRIES
                        {
                            trunc_state.text_continuation_retries += 1;
                            let n = trunc_state.text_continuation_retries;
                            let base_cap = provider.configured_max_output_tokens();
                            let boosted = crate::agent::truncation::boosted_output_cap(
                                base_cap,
                                trunc_state.ephemeral_max_output_tokens,
                                n,
                                None,
                            );
                            trunc_state.ephemeral_max_output_tokens = Some(boosted);
                            trunc_state.auto_boost_count += 1;
                            let (act_in, act_out) = r
                                .usage
                                .map(|u| (u.input_tokens, u.output_tokens))
                                .unwrap_or((0, 0));
                            let fr_str =
                                r.finish_reason.clone().unwrap_or_else(|| "length".into());
                            if let Some(u) = r.usage {
                                turn_usage.input_tokens += u.input_tokens;
                                turn_usage.output_tokens += u.output_tokens;
                                turn_usage.cache_read_tokens += u.cache_read_tokens;
                                turn_usage.cache_write_tokens += u.cache_write_tokens;
                                have_usage = true;
                            }
                            persist_usage_kind(ctx, provider.model_name(), r.usage, "main");
                            if let (Some(store), Some(sid)) = (&ctx.store, &ctx.session_id) {
                                let _ = store.record_assistant_attempt(
                                    &crate::store::AssistantAttemptRecord {
                                        id: 0,
                                        session_id: sid.clone(),
                                        step_idx: step + 1,
                                        attempt_idx: n,
                                        model: provider.model_name().to_string(),
                                        finish_reason: fr_str,
                                        input_tokens: act_in,
                                        output_tokens: act_out,
                                        outcome: "length_text_continue".to_string(),
                                        backoff_ms: 0,
                                        detail: format!(
                                            "kelanjutan teks otomatis ({n}/{}, max_output_tokens -> {boosted})",
                                            crate::agent::truncation::MAX_TEXT_CONTINUATION_RETRIES
                                        ),
                                        created_at: String::new(),
                                    },
                                );
                            }
                            // Jejak sementara di memori saja (TIDAK disimpan ke SQLite); diruntuhkan
                            // oleh `collapse_continuation_trail` ketika tuntas atau mencapai pagu 4x.
                            messages.push(Message::text(Role::Assistant, r.text.clone()));
                            messages.push(Message::text(
                                Role::User,
                                crate::agent::truncation::build_text_continuation_nudge(n),
                            ));
                            let note = format!(
                                "✦ Teks menyentuh batas output — melanjutkan otomatis ({n}/{})…",
                                crate::agent::truncation::MAX_TEXT_CONTINUATION_RETRIES
                            );
                            match &ui {
                                Some(tx) => {
                                    let _ = tx.send(UiEvent::Info(note)).await;
                                }
                                None => eprintln!("[selen] {note}"),
                            }
                            continue;
                        }
                        truncation_abort_kind = Some("text_ceiling");
                        break (r, breakdown);
                    }

                    trunc_state.pending_tool_nudge = None;
                    break (r, breakdown);
                }
                Err(err) => {
                    let err_str = err.to_string();
                    match classify_turn_api_error(&err_str) {
                        TurnApiErrorKind::NonRetryable => return Err(err),
                        TurnApiErrorKind::ContextOverflow => {
                            if overflow_compactions >= 2 {
                                return Err(err);
                            }
                            overflow_compactions += 1;
                            let em = proactive_prune_context_with_archive(
                                messages,
                                &prune_dir,
                                usize::MAX,
                                1,
                                0,
                                2,
                                true,
                            );
                            pruned_now += em.pruned_count;
                            if em.pruned_count == 0 {
                                *messages = compact_messages_structured(messages);
                                loaded_skills_in_turn.clear();
                                proactive_prune_rearm_tokens = 0;
                                active_turn_image_strip_offset = 0;
                                if let (Some(store), Some(sid)) = (&ctx.store, &ctx.session_id) {
                                    let _ = store.replace_session_messages(sid, messages);
                                }
                            } else if em.pruned_count >= 25 {
                                if let (Some(store), Some(sid)) = (&ctx.store, &ctx.session_id) {
                                    let _ = store.replace_session_messages(sid, messages);
                                }
                            }
                            dedup.clear_file_reads();
                            if let Ok(mut tracker) = ctx.read_tracker.lock() {
                                tracker.reset_generation();
                            }
                            let note = format!(
                                "✦ Konteks melebihi batas provider — meringkas {} item & mencoba ulang otomatis ({overflow_compactions}/2)…",
                                em.pruned_count
                            );
                            match &ui {
                                Some(tx) => {
                                    let _ = tx.send(UiEvent::Info(note)).await;
                                }
                                None => eprintln!("[selen] {note}"),
                            }
                            continue;
                        }
                        TurnApiErrorKind::StreamStaleOrDrop => {
                            consecutive_stale_streams += 1;
                            if consecutive_stale_streams >= STALE_STREAM_GIVEUP_LIMIT {
                                return Err(anyhow::anyhow!(
                                    "Provider tidak merespons / stream macet {consecutive_stale_streams}x beruntun — panggilan dihentikan agar tidak macet tanpa akhir (penyebab terakhir: {err_str})"
                                ));
                            }
                            if api_retry_count >= ctx.api_max_retries {
                                return Err(err);
                            }
                            api_retry_count += 1;
                            // Diet darurat sebelum retry agar payload ulang lebih ringan bagi proxy/9Router!
                            let em = proactive_prune_context_with_archive(
                                messages,
                                &prune_dir,
                                breakdown.total_tokens(),
                                1,
                                0,
                                2,
                                true,
                            );
                            if em.pruned_count > 0 {
                                pruned_now += em.pruned_count;
                                dedup.clear_file_reads();
                                if let Ok(mut tracker) = ctx.read_tracker.lock() {
                                    tracker.reset_generation();
                                }
                                if em.pruned_count >= 25 {
                                    if let (Some(store), Some(sid)) = (&ctx.store, &ctx.session_id) {
                                        let _ = store.replace_session_messages(sid, messages);
                                    }
                                }
                            }
                            let delay_ms = jittered_backoff_ms(
                                api_retry_count,
                                ctx.api_retry_base_delay_ms,
                                30_000,
                            );
                            let prune_suffix = if em.pruned_count > 0 {
                                format!(", {} item konteks diringkas", em.pruned_count)
                            } else {
                                String::new()
                            };
                            let note = format!(
                                "✦ Stream provider macet/terputus — mencoba ulang otomatis ({api_retry_count}/{}{prune_suffix}) dalam {:.1} dtk…",
                                ctx.api_max_retries,
                                delay_ms as f64 / 1000.0
                            );
                            match &ui {
                                Some(tx) => {
                                    let _ = tx.send(UiEvent::Info(note)).await;
                                }
                                None => eprintln!("[selen] {note}"),
                            }
                            if delay_ms > 0 {
                                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                            }
                            continue;
                        }
                        TurnApiErrorKind::TransientServerOrRateLimit => {
                            if api_retry_count >= ctx.api_max_retries {
                                return Err(err);
                            }
                            api_retry_count += 1;
                            let delay_ms = jittered_backoff_ms(
                                api_retry_count,
                                ctx.api_retry_base_delay_ms,
                                30_000,
                            );
                            let note = format!(
                                "✦ Provider sibuk/sementara gagal — mencoba ulang otomatis ({api_retry_count}/{}) dalam {:.1} dtk…",
                                ctx.api_max_retries,
                                delay_ms as f64 / 1000.0
                            );
                            match &ui {
                                Some(tx) => {
                                    let _ = tx.send(UiEvent::Info(note)).await;
                                }
                                None => eprintln!("[selen] {note}"),
                            }
                            if delay_ms > 0 {
                                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                            }
                            continue;
                        }
                    }
                }
            }
        };
        if let Some(u) = reply.usage {
            if u.input_tokens > 0 {
                last_provider_prompt_tokens = u.input_tokens as usize;
                last_est_tokens_at_call = breakdown.total_tokens();
                last_raw_messages_est_at_call =
                    analyze_token_breakdown(messages, &tools, registry.names().len())
                        .total_tokens();
            }
        }
        // BAGIAN 1 (#4 & #5): catat model aktual yang melayani panggilan & beri tahu user 1x per perpindahan fallback.
        let (served_model_opt, was_fallback, fallback_notice) = ctx
            .router_telemetry
            .as_ref()
            .and_then(|t| t.lock().ok().map(|mut g| g.take_last_call_info()))
            .unwrap_or((None, false, None));
        let actual_model = served_model_opt
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| provider.model_name());
        if was_fallback {
            if let Some(notice) = fallback_notice {
                if last_announced_fallback_model.as_deref() != Some(actual_model) {
                    last_announced_fallback_model = Some(actual_model.to_string());
                    match &ui {
                        Some(tx) => {
                            let _ = tx.send(UiEvent::Info(notice)).await;
                        }
                        None => eprintln!("[selen] {notice}"),
                    }
                }
            }
        }
        let usage_kind = if was_fallback { "fallback" } else { "main" };
        persist_usage_kind(ctx, actual_model, reply.usage, usage_kind);
        // Tahap 0 — Catat rincian token per panggilan API ke SQLite `call_token_metrics`.
        if let (Some(store), Some(sid)) = (&ctx.store, &ctx.session_id) {
            let (act_in, act_out) = reply
                .usage
                .map(|u| (u.input_tokens, u.output_tokens))
                .unwrap_or((0, 0));
            let _ = store.record_call_token_metric(&crate::store::CallTokenMetric {
                session_id: sid.clone(),
                model: actual_model.to_string(),
                est_system_tokens: breakdown.system_tokens,
                est_tools_tokens: breakdown.tools_tokens,
                est_history_tokens: breakdown.conversation_tokens,
                est_tool_results_tokens: breakdown.tool_results_tokens,
                actual_input_tokens: act_in,
                actual_output_tokens: act_out,
                active_tools_count: breakdown.active_tools,
                pruned_count: pruned_now,
                deduped_count: last_step_deduped,
            });
        }
        last_step_deduped = 0;
        turn_llm_calls = turn_llm_calls.saturating_add(1);
        if let Some(u) = reply.usage {
            turn_usage.input_tokens += u.input_tokens;
            turn_usage.output_tokens += u.output_tokens;
            turn_usage.cache_read_tokens += u.cache_read_tokens;
            turn_usage.cache_write_tokens += u.cache_write_tokens;
            have_usage = true;
        }
        let mut reply = reply;
        // Bila sebelumnya ada kelanjutan teks terpotong dan panggilan kali ini berakhir normal
        // (`finish_reason != length`), gabungkan seluruh fragmen + dedupe sambungan dan bersihkan
        // jejak nudge sintetis dari `messages` sebelum disimpan ke SQLite!
        if truncation_abort_kind.is_none()
            && reply.tool_calls.is_empty()
            && !trunc_state.text_fragments.is_empty()
        {
            if !reply.text.is_empty() {
                trunc_state.text_fragments.push(reply.text.clone());
            }
            let stitched = crate::agent::truncation::collapse_continuation_trail(
                messages,
                turn_user_msg_idx + 1,
                &trunc_state.text_fragments,
            );
            trunc_state.text_fragments.clear();
            reply.text = stitched;
        }
        last_text = reply.text.clone();

        // Masalah 2 (v0.5.18) + v0.5.71: JANGAN pernah mengakhiri giliran secara DIAM ataupun
        // mengeksekusi tool call terpotong; kini hanya dicapai bila pemulihan otomatis habis atau
        // penjaga (luapan konteks, kehabisan reasoning, repetition loop) memutus demi keamanan.
        let truncated_tool = has_truncated_tool_call(&reply);
        let length_cut_final = truncation_abort_kind.is_some()
            || (reply.tool_calls.is_empty()
                && is_output_length_truncated(reply.finish_reason.as_deref()));
        let empty_silent_final = reply.tool_calls.is_empty() && reply.text.trim().is_empty();
        if truncated_tool || length_cut_final || empty_silent_final {
            let trunc_names: Vec<String> = reply
                .tool_calls
                .iter()
                .map(|c| {
                    if let Some(p) = c.args.get("path").and_then(|v| v.as_str()) {
                        format!("{}({p})", c.name)
                    } else {
                        c.name.clone()
                    }
                })
                .collect();
            let closing_text = if truncation_abort_kind == Some("window_filled") {
                let partial = crate::agent::truncation::collapse_continuation_trail(
                    messages,
                    turn_user_msg_idx + 1,
                    &trunc_state.text_fragments,
                );
                trunc_state.text_fragments.clear();
                let (pt, cl) = truncation_window_filled.unwrap_or((0, ctx.context_limit_tokens));
                crate::agent::truncation::build_context_window_filled_closing_message(
                    OUTPUT_TRUNCATION_HEADER,
                    pt,
                    cl,
                    &partial,
                )
            } else if truncation_abort_kind == Some("repetition_dominated") {
                let _ = crate::agent::truncation::collapse_continuation_trail(
                    messages,
                    turn_user_msg_idx + 1,
                    &[],
                );
                trunc_state.text_fragments.clear();
                crate::agent::truncation::build_repetition_abort_closing_message(
                    OUTPUT_TRUNCATION_HEADER,
                    &corrector.edited_files,
                )
            } else if truncation_abort_kind == Some("thinking_exhausted") {
                let _ = crate::agent::truncation::collapse_continuation_trail(
                    messages,
                    turn_user_msg_idx + 1,
                    &[],
                );
                trunc_state.text_fragments.clear();
                let had_reasoning = call_reasoning
                    .as_ref()
                    .map(|(rc, _)| !rc.trim().is_empty())
                    .unwrap_or(false);
                crate::agent::truncation::build_thinking_exhausted_closing_message(
                    OUTPUT_TRUNCATION_HEADER,
                    reply.finish_reason.as_deref(),
                    &corrector.edited_files,
                    had_reasoning,
                )
            } else if truncation_abort_kind == Some("text_ceiling") {
                let stitched = crate::agent::truncation::collapse_continuation_trail(
                    messages,
                    turn_user_msg_idx + 1,
                    &trunc_state.text_fragments,
                );
                trunc_state.text_fragments.clear();
                if stitched.is_empty() {
                    crate::agent::truncation::build_thinking_exhausted_closing_message(
                        OUTPUT_TRUNCATION_HEADER,
                        reply.finish_reason.as_deref(),
                        &corrector.edited_files,
                        true,
                    )
                } else {
                    stitched
                }
            } else if truncated_tool || length_cut_final {
                build_output_truncation_closing_message(
                    reply.finish_reason.as_deref(),
                    &trunc_names,
                    &corrector.edited_files,
                    &reply.text,
                )
            } else {
                let total_attempts = empty_reply_retries + 1;
                let fr_str = reply.finish_reason.clone().unwrap_or_default();
                let (act_in, act_out) = reply
                    .usage
                    .map(|u| (u.input_tokens, u.output_tokens))
                    .unwrap_or((0, 0));
                let term_detail = format!(
                    "terminal setelah {total_attempts} percobaan ({empty_reply_retries} retry, model={actual_model}, finish={fr_str})"
                );
                if let (Some(store), Some(sid)) = (&ctx.store, &ctx.session_id) {
                    let _ = store.record_assistant_attempt(&crate::store::AssistantAttemptRecord {
                        id: 0,
                        session_id: sid.clone(),
                        step_idx: step + 1,
                        attempt_idx: total_attempts,
                        model: actual_model.to_string(),
                        finish_reason: fr_str.clone(),
                        input_tokens: act_in,
                        output_tokens: act_out,
                        outcome: "empty_terminal".to_string(),
                        backoff_ms: 0,
                        detail: term_detail.clone(),
                        created_at: String::new(),
                    });
                }
                ctx.sandbox.record_audit(
                    "empty_reply_terminal",
                    &format!("session={sid_for_archive} step={}", step + 1),
                    false,
                    &term_detail,
                );
                let applied = if corrector.edited_files.is_empty() {
                    "belum ada perubahan berkas".to_string()
                } else {
                    corrector.edited_files.join(", ")
                };
                format!(
                    "[Respons model kosong] Model tidak menghasilkan teks maupun aksi tool pada langkah ini.\n\
                     - Jejak percobaan: {total_attempts} percobaan pada `{actual_model}` (finish_reason=`{}`)\n\
                     - Sudah diterapkan di giliran ini: {applied}",
                    if fr_str.is_empty() { "-" } else { fr_str.as_str() }
                )
            };
            let delta_to_emit = if !reply.text.trim().is_empty()
                && closing_text.starts_with(reply.text.trim())
            {
                let suffix = closing_text[reply.text.trim().len()..].to_string();
                if suffix.is_empty() {
                    None
                } else {
                    Some(suffix)
                }
            } else {
                Some(closing_text.clone())
            };
            let closing_msg = Message::text(Role::Assistant, closing_text.clone());
            persist_message(ctx, &closing_msg);
            messages.push(closing_msg);
            if let Some(emit_txt) = delta_to_emit {
                match &ui {
                    Some(tx) => {
                        let _ = tx.send(UiEvent::Token(emit_txt)).await;
                    }
                    None => println!("{}", emit_txt.trim()),
                }
            }
            if let Some(cp_id) = turn_checkpoint_id {
                if corrector.edited_files.is_empty() {
                    if let Ok(mut st) = ctx.undo_stack.lock() {
                        st.discard_empty_checkpoint(cp_id);
                    }
                }
            }
            if let Some(tx) = &ui {
                let _ = tx
                    .send(UiEvent::TurnDone {
                        usage: have_usage.then_some(turn_usage),
                    })
                    .await;
            }
            return Ok((closing_text, have_usage.then_some(turn_usage)));
        }

        // Perbaikan 2 (v0.5.11) — Gerbang Skill di level loop harness (bukan sekadar kalimat prompt!):
        // Bila tugas tergolong debugging/TDD dan model mencoba menjalankan aksi pengubah berkas
        // (`edit_file`/`write_file`/`lsp_rename`) SEBELUM memuat skill yang cocok, tahan aksi pengubah
        // (disk belum tersentuh), jalankan `skill_view` salinan kerja ringkas di harness, rekam pasangan
        // `ToolUse`/`ToolResult` yang sah ke riwayat + DB, lalu lanjutkan langkah berikutnya.
        if let Some(req_sk) = required_skill.as_deref() {
            let attempts_mutation = reply
                .tool_calls
                .iter()
                .any(|c| is_file_mutating_tool(&c.name));
            let loads_req_in_batch = reply.tool_calls.iter().any(|c| {
                c.name == "skill_view"
                    && c.args
                        .get("name")
                        .and_then(|v| v.as_str())
                        .map(|n| n.eq_ignore_ascii_case(req_sk))
                        .unwrap_or(false)
            });
            if attempts_mutation
                && !loads_req_in_batch
                && !loaded_skills_in_turn
                    .keys()
                    .any(|k| k.skill_lower == req_sk && k.ref_path.is_none())
                && !skill_gate_fired
            {
                if let Some(sv_tool) = registry.get("skill_view") {
                    skill_gate_fired = true;
                    let gate_call_id = format!("gate_skill_{}", step + 1);
                    let gate_args = serde_json::json!({ "name": req_sk });
                    let preview_arg = prepare_tool_preview(
                        "skill_view",
                        &gate_args,
                        ctx.tool_preview_length,
                    );
                    match &ui {
                        Some(tx) => {
                            let _ = tx
                                .send(UiEvent::ToolStart {
                                    name: "skill_view".into(),
                                    args: preview_arg.clone(),
                                })
                                .await;
                        }
                        None => eprintln!(
                            "[tool] {}",
                            format_tool_event_from_preview("skill_view", &preview_arg)
                        ),
                    }
                    let gate_meta = crate::tools::skill::render_skill_view_with_meta(
                        &ctx.cwd, req_sk, None, 1,
                    );
                    let (mut sv_out, sv_err) = match sv_tool.run(gate_args.clone(), ctx).await {
                        Ok(out) => (redact_secrets(&out), false),
                        Err(e) => (redact_secrets(&format!("ERROR: {e}")), true),
                    };
                    if !sv_err {
                        let req_low = req_sk.trim().to_ascii_lowercase();
                        let (fc, dc, pag, pt, tp, fp) = match &gate_meta {
                            Ok(m) => (
                                m.file_chars,
                                m.delivered_chars,
                                m.paginated,
                                m.part,
                                m.total_parts,
                                m.fingerprint.clone(),
                            ),
                            Err(_) => {
                                let c = sv_out.chars().count();
                                (
                                    c,
                                    c,
                                    false,
                                    1,
                                    1,
                                    crate::tools::skill::skill_content_fingerprint(&sv_out),
                                )
                            }
                        };
                        loaded_skills_in_turn.insert(
                            LoadedSkillKey {
                                skill_lower: req_low,
                                ref_path: None,
                                part: pt,
                            },
                            LoadedSkillEntry {
                                fingerprint: fp,
                                file_chars: fc,
                                paginated: pag,
                                total_parts: tp,
                            },
                        );
                        if let (Some(store), Some(sid)) = (&ctx.store, &ctx.session_id) {
                            let _ = store.record_skill_load_detailed(
                                sid,
                                req_sk,
                                "gate",
                                surface_name,
                                None,
                                false,
                                fc,
                                dc,
                                pag,
                                pt,
                                tp,
                            );
                        }
                        let gate_note = if req_sk.eq_ignore_ascii_case("frontend-design") {
                            "\n\n[Gerbang Skill Harness] Aksi ubah berkas ditahan sebelum skill desain UI ini dimuat. \
                             Ikuti panduan desain, tipografi, dan tata letak di atas terlebih dahulu, lalu lanjutkan penulisan berkas."
                        } else {
                            "\n\n[Gerbang Skill Harness] Aksi ubah berkas ditahan sebelum skill ini dimuat. \
                             Ikuti prosedur investigasi/tes di atas terlebih dahulu, lalu lanjutkan perubahan berkas."
                        };
                        sv_out.push_str(gate_note);
                    }
                    let gate_asst = Message {
                        role: Role::Assistant,
                        content: vec![Block::ToolUse {
                            id: gate_call_id.clone(),
                            name: "skill_view".into(),
                            args: gate_args,
                        }],
                    };
                    persist_message(ctx, &gate_asst);
                    messages.push(gate_asst);
                    let gate_tool = Message {
                        role: Role::Tool,
                        content: vec![Block::ToolResult {
                            id: gate_call_id,
                            content: sv_out.clone(),
                            is_error: sv_err,
                        }],
                    };
                    persist_message(ctx, &gate_tool);
                    messages.push(gate_tool);
                    turn_actions.push(ToolActionEvent {
                        name: "skill_view".into(),
                        preview: preview_arg,
                        is_error: sv_err,
                        error_reason: sv_err.then(|| short_error_reason(&sv_out)),
                    });
                    tool_calls_executed += 1;
                    if let Some(tx) = &ui {
                        let _ = tx
                            .send(UiEvent::ToolDone {
                                name: "skill_view".into(),
                                summary: summarize(&sv_out, 200),
                                is_error: sv_err,
                            })
                            .await;
                    }
                    continue;
                }
            }
        }

        // Rekonstruksi pesan assistant (teks + reasoning aktif + tool_use).
        // v0.5.50: simpan `Block::Reasoning` bila langkah ini memanggil tool (agar DeepSeek-R1/Kimi/Gemini
        // mempertahankan reasoning_content & thought_signature di dalam giliran aktif).
        let mut blocks: Vec<Block> = Vec::new();
        if !reply.tool_calls.is_empty() {
            if let Some((rc, rsig)) = call_reasoning.take() {
                if !rc.trim().is_empty() || rsig.is_some() {
                    blocks.push(Block::Reasoning {
                        content: rc,
                        signature: rsig,
                    });
                }
            }
        }
        if !reply.text.is_empty() {
            blocks.push(Block::Text(reply.text.clone()));
        }
        for c in &reply.tool_calls {
            blocks.push(Block::ToolUse {
                id: c.id.clone(),
                name: c.name.clone(),
                args: c.args.clone(),
            });
        }
        if !blocks.is_empty() {
            let asst_msg = Message {
                role: Role::Assistant,
                content: blocks,
            };
            persist_message(ctx, &asst_msg);
            messages.push(asst_msg);
        }

        if reply.tool_calls.is_empty() {
            // v0.5.60 (adaptasi Hermes incomplete-todo continuity):
            // Bila model berhenti di tengah jalan SETELAH melakukan aksi (`tool_calls_executed > 0`)
            // sementara masih ada tahap `update_plan` berstatus `[>]`/`[ ]`, sisipkan nudge lanjutan
            // terarah (maksimal `MAX_INCOMPLETE_TODO_NUDGES = 2` per giliran, dengan syarat ada progres
            // tool baru di antara nudge, tidak aktif pada pertanyaan status/delivery/stop parsial/blocker,
            // dan tidak memutasi `snapshot[0]` sehingga prompt cache tetap ~95% utuh!).
            let near_deadline = ctx.turn_deadline.is_some_and(|dl| {
                dl.saturating_duration_since(std::time::Instant::now())
                    <= std::time::Duration::from_secs(ctx.turn_wrapup_window_secs.saturating_add(15))
            });
            let near_step_cap = has_step_cap && step + 1 >= max_steps;
            let made_progress_since_nudge =
                incomplete_todo_nudges == 0 || tool_calls_executed > last_todo_nudge_tool_calls;
            if mode == TurnMode::Execute
                && ctx.guard.enabled
                && !status_only_turn
                && !pure_delivery_turn
                && !turn_requests_partial_stop
                && tool_calls_executed > 0
                && incomplete_todo_nudges < MAX_INCOMPLETE_TODO_NUDGES
                && made_progress_since_nudge
                && !near_deadline
                && !near_step_cap
                && !reply_awaits_user_or_blocked(&reply.text)
            {
                let maybe_nudge = ctx
                    .plan_state
                    .lock()
                    .ok()
                    .and_then(|st| build_incomplete_todo_nudge(&st));
                if let Some(nudge_text) = maybe_nudge {
                    incomplete_todo_nudges += 1;
                    last_todo_nudge_tool_calls = tool_calls_executed;
                    if registry.get("update_plan").is_some()
                        && active_toolsets.insert("plan".to_string())
                    {
                        tools = crate::tools::toolsets::active_tool_specs_for_turn(
                            registry,
                            &active_toolsets,
                            &loaded_mcp_tools,
                            mode,
                            lean_resume,
                        );
                    }
                    let info_note = format!(
                        "✦ Masih ada tahap rencana belum selesai — melanjutkan otomatis ({incomplete_todo_nudges}/{MAX_INCOMPLETE_TODO_NUDGES})…"
                    );
                    match &ui {
                        Some(tx) => {
                            let _ = tx.send(UiEvent::Info(info_note)).await;
                        }
                        None => eprintln!("[selen] {info_note}"),
                    }
                    let nudge_msg = Message::text(Role::User, nudge_text);
                    persist_message(ctx, &nudge_msg);
                    messages.push(nudge_msg);
                    continue;
                }
            }
            // v0.5.78 (Brief 3 — Standar Verifikasi UI): tolak bukti klik JS buta sebelum menutup!
            // Bila giliran mengedit berkas UI dan bukti belum lolos pemeriksaan keterlihatan +
            // `elementFromPoint` + ketukan koordinat nyata, tahan penutupan 1x untuk mendorong
            // `browser_exec(verify_flow/tap)` — bila tetap tak dijalankan, cap penutup akan
            // menuliskan `[Status Verifikasi Akhir — BELUM TERVERIFIKASI]` (tidak pernah LULUS).
            if mode == TurnMode::Execute
                && ctx.guard.enabled
                && !status_only_turn
                && !pure_delivery_turn
                && !turn_requests_partial_stop
                && !near_deadline
                && !near_step_cap
                && !corrector.ui_unverified_nudge_sent
                && !reply_awaits_user_or_blocked(&reply.text)
            {
                if let Some(ui_reason) = corrector.ui_verification_is_insufficient(&reply.text) {
                    corrector.ui_unverified_nudge_sent = true;
                    if registry.get("browser_exec").is_some()
                        && crate::tools::browser::browser_is_available()
                        && active_toolsets.insert("browser".to_string())
                    {
                        tools = crate::tools::toolsets::active_tool_specs_for_turn(
                            registry,
                            &active_toolsets,
                            &loaded_mcp_tools,
                            mode,
                            lean_resume,
                        );
                    }
                    let nudge_msg = Message::text(
                        Role::User,
                        format!(
                            "[GERBANG VERIFIKASI UI — BUKTI BELUM SAH] {ui_reason}. \
                             Jalankan pemeriksaan jangkauan nyata pada alur inti UI memakai \
                             `browser_exec` dengan `op: \"verify_flow\"` atau `op: \"tap\"` \
                             (keterlihatan + `elementFromPoint` + ketukan koordinat CDP nyata) atau uji ketuk Playwright nyata \
                             sebelum menutup. Bila browser tidak tersedia di mesin ini, nyatakan jujur bahwa alur UI belum terverifikasi."
                        ),
                    );
                    persist_message(ctx, &nudge_msg);
                    messages.push(nudge_msg);
                    continue;
                }
            }
            // Gerbang verifikasi deterministik (v0.5.24 — putaran refleksi self-correction DIHAPUS):
            // tempelkan baris status faktual penutup secara programatis tanpa pernah memicu putaran
            // model tambahan di dalam giliran yang sama. Jawaban akhir dikirim tepat satu kali.
            if mode == TurnMode::Execute {
                let mut footer_lines: Vec<String> = Vec::new();
                if let Some(honest_note) = corrector.honest_unverified_closing_note(&last_text) {
                    footer_lines.push(honest_note.trim().to_string());
                }
                if let Some(ver_line) = corrector.closing_verification_summary_line(turn_requests_edit)
                {
                    if !last_text.contains(&ver_line) {
                        footer_lines.push(ver_line);
                    }
                }
                if let Some(test_line) = corrector.closing_test_files_note() {
                    if !last_text.contains(&test_line) {
                        footer_lines.push(test_line);
                    }
                }
                if let Some(scratch_line) = corrector.closing_scratch_files_note(&ctx.cwd, &last_text)
                {
                    footer_lines.push(scratch_line);
                }
                if !footer_lines.is_empty() {
                    let footer = format!("\n\n{}", footer_lines.join("\n"));
                    last_text.push_str(&footer);
                    let mut merged_in_mem = false;
                    if let Some(last_msg) = messages.last_mut() {
                        if last_msg.role == Role::Assistant {
                            match last_msg.content.last_mut() {
                                Some(Block::Text(t)) => t.push_str(&footer),
                                _ => last_msg.content.push(Block::Text(footer.trim().to_string())),
                            }
                            merged_in_mem = true;
                        }
                    }
                    let merged_in_db = if merged_in_mem {
                        if let (Some(store), Some(sid)) = (&ctx.store, &ctx.session_id) {
                            store
                                .append_text_to_last_assistant_message(sid, &footer)
                                .unwrap_or(false)
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if !merged_in_mem {
                        let note_msg = Message::text(Role::Assistant, footer.trim().to_string());
                        persist_message(ctx, &note_msg);
                        messages.push(note_msg);
                    } else if !merged_in_db {
                        if let (Some(store), Some(sid)) = (&ctx.store, &ctx.session_id) {
                            let note_msg = Message::text(Role::Assistant, footer.trim().to_string());
                            let _ = store.save_message(sid, &note_msg);
                        }
                    }
                    match &ui {
                        Some(tx) => {
                            let _ = tx.send(UiEvent::Token(footer)).await;
                        }
                        None => println!("{}", footer.trim()),
                    }
                }
            }
            if let Some(cp_id) = turn_checkpoint_id {
                if corrector.edited_files.is_empty() {
                    if let Ok(mut st) = ctx.undo_stack.lock() {
                        st.discard_empty_checkpoint(cp_id);
                    }
                } else {
                    let note = format!(
                        "✦ Checkpoint #{cp_id} tersimpan ({} file diubah · /rollback {cp_id} untuk batalkan)",
                        corrector.edited_files.len()
                    );
                    match &ui {
                        Some(tx) => {
                            let _ = tx.send(UiEvent::Info(note)).await;
                        }
                        None => eprintln!("[selen] {note}"),
                    }
                }
            }
            // Background Self-Improvement Review (v0.5.1) kini dijalankan di latar
            // sesudah sesi berakhir atau setiap 15 giliran tuntas oleh runner (CLI/TUI/Telegram)
            // memakai model aux (`[aux] review_model` / `compression_model`), tidak lagi
            // memblokir giliran aktif ataupun memakai model utama secara diam-diam.
            // Tandai checkpoint giliran sebelumnya sudah dilanjutkan (Masalah 1 v0.5.37)
            // hanya bila giliran ini bukan sekadar pertanyaan status dan selesai secara normal.
            if !status_only_turn {
                if let (Some(store), Some(cp)) = (&ctx.store, &pending_checkpoint) {
                    let _ = store.mark_checkpoint_consumed(cp.id);
                }
            }
            let _ = (tool_calls_executed, skill_touched_in_turn);
            finalize_turn_run_changes(ctx, pre_run_guard.take_snapshot().as_ref(), undo_start_mark, &ui).await;
            if turn_llm_calls > 0 && have_usage {
                let usage_line = format_turn_usage_summary_line(turn_llm_calls, &turn_usage);
                match &ui {
                    Some(tx) => {
                        let _ = tx.send(UiEvent::Info(usage_line)).await;
                    }
                    None => eprintln!("[selen] {usage_line}"),
                }
            }
            if let Some(tx) = &ui {
                let reported = reply
                    .usage
                    .map(|u| (u.input_tokens + u.output_tokens) as usize)
                    .unwrap_or(0);
                let used = estimate_tokens(messages).max(reported);
                let pct = calc_context_pct(used, ctx.context_limit_tokens);
                let _ = tx
                    .send(UiEvent::ContextInfo {
                        used_tokens: used,
                        limit_tokens: ctx.context_limit_tokens,
                    })
                    .await;
                let _ = tx
                    .send(UiEvent::Step {
                        current: step + 1,
                        max: max_steps,
                        context_pct: pct,
                    })
                    .await;
                let _ = tx
                    .send(UiEvent::TurnDone {
                        usage: have_usage.then_some(turn_usage),
                    })
                    .await;
            }
            crate::termux_api::maybe_notify_turn_done(
                turn_wall_start.elapsed().as_secs(),
                &last_text,
            );
            return Ok((last_text, have_usage.then_some(turn_usage)));
        }

        // Jalankan batch tool: untuk batch independen (read-only / write_file non-overlapping di mode auto_yes),
        // jalankan secara KONKUREN (desain internal SelenCode), lalu proses
        // seluruh hasil secara deterministik dalam urutan asli `reply.tool_calls`!
        // Fase 2 #2 (v0.5.38): evaluasi stagnasi dilakukan PER RONDE (`begin_round` .. `finish_round`),
        // sehingga satu batch paralel yang gagal TIDAK pernah langsung memvonis stagnasi.
        loop_guard.begin_round();
        let mut results: Vec<Block> = Vec::new();
        let mut read_file_images: Vec<(String, Block)> = Vec::new();
        let mut step_had_search = false;
        let mut step_had_progress = false;
        let mut step_asked_user = false;
        let parallel_batch_ok = ctx.hooks.is_empty()
            && !status_only_turn
            && (mode != TurnMode::Plan
                || reply.tool_calls.iter().all(|c| is_read_only(&c.name)))
            && can_run_tool_batch_in_parallel(&reply.tool_calls, ctx.approver.auto_yes());
        // Jika batch layak paralel: jalankan panggilan yang lolos dedup & vendor-guard secara konkuren dulu,
        // lalu konsumsi hasilnya satu per satu di loop utama agar seluruh telemetri, redaksi, dan urutan 100% identik.
        let mut precomputed_parallel: Vec<Option<(String, bool, bool)>> =
            vec![None; reply.tool_calls.len()];
        if parallel_batch_ok {
            let mut futs = Vec::new();
            let mut fut_indices = Vec::new();
            let mut sim_vendor_reads = vendor_reads_in_turn;
            let mut batch_seen_skills: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            for (idx, call) in reply.tool_calls.iter().enumerate() {
                let vendor_rel = if call.name == "read_file" {
                    call.args
                        .get("path")
                        .and_then(|v| v.as_str())
                        .filter(|p| is_vendor_or_dependency_path(p))
                } else {
                    None
                };
                if ctx.guard.enabled {
                    if let Some(skill_stub) = check_active_turn_skill_dedup(
                        &call.name,
                        &call.args,
                        &ctx.cwd,
                        messages,
                        current_turn_start_idx,
                        &loaded_skills_in_turn,
                    ) {
                        last_step_deduped += 1;
                        precomputed_parallel[idx] = Some((skill_stub, false, true));
                        continue;
                    }
                    // Cegah duplikat `skill_view(name, path?, part?)` identik pada batch paralel yang sama.
                    if call.name == "skill_view" {
                        if let Some(sk) = call
                            .args
                            .get("name")
                            .and_then(|v| v.as_str())
                            .map(|s| s.trim().to_ascii_lowercase())
                            .filter(|s| !s.is_empty())
                        {
                            let ref_p = normalize_skill_ref_path(
                                call.args.get("path").and_then(|v| v.as_str()),
                            );
                            let pt = extract_skill_part_arg(&call.args);
                            let batch_key = format!(
                                "{sk}|{}|{pt}",
                                ref_p.as_deref().unwrap_or("")
                            );
                            if !batch_seen_skills.insert(batch_key) {
                                last_step_deduped += 1;
                                precomputed_parallel[idx] = Some((
                                    format!(
                                        "[Skill `{sk}` sudah dimuat di langkah yang sama — langsung ikuti instruksi skill di atas tanpa memuat ulang.]"
                                    ),
                                    false,
                                    true,
                                ));
                                continue;
                            }
                        }
                    }
                    if let Some(doomed_msg) = ctx
                        .env_facts
                        .lock()
                        .ok()
                        .and_then(|ef| ef.check_doomed_call(&call.name, &call.args, &ctx.cwd))
                    {
                        last_step_deduped += 1;
                        precomputed_parallel[idx] = Some((doomed_msg, false, true));
                        continue;
                    } else if let Some(dedup_stub) = dedup.check_hit(&call.name, &call.args, &ctx.cwd) {
                        last_step_deduped += 1;
                        precomputed_parallel[idx] = Some((dedup_stub, false, true));
                        continue;
                    }
                    if let Some(vpath) = vendor_rel {
                        if sim_vendor_reads >= 1 {
                            sim_vendor_reads += 1;
                            last_step_deduped += 1;
                            precomputed_parallel[idx] = Some((
                                format!(
                                    "[PANDUAN PERKAKAS — BACAAN VENDOR DICEGAH] Berkas '{vpath}' berada di direktori dependensi/vendor \
                                     dan kamu sudah memeriksa direktori vendor di giliran ini. JANGAN mengorek isi `node_modules/` lagi — \
                                     perbaiki langsung berkas konfigurasi sumber proyek (`tsconfig.json`, `package.json`, `svelte.config.*`, `vite.config.*`) \
                                     atau jalankan skrip sync/check proyek resmi."
                                ),
                                false,
                                true,
                            ));
                            continue;
                        }
                        sim_vendor_reads += 1;
                    }
                }
                let tool_opt = registry.get(&call.name);
                let args_clone = call.args.clone();
                let name_clone = call.name.clone();
                fut_indices.push(idx);
                futs.push(async move {
                    match tool_opt {
                        Some(tool) => match tool.run(args_clone, ctx).await {
                            Ok(out) => (redact_secrets(&out), false),
                            Err(e) => (redact_secrets(&format!("ERROR: {e}")), true),
                        },
                        None => (format!("ERROR: tool '{name_clone}' tidak dikenal"), true),
                    }
                });
            }
            let joined = futures::future::join_all(futs).await;
            for (idx, (raw_txt, err_flag)) in fut_indices.into_iter().zip(joined.into_iter()) {
                precomputed_parallel[idx] = Some((raw_txt, err_flag, false));
            }
        }
        for (call_idx, call) in reply.tool_calls.iter().enumerate() {
            let preview_arg = prepare_tool_preview(&call.name, &call.args, ctx.tool_preview_length);
            match &ui {
                Some(tx) => {
                    let _ = tx
                        .send(UiEvent::ToolStart {
                            name: call.name.clone(),
                            args: preview_arg.clone(),
                        })
                        .await;
                }
                None => eprintln!(
                    "[tool] {}",
                    format_tool_event_from_preview(&call.name, &preview_arg)
                ),
            }
            // Redaksi rahasia diterapkan di SATU titik pusat ini (Fase 2):
            // semua output tool — sekarang dan yang akan datang — teredaksi
            // sebelum masuk ToolResult yang dikirim ke provider. Output tool
            // tidak pernah ditampilkan mentah ke user lokal oleh loop (hanya
            // nama tool di stderr / ringkasan teredaksi di TUI), jadi redaksi
            // di sini murni melindungi sisi provider.
            // Masalah 2 (v0.5.33): simpan keluaran mentah teredaksi (SEBELUM spillover & SEBELUM
            // catatan panduan harness `[PEMULIHAN PERKAKAS]`/`[PANDUAN PERKAKAS]`/hook ditempel)
            // agar `VerificationTracker` HANYA membaca stdout/stderr & exit code asli perintah.
            let mut raw_for_corrector: Option<String> = None;
            let (mut content, is_error) =
                if call.name == crate::tools::toolsets::ACTIVATE_TOOLSET_NAME {
                    let requested: Vec<String> = call
                        .args
                        .get("toolsets")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str().map(|s| s.trim().to_ascii_lowercase()))
                                .filter(|s| !s.is_empty())
                                .collect()
                        })
                        .unwrap_or_default();
                    let mut activated = Vec::new();
                    for ts in requested {
                        if active_toolsets.insert(ts.clone()) {
                            activated.push(ts);
                        }
                    }
                    tools = crate::tools::toolsets::active_tool_specs_for_turn(
                        registry,
                        &active_toolsets,
                        &loaded_mcp_tools,
                        mode,
                        is_resumed,
                    );
                    let active_names: Vec<String> = tools.iter().map(|t| t.name.clone()).collect();
                    (
                        format!(
                            "Toolset diaktifkan: {:?}. Tool aktif sekarang ({}): {}",
                            activated,
                            active_names.len(),
                            active_names.join(", ")
                        ),
                        false,
                    )
                } else if call.name == crate::tools::toolsets::LOAD_MCP_TOOLS_NAME {
                    let req_names: Vec<String> = call
                        .args
                        .get("names")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                                .filter(|s| !s.is_empty())
                                .collect()
                        })
                        .unwrap_or_default();
                    let mut loaded = Vec::new();
                    for nm in req_names {
                        if registry.get(&nm).is_some() && loaded_mcp_tools.insert(nm.clone()) {
                            loaded.push(nm);
                        }
                    }
                    tools = crate::tools::toolsets::active_tool_specs_for_turn(
                        registry,
                        &active_toolsets,
                        &loaded_mcp_tools,
                        mode,
                        is_resumed,
                    );
                    (
                        format!(
                            "Skema penuh MCP dimuat ({}): {}",
                            loaded.len(),
                            loaded.join(", ")
                        ),
                        false,
                    )
                } else if status_only_turn && is_status_query_blocked_tool(&call.name) {
                    // Masalah 3b (v0.5.37): disiplin melapor-dulu — pertanyaan status tidak boleh
                    // langsung memicu edit/shell/delegasi pekerjaan baru.
                    (
                        format!(
                            "ERROR: giliran ini adalah pertanyaan status (disiplin melapor-dulu) — \
                             tool '{}' ditahan. Laporkan keadaan saat ini terlebih dahulu secara ringkas \
                             (selesai, sedang berjalan, tersisa); pekerjaan lanjutan hanya atas perintah berikutnya.",
                            call.name
                        ),
                        true,
                    )
                } else if mode == TurnMode::Plan
                    && !is_read_only(&call.name)
                    && call.name != "ask_user"
                {
                    // Penegakan plan mode (Fase 6): model tetap memanggil
                    // tool menulis (halusinasi) -> tolak TANPA menjalankan.
                    (
                        format!(
                            "ERROR: tool '{}' tidak tersedia di plan mode (giliran ini baca-saja). \
                             Selesaikan penjelajahanmu dan tutup dengan rencana di bawah judul \"## Rencana\".",
                            call.name
                        ),
                        true,
                    )
                } else if let Some((raw_or_stub, err_flag, was_shortcircuit)) =
                    precomputed_parallel[call_idx].take()
                {
                    if was_shortcircuit {
                        if call.name == "read_file"
                            && call
                                .args
                                .get("path")
                                .and_then(|v| v.as_str())
                                .map(is_vendor_or_dependency_path)
                                .unwrap_or(false)
                            && raw_or_stub.contains("BACAAN VENDOR DICEGAH")
                        {
                            vendor_reads_in_turn += 1;
                        }
                        (raw_or_stub, err_flag)
                    } else {
                        raw_for_corrector = Some(raw_or_stub.clone());
                        let mut out_txt = if err_flag {
                            raw_or_stub
                        } else {
                            shape_tool_output(
                                &sid_for_archive,
                                &call.id,
                                &call.name,
                                raw_or_stub,
                                &ctx.tool_budget,
                                &mut turn_tool_chars_used,
                                scaled_turn_budget,
                            )
                        };
                        if !err_flag {
                            let is_vendor_r = call.name == "read_file"
                                && call
                                    .args
                                    .get("path")
                                    .and_then(|v| v.as_str())
                                    .map(is_vendor_or_dependency_path)
                                    .unwrap_or(false);
                            if is_vendor_r {
                                vendor_reads_in_turn += 1;
                                out_txt.push_str(
                                    "\n\n[PANDUAN PERKAKAS] Jangan menelusuri isi internal `node_modules/` berulang-ulang untuk galat typecheck/build/config — \
                                     fokus perbaiki berkas konfigurasi sumber (`tsconfig.json`, `package.json`, `svelte.config.*`, `vite.config.*`) atau jalankan skrip proyek resmi.",
                                );
                            }
                            if matches!(
                                call.name.as_str(),
                                "write_file" | "edit_file" | "lsp_rename"
                            ) && !out_txt.starts_with("Ditolak user")
                            {
                                let p = call.args.get("path").and_then(|v| v.as_str());
                                dedup.invalidate_on_edit(p);
                                if let Some(rel) = p {
                                    if call.name == "write_file" {
                                        dedup.record_write(rel, &ctx.cwd);
                                    } else if call.name == "edit_file" {
                                        dedup.update_write_baseline_if_known(rel, &ctx.cwd);
                                    }
                                }
                                green_verify_dedup_hits = 0;
                            } else if call.name == "read_file" {
                                if crate::tools::read_tracker::is_read_dedup_stub(&out_txt) {
                                    last_step_deduped += 1;
                                }
                            } else {
                                dedup.record_success(&call.name, &call.args, &out_txt, &ctx.cwd);
                            }
                        } else if ctx.guard.enabled && call.name == "read_file" {
                            if let Some(rel) = call.args.get("path").and_then(|v| v.as_str()) {
                                dedup.record_read_not_found(rel, &out_txt);
                            }
                        }
                        (out_txt, err_flag)
                    }
                } else if ctx.guard.enabled {
                    let vendor_read_rel = if call.name == "read_file" {
                        call.args
                            .get("path")
                            .and_then(|v| v.as_str())
                            .filter(|p| is_vendor_or_dependency_path(p))
                    } else {
                        None
                    };
                    if let Some(skill_stub) = check_active_turn_skill_dedup(
                        &call.name,
                        &call.args,
                        &ctx.cwd,
                        messages,
                        current_turn_start_idx,
                        &loaded_skills_in_turn,
                    ) {
                        last_step_deduped += 1;
                        (skill_stub, false)
                    } else if let Some(doomed_msg) = ctx
                        .env_facts
                        .lock()
                        .ok()
                        .and_then(|ef| ef.check_doomed_call(&call.name, &call.args, &ctx.cwd))
                    {
                        last_step_deduped += 1;
                        (doomed_msg, false)
                    } else if let Some(dedup_stub) = dedup.check_hit(&call.name, &call.args, &ctx.cwd) {
                        last_step_deduped += 1;
                        (dedup_stub, false)
                    } else if let Some(vpath) = vendor_read_rel.filter(|_| vendor_reads_in_turn >= 1)
                    {
                        // Masalah 2 (v0.5.20): cegah pembacaan berulang di dalam `node_modules/` / vendor
                        // yang membakar puluhan panggilan & mengotori konteks saat memperbaiki galat config.
                        vendor_reads_in_turn += 1;
                        last_step_deduped += 1;
                        (
                            format!(
                                "[PANDUAN PERKAKAS — BACAAN VENDOR DICEGAH] Berkas '{vpath}' berada di direktori dependensi/vendor \
                                 dan kamu sudah memeriksa direktori vendor di giliran ini. JANGAN mengorek isi `node_modules/` lagi — \
                                 perbaiki langsung berkas konfigurasi sumber proyek (`tsconfig.json`, `package.json`, `svelte.config.*`, `vite.config.*`) \
                                 atau jalankan skrip sync/check proyek resmi."
                            ),
                            false,
                        )
                    } else {
                        let args_str = call.args.to_string();
                        let pre_res = if !ctx.hooks.is_empty() {
                            ctx.hooks
                                .run_pre_tool(&call.name, &args_str, &ctx.cwd, &ctx.sandbox)
                                .await
                        } else {
                            Ok(Vec::new())
                        };
                        match pre_res {
                            Err(block_err) => (redact_secrets(&format!("ERROR: {block_err}")), true),
                            Ok(_pre_notes) => {
                                let (mut out_txt, err_flag) = match registry.get(&call.name) {
                                    Some(tool) => match tool.run(call.args.clone(), ctx).await {
                                        Ok(out) => {
                                            let redacted = redact_secrets(&out);
                                            raw_for_corrector = Some(redacted.clone());
                                            let shaped = shape_tool_output(
                                                &sid_for_archive,
                                                &call.id,
                                                &call.name,
                                                redacted,
                                                &ctx.tool_budget,
                                                &mut turn_tool_chars_used,
                                                scaled_turn_budget,
                                            );
                                            (shaped, false)
                                        }
                                        Err(e) => (redact_secrets(&format!("ERROR: {e}")), true),
                                    },
                                    None => (format!("ERROR: tool '{}' tidak dikenal", call.name), true),
                                };
                                if !err_flag {
                                    if vendor_read_rel.is_some() {
                                        vendor_reads_in_turn += 1;
                                        out_txt.push_str(
                                            "\n\n[PANDUAN PERKAKAS] Jangan menelusuri isi internal `node_modules/` berulang-ulang untuk galat typecheck/build/config — \
                                             fokus perbaiki berkas konfigurasi sumber (`tsconfig.json`, `package.json`, `svelte.config.*`, `vite.config.*`) atau jalankan skrip proyek resmi.",
                                        );
                                    }
                                    if matches!(
                                        call.name.as_str(),
                                        "write_file" | "edit_file" | "lsp_rename"
                                    ) && !out_txt.starts_with("Ditolak user")
                                    {
                                        let p = call.args.get("path").and_then(|v| v.as_str());
                                        dedup.invalidate_on_edit(p);
                                        if let Some(rel) = p {
                                            if call.name == "write_file" {
                                                dedup.record_write(rel, &ctx.cwd);
                                            } else if call.name == "edit_file" {
                                                dedup.update_write_baseline_if_known(rel, &ctx.cwd);
                                            }
                                        }
                                        green_verify_dedup_hits = 0;
                                    } else if call.name == "read_file" {
                                        if crate::tools::read_tracker::is_read_dedup_stub(&out_txt)
                                        {
                                            last_step_deduped += 1;
                                        }
                                    } else {
                                        let raw_ref =
                                            raw_for_corrector.as_deref().unwrap_or(&out_txt);
                                        dedup.record_success(
                                            &call.name,
                                            &call.args,
                                            raw_ref,
                                            &ctx.cwd,
                                        );
                                        if call.name == "run_shell" {
                                            let cmd_s = call
                                                .args
                                                .get("command")
                                                .and_then(|v| v.as_str())
                                                .unwrap_or("");
                                            let raw_ec =
                                                super::corrector::parse_exit_code(raw_ref);
                                            if raw_ec == Some(0) {
                                                tooling_hint_injected = false;
                                            } else if !tooling_hint_injected {
                                                if let Some(hint) =
                                                    detect_tooling_config_error_hint(cmd_s, raw_ref)
                                                {
                                                    tooling_hint_injected = true;
                                                    out_txt.push_str("\n\n");
                                                    out_txt.push_str(hint);
                                                }
                                            }
                                        }
                                    }
                                } else if call.name == "read_file" {
                                    if let Some(rel) = call.args.get("path").and_then(|v| v.as_str())
                                    {
                                        dedup.record_read_not_found(rel, &out_txt);
                                    }
                                } else if call.name == "edit_file" {
                                    if let Some(rel) = call.args.get("path").and_then(|v| v.as_str())
                                    {
                                        let nfail = dedup.record_edit_failure(rel);
                                        if nfail >= 2 {
                                            out_txt.push_str(&format!(
                                                "\n\n[PANDUAN PATCH] `edit_file` pada '{rel}' gagal {nfail}× beruntun. \
                                                 Baca rentang baris target via `read_file(path=\"{rel}\", start=..., end=...)` 1× agar potongan `old` cocok persis."
                                            ));
                                        }
                                    }
                                }
                                if !ctx.hooks.is_empty() {
                                    let post_notes = ctx
                                        .hooks
                                        .run_post_tool(
                                            &call.name,
                                            &args_str,
                                            err_flag,
                                            &ctx.cwd,
                                            &ctx.sandbox,
                                        )
                                        .await;
                                    if !post_notes.is_empty() {
                                        out_txt.push_str("\n\n");
                                        out_txt.push_str(&post_notes.join("\n"));
                                    }
                                }
                                (out_txt, err_flag)
                            }
                        }
                    }
                } else {
                    let args_str = call.args.to_string();
                    let pre_res = if !ctx.hooks.is_empty() {
                        ctx.hooks
                            .run_pre_tool(&call.name, &args_str, &ctx.cwd, &ctx.sandbox)
                            .await
                    } else {
                        Ok(Vec::new())
                    };
                    match pre_res {
                        Err(block_err) => (redact_secrets(&format!("ERROR: {block_err}")), true),
                        Ok(_pre_notes) => {
                            let (mut out_txt, err_flag) = match registry.get(&call.name) {
                                Some(tool) => match tool.run(call.args.clone(), ctx).await {
                                    Ok(out) => {
                                        let redacted = redact_secrets(&out);
                                        raw_for_corrector = Some(redacted.clone());
                                        let shaped = shape_tool_output(
                                            &sid_for_archive,
                                            &call.id,
                                            &call.name,
                                            redacted,
                                            &ctx.tool_budget,
                                            &mut turn_tool_chars_used,
                                            scaled_turn_budget,
                                        );
                                        (shaped, false)
                                    }
                                    Err(e) => (redact_secrets(&format!("ERROR: {e}")), true),
                                },
                                None => (format!("ERROR: tool '{}' tidak dikenal", call.name), true),
                            };
                            if !ctx.hooks.is_empty() {
                                let post_notes = ctx
                                    .hooks
                                    .run_post_tool(
                                        &call.name,
                                        &args_str,
                                        err_flag,
                                        &ctx.cwd,
                                        &ctx.sandbox,
                                    )
                                    .await;
                                if !post_notes.is_empty() {
                                    out_txt.push_str("\n\n");
                                    out_txt.push_str(&post_notes.join("\n"));
                                }
                            }
                            (out_txt, err_flag)
                        }
                    }
                };
            let prev_test_count = corrector.edited_test_files.len();
            let prev_edited_count = corrector.edited_files.len();
            let corrector_input = raw_for_corrector.as_deref().unwrap_or(&content);
            corrector.observe_tool_at_step(
                &call.name,
                &call.args,
                corrector_input,
                is_error,
                step + 1,
            );
            if !is_error
                && (corrector.edited_files.len() > prev_edited_count
                    || is_file_mutating_tool(&call.name))
            {
                trunc_state.record_file_progress();
            }
            // Masalah 9 (v0.5.37): rekam fakta lingkungan terverifikasi per sesi (mis. folder bukan
            // repo git exit 128, biner tidak terpasang exit 127) & persist ke SQLite.
            if matches!(
                call.name.as_str(),
                "run_shell" | "git_status" | "git_diff" | "git_commit" | "delegate"
            ) {
                let (upserts, removals) = ctx
                    .env_facts
                    .lock()
                    .map(|mut ef| {
                        ef.observe_tool_result(&call.name, &call.args, corrector_input, &ctx.cwd)
                    })
                    .unwrap_or_default();
                if let (Some(store), Some(sid)) = (&ctx.store, &ctx.session_id) {
                    for (k, v) in upserts {
                        let _ = store.upsert_session_env_fact(sid, &k, &v);
                    }
                    for k in removals {
                        let _ = store.delete_session_env_fact(sid, &k);
                    }
                }
            }
            // Masalah 1 (v0.5.33): begitu berkas yang ditandai berubah selesai dibaca ulang segar
            // pada giliran ini, perbarui statusnya menjadi `Unchanged` agar langkah berikutnya
            // di giliran yang sama tidak lagi menandainya sebagai basi.
            if !is_error
                && call.name == "read_file"
                && !crate::tools::read_tracker::is_read_dedup_stub(corrector_input)
            {
                if let Some(rel) = call.args.get("path").and_then(|v| v.as_str()) {
                    let norm_target = rel
                        .trim()
                        .replace('\\', "/")
                        .trim_start_matches("./")
                        .to_string();
                    for st in &mut turn_read_statuses {
                        let (r, c) = match st {
                            crate::tools::read_tracker::ResumeReadStatus::Modified {
                                rel_path,
                                canonical_path,
                            }
                            | crate::tools::read_tracker::ResumeReadStatus::Deleted {
                                rel_path,
                                canonical_path,
                            } => (rel_path.clone(), canonical_path.clone()),
                            crate::tools::read_tracker::ResumeReadStatus::Unchanged { .. } => {
                                continue;
                            }
                        };
                        let norm_r = r
                            .trim()
                            .replace('\\', "/")
                            .trim_start_matches("./")
                            .to_string();
                        if norm_r == norm_target {
                            *st = crate::tools::read_tracker::ResumeReadStatus::Unchanged {
                                rel_path: r,
                                canonical_path: c,
                            };
                        }
                    }
                    turn_refreshed_files.retain(|rf| {
                        let replaced = rf.rel_path.trim().replace('\\', "/");
                        replaced.trim_start_matches("./") != norm_target
                    });
                }
            }
            // Perbaikan 4 (v0.5.15): tandai langsung di transkrip sesi ketika berkas tes ikut diubah.
            if corrector.edited_test_files.len() > prev_test_count {
                if let Some(tpath) = corrector.edited_test_files.last() {
                    let tnote = format!("[berkas-tes] diubah: {tpath}");
                    match &ui {
                        Some(tx) => {
                            let _ = tx.send(UiEvent::Info(tnote)).await;
                        }
                        None => eprintln!("{tnote}"),
                    }
                }
            }
            // Masalah 1 & 3 (v0.5.19): dedup perintah verifikasi yang BARU SAJA LULUS tanpa edit baru
            // BUKAN stagnasi gagal; beri dorongan disiplin berhenti lalu konvergen bersih ke penutupan.
            let is_green_verify_dedup = !is_error && is_dedup_passed_verify_output(&content);
            if is_green_verify_dedup {
                green_verify_dedup_hits += 1;
                if green_verify_dedup_hits >= 2 {
                    content.push_str(
                        "\n\n[DISIPLIN BERHENTI] Verifikasi proyek sudah HIJAU dan tidak ada perubahan berkas baru sejak lulus. \
                         DILARANG mengulang perintah check/test/build yang sama — segera tutup jawaban akhir dengan ringkasan hasil yang telah terverifikasi.",
                    );
                }
                if green_verify_dedup_hits >= 3 && corrector.last_verify_passed == Some(true) {
                    verified_convergence_stop = true;
                }
            } else if let Some(warn) = loop_guard
                .record_with_result(&call.name, &call.args, &content, is_error)
                .hint_message()
            {
                content.push_str("\n\n");
                content.push_str(&warn);
                let note = format!("✦ Loop/stagnasi terdeteksi pada `{}` — meminta strategi baru…", call.name);
                match &ui {
                    Some(tx) => {
                        let _ = tx.send(UiEvent::Info(note)).await;
                    }
                    None => eprintln!("[selen] {note}"),
                }
            }
            // Rekam aksi teredaksi untuk ringkasan penutup (Perbaikan 2) & blok aksi (Perbaikan 3).
            turn_actions.push(ToolActionEvent {
                name: call.name.clone(),
                preview: preview_arg.clone(),
                is_error,
                error_reason: is_error.then(|| short_error_reason(&content)),
            });
            // BAGIAN 2 (#4) & Perbaikan 1 Lapis A (#3) & v0.5.21 (Cache-Safe Fixed Toolset terstruktur):
            // hitung pencarian per giliran assistant (bukan per tool); kemajuan nyata (mutasi berkas atau
            // perintah verifikasi proyek) mereset penghitung anti-berputar agar sesi bangun produktif
            // tidak pernah memicu false-positive & memutasi array `tools` di tengah sesi!
            if call.name == "ask_user" {
                step_asked_user = true;
            } else if matches!(
                call.name.as_str(),
                "write_file" | "edit_file" | "lsp_rename"
            ) && !is_error
                && !content.starts_with("Ditolak user")
            {
                step_had_progress = true;
            } else if call.name == "run_shell" && is_verification_shell_cmd(&call.args) {
                step_had_progress = true;
            } else if matches!(
                call.name.as_str(),
                "search_text" | "list_files" | "run_shell" | "fetch_url" | "web_search"
            ) {
                step_had_search = true;
            }
            if call.name == "read_file" && !is_error && read_file_images.len() < 4 {
                if let Some(rel) = call.args.get("path").and_then(|v| v.as_str()) {
                    let extras = ctx.extra_workspaces_snapshot();
                    if let Some(pair) = crate::tools::file::load_read_file_image_block_in_workspaces(
                        &ctx.cwd,
                        &extras,
                        rel,
                    ) {
                        read_file_images.push(pair);
                    }
                }
            }
            if let Some(tx) = &ui {
                let _ = tx
                    .send(UiEvent::ToolDone {
                        name: call.name.clone(),
                        summary: summarize(&content, 200),
                        is_error,
                    })
                    .await;
            }
            // update_plan (Fase 6): checklist ditampilkan ke user setiap
            // berhasil diperbarui — polos dicetak, TUI jadi blok khusus.
            tool_calls_executed += 1;
            if call.name == "skill_view" && !is_error {
                let is_dedup_hit = content.contains("sudah dimuat");
                let ref_path = normalize_skill_ref_path(
                    call.args.get("path").and_then(|v| v.as_str()),
                );
                let req_part = extract_skill_part_arg(&call.args);
                if let Some(sk) = call.args.get("name").and_then(|v| v.as_str()) {
                    let sk_clean = sk.trim();
                    if !sk_clean.is_empty() {
                        let sk_low = sk_clean.to_ascii_lowercase();
                        let key = LoadedSkillKey {
                            skill_lower: sk_low.clone(),
                            ref_path: ref_path.clone(),
                            part: req_part,
                        };
                        let (fc, dc, pag, pt, tp) = if is_dedup_hit {
                            let prev_fc = loaded_skills_in_turn
                                .get(&key)
                                .map(|e| e.file_chars)
                                .unwrap_or(0);
                            let prev_pag = loaded_skills_in_turn
                                .get(&key)
                                .map(|e| e.paginated)
                                .unwrap_or(false);
                            let prev_tp = loaded_skills_in_turn
                                .get(&key)
                                .map(|e| e.total_parts)
                                .unwrap_or(1);
                            (prev_fc, content.chars().count(), prev_pag, req_part, prev_tp)
                        } else if let Ok(meta) = crate::tools::skill::render_skill_view_with_meta(
                            &ctx.cwd,
                            sk_clean,
                            ref_path.as_deref(),
                            req_part,
                        ) {
                            loaded_skills_in_turn.insert(
                                key,
                                LoadedSkillEntry {
                                    fingerprint: meta.fingerprint,
                                    file_chars: meta.file_chars,
                                    paginated: meta.paginated,
                                    total_parts: meta.total_parts,
                                },
                            );
                            (
                                meta.file_chars,
                                meta.delivered_chars,
                                meta.paginated,
                                meta.part,
                                meta.total_parts,
                            )
                        } else {
                            let c = content.chars().count();
                            loaded_skills_in_turn.insert(
                                key,
                                LoadedSkillEntry {
                                    fingerprint: crate::tools::skill::skill_content_fingerprint(
                                        &content,
                                    ),
                                    file_chars: c,
                                    paginated: false,
                                    total_parts: 1,
                                },
                            );
                            (c, c, false, req_part, 1)
                        };
                        if let (Some(store), Some(sid)) = (&ctx.store, &ctx.session_id) {
                            let _ = store.record_skill_load_detailed(
                                sid,
                                sk_clean,
                                "skill_view",
                                surface_name,
                                ref_path.as_deref(),
                                is_dedup_hit,
                                fc,
                                dc,
                                pag,
                                pt,
                                tp,
                            );
                        }
                    }
                }
            }
            if call.name == "read_file" && !is_error && !content.contains("sudah dimuat") {
                let is_full_range =
                    call.args.get("start_line").is_none() && call.args.get("end_line").is_none();
                if is_full_range {
                    if let Some(sk_low) = call
                        .args
                        .get("path")
                        .and_then(|v| v.as_str())
                        .and_then(extract_skill_md_name_from_path)
                    {
                        if let Ok(meta) = crate::tools::skill::render_skill_view_with_meta(
                            &ctx.cwd, &sk_low, None, 1,
                        ) {
                            loaded_skills_in_turn.insert(
                                LoadedSkillKey {
                                    skill_lower: sk_low,
                                    ref_path: None,
                                    part: 1,
                                },
                                LoadedSkillEntry {
                                    fingerprint: meta.fingerprint,
                                    file_chars: meta.file_chars,
                                    paginated: meta.paginated,
                                    total_parts: meta.total_parts,
                                },
                            );
                        }
                    }
                }
            }
            if matches!(call.name.as_str(), "write_file" | "edit_file")
                && !is_error
                && !content.starts_with("Ditolak user")
            {
                if let Some(sk_low) = call
                    .args
                    .get("path")
                    .and_then(|v| v.as_str())
                    .and_then(extract_skill_md_name_from_path)
                {
                    loaded_skills_in_turn.retain(|k, _| k.skill_lower != sk_low);
                }
            }
            if matches!(call.name.as_str(), "skill_create" | "skill_edit")
                && !is_error
                && !content.starts_with("Ditolak user")
            {
                if let Some(sk) = call.args.get("name").and_then(|v| v.as_str()) {
                    let sk_low = sk.trim().to_ascii_lowercase();
                    loaded_skills_in_turn.retain(|k, _| k.skill_lower != sk_low);
                }
                skill_touched_in_turn = true;
            }
            if call.name == "manage_skill" && !is_error {
                let act = call
                    .args
                    .get("action")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if matches!(act, "create" | "patch") {
                    if let Some(sk) = call.args.get("name").and_then(|v| v.as_str()) {
                        let sk_low = sk.trim().to_ascii_lowercase();
                        loaded_skills_in_turn.retain(|k, _| k.skill_lower != sk_low);
                    }
                    skill_touched_in_turn = true;
                    let short = content
                        .split(" (")
                        .next()
                        .unwrap_or(&content)
                        .trim_end_matches('.');
                    let note = format!("💾 Selena improvement: {short}");
                    match &ui {
                        Some(tx) => {
                            let _ = tx.send(UiEvent::Info(note)).await;
                        }
                        None => eprintln!("[selen] {note}"),
                    }
                }
            }
            if call.name == "update_plan" && !is_error {
                let snap_steps = ctx
                    .plan_state
                    .lock()
                    .ok()
                    .map(|st| st.clone())
                    .unwrap_or_default();
                match &ui {
                    Some(tx) => {
                        let _ = tx.send(UiEvent::PlanUpdated(content.clone())).await;
                        let _ = tx.send(UiEvent::PlanSteps(snap_steps)).await;
                    }
                    None => println!("\n{content}"),
                }
            }
            results.push(Block::ToolResult {
                id: call.id.clone(),
                content,
                is_error,
            });
        }
        // Tutup evaluasi ronde `LoopGuard` sesudah seluruh tool dalam batch paralel selesai.
        loop_guard.finish_round();
        // Perbarui counter anti-berputar per giliran (bukan per tool paralel).
        // v0.5.21 (desain internal SelenCode):
        // - Kemajuan nyata (`step_had_progress`: edit/tulis berkas atau verifikasi proyek) mereset counter
        //   sehingga sesi bangun panjang tidak memicu alarm palsu.
        // - Di mode non-interaktif (`ctx.approver.auto_yes()`), JANGAN memutasi array `tools` dengan
        //   menambahkan `clarify` di tengah giliran karena tidak ada user interaktif dan mutasi `tools`
        //   menghancurkan seluruh prompt prefix cache provider!
        if step_asked_user || step_had_progress {
            unconfirmed_search_calls = 0;
            anti_spin_reminded = false;
        } else if step_had_search {
            unconfirmed_search_calls += 1;
            if unconfirmed_search_calls >= 5
                && !anti_spin_reminded
                && registry.get("ask_user").is_some()
            {
                anti_spin_reminded = true;
                if !ctx.approver.auto_yes() && active_toolsets.insert("clarify".to_string()) {
                    tools = crate::tools::toolsets::active_tool_specs_for_turn(
                        registry,
                        &active_toolsets,
                        &loaded_mcp_tools,
                        mode,
                        is_resumed,
                    );
                }
                if let Some(Block::ToolResult { content, .. }) = results.last_mut() {
                    content.push_str(
                        "\n\n[GUARD ANTI-BERPUTAR] Kamu sudah melakukan 5 giliran pencarian/eksplorasi tanpa kandidat terkonfirmasi. \
                         DILARANG melanjutkan pencarian buta — berhenti sekarang dan panggil `ask_user` dengan kandidat terbaik yang sudah ditemukan sebagai pilihan (maks 4).",
                    );
                }
            }
        }
        // Perbaikan 1 #1, #2, #3 (v0.5.14 + v0.5.15):
        // - Mode berpagu (`has_step_cap`): checkpoint 1x pada rasio (bawaan 0.7) + konvergensi belum-ada-edit
        //   tepat di `compute_convergence_step(max_steps)` (sisa <= 5 ATAU >= 85%, mana yang tercapai lebih dulu).
        // - Mode tanpa pagu (`!has_step_cap`, bawaan tanpa pagu): tidak ada checkpoint pagu, tetapi menyuntikkan
        //   SATU notice konvergensi keras saat langkah tanpa satu pun mutasi melewati ambang (bawaan 20) —
        //   tekanan saja, BUKAN penghentian.
        let used_steps = step + 1;
        if ctx.guard.enabled && ctx.guard.budget_warning_enabled {
            if has_step_cap {
                let remaining_steps = max_steps.saturating_sub(used_steps);
                if max_steps >= 3 && remaining_steps > 0 {
                    if !budget_checkpoint_injected && used_steps >= checkpoint_step {
                        budget_checkpoint_injected = true;
                        let cp_notice = format!(
                            "[PEMBERITAHUAN ANGGARAN LANGKAH — checkpoint] Kamu sudah memakai {used_steps} dari {max_steps} langkah (sisa {remaining_steps} langkah). \
                             Amankan kemajuan nyata sekarang lalu lanjutkan tugas hingga tuntas; jangan berhenti hanya karena pemberitahuan ini."
                        );
                        if let Some(Block::ToolResult { content, .. }) = results.last_mut() {
                            content.push_str("\n\n");
                            content.push_str(&cp_notice);
                        }
                        let log_line = format!(
                            "[anggaran-langkah] checkpoint: {used_steps}/{max_steps} langkah terpakai (sisa {remaining_steps})"
                        );
                        match &ui {
                            Some(tx) => {
                                let _ = tx.send(UiEvent::Info(log_line)).await;
                            }
                            None => eprintln!("{log_line}"),
                        }
                    }
                    if !convergence_notice_injected
                        && turn_requests_edit
                        && corrector.edited_files.is_empty()
                        && max_steps >= 4
                        && used_steps >= convergence_step
                    {
                        convergence_notice_injected = true;
                        let conv_notice = format!(
                            "[PERINTAH KONVERGENSI — BELUM ADA EDIT] Kamu sudah memakai {used_steps} dari {max_steps} langkah (sisa {remaining_steps} langkah) \
                             dan BELUM melakukan perubahan berkas apa pun. HENTIKAN eksplorasi sekarang! Langsung terapkan perbaikan terbaik yang sudah kamu identifikasi \
                             ke berkas target pada langkah berikutnya, atau nyatakan secara eksplisit bahwa masalah tidak dapat diselesaikan beserta alasannya."
                        );
                        if let Some(Block::ToolResult { content, .. }) = results.last_mut() {
                            content.push_str("\n\n");
                            content.push_str(&conv_notice);
                        }
                        let log_line = format!(
                            "[anggaran-langkah] konvergensi: {used_steps}/{max_steps} langkah tanpa edit — memaksa eksekusi perbaikan"
                        );
                        match &ui {
                            Some(tx) => {
                                let _ = tx.send(UiEvent::Info(log_line)).await;
                            }
                            None => eprintln!("{log_line}"),
                        }
                    }
                }
            } else if !convergence_notice_injected
                && turn_requests_edit
                && corrector.edited_files.is_empty()
                && used_steps >= convergence_step
            {
                convergence_notice_injected = true;
                let conv_notice = format!(
                    "[PERINTAH KONVERGENSI — BELUM ADA EDIT] Kamu sudah berjalan {used_steps} langkah dan BELUM melakukan perubahan berkas apa pun. \
                     HENTIKAN eksplorasi sekarang! Langsung terapkan perbaikan terbaik yang sudah kamu identifikasi ke berkas target, \
                     atau nyatakan secara eksplisit bahwa masalah tidak dapat diselesaikan beserta alasannya."
                );
                if let Some(Block::ToolResult { content, .. }) = results.last_mut() {
                    content.push_str("\n\n");
                    content.push_str(&conv_notice);
                }
                let log_line = format!(
                    "[anggaran-langkah] konvergensi: {used_steps} langkah tanpa edit — memaksa eksekusi perbaikan"
                );
                match &ui {
                    Some(tx) => {
                        let _ = tx.send(UiEvent::Info(log_line)).await;
                    }
                    None => eprintln!("{log_line}"),
                }
            }
        }
        // Masalah 2 (v0.5.37) + v0.5.49 anti-cache-bust:
        // Hanya ingatkan `update_plan` bila toolset `plan` SUDAH aktif di awal giliran; JANGAN
        // memutasi array `tools` di tengah giliran (yang menghanguskan 25K+ token prompt cache!).
        if !large_plan_reminded
            && !status_only_turn
            && mode == TurnMode::Execute
            && turn_requests_edit
            && tool_calls_executed >= 8
            && active_toolsets.contains("plan")
            && registry.get("update_plan").is_some()
        {
            let plan_empty = ctx
                .plan_state
                .lock()
                .map(|st| st.is_empty())
                .unwrap_or(true);
            if plan_empty {
                large_plan_reminded = true;
                if let Some(Block::ToolResult { content, .. }) = results.last_mut() {
                    content.push_str(
                        "\n\n[DISIPLIN TUGAS BERTAHAP] Giliran ini sudah menjalankan banyak aksi tanpa daftar tahap terlihat. \
                         Panggil `update_plan` sekarang untuk memecah sisa pekerjaan menjadi tahap-tahap jelas dan tutup progres per tahap.",
                    );
                }
            }
        }
        let tool_msg = Message {
            role: Role::Tool,
            content: results,
        };
        persist_message(ctx, &tool_msg);
        messages.push(tool_msg);

        // Multimodal `read_file` gambar (v0.5.28): lampirkan `Block::Image` lewat pesan `Role::User`
        // sesudah `Role::Tool` agar kompatibel 100% di OpenAI/9Router, Anthropic, maupun Gemini.
        if !read_file_images.is_empty() {
            let names: Vec<String> = read_file_images.iter().map(|(n, _)| n.clone()).collect();
            let mut img_blocks: Vec<Block> = Vec::with_capacity(read_file_images.len() + 1);
            img_blocks.push(Block::Text(format!(
                "[Lampiran gambar dari read_file: {}]",
                names.join(", ")
            )));
            for (_, blk) in read_file_images {
                img_blocks.push(blk);
            }
            let img_msg = Message {
                role: Role::User,
                content: img_blocks,
            };
            persist_message(ctx, &img_msg);
            messages.push(img_msg);
        }

        // Mid-Turn Steering (v0.5.50): jika pengguna mengirim koreksi/arahan saat Selena
        // sedang mengeksekusi tool, suntikkan sebagai pesan `Role::User` sintetis sebelum
        // langkah model berikutnya tanpa membatalkan giliran maupun memecah prompt cache.
        if let Some(ref rx_arc) = ctx.steer_rx {
            let mut queued_steers: Vec<String> = Vec::new();
            if let Ok(mut rx_guard) = rx_arc.try_lock() {
                while let Ok(s) = rx_guard.try_recv() {
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        queued_steers.push(trimmed.to_string());
                    }
                }
            }
            if !queued_steers.is_empty() {
                let joined = queued_steers.join("\n---\n");
                let steer_body = format!(
                    "[Koreksi Pengguna di Tengah Proses]\n{joined}\n\n\
                     [Instruksi] Terapkan koreksi pengguna di atas pada langkah berikutnya tanpa mengulang pekerjaan yang sudah benar."
                );
                let steer_msg = Message::text(Role::User, steer_body);
                persist_message(ctx, &steer_msg);
                messages.push(steer_msg);
                let note = format!(
                    "✦ Koreksi pengguna ({}) disuntikkan ke langkah berikutnya.",
                    queued_steers.len()
                );
                match &ui {
                    Some(tx) => {
                        let _ = tx.send(UiEvent::Info(note)).await;
                    }
                    None => eprintln!("[selen] {note}"),
                }
            }
        }

        // Masalah 4 (v0.5.18 — terinspirasi gerbang post-tool SelenCode `agent/turn_preflight.py`:
        // `compress_after_tool_results` & pengecualian pending-round `agent/context_compressor.py` #61932):
        // evaluasi tekanan konteks SEGERA sesudah hasil tool mendarat (di giliran yang sama, SEBELUM
        // panggilan model berikutnya), pangkas bila melampaui ambang absolut, dan catat `pruned_count`
        // langsung pada baris metrik panggilan penelanan ini!
        if ctx.tool_budget.proactive_prune_tokens > 0 {
            let est_post =
                analyze_token_breakdown(messages, &tools, registry.names().len()).total_tokens();
            let anchored_post = if lean_resume {
                if last_provider_prompt_tokens > 0 {
                    last_provider_prompt_tokens
                        .saturating_add(est_post.saturating_sub(last_raw_messages_est_at_call))
                } else {
                    let active_slice = reanchor_current_turn_user_idx(messages)
                        .map(|ts| &messages[ts.min(messages.len())..])
                        .unwrap_or(messages.as_slice());
                    analyze_token_breakdown(active_slice, &tools, registry.names().len())
                        .total_tokens()
                }
            } else if last_provider_prompt_tokens > 0 {
                est_post.max(
                    last_provider_prompt_tokens
                        .saturating_add(est_post.saturating_sub(last_est_tokens_at_call)),
                )
            } else {
                est_post
            };
            let proactive_trigger = proactive_prune_pressure_threshold(
                ctx.context_limit_tokens,
                provider_max_output_tokens,
                ctx.tool_budget.proactive_prune_tokens,
            );
            let effective_min_reclaim_post = cache_aware_proactive_min_reclaim(
                ctx.tool_budget.proactive_prune_min_reclaim_tokens,
                anchored_post,
                ctx.context_limit_tokens,
            );
            if anchored_post >= proactive_trigger
                && anchored_post >= proactive_prune_rearm_tokens
            {
                let active_ts_post = reanchor_current_turn_user_idx(messages);
                let old_res = proactive_prune_context_with_archive_protecting_turn(
                    messages,
                    &prune_dir,
                    anchored_post,
                    proactive_trigger,
                    effective_min_reclaim_post,
                    2,
                    false,
                    active_ts_post,
                );
                let est_after_old =
                    analyze_token_breakdown(messages, &tools, registry.names().len())
                        .total_tokens();
                let batch_res = if est_after_old >= proactive_trigger {
                    prune_oversized_pending_tool_batch_with_archive(
                        messages,
                        &prune_dir,
                        est_after_old,
                        proactive_trigger,
                    )
                } else {
                    Default::default()
                };
                let post_pruned = old_res.pruned_count + batch_res.pruned_count;
                let post_reclaimed = old_res.reclaimed_tokens + batch_res.reclaimed_tokens;
                if post_pruned > 0 {
                    dedup.clear_file_reads();
                    if let Ok(mut tracker) = ctx.read_tracker.lock() {
                        tracker.reset_generation();
                    }
                    let after_est =
                        analyze_token_breakdown(messages, &tools, registry.names().len())
                            .total_tokens();
                    // v0.5.20 Masalah 4 (desain internal SelenCode):
                    // landasan rearm penuh `after + max(reclaimed, proactive_trigger, min_reclaim)`.
                    let runway = post_reclaimed
                        .max(proactive_trigger)
                        .max(ctx.tool_budget.proactive_prune_min_reclaim_tokens);
                    proactive_prune_rearm_tokens = after_est.saturating_add(runway);
                    last_provider_prompt_tokens =
                        last_provider_prompt_tokens.saturating_sub(post_reclaimed);
                    last_est_tokens_at_call = after_est;
                    last_raw_messages_est_at_call = after_est;
                    if let (Some(store), Some(sid)) = (&ctx.store, &ctx.session_id) {
                        let _ = store.add_latest_call_pruned_count(sid, post_pruned);
                        if post_pruned >= 25 {
                            let _ = store.replace_session_messages(sid, messages);
                        }
                    }
                    let note = format!(
                        "✦ Prune proaktif pasca-tool: {} item diringkas (~{} token dibebaskan, arsip tersimpan)",
                        post_pruned, post_reclaimed
                    );
                    match &ui {
                        Some(tx) => {
                            let _ = tx.send(UiEvent::Info(note)).await;
                        }
                        None => eprintln!("[selen] {note}"),
                    }
                }
            }
        }
        if verified_convergence_stop {
            let note = "✦ Disiplin berhenti: verifikasi proyek sudah hijau tanpa edit baru — menutup giliran secara bersih…".to_string();
            match &ui {
                Some(tx) => {
                    let _ = tx.send(UiEvent::Info(note)).await;
                }
                None => eprintln!("[selen] {note}"),
            }
            break;
        }

        // Perbaikan 2 (v0.5.11) — Suntikan nol-pemborosan pasca-langkah-pertama:
        // Bila pada langkah 0 model hanya membaca/memeriksa berkas tanpa memanggil `skill_view`
        // pada tugas debugging/TDD, muat salinan kerja skill sekarang juga di harness sebelum
        // langkah 1 dikirim ke LLM (0 panggilan LLM terbuang, 100% tercatat sebelum edit pertama!).
        if step == 0 && !skill_gate_fired {
            if let Some(req_sk) = required_skill.as_deref() {
                if !loaded_skills_in_turn
                    .keys()
                    .any(|k| k.skill_lower == req_sk && k.ref_path.is_none())
                {
                    if let Some(sv_tool) = registry.get("skill_view") {
                        skill_gate_fired = true;
                        let gate_call_id = "gate_skill_step0".to_string();
                        let gate_args = serde_json::json!({ "name": req_sk });
                        let preview_arg = prepare_tool_preview(
                            "skill_view",
                            &gate_args,
                            ctx.tool_preview_length,
                        );
                        match &ui {
                            Some(tx) => {
                                let _ = tx
                                    .send(UiEvent::ToolStart {
                                        name: "skill_view".into(),
                                        args: preview_arg.clone(),
                                    })
                                    .await;
                            }
                            None => eprintln!(
                                "[tool] {}",
                                format_tool_event_from_preview("skill_view", &preview_arg)
                            ),
                        }
                        let gate_meta = crate::tools::skill::render_skill_view_with_meta(
                            &ctx.cwd, req_sk, None, 1,
                        );
                        let (mut sv_out, sv_err) = match sv_tool.run(gate_args.clone(), ctx).await {
                            Ok(out) => (redact_secrets(&out), false),
                            Err(e) => (redact_secrets(&format!("ERROR: {e}")), true),
                        };
                        if !sv_err {
                            let req_low = req_sk.trim().to_ascii_lowercase();
                            let (fc, dc, pag, pt, tp, fp) = match &gate_meta {
                                Ok(m) => (
                                    m.file_chars,
                                    m.delivered_chars,
                                    m.paginated,
                                    m.part,
                                    m.total_parts,
                                    m.fingerprint.clone(),
                                ),
                                Err(_) => {
                                    let c = sv_out.chars().count();
                                    (
                                        c,
                                        c,
                                        false,
                                        1,
                                        1,
                                        crate::tools::skill::skill_content_fingerprint(&sv_out),
                                    )
                                }
                            };
                            loaded_skills_in_turn.insert(
                                LoadedSkillKey {
                                    skill_lower: req_low,
                                    ref_path: None,
                                    part: pt,
                                },
                                LoadedSkillEntry {
                                    fingerprint: fp,
                                    file_chars: fc,
                                    paginated: pag,
                                    total_parts: tp,
                                },
                            );
                            if let (Some(store), Some(sid)) = (&ctx.store, &ctx.session_id) {
                                let _ = store.record_skill_load_detailed(
                                    sid,
                                    req_sk,
                                    "gate",
                                    surface_name,
                                    None,
                                    false,
                                    fc,
                                    dc,
                                    pag,
                                    pt,
                                    tp,
                                );
                            }
                            sv_out.push_str(
                                "\n\n[Gerbang Skill Harness] Skill dimuat otomatis sebelum langkah edit. \
                                 Ikuti prosedur investigasi/verifikasi di atas.",
                            );
                        }
                        let gate_asst = Message {
                            role: Role::Assistant,
                            content: vec![Block::ToolUse {
                                id: gate_call_id.clone(),
                                name: "skill_view".into(),
                                args: gate_args,
                            }],
                        };
                        persist_message(ctx, &gate_asst);
                        messages.push(gate_asst);
                        let gate_tool = Message {
                            role: Role::Tool,
                            content: vec![Block::ToolResult {
                                id: gate_call_id,
                                content: sv_out.clone(),
                                is_error: sv_err,
                            }],
                        };
                        persist_message(ctx, &gate_tool);
                        messages.push(gate_tool);
                        turn_actions.push(ToolActionEvent {
                            name: "skill_view".into(),
                            preview: preview_arg,
                            is_error: sv_err,
                            error_reason: sv_err.then(|| short_error_reason(&sv_out)),
                        });
                        tool_calls_executed += 1;
                        if let Some(tx) = &ui {
                            let _ = tx
                                .send(UiEvent::ToolDone {
                                    name: "skill_view".into(),
                                    summary: summarize(&sv_out, 200),
                                    is_error: sv_err,
                                })
                                .await;
                        }
                    }
                }
            }
        }

        // Tahap 2 + Fase 2 #2 (v0.5.38): rem buntu sungguhan hanya berhenti setelah
        // `MAX_NO_PROGRESS_ROUNDS` (6) ronde berturut-turut tanpa kemajuan nyata (bukan penolakan gerbang
        // harness & bukan 1 batch paralel gagal).
        if ctx.guard.enabled && loop_guard.is_stagnated() {
            let rounds = loop_guard.no_progress_rounds();
            let stop_note = format!(
                "Buntu sungguhan terdeteksi ({rounds} ronde berturut-turut tanpa kemajuan) — menutup giliran secara jujur."
            );
            match &ui {
                Some(tx) => {
                    let _ = tx.send(UiEvent::Info(stop_note)).await;
                }
                None => eprintln!("[selen] {stop_note}"),
            }
            forced_stop_reason = Some(format!(
                "buntu sungguhan ({rounds} ronde berturut-turut tanpa kemajuan)"
            ));
            break;
        }

        if has_step_cap && step + 1 == max_steps {
            match &ui {
                Some(tx) => {
                    let _ = tx
                        .send(UiEvent::Info(format!(
                            "max_steps ({max_steps}) tercapai — menyusun ringkasan penutup…"
                        )))
                        .await;
                }
                None => eprintln!("[selen] max_steps ({max_steps}) tercapai — menyusun ringkasan penutup…"),
            }
            forced_stop_reason = Some(format!("batas langkah ({max_steps}) tercapai"));
            break;
        }
    }

    // Perbaikan 2 (v0.5.8) + Perbaikan 1 #3 (v0.5.14) + Perbaikan 2/3/4 (v0.5.15) + Masalah 1 (v0.5.37):
    // Penutupan aman untuk giliran mendekati batas waktu jam-dinding (checkpoint persisten + ringkasan parsial)
    // maupun batas langkah eksplisit / stagnasi.
    if let Some(stop_reason) = forced_stop_reason {
        let zero_edit_failure =
            !is_time_budget_checkpoint && turn_requests_edit && corrector.edited_files.is_empty();
        let plan_snapshot: Vec<crate::tools::plan::PlanStep> = ctx
            .plan_state
            .lock()
            .map(|st| st.clone())
            .unwrap_or_default();
        let mut summary_msgs = messages.clone();
        let closing_prompt = if is_time_budget_checkpoint {
            let plan_txt = format_active_plan_for_injection(&plan_snapshot)
                .unwrap_or_else(|| "(belum ada checklist update_plan)".to_string());
            let files_txt = if corrector.edited_files.is_empty() {
                "(belum ada berkas diubah)".to_string()
            } else {
                corrector.edited_files.join(", ")
            };
            format!(
                "{TURN_CHECKPOINT_HEADER} — {stop_reason}. Tool dimatikan agar giliran ditutup aman sebelum timeout gateway. \
                 Jawab dengan teks saja (DILARANG memanggil tool). Awali dengan `{TURN_CHECKPOINT_HEADER}` dan WAJIB memuat:\n\
                 1. **Yang sudah selesai** (sebutkan hasil & berkas nyata: {files_txt})\n\
                 2. **Yang belum selesai** (berdasarkan progres rencana:\n{plan_txt})\n\
                 3. **Langkah berikutnya** yang spesifik agar giliran sambungan (\"Lanjutkan\") langsung meneruskan tanpa mengulang."
            )
        } else if stop_reason.starts_with("buntu sungguhan") {
            format!(
                "[PENUTUP PARSIAL — {stop_reason}] Tool dimatikan karena terjadi beberapa ronde berturut-turut tanpa kemajuan. \
                 Jawab dengan teks saja (DILARANG memanggil tool). Jawaban WAJIB memuat secara jujur: \
                 (1) kendala spesifik yang menghalangi kemajuan, \
                 (2) ringkasan kemajuan parsial yang sudah berhasil dikerjakan, \
                 (3) daftar yang belum selesai, \
                 (4) rekomendasi langkah berikutnya."
            )
        } else {
            format!(
                "[BATAS LANGKAH TERCAPAI — {stop_reason}] Tool dimatikan hingga input pengguna berikutnya. \
                 Jawab dengan teks saja (DILARANG memanggil tool). Jawaban WAJIB memuat: \
                 (1) pernyataan eksplisit bahwa batas langkah tercapai, \
                 (2) ringkasan yang sudah dikerjakan, \
                 (3) daftar yang belum selesai, \
                 (4) rekomendasi langkah berikutnya."
            )
        };
        summary_msgs.push(Message::text(Role::User, closing_prompt));
        let (stx, _) = mpsc::channel::<StreamEvent>(1);
        let p_close = provider.clone();
        let close_timeout_secs = if is_time_budget_checkpoint {
            ctx.turn_deadline
                .map(|dl| {
                    dl.saturating_duration_since(std::time::Instant::now())
                        .as_secs()
                        .saturating_sub(3)
                        .clamp(3, 25)
                })
                .unwrap_or(20)
        } else {
            25
        };
        let closing_res = tokio::time::timeout(
            std::time::Duration::from_secs(close_timeout_secs),
            p_close.stream_chat(&summary_msgs, &[], stx),
        )
        .await;
        let raw_closing = match closing_res {
            Ok(Ok(rep)) if !rep.text.trim().is_empty() => {
                if let Some(u) = rep.usage {
                    persist_usage_kind(ctx, provider.model_name(), Some(u), "main");
                    turn_usage.input_tokens += u.input_tokens;
                    turn_usage.output_tokens += u.output_tokens;
                    turn_usage.cache_read_tokens += u.cache_read_tokens;
                    turn_usage.cache_write_tokens += u.cache_write_tokens;
                    have_usage = true;
                }
                let txt = rep.text.trim().to_string();
                if is_time_budget_checkpoint && !txt.starts_with(TURN_CHECKPOINT_HEADER) {
                    format!("{TURN_CHECKPOINT_HEADER}\n\n{txt}")
                } else {
                    txt
                }
            }
            _ if is_time_budget_checkpoint => build_time_budget_checkpoint_summary(
                &stop_reason,
                &plan_snapshot,
                &corrector.edited_files,
                &turn_actions,
            ),
            _ => build_template_closing_summary_with_status(
                &turn_actions,
                &stop_reason,
                zero_edit_failure,
            ),
        };
        let mut closing_text = enforce_zero_edit_failure_header(&raw_closing, zero_edit_failure);
        if let Some(ver_line) = corrector.closing_verification_summary_line(turn_requests_edit) {
            if !closing_text.contains(&ver_line) {
                closing_text.push_str("\n\n");
                closing_text.push_str(&ver_line);
            }
        }
        if let Some(test_line) = corrector.closing_test_files_note() {
            if !closing_text.contains(&test_line) {
                closing_text.push_str("\n");
                closing_text.push_str(&test_line);
            }
        }
        if is_time_budget_checkpoint {
            if let (Some(store), Some(sid)) = (&ctx.store, &ctx.session_id) {
                let plan_json =
                    serde_json::to_string(&plan_snapshot).unwrap_or_else(|_| "[]".to_string());
                let edited_json = serde_json::to_string(&corrector.edited_files)
                    .unwrap_or_else(|_| "[]".to_string());
                let _ = store.save_session_checkpoint(
                    sid,
                    &stop_reason,
                    &closing_text,
                    &plan_json,
                    &edited_json,
                );
            }
            ctx.sandbox.record_audit(
                "turn_checkpoint",
                &format!("session={sid_for_archive}"),
                true,
                &format!("checkpoint tersimpan aman: {stop_reason}"),
            );
        }
        let closing_msg = Message::text(Role::Assistant, closing_text.clone());
        persist_message(ctx, &closing_msg);
        messages.push(closing_msg);
        match &ui {
            Some(tx) => {
                let _ = tx.send(UiEvent::Token(closing_text.clone())).await;
            }
            None => println!("{closing_text}"),
        }
        last_text = closing_text;
    } else if verified_convergence_stop {
        // Masalah 1 (v0.5.19): konvergensi bersih ketika verifikasi proyek sudah HIJAU dan
        // model mencoba mengulang perintah verifikasi identik berulang kali tanpa edit baru.
        let mut summary_msgs = messages.clone();
        summary_msgs.push(Message::text(
            Role::User,
            "[KONVERGENSI VERIFIKASI HIJAU] Seluruh verifikasi proyek sudah LULUS tanpa perubahan berkas baru. \
             Tool dimatikan — tulis ringkasan akhir yang ringkas dan faktual (berkas yang dibuat/diubah serta hasil verifikasi yang lulus)."
                .to_string(),
        ));
        let (stx, _) = mpsc::channel::<StreamEvent>(1);
        let p_close = provider.clone();
        let closing_res = tokio::time::timeout(
            std::time::Duration::from_secs(25),
            p_close.stream_chat(&summary_msgs, &[], stx),
        )
        .await;
        let mut closing_text = match closing_res {
            Ok(Ok(rep)) if !rep.text.trim().is_empty() => {
                if let Some(u) = rep.usage {
                    persist_usage_kind(ctx, provider.model_name(), Some(u), "main");
                    turn_usage.input_tokens += u.input_tokens;
                    turn_usage.output_tokens += u.output_tokens;
                    turn_usage.cache_read_tokens += u.cache_read_tokens;
                    turn_usage.cache_write_tokens += u.cache_write_tokens;
                    have_usage = true;
                }
                rep.text.trim().to_string()
            }
            _ => {
                let files = if corrector.edited_files.is_empty() {
                    "(tidak ada perubahan berkas)".to_string()
                } else {
                    corrector.edited_files.join(", ")
                };
                format!(
                    "Tugas selesai dan terverifikasi lulus.\n- Berkas diubah: {files}"
                )
            }
        };
        if let Some(ver_line) = corrector.closing_verification_summary_line(turn_requests_edit) {
            if !closing_text.contains(&ver_line) {
                closing_text.push_str("\n\n");
                closing_text.push_str(&ver_line);
            }
        }
        if let Some(test_line) = corrector.closing_test_files_note() {
            if !closing_text.contains(&test_line) {
                closing_text.push_str("\n");
                closing_text.push_str(&test_line);
            }
        }
        let closing_msg = Message::text(Role::Assistant, closing_text.clone());
        persist_message(ctx, &closing_msg);
        messages.push(closing_msg);
        match &ui {
            Some(tx) => {
                let _ = tx.send(UiEvent::Token(closing_text.clone())).await;
            }
            None => println!("{closing_text}"),
        }
        last_text = closing_text;
    }
    if let Some(cp_id) = turn_checkpoint_id {
        if corrector.edited_files.is_empty() {
            if let Ok(mut st) = ctx.undo_stack.lock() {
                st.discard_empty_checkpoint(cp_id);
            }
        }
    }
    finalize_turn_run_changes(ctx, pre_run_guard.take_snapshot().as_ref(), undo_start_mark, &ui).await;
    if turn_llm_calls > 0 && have_usage {
        let usage_line = format_turn_usage_summary_line(turn_llm_calls, &turn_usage);
        match &ui {
            Some(tx) => {
                let _ = tx.send(UiEvent::Info(usage_line)).await;
            }
            None => eprintln!("[selen] {usage_line}"),
        }
    }
    if let Some(tx) = &ui {
        let _ = tx
            .send(UiEvent::TurnDone {
                usage: have_usage.then_some(turn_usage),
            })
            .await;
    }
    Ok((last_text, have_usage.then_some(turn_usage)))
}

/// Persentase pemakaian konteks (0..=100), dibulatkan ke atas agar pemakaian
/// kecil yang nyata (>0 token) tidak tampil sebagai 0%.
fn calc_context_pct(tokens: usize, limit: usize) -> u8 {
    if limit == 0 || tokens == 0 {
        return 0;
    }
    ((tokens.saturating_mul(100) + limit - 1) / limit).min(100) as u8
}

/// Penjaga RAII (`v0.5.83`): memastikan snapshot `run_changes` tetap tersimpan ke SQLite
/// meskipun giliran berakhir lebih awal karena error, pembatalan, atau abort paksa di Web,
/// sehingga berkas yang sudah dimodifikasi/dihapus tetap dapat dipulihkan secara atomik.
struct RunChangesDropGuard {
    snapshot: Option<crate::run_changes::PreRunSnapshot>,
    store: Option<Arc<crate::store::Store>>,
    undo_stack: Arc<std::sync::Mutex<crate::tools::undo::UndoStack>>,
    last_run_changes: Arc<std::sync::Mutex<Option<crate::run_changes::RunChangeSummary>>>,
    run_id: Option<String>,
    session_id: Option<String>,
    undo_start_mark: usize,
}

impl RunChangesDropGuard {
    fn take_snapshot(&mut self) -> Option<crate::run_changes::PreRunSnapshot> {
        self.snapshot.take()
    }
}

impl Drop for RunChangesDropGuard {
    fn drop(&mut self) {
        let Some(snap) = self.snapshot.take() else {
            return;
        };
        let extra_snaps = self
            .undo_stack
            .lock()
            .map(|st| st.first_before_snapshots_since(self.undo_start_mark))
            .unwrap_or_default();
        let run_id = self
            .run_id
            .clone()
            .unwrap_or_else(|| format!("run-{}", uuid::Uuid::new_v4().simple()));
        let sid = self.session_id.as_deref().unwrap_or("");
        let turn_id = if let (Some(store), Some(s)) = (&self.store, self.session_id.as_deref()) {
            store.latest_user_message_id(s).unwrap_or(0)
        } else {
            0
        };
        let record = snap.diff_against_disk(&run_id, sid, turn_id, &extra_snaps);
        if record.file_count == 0 {
            return;
        }
        if let Some(store) = &self.store {
            let _ = store.save_run_changes(&record);
        }
        if let Ok(mut slot) = self.last_run_changes.lock() {
            *slot = Some(record.to_summary());
        }
    }
}

/// Ringkasan 1 baris: ambil baris pertama non-kosong, potong di batas char.
async fn finalize_turn_run_changes(
    ctx: &Ctx,
    pre_run_snapshot: Option<&crate::run_changes::PreRunSnapshot>,
    undo_start_mark: usize,
    ui: &Option<mpsc::Sender<UiEvent>>,
) {
    let Some(snap) = pre_run_snapshot else {
        return;
    };
    let extra_snaps = ctx
        .undo_stack
        .lock()
        .map(|st| st.first_before_snapshots_since(undo_start_mark))
        .unwrap_or_default();
    let run_id = ctx
        .active_run_id
        .clone()
        .unwrap_or_else(|| format!("run-{}", uuid::Uuid::new_v4().simple()));
    let sid = ctx.session_id.as_deref().unwrap_or("");
    let turn_id = if let (Some(store), Some(s)) = (&ctx.store, ctx.session_id.as_deref()) {
        store.latest_user_message_id(s).unwrap_or(0)
    } else {
        0
    };
    let record = snap.diff_against_disk(&run_id, sid, turn_id, &extra_snaps);
    if record.file_count == 0 {
        return;
    }
    if let Some(store) = &ctx.store {
        let _ = store.save_run_changes(&record);
    }
    let summary = record.to_summary();
    if let Ok(mut slot) = ctx.last_run_changes.lock() {
        *slot = Some(summary.clone());
    }
    // Pada permukaan Terminal (CLI / TUI / Plain), cetak blok ringkasan ringkas di akhir giliran
    // (maks 10 berkas + petunjuk `/diff <berkas>`). Web & Telegram menyajikan pada permukaannya sendiri.
    if ctx.surface_name() == "cli" {
        if let Some(block) = crate::run_changes::format_cli_changes_block(
            &summary,
            crate::run_changes::DEFAULT_SUMMARY_MAX_FILES,
        ) {
            match ui {
                Some(tx) => {
                    let _ = tx.send(UiEvent::Info(block)).await;
                }
                None => eprintln!("{block}"),
            }
        }
    }
}

fn summarize(s: &str, max: usize) -> String {
    let first = s.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    let mut out: String = first.chars().take(max).collect();
    if first.chars().count() > max {
        out.push('…');
    }
    out
}

/// Tahap 4 — Terapkan anggaran hasil tool:
/// 1. Khusus `run_shell`: bila melebihi `shell_cap_chars` (default 12.000) atau `spillover_chars` (50.000),
///    SELALU arsipkan output utuh ke file spillover lebih dulu agar tidak ada baris yang hilang, lalu
///    kembalikan pratinjau 40% kepala / 60% ekor + path arsipnya.
/// 2. Tool lain: spillover ke file bila hasil tunggal > `spillover_chars` (default 50.000 char).
/// 3. Budget agregat per turn: bila `turn_tool_chars_used` akan melampaui `turn_budget`, spill hasil besar duluan.
/// 4. Tool lain <= batas: potong aman di batas 16KB.
fn shape_tool_output(
    session_id: &str,
    call_id: &str,
    tool_name: &str,
    redacted: String,
    budget: &crate::config::ToolBudgetCfg,
    turn_tool_chars_used: &mut usize,
    turn_budget: usize,
) -> String {
    let char_len = redacted.chars().count();
    // v0.5.75: hasil `skill_view` DIKECUALIKAN total dari spillover, turn_budget, dan truncate 16KB!
    // `SkillView` sendiri sudah menerapkan paginasi eksplisit (`SKILL_VIEW_PAGE_MAX_CHARS = 24.000`)
    // untuk berkas raksasa sehingga tidak akan pernah meledakkan konteks maupun meringkas diam-diam.
    if tool_name == "skill_view" {
        *turn_tool_chars_used += char_len;
        return redacted;
    }
    if matches!(tool_name, "run_shell" | "shell_session_exec") {
        let cap = budget.shell_cap_chars.max(1_000);
        if char_len > budget.spillover_chars && budget.spillover_chars > 0 {
            if let Some(spilled) = spillover_with_preview(
                session_id,
                call_id,
                tool_name,
                &redacted,
                budget.spillover_chars,
                2_400,
            ) {
                *turn_tool_chars_used += spilled.chars().count();
                return spilled;
            }
        }
        if char_len > cap {
            let preview_cap = cap.min(4_000);
            if let Some(spilled) = spillover_with_preview(
                session_id,
                call_id,
                tool_name,
                &redacted,
                cap,
                preview_cap,
            ) {
                *turn_tool_chars_used += spilled.chars().count();
                return spilled;
            }
            let cut = crate::agent::context::compact_shell_output_error_aware(&redacted, cap);
            *turn_tool_chars_used += cut.chars().count();
            return cut;
        }
    }
    if let Some(spilled) = spillover_if_needed(
        session_id,
        call_id,
        tool_name,
        &redacted,
        budget.spillover_chars,
    ) {
        *turn_tool_chars_used += spilled.chars().count();
        return spilled;
    }
    // v0.5.38 (port DeepSeek Harness `packages/spill/spill-policy/src/index.ts:136`):
    // JANGAN memaksa spillover pada `read_file` karena `turn_budget` — `read_file` sudah
    // terpaginasi (`DEFAULT_FILE_READ_LINES=250` / `MAX_CHARS=16KB`) dan memotong bagian tengah
    // `read_file` menyebabkan `edit_file` gagal `'old' tidak ditemukan` (temuan T30 msg 3348/3350!).
    if tool_name != "read_file" && *turn_tool_chars_used + char_len > turn_budget && char_len > 2_000 {
        if let Some(spilled) = spillover_if_needed(session_id, call_id, tool_name, &redacted, 1) {
            *turn_tool_chars_used += spilled.chars().count();
            return spilled;
        }
    }
    let shaped = if matches!(tool_name, "run_shell" | "shell_session_exec") {
        crate::agent::context::compact_shell_output_error_aware(
            &redacted,
            budget.shell_cap_chars.max(1_000),
        )
    } else {
        truncate(redacted)
    };
    *turn_tool_chars_used += shaped.chars().count();
    shaped
}

/// Potong hasil tool ekstrem sebagai jaring pengaman patologi (64KB, aman UTF-8; hasil > 50KB
/// sudah diarsipkan penuh lebih dulu oleh `spillover_if_needed`, `v0.5.76`).
fn truncate(s: String) -> String {
    const MAX: usize = 64 * 1024;
    if s.len() <= MAX {
        s
    } else {
        let mut end = MAX;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        let mut cut = s;
        cut.truncate(end);
        cut.push_str("\n... (hasil dipotong 64KB)");
        cut
    }
}

/// Ekstrak lampiran gambar multimodal `@path/ke/gambar.(png|jpg|jpeg|webp|gif)` dari prompt user.
/// Maksimal 4 gambar & 6 MB per gambar; menolak file rahasia.
fn extract_at_images(cwd: &std::path::Path, prompt: &str) -> (Vec<Block>, Vec<String>) {
    const MAX_IMAGES: usize = 4;
    const MAX_IMAGE_BYTES: u64 = 6 * 1024 * 1024;
    let mut blocks = Vec::new();
    let mut names = Vec::new();
    let mut seen = std::collections::HashSet::new();

    for raw_tok in prompt.split_whitespace() {
        if blocks.len() >= MAX_IMAGES {
            break;
        }
        let tok = raw_tok.trim_matches(|c: char| matches!(c, ',' | ';' | ')' | '(' | '"' | '\'' | '`'));
        let Some(rel) = tok.strip_prefix('@') else {
            continue;
        };
        if rel.is_empty() || !seen.insert(rel.to_string()) {
            continue;
        }
        let cand = std::path::Path::new(rel);
        let Some(mime) = crate::providers::detect_image_mime(cand) else {
            continue;
        };
        let resolved = match crate::security::resolve_in_sandbox(cwd, cand) {
            Ok(p) => p,
            Err(_) => continue,
        };
        if crate::security::is_secret_file(&resolved) || !resolved.is_file() {
            continue;
        }
        let Ok(meta) = std::fs::metadata(&resolved) else {
            continue;
        };
        if meta.len() == 0 || meta.len() > MAX_IMAGE_BYTES {
            continue;
        }
        if let Ok(bytes) = std::fs::read(&resolved) {
            blocks.push(Block::Image {
                media_type: mime.to_string(),
                data_base64: crate::providers::encode_base64(&bytes),
            });
            names.push(rel.to_string());
        }
    }
    (blocks, names)
}

/// Ekstrak blok `<available_skills>...</available_skills>` dari teks prompt sistem agar
/// digest katalog skill awal cocok persis dengan digest katalog live dari `format_skills_prompt_section`.
fn extract_available_skills_block(text: &str) -> Option<&str> {
    let start = text.find("<available_skills>")?;
    let end_rel = text[start..].find("</available_skills>")?;
    let end = start + end_rel + "</available_skills>".len();
    Some(&text[start..end])
}
