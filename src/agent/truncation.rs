//! Pemulihan pemotongan batas output (`finish_reason == "length"` / `max_tokens`) di dalam giliran
//! yang sama untuk SelenCode (v0.5.71).
//!
//! Adaptasi langsung ke Rust dari modul Hermes Agent:
//! - `agent/turn_truncation.py`: retry tool-call terpotong dengan kenaikan otomatis `max_tokens`
//!   (`boosted_output_cap`), kelanjutan teks bertanda hingga maks 4x (`_length_continuation_fragment`
//!   + `_length_continuation_nudge`) lalu collapse dengan deduplikasi sambungan, serta penjaga
//!   luapan konteks (`_MIN_CONTINUATION_HEADROOM = 512`) dan kehabisan anggaran reasoning.
//! - `agent/turn_tool_validation.py`: deteksi argumen tool terpotong termasuk saat router
//!   menyamarkan `finish_reason: "length"` menjadi `"tool_calls"`.
//! - `agent/repetition_guard.py`: deteksi keluaran didominasi pengulangan (`is_repetition_dominated`
//!   & `is_runaway_repetition`) agar pemulihan tidak berubah menjadi putaran bodong.
//! - `agent/turn_retry_state.py`: pembukuan state pemulihan per giliran (`TurnTruncationState`).

use crate::providers::{AssistantReply, Message, Role};
use std::collections::{HashMap, HashSet};

/// Batas maksimum percobaan pemulihan tool call terpotong berturut-turut tanpa kemajuan berkas
/// (selaras dengan batas `4` di Hermes `agent/turn_truncation.py::_retry_truncated_tool_call`).
pub const MAX_TRUNCATED_TOOL_CALL_RETRIES: usize = 4;

/// Batas maksimum kelanjutan teks terpotong per giliran
/// (selaras dengan batas `4` di Hermes `agent/turn_truncation.py::_continue_text`).
pub const MAX_TEXT_CONTINUATION_RETRIES: usize = 4;

/// Ruang sisa minimal jendela konteks (token) agar kelanjutan teks masih aman dicoba
/// (selaras dengan `_MIN_CONTINUATION_HEADROOM = 512` di Hermes `agent/turn_truncation.py`).
pub const MIN_CONTINUATION_HEADROOM_TOKENS: usize = 512;

/// Penanda baku pesan nudge kelanjutan sintetis (TIDAK boleh tampil sebagai pesan pengguna
/// di proyeksi Web UI maupun tersimpan permanen di SQLite).
pub const LENGTH_CONTINUATION_NUDGE_PREFIX: &str = "[Selen-Continuation]";

/// Penanda fragmen asisten sementara di memori selama kelanjutan teks berlangsung
/// (diruntuhkan oleh `collapse_continuation_trail` sebelum disimpan ke SQLite).
pub const LENGTH_CONTINUATION_FRAGMENT_PREFIX: &str = "[Selen-Fragment]";

// ---------- Port 1: `agent/repetition_guard.py` ----------

/// Panjang minimal (karakter) sebelum pemeriksaan dominasi pengulangan aktif (Hermes: 400).
pub const REPETITION_MIN_FRAGMENT_CHARS: usize = 400;
const REPEAT_WINDOW_CHARS: usize = 60;
const MIN_REPEAT_COUNT: usize = 5;
const DOMINANCE_RATIO: f64 = 0.5;
const MAX_ANCHOR_SAMPLES: usize = 32;
const MAX_ANCHOR_MATCHES: usize = 8;
const RUNAWAY_DISTINCT_LINE_RATIO: f64 = 0.5;

/// True apabila satu pengulangan verbatim panjang (minimal 5x, mencakup >= 50% fragmen)
/// mendominasi `text` — ciri khas model terjebak repetition loop (adaptasi Hermes
/// `agent/repetition_guard.py::is_repetition_dominated`). Aman (fail-open) untuk teks pendek.
pub fn is_repetition_dominated(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    if n < REPETITION_MIN_FRAGMENT_CHARS {
        return false;
    }
    if line_repetition_dominated(text, n) {
        return true;
    }
    window_count_dominated(&chars) || periodic_run_dominated(&chars)
}

/// Versi lebih ketat: selain `is_repetition_dominated`, untuk keluaran multibaris mensyaratkan
/// proporsi baris unik <= 50% agar tabel/batch sah tidak tersalah-vonis (adaptasi Hermes
/// `is_runaway_repetition`).
pub fn is_runaway_repetition(text: &str) -> bool {
    if !is_repetition_dominated(text) {
        return false;
    }
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.len() < MIN_REPEAT_COUNT {
        return true;
    }
    let distinct: HashSet<&str> = lines.iter().copied().collect();
    (distinct.len() as f64) <= (lines.len() as f64) * RUNAWAY_DISTINCT_LINE_RATIO
}

fn line_repetition_dominated(text: &str, total_chars: usize) -> bool {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        *counts.entry(line).or_insert(0) += 1;
    }
    let threshold = (total_chars as f64) * DOMINANCE_RATIO;
    counts.into_iter().any(|(line, c)| {
        c >= MIN_REPEAT_COUNT && ((c * line.chars().count()) as f64) >= threshold
    })
}

fn window_count_dominated(chars: &[char]) -> bool {
    let n = chars.len();
    if n < REPEAT_WINDOW_CHARS {
        return false;
    }
    let needed = MIN_REPEAT_COUNT.max(
        ((n as f64) * DOMINANCE_RATIO / (REPEAT_WINDOW_CHARS as f64)).ceil() as usize,
    );
    let mut counts: HashMap<&[char], usize> = HashMap::new();
    for i in 0..=(n - REPEAT_WINDOW_CHARS) {
        let win = &chars[i..i + REPEAT_WINDOW_CHARS];
        let c = counts.entry(win).or_insert(0);
        *c += 1;
        if *c >= needed {
            return true;
        }
    }
    false
}

fn periodic_run_dominated(chars: &[char]) -> bool {
    let n = chars.len();
    if n <= REPEAT_WINDOW_CHARS {
        return false;
    }
    let max_start = n - REPEAT_WINDOW_CHARS;
    let sample_step = 1usize.max((max_start + MAX_ANCHOR_SAMPLES - 2) / (MAX_ANCHOR_SAMPLES - 1));
    let mut sample_starts: Vec<usize> = (0..=max_start).step_by(sample_step).collect();
    if sample_starts.last().copied() != Some(max_start) {
        sample_starts.push(max_start);
    }

    let mut rejected: Vec<(usize, usize, usize)> = Vec::new();
    let threshold = (n as f64) * DOMINANCE_RATIO;
    for start in sample_starts {
        let anchor = &chars[start..start + REPEAT_WINDOW_CHARS];
        let mut search_from = start + 1;
        for _ in 0..MAX_ANCHOR_MATCHES {
            let Some(rel_pos) = find_slice(&chars[search_from..], anchor) else {
                break;
            };
            let matched_pos = search_from + rel_pos;
            let period = matched_pos - start;
            search_from = matched_pos + 1;
            if rejected
                .iter()
                .any(|&(lo, hi, p)| lo <= start && start < hi && period % p == 0)
            {
                continue;
            }
            let (left, right) = expand_periodic_run(chars, start, period, REPEAT_WINDOW_CHARS);
            let span = right.saturating_sub(left);
            if span >= MIN_REPEAT_COUNT * period && (span as f64) >= threshold {
                return true;
            }
            rejected.push((left, right, period));
        }
    }
    false
}

fn find_slice(haystack: &[char], needle: &[char]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn expand_periodic_run(
    chars: &[char],
    start: usize,
    period: usize,
    matched: usize,
) -> (usize, usize) {
    let n = chars.len();
    let mut left = start;
    while left > 0 && left - 1 + period < n && chars[left - 1] == chars[left - 1 + period] {
        left -= 1;
    }
    let mut right = start + matched;
    while right + period < n && chars[right] == chars[right + period] {
        right += 1;
    }
    (left, (right + period).min(n))
}

// ---------- Port 2: `agent/turn_tool_validation.py` + `boosted_output_cap` ----------

/// Cek apakah `finish_reason` menandakan generasi terpotong batas output.
pub fn is_length_finish_reason(finish_reason: Option<&str>) -> bool {
    let Some(fr) = finish_reason else {
        return false;
    };
    matches!(
        fr.trim().to_ascii_lowercase().as_str(),
        "length" | "max_tokens" | "max_output_tokens"
    )
}

/// Deteksi tool call yang terpotong di tengah stream — termasuk ketika router menyamarkan
/// `finish_reason: "length"` menjadi `"tool_calls"` (adaptasi Hermes `turn_tool_validation.py:216-222`).
/// Tool call yang terpotong TIDAK BOLEH pernah dieksekusi sebagian.
pub fn detect_truncated_tool_calls(reply: &AssistantReply) -> bool {
    if reply.tool_calls.is_empty() {
        return false;
    }
    if is_length_finish_reason(reply.finish_reason.as_deref()) {
        return true;
    }
    reply.tool_calls.iter().any(|tc| {
        if let Some(raw_val) = tc.args.get("_raw") {
            if let Some(raw_str) = raw_val.as_str() {
                let trimmed = raw_str.trim_end();
                // JSON terpotong tidak diakhiri `}`/`]` atau gagal parse utuh
                if !trimmed.ends_with('}') && !trimmed.ends_with(']') {
                    return true;
                }
            }
            return true;
        }
        false
    })
}

/// Hitung pagu output otomatis untuk percobaan pemulihan ke-`attempt_1based` (1-based):
/// `base * 2^attempt`, tidak pernah di bawah `requested_cap`, maksimum `max(32_768, anchor * 2)`
/// (dibatasi `model_ceiling` atau 65.536 bila tidak diketahui).
/// Adaptasi langsung `boosted_output_cap` di Hermes `agent/turn_truncation.py:394-409`.
pub fn boosted_output_cap(
    base_configured: u32,
    requested_cap: Option<u32>,
    attempt_1based: usize,
    model_ceiling: Option<u32>,
) -> u32 {
    let base = if base_configured > 0 {
        base_configured
    } else {
        requested_cap.unwrap_or(8_192)
    };
    let anchor = requested_cap.unwrap_or(base).max(base);
    if let Some(limit) = model_ceiling {
        if anchor >= limit {
            return anchor;
        }
    }
    let mult = 1u32
        .checked_shl(attempt_1based.min(6) as u32)
        .unwrap_or(64);
    let doubled = base.saturating_mul(mult);
    let soft_ceiling = 32_768u32.max(anchor.saturating_mul(2)).min(65_536);
    let boost = doubled.max(anchor).min(soft_ceiling);
    match model_ceiling {
        Some(limit) => boost.min(limit),
        None => boost,
    }
}

/// Deteksi apakah prompt sudah memenuhi jendela konteks (< 512 token tersisa) sehingga
/// kelanjutan teks tidak boleh dicoba (adaptasi Hermes `_prompt_filled_window`).
pub fn prompt_filled_context_window(
    prompt_tokens: usize,
    context_limit: usize,
) -> Option<(usize, usize)> {
    if prompt_tokens == 0 || context_limit == 0 {
        return None;
    }
    if context_limit.saturating_sub(prompt_tokens) < MIN_CONTINUATION_HEADROOM_TOKENS {
        Some((prompt_tokens, context_limit))
    } else {
        None
    }
}

// ---------- Port 3: `TurnTruncationState` & Escalating Corrective Nudges ----------

/// Pembukuan pemulihan pemotongan per giliran (adaptasi Hermes `TurnRetryState` + `_Trunc`).
#[derive(Debug, Default, Clone)]
pub struct TurnTruncationState {
    /// Jumlah total retry tool-call terpotong di giliran ini.
    pub truncated_tool_call_retries: usize,
    /// Jumlah pemotongan tool-call beruntun TANPA kemajuan penulisan berkas baru
    /// (di-reset ke 0 setiap kali tool pengubah berkas benar-benar sukses).
    pub consecutive_tool_truncations_without_progress: usize,
    /// Jumlah kelanjutan teks terpotong di giliran ini (maks `MAX_TEXT_CONTINUATION_RETRIES = 4`).
    pub text_continuation_retries: usize,
    /// Override efemeral `max_output_tokens` yang dinaikkan otomatis oleh harness di dalam giliran
    /// (tidak pernah menyentuh config permanen pemilik).
    pub ephemeral_max_output_tokens: Option<u32>,
    /// Fragmen teks terpotong yang terkumpul sebelum diruntuhkan jadi 1 pesan utuh.
    pub text_fragments: Vec<String>,
    /// Nudge korektif efemeral (tidak disimpan di SQLite) untuk panggilan ulang tool call berikutnya.
    pub pending_tool_nudge: Option<String>,
    /// Jumlah kenaikan pagu otomatis sepanjang giliran ini (telemetri).
    pub auto_boost_count: usize,
}

impl TurnTruncationState {
    pub fn record_file_progress(&mut self) {
        self.consecutive_tool_truncations_without_progress = 0;
        self.pending_tool_nudge = None;
    }
}

/// Susun instruksi korektif yang MENINGKAT (makin konkret & batas baris makin kecil pada tiap
/// percobaan berikutnya — bukan mengulang teks identik).
pub fn build_escalating_tool_truncation_nudge(
    attempt_1based: usize,
    truncated_tools: &[String],
    boosted_cap: u32,
) -> String {
    let tools_label = if truncated_tools.is_empty() {
        "tool call".to_string()
    } else {
        truncated_tools.join(", ")
    };
    match attempt_1based {
        1 => format!(
            "[Pemulihan Otomatis 1/{MAX_TRUNCATED_TOOL_CALL_RETRIES} — Terpotong Batas Token Keluaran] \
             Panggilan `{tools_label}` terpotong batas output dan DIBATALKAN utuh (0 perubahan diterapkan). \
             Harness menaikkan kapasitas output giliran ini otomatis ke {boosted_cap} token. \
             WAJIB pecah berkas besar menjadi beberapa langkah bertahap: tulis kerangka + bagian awal \
             MAKSIMAL ~400 baris dengan `write_file`, lalu tambahkan bagian berikutnya bertahap memakai \
             `edit_file` (JANGAN ulangi satu `write_file` monolitik utuh)."
        ),
        2 => format!(
            "[Pemulihan Otomatis 2/{MAX_TRUNCATED_TOOL_CALL_RETRIES} — Batas Ketat ≤250 Baris] \
             Panggilan `{tools_label}` kembali terpotong & dibatalkan utuh (pagu output saat ini: {boosted_cap} token). \
             DILARANG menulis seluruh HTML/CSS/JS sekaligus dalam satu panggilan tool. \
             Tulis HANYA kerangka berkas + penanda placeholder (mis. `<!-- SECTION_STYLE -->`, `<!-- SECTION_BODY -->`, `<!-- SECTION_SCRIPT -->`) \
             MAKSIMAL 250 baris (~10 KB) dengan `write_file` sekarang, lalu isi setiap bagian satu per satu dengan `edit_file`."
        ),
        3 => format!(
            "[Pemulihan Otomatis 3/{MAX_TRUNCATED_TOOL_CALL_RETRIES} — Potongan Mikro ≤150 Baris] \
             Panggilan `{tools_label}` masih terlalu besar dan terpotong lagi. \
             WAJIB turunkan ukuran ke potongan MIKRO MAKSIMAL 150 baris (~6 KB) per panggilan tool: \
             langkah ini cukup buat berkas kerangka singkat (<150 baris) berisi struktur dasar + placeholder, \
             baru pada langkah berikutnya tambahkan CSS dan modul JS satu per satu via `edit_file`."
        ),
        _ => format!(
            "[Pemulihan Otomatis {attempt_1based}/{MAX_TRUNCATED_TOOL_CALL_RETRIES} — Kesempatan Terakhir ≤100 Baris] \
             Ini percobaan pemulihan terakhir sebelum giliran dihentikan aman. \
             Kirim SATU panggilan `write_file` (atau `edit_file`) yang sangat ringkas — MAKSIMAL 100 baris — \
             berisi kerangka minimal + komentar placeholder agar ada kemajuan nyata di disk."
        ),
    }
}

/// Pesan nudge sintetis untuk melanjutkan jawaban teks yang terpotong `finish_reason=length`.
pub fn build_text_continuation_nudge(attempt_1based: usize) -> String {
    format!(
        "{LENGTH_CONTINUATION_NUDGE_PREFIX} (lanjutan {attempt_1based}/{MAX_TEXT_CONTINUATION_RETRIES}) \
         Respons teksmu terpotong batas output. Lanjutkan tepat dari kata/baris terakhir tanpa mengulang bagian sebelumnya."
    )
}

/// Apakah teks pesan adalah nudge kelanjutan sintetis (atau fragmen sementara) yang harus
/// disaring dari proyeksi sesi pengguna?
pub fn is_synthetic_continuation_nudge(text: &str) -> bool {
    let t = text.trim_start();
    t.starts_with(LENGTH_CONTINUATION_NUDGE_PREFIX)
        || t.starts_with(LENGTH_CONTINUATION_FRAGMENT_PREFIX)
}

/// Hitung panjang tumpang-tindih (overlap) pada sambungan antara ekor `joined_tail` dan awalan
/// `next_part` agar hasil penggabungan fragmen teks tidak menggandakan kalimat/baris sambungan.
pub fn continuation_overlap_length(joined_tail: &str, next_part: &str) -> usize {
    if joined_tail.is_empty() || next_part.is_empty() {
        return 0;
    }
    let tail_chars: Vec<char> = joined_tail.chars().collect();
    let next_chars: Vec<char> = next_part.chars().collect();
    let max_k = tail_chars.len().min(next_chars.len()).min(256);
    for k in (8..=max_k).rev() {
        if tail_chars[tail_chars.len() - k..] == next_chars[..k] {
            return next_chars[..k].iter().map(|c| c.len_utf8()).sum();
        }
    }
    0
}

/// Gabungkan fragmen-fragmen teks terpotong menjadi satu teks bersih dengan deduplikasi sambungan
/// (adaptasi Hermes `_join_truncated_parts`).
pub fn join_truncated_parts(parts: &[String]) -> String {
    let mut joined = String::new();
    for raw in parts {
        if raw.is_empty() {
            continue;
        }
        let overlap_bytes = continuation_overlap_length(&joined, raw);
        let piece = &raw[overlap_bytes..];
        if piece.is_empty() {
            continue;
        }
        let need_sep = !joined.is_empty()
            && !joined.chars().last().is_some_and(char::is_whitespace)
            && !piece.chars().next().is_some_and(char::is_whitespace);
        if need_sep {
            joined.push('\n');
        }
        joined.push_str(piece);
    }
    joined
}

/// Hapus jejak sementara (pasangan fragmen asisten + nudge sintetis `LENGTH_CONTINUATION_NUDGE_PREFIX`)
/// dari `messages` mulai indeks `turn_start_idx`, lalu kembalikan teks gabungan bersih
/// (adaptasi Hermes `collapse_continuation_trail`).
pub fn collapse_continuation_trail(
    messages: &mut Vec<Message>,
    turn_start_idx: usize,
    parts: &[String],
) -> String {
    let start = turn_start_idx.min(messages.len());
    let mut kept: Vec<Message> = Vec::with_capacity(messages.len());
    let drained: Vec<Message> = messages.drain(..).collect();
    let mut i = 0usize;
    while i < drained.len() {
        if i >= start {
            let cur_txt = drained[i].plain_text();
            // Pasangan (Assistant fragment -> User synthetic continuation nudge): buang keduanya!
            if drained[i].role == Role::Assistant
                && i + 1 < drained.len()
                && drained[i + 1].role == Role::User
                && is_synthetic_continuation_nudge(&drained[i + 1].plain_text())
            {
                i += 2;
                continue;
            }
            if (drained[i].role == Role::User || drained[i].role == Role::Assistant)
                && is_synthetic_continuation_nudge(&cur_txt)
            {
                i += 1;
                continue;
            }
        }
        kept.push(drained[i].clone());
        i += 1;
    }
    *messages = kept;
    join_truncated_parts(parts).trim().to_string()
}

/// Penutupan jujur saat reasoning menghabiskan seluruh pagu output tanpa teks tampak maupun tool call
/// (Hermes `_THINKING_EXHAUSTED`, tanpa menyuruh pemilik mengedit config).
pub fn build_thinking_exhausted_closing_message(
    header: &str,
    finish_reason: Option<&str>,
    edited_files: &[String],
    had_reasoning: bool,
) -> String {
    let fr = finish_reason.unwrap_or("length");
    let applied_line = if edited_files.is_empty() {
        "belum ada perubahan berkas yang diterapkan".to_string()
    } else {
        edited_files.join(", ")
    };
    let cause = if had_reasoning {
        "penalaran internal menghabiskan seluruh pagu `max_output_tokens` tanpa menyisakan teks tampak maupun aksi tool"
    } else {
        "generasi mencapai batas `max_output_tokens` tanpa menghasilkan teks tampak maupun aksi tool"
    };
    format!(
        "{header} Generasi model berhenti aman ({cause}; finish_reason: {fr}).\n\
         - Sudah diterapkan di giliran ini: {applied_line}\n\
         - Belum diterapkan: aksi pada langkah terakhir belum sempat dihasilkan (tidak ada penerapan sebagian)\n\
         - Saran lanjut: turunkan tingkat penalaran (`/think low` atau `/think off`) atau lanjutkan dengan instruksi bertahap."
    )
}

/// Penutupan jujur saat pemotongan didominasi pengulangan (Hermes `_REPETITION_DOMINATED`).
pub fn build_repetition_abort_closing_message(header: &str, edited_files: &[String]) -> String {
    let applied_line = if edited_files.is_empty() {
        "belum ada perubahan berkas yang diterapkan".to_string()
    } else {
        edited_files.join(", ")
    };
    format!(
        "{header} Keluaran model terjebak dalam pengulangan beruntun (repetition loop) hingga menyentuh batas output sehingga kelanjutan dihentikan aman dan fragmen berulang dibuang.\n\
         - Sudah diterapkan di giliran ini: {applied_line}\n\
         - Saran lanjut: kirim ulang instruksi yang lebih spesifik atau ganti model sementara lewat `/model`."
    )
}

/// Penutupan jujur saat prompt sendiri sudah memenuhi jendela konteks (Hermes `_WINDOW_FILLED`).
pub fn build_context_window_filled_closing_message(
    header: &str,
    prompt_tokens: usize,
    context_limit: usize,
    partial_text: &str,
) -> String {
    let notice = format!(
        "{header} Jendela konteks model penuh ({prompt_tokens} dari {context_limit} token dipakai prompt), sehingga kelanjutan respons tidak dicoba agar tidak memperbesar luapan konteks.\n\
         - Saran lanjut: ringkas sesi dengan `/compact` atau mulai sesi baru dengan `/new`."
    );
    let trimmed = partial_text.trim();
    if trimmed.is_empty() {
        notice
    } else {
        format!("{trimmed}\n\n{notice}")
    }
}
