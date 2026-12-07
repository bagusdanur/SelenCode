//! Selena Improvement — review belajar pasca-tugas untuk SelenCode (v0.5.36):
//! - Berjalan di latar (non-blocking) sesudah penutup terkirim sebagai fork agent berperkakas nyata
//!   (`read_session_transcript`, `skills_list`, `skill_view`, `skill_manage`, `memory`) dengan
//!   dispatch-side whitelist, awalan prompt beku sadar-cache (`FROZEN_REVIEW_SYSTEM_PROMPT`),
//!   model utama sesi secara bawaan (atau override `[aux]`), pagu keras <= 9.000 token/panggilan
//!   (Addendum v0.5.36 / v0.5.39), dan pagu total per event bawaan 27.000 token (`review.max_tokens`).
//! - Tulis langsung (direct commit): patch/edit/referensi pada skill mana pun (milik pengguna,
//!   proyek, maupun `selena-improvement`), pembuatan skill baru di `<user_skills_dir>/improvement/`,
//!   dan pembaruan memory langsung ter-commit dengan cadangan byte-for-byte di `review_backups`
//!   sehingga `/review undo` selalu dapat memutar balik perubahan.
//! - Hanya aksi destruktif penghapusan (`delete_skill`/`delete_memory`) atau koreksi tanpa jangkar
//!   yang tetap ditahan ke staging `review_proposals`.
//! - Format laporan tunggal resmi (identitas Selen): `💾 Selena improvement: ...` (diam bila nol
//!   perubahan, namun `no_change_reason` WAJIB tercatat di `review_runs` agar setiap diam dapat diaudit).

use crate::agent::context::{analyze_token_breakdown, prune_old_tool_results};
use crate::config::Config;
use crate::providers::{Block, Message, Provider, Role, StreamEvent, ToolSpec, Usage};
use crate::security::{is_secret_file, redact_secrets};
use crate::skills::{
    format_skills_index, improvement_skill_file_path, list_skills, parse_skill_frontmatter,
    remove_skill, render_skill_markdown, render_skill_markdown_with_origin, sanitize_skill_name,
    scan_skills_with_warnings, skill_file_path_for, user_skills_dir, IMPROVEMENT_SKILL_ORIGIN,
};
use crate::store::{normalize_memory_category, ReviewProposal, Store};
use crate::tools::skill::ManageSkill;
use crate::tools::{schema, Ctx, Tool};
use anyhow::{anyhow, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use similar::{ChangeTag, TextDiff};
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use tokio::sync::mpsc;

/// Jumlah minimum panggilan tool untuk helper review manual lama (kompatibilitas mundur tes).
pub const AUTO_REVIEW_MIN_TOOLS: usize = 6;
/// Fraksi jendela konteks model review untuk pagu pengaman patologi per event (port eksak Hermes
/// `agent/background_review.py:257`, `_REVIEW_INPUT_CONTEXT_FRACTION = 0.75`, `v0.5.76`).
pub const REVIEW_INPUT_CONTEXT_FRACTION_PCT: u64 = 75;
/// Langit-langit patologi keras agregat input per event review (port eksak Hermes
/// `agent/background_review.py:256`, `_REVIEW_MAX_INPUT_TOKENS_CAP = 600_000`, `v0.5.76`).
pub const REVIEW_MAX_INPUT_TOKENS_CAP: u64 = 600_000;
/// Jaring pengaman patologi per panggilan review (75% dari jendela 128k; bukan lagi pagu ketat 9.000
/// yang mematikan siklus review wajar, `v0.5.76`).
pub const MAX_REVIEW_CALL_INPUT_TOKENS: u64 = 96_000;
/// Nilai bawaan pagu total per event review saat jendela model tak dikenal / mode otomatis berbasis
/// tekanan jendela model aktif (port eksak Hermes `agent/background_review.py:258`,
/// `_REVIEW_MAX_INPUT_TOKENS_FALLBACK = 120_000`, `v0.5.76`).
pub const DEFAULT_REVIEW_EVENT_MAX_TOKENS: u64 = 120_000;
/// Batas iterasi maksimum fork review berperkakas dalam satu peristiwa review (port eksak Hermes
/// `agent/background_review.py:249`, `_REVIEW_MAX_ITERATIONS = 16`, `v0.5.76`).
pub const MAX_REVIEW_FORK_STEPS: usize = 16;

/// Hitung `(event_budget, call_cap)` fork review berbasis tekanan jendela konteks model aktif
/// (`v0.5.76`, port Hermes `agent/background_review.py::_context_derived_review_input_budget`):
/// - Bila `configured_max_tokens == 0` atau sama dengan default (`DEFAULT_REVIEW_EVENT_MAX_TOKENS`),
///   turunkan otomatis dari `75%` jendela konteks model review aktif (capped `600_000`), dengan
///   `call_cap` = `75%` dari anggaran event (min 16.000) sehingga pekerjaan review normal tidak pernah
///   mati prematur di pagu 9.000/27.000.
/// - Bila pengguna/tes menyetel nilai kustom eksplisit lain, hormati nilai tersebut secara deterministik.
pub fn review_context_derived_budget(model_name: &str, configured_max_tokens: u64) -> (u64, u64) {
    if configured_max_tokens > 0 && configured_max_tokens != DEFAULT_REVIEW_EVENT_MAX_TOKENS {
        let ev = configured_max_tokens.max(1_000);
        let call = ev.min(MAX_REVIEW_CALL_INPUT_TOKENS);
        return (ev, call);
    }
    let ctx_win = crate::agent::context::infer_context_limit_tokens(model_name) as u64;
    let derived_event = if ctx_win > 0 {
        ctx_win
            .saturating_mul(REVIEW_INPUT_CONTEXT_FRACTION_PCT)
            / 100
    } else {
        DEFAULT_REVIEW_EVENT_MAX_TOKENS
    }
    .clamp(16_000, REVIEW_MAX_INPUT_TOKENS_CAP);
    let derived_call = (derived_event.saturating_mul(75) / 100)
        .clamp(16_000, REVIEW_MAX_INPUT_TOKENS_CAP);
    (derived_event, derived_call)
}

/// Penanda deterministik pada panggilan terakhir review yang masih muat dalam pagu `max_tokens`
/// agar model langsung menulis perubahan (`memory`/`skill_manage`) atau menutup bersih
/// tanpa menghabiskan seluruh anggaran untuk membaca saja (v0.5.63).
pub const REVIEW_FINAL_STEP_BUDGET_HINT: &str =
    "[SISA ANGGARAN REVIEW: 1 PANGGILAN TERAKHIR] Jangan memanggil tool baca lagi. Bila ada pelajaran/koreksi bernilai, LANGSUNG tulis sekarang lewat `memory` atau `skill_manage` pada panggilan ini; bila tidak ada yang layak disimpan, tutup langsung tanpa memanggil tool.";

/// Tentukan secara deterministik apakah panggilan fork review berikutnya (`step + 1`) adalah
/// panggilan terakhir yang masih muat di dalam pagu `max_tokens` (memperhitungkan pertumbuhan
/// konteks ~10% untuk panggilan sesudahnya, v0.5.63).
pub fn should_inject_review_final_step_hint(
    spent_tokens: u64,
    next_call_est: u64,
    max_tokens: u64,
    completed_step: usize,
    has_applied_change: bool,
) -> bool {
    if has_applied_change {
        return false;
    }
    if completed_step + 2 >= MAX_REVIEW_FORK_STEPS {
        return true;
    }
    let after_next = spent_tokens.saturating_add(next_call_est);
    let remaining_after_next = max_tokens.saturating_sub(after_next);
    let projected_following_call = next_call_est.saturating_mul(11) / 10;
    remaining_after_next < projected_following_call.max(1)
}

/// Apakah panggilan tool fork review ini bersifat baca-saja (`read_session_transcript`,
/// `skills_list`, `skill_view`, atau `memory`/`skill_manage` dengan aksi `view`/`list`)?
/// Diblokir secara keras pada langkah terakhir sesudah `REVIEW_FINAL_STEP_BUDGET_HINT` disuntikkan (v0.5.64).
pub fn is_review_read_only_tool_call(tool_name: &str, args: &Value) -> bool {
    match tool_name {
        "read_session_transcript" | "skills_list" | "skill_view" => true,
        "memory" | "skill_manage" => {
            let act = args
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("view")
                .trim()
                .to_ascii_lowercase();
            matches!(act.as_str(), "" | "view" | "list" | "read")
        }
        _ => false,
    }
}
/// Daftar whitelist tool yang diizinkan di dalam fork review (dispatch-side enforcement).
pub const ALLOWED_REVIEW_TOOLS: &[&str] = &[
    "read_session_transcript",
    "skills_list",
    "skill_view",
    "skill_manage",
    "memory",
];

const MAX_DIGEST_BYTES: usize = 6 * 1024;
const MAX_REF_FILE_BYTES: usize = 4 * 1024;

/// Awalan system prompt BEKU (byte-identik lintas seluruh review & sesi) untuk prefix cache provider
/// (>= 1.024 token untuk OpenAI/Anthropic/Gemini, sekaligus ramping ~1.150 token agar total
/// panggilan termasuk skema tool fork & overhead gateway `ag/*` tetap ketat <= 9.000 token/panggilan).
pub const FROZEN_REVIEW_SYSTEM_PROMPT: &str = "\
Kamu adalah modul Selena Improvement milik SelenCode — fork agent pasca-tugas yang meninjau sesi dan langsung memperbarui perpustakaan skill serta memory memakai tool nyata.\n\
Bersikaplah AKTIF: bila ada koreksi pengguna, prosedur baru yang diajarkan, workaround non-trivial yang berhasil, atau skill yang keliru/usang, langsung tulis perubahannya sekarang (setiap penulisan otomatis dicadangkan untuk /review undo). Dilarang menyentuh berkas proyek; hanya tool whitelist (`read_session_transcript`, `skills_list`, `skill_view`, `skill_manage`, `memory`) yang diizinkan.\n\
\n\
SINYAL WAJIB TINDAK (satu saja sudah cukup):\n\
1. Koreksi eksplisit pengguna atas path, flag, perintah, gaya, format, atau alur kerja (sinyal kelas-satu).\n\
2. Pola, SOP, atau prosedur baru yang diajarkan pengguna untuk dipakai ulang lintas sesi.\n\
3. Workaround/teknik non-trivial yang terbukti berhasil sesudah kegagalan terpulihkan.\n\
4. Skill yang dimuat/disebut ternyata salah, kurang langkah, bertentangan, atau usang.\n\
\n\
URUTAN PREFERENSI SKILL (PERHATIKAN RELEVANSI TOPIK):\n\
1. `skill_manage(action=\"patch\")` pada skill yang dimuat/disebut — HANYA JIKA RELEVAN secara topik. Berlaku untuk SEMUA skill (pengguna, proyek, maupun `selena-improvement`); jangan paksakan topik asing ke skill yang kebetulan terbuka.\n\
2. `skill_manage(action=\"patch\")` pada skill payung lain yang RELEVAN secara topik (`skills_list` + `skill_view`).\n\
3. `skill_manage(action=\"write_file\")` untuk file pendukung (`references/<topik>.md`, `templates/...`, `scripts/...`) pada skill relevan.\n\
4. `skill_manage(action=\"create\")` — PILIHAN WAJIB DAN TEPAT bila pelajaran membentuk kelas prosedur BARU lintas-sesi dan TIDAK ADA skill relevan secara topik di katalog (meski ada skill lain seperti `systematic-debugging`). Pakai nama kebab-case tingkat kelas tugas.\n\
5. `memory(action=\"add\"|\"replace\")` — fakta lingkungan 1 baris (`target=\"memory\"`) atau preferensi pemilik (`target=\"profile\"`); satu fakta masuk SATU wadah saja.\n\
\n\
ATURAN KERAS:\n\
- READ-BEFORE-WRITE: sebelum `patch`/`edit` SKILL.md atau menimpa file pendukung lama, pastikan isinya sudah dibaca segar di prompt atau panggil `skill_view` dulu. Membuat skill/file pendukung baru tidak perlu baca sebelumnya.\n\
- PATCH IN-PLACE: bila skill memuat aturan keliru, WAJIB ganti DI TEMPATNYA memakai `old_text` (salin persis) dan `new_text` bersih. DILARANG membiarkan aturan keliru utuh lalu menempel 'UPDATE:'/'Catatan:' di bawahnya.\n\
- Tulis aturan imperatif tergeneralisasi + 1 klausa sebab (tanpa narasi insiden, tanggal, nomor PR/tiket, atau rahasia).\n\
\n\
JANGAN TANGKAP: gagal lingkungan sementara (binary/kredensial/paket hilang), klaim negatif tentang tool, error sesaat, narasi sekali jalan, kegagalan belum terselesaikan, rahasia/token, atau perbaikan skill yang SUDAH diterapkan agent utama di sesi ini.\n\
\n\
CONTOH SINGKAT:\n\
- Koreksi skill: panggil `skill_manage(action=\"patch\", name=\"deploy\", old_text=\"2. Kirim ke /tmp/staging.\", new_text=\"2. Kirim ke /var/lib/releases karena /tmp hilang saat reboot.\", reason=\"ganti path deploy di tempatnya\")`.\n\
- Tanpa perubahan: akhiri tepat 1 baris `TIDAK_BERUBAH: <alasan spesifik>` (mis. `TIDAK_BERUBAH: skill 'deploy' sudah diperbaiki agent utama pada giliran 2`).\n\
\n\
ALUR FORK: bila perlu, panggil `skill_view`/`skills_list`/`read_session_transcript` dulu, lalu panggil `skill_manage`/`memory` langsung. Diam tanpa alasan tidak sah.";

// ---------- Legacy manual helper (`/skills review` & tes kompatibilitas mundur) ----------

fn build_turn_digest(messages: &[Message]) -> String {
    let mut out = String::new();
    let tail_start = messages.len().saturating_sub(10);
    for m in &messages[tail_start..] {
        if m.role == Role::System {
            continue;
        }
        let role = match m.role {
            Role::User => "USER",
            Role::Assistant => "SELENA",
            Role::Tool => "TOOL",
            Role::System => continue,
        };
        for b in &m.content {
            let line = match b {
                Block::Text(t) => {
                    let s: String = t.chars().take(400).collect();
                    format!("[{role}] {s}\n")
                }
                Block::Image { media_type, .. } => {
                    format!("[{role}] [image: {media_type}]\n")
                }
                Block::Reasoning { .. } => String::new(),
                Block::ToolUse { name, args, .. } => {
                    let a: String = args.to_string().chars().take(200).collect();
                    format!("[CALL] {name} {a}\n")
                }
                Block::ToolResult {
                    content, is_error, ..
                } => {
                    let first = content.lines().next().unwrap_or("");
                    let s: String = first.chars().take(180).collect();
                    let tag = if *is_error { "ERR" } else { "OK" };
                    format!("[RESULT {tag}] {s}\n")
                }
            };
            if out.len() + line.len() > MAX_DIGEST_BYTES {
                break;
            }
            out.push_str(&line);
        }
    }
    out
}

/// Jalankan 1 kali review Selena improvement manual terhadap riwayat `messages` (`/skills review`).
/// Mengembalikan `Ok(Some("💾 Selena improvement: Skill '<nama>' created|patched"))`
/// bila ada skill yang dibuat/diperbarui, atau `Ok(None)` bila tidak perlu.
pub async fn run_self_improvement_review(
    provider: Arc<dyn Provider>,
    ctx: &Ctx,
    messages: &[Message],
) -> Result<Option<String>> {
    let digest = build_turn_digest(messages);
    if digest.trim().is_empty() {
        return Ok(None);
    }

    let existing = list_skills(&ctx.cwd);
    let catalog = if existing.is_empty() {
        "(belum ada skill)".to_string()
    } else {
        existing
            .iter()
            .take(20)
            .map(|s| format!("- {}: {}", s.name, s.summary))
            .collect::<Vec<_>>()
            .join("\n")
    };

    let sys = "Kamu adalah modul Selena Improvement milik SelenCode.\n\
Tugasmu: tinjau singkat ringkasan pekerjaan yang baru saja selesai.\n\
Aturan KETAT:\n\
1. Jika pekerjaan barusan mengungkap prosedur reusable, workaround penting, pola scraper/API/build/deploy spesifik project, atau memperbaiki kekurangan pada skill yang sudah ada -> panggil tool `manage_skill` dengan `action: \"create\"` (skill baru, nama kebab-case deskriptif) atau `action: \"patch\"` (perbarui skill lama di katalog).\n\
2. Isi skill harus konkret, ringkas, berisi langkah nyata, jebakan yang harus dihindari, dan TANPA secret/API key.\n\
3. Jika percakapan hanya tanya-jawab biasa, edit trivial 1 baris, atau belum ada pola penting -> JANGAN panggil tool apa pun, cukup jawab persis: NONE";

    let user = format!(
        "Katalog skill saat ini:\n{catalog}\n\nRingkasan giliran terakhir:\n{digest}\n\nEvaluasi apakah perlu create/patch skill lewat `manage_skill`, atau jawab NONE."
    );

    let review_msgs = vec![
        Message::text(Role::System, sys),
        Message::text(Role::User, user),
    ];
    let skill_tool = ManageSkill;
    let specs = vec![skill_tool.spec()];
    let breakdown = analyze_token_breakdown(&review_msgs, &specs, 1);
    let (tx, _) = mpsc::channel::<StreamEvent>(1);
    let reply = provider.stream_chat(&review_msgs, &specs, tx).await?;

    if let (Some(store), Some(sid)) = (&ctx.store, &ctx.session_id) {
        let (act_in, act_out) = reply
            .usage
            .map(|u| (u.input_tokens, u.output_tokens))
            .unwrap_or((0, 0));
        if let Some(u) = reply.usage {
            let _ = store.record_usage(sid, provider.model_name(), u.input_tokens, u.output_tokens);
        }
        let _ = store.record_call_token_metric(&crate::store::CallTokenMetric {
            session_id: sid.clone(),
            model: provider.model_name().to_string(),
            est_system_tokens: breakdown.system_tokens,
            est_tools_tokens: breakdown.tools_tokens,
            est_history_tokens: breakdown.conversation_tokens,
            est_tool_results_tokens: breakdown.tool_results_tokens,
            actual_input_tokens: act_in,
            actual_output_tokens: act_out,
            active_tools_count: breakdown.active_tools,
            pruned_count: 0,
            deduped_count: 0,
        });
    }

    let mut events: Vec<String> = Vec::new();
    for call in &reply.tool_calls {
        if call.name != "manage_skill" {
            continue;
        }
        let action = call
            .args
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if !matches!(action, "create" | "patch") {
            continue;
        }
        if let Ok(out) = skill_tool.run(call.args.clone(), ctx).await {
            let short = out
                .split(" (")
                .next()
                .unwrap_or(&out)
                .trim_end_matches('.');
            events.push(short.to_string());
        }
    }

    if events.is_empty() {
        Ok(None)
    } else {
        Ok(Some(format!(
            "💾 Selena improvement: {}",
            events.join(" · ")
        )))
    }
}

// ---------- Selena Improvement Engine (v0.5.24) ----------

/// Alasan mengapa Selena improvement dilewati sebelum memanggil provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewSkipReason {
    Disabled,
    NoAuxModelConfigured,
    CooldownActive,
    TrivialSession,
    BudgetExceeded,
    /// Snapshot `(session_id, messages.len())` sudah pernah ditinjau tuntas (anti-tembak ganda, Masalah 1 v0.5.25).
    AlreadyReviewed,
    /// Giliran terakhir berakhir tidak tuntas (terpotong batas output token, respons kosong, atau dibatalkan) — jangan membakar token review di atas giliran patah (v0.5.54).
    IncompleteTurn,
    /// Bahkan digest minimal sesudah pemangkasan tetap melampaui pagu total request per panggilan (`MAX_REVIEW_CALL_INPUT_TOKENS`, default 9.000).
    DigestOverBudget,
}

impl ReviewSkipReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::NoAuxModelConfigured => "no_model_configured",
            Self::CooldownActive => "cooldown_active",
            Self::TrivialSession => "trivial_session",
            Self::BudgetExceeded => "budget_exceeded",
            Self::AlreadyReviewed => "already_reviewed",
            Self::IncompleteTurn => "incomplete_turn",
            Self::DigestOverBudget => "digest_over_budget",
        }
    }
}

/// Satu perubahan aman yang langsung diterapkan oleh Selena improvement.
#[derive(Debug, Clone)]
pub struct AppliedReviewChange {
    pub kind: String,
    pub target: String,
    pub reason: String,
    pub diff: Option<String>,
    pub origin: String,
    pub backup_id: Option<i64>,
    /// Cakupan store target perubahan (`"user"`, `"project"`, atau `"memory"`).
    pub scope: String,
    /// True hanya bila target adalah salinan proyek eksplisit yang menimpa skill store pengguna.
    pub shadows_user: bool,
}

/// Hasil satu kali jalan Selena improvement.
#[derive(Debug, Clone)]
pub struct BgReviewOutcome {
    pub applied: Vec<AppliedReviewChange>,
    pub staged_ids: Vec<i64>,
    /// Tepat satu pesan ringkas bergaya `💾 Selena improvement: ...` bila ada hasil,
    /// atau `None` bila tidak ada temuan (anti-spam).
    pub report_message: Option<String>,
    /// Alasan internal ketika review berakhir tanpa perubahan (selalu tercatat di `review_runs`, v0.5.36).
    pub no_change_reason: Option<String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    /// Jumlah panggilan provider individual dalam peristiwa review ini (v0.5.27 Masalah 2).
    pub calls_count: usize,
    /// Token input terbesar dari satu panggilan individual dalam peristiwa ini (<= 9.000).
    pub max_call_input_tokens: u64,
    pub model: String,
    pub run_id: Option<i64>,
    pub backup_ids: Vec<i64>,
}

/// Hitung total panggilan tool (`Block::ToolUse`) pada riwayat sesi.
pub fn count_tool_calls_in_messages(messages: &[Message]) -> usize {
    messages
        .iter()
        .filter(|m| m.role == Role::Assistant)
        .flat_map(|m| m.content.iter())
        .filter(|b| matches!(b, Block::ToolUse { .. }))
        .count()
}

/// Hitung jumlah giliran pengguna tuntas dalam sesi.
pub fn count_user_turns_in_messages(messages: &[Message]) -> usize {
    messages.iter().filter(|m| m.role == Role::User).count()
}

/// Deteksi adanya koreksi atau penegasan prosedur dari pengguna di tengah sesi.
pub fn has_user_correction(messages: &[Message]) -> bool {
    const CORRECTION_CUES: &[&str] = &[
        "salah",
        "keliru",
        "bukan di",
        "bukan itu",
        "bukan begitu",
        "bukan pakai",
        "harusnya",
        "seharusnya",
        "yang benar",
        "path yang benar",
        "folder yang benar",
        "koreksi",
        "jangan pakai",
        "jangan gunakan",
        "selalu pakai",
        "selalu gunakan",
        "mulai sekarang",
        "sudah usang",
        "tidak dipakai lagi",
        "sudah tidak dipakai",
        "sudah pindah",
        "sudah diganti",
        "ganti jadi",
        "wrong",
        "not there",
        "instead of",
        "actually use",
        "correct path",
        "should be",
        "don't use",
        "do not use",
        "always use",
        "never use",
        "outdated",
        "obsolete",
        "no longer used",
        "setiap kali",
        "prosedurnya",
        "ingat pola",
        "ingat aturan",
        "standar kami",
        "aturan di sini",
        "dari sekarang",
        "pola baru",
        "ajarkan",
        "from now on",
        "remember this",
        "whenever you",
        "teach you",
    ];

    let user_texts: Vec<String> = messages
        .iter()
        .filter(|m| m.role == Role::User)
        .map(|m| {
            m.content
                .iter()
                .filter_map(|b| match b {
                    Block::Text(t) => Some(t.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join(" ")
                .to_ascii_lowercase()
        })
        .collect();

    for (idx, text) in user_texts.iter().enumerate() {
        let matches_cue = CORRECTION_CUES.iter().any(|cue| text.contains(cue));
        // Koreksi / pengajaran prosedur di giliran ke-2 dst. selalu dihitung; di giliran pertama hanya bila jelas
        // memuat penegasan koreksi / catatan usang / aturan permanen atau pola baru yang diajarkan.
        if idx > 0 && matches_cue {
            return true;
        }
        if idx == 0
            && (text.contains("sudah usang")
                || text.contains("tidak dipakai lagi")
                || text.contains("outdated")
                || text.contains("obsolete")
                || text.contains("koreksi")
                || text.contains("yang benar")
                || text.contains("mulai sekarang")
                || text.contains("dari sekarang")
                || text.contains("selalu pakai")
                || text.contains("selalu gunakan")
                || text.contains("jangan pakai")
                || text.contains("setiap kali")
                || text.contains("prosedurnya")
                || text.contains("ingat pola")
                || text.contains("ingat aturan")
                || text.contains("standar kami")
                || text.contains("from now on")
                || text.contains("remember this")
                || text.contains("whenever you"))
        {
            return true;
        }
    }
    false
}

/// Deteksi apakah sesi pernah mengalami kegagalan tool/shell yang kemudian dipulihkan
/// (ada hasil error diikuti hasil sukses di bagian berikutnya dari sesi).
pub fn has_recovered_failure(messages: &[Message]) -> bool {
    let mut saw_error = false;
    for m in messages {
        if m.role != Role::Tool {
            continue;
        }
        for b in &m.content {
            if let Block::ToolResult {
                content, is_error, ..
            } = b
            {
                let nonzero_exit = content
                    .lines()
                    .next()
                    .and_then(|l| l.trim().strip_prefix("exit code:"))
                    .and_then(|rest| rest.trim().parse::<i32>().ok())
                    .map(|c| c != 0)
                    .unwrap_or(false);
                if *is_error || nonzero_exit {
                    saw_error = true;
                } else if saw_error {
                    return true;
                }
            }
        }
    }
    false
}

/// Deteksi apakah sesi memakai atau mengubah skill (`skill_view`, `skill_create`, `skill_edit`, `manage_skill`).
pub fn has_skill_activity(messages: &[Message]) -> bool {
    messages
        .iter()
        .filter(|m| m.role == Role::Assistant)
        .flat_map(|m| m.content.iter())
        .any(|b| match b {
            Block::ToolUse { name, .. } => matches!(
                name.as_str(),
                "skill_view" | "skill_create" | "skill_edit" | "manage_skill"
            ),
            _ => false,
        })
}

/// Sinyal bernilai tinggi yang pantas memicu Selena improvement segera sesudah giliran selesai:
/// koreksi/pengajaran eksplisit pengguna, kegagalan yang dipulihkan di dalam sesi, atau tugas besar.
/// Catatan (v0.5.36): sekadar membaca skill (`skill_view`) pada giliran 1 tanpa koreksi/error TIDAK
/// lagi menembak lebih awal di tengah sesi agar tidak membakar cooldown 10 menit sebelum koreksi
/// pengguna tiba pada giliran ke-2; sesi pemakai skill tetap tercakup oleh `is_session_substantive`
/// saat akhir sesi maupun interval berkala.
pub fn has_valuable_review_signal(messages: &[Message], min_tool_calls: usize) -> bool {
    if has_user_correction(messages) {
        return true;
    }
    if has_recovered_failure(messages) {
        return true;
    }
    // Tugas besar (>= max(10, min_tool_calls * 2) panggilan tool) juga layak ditinjau.
    count_tool_calls_in_messages(messages) >= min_tool_calls.saturating_mul(2).max(10)
}

/// Apakah sesi mengandung kerja substantif yang layak ditinjau Selena improvement:
/// minimal `min_tool_calls` panggilan tool, ATAU ada koreksi pengguna, ATAU ada kegagalan terpulihkan,
/// ATAU ada pemakaian skill dengan >= 2 panggilan tool.
pub fn is_session_substantive(messages: &[Message], min_tool_calls: usize) -> bool {
    let min_tc = min_tool_calls.max(1);
    let tc = count_tool_calls_in_messages(messages);
    has_user_correction(messages)
        || has_recovered_failure(messages)
        || (has_skill_activity(messages) && tc >= 2)
        || tc >= min_tc
}

/// Tentukan model efektif Selena improvement:
/// 1. `[aux] review_model` -> `[aux] compression_model` (override opsional),
/// 2. Fallback ke model utama sesi di `cfg` (default hidup tanpa syarat `[aux]`, v0.5.24).
pub fn resolve_effective_review_model(cfg: &Config) -> Option<String> {
    if let Some(aux_m) = cfg.aux.effective_review_model() {
        return Some(aux_m.to_string());
    }
    if let Ok((_, pcfg, _)) = cfg.resolve_provider(None) {
        let m = pcfg.model.trim();
        if !m.is_empty() && m != "(belum diatur)" {
            return Some(m.to_string());
        }
    }
    if !cfg.default_provider.trim().is_empty() {
        if let Some(p) = cfg.providers.get(cfg.default_provider.trim()) {
            let m = p.model.trim();
            if !m.is_empty() && m != "(belum diatur)" {
                return Some(m.to_string());
            }
        }
    }
    cfg.providers
        .values()
        .map(|p| p.model.trim())
        .find(|m| !m.is_empty() && *m != "(belum diatur)")
        .map(|m| m.to_string())
}

/// Deteksi sinyal belajar kelas-satu (koreksi eksplisit pengguna atau kegagalan terpulihkan)
/// pada potongan pesan mulai dari `start_idx` (Masalah 2 v0.5.25).
pub fn detect_first_class_signal_in_slice(
    messages: &[Message],
    start_idx: usize,
) -> Option<&'static str> {
    let idx = start_idx.min(messages.len());
    let slice = &messages[idx..];
    if slice.is_empty() {
        return None;
    }
    if has_user_correction(slice) {
        return Some("user_correction");
    }
    if has_recovered_failure(slice) {
        return Some("recovered_failure");
    }
    None
}

/// Catat sinyal belajar kelas-satu secara persisten pada `store` apabila muncul sejak review terakhir
/// yang selesai DAN sesi sedang berada dalam cooldown, sehingga cooldown hanya menunda eksekusi dan
/// tidak pernah membuang sinyal (Masalah 2 v0.5.25).
pub fn record_pending_signal_if_present(
    store: &Store,
    session_id: &str,
    messages: &[Message],
) {
    let raw_idx = store.last_reviewed_msg_count(session_id).unwrap_or(0);
    // v0.5.66: jika riwayat menyusut karena compaction (`raw_idx > messages.len()`),
    // pindai ulang sejak indeks 0 agar sinyal pasca-compaction tidak terlewat.
    let since_idx = if raw_idx > messages.len() { 0 } else { raw_idx };
    if let Some(kind) = detect_first_class_signal_in_slice(messages, since_idx) {
        let _ = store.record_pending_review_signal(session_id, kind, since_idx);
    }
}

/// Deteksi apakah giliran asisten terakhir berakhir tidak tuntas (terpotong `max_output_tokens`,
/// respons kosong, atau dibatalkan pengguna) sehingga review latar tidak membakar token sia-sia (v0.5.54).
pub fn is_last_turn_incomplete(messages: &[Message]) -> bool {
    let Some(last_asst) = messages.iter().rev().find(|m| m.role == Role::Assistant) else {
        return false;
    };
    let text = last_asst
        .content
        .iter()
        .filter_map(|b| match b {
            Block::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    text.contains(crate::agent::OUTPUT_TRUNCATION_HEADER)
        || text.contains("[Respons model kosong]")
        || text.contains("[Giliran dihentikan karena permintaan batal]")
        || text.contains("[Dibatalkan oleh pengguna]")
}

/// Cek semua prasyarat pemicu Selena improvement sebelum memanggil provider.
/// Setiap alasan lewati dicatat ke `store` (`last_review_skip`) agar terdiagnosis di `/doctor` & `/review status`.
/// Masalah 1 & 2 (v0.5.25): menolak snapshot yang sudah tercakup (`AlreadyReviewed`) dan selalu
/// menyimpan sinyal kelas-satu secara persisten ketika tertahan oleh cooldown.
pub fn check_review_eligibility(
    cfg: &Config,
    store: &Store,
    session_id: &str,
    messages: &[Message],
) -> std::result::Result<String, ReviewSkipReason> {
    if !cfg.review.enabled {
        let _ = store.set_last_review_skip(
            ReviewSkipReason::Disabled.as_str(),
            "[review] enabled = false",
        );
        return Err(ReviewSkipReason::Disabled);
    }
    let Some(model) = resolve_effective_review_model(cfg) else {
        let _ = store.set_last_review_skip(
            ReviewSkipReason::NoAuxModelConfigured.as_str(),
            "belum ada provider utama maupun [aux] review_model",
        );
        return Err(ReviewSkipReason::NoAuxModelConfigured);
    };
    let last_covered = store.last_reviewed_msg_count(session_id).unwrap_or(0);
    // v0.5.66: bila compaction atau `/rewind` menyusutkan snapshot (`last_covered > messages.len()`)
    // DAN ada pesan baru yang ditulis sesudah review terakhir, jangan blokir sebagai `AlreadyReviewed`.
    let compacted_with_newer_msgs = last_covered > messages.len()
        && store
            .has_messages_newer_than_last_review(session_id)
            .unwrap_or(false);
    if !messages.is_empty() && last_covered >= messages.len() && !compacted_with_newer_msgs {
        let _ = store.set_last_review_skip(
            ReviewSkipReason::AlreadyReviewed.as_str(),
            &format!(
                "snapshot sesi ({} pesan) sudah tercakup review sebelumnya",
                messages.len()
            ),
        );
        return Err(ReviewSkipReason::AlreadyReviewed);
    }
    if is_last_turn_incomplete(messages) {
        let _ = store.set_last_review_skip(
            ReviewSkipReason::IncompleteTurn.as_str(),
            "giliran terakhir terpotong batas output token, kosong, atau dibatalkan — menunggu giliran tuntas",
        );
        return Err(ReviewSkipReason::IncompleteTurn);
    }
    let in_cooldown = store
        .is_review_in_cooldown(session_id, cfg.review.cooldown_mins)
        .unwrap_or(false);
    // Hanya tahan ke pending_review_signal bila benar-benar terblokir oleh cooldown (Masalah 2).
    if in_cooldown {
        record_pending_signal_if_present(store, session_id, messages);
    }
    let pending_sig = store
        .get_pending_review_signal(session_id)
        .ok()
        .flatten()
        .filter(|sig| messages.len() > sig.first_msg_idx);
    let substantive =
        pending_sig.is_some() || is_session_substantive(messages, cfg.review.min_tool_calls);
    if !substantive {
        let _ = store.set_last_review_skip(
            ReviewSkipReason::TrivialSession.as_str(),
            "sesi trivial tanpa sinyal belajar (tanpa koreksi/kegagalan pulih/tool substantif)",
        );
        return Err(ReviewSkipReason::TrivialSession);
    }
    if in_cooldown {
        let detail = match &pending_sig {
            Some(sig) => format!(
                "cooldown {} menit masih aktif — sinyal tertunda ({}) disimpan untuk ditindaklanjuti pasca-cooldown",
                cfg.review.cooldown_mins, sig.signal_kind
            ),
            None => format!(
                "cooldown {} menit masih aktif untuk sesi ini",
                cfg.review.cooldown_mins
            ),
        };
        let _ = store.set_last_review_skip(ReviewSkipReason::CooldownActive.as_str(), &detail);
        return Err(ReviewSkipReason::CooldownActive);
    }
    Ok(model)
}

fn build_unified_diff(title: &str, old: &str, new: &str) -> String {
    let diff = TextDiff::from_lines(old, new);
    let mut out = format!("diff {title}\n");
    let mut shown = 0usize;
    for change in diff.iter_all_changes() {
        let sign = match change.tag() {
            ChangeTag::Delete => "-",
            ChangeTag::Insert => "+",
            ChangeTag::Equal => " ",
        };
        if shown < 100 {
            out.push_str(sign);
            out.push_str(change.value());
            if !change.value().ends_with('\n') {
                out.push('\n');
            }
            shown += 1;
        }
    }
    out
}

fn strip_frontmatter(raw: &str) -> &str {
    let text = raw.trim_start_matches('\u{feff}');
    if let Some(rest) = text.strip_prefix("---") {
        if let Some(after_first_nl) = rest.find('\n').map(|i| &rest[i + 1..]) {
            if let Some(end_idx) = after_first_nl.find("\n---") {
                let after = &after_first_nl[end_idx + 4..];
                return after.trim_start_matches(['\r', '\n']);
            }
        }
    }
    text
}

/// Taksiran overhead token tetap yang ditambahkan relay/gateway tertentu (mis. rute `ag/*` di 9Router
/// menyuntikkan ~2.086 token system prompt dasar tersembunyi ke setiap request, serta gateway `nous/*`
/// & `oc/*` membawa overhead framing/schema ~1.800 token). Menyisihkan overhead ini menjaga
/// `review_runs.input_tokens` aktual Call #1 tetap nyaman di bawah pagu sehingga masih menyisakan ruang
/// untuk Call #2 (Masalah 3 v0.5.25 & v0.5.59).
pub fn provider_base_overhead_tokens(model_name: &str) -> u64 {
    let low = model_name.trim().to_ascii_lowercase();
    if low.starts_with("ag/") || low.contains("/ag/") {
        2_150
    } else if low.starts_with("nous/")
        || low.contains("/nous/")
        || low.starts_with("oc/")
        || low.contains("/oc/")
    {
        1_800
    } else {
        0
    }
}

/// Hitung taksiran token konservatif atas TOTAL request review yang benar-benar dikirim ke provider
/// (awalan system prompt beku + seluruh pesan user/digest + skema tool bila ada + overhead framing JSON).
/// Dikalibrasi agar tidak pernah meremehkan tokenizer Gemini/OpenAI/Anthropic pada teks campuran
/// Bahasa Indonesia + Markdown + JSON (Masalah 3 v0.5.25).
pub fn estimate_review_request_tokens(messages: &[Message], tools: &[ToolSpec]) -> u64 {
    fn estimate_str_tokens(s: &str) -> u64 {
        let chars = s.chars().count() as u64;
        let bytes = s.len() as u64;
        let by_chars = chars.saturating_mul(10).div_ceil(28);
        let by_bytes = bytes.saturating_mul(10).div_ceil(30);
        by_chars.max(by_bytes)
    }

    let mut total: u64 = 24; // envelope JSON request (`model`, `stream`, `messages`, dsb.)
    for m in messages {
        total = total.saturating_add(16); // framing per pesan (`role`, `content`)
        for b in &m.content {
            match b {
                Block::Text(t) => total = total.saturating_add(estimate_str_tokens(t)),
                Block::Image { media_type, .. } => {
                    total = total.saturating_add(estimate_str_tokens(media_type).saturating_add(80))
                }
                Block::Reasoning { .. } => {}
                Block::ToolUse { name, args, .. } => {
                    total = total
                        .saturating_add(estimate_str_tokens(name))
                        .saturating_add(estimate_str_tokens(&args.to_string()))
                        .saturating_add(16);
                }
                Block::ToolResult { content, .. } => {
                    total = total
                        .saturating_add(estimate_str_tokens(content))
                        .saturating_add(12);
                }
            }
        }
    }
    for t in tools {
        total = total
            .saturating_add(estimate_str_tokens(&t.name))
            .saturating_add(estimate_str_tokens(&t.description))
            .saturating_add(estimate_str_tokens(&t.parameters.to_string()))
            .saturating_add(24);
    }
    total
}

/// Rakit masukan review yang hemat token, teredaksi, & sadar-cache:
/// - Awalan `Role::System` memakai `FROZEN_REVIEW_SYSTEM_PROMPT` (byte-identik lintas sesi agar hit cache).
/// - Ekor `Role::User` dipangkas progresif sampai TOTAL request tunduk pada `min(max_tokens, 5.000)` token/panggilan.
/// - Mengembalikan `(system_prompt, user_prompt)` (kompatibel API lama).
pub fn build_pruned_review_prompt(
    cwd: &Path,
    store: &Store,
    messages: &[Message],
    max_tokens: u64,
) -> (String, String) {
    let (sys, user, _) = build_pruned_review_prompt_with_reads(cwd, store, messages, max_tokens);
    (sys, user)
}

/// Sama seperti `build_pruned_review_prompt`, sekaligus mengembalikan himpunan path skill yang benar-benar
/// baru dibaca segar pada jalan review ini (penjaga read-before-write).
pub fn build_pruned_review_prompt_with_reads(
    cwd: &Path,
    store: &Store,
    messages: &[Message],
    max_tokens: u64,
) -> (String, String, HashSet<PathBuf>) {
    build_pruned_review_prompt_with_reads_for_session(cwd, store, None, messages, max_tokens)
}

struct TranscriptItem {
    line: String,
    priority: bool,
    is_tool_result: bool,
}

/// Rakit masukan review untuk `session_id` tertentu (Masalah 2 & 3 v0.5.25):
/// - Mencakup SEMUA giliran sejak review terakhir yang selesai (termasuk koreksi yang tertunda cooldown).
/// - Mempertahankan giliran koreksi pengguna & kegagalan-terpulihkan pada prioritas tertinggi saat pemangkasan.
/// - Menjamin ukuran TOTAL request (system beku + ekor dinamis) diukur utuh dan dipangkas progresif
///   sampai muat dalam pagu `min(max_tokens, MAX_REVIEW_CALL_INPUT_TOKENS)`.
pub fn build_pruned_review_prompt_with_reads_for_session(
    cwd: &Path,
    store: &Store,
    session_id: Option<&str>,
    messages: &[Message],
    max_tokens: u64,
) -> (String, String, HashSet<PathBuf>) {
    // Tentukan indeks awal transkrip sejak review terakhir yang selesai (atau sejak sinyal tertunda pertama).
    let start_idx = if let Some(sid) = session_id {
        let mut idx = store.last_reviewed_msg_count(sid).unwrap_or(0);
        if let Ok(Some(sig)) = store.get_pending_review_signal(sid) {
            idx = idx.min(sig.first_msg_idx);
        }
        if idx > 0 && idx < messages.len() {
            idx
        } else {
            0
        }
    } else {
        0
    };

    let mut pruned = messages[start_idx..].to_vec();
    let _ = prune_old_tool_results(&mut pruned, 2);

    // Kumpulkan indeks pesan prioritas (koreksi eksplisit pengguna & rangkaian kegagalan terpulihkan)
    // agar tidak pernah terbuang lebih dulu saat pemangkasan anggaran token.
    let mut priority_msg_idxs: HashSet<usize> = HashSet::new();
    let mut saw_error_recently = false;
    for (i, m) in pruned.iter().enumerate() {
        if m.role == Role::User && has_user_correction(std::slice::from_ref(m)) {
            priority_msg_idxs.insert(i);
            if i > 0 {
                priority_msg_idxs.insert(i - 1);
            }
            if i + 1 < pruned.len() {
                priority_msg_idxs.insert(i + 1);
            }
        }
        for b in &m.content {
            if let Block::ToolResult { is_error, .. } = b {
                if *is_error {
                    saw_error_recently = true;
                    priority_msg_idxs.insert(i);
                    if i > 0 {
                        priority_msg_idxs.insert(i - 1);
                    }
                } else if saw_error_recently {
                    priority_msg_idxs.insert(i);
                    if i > 0 {
                        priority_msg_idxs.insert(i - 1);
                    }
                    if i + 1 < pruned.len() {
                        priority_msg_idxs.insert(i + 1);
                    }
                    saw_error_recently = false;
                }
            }
        }
    }

    let mut mentioned_skills: HashSet<String> = HashSet::new();
    // Pindai juga seluruh `messages` untuk skill yang pernah dibuka di giliran awal sesi (sebelum start_idx)
    // agar skill termuat di giliran 1 tetap dibaca segar saat koreksi datang di giliran 2+!
    for m in messages {
        for b in &m.content {
            if let Block::ToolUse { name, args, .. } = b {
                if name == "skill_view" || name == "skill_edit" || name == "manage_skill" {
                    if let Some(sname) = args.get("name").and_then(|v| v.as_str()) {
                        mentioned_skills.insert(sname.to_ascii_lowercase());
                    }
                }
            }
        }
    }

    let mut items: Vec<TranscriptItem> = Vec::new();
    for (i, m) in pruned.iter().enumerate() {
        if m.role == Role::System {
            continue;
        }
        let role = match m.role {
            Role::User => "USER",
            Role::Assistant => "SELENA",
            Role::Tool => "TOOL",
            Role::System => continue,
        };
        let is_prio = priority_msg_idxs.contains(&i);
        for b in &m.content {
            let (raw_line, is_res) = match b {
                Block::Text(t) => {
                    let cap = if is_prio { 420 } else { 300 };
                    let s: String = t.chars().take(cap).collect();
                    (format!("[{role}] {s}\n"), false)
                }
                Block::Image { media_type, .. } => (format!("[{role}] [image:{media_type}]\n"), false),
                Block::Reasoning { .. } => (String::new(), false),
                Block::ToolUse { name, args, .. } => {
                    if name == "skill_view" || name == "skill_edit" || name == "manage_skill" {
                        if let Some(sname) = args.get("name").and_then(|v| v.as_str()) {
                            mentioned_skills.insert(sname.to_ascii_lowercase());
                        }
                    }
                    let a: String = args.to_string().chars().take(180).collect();
                    (format!("[CALL] {name} {a}\n"), false)
                }
                Block::ToolResult {
                    content, is_error, ..
                } => {
                    let first_two: String = content
                        .lines()
                        .take(2)
                        .collect::<Vec<_>>()
                        .join(" | ")
                        .chars()
                        .take(160)
                        .collect();
                    let tag = if *is_error { "ERR" } else { "OK" };
                    (format!("[RESULT {tag}] {first_two}\n"), true)
                }
            };
            items.push(TranscriptItem {
                line: redact_secrets(&raw_line),
                priority: is_prio,
                is_tool_result: is_res,
            });
        }
    }

    let full_transcript_lower: String = items
        .iter()
        .map(|it| it.line.as_str())
        .collect::<Vec<_>>()
        .join("")
        .to_ascii_lowercase();

    let scan = scan_skills_with_warnings(cwd);
    let raw_index = if scan.skills.is_empty() {
        "(belum ada skill)".to_string()
    } else {
        redact_secrets(&format_skills_index(&scan.skills))
    };

    // Baca segar hingga 3 skill paling relevan (prioritaskan skill yang eksplisit dibuka lewat skill_view).
    let mut read_skill_paths: HashSet<PathBuf> = HashSet::new();
    let mut relevant_skill_blocks: Vec<(bool, String, String, String)> = Vec::new();
    for s in &scan.skills {
        let sname_low = s.name.to_ascii_lowercase();
        let explicit = mentioned_skills.contains(&sname_low);
        let is_relevant = explicit
            || full_transcript_lower.contains(&sname_low)
            || s.tags
                .iter()
                .any(|t| t.len() >= 3 && full_transcript_lower.contains(&t.to_ascii_lowercase()));
        if !is_relevant {
            continue;
        }
        if let Ok(raw) = std::fs::read_to_string(&s.path) {
            let canon = std::fs::canonicalize(&s.path).unwrap_or_else(|_| s.path.clone());
            read_skill_paths.insert(canon);
            read_skill_paths.insert(s.path.clone());
            let safe = redact_secrets(&raw);
            let origin_tag = if s.is_improvement_skill() {
                "selena-improvement".to_string()
            } else {
                s.scope.to_string()
            };
            relevant_skill_blocks.push((explicit, s.name.clone(), origin_tag, safe));
        }
    }
    relevant_skill_blocks.sort_by_key(|(explicit, _, _, _)| if *explicit { 0u8 } else { 1u8 });
    relevant_skill_blocks.truncate(3);

    // Kumpulkan daftar memori.
    let cwd_str = cwd.to_string_lossy().to_string();
    let mem_dir = crate::user_memory::user_memory_dir();
    let persistent_mems = crate::user_memory::load_entries_from(
        &mem_dir,
        crate::user_memory::MemoryStoreKind::Memory,
    );
    let legacy_mems = store.list_memories(&cwd_str, 20).unwrap_or_default();
    let mut mem_lines: Vec<String> = Vec::new();
    for (idx, content) in persistent_mems.iter().enumerate() {
        mem_lines.push(redact_secrets(&format!("- #{} [memory] {}\n", idx + 1, content)));
    }
    for m in &legacy_mems {
        let scope = if m.scope == "global" { "global" } else { "project" };
        mem_lines.push(redact_secrets(&format!(
            "- #{} [{} | {}] {}\n",
            m.id, m.category, scope, m.content
        )));
    }

    let call_cap = max_tokens.min(MAX_REVIEW_CALL_INPUT_TOKENS);
    // Target internal dengan margin aman terhadap tokenizer provider agar `review_runs.input_tokens`
    // selalu <= 5.000 token pada model Gemini/OpenAI/Claude.
    let target_budget = if call_cap >= 1_500 {
        call_cap.saturating_sub(200)
    } else {
        call_cap
    };

    let render_user = |idx_cap: usize,
                       skill_body_cap: usize,
                       max_skills: usize,
                       mem_cap: usize,
                       transcript_cap: usize,
                       drop_non_prio_results: bool,
                       only_prio_and_tail: bool|
     -> String {
        let mut skills_section: String = raw_index.chars().take(idx_cap).collect();
        let mut bodies = String::new();
        for (_, name, origin_tag, safe) in relevant_skill_blocks.iter().take(max_skills) {
            let cut: String = safe.chars().take(skill_body_cap).collect();
            bodies.push_str(&format!("\n--- SKILL `{name}` ({origin_tag}) ---\n{cut}\n"));
        }
        if !bodies.is_empty() {
            skills_section.push_str("\nIsi skill relevan:");
            skills_section.push_str(&bodies);
        }

        let mut mem_section = String::new();
        if mem_lines.is_empty() || mem_cap == 0 {
            mem_section.push_str("(belum ada catatan memory)");
        } else {
            for line in &mem_lines {
                if mem_section.chars().count() + line.chars().count() > mem_cap {
                    break;
                }
                mem_section.push_str(line);
            }
            if mem_section.is_empty() {
                mem_section.push_str("(ringkas karena pagu token)");
            }
        }

        // Seleksi baris transkrip: selalu pertahankan item prioritas (koreksi & kegagalan pulih),
        // lalu isi sisa kuota dari item terbaru ke terlama agar konteks akhir & koreksi utuh.
        let filtered: Vec<(usize, &TranscriptItem)> = items
            .iter()
            .enumerate()
            .filter(|(_, it)| {
                if only_prio_and_tail {
                    it.priority
                } else if drop_non_prio_results && it.is_tool_result && !it.priority {
                    false
                } else {
                    true
                }
            })
            .collect();

        let mut chosen_idxs: HashSet<usize> = HashSet::new();
        let mut used_chars = 0usize;
        // Pass 1: semua item prioritas lebih dulu.
        for &(orig_idx, it) in &filtered {
            if it.priority {
                let len = it.line.chars().count();
                if used_chars + len <= transcript_cap {
                    chosen_idxs.insert(orig_idx);
                    used_chars += len;
                }
            }
        }
        // Pass 2: item non-prioritas dari terbaru ke terlama (buang keluaran lama lebih dulu!).
        if !only_prio_and_tail {
            for &(orig_idx, it) in filtered.iter().rev() {
                if chosen_idxs.contains(&orig_idx) {
                    continue;
                }
                let len = it.line.chars().count();
                if used_chars + len <= transcript_cap {
                    chosen_idxs.insert(orig_idx);
                    used_chars += len;
                }
            }
        }
        let mut transcript = String::new();
        for (orig_idx, it) in items.iter().enumerate() {
            if chosen_idxs.contains(&orig_idx) {
                transcript.push_str(&it.line);
            }
        }
        if transcript.is_empty() && !items.is_empty() {
            // Minimal ambil item prioritas terakhir (atau item terakhir) dipotong ke transcript_cap.
            let fallback = items
                .iter()
                .rev()
                .find(|it| it.priority)
                .or_else(|| items.last());
            if let Some(it) = fallback {
                transcript = it.line.chars().take(transcript_cap.max(160)).collect();
            }
        }

        format!(
            "=== INDEKS & SKILL RELEVAN ===\n{skills_section}\n\n\
             === CATATAN MEMORY SAAT INI ===\n{mem_section}\n\n\
             === TRANSKRIP SESI (PRUNED) ===\n{transcript}\n\n\
             Indeks skill & isi memory di atas sudah lengkap untuk keputusan awal (jangan buang panggilan memanggil `skills_list` atau `memory(view)` kecuali butuh membuka isi penuh SKILL.md via `skill_view`). Langsung gunakan `skill_manage` / `memory` bila ada pelajaran nyata; bila tidak ada perubahan, akhiri dengan baris `TIDAK_BERUBAH: <alasan spesifik>`."
        )
    };

    // Tahapan pemangkasan progresif sampai TOTAL request (System beku + User) <= target_budget.
    // v0.5.76 (berbasis tekanan jendela model aktif): tahap awal menyediakan isi skill penuh &
    // transkrip kaya tanpa mencekik review normal; hanya menyusut bertahap bila pengguna/tes
    // memasang batas sempit atau mendekati jendela konteks.
    let stages: &[(usize, usize, usize, usize, usize, bool, bool)] = &[
        (8000, 16000, 3, 4000, 24000, false, false),
        (4000, 8000, 3, 2400, 14000, false, false),
        (1600, 2800, 3, 1200, 7500, false, false),
        (1200, 2000, 3, 900, 4800, false, false),
        (900, 1200, 3, 700, 2600, false, false),
        (750, 1100, 2, 550, 2100, true, false),
        (600, 1000, 2, 400, 1650, true, false),
        (450, 900, 1, 250, 1250, true, false),
        (350, 800, 1, 150, 950, true, true),
        (220, 650, 1, 0, 600, true, true),
        (160, 480, 1, 0, 400, true, true),
    ];

    let mut chosen_user = String::new();
    for &(idx_cap, skill_cap, max_sk, mem_cap, tr_cap, drop_res, only_prio) in stages {
        let candidate = render_user(
            idx_cap,
            skill_cap,
            max_sk,
            mem_cap,
            tr_cap,
            drop_res,
            only_prio,
        );
        let probe_msgs = [
            Message::text(Role::System, FROZEN_REVIEW_SYSTEM_PROMPT),
            Message::text(Role::User, candidate.as_str()),
        ];
        let est = estimate_review_request_tokens(&probe_msgs, &[]);
        chosen_user = candidate;
        if est <= target_budget {
            break;
        }
    }

    (
        FROZEN_REVIEW_SYSTEM_PROMPT.to_string(),
        chosen_user,
        read_skill_paths,
    )
}

#[derive(Debug, Deserialize)]
struct ReviewPlanResponse {
    #[serde(default)]
    actions: Vec<ReviewAction>,
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum ReviewAction {
    CreateSkill {
        #[serde(alias = "name")]
        skill: String,
        #[serde(default)]
        description: String,
        #[serde(alias = "content")]
        body: String,
        #[serde(default)]
        tags: Vec<String>,
        #[serde(default)]
        reason: String,
    },
    PatchSkill {
        #[serde(alias = "name")]
        skill: String,
        #[serde(default, alias = "old_text")]
        old_snippet: Option<String>,
        #[serde(default, alias = "new_text")]
        new_snippet: Option<String>,
        #[serde(default)]
        append_section: Option<String>,
        #[serde(default)]
        reason: String,
    },
    AddSkillReference {
        #[serde(alias = "name")]
        skill: String,
        ref_path: String,
        content: String,
        #[serde(default)]
        reason: String,
    },
    AddMemory {
        #[allow(dead_code)]
        #[serde(default = "default_general_cat")]
        category: String,
        #[allow(dead_code)]
        #[serde(default = "default_project_scope")]
        scope: String,
        content: String,
        #[serde(default)]
        reason: String,
    },
    DeleteMemory {
        memory_id: i64,
        #[serde(default)]
        reason: String,
    },
    OverwriteMemory {
        memory_id: i64,
        #[serde(default)]
        category: Option<String>,
        new_content: String,
        #[serde(default)]
        reason: String,
    },
    DeleteSkill {
        skill: String,
        #[serde(default)]
        reason: String,
    },
    OverwriteSkill {
        skill: String,
        body: String,
        #[serde(default)]
        reason: String,
    },
}

fn default_general_cat() -> String {
    "general".to_string()
}
fn default_project_scope() -> String {
    "project".to_string()
}

/// Ekstrak JSON dari jawaban model (tahan terhadap blok pagar ```json ... ```).
fn extract_json_object(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.starts_with('{') && trimmed.ends_with('}') {
        return Some(trimmed);
    }
    if let Some(start) = trimmed.find('{') {
        if let Some(end) = trimmed.rfind('}') {
            if end > start {
                return Some(&trimmed[start..=end]);
            }
        }
    }
    None
}

fn short_reason(raw: &str, fallback: &str) -> String {
    let clean = redact_secrets(raw)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if clean.is_empty() {
        return fallback.to_string();
    }
    let count = clean.chars().count();
    if count <= 64 {
        clean
    } else {
        let head: String = clean.chars().take(63).collect();
        format!("{head}…")
    }
}

fn validate_safe_ref_path(raw_ref: &str) -> Result<String> {
    let norm = raw_ref.trim().replace('\\', "/");
    if norm.is_empty() {
        anyhow::bail!("ref_path kosong");
    }
    let p = Path::new(&norm);
    if p.is_absolute()
        || p.components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        anyhow::bail!("ref_path tidak aman: {raw_ref}");
    }
    if !(norm.starts_with("references/")
        || norm.starts_with("templates/")
        || norm.starts_with("scripts/"))
    {
        anyhow::bail!("ref_path harus di bawah references/, templates/, atau scripts/");
    }
    if is_secret_file(p) {
        anyhow::bail!("ref_path file rahasia ditolak");
    }
    Ok(norm)
}

/// Ganti potongan lama DI TEMPATNYA (exact match dulu, lalu fallback cocok-baris ter-trim whitespace).
/// Tidak pernah menempelkan di akhir berkas — mengembalikan `None` bila teks lama tidak ditemukan
/// (Masalah 5 v0.5.25). Dipakai bersama oleh fork review & `skill_edit` foreground (v0.5.36).
pub(crate) fn replace_snippet_in_place(old_body: &str, old_sn: &str, new_sn: &str) -> Option<String> {
    if old_body.contains(old_sn) {
        return Some(old_body.replacen(old_sn, new_sn, 1));
    }
    let needle_lines: Vec<&str> = old_sn
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if needle_lines.is_empty() {
        return None;
    }
    let body_lines: Vec<&str> = old_body.lines().collect();
    if needle_lines.len() > body_lines.len() {
        return None;
    }
    for start in 0..=body_lines.len() - needle_lines.len() {
        let mut matched = true;
        for (offset, nl) in needle_lines.iter().enumerate() {
            if body_lines[start + offset].trim() != *nl {
                matched = false;
                break;
            }
        }
        if matched {
            let mut out: Vec<String> = Vec::with_capacity(body_lines.len());
            for l in &body_lines[..start] {
                out.push((*l).to_string());
            }
            out.push(new_sn.to_string());
            for l in &body_lines[start + needle_lines.len()..] {
                out.push((*l).to_string());
            }
            return Some(out.join("\n"));
        }
    }
    None
}

fn reason_looks_like_correction(reason: &str) -> bool {
    let low = reason.to_ascii_lowercase();
    [
        "koreksi",
        "ganti",
        "perbaiki",
        "ubah",
        "salah",
        "keliru",
        "bukan",
        "usang",
        "replace",
        "fix",
        "correct",
        "wrong",
        "update rule",
        "aturan",
    ]
    .iter()
    .any(|kw| low.contains(kw))
}

/// Spesifikasi tool fork Selena Improvement (v0.5.36, struktur berperkakas ala Hermes dengan
/// skema ringkas ~380 token agar total panggilan termasuk overhead gateway tetap <= 5.000 token).
pub fn review_fork_tool_specs() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: "read_session_transcript".into(),
            description: "Baca potongan transkrip sesi lebih lama (0-based offset & limit).".into(),
            parameters: schema(
                json!({
                    "offset": { "type": "integer" },
                    "limit": { "type": "integer" }
                }),
                &[],
            ),
        },
        ToolSpec {
            name: "skills_list".into(),
            description: "Daftar indeks ringkas semua skill terpasang.".into(),
            parameters: schema(json!({}), &[]),
        },
        ToolSpec {
            name: "skill_view".into(),
            description: "Baca isi utuh SKILL.md atau 1 file pendukung (path='references/...'). Wajib sebelum patch/edit berkas lama.".into(),
            parameters: schema(
                json!({
                    "name": { "type": "string" },
                    "path": { "type": "string" }
                }),
                &["name"],
            ),
        },
        ToolSpec {
            name: "skill_manage".into(),
            description: "Tulis langsung perubahan skill (otomatis dicadangkan untuk /review undo): create | patch (ganti in-place old_text->new_text) | edit | write_file (references/templates/scripts).".into(),
            parameters: schema(
                json!({
                    "action": { "type": "string", "enum": ["create", "patch", "edit", "write_file"] },
                    "name": { "type": "string" },
                    "description": { "type": "string" },
                    "old_text": { "type": "string" },
                    "new_text": { "type": "string" },
                    "body": { "type": "string" },
                    "file_path": { "type": "string" },
                    "tags": { "type": "array", "items": { "type": "string" } },
                    "reason": { "type": "string" }
                }),
                &["action", "name"],
            ),
        },
        ToolSpec {
            name: "memory".into(),
            description: "Baca atau perbarui wadah memory ('memory' fakta lingkungan / 'profile' preferensi pemilik).".into(),
            parameters: schema(
                json!({
                    "action": { "type": "string", "enum": ["view", "add", "replace"] },
                    "target": { "type": "string", "enum": ["memory", "profile"] },
                    "content": { "type": "string" },
                    "selector": { "type": "string" }
                }),
                &["action"],
            ),
        },
    ]
}

fn json_str_arg<'a>(args: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for k in keys {
        if let Some(s) = args.get(*k).and_then(|v| v.as_str()) {
            return Some(s);
        }
    }
    None
}

fn json_tags_arg(args: &Value) -> Vec<String> {
    args.get("tags")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// Pangkas entri memory review di batas 320 karakter pada akhir kata/kalimat bersih
/// agar model tidak gagal pada panggilan terakhir hanya karena catatan berlebih beberapa puluh huruf.
fn clamp_review_memory_entry(s: &str) -> String {
    let trimmed = s.trim();
    let count = trimmed.chars().count();
    if count <= 320 {
        return trimmed.to_string();
    }
    let head: String = trimmed.chars().take(316).collect();
    let cut = head
        .rfind(|c: char| c.is_whitespace() || matches!(c, '.' | ';' | ','))
        .filter(|&i| i >= 200)
        .map(|i| head[..i].trim_end())
        .unwrap_or_else(|| head.trim_end());
    format!("{cut}...")
}

fn session_had_foreground_skill_write(messages: &[Message]) -> bool {
    messages.iter().any(|m| {
        m.role == Role::Assistant
            && m.content.iter().any(|b| match b {
                Block::ToolUse { name, args, .. } => {
                    name == "skill_edit"
                        || name == "skill_create"
                        || (name == "manage_skill"
                            && matches!(
                                args.get("action").and_then(|v| v.as_str()),
                                Some("create" | "patch")
                            ))
                }
                _ => false,
            })
    })
}

/// Ekstrak alasan tidak-berubah non-kosong & teredaksi untuk kolom `review_runs.no_change_reason` (v0.5.36).
/// Dijamin tidak pernah mengembalikan string kosong agar setiap keputusan diam dapat diaudit.
fn extract_no_change_reason(
    final_text: &str,
    parsed_json_reason: Option<&str>,
    messages: &[Message],
    budget_stop_reason: Option<&str>,
) -> String {
    let clean_cap = |raw: &str| -> String {
        let single = redact_secrets(raw)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if single.chars().count() <= 220 {
            single
        } else {
            format!("{}…", single.chars().take(219).collect::<String>())
        }
    };

    if let Some(r) = parsed_json_reason.map(str::trim).filter(|s| !s.is_empty()) {
        return clean_cap(r);
    }

    for line in final_text.lines() {
        let t = line.trim();
        let low = t.to_ascii_lowercase();
        if let Some(idx) = low.find("tidak_berubah:") {
            let rest = t[idx + "tidak_berubah:".len()..].trim();
            if !rest.is_empty() {
                return clean_cap(rest);
            }
        }
        if let Some(idx) = low.find("tidak berubah:") {
            let rest = t[idx + "tidak berubah:".len()..].trim();
            if !rest.is_empty() {
                return clean_cap(rest);
            }
        }
    }

    let trimmed = final_text.trim();
    if !trimmed.is_empty() {
        let low = trimmed.to_ascii_lowercase();
        let is_bare_noop = low == "none"
            || low == "nothing to save."
            || low == "nothing to save"
            || low == "{\"actions\":[]}"
            || low == "{\"actions\": []}";
        if !is_bare_noop && !trimmed.starts_with('{') {
            return clean_cap(trimmed);
        }
    }

    if let Some(reason) = budget_stop_reason {
        return reason.to_string();
    }
    if session_had_foreground_skill_write(messages) {
        return "perubahan skill sudah diterapkan langsung oleh agent utama di sesi ini; tidak ada sisa perbaikan".to_string();
    }
    "model memutuskan tidak ada pelajaran baru untuk disimpan (tanpa catatan tambahan)".to_string()
}

fn compact_fork_tool_results(fork_msgs: &mut [Message]) {
    let keep_from = fork_msgs.len().saturating_sub(2);
    for msg in &mut fork_msgs[..keep_from] {
        if msg.role != Role::Tool {
            continue;
        }
        for b in &mut msg.content {
            if let Block::ToolResult { content, .. } = b {
                if content.chars().count() > 1_800 {
                    let head: String = content.chars().take(1_600).collect();
                    *content = format!("{head}… [diringkas karena tekanan konteks fork]");
                }
            }
        }
    }
}

/// Eksekusi SATU tool call di dalam fork review terisolasi (dispatch-side whitelist + read-before-write
/// + direct commit + cadangan byte-for-byte di `review_backups`, v0.5.36).
#[allow(clippy::too_many_arguments)]
fn execute_review_fork_tool(
    tool_name: &str,
    args: &Value,
    cwd: &Path,
    cfg: &Config,
    store: &Store,
    session_id: &str,
    messages: &[Message],
    read_skill_paths: &mut HashSet<PathBuf>,
    applied: &mut Vec<AppliedReviewChange>,
    backup_ids: &mut Vec<i64>,
) -> (String, bool) {
    if !ALLOWED_REVIEW_TOOLS.contains(&tool_name) {
        return (
            json!({
                "success": false,
                "error": format!(
                    "Tool '{tool_name}' ditolak oleh whitelist fork Selena Improvement. \
                     Tool yang diizinkan hanya: {}. Jangan ulangi '{tool_name}'.",
                    ALLOWED_REVIEW_TOOLS.join(", ")
                )
            })
            .to_string(),
            true,
        );
    }

    let cwd_str = cwd.to_string_lossy().to_string();
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();

    match tool_name {
        "read_session_transcript" => {
            let offset = args
                .get("offset")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize;
            let limit = args
                .get("limit")
                .and_then(|v| v.as_u64())
                .unwrap_or(10)
                .clamp(1, 20) as usize;
            let non_sys: Vec<&Message> = messages
                .iter()
                .filter(|m| m.role != Role::System)
                .collect();
            let total = non_sys.len();
            let start = offset.min(total);
            let end = (start + limit).min(total);
            let mut out = format!("Transkrip sesi (pesan {start}..{end} dari {total}):\n");
            for (idx, m) in non_sys[start..end].iter().enumerate() {
                let role = match m.role {
                    Role::User => "USER",
                    Role::Assistant => "SELENA",
                    Role::Tool => "TOOL",
                    Role::System => continue,
                };
                for b in &m.content {
                    let line = match b {
                        Block::Text(t) => {
                            let s: String = t.chars().take(320).collect();
                            format!("#{} [{role}] {}\n", start + idx, redact_secrets(&s))
                        }
                        Block::ToolUse { name, args, .. } => {
                            let a: String = args.to_string().chars().take(160).collect();
                            format!("#{} [CALL] {name} {}\n", start + idx, redact_secrets(&a))
                        }
                        Block::ToolResult {
                            content, is_error, ..
                        } => {
                            let s: String = content.lines().take(2).collect::<Vec<_>>().join(" | ").chars().take(160).collect();
                            let tag = if *is_error { "ERR" } else { "OK" };
                            format!("#{} [RESULT {tag}] {}\n", start + idx, redact_secrets(&s))
                        }
                        Block::Image { media_type, .. } => {
                            format!("#{} [{role}] [image:{media_type}]\n", start + idx)
                        }
                        Block::Reasoning { .. } => String::new(),
                    };
                    if out.chars().count() + line.chars().count() > 2_200 {
                        out.push_str("… (terpotong pagu; geser offset bila perlu)\n");
                        return (out, false);
                    }
                    out.push_str(&line);
                }
            }
            (out, false)
        }
        "skills_list" => {
            let scan = scan_skills_with_warnings(cwd);
            if scan.skills.is_empty() {
                ("(belum ada skill terpasang)".to_string(), false)
            } else {
                (redact_secrets(&format_skills_index(&scan.skills)), false)
            }
        }
        "skill_view" => {
            let Some(raw_name) = json_str_arg(args, &["name", "skill"])
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return (
                    json!({"success": false, "error": "argumen 'name' wajib diisi"}).to_string(),
                    true,
                );
            };
            if let Some(rel) = json_str_arg(args, &["path", "file_path"])
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                match crate::skills::load_skill_reference(cwd, raw_name, rel) {
                    Ok((info, content)) => {
                        if let Ok(norm_ref) = validate_safe_ref_path(rel) {
                            let ref_full = info.dir.join(&norm_ref);
                            let canon = std::fs::canonicalize(&ref_full).unwrap_or(ref_full.clone());
                            read_skill_paths.insert(canon);
                            read_skill_paths.insert(ref_full);
                        }
                        let safe = redact_secrets(&content);
                        let cut: String = safe
                            .chars()
                            .take(crate::tools::skill::SKILL_VIEW_PAGE_MAX_CHARS)
                            .collect();
                        (
                            format!("[Skill `{}` ({}) — `{rel}`]\n{cut}", info.name, info.scope),
                            false,
                        )
                    }
                    Err(e) => (
                        json!({"success": false, "error": e.to_string()}).to_string(),
                        true,
                    ),
                }
            } else {
                match crate::skills::load_skill_with_refs(cwd, raw_name) {
                    Ok((info, content, refs)) => {
                        let canon = std::fs::canonicalize(&info.path)
                            .unwrap_or_else(|_| info.path.clone());
                        read_skill_paths.insert(canon);
                        read_skill_paths.insert(info.path.clone());
                        let safe = redact_secrets(&content);
                        let cut: String = safe
                            .chars()
                            .take(crate::tools::skill::SKILL_VIEW_PAGE_MAX_CHARS)
                            .collect();
                        let refs_line = if refs.is_empty() {
                            String::new()
                        } else {
                            format!("\nReferensi: {}", refs.join(", "))
                        };
                        (
                            format!(
                                "[Skill `{}` ({}) — {}]\n{cut}{refs_line}",
                                info.name,
                                info.scope,
                                info.path.display()
                            ),
                            false,
                        )
                    }
                    Err(e) => (
                        json!({"success": false, "error": e.to_string()}).to_string(),
                        true,
                    ),
                }
            }
        }
        "skill_manage" => {
            let action = json_str_arg(args, &["action"])
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let Some(raw_name) = json_str_arg(args, &["name", "skill"])
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return (
                    json!({"success": false, "error": "argumen 'name' wajib diisi"}).to_string(),
                    true,
                );
            };
            let Ok(clean_name) = sanitize_skill_name(raw_name) else {
                return (
                    json!({"success": false, "error": format!("nama skill tidak valid: '{raw_name}'")}).to_string(),
                    true,
                );
            };
            let reason_raw = json_str_arg(args, &["reason"]).unwrap_or("");
            let norm_action = match action.as_str() {
                "new" | "add" => "create",
                "update" => {
                    if json_str_arg(args, &["old_text", "old_snippet", "old_string"]).is_some() {
                        "patch"
                    } else {
                        "edit"
                    }
                }
                other => other,
            };

            match norm_action {
                "create" => {
                    let body = json_str_arg(args, &["body", "content"])
                        .map(str::trim)
                        .unwrap_or("");
                    let safe_body = redact_secrets(body);
                    if safe_body.is_empty() {
                        return (
                            json!({"success": false, "error": "argumen 'body' wajib non-kosong untuk action='create'"}).to_string(),
                            true,
                        );
                    }
                    let existing = scan_skills_with_warnings(cwd)
                        .skills
                        .into_iter()
                        .find(|s| s.name == clean_name);
                    if existing.is_some() {
                        return (
                            json!({
                                "success": false,
                                "error": format!(
                                    "Skill '{clean_name}' sudah ada. Panggil skill_view(name=\"{clean_name}\") lalu skill_manage(action=\"patch\", name=\"{clean_name}\", old_text=..., new_text=...) untuk memperbaruinya."
                                )
                            })
                            .to_string(),
                            true,
                        );
                    }
                    let desc_raw = json_str_arg(args, &["description"]).unwrap_or("").trim();
                    let desc = if desc_raw.is_empty() {
                        format!("Prosedur belajar Selena untuk {clean_name}")
                    } else {
                        redact_secrets(desc_raw)
                            .lines()
                            .next()
                            .unwrap_or("")
                            .trim()
                            .to_string()
                    };
                    let tags = json_tags_arg(args);
                    let rsn = short_reason(reason_raw, "skill baru hasil belajar sesi");
                    let (base_root, new_scope) = match user_skills_dir() {
                        Some(u) => (u, "user"),
                        None => (crate::skills::project_skills_dir(cwd), "project"),
                    };
                    let Ok(target_path) = improvement_skill_file_path(&base_root, &clean_name) else {
                        return (
                            json!({"success": false, "error": "gagal membentuk path skill baru"}).to_string(),
                            true,
                        );
                    };
                    let Ok(new_md) = render_skill_markdown_with_origin(
                        &clean_name,
                        &desc,
                        &safe_body,
                        Some("1.0.0"),
                        &tags,
                        Some(IMPROVEMENT_SKILL_ORIGIN),
                        Some(session_id),
                        Some(&today),
                    ) else {
                        return (
                            json!({"success": false, "error": "gagal merender SKILL.md"}).to_string(),
                            true,
                        );
                    };
                    if let Some(parent) = target_path.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let diff = build_unified_diff(&target_path.display().to_string(), "", &new_md);
                    let bid = store
                        .record_review_backup_with_existed(
                            session_id,
                            &cwd_str,
                            &clean_name,
                            &target_path.to_string_lossy(),
                            "",
                            &diff,
                            &rsn,
                            false,
                        )
                        .ok();
                    if let Some(id) = bid {
                        backup_ids.push(id);
                    }
                    if let Err(e) = std::fs::write(&target_path, &new_md) {
                        return (
                            json!({"success": false, "error": format!("gagal menulis skill: {e}")}).to_string(),
                            true,
                        );
                    }
                    let canon = std::fs::canonicalize(&target_path).unwrap_or(target_path.clone());
                    read_skill_paths.insert(canon);
                    read_skill_paths.insert(target_path.clone());
                    applied.push(AppliedReviewChange {
                        kind: "create_skill".to_string(),
                        target: clean_name.clone(),
                        reason: rsn,
                        diff: Some(diff),
                        origin: IMPROVEMENT_SKILL_ORIGIN.to_string(),
                        backup_id: bid,
                        scope: new_scope.to_string(),
                        shadows_user: false,
                    });
                    (
                        json!({
                            "success": true,
                            "action": "create",
                            "name": clean_name,
                            "message": format!("Skill '{clean_name}' created")
                        })
                        .to_string(),
                        false,
                    )
                }
                "patch" => {
                    let Some(info) = scan_skills_with_warnings(cwd)
                        .skills
                        .into_iter()
                        .find(|s| s.name == clean_name)
                    else {
                        return (
                            json!({"success": false, "error": format!("Skill '{clean_name}' tidak ditemukan. Panggil skills_list atau gunakan action='create'.")}).to_string(),
                            true,
                        );
                    };
                    let canon_path = std::fs::canonicalize(&info.path)
                        .unwrap_or_else(|_| info.path.clone());
                    if !read_skill_paths.contains(&canon_path)
                        && !read_skill_paths.contains(&info.path)
                    {
                        return (
                            json!({
                                "success": false,
                                "error": format!(
                                    "Read-before-write: panggil skill_view(name=\"{clean_name}\") dulu dalam review ini sebelum melakukan patch."
                                )
                            })
                            .to_string(),
                            true,
                        );
                    }
                    let old_sn = json_str_arg(args, &["old_text", "old_snippet", "old_string"])
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let new_sn = json_str_arg(args, &["new_text", "new_snippet", "new_string"])
                        .map(str::trim);
                    let (Some(old_sn), Some(new_sn)) = (old_sn, new_sn) else {
                        return (
                            json!({
                                "success": false,
                                "error": "action='patch' wajib menyertakan 'old_text' (salin persis dari SKILL.md) dan 'new_text' untuk mengganti di tempatnya — dilarang menempel UPDATE:/Catatan: di akhir berkas."
                            })
                            .to_string(),
                            true,
                        );
                    };
                    let Ok(old_raw) = std::fs::read_to_string(&info.path) else {
                        return (
                            json!({"success": false, "error": "gagal membaca SKILL.md dari disk"}).to_string(),
                            true,
                        );
                    };
                    let old_fm = parse_skill_frontmatter(&old_raw).ok();
                    let old_body = strip_frontmatter(&old_raw).trim().to_string();
                    let safe_new = redact_secrets(new_sn);
                    let Some(new_body) = replace_snippet_in_place(&old_body, old_sn, &safe_new)
                    else {
                        return (
                            json!({
                                "success": false,
                                "error": format!(
                                    "old_text tidak ditemukan di SKILL.md '{clean_name}'. Panggil skill_view(name=\"{clean_name}\") dan salin baris lama persis untuk diganti di tempatnya."
                                )
                            })
                            .to_string(),
                            true,
                        );
                    };
                    let old_lines = old_body.lines().count().max(1);
                    let new_lines = new_body.lines().count();
                    if old_lines >= 6 && new_lines * 2 < old_lines {
                        return (
                            json!({
                                "success": false,
                                "error": "Patch menghapus >50% isi skill; batasi patch pada bagian yang relevan saja."
                            })
                            .to_string(),
                            true,
                        );
                    }
                    if new_body == old_body {
                        return (
                            json!({"success": false, "error": "tidak ada perubahan isi setelah patch"}).to_string(),
                            true,
                        );
                    }
                    let desc = json_str_arg(args, &["description"])
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(redact_secrets)
                        .unwrap_or_else(|| {
                            old_fm
                                .as_ref()
                                .map(|f| f.description.clone())
                                .unwrap_or_else(|| info.summary.clone())
                        });
                    let ver = old_fm.as_ref().and_then(|f| f.version.clone());
                    let tags = old_fm
                        .as_ref()
                        .map(|f| f.tags.clone())
                        .unwrap_or_default();
                    let new_md_res = if info.is_improvement_skill() {
                        render_skill_markdown_with_origin(
                            &clean_name,
                            &desc,
                            &new_body,
                            ver.as_deref(),
                            &tags,
                            Some(IMPROVEMENT_SKILL_ORIGIN),
                            old_fm
                                .as_ref()
                                .and_then(|f| f.source_session.as_deref())
                                .or(Some(session_id)),
                            Some(&today),
                        )
                    } else {
                        render_skill_markdown_with_origin(
                            &clean_name,
                            &desc,
                            &new_body,
                            ver.as_deref(),
                            &tags,
                            old_fm.as_ref().and_then(|f| f.origin.as_deref()),
                            old_fm.as_ref().and_then(|f| f.source_session.as_deref()),
                            old_fm.as_ref().and_then(|f| f.learned_at.as_deref()),
                        )
                    };
                    let Ok(new_md) = new_md_res else {
                        return (
                            json!({"success": false, "error": "gagal merender SKILL.md hasil patch"}).to_string(),
                            true,
                        );
                    };
                    let rel_display = info
                        .path
                        .strip_prefix(cwd)
                        .unwrap_or(&info.path)
                        .display()
                        .to_string();
                    let diff = build_unified_diff(&rel_display, &old_raw, &new_md);
                    let rsn = short_reason(reason_raw, "perbaikan dari sesi");
                    let backup_reason = if info.shadows_user_store() {
                        format!("{rsn} [salinan proyek]")
                    } else {
                        rsn.clone()
                    };
                    let bid = store
                        .record_review_backup_with_existed(
                            session_id,
                            &cwd_str,
                            &clean_name,
                            &info.path.to_string_lossy(),
                            &old_raw,
                            &diff,
                            &backup_reason,
                            true,
                        )
                        .ok();
                    if let Some(id) = bid {
                        backup_ids.push(id);
                    }
                    if let Err(e) = std::fs::write(&info.path, &new_md) {
                        return (
                            json!({"success": false, "error": format!("gagal menyimpan patch: {e}")}).to_string(),
                            true,
                        );
                    }
                    applied.push(AppliedReviewChange {
                        kind: "patch_skill".to_string(),
                        target: clean_name.clone(),
                        reason: rsn,
                        diff: Some(diff),
                        origin: if info.is_improvement_skill() {
                            IMPROVEMENT_SKILL_ORIGIN.to_string()
                        } else {
                            info.scope.to_string()
                        },
                        backup_id: bid,
                        scope: info.scope.to_string(),
                        shadows_user: info.shadows_user_store(),
                    });
                    (
                        json!({
                            "success": true,
                            "action": "patch",
                            "name": clean_name,
                            "message": format!("Skill '{clean_name}' patched")
                        })
                        .to_string(),
                        false,
                    )
                }
                "edit" => {
                    let Some(info) = scan_skills_with_warnings(cwd)
                        .skills
                        .into_iter()
                        .find(|s| s.name == clean_name)
                    else {
                        return (
                            json!({"success": false, "error": format!("Skill '{clean_name}' tidak ditemukan")}).to_string(),
                            true,
                        );
                    };
                    let canon_path = std::fs::canonicalize(&info.path)
                        .unwrap_or_else(|_| info.path.clone());
                    if !read_skill_paths.contains(&canon_path)
                        && !read_skill_paths.contains(&info.path)
                    {
                        return (
                            json!({
                                "success": false,
                                "error": format!("Read-before-write: panggil skill_view(name=\"{clean_name}\") dulu sebelum action='edit'.")
                            })
                            .to_string(),
                            true,
                        );
                    }
                    let body = json_str_arg(args, &["body", "content"])
                        .map(str::trim)
                        .unwrap_or("");
                    let safe_body = redact_secrets(body);
                    if safe_body.is_empty() {
                        return (
                            json!({"success": false, "error": "argumen 'body' wajib non-kosong untuk action='edit'"}).to_string(),
                            true,
                        );
                    }
                    let Ok(old_raw) = std::fs::read_to_string(&info.path) else {
                        return (
                            json!({"success": false, "error": "gagal membaca SKILL.md"}).to_string(),
                            true,
                        );
                    };
                    let old_fm = parse_skill_frontmatter(&old_raw).ok();
                    let old_body = strip_frontmatter(&old_raw).trim();
                    let old_lines = old_body.lines().count().max(1);
                    let new_lines = safe_body.lines().count();
                    if old_lines >= 6 && new_lines * 2 < old_lines {
                        return (
                            json!({
                                "success": false,
                                "error": "action='edit' menghapus >50% baris skill lama; gunakan action='patch' dengan old_text/new_text agar perubahan terarah."
                            })
                            .to_string(),
                            true,
                        );
                    }
                    let desc = json_str_arg(args, &["description"])
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(redact_secrets)
                        .unwrap_or_else(|| {
                            old_fm
                                .as_ref()
                                .map(|f| f.description.clone())
                                .unwrap_or_else(|| info.summary.clone())
                        });
                    let ver = old_fm.as_ref().and_then(|f| f.version.clone());
                    let tags = {
                        let t = json_tags_arg(args);
                        if t.is_empty() {
                            old_fm.as_ref().map(|f| f.tags.clone()).unwrap_or_default()
                        } else {
                            t
                        }
                    };
                    let Ok(new_md) = render_skill_markdown_with_origin(
                        &clean_name,
                        &desc,
                        &safe_body,
                        ver.as_deref(),
                        &tags,
                        old_fm.as_ref().and_then(|f| f.origin.as_deref()),
                        old_fm.as_ref().and_then(|f| f.source_session.as_deref()),
                        if info.is_improvement_skill() {
                            Some(today.as_str())
                        } else {
                            old_fm.as_ref().and_then(|f| f.learned_at.as_deref())
                        },
                    ) else {
                        return (
                            json!({"success": false, "error": "gagal merender SKILL.md"}).to_string(),
                            true,
                        );
                    };
                    if new_md == old_raw {
                        return (
                            json!({"success": false, "error": "isi skill identik, tidak ada perubahan"}).to_string(),
                            true,
                        );
                    }
                    let rel_display = info
                        .path
                        .strip_prefix(cwd)
                        .unwrap_or(&info.path)
                        .display()
                        .to_string();
                    let diff = build_unified_diff(&rel_display, &old_raw, &new_md);
                    let rsn = short_reason(reason_raw, "perbarui isi skill");
                    let backup_reason = if info.shadows_user_store() {
                        format!("{rsn} [salinan proyek]")
                    } else {
                        rsn.clone()
                    };
                    let bid = store
                        .record_review_backup_with_existed(
                            session_id,
                            &cwd_str,
                            &clean_name,
                            &info.path.to_string_lossy(),
                            &old_raw,
                            &diff,
                            &backup_reason,
                            true,
                        )
                        .ok();
                    if let Some(id) = bid {
                        backup_ids.push(id);
                    }
                    if let Err(e) = std::fs::write(&info.path, &new_md) {
                        return (
                            json!({"success": false, "error": format!("gagal menulis skill: {e}")}).to_string(),
                            true,
                        );
                    }
                    applied.push(AppliedReviewChange {
                        kind: "patch_skill".to_string(),
                        target: clean_name.clone(),
                        reason: rsn,
                        diff: Some(diff),
                        origin: if info.is_improvement_skill() {
                            IMPROVEMENT_SKILL_ORIGIN.to_string()
                        } else {
                            info.scope.to_string()
                        },
                        backup_id: bid,
                        scope: info.scope.to_string(),
                        shadows_user: info.shadows_user_store(),
                    });
                    (
                        json!({
                            "success": true,
                            "action": "edit",
                            "name": clean_name,
                            "message": format!("Skill '{clean_name}' patched")
                        })
                        .to_string(),
                        false,
                    )
                }
                "write_file" => {
                    let Some(raw_ref) = json_str_arg(args, &["file_path", "ref_path", "path"])
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    else {
                        return (
                            json!({"success": false, "error": "argumen 'file_path' wajib (references/..., templates/..., atau scripts/...)"}).to_string(),
                            true,
                        );
                    };
                    let norm_ref = match validate_safe_ref_path(raw_ref) {
                        Ok(n) => n,
                        Err(e) => {
                            return (
                                json!({"success": false, "error": e.to_string()}).to_string(),
                                true,
                            );
                        }
                    };
                    let content = json_str_arg(args, &["body", "content"]).unwrap_or("").trim();
                    let safe_content = format!("{}\n", redact_secrets(content));
                    if safe_content.trim().is_empty() || safe_content.len() > MAX_REF_FILE_BYTES {
                        return (
                            json!({"success": false, "error": format!("isi file pendukung kosong atau melebihi batas {MAX_REF_FILE_BYTES} byte")}).to_string(),
                            true,
                        );
                    }
                    let Some(info) = scan_skills_with_warnings(cwd)
                        .skills
                        .into_iter()
                        .find(|s| s.name == clean_name)
                    else {
                        return (
                            json!({"success": false, "error": format!("Skill '{clean_name}' tidak ditemukan")}).to_string(),
                            true,
                        );
                    };
                    let target = info.dir.join(&norm_ref);
                    let existed_before = target.exists();
                    if existed_before {
                        let canon_t = std::fs::canonicalize(&target).unwrap_or(target.clone());
                        if !read_skill_paths.contains(&canon_t)
                            && !read_skill_paths.contains(&target)
                        {
                            return (
                                json!({
                                    "success": false,
                                    "error": format!(
                                        "Read-before-write: panggil skill_view(name=\"{clean_name}\", path=\"{norm_ref}\") dulu sebelum menimpa file referensi lama."
                                    )
                                })
                                .to_string(),
                                true,
                            );
                        }
                    }
                    let old_ref = if existed_before {
                        std::fs::read_to_string(&target).unwrap_or_default()
                    } else {
                        String::new()
                    };
                    if existed_before && old_ref == safe_content {
                        return (
                            json!({"success": false, "error": "isi file referensi identik"}).to_string(),
                            true,
                        );
                    }
                    if let Some(parent) = target.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let diff = build_unified_diff(&norm_ref, &old_ref, &safe_content);
                    let rsn = short_reason(reason_raw, "perbarui file referensi");
                    let backup_reason = if info.shadows_user_store() {
                        format!("{rsn} [salinan proyek]")
                    } else {
                        rsn.clone()
                    };
                    let bid = store
                        .record_review_backup_with_existed(
                            session_id,
                            &cwd_str,
                            &format!("{clean_name}/{norm_ref}"),
                            &target.to_string_lossy(),
                            &old_ref,
                            &diff,
                            &backup_reason,
                            existed_before,
                        )
                        .ok();
                    if let Some(id) = bid {
                        backup_ids.push(id);
                    }
                    if let Err(e) = std::fs::write(&target, &safe_content) {
                        return (
                            json!({"success": false, "error": format!("gagal menulis referensi: {e}")}).to_string(),
                            true,
                        );
                    }
                    let canon_t = std::fs::canonicalize(&target).unwrap_or(target.clone());
                    read_skill_paths.insert(canon_t);
                    read_skill_paths.insert(target);
                    applied.push(AppliedReviewChange {
                        kind: "add_skill_reference".to_string(),
                        target: format!("{clean_name}/{norm_ref}"),
                        reason: rsn,
                        diff: Some(diff),
                        origin: if info.is_improvement_skill() {
                            IMPROVEMENT_SKILL_ORIGIN.to_string()
                        } else {
                            info.scope.to_string()
                        },
                        backup_id: bid,
                        scope: info.scope.to_string(),
                        shadows_user: info.shadows_user_store(),
                    });
                    (
                        json!({
                            "success": true,
                            "action": "write_file",
                            "name": clean_name,
                            "file_path": norm_ref,
                            "message": format!("Skill '{clean_name}' patched ({norm_ref})")
                        })
                        .to_string(),
                        false,
                    )
                }
                other => (
                    json!({
                        "success": false,
                        "error": format!("Aksi skill_manage '{other}' tidak diizinkan pada review otomatis (hanya create, patch, edit, write_file).")
                    })
                    .to_string(),
                    true,
                ),
            }
        }
        "memory" => {
            let action = json_str_arg(args, &["action"])
                .unwrap_or("view")
                .trim()
                .to_ascii_lowercase();
            let norm_action = match action.as_str() {
                "save" | "append" | "write" | "insert" => "add",
                "update" => {
                    if json_str_arg(args, &["selector", "old_text"]).is_some() {
                        "replace"
                    } else {
                        "add"
                    }
                }
                other => other,
            };
            let target_raw = json_str_arg(args, &["target"]).unwrap_or("memory");
            let kind = crate::user_memory::MemoryStoreKind::parse(target_raw)
                .unwrap_or(crate::user_memory::MemoryStoreKind::Memory);
            let mem_dir = crate::user_memory::user_memory_dir();
            let max_chars = match kind {
                crate::user_memory::MemoryStoreKind::Memory => cfg.memory.max_memory_chars,
                crate::user_memory::MemoryStoreKind::Profile => cfg.memory.max_profile_chars,
            };
            match norm_action {
                "view" | "list" => {
                    let snap = crate::user_memory::load_frozen_snapshot_from(
                        &mem_dir,
                        cfg.memory.max_memory_chars,
                        cfg.memory.max_profile_chars,
                    );
                    let mem_txt = snap.memory_text();
                    let prof_txt = snap.profile_text();
                    (
                        format!(
                            "memory ({}/{} char):\n{}\n\nprofile ({}/{} char):\n{}",
                            mem_txt.chars().count(),
                            cfg.memory.max_memory_chars,
                            if mem_txt.is_empty() {
                                "(kosong)"
                            } else {
                                mem_txt.as_str()
                            },
                            prof_txt.chars().count(),
                            cfg.memory.max_profile_chars,
                            if prof_txt.is_empty() {
                                "(kosong)"
                            } else {
                                prof_txt.as_str()
                            },
                        ),
                        false,
                    )
                }
                "add" => {
                    let content = json_str_arg(args, &["content"]).unwrap_or("").trim();
                    let safe_content = clamp_review_memory_entry(&redact_secrets(content));
                    if safe_content.is_empty() {
                        return (
                            json!({"success": false, "error": "content memory wajib non-kosong"}).to_string(),
                            true,
                        );
                    }
                    let existing = crate::user_memory::load_entries_from(&mem_dir, kind);
                    if existing.iter().any(|m| m.eq_ignore_ascii_case(&safe_content)) {
                        return (
                            json!({"success": true, "dedup": true, "message": "catatan identik sudah ada"}).to_string(),
                            false,
                        );
                    }
                    match crate::user_memory::add_entry_in(&mem_dir, kind, &safe_content, max_chars)
                    {
                        Ok((idx, _)) => {
                            let ch_kind = match kind {
                                crate::user_memory::MemoryStoreKind::Memory => "add_memory",
                                crate::user_memory::MemoryStoreKind::Profile => "update_profile",
                            };
                            applied.push(AppliedReviewChange {
                                kind: ch_kind.to_string(),
                                target: format!("{}#{idx}", kind.label()),
                                reason: short_reason("", &safe_content),
                                diff: None,
                                origin: IMPROVEMENT_SKILL_ORIGIN.to_string(),
                                backup_id: None,
                                scope: "memory".to_string(),
                                shadows_user: false,
                            });
                            (
                                json!({"success": true, "action": "add", "target": kind.label(), "message": "Memory updated"}).to_string(),
                                false,
                            )
                        }
                        Err(e) => (
                            json!({"success": false, "error": e.to_string()}).to_string(),
                            true,
                        ),
                    }
                }
                "replace" => {
                    let Some(selector) = json_str_arg(args, &["selector", "old_text"])
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    else {
                        return (
                            json!({"success": false, "error": "argumen 'selector' wajib untuk memory replace"}).to_string(),
                            true,
                        );
                    };
                    let content = json_str_arg(args, &["content"]).unwrap_or("").trim();
                    let safe_content = clamp_review_memory_entry(&redact_secrets(content));
                    if safe_content.is_empty() {
                        return (
                            json!({"success": false, "error": "content memory wajib non-kosong"}).to_string(),
                            true,
                        );
                    }
                    match crate::user_memory::replace_entry_in(
                        &mem_dir,
                        kind,
                        selector,
                        &safe_content,
                        max_chars,
                    ) {
                        Ok((idx, _)) => {
                            let ch_kind = match kind {
                                crate::user_memory::MemoryStoreKind::Memory => "add_memory",
                                crate::user_memory::MemoryStoreKind::Profile => "update_profile",
                            };
                            applied.push(AppliedReviewChange {
                                kind: ch_kind.to_string(),
                                target: format!("{}#{idx}", kind.label()),
                                reason: short_reason("", &safe_content),
                                diff: None,
                                origin: IMPROVEMENT_SKILL_ORIGIN.to_string(),
                                backup_id: None,
                                scope: "memory".to_string(),
                                shadows_user: false,
                            });
                            (
                                json!({"success": true, "action": "replace", "target": kind.label(), "message": "Memory updated"}).to_string(),
                                false,
                            )
                        }
                        Err(e) => (
                            json!({"success": false, "error": e.to_string()}).to_string(),
                            true,
                        ),
                    }
                }
                other => (
                    json!({
                        "success": false,
                        "error": format!("Aksi memory '{other}' tidak diizinkan pada review otomatis (hanya view, add, replace).")
                    })
                    .to_string(),
                    true,
                ),
            }
        }
        _ => (
            json!({"success": false, "error": "tool tidak dikenal"}).to_string(),
            true,
        ),
    }
}

/// Jalankan Selena Improvement (v0.5.36) sebagai fork agent berperkakas nyata secara aman,
/// idempoten, sadar-cache, & non-blocking:
/// - Penjaga slot eksklusif in-process + `covered_msg_count` di DB mencegah tembak ganda.
/// - Sinyal kelas-satu tertunda tidak pernah ditelan cooldown & dibersihkan sesudah tercakup.
/// - Pagu total request diukur utuh <= `min(max_tokens, 9.000)` per panggilan (termasuk `tools[]` & overhead `ag/*`),
///   dengan pagu total per event bawaan `27.000` token (`cfg.review.max_tokens`).
/// - Memakai awalan system prompt beku (`FROZEN_REVIEW_SYSTEM_PROMPT`) + mencatat `cache_read_tokens`.
/// - Tulis langsung (direct commit) untuk skill & memory dengan cadangan byte-for-byte di `review_backups` (`/review undo`).
/// - Review diam tanpa perubahan WAJIB mencatat `no_change_reason` di `review_runs`.
pub async fn run_background_review(
    provider: Arc<dyn Provider>,
    cfg: &Config,
    store: &Store,
    cwd: &Path,
    session_id: &str,
    messages: &[Message],
    mark_delivered: bool,
) -> Result<Option<BgReviewOutcome>> {
    // Masalah 1: penjaga idempotensi serentak untuk `(session_id, messages.len())`.
    let covered_msg_count = messages.len();
    let Some(_in_flight_guard) = store.acquire_review_slot(session_id, covered_msg_count) else {
        return Ok(None);
    };

    if check_review_eligibility(cfg, store, session_id, messages).is_err() {
        return Ok(None);
    }

    let model_name = provider.model_name().to_string();
    let (max_tokens, call_cap) = review_context_derived_budget(&model_name, cfg.review.max_tokens);
    let gateway_overhead = provider_base_overhead_tokens(&model_name);
    let review_tools = review_fork_tool_specs();
    let tools_est = estimate_review_request_tokens(&[], &review_tools);
    let raw_available = call_cap
        .saturating_sub(gateway_overhead)
        .saturating_sub(tools_est);
    // v0.5.67: sisakan headroom memadai (~3.000 token pada pagu >= 6.500) agar Call #1
    // tetap ramping (~5.400 token estimasi / ~6.000 token aktual OpenAI-DeepSeek) dan pagu total
    // 27.000 token muat hingga 4 langkah termasuk perbaikan kesalahan argumen/patch bila ada.
    let call2_headroom: u64 = if raw_available >= 6_500 {
        3_000
    } else if raw_available >= 4_200 {
        1_800
    } else {
        (raw_available / 4).min(1_200)
    };
    let effective_selen_cap = raw_available
        .saturating_sub(call2_headroom)
        .max(raw_available.min(2_200));
    let (sys, user, mut read_skill_paths) = build_pruned_review_prompt_with_reads_for_session(
        cwd,
        store,
        Some(session_id),
        messages,
        effective_selen_cap,
    );
    let mut fork_msgs = vec![
        Message::text(Role::System, sys),
        Message::text(Role::User, user),
    ];

    // Masalah 3: ukur ukuran TOTAL request (System beku + User + skema tool fork + overhead gateway)
    // sebelum mengirim — jika bahkan digest minimal melampaui pagu, lewati (`digest_over_budget`).
    let est = estimate_review_request_tokens(&fork_msgs, &review_tools)
        .saturating_add(gateway_overhead);
    if est > call_cap {
        let _ = store.set_last_review_skip(
            ReviewSkipReason::DigestOverBudget.as_str(),
            &format!(
                "total request minimal ({est} token termasuk overhead gateway {gateway_overhead} & tool fork) melampaui pagu {call_cap} token/panggilan"
            ),
        );
        eprintln!(
            "[selena-improvement] dilewati (digest_over_budget): estimasi total ({est}) > pagu ({call_cap})"
        );
        return Ok(None);
    }

    let cwd_str = cwd.to_string_lossy().to_string();
    let event_id = uuid::Uuid::new_v4().simple().to_string();
    let mut call_usages: Vec<(&'static str, Usage)> = Vec::new();
    let (mut in_tok, mut out_tok, mut cache_read, mut cache_write) = (0u64, 0u64, 0u64, 0u64);
    let mut applied: Vec<AppliedReviewChange> = Vec::new();
    let mut staged_ids: Vec<i64> = Vec::new();
    let mut staged_kinds: Vec<String> = Vec::new();
    let mut backup_ids: Vec<i64> = Vec::new();
    let mut last_reply_text = String::new();
    let mut parsed_json_reason: Option<String> = None;
    let mut budget_stop_reason: Option<&'static str> = None;
    let mut fallback_json_plan: Option<ReviewPlanResponse> = None;
    let mut final_step_hint_injected = false;

    for step in 0..MAX_REVIEW_FORK_STEPS {
        if step > 0 {
            let mut step_est = estimate_review_request_tokens(&fork_msgs, &review_tools)
                .saturating_add(gateway_overhead);
            if step_est > call_cap {
                compact_fork_tool_results(&mut fork_msgs);
                step_est = estimate_review_request_tokens(&fork_msgs, &review_tools)
                    .saturating_add(gateway_overhead);
            }
            if step_est > call_cap {
                budget_stop_reason = Some("pagu token per panggilan tercapai sebelum perubahan ditulis");
                break;
            }
            // Pagar total per event review (Addendum v0.5.36 / v0.5.39): fork tidak boleh mengembara
            // melampaui `cfg.review.max_tokens` (bawaan 27.000 token/event).
            if in_tok.saturating_add(out_tok).saturating_add(step_est) > max_tokens {
                budget_stop_reason = Some("pagu token total per event review tercapai sebelum perubahan ditulis");
                break;
            }
        }

        let (tx, _) = mpsc::channel::<StreamEvent>(1);
        let reply = match provider.stream_chat(&fork_msgs, &review_tools, tx).await {
            Ok(r) => r,
            Err(e) => {
                eprintln!("[selena-improvement] gagal memanggil model review (diam): {e}");
                if call_usages.is_empty() {
                    let detail = crate::security::redact_secrets(&format!(
                        "gagal memanggil model review ({model_name}): {e}"
                    ));
                    let _ = store.set_last_review_skip("provider_error", &detail);
                    return Ok(None);
                }
                break;
            }
        };

        let call_est = estimate_review_request_tokens(&fork_msgs, &review_tools)
            .saturating_add(gateway_overhead);
        let usage = reply.usage.unwrap_or(Usage {
            input_tokens: call_est,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        });
        let call_kind: &'static str = if step == 0 { "initial" } else { "fork_step" };
        call_usages.push((call_kind, usage));
        in_tok = in_tok.saturating_add(usage.input_tokens);
        out_tok = out_tok.saturating_add(usage.output_tokens);
        cache_read = cache_read.saturating_add(usage.cache_read_tokens);
        cache_write = cache_write.saturating_add(usage.cache_write_tokens);
        let _ = store.record_review_usage_full(session_id, &model_name, usage);

        // Jika panggilan aktual melampaui anggaran keras (> 125% call_cap per panggilan atau > 125% max_tokens per event),
        // hentikan evaluasi diam-diam sambil mencatat alasan di `review_runs`.
        if usage.input_tokens > call_cap.saturating_mul(5) / 4 {
            eprintln!(
                "[selena-improvement] pagu per panggilan terlampaui ({} > {}), menghentikan evaluasi diam-diam",
                usage.input_tokens,
                call_cap
            );
            budget_stop_reason = Some("pagu token per panggilan tercapai sebelum perubahan ditulis");
            break;
        }
        if in_tok.saturating_add(out_tok) > max_tokens.saturating_mul(5) / 4 {
            eprintln!(
                "[selena-improvement] pagu total per event terlampaui ({} > {}), menghentikan evaluasi diam-diam",
                in_tok + out_tok,
                max_tokens
            );
            budget_stop_reason = Some("pagu token total per event review tercapai sebelum perubahan ditulis");
            break;
        }

        last_reply_text = reply.text.clone();
        if !reply.tool_calls.is_empty() {
            let mut asst_blocks: Vec<Block> = Vec::new();
            if !reply.text.trim().is_empty() {
                asst_blocks.push(Block::Text(reply.text.clone()));
            }
            for tc in &reply.tool_calls {
                asst_blocks.push(Block::ToolUse {
                    id: tc.id.clone(),
                    name: tc.name.clone(),
                    args: tc.args.clone(),
                });
            }
            fork_msgs.push(Message {
                role: Role::Assistant,
                content: asst_blocks,
            });

            let mut res_blocks: Vec<Block> = Vec::new();
            for tc in &reply.tool_calls {
                let (out, is_err) = if final_step_hint_injected
                    && applied.is_empty()
                    && is_review_read_only_tool_call(&tc.name, &tc.args)
                {
                    (
                        "DITOLAK (langkah terakhir review): tool baca diblokir karena sisa anggaran tinggal 1 panggilan. Langsung tulis perubahan lewat `memory` (add/replace) atau `skill_manage`, atau akhiri tanpa memanggil tool.".to_string(),
                        true,
                    )
                } else {
                    execute_review_fork_tool(
                        &tc.name,
                        &tc.args,
                        cwd,
                        cfg,
                        store,
                        session_id,
                        messages,
                        &mut read_skill_paths,
                        &mut applied,
                        &mut backup_ids,
                    )
                };
                res_blocks.push(Block::ToolResult {
                    id: tc.id.clone(),
                    content: out.clone(),
                    is_error: is_err,
                });
                if is_err {
                    let brief: String = out.chars().take(120).collect();
                    eprintln!(
                        "[selena-improvement] step={step} tool={} ERR: {brief}",
                        tc.name
                    );
                }
            }
            // v0.5.63: bila panggilan berikutnya adalah panggilan terakhir yang masih muat dalam
            // pagu `max_tokens` dan belum ada perubahan yang ditulis, tempelkan sinyal 1 baris
            // pada hasil tool terakhir (tanpa memutasi prefiks sistem -> prompt cache tetap utuh!)
            // agar model langsung menulis `memory`/`skill_manage` atau menutup bersih.
            // Kalibrasi estimasi langkah berikut memakai `usage.input_tokens` aktual panggilan ini
            // ditambah delta lokal agar tidak under-estimate pada gateway (`oc/*`/`ag/*`/`nous/*`).
            let next_est_for_hint = {
                let mut probe = fork_msgs.clone();
                probe.push(Message {
                    role: Role::Tool,
                    content: res_blocks.clone(),
                });
                let local_next_est = estimate_review_request_tokens(&probe, &review_tools)
                    .saturating_add(gateway_overhead);
                let delta_est = local_next_est.saturating_sub(call_est);
                local_next_est.max(usage.input_tokens.saturating_add(delta_est))
            };
            if should_inject_review_final_step_hint(
                in_tok.saturating_add(out_tok),
                next_est_for_hint,
                max_tokens,
                step,
                !applied.is_empty(),
            ) {
                if let Some(Block::ToolResult { content, .. }) = res_blocks.last_mut() {
                    content.push_str("\n\n");
                    content.push_str(REVIEW_FINAL_STEP_BUDGET_HINT);
                    final_step_hint_injected = true;
                }
            }
            fork_msgs.push(Message {
                role: Role::Tool,
                content: res_blocks,
            });
            continue;
        }

        // Langkah tanpa tool_calls: bila pada langkah 0 model mengembalikan format JSON `{"actions":[...]}`
        // (kompatibilitas mundur tes/model tanpa tool-call), jalankan lewat mesin direct-commit yang sama.
        if step == 0 && applied.is_empty() {
            if let Some(json_str) = extract_json_object(&reply.text) {
                if let Ok(plan) = serde_json::from_str::<ReviewPlanResponse>(json_str) {
                    parsed_json_reason = plan.reason.clone();
                    fallback_json_plan = Some(plan);
                }
            }
        }
        break;
    }

    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let session_has_correction = has_user_correction(messages);
    let mut correction_retry_used = false;

    if let Some(parsed) = fallback_json_plan {
    for action in parsed.actions.into_iter().take(6) {
        match action {
            ReviewAction::CreateSkill {
                skill,
                description,
                body,
                tags,
                reason,
            } => {
                let Ok(clean_name) = sanitize_skill_name(&skill) else {
                    continue;
                };
                let safe_body = redact_secrets(body.trim());
                if safe_body.is_empty() {
                    continue;
                }
                let desc = redact_secrets(description.trim());
                let desc = if desc.is_empty() {
                    format!("Prosedur belajar Selena untuk {clean_name}")
                } else {
                    desc.lines().next().unwrap_or("").trim().to_string()
                };
                let rsn = short_reason(&reason, "skill baru hasil belajar sesi");

                // Aturan anti-tabrakan (3.4 #1): bila nama sudah dipakai oleh skill pengguna/proyek,
                // DILARANG membuat duplikat bayangan di `skills/improvement/`; arahkan ke staging!
                let existing = scan_skills_with_warnings(cwd)
                    .skills
                    .into_iter()
                    .find(|s| s.name == clean_name);
                if let Some(ex) = existing {
                    if !ex.is_improvement_skill() {
                        let old_raw = std::fs::read_to_string(&ex.path).unwrap_or_default();
                        let Ok(new_md) = render_skill_markdown(
                            &clean_name,
                            &desc,
                            &safe_body,
                            ex.version.as_deref(),
                            &tags,
                        ) else {
                            continue;
                        };
                        let diff = build_unified_diff(&ex.path.display().to_string(), &old_raw, &new_md);
                        let payload = serde_json::json!({
                            "skill": clean_name,
                            "scope": ex.scope,
                            "path": ex.path.to_string_lossy(),
                            "new_markdown": new_md,
                            "diff": diff,
                            "reason": rsn,
                        })
                        .to_string();
                        let scope_note = if ex.scope == "project" {
                            " [salinan proyek]"
                        } else {
                            ""
                        };
                        if let Ok(pid) = store.create_review_proposal(
                            session_id,
                            &cwd_str,
                            "overwrite_skill",
                            &clean_name,
                            &format!("Perbarui skill pengguna '{clean_name}'{scope_note} ({rsn})"),
                            &payload,
                        ) {
                            staged_ids.push(pid);
                            staged_kinds.push("perbarui skill pengguna".to_string());
                        }
                        continue;
                    }
                    // Jika sudah ada sebagai skill milik Selena improvement sendiri, perlakukan seperti update dengan backup.
                    let old_raw = std::fs::read_to_string(&ex.path).unwrap_or_default();
                    let Ok(new_md) = render_skill_markdown_with_origin(
                        &clean_name,
                        &desc,
                        &safe_body,
                        Some("1.0.0"),
                        &tags,
                        Some(IMPROVEMENT_SKILL_ORIGIN),
                        Some(session_id),
                        Some(&today),
                    ) else {
                        continue;
                    };
                    if new_md == old_raw {
                        continue;
                    }
                    let diff = build_unified_diff(&ex.path.display().to_string(), &old_raw, &new_md);
                    let backup_reason = if ex.scope == "project" {
                        format!("{rsn} [salinan proyek]")
                    } else {
                        rsn.clone()
                    };
                    let bid = store
                        .record_review_backup(
                            session_id,
                            &cwd_str,
                            &clean_name,
                            &ex.path.to_string_lossy(),
                            &old_raw,
                            &diff,
                            &backup_reason,
                        )
                        .ok();
                    if let Some(id) = bid {
                        backup_ids.push(id);
                    }
                    if std::fs::write(&ex.path, &new_md).is_ok() {
                        applied.push(AppliedReviewChange {
                            kind: "patch_skill".to_string(),
                            target: clean_name,
                            reason: rsn,
                            diff: Some(diff),
                            origin: IMPROVEMENT_SKILL_ORIGIN.to_string(),
                            backup_id: bid,
                            scope: ex.scope.to_string(),
                            shadows_user: ex.shadows_user_store(),
                        });
                    }
                    continue;
                }

                // Skill BARU karya Selena improvement wajib lahir di `<user_skills_dir>/improvement/<nama>/SKILL.md`
                // dengan frontmatter `origin: selena-improvement`, sesi sumber, & tanggal (lintas sesi!).
                let (base_root, new_scope) = match user_skills_dir() {
                    Some(u) => (u, "user"),
                    None => (crate::skills::project_skills_dir(cwd), "project"),
                };
                let Ok(target_path) = improvement_skill_file_path(&base_root, &clean_name) else {
                    continue;
                };
                let Ok(new_md) = render_skill_markdown_with_origin(
                    &clean_name,
                    &desc,
                    &safe_body,
                    Some("1.0.0"),
                    &tags,
                    Some(IMPROVEMENT_SKILL_ORIGIN),
                    Some(session_id),
                    Some(&today),
                ) else {
                    continue;
                };
                if let Some(parent) = target_path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let diff = build_unified_diff(&target_path.display().to_string(), "", &new_md);
                let bid = store
                    .record_review_backup_with_existed(
                        session_id,
                        &cwd_str,
                        &clean_name,
                        &target_path.to_string_lossy(),
                        "",
                        &diff,
                        &rsn,
                        false,
                    )
                    .ok();
                if let Some(id) = bid {
                    backup_ids.push(id);
                }
                if std::fs::write(&target_path, &new_md).is_ok() {
                    applied.push(AppliedReviewChange {
                        kind: "create_skill".to_string(),
                        target: clean_name,
                        reason: rsn,
                        diff: Some(diff),
                        origin: IMPROVEMENT_SKILL_ORIGIN.to_string(),
                        backup_id: bid,
                        scope: new_scope.to_string(),
                        shadows_user: false,
                    });
                }
            }
            ReviewAction::PatchSkill {
                skill,
                old_snippet,
                new_snippet,
                append_section,
                reason,
            } => {
                let Ok(clean_name) = sanitize_skill_name(&skill) else {
                    continue;
                };
                let existing = scan_skills_with_warnings(cwd)
                    .skills
                    .into_iter()
                    .find(|s| s.name == clean_name);
                let Some(info) = existing else {
                    continue;
                };
                // Penjaga read-before-write (diambil dari pola skill_manager_guards):
                // skill wajib sudah dibaca segar pada jalan review ini sebelum ditambal langsung.
                let canon_path = std::fs::canonicalize(&info.path)
                    .unwrap_or_else(|_| info.path.clone());
                let was_freshly_read = read_skill_paths.contains(&canon_path)
                    || read_skill_paths.contains(&info.path);
                let Ok(old_raw) = std::fs::read_to_string(&info.path) else {
                    continue;
                };
                let old_fm = parse_skill_frontmatter(&old_raw).ok();
                let old_body = strip_frontmatter(&old_raw).trim().to_string();
                let desc = old_fm
                    .as_ref()
                    .map(|f| f.description.clone())
                    .unwrap_or_else(|| info.summary.clone());
                let ver = old_fm.as_ref().and_then(|f| f.version.clone());
                let tags = old_fm
                    .as_ref()
                    .map(|f| f.tags.clone())
                    .unwrap_or_default();

                let mut patched_body: Option<String> = None;
                let mut destructive_overwrite = false;
                let mut is_append_only_patch = false;

                let old_sn_opt = old_snippet
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string());
                let new_sn_opt = new_snippet
                    .as_deref()
                    .map(str::trim)
                    .map(|s| s.to_string());
                let app_opt = append_section
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string());
                let is_correction_ctx = session_has_correction
                    || reason_looks_like_correction(&reason)
                    || old_sn_opt.is_some();

                if let (Some(old_sn), Some(new_sn)) = (old_sn_opt.as_deref(), new_sn_opt.as_deref())
                {
                    let safe_new = redact_secrets(new_sn);
                    if let Some(candidate) = replace_snippet_in_place(&old_body, old_sn, &safe_new)
                    {
                        let old_lines = old_body.lines().count().max(1);
                        let new_lines = candidate.lines().count();
                        // Guard: menghapus >50% baris isi skill lama dianggap timpa/destruktif -> STAGING!
                        if new_lines * 2 < old_lines {
                            destructive_overwrite = true;
                            patched_body = Some(candidate);
                        } else if candidate != old_body {
                            patched_body = Some(candidate);
                        }
                    }
                    // Masalah 5 (v0.5.25): DILARANG jatuh diam-diam ke append di akhir berkas ketika
                    // `old_snippet` tidak cocok — itu menyebabkan aturan keliru tetap utuh & kontradiktif!
                }

                if patched_body.is_none() {
                    if let Some(app) = app_opt.as_deref() {
                        let safe_app = redact_secrets(app);
                        if !old_body.contains(&safe_app) {
                            patched_body = Some(format!("{old_body}\n\n{safe_app}"));
                            is_append_only_patch = true;
                        }
                    } else if let Some(new_sn) = new_sn_opt.as_deref().filter(|s| !s.is_empty()) {
                        let safe_app = redact_secrets(new_sn);
                        if !old_body.contains(&safe_app) {
                            patched_body = Some(format!("{old_body}\n\n{safe_app}"));
                            is_append_only_patch = true;
                        }
                    }
                }

                // Masalah 5 (v0.5.25): untuk pelajaran KOREKSI pada skill improvement, patch murni
                // penambahan di akhir berkas DITOLAK -> coba ulang 1x dengan isi persis SKILL.md
                // agar model menunjuk `old_snippet` yang diganti di tempatnya; jika tetap gagal,
                // paksa masuk STAGING (tidak pernah menulis skill kontradiktif langsung ke disk!).
                let mut force_stage_unanchored_correction = false;
                if is_append_only_patch && is_correction_ctx {
                    let mut repaired = false;
                    if !correction_retry_used {
                        correction_retry_used = true;
                        let proposed_text = new_sn_opt
                            .as_deref()
                            .or(app_opt.as_deref())
                            .unwrap_or("")
                            .to_string();
                        let repair_user = format!(
                            "=== PERBAIKAN PATCH KOREKSI (WAJIB GANTI DI TEMPATNYA) ===\n\
                             Patch sebelumnya untuk skill `{clean_name}` DITOLAK karena hanya menempel teks baru \
                             di akhir berkas tanpa mengganti kalimat keliru yang sudah ada.\n\
                             Alasan koreksi: {reason}\n\
                             Usulan teks baru sebelumnya: {proposed_text}\n\n\
                             Isi PERSIS `SKILL.md` `{clean_name}` saat ini:\n\
                             ```markdown\n\
                             {old_body}\n\
                             ```\n\n\
                             Kembalikan HANYA JSON `patch_skill` dengan `old_snippet` yang DISALIN PERSIS dari isi di atas \
                             (mencakup baris/nomor aturan keliru yang harus diganti) dan `new_snippet` penggantinya yang bersih:\n\
                             {{\"actions\":[{{\"action\":\"patch_skill\",\"skill\":\"{clean_name}\",\"old_snippet\":\"...\",\"new_snippet\":\"...\",\"reason\":\"...\"}}]}}"
                        );
                        let retry_msgs = vec![
                            Message::text(Role::System, FROZEN_REVIEW_SYSTEM_PROMPT),
                            Message::text(Role::User, repair_user),
                        ];
                        let retry_est = estimate_review_request_tokens(&retry_msgs, &[])
                            .saturating_add(gateway_overhead);
                        if retry_est <= call_cap {
                            let (rtx, _) = mpsc::channel::<StreamEvent>(1);
                            if let Ok(r_reply) = provider.stream_chat(&retry_msgs, &[], rtx).await {
                                let ru = r_reply.usage.unwrap_or(Usage {
                                    input_tokens: retry_est,
                                    output_tokens: 0,
                                    cache_read_tokens: 0,
                                    cache_write_tokens: 0,
                                });
                                call_usages.push(("correction_retry", ru));
                                in_tok = in_tok.saturating_add(ru.input_tokens);
                                out_tok = out_tok.saturating_add(ru.output_tokens);
                                cache_read = cache_read.saturating_add(ru.cache_read_tokens);
                                cache_write = cache_write.saturating_add(ru.cache_write_tokens);
                                let _ = store.record_review_usage_full(
                                    session_id,
                                    &model_name,
                                    ru,
                                );
                                if let Some(r_json) = extract_json_object(&r_reply.text) {
                                    if let Ok(r_plan) =
                                        serde_json::from_str::<ReviewPlanResponse>(r_json)
                                    {
                                        for r_act in r_plan.actions {
                                            if let ReviewAction::PatchSkill {
                                                old_snippet: Some(ro),
                                                new_snippet: Some(rn),
                                                ..
                                            } = r_act
                                            {
                                                let ro_t = ro.trim();
                                                let rn_t = redact_secrets(rn.trim());
                                                if !ro_t.is_empty() {
                                                    if let Some(cand) = replace_snippet_in_place(
                                                        &old_body, ro_t, &rn_t,
                                                    ) {
                                                        if cand != old_body {
                                                            let old_l =
                                                                old_body.lines().count().max(1);
                                                            let new_l = cand.lines().count();
                                                            destructive_overwrite =
                                                                new_l * 2 < old_l;
                                                            patched_body = Some(cand);
                                                            repaired = true;
                                                            break;
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if !repaired {
                        force_stage_unanchored_correction = true;
                    }
                }

                let Some(new_body) = patched_body else {
                    continue;
                };
                let new_md_res = if info.is_improvement_skill() {
                    render_skill_markdown_with_origin(
                        &clean_name,
                        &desc,
                        &new_body,
                        ver.as_deref(),
                        &tags,
                        Some(IMPROVEMENT_SKILL_ORIGIN),
                        old_fm
                            .as_ref()
                            .and_then(|f| f.source_session.as_deref())
                            .or(Some(session_id)),
                        Some(&today),
                    )
                } else {
                    render_skill_markdown(&clean_name, &desc, &new_body, ver.as_deref(), &tags)
                };
                let Ok(new_md) = new_md_res else {
                    continue;
                };
                if new_md == old_raw {
                    continue;
                }
                let rel_display = info
                    .path
                    .strip_prefix(cwd)
                    .unwrap_or(&info.path)
                    .display()
                    .to_string();
                let diff = build_unified_diff(&rel_display, &old_raw, &new_md);
                let rsn = short_reason(&reason, "perbaikan dari sesi");

                // v0.5.36 (Direct commit paritas Hermes): seluruh skill (milik pengguna, proyek, maupun
                // `selena-improvement`) ditambal langsung dengan cadangan byte-for-byte di `review_backups`
                // untuk `/review undo`. Hanya kasus gagal-pengaman (destruktif >50% hilang, belum dibaca segar,
                // atau koreksi tanpa `old_snippet` cocok) yang ditahan ke staging.
                let must_stage =
                    destructive_overwrite || !was_freshly_read || force_stage_unanchored_correction;
                if must_stage {
                    let scope_note = if info.shadows_user_store() {
                        " [salinan proyek]"
                    } else {
                        ""
                    };
                    let payload = serde_json::json!({
                        "skill": clean_name,
                        "scope": info.scope,
                        "path": info.path.to_string_lossy(),
                        "new_markdown": new_md,
                        "diff": diff,
                        "reason": rsn,
                        "read_before_write": was_freshly_read,
                        "user_owned": !info.is_improvement_skill(),
                        "unanchored_correction": force_stage_unanchored_correction,
                    })
                    .to_string();
                    let label = if force_stage_unanchored_correction {
                        format!("Tinjau koreksi skill '{clean_name}'{scope_note} tanpa old_snippet persis ({rsn})")
                    } else {
                        format!("Timpa skill '{clean_name}'{scope_note} ({rsn})")
                    };
                    if let Ok(pid) = store.create_review_proposal(
                        session_id,
                        &cwd_str,
                        "overwrite_skill",
                        &clean_name,
                        &label,
                        &payload,
                    ) {
                        staged_ids.push(pid);
                        staged_kinds.push("timpa skill".to_string());
                    }
                } else {
                    // Simpan cadangan isi sebelumnya agar setiap patch langsung dapat diputar balik (`/review undo`).
                    let backup_reason = if info.shadows_user_store() {
                        format!("{rsn} [salinan proyek]")
                    } else {
                        rsn.clone()
                    };
                    let bid = store
                        .record_review_backup_with_existed(
                            session_id,
                            &cwd_str,
                            &clean_name,
                            &info.path.to_string_lossy(),
                            &old_raw,
                            &diff,
                            &backup_reason,
                            true,
                        )
                        .ok();
                    if let Some(id) = bid {
                        backup_ids.push(id);
                    }
                    if std::fs::write(&info.path, &new_md).is_ok() {
                        applied.push(AppliedReviewChange {
                            kind: "patch_skill".to_string(),
                            target: clean_name,
                            reason: rsn,
                            diff: Some(diff),
                            origin: if info.is_improvement_skill() {
                                IMPROVEMENT_SKILL_ORIGIN.to_string()
                            } else {
                                info.scope.to_string()
                            },
                            backup_id: bid,
                            scope: info.scope.to_string(),
                            shadows_user: info.shadows_user_store(),
                        });
                    }
                }
            }
            ReviewAction::AddSkillReference {
                skill,
                ref_path,
                content,
                reason,
            } => {
                let Ok(clean_name) = sanitize_skill_name(&skill) else {
                    continue;
                };
                let Ok(norm_ref) = validate_safe_ref_path(&ref_path) else {
                    continue;
                };
                let safe_content = format!("{}\n", redact_secrets(content.trim()));
                if safe_content.trim().is_empty() || safe_content.len() > MAX_REF_FILE_BYTES {
                    continue;
                }
                let Some(info) = scan_skills_with_warnings(cwd)
                    .skills
                    .into_iter()
                    .find(|s| s.name == clean_name)
                else {
                    continue;
                };
                let target = info.dir.join(&norm_ref);
                let existed_before = target.exists();
                let old_ref = if existed_before {
                    std::fs::read_to_string(&target).unwrap_or_default()
                } else {
                    String::new()
                };
                if existed_before && old_ref == safe_content {
                    continue;
                }
                let rsn = short_reason(&reason, "perbarui file referensi");
                let backup_reason = if info.shadows_user_store() {
                    format!("{rsn} [salinan proyek]")
                } else {
                    rsn.clone()
                };
                let diff = build_unified_diff(&norm_ref, &old_ref, &safe_content);
                if let Some(parent) = target.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let bid = store
                    .record_review_backup_with_existed(
                        session_id,
                        &cwd_str,
                        &format!("{clean_name}/{norm_ref}"),
                        &target.to_string_lossy(),
                        &old_ref,
                        &diff,
                        &backup_reason,
                        existed_before,
                    )
                    .ok();
                if let Some(id) = bid {
                    backup_ids.push(id);
                }
                if std::fs::write(&target, &safe_content).is_ok() {
                    applied.push(AppliedReviewChange {
                        kind: "add_skill_reference".to_string(),
                        target: format!("{clean_name}/{norm_ref}"),
                        reason: rsn,
                        diff: Some(diff),
                        origin: if info.is_improvement_skill() {
                            IMPROVEMENT_SKILL_ORIGIN.to_string()
                        } else {
                            info.scope.to_string()
                        },
                        backup_id: bid,
                        scope: info.scope.to_string(),
                        shadows_user: info.shadows_user_store(),
                    });
                }
            }
            ReviewAction::AddMemory {
                category: _,
                scope: _,
                content,
                reason,
            } => {
                let safe_content = redact_secrets(content.trim());
                if safe_content.is_empty() || safe_content.chars().count() > 320 {
                    continue;
                }
                let mem_dir = crate::user_memory::user_memory_dir();
                let existing = crate::user_memory::load_entries_from(
                    &mem_dir,
                    crate::user_memory::MemoryStoreKind::Memory,
                );
                if existing
                    .iter()
                    .any(|m| m.eq_ignore_ascii_case(&safe_content))
                {
                    continue;
                }
                if let Ok((idx, _)) = crate::user_memory::add_entry_in(
                    &mem_dir,
                    crate::user_memory::MemoryStoreKind::Memory,
                    &safe_content,
                    cfg.memory.max_memory_chars,
                ) {
                    applied.push(AppliedReviewChange {
                        kind: "add_memory".to_string(),
                        target: format!("M#{idx}"),
                        reason: short_reason(&reason, &safe_content),
                        diff: None,
                        origin: IMPROVEMENT_SKILL_ORIGIN.to_string(),
                        backup_id: None,
                        scope: "memory".to_string(),
                        shadows_user: false,
                    });
                }
            }
            ReviewAction::DeleteMemory { memory_id, reason } => {
                let Ok(Some(mem)) = store.get_memory(memory_id) else {
                    continue;
                };
                let rsn = short_reason(&reason, "catatan memory usang");
                let payload = serde_json::json!({
                    "memory_id": mem.id,
                    "scope": mem.scope,
                    "category": mem.category,
                    "old_content": mem.content,
                    "reason": rsn,
                })
                .to_string();
                if let Ok(pid) = store.create_review_proposal(
                    session_id,
                    &cwd_str,
                    "delete_memory",
                    &mem.id.to_string(),
                    &format!("Hapus memory #{} ({rsn})", mem.id),
                    &payload,
                ) {
                    staged_ids.push(pid);
                    staged_kinds.push("hapus memory".to_string());
                }
            }
            ReviewAction::OverwriteMemory {
                memory_id,
                category,
                new_content,
                reason,
            } => {
                let Ok(Some(mem)) = store.get_memory(memory_id) else {
                    continue;
                };
                let safe_new = redact_secrets(new_content.trim());
                if safe_new.is_empty() || safe_new == mem.content {
                    continue;
                }
                let rsn = short_reason(&reason, "perbarui isi memory");
                let payload = serde_json::json!({
                    "memory_id": mem.id,
                    "old_category": mem.category,
                    "new_category": category.as_deref().map(normalize_memory_category).unwrap_or(&mem.category),
                    "old_content": mem.content,
                    "new_content": safe_new,
                    "reason": rsn,
                })
                .to_string();
                if let Ok(pid) = store.create_review_proposal(
                    session_id,
                    &cwd_str,
                    "overwrite_memory",
                    &mem.id.to_string(),
                    &format!("Timpa memory #{} ({rsn})", mem.id),
                    &payload,
                ) {
                    staged_ids.push(pid);
                    staged_kinds.push("timpa memory".to_string());
                }
            }
            ReviewAction::DeleteSkill { skill, reason } => {
                let Ok(clean_name) = sanitize_skill_name(&skill) else {
                    continue;
                };
                let Some(info) = scan_skills_with_warnings(cwd)
                    .skills
                    .into_iter()
                    .find(|s| s.name == clean_name)
                else {
                    continue;
                };
                let rsn = short_reason(&reason, "skill sudah tidak relevan");
                let payload = serde_json::json!({
                    "skill": clean_name,
                    "scope": info.scope,
                    "path": info.path.to_string_lossy(),
                    "reason": rsn,
                })
                .to_string();
                if let Ok(pid) = store.create_review_proposal(
                    session_id,
                    &cwd_str,
                    "delete_skill",
                    &clean_name,
                    &format!("Hapus skill '{clean_name}' ({rsn})"),
                    &payload,
                ) {
                    staged_ids.push(pid);
                    staged_kinds.push("hapus skill".to_string());
                }
            }
            ReviewAction::OverwriteSkill {
                skill,
                body,
                reason,
            } => {
                let Ok(clean_name) = sanitize_skill_name(&skill) else {
                    continue;
                };
                let Some(info) = scan_skills_with_warnings(cwd)
                    .skills
                    .into_iter()
                    .find(|s| s.name == clean_name)
                else {
                    continue;
                };
                let old_raw = std::fs::read_to_string(&info.path).unwrap_or_default();
                let old_fm = parse_skill_frontmatter(&old_raw).ok();
                let desc = old_fm
                    .as_ref()
                    .map(|f| f.description.clone())
                    .unwrap_or_else(|| info.summary.clone());
                let ver = old_fm.as_ref().and_then(|f| f.version.clone());
                let tags = old_fm.as_ref().map(|f| f.tags.clone()).unwrap_or_default();
                let safe_body = redact_secrets(body.trim());
                if safe_body.is_empty() {
                    continue;
                }
                let Ok(new_md) =
                    render_skill_markdown(&clean_name, &desc, &safe_body, ver.as_deref(), &tags)
                else {
                    continue;
                };
                if new_md == old_raw {
                    continue;
                }
                let rel_display = info
                    .path
                    .strip_prefix(cwd)
                    .unwrap_or(&info.path)
                    .display()
                    .to_string();
                let diff = build_unified_diff(&rel_display, &old_raw, &new_md);
                let rsn = short_reason(&reason, "tulis ulang isi skill");
                let scope_note = if info.scope == "project" {
                    " [salinan proyek]"
                } else {
                    ""
                };
                let payload = serde_json::json!({
                    "skill": clean_name,
                    "scope": info.scope,
                    "path": info.path.to_string_lossy(),
                    "new_markdown": new_md,
                    "diff": diff,
                    "reason": rsn,
                })
                .to_string();
                if let Ok(pid) = store.create_review_proposal(
                    session_id,
                    &cwd_str,
                    "overwrite_skill",
                    &clean_name,
                    &format!("Timpa skill '{clean_name}'{scope_note} ({rsn})"),
                    &payload,
                ) {
                    staged_ids.push(pid);
                    staged_kinds.push("timpa skill".to_string());
                }
            }
        }
    }
    }

    let report_message = format_review_report(&applied, &staged_ids, &staged_kinds);
    let no_change_reason = if report_message.is_none() {
        Some(extract_no_change_reason(
            &last_reply_text,
            parsed_json_reason.as_deref(),
            messages,
            budget_stop_reason,
        ))
    } else {
        None
    };
    let event_calls = call_usages.len().max(1);
    let max_call_input_tokens = call_usages
        .iter()
        .map(|(_, u)| u.input_tokens)
        .max()
        .unwrap_or(in_tok);
    let mut run_id: Option<i64> = None;
    for (idx, (call_kind, cu)) in call_usages.iter().enumerate() {
        let call_index = idx + 1;
        let is_last = call_index == event_calls;
        let row_report = if is_last {
            report_message.as_deref().unwrap_or("")
        } else {
            ""
        };
        let row_reason = if is_last {
            no_change_reason.as_deref().unwrap_or("")
        } else {
            ""
        };
        let row_delivered = if is_last { mark_delivered } else { true };
        if let Ok(id) = store.record_review_call_with_reason(
            session_id,
            &cwd_str,
            &model_name,
            row_report,
            row_delivered,
            cu.input_tokens,
            cu.output_tokens,
            cu.cache_read_tokens,
            cu.cache_write_tokens,
            covered_msg_count,
            &event_id,
            call_index,
            event_calls,
            call_kind,
            row_reason,
        ) {
            if is_last {
                run_id = Some(id);
            }
        }
    }
    // Sinyal tertunda pada sesi ini sudah resmi ditindaklanjuti oleh review tuntas.
    let _ = store.clear_pending_review_signal(session_id);

    if report_message.is_none() {
        return Ok(None);
    }

    Ok(Some(BgReviewOutcome {
        applied,
        staged_ids,
        report_message,
        no_change_reason,
        input_tokens: in_tok,
        output_tokens: out_tok,
        cache_read_tokens: cache_read,
        cache_write_tokens: cache_write,
        calls_count: event_calls,
        max_call_input_tokens,
        model: model_name,
        run_id,
        backup_ids,
    }))
}

fn format_review_report(
    applied: &[AppliedReviewChange],
    staged_ids: &[i64],
    staged_kinds: &[String],
) -> Option<String> {
    if applied.is_empty() && staged_ids.is_empty() {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    let mut push_unique = |item: String| {
        if !parts.contains(&item) {
            parts.push(item);
        }
    };
    for ch in applied {
        let shadow_suffix = if ch.shadows_user {
            " (salinan proyek)"
        } else {
            ""
        };
        match ch.kind.as_str() {
            "create_skill" => {
                push_unique(format!("Skill '{}' created{shadow_suffix}", ch.target));
            }
            "patch_skill" => {
                push_unique(format!("Skill '{}' patched{shadow_suffix}", ch.target));
            }
            "add_skill_reference" => {
                if let Some((sname, ref_path)) = ch.target.split_once('/') {
                    push_unique(format!(
                        "Skill '{sname}' patched ({ref_path}){shadow_suffix}"
                    ));
                } else {
                    push_unique(format!("Skill '{}' patched{shadow_suffix}", ch.target));
                }
            }
            "add_memory" => {
                push_unique("Memory updated".to_string());
            }
            "update_profile" => {
                push_unique("User profile updated".to_string());
            }
            _ => {
                push_unique(format!("{} ({})", ch.target, ch.reason));
            }
        }
    }
    if !staged_ids.is_empty() {
        let label = if staged_ids.len() == 1 {
            format!(
                "1 usulan {} menunggu persetujuanmu — /review pending",
                staged_kinds
                    .first()
                    .map(|s| s.as_str())
                    .unwrap_or("perubahan")
            )
        } else {
            format!(
                "{} usulan menunggu persetujuanmu — /review pending",
                staged_ids.len()
            )
        };
        push_unique(label);
    }
    Some(format!("💾 Selena improvement: {}", parts.join(" · ")))
}

/// Putar balik satu penulisan langsung karya Selena improvement berdasarkan `backup_id`
/// (atau cadangan terbaru yang belum diputar balik bila `backup_id == None`).
/// - Bila `file_existed_before == true`: mengembalikan isi berkas sebelumnya byte-for-byte.
/// - Bila `file_existed_before == false`: menghapus berkas baru (beserta folder kosongnya) sehingga
///   keadaan disk kembali persis seperti sebelum penciptaan (v0.5.36).
pub fn rollback_direct_review_patch(store: &Store, backup_id: Option<i64>) -> Result<String> {
    let backup = match backup_id {
        Some(id) => store
            .get_review_backup(id)?
            .ok_or_else(|| anyhow!("cadangan patch #{id} tidak ditemukan"))?,
        None => store
            .list_review_backups(20)?
            .into_iter()
            .find(|b| !b.rolled_back)
            .ok_or_else(|| anyhow!("belum ada patch langsung Selena improvement yang dapat diputar balik"))?,
    };
    if backup.rolled_back {
        anyhow::bail!("cadangan patch #{} sudah pernah diputar balik sebelumnya", backup.id);
    }
    let path = PathBuf::from(&backup.file_path);
    let action_desc = if backup.file_existed_before {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, &backup.previous_content)
            .with_context(|| format!("gagal memulihkan {}", path.display()))?;
        format!(
            "Patch #{} pada skill '{}' berhasil diputar balik ke isi sebelumnya ({}).",
            backup.id,
            backup.skill_name,
            path.display()
        )
    } else {
        if path.exists() {
            std::fs::remove_file(&path)
                .with_context(|| format!("gagal menghapus berkas baru {}", path.display()))?;
        }
        // Bersihkan folder daun yang kosong (mis. folder skill baru atau references/) tanpa menyentuh root `skills/`.
        if let Some(parent) = path.parent() {
            let is_skills_root = parent
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n == "skills" || n == crate::skills::IMPROVEMENT_SKILLS_SUBDIR)
                .unwrap_or(false);
            if !is_skills_root {
                let _ = std::fs::remove_dir(parent);
            }
        }
        format!(
            "Penciptaan #{} pada skill '{}' berhasil diputar balik — berkas baru dihapus ({}).",
            backup.id,
            backup.skill_name,
            path.display()
        )
    };
    store.mark_review_backup_rolled_back(backup.id)?;
    Ok(action_desc)
}

/// Terapkan 1 proposal staging yang disetujui pengguna (`/review approve <id>`).
pub fn apply_staged_proposal(store: &Store, cwd: &Path, proposal_id: i64) -> Result<String> {
    let prop = store
        .get_review_proposal(proposal_id)?
        .ok_or_else(|| anyhow!("proposal #{proposal_id} tidak ditemukan"))?;
    if prop.status != "pending" {
        anyhow::bail!(
            "proposal #{proposal_id} sudah diproses (status: {})",
            prop.status
        );
    }
    let payload: serde_json::Value =
        serde_json::from_str(&prop.payload_json).unwrap_or_else(|_| serde_json::json!({}));

    let result_msg = match prop.kind.as_str() {
        "delete_memory" => {
            let mid = payload
                .get("memory_id")
                .and_then(|v| v.as_i64())
                .or_else(|| prop.target.parse::<i64>().ok())
                .ok_or_else(|| anyhow!("memory_id tidak valid pada proposal #{proposal_id}"))?;
            let removed = store.remove_memory(mid)?;
            if removed {
                format!("Proposal #{proposal_id} disetujui: memory #{mid} berhasil dihapus.")
            } else {
                format!("Proposal #{proposal_id} ditandai disetujui (memory #{mid} sudah tidak ada).")
            }
        }
        "overwrite_memory" => {
            let mid = payload
                .get("memory_id")
                .and_then(|v| v.as_i64())
                .or_else(|| prop.target.parse::<i64>().ok())
                .ok_or_else(|| anyhow!("memory_id tidak valid pada proposal #{proposal_id}"))?;
            let new_content = payload
                .get("new_content")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("new_content hilang pada proposal #{proposal_id}"))?;
            let new_cat = payload.get("new_category").and_then(|v| v.as_str());
            let updated = store.update_memory(mid, new_cat, new_content)?;
            if updated {
                format!("Proposal #{proposal_id} disetujui: memory #{mid} berhasil diperbarui.")
            } else {
                format!("Proposal #{proposal_id} ditandai disetujui (memory #{mid} sudah tidak ada).")
            }
        }
        "delete_skill" => {
            let sname = payload
                .get("skill")
                .and_then(|v| v.as_str())
                .unwrap_or(&prop.target);
            let removed = remove_skill(cwd, sname)?;
            if removed {
                format!("Proposal #{proposal_id} disetujui: skill '{sname}' dihapus.")
            } else {
                format!("Proposal #{proposal_id} ditandai disetujui (skill proyek '{sname}' tidak ditemukan).")
            }
        }
        "overwrite_skill" => {
            let sname = payload
                .get("skill")
                .and_then(|v| v.as_str())
                .unwrap_or(&prop.target);
            if let (Some(ref_path), Some(new_content)) = (
                payload.get("ref_path").and_then(|v| v.as_str()),
                payload.get("new_content").and_then(|v| v.as_str()),
            ) {
                let norm_ref = validate_safe_ref_path(ref_path)?;
                let clean = sanitize_skill_name(sname)?;
                let skill_dir = scan_skills_with_warnings(cwd)
                    .skills
                    .into_iter()
                    .find(|s| s.name == clean)
                    .map(|s| s.dir)
                    .ok_or_else(|| anyhow!("skill '{clean}' tidak ditemukan"))?;
                let target = skill_dir.join(&norm_ref);
                let existed_before = target.exists();
                let old_ref = if existed_before {
                    std::fs::read_to_string(&target).unwrap_or_default()
                } else {
                    String::new()
                };
                let safe_new = redact_secrets(new_content);
                let diff = build_unified_diff(&norm_ref, &old_ref, &safe_new);
                let _ = store.record_review_backup_with_existed(
                    &prop.session_id,
                    &prop.cwd,
                    &format!("{clean}/{norm_ref}"),
                    &target.to_string_lossy(),
                    &old_ref,
                    &diff,
                    &format!("approve proposal #{proposal_id}"),
                    existed_before,
                );
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&target, safe_new)
                    .with_context(|| format!("gagal menulis {}", target.display()))?;
                format!(
                    "Proposal #{proposal_id} disetujui: referensi '{norm_ref}' pada skill '{clean}' diperbarui."
                )
            } else if let Some(new_md) = payload.get("new_markdown").and_then(|v| v.as_str()) {
                let clean = sanitize_skill_name(sname)?;
                let target = scan_skills_with_warnings(cwd)
                    .skills
                    .into_iter()
                    .find(|s| s.name == clean)
                    .map(|s| s.path)
                    .unwrap_or_else(|| {
                        skill_file_path_for(cwd, &clean, None)
                            .unwrap_or_else(|_| cwd.join(".selencode/skills").join(&clean).join("SKILL.md"))
                    });
                let existed_before = target.exists();
                let old_raw = if existed_before {
                    std::fs::read_to_string(&target).unwrap_or_default()
                } else {
                    String::new()
                };
                let safe_new = redact_secrets(new_md);
                let diff = build_unified_diff(&target.display().to_string(), &old_raw, &safe_new);
                let _ = store.record_review_backup_with_existed(
                    &prop.session_id,
                    &prop.cwd,
                    &clean,
                    &target.to_string_lossy(),
                    &old_raw,
                    &diff,
                    &format!("approve proposal #{proposal_id}"),
                    existed_before,
                );
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&target, safe_new)
                    .with_context(|| format!("gagal menulis {}", target.display()))?;
                format!("Proposal #{proposal_id} disetujui: skill '{clean}' berhasil diperbarui.")
            } else {
                anyhow::bail!("payload overwrite_skill tidak lengkap pada proposal #{proposal_id}");
            }
        }
        other => anyhow::bail!("jenis proposal tidak dikenal: '{other}'"),
    };

    store.resolve_review_proposal(proposal_id, "approved")?;
    Ok(result_msg)
}

/// Tolak/buang 1 proposal staging tanpa menyentuh memory/skill (`status = 'discarded'`).
pub fn discard_staged_proposal(store: &Store, proposal_id: i64) -> Result<String> {
    let prop = store
        .get_review_proposal(proposal_id)?
        .ok_or_else(|| anyhow!("proposal #{proposal_id} tidak ditemukan"))?;
    if prop.status != "pending" {
        anyhow::bail!(
            "proposal #{proposal_id} sudah diproses (status: {})",
            prop.status
        );
    }
    store.resolve_review_proposal(proposal_id, "discarded")?;
    Ok(format!(
        "Proposal #{proposal_id} ({} `{}`) dibuang — data asli tetap utuh.",
        prop.kind, prop.target
    ))
}

/// Format satu proposal menjadi baris ringkas yang mudah dibaca di CLI/TUI/Telegram.
pub fn format_proposal_detail(prop: &ReviewProposal) -> String {
    let payload: serde_json::Value =
        serde_json::from_str(&prop.payload_json).unwrap_or_else(|_| serde_json::json!({}));
    let mut out = format!(
        "#{} [{}] target `{}` — {}",
        prop.id, prop.kind, prop.target, prop.summary
    );
    if let Some(old_c) = payload.get("old_content").and_then(|v| v.as_str()) {
        let short: String = old_c.chars().take(120).collect();
        out.push_str(&format!("\n  lama: {short}"));
    }
    if let Some(new_c) = payload.get("new_content").and_then(|v| v.as_str()) {
        let short: String = new_c.chars().take(120).collect();
        out.push_str(&format!("\n  baru: {short}"));
    }
    if let Some(diff) = payload.get("diff").and_then(|v| v.as_str()) {
        let snippet: String = diff.lines().take(8).collect::<Vec<_>>().join("\n  ");
        out.push_str(&format!("\n  {snippet}"));
    }
    out
}
