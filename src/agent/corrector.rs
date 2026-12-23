//! Pelacak Verifikasi Deterministik & Loop/Stagnation Detector.
//!
//! Menjaga keandalan eksekusi coding agent tanpa loop refleksi penutup (v0.5.24):
//! 1. `LoopGuard`: mendeteksi pemanggilan tool identik berulang (`>= 3x`) atau
//!    kegagalan berulang tanpa kemajuan (`>= 4` error beruntun), lalu memberi
//!    peringatan agar agent mengganti strategi atau berhenti jujur.
//! 2. `VerificationTracker`: melacak file yang diubah dalam giliran aktif,
//!    file tes yang disentuh, serta hasil perintah verifikasi terakhir untuk
//!    catatan penutup deterministik (0 panggilan model tambahan).

use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant, UNIX_EPOCH};

/// Batas pengulangan panggilan tool dengan argumen persis sama sebelum peringatan loop (tier 1).
pub const MAX_IDENTICAL_CALLS: usize = 3;
/// Batas keras pengulangan `(tool, args, result)` identik berturut-turut sebelum circuit-breaker
/// stagnasi memutus loop (v0.5.64 — mencegah kebocoran 4,63M token seperti 15x `awk` gagal / 10x `update_plan`).
pub const MAX_CONSECUTIVE_IDENTICAL_STAGNATION: usize = 6;
/// Ambang pengingat advisory pengulangan `(tool, canonical_args)` identik berturut-turut
/// (port DeepSeek Harness `packages/guard/repeat-tool-reminder/src/index.ts`: `[3, 5, 8]`).
pub const REPEAT_REMINDER_THRESHOLDS: &[usize] = &[3, 5, 8];
/// Batas ronde LLM beruntun TANPA kemajuan sama sekali (dan bukan penolakan gerbang harness)
/// sebelum rem buntu sungguhan aktif (v0.5.38 — naik dari 4 call-dalam-1-batch menjadi 6 ronde penuh!).
pub const MAX_NO_PROGRESS_ROUNDS: usize = 6;
/// Alias kompatibilitas untuk batas buntu beruntun (`6` ronde/kesalahan model tanpa kemajuan).
pub const MAX_CONSECUTIVE_ERRORS: usize = MAX_NO_PROGRESS_ROUNDS;

/// Deteksi apakah pesan error tool merupakan penolakan oleh GERBANG HARNESS / KEBIJAKAN LINGKUNGAN
/// sendiri (bukan kegagalan penalaran model), sehingga TIDAK PERNAH dihitung ke rem stagnasi
/// (Fase 2 #2 v0.5.38 — bukti produksi sesi `c5c312cc` T06/T10/T12/T14/T25/T28/T30).
pub fn is_harness_gate_denial(output: &str) -> bool {
    let low = output.to_ascii_lowercase();
    low.contains("ditolak: di luar folder project")
        || low.contains("di luar folder project")
        || low.contains("ditolak: symlink")
        || low.contains("ditolak: keluar dari direktori")
        || low.contains("ditolak: arsip spillover/pruned milik sesi lain")
        || low.contains("ditolak: termasuk file rahasia")
        || low.contains("ditolak: file rahasia")
        || low.contains("ditolak: jangan mengedit isi node_modules")
        || low.contains("ditolak: jangan memodifikasi isi node_modules")
        || low.contains("ditolak demi keamanan")
        || low.contains("ditolak oleh sandbox")
        || low.contains("mode read-only")
        || low.contains("os_isolate=strict")
        || low.contains("ditolak user")
}

/// Kanonisasi nilai JSON (urutkan kunci objek secara alfabetis secara rekursif) agar
/// `{"a":1,"b":2}` dan `{"b":2,"a":1}` menghasilkan fingerprint identik (Tahap 2).
pub fn canonicalize_json(v: &Value) -> Value {
    match v {
        Value::Object(map) => {
            let mut sorted: BTreeMap<&String, Value> = BTreeMap::new();
            for (k, val) in map {
                sorted.insert(k, canonicalize_json(val));
            }
            let mut out = Map::new();
            for (k, val) in sorted {
                out.insert(k.clone(), val);
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(canonicalize_json).collect()),
        other => other.clone(),
    }
}

/// Fingerprint deterministik FNV-1a 64-bit atas nama tool + argumen JSON kanonis.
pub fn canonical_tool_fingerprint(name: &str, args: &Value) -> u64 {
    let canon = canonicalize_json(args).to_string();
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in name.as_bytes().iter().chain(b"::".iter()).chain(canon.as_bytes()) {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn file_signature(cwd: &Path, rel: &str) -> Option<(u128, u64)> {
    let p = crate::security::resolve_in_sandbox(cwd, Path::new(rel)).ok()?;
    let meta = std::fs::metadata(&p).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Some((mtime, meta.len()))
}

#[derive(Debug, Clone)]
struct DedupRecord {
    tool_name: String,
    file_rel: Option<String>,
    file_sig: Option<(u128, u64)>,
    preview: String,
}

fn normalize_rel_path(path: &str) -> String {
    path.trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .to_string()
}

/// TTL negative cache untuk berkas tidak ditemukan pada `read_file`
/// (desain internal SelenCode).
pub const NOT_FOUND_TTL_SECS: u64 = 60;

/// Evaluasi apakah satu batch `ToolCall` dalam giliran assistant yang sama aman dijalankan
/// secara konkuren (desain internal SelenCode).
///
/// Aturan:
/// - Minimal 2 tool call.
/// - Setiap tool harus berupa read-only parallel-safe (`read_file`, `list_files`, `search_text`,
///   `outline`, `retrieve_context`, `fetch_url`, `session_search`) ATAU `write_file` ketika
///   `auto_yes == true` (tanpa dialog persetujuan interaktif yang bertabrakan).
/// - Tidak boleh ada tumpang tindih jalur normalisasi antara writer dengan writer lain maupun
///   writer dengan reader pada berkas yang sama.
pub fn can_run_tool_batch_in_parallel(calls: &[crate::providers::ToolCall], auto_yes: bool) -> bool {
    if calls.len() < 2 {
        return false;
    }
    let mut read_paths: HashSet<String> = HashSet::new();
    let mut write_paths: HashSet<String> = HashSet::new();
    for c in calls {
        match c.name.as_str() {
            "read_file" | "outline" => {
                let p = c
                    .args
                    .get("path")
                    .and_then(|v| v.as_str())
                    .map(normalize_rel_path)
                    .unwrap_or_default();
                if !p.is_empty() {
                    if write_paths.contains(&p) {
                        return false;
                    }
                    read_paths.insert(p);
                }
            }
            "list_files" | "search_text" | "retrieve_context" | "fetch_url" | "session_search" => {
                // Jika ada writer di batch yang sama, hindari list/search berjalan balapan dengan write_file.
                if !write_paths.is_empty() {
                    return false;
                }
            }
            "write_file" if auto_yes => {
                // Jangan gabungkan write_file paralel dengan list/search di batch yang sama agar pembacaan
                // direktori tidak melihat keadaan setengah tertulis.
                if calls.iter().any(|other| {
                    matches!(
                        other.name.as_str(),
                        "list_files" | "search_text" | "retrieve_context"
                    )
                }) {
                    return false;
                }
                let p = c
                    .args
                    .get("path")
                    .and_then(|v| v.as_str())
                    .map(normalize_rel_path)
                    .unwrap_or_default();
                if p.is_empty() || write_paths.contains(&p) || read_paths.contains(&p) {
                    return false;
                }
                write_paths.insert(p);
            }
            _ => return false,
        }
    }
    true
}

/// Cache deduplikasi panggilan tool identik yang SUDAH SUKSES dalam sesi/turn aktif (Tahap 2 + v0.5.20 + v0.5.21):
/// - `read_file`: cek mtime/ukuran file — kalau belum berubah (baik dari `read_file` sebelumnya maupun
///   dari `write_file` / `edit_file` pada baseline penuh milik sesi sendiri, desain internal SelenCode
///   `tools/file_tools_read_tracking.py`: `full_write_baselines`), kembalikan stub hemat token;
///   juga menyertakan negative cache 60 dtk untuk berkas tidak ditemukan (`_check_not_found_cache`).
/// - `edit_file`: pelacak kegagalan patch beruntun per berkas (`_record_patch_failure`).
/// - `run_shell` & `verify_project`: dedup perintah identik yang baru saja sukses sejak edit file terakhir!
#[derive(Debug, Default)]
pub struct ToolDedupCache {
    records: HashMap<u64, DedupRecord>,
    /// Berkas yang isi penuhnya baru saja ditulis (atau di-patch dari baseline penuh) pada generasi
    /// konteks aktif — mencegah agen membaca ulang karya sendiri secara penuh (Masalah 3 v0.5.20).
    /// Dikosongkan saat `clear_file_reads()` sesudah prune/compaction agar bacaan pemulihan tetap bisa jalan.
    written_files: HashMap<String, (u128, u64)>,
    /// Negative cache singkat (TTL 60 dtk) untuk `read_file` pada path yang tidak ada
    /// (desain internal SelenCode).
    not_found_reads: HashMap<String, (Instant, String)>,
    /// Penghitung kegagalan `edit_file` beruntun per berkas untuk eskalasi panduan
    /// (desain internal SelenCode).
    edit_failures: HashMap<String, usize>,
    pub dedup_hits: usize,
}

impl ToolDedupCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Cek apakah panggilan ini bisa di-dedup. Mengembalikan `Some(stub)` bila identik & masih valid.
    pub fn check_hit(&mut self, name: &str, args: &Value, cwd: &Path) -> Option<String> {
        let fp = canonical_tool_fingerprint(name, args);
        if let Some(rec) = self.records.get(&fp).cloned() {
            return match name {
                "read_file" => {
                    let rel = rec.file_rel.as_deref()?;
                    let cur_sig = file_signature(cwd, rel)?;
                    if rec.file_sig == Some(cur_sig) {
                        self.dedup_hits += 1;
                        return Some(format!(
                            "[Dedup: `read_file` '{rel}' tidak berubah sejak pembacaan sebelumnya — gunakan isi sebelumnya tanpa membaca ulang. Cuplikan: {}]",
                            rec.preview
                        ));
                    }
                    // File berubah di disk -> hapus cache lama dan izinkan baca ulang beneran!
                    self.records.remove(&fp);
                    None
                }
                "run_shell" | "verify_project" => {
                    self.dedup_hits += 1;
                    Some(format!(
                        "[Dedup: perintah `{name}` identik baru saja LULUS pada giliran ini tanpa perubahan file baru — tidak dijalankan ulang. Hasil sebelumnya: {}. Verifikasi sudah HIJAU; jika seluruh kriteria tugas sudah terpenuhi, langsung tutup jawaban dengan ringkasan hasil tanpa mengulang verifikasi.]",
                        rec.preview
                    ))
                }
                _ => None,
            };
        }
        // Masalah 3 (v0.5.20 — desain internal SelenCode `tools/file_tools_read_tracking.py`: `full_write_baselines`):
        // Cegah bacaan penuh ulang (`start`/`end` kosong) atas berkas yang baru saja ditulis sendiri di sesi ini
        // dan belum berubah secara eksternal di disk. Bacaan terarah dengan `start`/`end` (mis. melacak baris galat)
        // tetap diizinkan penuh.
        if name == "read_file" && args.get("start").is_none() && args.get("end").is_none() {
            let rel = args.get("path").and_then(|v| v.as_str())?;
            let norm = normalize_rel_path(rel);
            if let Some(&saved_sig) = self.written_files.get(&norm) {
                if let Some(cur_sig) = file_signature(cwd, rel) {
                    if cur_sig == saved_sig {
                        self.dedup_hits += 1;
                        return Some(format!(
                            "[Dedup: berkas '{rel}' baru saja kamu tulis/ubah di sesi ini dan belum berubah di disk — isinya sudah ada di konteks percakapanmu. Langsung gunakan `edit_file` tanpa membaca ulang penuh, kecuali butuh memeriksa rentang baris tertentu (`start`/`end`) karena galat.]"
                        ));
                    }
                }
                // Berubah secara eksternal atau dihapus -> hapus baseline & izinkan baca segar!
                self.written_files.remove(&norm);
            }
        }
        // Negative cache `read_file` untuk path yang baru gagal "tidak ditemukan" (< 60 dtk)
        // dan masih belum muncul di disk (desain internal SelenCode).
        if name == "read_file" {
            if let Some(rel) = args.get("path").and_then(|v| v.as_str()) {
                let norm = normalize_rel_path(rel);
                if let Some((ts, cached_err)) = self.not_found_reads.get(&norm).cloned() {
                    let expired = ts.elapsed() > Duration::from_secs(NOT_FOUND_TTL_SECS);
                    let now_exists = crate::security::resolve_in_sandbox(cwd, Path::new(rel))
                        .map(|p| p.exists())
                        .unwrap_or(false);
                    if expired || now_exists {
                        self.not_found_reads.remove(&norm);
                    } else {
                        self.dedup_hits += 1;
                        return Some(format!(
                            "[Cache Not-Found: '{rel}' belum ada di disk ({cached_err}). Periksa daftar berkas via `list_files` atau buat dulu dengan `write_file`.]"
                        ));
                    }
                }
            }
        }
        None
    }

    /// Catat hasil gagal "berkas tidak ditemukan" pada `read_file` ke negative cache (TTL 60 dtk).
    pub fn record_read_not_found(&mut self, path: &str, err_msg: &str) {
        let low = err_msg.to_ascii_lowercase();
        if !(low.contains("no such file")
            || low.contains("cannot find")
            || low.contains("not found")
            || low.contains("os error 2")
            || low.contains("os error 3"))
        {
            return;
        }
        let norm = normalize_rel_path(path);
        if norm.is_empty() {
            return;
        }
        let short: String = err_msg.chars().take(120).collect();
        self.not_found_reads.insert(norm, (Instant::now(), short));
    }

    /// Tambah penghitung kegagalan `edit_file` beruntun untuk `path` dan kembalikan jumlah barunya
    /// (desain internal SelenCode).
    pub fn record_edit_failure(&mut self, path: &str) -> usize {
        let norm = normalize_rel_path(path);
        if norm.is_empty() {
            return 0;
        }
        let entry = self.edit_failures.entry(norm).or_insert(0);
        *entry += 1;
        *entry
    }

    /// Reset penghitung kegagalan `edit_file` untuk `path` saat edit/tulis berhasil.
    pub fn reset_edit_failures(&mut self, path: &str) {
        let norm = normalize_rel_path(path);
        self.edit_failures.remove(&norm);
    }

    /// Catat berkas yang baru saja ditulis penuh via `write_file` agar tidak dibaca ulang mentah-mentah
    /// selama belum berubah eksternal dan belum ter-prune (Masalah 3 v0.5.20).
    pub fn record_write(&mut self, path: &str, cwd: &Path) {
        let norm = normalize_rel_path(path);
        if norm.is_empty() {
            return;
        }
        self.not_found_reads.remove(&norm);
        self.edit_failures.remove(&norm);
        if let Some(sig) = file_signature(cwd, path) {
            self.written_files.insert(norm, sig);
        }
    }

    /// Perbarui tanda tangan baseline sesudah `edit_file` HANYA jika berkas itu sudah memiliki
    /// baseline penuh (desain internal SelenCode).
    pub fn update_write_baseline_if_known(&mut self, path: &str, cwd: &Path) {
        let norm = normalize_rel_path(path);
        self.not_found_reads.remove(&norm);
        self.edit_failures.remove(&norm);
        if self.written_files.contains_key(&norm) {
            if let Some(sig) = file_signature(cwd, path) {
                self.written_files.insert(norm, sig);
            } else {
                self.written_files.remove(&norm);
            }
        }
    }

    /// Catat panggilan tool yang SUKSES agar panggilan identik berikutnya dapat di-dedup.
    pub fn record_success(&mut self, name: &str, args: &Value, output: &str, cwd: &Path) {
        if !matches!(name, "read_file" | "run_shell" | "verify_project") {
            return;
        }
        if name == "run_shell" && !output.starts_with("exit code: 0") {
            return;
        }
        if name == "verify_project"
            && !output.contains("LULUS")
            && !output.contains("verifikasi proyek otomatis dilewati")
        {
            return;
        }
        let fp = canonical_tool_fingerprint(name, args);
        let (file_rel, file_sig) = if name == "read_file" {
            let rel = args
                .get("path")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let sig = rel.as_deref().and_then(|r| file_signature(cwd, r));
            (rel, sig)
        } else {
            (None, None)
        };
        let preview: String = output
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("")
            .chars()
            .take(100)
            .collect();
        self.records.insert(
            fp,
            DedupRecord {
                tool_name: name.to_string(),
                file_rel,
                file_sig,
                preview,
            },
        );
    }

    /// Invalidasi cache verifikasi/shell & file yang baru diedit agar perubahan baru tetap terverifikasi!
    pub fn invalidate_on_edit(&mut self, edited_path: Option<&str>) {
        self.records.retain(|_, rec| {
            if matches!(rec.tool_name.as_str(), "run_shell" | "verify_project") {
                return false;
            }
            if let (Some(ed), Some(f)) = (edited_path, &rec.file_rel) {
                if normalize_rel_path(ed) == normalize_rel_path(f) {
                    return false;
                }
            }
            true
        });
    }

    /// Bersihkan cache deduplikasi bacaan berkas sesudah proactive prune / compaction
    /// (desain internal SelenCode).
    /// Tanpa reset ini, berkas yang isinya sudah di-prune menjadi stub 1 baris akan dijawab
    /// `"tidak berubah — gunakan isi sebelumnya"` bila model mencoba membacanya kembali!
    pub fn clear_file_reads(&mut self) {
        self.records.retain(|_, rec| rec.tool_name != "read_file");
        self.written_files.clear();
    }
}

/// Hasil evaluasi `LoopGuard` setelah satu pemanggilan tool selesai.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoopWarning {
    None,
    /// Tool yang sama dipanggil berulang kali dengan argumen identik (berjenjang ala `dsh`
    /// `repeat-tool-reminder`: `args_preview = None` untuk pengingat halus tingkat awal,
    /// `Some(preview)` untuk eskalasi rinci pada hitungan `>= 5`).
    RepeatedCall {
        name: String,
        count: usize,
        args_preview: Option<String>,
    },
    /// pola terstruktur `tool_guardrails.py` (v0.5.14 Perbaikan 1 #4): panggilan `(tool, args, result)`
    /// identik berturut-turut sebanyak `>= 3` kali — langkah terbakar tanpa kemajuan.
    ConsecutiveIdenticalResult { name: String, count: usize },
    /// Terlalu banyak error beruntun tanpa ada perubahan kode yang berhasil.
    Stagnation { consecutive_errors: usize },
}

/// Format argumen JSON kanonik (kunci terurut) lalu potong aman di `max_chars` (ala `dsh` `previewArguments`, 500 char).
pub fn preview_canonical_args(args: &Value, max_chars: usize) -> String {
    fn sort_json(v: &Value) -> Value {
        match v {
            Value::Array(arr) => Value::Array(arr.iter().map(sort_json).collect()),
            Value::Object(map) => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                let mut out = serde_json::Map::new();
                for k in keys {
                    if let Some(val) = map.get(k) {
                        out.insert(k.clone(), sort_json(val));
                    }
                }
                Value::Object(out)
            }
            other => other.clone(),
        }
    }
    let canonical = serde_json::to_string(&sort_json(args)).unwrap_or_else(|_| "{}".to_string());
    let total = canonical.chars().count();
    if total <= max_chars || max_chars == 0 {
        canonical
    } else {
        let head: String = canonical.chars().take(max_chars).collect();
        format!("{head}… (+{} char)", total - max_chars)
    }
}

impl LoopWarning {
    pub fn hint_message(&self) -> Option<String> {
        match self {
            Self::None => None,
            Self::RepeatedCall {
                name,
                count,
                args_preview: None,
            } => Some(format!(
                "[Pengingat Pengulangan — {count}×] Kamu mengulang panggilan `{name}` dengan argumen identik ({count} kali). \
                 Analisis hasil sebelumnya terlebih dahulu: bila tugas belum selesai, ubah pendekatan atau argumen alih-alih mengulang panggilan yang sama."
            )),
            Self::RepeatedCall {
                name,
                count,
                args_preview: Some(preview),
            } => Some(format!(
                "[Self-Correction / Deteksi Loop — {count}× beruntun]\n\
                 - tool: {name}\n\
                 - consecutive_calls: {count}\n\
                 - arguments: {preview}\n\
                 Pengulangan identik ini tidak membuat kemajuan. HENTIKAN pemanggilan dengan argumen persis ini; \
                 pilih tindakan/argumen berbeda, atau selesaikan/laporkan kendala jujur bila bukti sudah cukup."
            )),
            Self::ConsecutiveIdenticalResult { name, count } => Some(format!(
                "[PERINGATAN PENGULANGAN IDENTIK — {count}x beruntun] Panggilan `{name}` dengan argumen sama menghasilkan keluaran identik {count} kali berturut-turut. \
                 Kamu sedang berputar dan membakar sisa langkah tanpa kemajuan! Hentikan pengulangan ini, ganti pendekatan, atau langsung terapkan perbaikan sekarang."
            )),
            Self::Stagnation { consecutive_errors } => Some(format!(
                "[Self-Correction / Deteksi Stagnasi] Terjadi {consecutive_errors} kegagalan tool beruntun tanpa kemajuan. \
                 Jangan terus mencoba hal yang sama: baca ulang error secara teliti, periksa asumsi atau file terkait, atau laporkan kendala sebenarnya ke user."
            )),
        }
    }
}

/// Apakah tool ini merupakan poller/penunggu latar yang sah diulang (pengecualian poller terstruktur
/// + `restartCountAfter` ala `dsh` `repeat-tool-reminder`: suksesnya memutus rantai pengulangan).
pub fn is_polling_tool(tool_name: &str, args: &Value) -> bool {
    match tool_name {
        "watch_job" => {
            let act = args
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("status")
                .to_ascii_lowercase();
            matches!(act.as_str(), "status" | "check" | "list" | "wait" | "poll")
        }
        "bg_status" | "bg_output" | "background_status" | "process_status" => true,
        _ => false,
    }
}

fn fnv1a_hash_str(seed: u64, s: &str) -> u64 {
    let mut hash = seed;
    for b in s.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Deteksi apakah keluaran `run_shell` menunjukkan `exit code: N` dengan `N != 0` (v0.5.64).
/// `run_shell` mengembalikan `is_error = false` meski perintah shell gagal (mis. `exit code: 2` / `127`),
/// sehingga `LoopGuard` wajib menghitungnya sebagai kegagalan ronde agar tidak membiarkan loop 15x+.
pub fn shell_output_has_nonzero_exit(tool_name: &str, output: Option<&str>) -> bool {
    if tool_name != "run_shell" {
        return false;
    }
    let Some(out) = output else {
        return false;
    };
    let Some(first) = out.lines().next() else {
        return false;
    };
    first
        .trim()
        .strip_prefix("exit code:")
        .and_then(|rest| rest.trim().parse::<i32>().ok())
        .map(|code| code != 0)
        .unwrap_or(false)
}

/// Pendeteksi pengulangan panggilan tool & buntu sungguhan (rombak total v0.5.38 — adaptasi
/// DeepSeek Harness `repeat-tool-reminder` + Hermes `conversation_loop.py`):
/// - Pengingat advisory pada pengulangan `(tool, canonical_args)` IDENTIK (`[3, 5, 8]`) — TIDAK PERNAH
///   mengarang klaim "argumen identik" untuk panggilan berargumen berbeda.
/// - Penolakan gerbang harness (`is_harness_gate_denial`) TIDAK PERNAH dihitung sebagai stagnasi model.
/// - Evaluasi stagnasi berbasis RONDE LLM (`begin_round`/`finish_round`): 1 batch paralel gagal dihitung
///   paling banyak 1 ronde, bukan N error; setiap aksi sukses menyela langsung me-reset hitungan buntu ke 0.
/// - Rem keras (`is_stagnated()`) hanya aktif pada buntu sungguhan (`>= MAX_NO_PROGRESS_ROUNDS = 6` ronde
///   berturut-turut dengan nol kemajuan dan hanya kegagalan model).
#[derive(Debug, Default)]
pub struct LoopGuard {
    call_counts: HashMap<u64, usize>,
    identical_fail_counts: HashMap<u64, usize>,
    consecutive_errors: usize,
    no_progress_rounds: usize,
    stagnated: bool,
    /// Sedang berada di dalam 1 ronde LLM (`begin_round()` aktif) — seluruh batch paralel
    /// dinilai sebagai 1 ronde tunggal pada `finish_round()`.
    in_round: bool,
    round_had_success: bool,
    round_had_model_error: bool,
    /// Fingerprint `(tool, args)` terakhir untuk mendeteksi rentetan identik berturut-turut.
    last_call_fp: Option<u64>,
    /// Fingerprint `(tool, args, result)` terakhir.
    last_result_fp: Option<u64>,
    /// Jumlah panggilan `(tool, canonical_args)` identik berturut-turut.
    consecutive_identical_call_streak: usize,
    /// Jumlah panggilan identik berturut-turut dengan hasil yang sama (ambang = 3).
    consecutive_identical_streak: usize,
}

impl LoopGuard {
    pub fn new() -> Self {
        Self::default()
    }

    /// Guard standar v0.5.38 (advisory repeat-tool-reminder `[3, 5, 8]` + rem buntu sungguhan 6 ronde).
    pub fn with_default_guards() -> Self {
        Self::default()
    }

    pub fn is_stagnated(&self) -> bool {
        self.stagnated
    }

    pub fn no_progress_rounds(&self) -> usize {
        self.no_progress_rounds
    }

    /// Tandai awal 1 ronde eksekusi batch tool dari satu respons assistant (batch paralel = 1 ronde).
    pub fn begin_round(&mut self) {
        self.in_round = true;
        self.round_had_success = false;
        self.round_had_model_error = false;
    }

    /// Evaluasi hasil agregat 1 ronde LLM sesudah seluruh tool call dalam batch selesai:
    /// - Bila ada SATU SAJA aksi sukses di ronde ini → kemajuan terbukti, reset `no_progress_rounds = 0` & batalkan stagnasi!
    /// - Bila tidak ada sukses tetapi ada error model non-gerbang → `no_progress_rounds += 1`; hanya vonis
    ///   stagnasi jika mencapai `MAX_NO_PROGRESS_ROUNDS` (6 ronde penuh berturut-turut tanpa kemajuan).
    /// - Bila seluruh error adalah penolakan gerbang harness (`is_harness_gate_denial`) → tidak dihitung stagnasi!
    pub fn finish_round(&mut self) {
        if !self.in_round {
            return;
        }
        self.in_round = false;
        if self.round_had_success {
            // Jangan batalkan circuit-breaker keras bila ronde barusan justru merupakan pengulangan
            // `(tool, args, result)` identik yang sudah menyentuh `MAX_CONSECUTIVE_IDENTICAL_STAGNATION`!
            if self.consecutive_identical_streak < MAX_CONSECUTIVE_IDENTICAL_STAGNATION {
                self.no_progress_rounds = 0;
                self.consecutive_errors = 0;
                self.stagnated = false;
            }
        } else if self.round_had_model_error {
            self.no_progress_rounds += 1;
            self.consecutive_errors = self.no_progress_rounds;
            if self.no_progress_rounds >= MAX_NO_PROGRESS_ROUNDS {
                self.stagnated = true;
            }
        }
        // Catatan: jika hanya penolakan gerbang harness (atau polling), `no_progress_rounds`
        // dan `stagnated` sengaja TIDAK dinaikkan.
    }

    /// Catat satu eksekusi tool (API kompatibel tes).
    pub fn record(&mut self, tool_name: &str, args: &Value, is_error: bool) -> LoopWarning {
        self.record_internal(tool_name, args, None, is_error)
    }

    /// Catat satu eksekusi tool beserta keluarannya (v0.5.38: bebas false-positive batch paralel &
    /// mengecualikan penolakan gerbang harness maupun poller sah).
    pub fn record_with_result(
        &mut self,
        tool_name: &str,
        args: &Value,
        output: &str,
        is_error: bool,
    ) -> LoopWarning {
        self.record_internal(tool_name, args, Some(output), is_error)
    }

    fn record_internal(
        &mut self,
        tool_name: &str,
        args: &Value,
        output: Option<&str>,
        is_error: bool,
    ) -> LoopWarning {
        if is_polling_tool(tool_name, args) {
            if !is_error {
                self.consecutive_errors = 0;
                self.no_progress_rounds = 0;
                self.stagnated = false;
                // `restartCountAfter` ala `dsh` `repeat-tool-reminder`: polling yang sukses
                // mengamati perubahan status sehingga memutus rantai pengulangan sebelumnya.
                self.last_call_fp = None;
                self.last_result_fp = None;
                self.consecutive_identical_call_streak = 0;
                self.consecutive_identical_streak = 0;
                if self.in_round {
                    self.round_had_success = true;
                }
            }
            return LoopWarning::None;
        }

        let effective_error = is_error || shell_output_has_nonzero_exit(tool_name, output);
        let gate_denial = effective_error && output.map(is_harness_gate_denial).unwrap_or(false);
        let fp = canonical_tool_fingerprint(tool_name, args);
        let count = self.call_counts.entry(fp).or_insert(0);
        *count += 1;
        let current_count = *count;

        let same_call_as_prev = self.last_call_fp == Some(fp);
        if same_call_as_prev {
            self.consecutive_identical_call_streak += 1;
        } else {
            self.consecutive_identical_call_streak = 1;
        }

        // Lacak rentetan `(tool, args, result)` identik berturut-turut (ambang standar = 3).
        let mut distinct_mcp_progress = false;
        if let Some(out) = output {
            let trimmed = out.trim();
            let is_dedup_stub = trimmed.starts_with("[Dedup:");
            let res_fp = fnv1a_hash_str(fp, trimmed);
            let same_as_prev = if is_dedup_stub {
                same_call_as_prev
            } else {
                same_call_as_prev && self.last_result_fp == Some(res_fp)
            };
            if same_as_prev {
                self.consecutive_identical_streak += 1;
            } else {
                if !effective_error && tool_name.starts_with("mcp__") && !is_dedup_stub {
                    distinct_mcp_progress = true;
                }
                self.last_call_fp = Some(fp);
                if !is_dedup_stub {
                    self.last_result_fp = Some(res_fp);
                }
                self.consecutive_identical_streak = 1;
            }
        } else {
            self.last_call_fp = Some(fp);
            self.last_result_fp = None;
            self.consecutive_identical_streak = 1;
        }

        let make_repeated = |count: usize| -> LoopWarning {
            let escalated_tier = REPEAT_REMINDER_THRESHOLDS
                .get(1)
                .copied()
                .unwrap_or(5);
            let args_preview = if count >= escalated_tier {
                Some(preview_canonical_args(args, 500))
            } else {
                None
            };
            LoopWarning::RepeatedCall {
                name: tool_name.to_string(),
                count,
                args_preview,
            }
        };

        if gate_denial {
            // Penolakan gerbang harness TIDAK PERNAH dihitung sebagai stagnasi atau error model!
            // Hanya bila model berulang kali mengirim `(tool, canonical_args)` persis identik
            // pada ambang advisory `[3, 5, 8]`, beri pengingat berjenjang non-fatal.
            if REPEAT_REMINDER_THRESHOLDS.contains(&self.consecutive_identical_call_streak) {
                return make_repeated(self.consecutive_identical_call_streak);
            }
            return LoopWarning::None;
        }

        // v0.5.64: Hard circuit-breaker pada pengulangan `(tool, args, result)` identik berturut-turut
        // (>= 6x untuk tool non-polling, baik error seperti `awk exit code: 2` maupun non-error seperti `update_plan` 10x).
        if !distinct_mcp_progress
            && output.is_some()
            && self.consecutive_identical_streak >= MAX_CONSECUTIVE_IDENTICAL_STAGNATION
        {
            self.stagnated = true;
            self.no_progress_rounds = self
                .no_progress_rounds
                .max(self.consecutive_identical_streak);
            self.consecutive_errors = self.no_progress_rounds;
            return LoopWarning::ConsecutiveIdenticalResult {
                name: tool_name.to_string(),
                count: self.consecutive_identical_streak,
            };
        }

        if effective_error {
            let id_fails = self.identical_fail_counts.entry(fp).or_insert(0);
            *id_fails += 1;
            let id_fail_now = *id_fails;

            if self.in_round {
                self.round_had_model_error = true;
                // Di dalam batch paralel satu ronde, JANGAN langsung memvonis stagnasi per call!
                // Hanya beri pengingat advisory bila `(tool, canonical_args)` IDENTIK gagal berulang.
                if output.is_some() && self.consecutive_identical_streak >= MAX_IDENTICAL_CALLS {
                    return LoopWarning::ConsecutiveIdenticalResult {
                        name: tool_name.to_string(),
                        count: self.consecutive_identical_streak,
                    };
                }
                if id_fail_now >= 2 {
                    return make_repeated(id_fail_now);
                }
                return LoopWarning::None;
            }

            // Mode panggilan tunggal (standalone/unit test di luar `begin_round`):
            self.consecutive_errors += 1;
            self.no_progress_rounds = self.consecutive_errors;

            if self.consecutive_errors >= MAX_NO_PROGRESS_ROUNDS {
                self.stagnated = true;
                return LoopWarning::Stagnation {
                    consecutive_errors: self.consecutive_errors,
                };
            }
            if output.is_some() && self.consecutive_identical_streak >= MAX_IDENTICAL_CALLS {
                return LoopWarning::ConsecutiveIdenticalResult {
                    name: tool_name.to_string(),
                    count: self.consecutive_identical_streak,
                };
            }
            // Hanya beri peringatan `RepeatedCall` bila argumen BENAR-BENAR IDENTIK gagal >= 2x!
            if id_fail_now >= 2 {
                return make_repeated(id_fail_now);
            }
        } else {
            // Keberhasilan apa pun (termasuk di sela kegagalan) langsung membatalkan vonis stagnasi!
            self.consecutive_errors = 0;
            self.no_progress_rounds = 0;
            self.stagnated = false;
            if self.in_round {
                self.round_had_success = true;
            }
        }

        if output.is_some() && self.consecutive_identical_streak >= MAX_IDENTICAL_CALLS {
            return LoopWarning::ConsecutiveIdenticalResult {
                name: tool_name.to_string(),
                count: self.consecutive_identical_streak,
            };
        }

        // Pengingat advisory ala DeepSeek Harness `repeat-tool-reminder` untuk `(tool, canonical_args)`
        // yang benar-benar identik (tetap mengecualikan kemajuan batch MCP yang hasilnya berbeda).
        if !distinct_mcp_progress && current_count >= MAX_IDENTICAL_CALLS {
            if !self.in_round || REPEAT_REMINDER_THRESHOLDS.contains(&current_count) {
                return make_repeated(current_count);
            }
        }
        LoopWarning::None
    }
}

/// Apakah jalur berkas berada di dalam direktori dependensi/vendor/artefak build
/// (`node_modules/`, `.pnpm/`, `__pycache__/`, `.venv/`, `vendor/`, `.svelte-kit/output/`)?
/// Dipakai oleh Masalah 2 (v0.5.20) untuk mencegah agen mengorek isi `node_modules/` berulang kali
/// saat memperbaiki galat konfigurasi/typecheck.
pub fn is_vendor_or_dependency_path(path: &str) -> bool {
    let norm = normalize_rel_path(path).to_ascii_lowercase();
    if norm.is_empty() {
        return false;
    }
    if norm.starts_with(".svelte-kit/output/") || norm.contains("/.svelte-kit/output/") {
        return true;
    }
    norm.split('/').any(|seg| {
        matches!(
            seg,
            "node_modules" | ".pnpm" | ".yarn" | "__pycache__" | ".venv" | "venv" | "vendor"
        )
    })
}

/// Deteksi kegagalan perkakas/konfigurasi (mis. `svelte-check`, `tsconfig`, resolusi modul TS/Vite)
/// pada keluaran perintah shell yang gagal, lalu berikan panduan pemulihan ringkas ke berkas config
/// sumber agar agen tidak berputar puluhan langkah di `node_modules/` (Masalah 2 v0.5.20).
pub fn detect_tooling_config_error_hint(cmd: &str, output: &str) -> Option<&'static str> {
    // Masalah 2 (v0.5.33): hanya picu panduan pemulihan bila ada exit code bukan-nol TERCATAT!
    // Jangan pernah memicu pada `exit code: 0` atau saat exit code tidak tercatat (`None`).
    let ec = parse_exit_code(output);
    match ec {
        Some(c) if c != 0 => {}
        _ => return None,
    }
    let clean_out = strip_harness_annotations(output);
    let cmd_low = cmd.to_ascii_lowercase();
    let is_tooling_cmd = cmd_low.contains("check")
        || cmd_low.contains("tsc")
        || cmd_low.contains("build")
        || cmd_low.contains("test")
        || cmd_low.contains("vitest")
        || cmd_low.contains("vite")
        || cmd_low.contains("svelte")
        || cmd_low.contains("lint");
    if !is_tooling_cmd {
        return None;
    }
    let out_low = clean_out.to_ascii_lowercase();
    let has_config_err = out_low.contains("tsconfig")
        || out_low.contains("svelte-check")
        || out_low.contains(".svelte-kit/")
        || out_low.contains("cannot find module")
        || out_low.contains("cannot find name")
        || out_low.contains("failed to resolve")
        || out_low.contains("err_module_not_found")
        || out_low.contains("module not found")
        || out_low.contains("error ts")
        || out_low.contains("ts(")
        || out_low.contains("moduleresolution")
        || out_low.contains("esmoduleinterop");
    if has_config_err {
        Some(
            "[PEMULIHAN PERKAKAS] Galat ini tampak berasal dari konfigurasi/perkakas proyek. \
             Baca galat teratas, periksa & perbaiki berkas konfigurasi sumber (`tsconfig.json`, `package.json`, \
             `svelte.config.*`, `vite.config.*`) atau jalankan perintah sync/prepare proyek (mis. `npx svelte-kit sync`), \
             lalu jalankan ulang verifikasi — JANGAN mengorek isi `node_modules/` atau membaca ulang berkas yang baru kamu tulis.",
        )
    } else {
        None
    }
}

/// Apakah satu sub-perintah shell merupakan perintah setup/scaffold/instalasi paket/utilitas berkas
/// yang TIDAK BOLEH pernah dilacak sebagai perintah verifikasi gerbang (Masalah 1 v0.5.20)?
/// Contoh: `npx sv create . --add vitest tailwindcss`, `npm install -D vitest`, `npm create vite@latest`.
pub fn is_setup_or_scaffold_shell_cmd(cmd: &str) -> bool {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    if ["--version", " -v", "--help", " -h"]
        .iter()
        .any(|suf| lower.ends_with(suf))
    {
        return true;
    }
    let raw_toks = normalize_verify_cmd_tokens(trimmed);
    // Lewati assignment env di awal seperti `CI=true` atau `NODE_ENV=test`
    let toks: Vec<&str> = raw_toks
        .iter()
        .skip_while(|t| t.contains('=') && !t.starts_with('-'))
        .map(String::as_str)
        .collect();
    let Some(&head) = toks.first() else {
        return true;
    };
    let sub = toks.get(1).copied().unwrap_or("");
    // Utilitas shell / filesystem / git / paket non-verifikasi
    if matches!(
        head,
        "cd" | "mkdir"
            | "rm"
            | "cp"
            | "mv"
            | "touch"
            | "chmod"
            | "chown"
            | "ls"
            | "dir"
            | "pwd"
            | "echo"
            | "printf"
            | "cat"
            | "head"
            | "tail"
            | "which"
            | "where"
            | "env"
            | "export"
            | "set"
            | "git"
    ) {
        return true;
    }
    if matches!(head, "curl" | "wget") {
        return !is_local_http_verification_cmd(trimmed);
    }
    if matches!(head, "npm" | "pnpm" | "yarn" | "bun") {
        if matches!(
            sub,
            "create"
                | "init"
                | "install"
                | "i"
                | "add"
                | "ci"
                | "uninstall"
                | "remove"
                | "rm"
                | "update"
                | "up"
                | "pkg"
                | "cache"
                | "config"
                | "login"
                | "whoami"
                | "view"
                | "info"
                | "list"
                | "ls"
        ) {
            return true;
        }
        if matches!(sub, "dlx" | "exec") {
            let pkg = toks
                .iter()
                .skip(2)
                .find(|t| !t.starts_with('-'))
                .copied()
                .unwrap_or("");
            if pkg == "sv" || pkg.starts_with("create-") || pkg == "degit" || pkg == "svelte-add" {
                return true;
            }
        }
    }
    if head == "npx" {
        let pkg = toks
            .iter()
            .skip(1)
            .find(|t| !t.starts_with('-'))
            .copied()
            .unwrap_or("");
        if pkg == "sv"
            || pkg.starts_with("sv@")
            || pkg.starts_with("create-")
            || pkg == "degit"
            || pkg == "svelte-add"
            || pkg == "shadcn"
            || pkg == "shadcn-svelte"
        {
            return true;
        }
        let next_after_pkg = toks
            .iter()
            .skip(1)
            .filter(|t| !t.starts_with('-'))
            .nth(1)
            .copied()
            .unwrap_or("");
        if (pkg == "svelte-kit" && next_after_pkg == "sync")
            || (pkg == "tailwindcss" && next_after_pkg == "init")
            || (pkg == "prisma" && matches!(next_after_pkg, "init" | "generate" | "migrate"))
        {
            return true;
        }
    }
    if head == "cargo"
        && matches!(sub, "new" | "init" | "add" | "remove" | "install" | "fetch" | "update")
    {
        return true;
    }
    if matches!(head, "pip" | "pip3" | "uv" | "poetry")
        && matches!(sub, "install" | "add" | "init" | "venv" | "sync" | "lock" | "list" | "freeze")
    {
        return true;
    }
    false
}

/// Apakah perintah `curl` / `wget` menargetkan server lokal (`127.0.0.1`, `localhost`, `[::1]`,
/// `0.0.0.0`) untuk memverifikasi preview/API proyek lokal (Masalah 7 v0.5.25)?
/// Fetch ke URL eksternal (publik) selalu dikembalikan `false`.
pub fn is_local_http_verification_cmd(part: &str) -> bool {
    let trimmed = part.trim();
    if trimmed.is_empty() {
        return false;
    }
    // Izinkan pipeline seperti `curl -s http://127.0.0.1:4173 | grep -i title` — ambil tahap pertama.
    let stage = trimmed.split('|').next().unwrap_or(trimmed).trim();
    let toks = normalize_verify_cmd_tokens(stage);
    let clean: Vec<String> = toks
        .into_iter()
        .skip_while(|t| t.contains('=') && !t.starts_with('-'))
        .collect();
    if clean.len() < 2 {
        return false;
    }
    if !matches!(clean[0].as_str(), "curl" | "wget") {
        return false;
    }
    let mut saw_local = false;
    let mut saw_external = false;
    let mut skip_flag_arg = false;
    for tok in clean.iter().skip(1) {
        if skip_flag_arg {
            skip_flag_arg = false;
            continue;
        }
        if matches!(
            tok.as_str(),
            "-x" | "--request"
                | "-h"
                | "--header"
                | "-d"
                | "--data"
                | "--data-raw"
                | "--data-binary"
                | "-o"
                | "--output"
                | "-w"
                | "--write-out"
                | "-u"
                | "--user"
                | "-a"
                | "--user-agent"
                | "-m"
                | "--max-time"
                | "--connect-timeout"
                | "-b"
                | "--cookie"
                | "-c"
                | "--cookie-jar"
                | "-e"
                | "--referer"
                | "-t"
                | "--tries"
                | "--timeout"
        ) {
            skip_flag_arg = true;
            continue;
        }
        if tok.starts_with('-') {
            continue;
        }
        let candidate = tok.trim_matches(|c| matches!(c, '"' | '\'' | '(' | ')' | ','));
        if candidate.is_empty() {
            continue;
        }
        let is_url_like = candidate.starts_with("http://")
            || candidate.starts_with("https://")
            || candidate.starts_with("localhost")
            || candidate.starts_with("127.0.0.1")
            || candidate.starts_with("[::1]")
            || candidate.starts_with("0.0.0.0")
            || (candidate.contains('.') && !candidate.starts_with('/'));
        if !is_url_like {
            continue;
        }
        let host_part = candidate
            .strip_prefix("http://")
            .or_else(|| candidate.strip_prefix("https://"))
            .unwrap_or(candidate);
        let host_only = host_part
            .split(['/', '?', '#'])
            .next()
            .unwrap_or("")
            .rsplit('@')
            .next()
            .unwrap_or("");
        let is_local_host = host_only == "localhost"
            || host_only.starts_with("localhost:")
            || host_only == "127.0.0.1"
            || host_only.starts_with("127.0.0.1:")
            || host_only == "[::1]"
            || host_only.starts_with("[::1]:")
            || host_only == "::1"
            || host_only == "0.0.0.0"
            || host_only.starts_with("0.0.0.0:");
        if is_local_host {
            saw_local = true;
        } else {
            saw_external = true;
        }
    }
    saw_local && !saw_external
}

/// Cek apakah keluaran `curl`/`wget` menunjukkan kode HTTP gagal (`4xx`/`5xx`) atau error koneksi
/// meskipun proses keluar dengan exit code 0 (mis. `curl -i` atau `curl -w "%{http_code}"`).
fn local_http_output_indicates_error(output: &str) -> bool {
    let mut non_exit_lines: Vec<&str> = Vec::new();
    for line in output.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with("exit code:") {
            continue;
        }
        non_exit_lines.push(t);
        let up = t.to_ascii_uppercase();
        if up.starts_with("HTTP/1.0 ")
            || up.starts_with("HTTP/1.1 ")
            || up.starts_with("HTTP/2 ")
            || up.starts_with("HTTP/3 ")
        {
            if let Some(code_str) = up.split_whitespace().nth(1) {
                if let Ok(code) = code_str.parse::<u16>() {
                    if code >= 400 {
                        return true;
                    }
                }
            }
        }
        let low = t.to_ascii_lowercase();
        if low.starts_with("curl: (")
            || low.contains("connection refused")
            || low.contains("failed to connect")
            || low.contains("error 404")
            || low.contains("error 500")
            || low.contains("error 502")
            || low.contains("error 503")
        {
            return true;
        }
    }
    // Format `curl -s -o /dev/null -w "%{http_code}" ...` -> satu baris kode status 3 digit.
    if non_exit_lines.len() == 1 && non_exit_lines[0].len() == 3 {
        if let Ok(code) = non_exit_lines[0].parse::<u16>() {
            if code >= 400 || code < 200 {
                return true;
            }
        }
    }
    false
}

fn is_single_verification_shell_cmd(part: &str) -> bool {
    let trimmed = part.trim();
    if trimmed.is_empty() || is_setup_or_scaffold_shell_cmd(trimmed) {
        return false;
    }
    if is_local_http_verification_cmd(trimmed) {
        return true;
    }
    let toks = normalize_verify_cmd_tokens(trimmed);
    let clean_toks: Vec<String> = toks
        .into_iter()
        .skip_while(|t| t.contains('=') && !t.starts_with('-'))
        .collect();
    if clean_toks.is_empty() {
        return false;
    }
    if verify_runner_family(&clean_toks).is_some() {
        return true;
    }
    let head = clean_toks[0].as_str();
    let sub = clean_toks.get(1).map(String::as_str).unwrap_or("");
    let lower = trimmed.to_ascii_lowercase();
    if matches!(
        head,
        "pytest"
            | "vitest"
            | "jest"
            | "playwright"
            | "eslint"
            | "biome"
            | "svelte-check"
            | "tsc"
            | "flake8"
            | "mypy"
            | "pylint"
            | "tox"
            | "nox"
            | "rspec"
            | "phpunit"
            | "bin/test"
    ) || head.ends_with("/bin/test")
    {
        return true;
    }
    if head == "npx"
        && matches!(
            sub,
            "vitest" | "jest" | "playwright" | "eslint" | "biome" | "svelte-check" | "tsc"
        )
    {
        return true;
    }
    if (head == "go" && matches!(sub, "test" | "build" | "vet"))
        || (head == "make" && matches!(sub, "test" | "check"))
        || (head == "ruff" && sub == "check")
        || (head == "mvn" && sub == "test")
        || (head == "gradle" && sub == "test")
        || (head == "dotnet" && sub == "test")
        || (head == "node" && matches!(sub, "--test" | "--check"))
    {
        return true;
    }
    if head == "python" {
        if lower.contains("-m unittest")
            || lower.contains("-m pytest")
            || lower.contains("runtests.py")
            || lower.contains("manage.py test")
        {
            return true;
        }
    }
    // Skrip repro / eksekusi tes langsung (`python repro.py`, `python -c "assert ..."`, `node hitung_total.js`, dll.)
    // v0.5.53: kecualikan probe lingkungan baca-saja (`python3 -c "import pptx"`, `node -e "require(...)"` tanpa
    // `assert`/`test`/`exit`/`unittest`/`pytest`, serta loop `for ... command -v`) agar tidak memicu false-positive
    // `[Status Verifikasi Akhir — BELUM TERVERIFIKASI]`.
    if lower.contains("command -v") || lower.starts_with("for ") {
        return false;
    }
    if matches!(head, "python" | "node") {
        let is_pure_import_probe = (lower.contains(" -c ") || lower.contains(" -e "))
            && (lower.contains("import ") || lower.contains("require("))
            && !lower.contains("assert")
            && !lower.contains("unittest")
            && !lower.contains("pytest")
            && !lower.contains("test")
            && !lower.contains("exit(")
            && !lower.contains("open(")
            && !lower.contains("readfile")
            && !lower.contains("parser")
            && !lower.contains("validate");
        if is_pure_import_probe {
            return false;
        }
        let has_explicit_test_or_check_signal = lower.contains("assert")
            || lower.contains("unittest")
            || lower.contains("pytest")
            || lower.contains("test")
            || lower.contains("py_compile")
            || lower.contains("ruff")
            || lower.contains("mypy")
            || lower.contains("validate");
        let is_git_inspection_wrapper = lower.contains("git")
            && (lower.contains("status") || lower.contains("diff") || lower.contains("log"))
            && !has_explicit_test_or_check_signal;
        if is_git_inspection_wrapper {
            return false;
        }
        let runs_script_or_eval = lower.contains(".py")
            || lower.contains(".js")
            || lower.contains(".mjs")
            || lower.contains(".cjs")
            || lower.contains(".ts")
            || lower.contains(" -c ")
            || lower.contains(" -e ")
            || lower.contains("<<");
        if runs_script_or_eval {
            return true;
        }
    }
    false
}

/// Apakah perintah shell ini merupakan aksi verifikasi (test / build / check / lint / skrip repro)?
/// Dievaluasi per sub-perintah (dipisah `&&` / `;`) dan secara eksplisit mengecualikan perintah
/// setup/scaffold seperti `npx sv create ... --add vitest` atau `npm install -D vitest` (Masalah 1 v0.5.20).
pub fn is_verification_shell_cmd(args: &Value) -> bool {
    let Some(cmd) = args.get("command").and_then(|v| v.as_str()) else {
        return false;
    };
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return false;
    }
    split_compound_shell_commands(trimmed)
        .into_iter()
        .any(is_single_verification_shell_cmd)
}

/// Apakah jalur berkas tampak sebagai berkas tes lintas bahasa (Perbaikan 4 v0.5.15)?
/// Mencakup pola umum: `test_*.py`, `*_test.*`, `*.test.*`, `*.spec.*`, `*_spec.*`,
/// direktori `tests/` / `test/` / `__tests__/` / `spec/`, serta `*Test.java`/`*Tests.cs`, dsb.
pub fn is_test_file_path(path: &str) -> bool {
    let norm = path.trim().replace('\\', "/").to_ascii_lowercase();
    if norm.is_empty() {
        return false;
    }
    let segs: Vec<&str> = norm.split('/').filter(|s| !s.is_empty()).collect();
    if segs.is_empty() {
        return false;
    }
    // Direktori tes umum di jalur induk
    if segs[..segs.len().saturating_sub(1)]
        .iter()
        .any(|d| matches!(*d, "tests" | "test" | "__tests__" | "spec" | "specs"))
    {
        return true;
    }
    let fname = *segs.last().unwrap_or(&"");
    fname.starts_with("test_")
        || fname.contains("_test.")
        || fname.contains(".test.")
        || fname.contains(".spec.")
        || fname.contains("_spec.")
        || fname.ends_with("test.java")
        || fname.ends_with("tests.java")
        || fname.ends_with("test.kt")
        || fname.ends_with("tests.kt")
        || fname.ends_with("test.cs")
        || fname.ends_with("tests.cs")
        || fname == "tests.py"
        || fname == "test.py"
        || fname == "test.js"
        || fname == "tests.js"
}

fn normalize_verify_cmd_tokens(cmd: &str) -> Vec<String> {
    cmd.split_whitespace()
        .map(|tok| {
            let clean = tok.trim_matches(|c| c == '"' || c == '\'');
            let low = clean.to_ascii_lowercase();
            match low.as_str() {
                "python3" | "py" => "python".to_string(),
                "./bin/test" => "bin/test".to_string(),
                _ => low,
            }
        })
        .collect()
}

fn verify_runner_family(tokens: &[String]) -> Option<&'static str> {
    if tokens.is_empty() {
        return None;
    }
    if tokens[0] == "verify_project" {
        return Some("verify_project");
    }
    if tokens[0] == "pytest"
        || (tokens.len() >= 3 && tokens[0] == "python" && tokens[1] == "-m" && tokens[2] == "pytest")
    {
        return Some("pytest");
    }
    if tokens[0] == "bin/test" || tokens.iter().any(|t| t.ends_with("/bin/test")) {
        return Some("bin/test");
    }
    if tokens.len() >= 2 && tokens[0] == "cargo" && matches!(tokens[1].as_str(), "test" | "check" | "clippy" | "build") {
        return Some("cargo");
    }
    if tokens.len() >= 3 && tokens[0] == "python" && tokens[1] == "-m" && tokens[2] == "unittest" {
        return Some("unittest");
    }
    if tokens.len() >= 2 && tokens[0] == "go" && tokens[1] == "test" {
        return Some("go_test");
    }
    if tokens.len() >= 2 && matches!(tokens[0].as_str(), "npm" | "pnpm" | "yarn" | "bun") {
        if tokens.iter().any(|t| t == "test" || t == "vitest") {
            return Some("npm_test");
        }
        if tokens.iter().any(|t| t == "check" || t == "typecheck" || t == "svelte-check") {
            return Some("npm_check");
        }
        if tokens.iter().any(|t| t == "build") {
            return Some("npm_build");
        }
        if tokens.iter().any(|t| t == "lint") {
            return Some("npm_lint");
        }
    }
    if tokens.first().map(String::as_str) == Some("npx") && tokens.len() >= 2 {
        match tokens[1].as_str() {
            "vitest" | "jest" => return Some("npm_test"),
            "svelte-check" | "tsc" => return Some("npm_check"),
            _ => {}
        }
    }
    if tokens[0] == "vitest" || tokens[0] == "jest" {
        return Some("npm_test");
    }
    if tokens[0] == "svelte-check" || tokens[0] == "tsc" {
        return Some("npm_check");
    }
    if tokens.len() >= 2 && tokens[0] == "node" && tokens[1] == "--test" {
        return Some("node_test");
    }
    if tokens.len() >= 2 && matches!(tokens[0].as_str(), "curl" | "wget") {
        let joined = tokens.join(" ");
        if is_local_http_verification_cmd(&joined) {
            return Some("local_http");
        }
    }
    None
}

/// Pecah perintah majemuk `a && b && c` (atau dipisah `;`) menjadi sub-perintah individual.
fn split_compound_shell_commands(cmd: &str) -> Vec<&str> {
    cmd.split("&&")
        .flat_map(|part| part.split(';'))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect()
}

/// Cek apakah output tool merupakan hasil deduplikasi untuk perintah verifikasi yang BARU SAJA LULUS
/// (Masalah 3 v0.5.19): output dedup seperti ini menandakan verifikasi tetap HIJAU, BUKAN gagal!
pub fn is_dedup_passed_verify_output(output: &str) -> bool {
    output.starts_with("[Dedup:") && output.contains("baru saja LULUS")
}

fn extract_runner_targets(tokens: &[String]) -> Vec<String> {
    let mut skip_next = false;
    let mut start = 1usize;
    if tokens.len() >= 3
        && ((tokens[0] == "python" && tokens[1] == "-m")
            || (matches!(tokens[0].as_str(), "npm" | "pnpm" | "yarn" | "bun") && tokens[1] == "run"))
    {
        start = 3;
    } else if tokens.len() >= 2
        && matches!(
            tokens[0].as_str(),
            "cargo" | "go" | "npm" | "pnpm" | "yarn" | "bun" | "npx"
        )
    {
        start = 2;
    } else if tokens.len() >= 2 && tokens[0] == "node" && tokens[1] == "--test" {
        start = 2;
    }
    let mut targets = Vec::new();
    for tok in tokens.iter().skip(start) {
        if skip_next {
            skip_next = false;
            continue;
        }
        if matches!(tok.as_str(), "-k" | "-m" | "--test" | "-p" | "--package" | "-o") {
            skip_next = true;
            continue;
        }
        if tok.starts_with('-') || tok == "run" {
            continue;
        }
        targets.push(tok.trim_start_matches("./").to_string());
    }
    targets
}

/// Apakah perintah `candidate` merupakan larian ulang dari perintah verifikasi mapan `established`
/// atau perluasan eksplisitnya (mis. filter lebih luas pada berkas/suite tes yang sama) — Perbaikan 3 v0.5.15?
/// Probe ad-hoc (mis. `python3 -c ...`), skrip lain, atau berkas tes tak terkait mengembalikan `false`.
pub fn is_same_or_broader_verify_cmd(established: &str, candidate: &str) -> bool {
    let est_toks = normalize_verify_cmd_tokens(established);
    let cand_toks = normalize_verify_cmd_tokens(candidate);
    if est_toks.is_empty() || cand_toks.is_empty() {
        return false;
    }
    if est_toks == cand_toks {
        return true;
    }
    // Probe ad-hoc (`python -c ...`, `node -e ...`) tidak pernah boleh menimpa perintah mapan lain!
    if is_inline_helper_shell_cmd(candidate) {
        return false;
    }
    // Perintah majemuk (`npm run check && npm test && npm run build`): terima baik larian ulang
    // seluruh perintah majemuk maupun sub-perintah verifikasi di dalamnya (verifikasi inkremental
    // sesudah edit kecil — Masalah 1 v0.5.19).
    let est_parts = split_compound_shell_commands(established);
    let cand_parts = split_compound_shell_commands(candidate);
    if est_parts.len() > 1 || cand_parts.len() > 1 {
        if cand_parts.len() > 1 {
            // Candidate majemuk yang mencakup salah satu sub-perintah mapan (atau seluruhnya) -> sah.
            return est_parts.iter().all(|ep| {
                cand_parts
                    .iter()
                    .any(|cp| is_same_or_broader_verify_cmd(ep, cp))
            });
        }
        // Established majemuk, candidate tunggal: sah bila cocok dengan salah satu sub-perintah verifikasi mapan!
        return est_parts
            .iter()
            .any(|ep| is_same_or_broader_verify_cmd(ep, candidate));
    }
    let Some(est_fam) = verify_runner_family(&est_toks) else {
        return false;
    };
    let Some(cand_fam) = verify_runner_family(&cand_toks) else {
        return false;
    };
    if est_fam != cand_fam {
        return false;
    }
    let est_targets = extract_runner_targets(&est_toks);
    let cand_targets = extract_runner_targets(&cand_toks);
    // Menjalankan seluruh suite runner yang sama tanpa penyempitan -> perluasan sah (mis. `pytest` / `cargo test`).
    if cand_targets.is_empty() {
        return true;
    }
    if est_targets.is_empty() {
        // Mapan adalah suite penuh, candidate menyempit ke 1 file lain -> bukan perluasan!
        return false;
    }
    // Setiap target mapan harus tercakup oleh minimal satu target candidate
    // (identik, berkas yang sama tanpa `::test_fn`, atau direktori induknya).
    est_targets.iter().all(|et| {
        let et_file = et.split("::").next().unwrap_or(et);
        cand_targets.iter().any(|ct| {
            let ct_clean = ct.trim_end_matches('/');
            et == ct
                || et_file == ct_clean
                || et_file.starts_with(&format!("{ct_clean}/"))
        })
    })
}

/// Apakah satu baris merupakan teks panduan / catatan sistem yang dibangkitkan harness
/// (BUKAN keluaran stdout/stderr asli dari perintah)? (Masalah 2 v0.5.33)
pub fn is_harness_annotation_line(line: &str) -> bool {
    let t = line.trim();
    t.starts_with("[PEMULIHAN PERKAKAS]")
        || t.starts_with("[PANDUAN PERKAKAS")
        || t.starts_with("[PANDUAN PATCH]")
        || t.starts_with("[Self-Correction")
        || t.starts_with("[PERINGATAN PENGULANGAN")
        || t.starts_with("[Gerbang Skill Harness]")
        || t.starts_with("[Spillover ")
        || t.starts_with("(Catatan: bagian tengah tidak ditampilkan")
        || t.starts_with("[Status Verifikasi Akhir")
        || t.starts_with("[Dedup:")
}

/// Bersihkan teks keluaran perintah dari seluruh catatan panduan / pembungkus harness
/// agar cap verifikasi HANYA mengutip stdout/stderr asli dari perintah (Masalah 2 v0.5.33).
pub fn strip_harness_annotations(output: &str) -> String {
    let mut kept: Vec<&str> = Vec::new();
    for line in output.lines() {
        if is_harness_annotation_line(line) {
            continue;
        }
        kept.push(line);
    }
    kept.join("\n").trim().to_string()
}

/// Apakah berkas merupakan manifest / konfigurasi proyek yang bila diubah di tengah sesi
/// dapat mengubah perintah verifikasi yang berlaku? (Masalah 2 v0.5.33)
fn is_project_config_file(rel: &str) -> bool {
    let fname = Path::new(rel)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        fname.as_str(),
        "package.json"
            | "cargo.toml"
            | "pyproject.toml"
            | "go.mod"
            | "tsconfig.json"
            | "jsconfig.json"
            | "makefile"
    ) || fname.starts_with("vite.config.")
        || fname.starts_with("svelte.config.")
        || fname.starts_with("vitest.config.")
        || fname.starts_with("jest.config.")
        || fname.starts_with("next.config.")
}

pub fn parse_exit_code(output: &str) -> Option<i32> {
    let mut lines = output.lines();
    let first = lines.next()?.trim();
    if let Some(rest) = first.strip_prefix("exit code:") {
        return rest.split_whitespace().next()?.parse::<i32>().ok();
    }
    // Bila keluaran sempat dibungkus header `[Spillover ...]`, periksa hingga 4 baris berikutnya
    // untuk menemukan baris `exit code: <angka>` asli dari `run_shell` (tidak pernah menerima `?`).
    if first.starts_with("[Spillover ") {
        for line in lines.take(4) {
            if let Some(rest) = line.trim().strip_prefix("exit code:") {
                return rest.split_whitespace().next()?.parse::<i32>().ok();
            }
        }
    }
    None
}

fn extract_verify_key_line(output: &str) -> String {
    let clean_out = strip_harness_annotations(output);
    let lines: Vec<&str> = clean_out
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("exit code:") && !is_harness_annotation_line(l))
        .collect();
    if lines.is_empty() {
        return "(tanpa keluaran teks)".to_string();
    }
    let interesting = lines.iter().rev().find(|l| {
        let low = l.to_ascii_lowercase();
        low.contains("passed")
            || low.contains("failed")
            || low.contains("error")
            || low.contains("assert")
            || low.contains("lulus")
            || low.contains("gagal")
            || low.contains("ok")
            || low.contains("built in")
            || low.contains("test result:")
    });
    let chosen = interesting.copied().unwrap_or_else(|| *lines.last().unwrap());
    let clean: String = chosen.chars().take(160).collect();
    clean
}

/// Apakah nama file terlihat seperti skrip sampah/repro sementara ciptaan sesi?
fn is_scratch_repro_file(rel: &str) -> bool {
    let fname = Path::new(rel)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    fname.starts_with("repro")
        || fname.starts_with("tmp_")
        || fname.starts_with("_tmp")
        || fname.starts_with("debug_tmp")
        || fname.ends_with(".tmp")
}

/// Apakah ekstensi file termasuk kode sumber yang idealnya diverifikasi setelah diedit?
fn is_code_file(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    [
        ".rs", ".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs", ".py", ".go", ".c", ".cpp", ".h",
        ".java", ".kt", ".swift", ".rb", ".php", ".cs", "cargo.toml", "package.json", "go.mod",
        "pyproject.toml",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

/// Apakah berkas merupakan skrip inspeksi/verifikasi sementara (mis. `_check-css.mjs`,
/// `_verify*.js`, `_inspect*.py`, `_tmp*`, `tmp_*`, `temp_*`, `.tmp-*`) yang tidak boleh
/// membatalkan status `LULUS` dari verifikasi build/tes sebelumnya (v0.5.65)?
pub fn is_ephemeral_inspection_script(rel: &str) -> bool {
    let base = rel
        .trim()
        .replace('\\', "/")
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if base.is_empty() {
        return false;
    }
    base.starts_with("_check-")
        || base.starts_with("_check_")
        || base.starts_with("_verify")
        || base.starts_with("_inspect")
        || base.starts_with("_tmp")
        || base.starts_with("tmp_")
        || base.starts_with("temp_")
        || base.starts_with(".tmp-")
}

fn cap_raw_verify_output(output: &str, max_chars: usize) -> String {
    let cleaned = strip_harness_annotations(output);
    let trimmed = cleaned.trim();
    let count = trimmed.chars().count();
    if count <= max_chars {
        return trimmed.to_string();
    }
    let head_len = max_chars / 3;
    let tail_len = max_chars.saturating_sub(head_len);
    let head: String = trimmed.chars().take(head_len).collect();
    let tail: String = trimmed
        .chars()
        .skip(count.saturating_sub(tail_len))
        .collect();
    format!("{head}\n… [dipotong tengah agar fokus ke error akhir] …\n{tail}")
}

/// Kelas kegagalan verifikasi (v0.5.70): membedakan kegagalan peluncuran/parse di shell
/// (bukan bukti tentang hasil kerja) dari kegagalan eksekusi alat pemeriksa sungguhan.
/// Terinspirasi pemisahan *shell/infrastructure failure* vs *test/assertion failure* pada harness
/// SWE-agent (Hermes tidak memiliki cap verifikasi deterministik serupa).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyFailureClass {
    /// Perintah mati saat peluncuran/parse di shell (quoting/syntax error shell, EOF backquote,
    /// exit 126/127 `command not found`, atau helper inline `-c`/`-e` gagal parse sebelum jalan).
    LaunchOrShellError,
    /// Alat pemeriksa benar-benar berjalan terhadap berkas kerja dan menyatakan gagal.
    ExecutionFailure,
    /// Klaim alur UI hanya didukung klik/event JS buta tanpa pemeriksaan keterlihatan,
    /// `elementFromPoint`, dan ketukan koordinat nyata (`v0.5.78`).
    UiReachabilityUnverified,
}

impl VerifyFailureClass {
    pub fn label(self) -> &'static str {
        match self {
            Self::LaunchOrShellError => "gagal-jalan-di-shell",
            Self::ExecutionFailure => "dijalankan-dan-gagal",
            Self::UiReachabilityUnverified => "belum-terverifikasi-jangkauan-ui",
        }
    }
}

/// Apakah berkas merupakan artefak antarmuka web (HTML/CSS/komponen UI) yang tunduk pada
/// standar verifikasi jangkauan UI (`v0.5.78`).
pub fn is_ui_web_file(path: &str) -> bool {
    let low = path.trim().to_ascii_lowercase();
    [".html", ".htm", ".css", ".scss", ".svelte", ".jsx", ".tsx", ".vue"]
        .iter()
        .any(|ext| low.ends_with(ext))
}

/// Deteksi apakah jawaban akhir mengklaim alur/interaksi UI sudah lulus/berfungsi.
pub fn reply_claims_ui_verified(reply: &str) -> bool {
    let low = reply.to_ascii_lowercase();
    let claim_markers = [
        "lulus",
        "terverifikasi",
        "berfungsi semua",
        "semua alur",
        "semua tombol",
        "50/50",
        "100%",
        "all tests pass",
        "verified",
        "passed",
        "uji klik",
        "uji ketuk",
        "diuji di browser",
        "sudah diuji",
    ];
    claim_markers.iter().any(|m| low.contains(m))
}

/// Deteksi apakah perintah/keluaran verifikasi shell memakai interaksi ketuk/klik nyata
/// (Playwright locator click/tap, `page.mouse.click`, atau pemeriksaan `elementFromPoint` + `getBoundingClientRect`).
pub fn is_real_ui_reachability_shell_cmd(cmd: &str, output: &str) -> bool {
    let combined = format!("{cmd}\n{output}").to_ascii_lowercase();
    if combined.contains("[ui_reachability_verified]") {
        return true;
    }
    let has_real_playwright = (combined.contains("playwright") || combined.contains("chromium") || combined.contains("puppeteer"))
        && (combined.contains(".locator(")
            || combined.contains("getbyrole(")
            || combined.contains("getbytext(")
            || combined.contains("page.click(")
            || combined.contains("page.tap(")
            || combined.contains("mouse.click(")
            || combined.contains("elementfrompoint"));
    let has_explicit_reachability = combined.contains("elementfrompoint")
        && (combined.contains("dispatchmouseevent")
            || combined.contains("mouse.click")
            || combined.contains("getboundingclientrect")
            || combined.contains("reachability"));
    has_real_playwright || has_explicit_reachability
}

/// Deteksi apakah perintah/keluaran shell hanya melakukan klik JS buta (`el.click()`, `dispatchEvent`)
/// tanpa pemeriksaan keterlihatan + `elementFromPoint` + ketukan koordinat nyata.
pub fn is_blind_js_click_shell_cmd(cmd: &str, output: &str) -> bool {
    if is_real_ui_reachability_shell_cmd(cmd, output) {
        return false;
    }
    let combined = format!("{cmd}\n{output}").to_ascii_lowercase();
    combined.contains("[blind_js_click]")
        || (combined.contains("queryselector") && combined.contains(".click("))
        || (combined.contains(".evaluate(") && combined.contains(".click("))
        || combined.contains("dispatchevent(new mouseevent")
        || combined.contains("dispatchevent(new event('click'")
}

/// Aspek verifikasi yang dinilai secara terpisah agar kelulusan belakangan pada aspek yang sama
/// (termasuk lewat cara alternatif) menyalip kegagalan sebelumnya (v0.5.70).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VerifyAspect {
    BuildCheck,
    TestSuite,
    Lint,
    StaticCheck,
    RuntimeWeb,
    CustomScript,
    InlineProbe,
}

#[derive(Debug, Clone)]
pub struct AspectVerifyRecord {
    pub aspect: VerifyAspect,
    pub cmd: String,
    pub passed: bool,
    pub exit_code: i32,
    pub local_http_failed: bool,
    pub key_line: String,
    pub raw_output: Option<String>,
    pub step: Option<usize>,
    pub recorded_at: String,
}

#[derive(Debug, Clone)]
pub struct LaunchFailureRecord {
    pub cmd: String,
    pub exit_code: i32,
    pub key_line: String,
    pub aspect: VerifyAspect,
    pub step: Option<usize>,
    pub recorded_at: String,
}

fn compact_cmd_preview(cmd: &str, max_chars: usize) -> String {
    let single: String = cmd.split_whitespace().collect::<Vec<_>>().join(" ");
    let cnt = single.chars().count();
    if cnt <= max_chars {
        single
    } else {
        let mut s: String = single.chars().take(max_chars.saturating_sub(1)).collect();
        s.push('…');
        s
    }
}

fn has_any_inline_interpreter_eval(cmd: &str) -> bool {
    for part in split_compound_shell_commands(cmd) {
        for sub in part.split('&') {
            for stage in sub.split('|') {
                let st_toks: Vec<String> = normalize_verify_cmd_tokens(stage)
                    .into_iter()
                    .skip_while(|t| t.contains('=') && !t.starts_with('-'))
                    .collect();
                let Some(first) = st_toks.first().map(String::as_str) else {
                    continue;
                };
                let bin = first.rsplit('/').next().unwrap_or(first);
                let is_interp = matches!(
                    bin,
                    "python"
                        | "python3"
                        | "node"
                        | "nodejs"
                        | "ruby"
                        | "perl"
                        | "deno"
                        | "bun"
                        | "sh"
                        | "bash"
                        | "dash"
                        | "zsh"
                );
                if is_interp && st_toks.iter().skip(1).any(|t| t == "-c" || t == "-e") {
                    return true;
                }
            }
        }
    }
    false
}

fn is_inline_helper_shell_cmd(cmd: &str) -> bool {
    let toks = normalize_verify_cmd_tokens(cmd);
    let is_node_syntax_check = toks
        .windows(2)
        .any(|w| w[0] == "node" && w[1] == "--check");
    if is_node_syntax_check {
        return false;
    }
    // Hanya anggap probe inline bila interpreter nyata (`python`/`node`/`sh`, dsb.)
    // dipanggil dengan `-c`/`-e` — BUKAN flag `-c`/`-e` milik utilitas seperti `head -c 300`,
    // `grep -c`, atau `grep -e` yang menempel pada perintah verifikasi sejati (v0.5.72).
    let mut saw_interpreter_eval = false;
    let mut saw_non_probe_verify = false;
    for part in split_compound_shell_commands(cmd) {
        if is_local_http_verification_cmd(part) {
            saw_non_probe_verify = true;
            continue;
        }
        for stage in part.split('|') {
            let st_toks: Vec<String> = normalize_verify_cmd_tokens(stage)
                .into_iter()
                .skip_while(|t| t.contains('=') && !t.starts_with('-'))
                .collect();
            let Some(first) = st_toks.first().map(String::as_str) else {
                continue;
            };
            let bin = first.rsplit('/').next().unwrap_or(first);
            let is_interp = matches!(
                bin,
                "python"
                    | "python3"
                    | "node"
                    | "nodejs"
                    | "ruby"
                    | "perl"
                    | "deno"
                    | "bun"
                    | "sh"
                    | "bash"
                    | "dash"
                    | "zsh"
            );
            if is_interp && st_toks.iter().skip(1).any(|t| t == "-c" || t == "-e") {
                saw_interpreter_eval = true;
            } else if verify_runner_family(&st_toks).is_some() {
                saw_non_probe_verify = true;
            }
        }
    }
    saw_interpreter_eval && !saw_non_probe_verify
}

fn line_has_shell_prefix(low_line: &str) -> bool {
    let t = low_line.trim_start();
    t.starts_with("sh:")
        || t.starts_with("/bin/sh:")
        || t.starts_with("bash:")
        || t.starts_with("-bash:")
        || t.starts_with("/bin/bash:")
        || t.starts_with("dash:")
        || t.starts_with("zsh:")
        || t.starts_with("ash:")
        || t.starts_with("env:")
}

/// Klasifikasikan kegagalan perintah verifikasi (v0.5.70):
/// - `LaunchOrShellError` bila shell gagal memparse/meluncurkan perintah sebelum pemeriksa jalan
///   (exit 126/127 POSIX atau 9009 Windows, quoting/backquote/EOF shell syntax error, command not
///   found / Windows App Execution Alias stub, atau helper inline `-c`/`-e` gagal parse
///   `<string>`/`[eval]`).
/// - `ExecutionFailure` untuk seluruh kegagalan nyata di mana alat pemeriksa berjalan terhadap hasil kerja.
pub fn classify_verify_failure(
    cmd: &str,
    exit_code: i32,
    clean_output: &str,
    is_local_http_failed: bool,
) -> VerifyFailureClass {
    if is_local_http_failed {
        return VerifyFailureClass::ExecutionFailure;
    }
    if exit_code == 127 || exit_code == 126 || exit_code == 9009 {
        return VerifyFailureClass::LaunchOrShellError;
    }
    let low = clean_output.to_ascii_lowercase();
    let shell_parse_markers = [
        "eof in backquote substitution",
        "unexpected eof while looking for matching",
        "syntax error: unexpected end of file",
        "syntax error near unexpected token",
        "syntax error: unterminated quoted string",
        "syntax error: bad substitution",
        "syntax error: redirection unexpected",
        "syntax error: word unexpected",
        "unterminated quoted string",
        "unmatched \"",
        "unmatched '",
        "unmatched `",
        "command not found",
        "is not recognized as an internal or external command",
        "not recognized as the name of a cmdlet",
        "python was not found; run without arguments to install",
        "was unexpected at this time.",
        "the syntax of the command is incorrect.",
        "cannot execute binary file",
        "exec format error",
        "the string is missing the terminator",
    ];
    if shell_parse_markers.iter().any(|m| low.contains(m)) {
        return VerifyFailureClass::LaunchOrShellError;
    }
    if low.contains("parsererror")
        && (low.contains("missing closing") || low.contains("unexpected token"))
    {
        return VerifyFailureClass::LaunchOrShellError;
    }
    for line in low.lines() {
        let t = line.trim();
        if line_has_shell_prefix(t)
            && (t.contains("bad substitution")
                || t.contains("syntax error")
                || t.contains("unexpected token")
                || t.ends_with(": not found")
                || t.ends_with(": no such file or directory")
                || t.ends_with(": permission denied"))
        {
            return VerifyFailureClass::LaunchOrShellError;
        }
    }
    // Helper inline (`python -c "..."` / `node -e "..."`, termasuk saat dirangkai dengan `&`/`&&`)
    // yang gagal parse skrip inline-nya sendiri (mis. akibat kutip shell yang rusak) bukan bukti
    // cacat pada berkas hasil kerja (v0.5.70 + v0.5.72).
    if has_any_inline_interpreter_eval(cmd) {
        let py_inline_syntax = low.contains("file \"<string>\"")
            && (low.contains("syntaxerror:")
                || low.contains("indentationerror:")
                || low.contains("taberror:"));
        let node_inline_syntax = low.contains("syntaxerror:")
            && (low.contains("[eval]:")
                || low.contains("invalid or unexpected token")
                || low.contains("unexpected end of input"));
        if py_inline_syntax || node_inline_syntax {
            return VerifyFailureClass::LaunchOrShellError;
        }
    }
    VerifyFailureClass::ExecutionFailure
}

fn single_part_verify_aspect(part: &str) -> Option<VerifyAspect> {
    let trimmed = part.trim();
    if trimmed.is_empty() || is_setup_or_scaffold_shell_cmd(trimmed) {
        return None;
    }
    if is_local_http_verification_cmd(trimmed) {
        return Some(VerifyAspect::RuntimeWeb);
    }
    let toks: Vec<String> = normalize_verify_cmd_tokens(trimmed)
        .into_iter()
        .skip_while(|t| t.contains('=') && !t.starts_with('-'))
        .collect();
    if toks.is_empty() {
        return None;
    }
    if let Some(fam) = verify_runner_family(&toks) {
        return Some(match fam {
            "pytest" | "bin/test" | "unittest" | "go_test" | "npm_test" | "node_test"
            | "verify_project" => VerifyAspect::TestSuite,
            "cargo" => {
                let sub = toks.get(1).map(String::as_str).unwrap_or("");
                match sub {
                    "test" => VerifyAspect::TestSuite,
                    "clippy" => VerifyAspect::Lint,
                    _ => VerifyAspect::BuildCheck,
                }
            }
            "npm_build" | "npm_check" => VerifyAspect::BuildCheck,
            "npm_lint" => VerifyAspect::Lint,
            "local_http" => VerifyAspect::RuntimeWeb,
            _ => VerifyAspect::CustomScript,
        });
    }
    let head = toks[0].as_str();
    let sub = toks.get(1).map(String::as_str).unwrap_or("");
    let lower = trimmed.to_ascii_lowercase();
    if head == "playwright" || (head == "npx" && sub == "playwright") {
        return Some(VerifyAspect::RuntimeWeb);
    }
    if matches!(head, "eslint" | "biome" | "flake8" | "mypy" | "pylint")
        || (head == "npx" && matches!(sub, "eslint" | "biome"))
        || (head == "ruff" && sub == "check")
    {
        return Some(VerifyAspect::Lint);
    }
    if matches!(head, "tsc" | "svelte-check")
        || (head == "npx" && matches!(sub, "tsc" | "svelte-check"))
        || (head == "go" && matches!(sub, "build" | "vet"))
    {
        return Some(VerifyAspect::BuildCheck);
    }
    if matches!(head, "tox" | "nox" | "rspec" | "phpunit")
        || (head == "make" && matches!(sub, "test" | "check"))
        || (head == "mvn" && sub == "test")
        || (head == "gradle" && sub == "test")
        || (head == "dotnet" && sub == "test")
        || (head == "python"
            && (lower.contains("runtests.py") || lower.contains("manage.py test")))
    {
        return Some(VerifyAspect::TestSuite);
    }
    if head == "node" && sub == "--check" {
        return Some(VerifyAspect::StaticCheck);
    }
    if matches!(head, "python" | "node") {
        if toks.iter().any(|t| t == "-c" || t == "-e") {
            return Some(VerifyAspect::InlineProbe);
        }
        if lower.contains("<<") {
            return Some(VerifyAspect::StaticCheck);
        }
        if lower.contains(".py")
            || lower.contains(".js")
            || lower.contains(".mjs")
            || lower.contains(".cjs")
            || lower.contains(".ts")
        {
            return Some(VerifyAspect::CustomScript);
        }
    }
    None
}

fn aspect_priority(a: VerifyAspect) -> u8 {
    match a {
        VerifyAspect::TestSuite => 6,
        VerifyAspect::BuildCheck => 5,
        VerifyAspect::Lint => 4,
        VerifyAspect::RuntimeWeb => 3,
        VerifyAspect::CustomScript => 2,
        VerifyAspect::StaticCheck => 1,
        VerifyAspect::InlineProbe => 0,
    }
}

/// Tentukan aspek verifikasi utama dari suatu perintah shell (v0.5.70).
pub fn verify_aspect_for_cmd(cmd: &str) -> VerifyAspect {
    if cmd.trim() == "verify_project" {
        return VerifyAspect::TestSuite;
    }
    split_compound_shell_commands(cmd)
        .into_iter()
        .filter_map(single_part_verify_aspect)
        .max_by_key(|a| aspect_priority(*a))
        .unwrap_or(VerifyAspect::CustomScript)
}

fn verify_aspects_for_compound_cmd(cmd: &str) -> Vec<VerifyAspect> {
    let mut out = Vec::new();
    for part in split_compound_shell_commands(cmd) {
        if let Some(a) = single_part_verify_aspect(part) {
            if !out.contains(&a) {
                out.push(a);
            }
        }
    }
    if out.is_empty() {
        out.push(verify_aspect_for_cmd(cmd));
    }
    out
}

/// Pelacak verifikasi deterministik dalam satu giliran eksekusi agent (v0.5.24 + v0.5.33 + v0.5.70).
/// Melacak berkas diubah, berkas tes, status akhir per aspek verifikasi, kelas kegagalan
/// (`gagal-jalan-di-shell` vs `dijalankan-dan-gagal`), exit code tercatat, & waktu untuk mencetak
/// baris status penutup faktual — TANPA memicu putaran refleksi model tambahan dan TANPA pernah
/// mengutip teks harness sebagai error.
#[derive(Debug, Default)]
pub struct VerificationTracker {
    pub edited_files: Vec<String>,
    /// File baru yang dibuat via `write_file` sepanjang giliran ini (untuk deteksi deterministik berkas sementara).
    pub created_files: Vec<String>,
    /// Berkas tes yang ikut diubah pada giliran ini (visibilitas permanen di ringkasan akhir).
    pub edited_test_files: Vec<String>,
    pub edited_code_file: bool,
    pub verified_after_last_edit: bool,
    pub last_verify_passed: Option<bool>,
    /// True bila minimal satu perintah verifikasi nyata (kelas eksekusi) dengan exit code tercatat pernah dijalankan.
    pub has_verification_run: bool,
    /// Perintah verifikasi mapan untuk giliran ini (`run_shell` / `verify_project`).
    pub last_verify_cmd: Option<String>,
    /// Nomor langkah (1-based) saat perintah verifikasi mapan terakhir dijalankan.
    pub last_verify_step: Option<usize>,
    /// Cap waktu UTC RFC3339 eksekusi verifikasi terakhir yang tercatat (Masalah 2 v0.5.33).
    pub last_verify_recorded_at: Option<String>,
    /// Exit code terakhir dari perintah verifikasi mapan (wajib tercatat agar boleh dicap LULUS/GAGAL).
    pub last_verify_exit_code: Option<i32>,
    /// Baris hasil kunci asli stdout/stderr (bebas teks harness) dari larian terakhir perintah verifikasi mapan.
    pub last_verify_key_line: Option<String>,
    /// Keluaran mentah stdout/stderr kegagalan verifikasi terakhir (bebas teks harness).
    pub last_verify_output: Option<String>,
    /// True bila kegagalan tercatat berasal dari status HTTP 4xx/5xx pada `curl`/`wget` localhost.
    last_verify_local_http_failed: bool,
    /// True bila berkas konfigurasi proyek (`package.json`, `tsconfig.json`, `Cargo.toml`, dll.)
    /// diedit sejak verifikasi terakhir sehingga perintah verifikasi baru dari proyek dapat mengganti yang basi.
    project_config_edited_since_verify: bool,
    pub checkpoint_id: Option<usize>,
    /// True bila minimal satu perintah verifikasi nyata pernah LULUS penuh pada giliran ini.
    pub has_passed_green_verify: bool,
    /// Jumlah berkas berbeda yang disentuh sejak verifikasi hijau terakhir.
    pub edits_since_last_green_verify: usize,
    /// Status akhir per aspek verifikasi (kelulusan belakangan pada aspek sama menyalip kegagalan sebelumnya, v0.5.70).
    pub aspect_states: Vec<AspectVerifyRecord>,
    /// Kegagalan peluncuran/parse di shell (`gagal-jalan-di-shell`) yang dicatat untuk transparansi
    /// tanpa pernah sendirian menetapkan vonis GAGAL (v0.5.70).
    pub launch_failures: Vec<LaunchFailureRecord>,
    /// Kelas kegagalan dari status agregat terakhir (bila ada).
    pub last_verify_failure_class: Option<VerifyFailureClass>,
    /// True bila giliran ini membuat/mengubah berkas antarmuka web (`.html`/`.css`/`.svelte`/`.jsx`/`.tsx`/`.vue`, `v0.5.78`).
    pub edited_ui_file: bool,
    /// True HANYA bila pemeriksaan jangkauan UI nyata (`visible` + `elementFromPoint` + ketukan koordinat CDP/Playwright)
    /// benar-benar LULUS sesudah edit UI terakhir (`v0.5.78`).
    pub ui_reachability_verified: bool,
    /// True bila satu-satunya bukti interaksi UI yang terekam adalah klik/event JS buta (`v0.5.78`).
    pub ui_blind_js_click_only: bool,
    /// Detail kegagalan jangkauan UI terakhir bila `verify_flow`/`tap` menemukan elemen tersembunyi/tertutup.
    pub ui_reachability_failure_detail: Option<String>,
    /// Sudah pernah mengirim 1x dorongan pemeriksaan jangkauan UI pada giliran ini (`v0.5.78`).
    pub ui_unverified_nudge_sent: bool,
}

impl VerificationTracker {
    pub fn new(checkpoint_id: Option<usize>) -> Self {
        Self {
            checkpoint_id,
            ..Self::default()
        }
    }

    fn upsert_aspect_record(&mut self, rec: AspectVerifyRecord) {
        if let Some(pos) = self.aspect_states.iter().position(|r| r.aspect == rec.aspect) {
            self.aspect_states.remove(pos);
        }
        self.aspect_states.push(rec);
    }

    fn has_non_probe_aspect(&self) -> bool {
        self.aspect_states
            .iter()
            .any(|r| r.aspect != VerifyAspect::InlineProbe)
    }

    /// Sinkronkan field ringkasan `last_verify_*` dari keadaan akhir per aspek (`aspect_states`, v0.5.70):
    /// - GAGAL hanya bila ada minimal satu aspek dengan `ExecutionFailure` yang BELUM tersalip kelulusan.
    /// - Bila seluruh aspek terekam LULUS (meski pernah ada `launch_failures`), vonis agregat LULUS.
    /// - Bila belum ada aspek terekam sama sekali (termasuk bila hanya ada `launch_failures`),
    ///   `has_verification_run = false` (BELUM TERVERIFIKASI, tidak pernah GAGAL).
    fn sync_aggregate_verdict(&mut self) {
        if let Some(failed) = self.aspect_states.iter().rev().find(|r| !r.passed).cloned() {
            self.has_verification_run = true;
            self.last_verify_passed = Some(false);
            self.last_verify_failure_class = Some(VerifyFailureClass::ExecutionFailure);
            self.last_verify_cmd = Some(failed.cmd);
            self.last_verify_exit_code = Some(failed.exit_code);
            self.last_verify_local_http_failed = failed.local_http_failed;
            self.last_verify_key_line = Some(failed.key_line);
            self.last_verify_output = failed.raw_output;
            self.last_verify_step = failed.step;
            self.last_verify_recorded_at = Some(failed.recorded_at);
            return;
        }
        if let Some(passed) = self.aspect_states.iter().rev().find(|r| r.passed).cloned() {
            self.has_verification_run = true;
            self.last_verify_passed = Some(true);
            self.last_verify_failure_class = None;
            self.last_verify_cmd = Some(passed.cmd);
            self.last_verify_exit_code = Some(passed.exit_code);
            self.last_verify_local_http_failed = false;
            self.last_verify_key_line = Some(passed.key_line);
            self.last_verify_output = None;
            self.last_verify_step = passed.step;
            self.last_verify_recorded_at = Some(passed.recorded_at);
            return;
        }
        self.has_verification_run = false;
        self.last_verify_passed = None;
        self.last_verify_failure_class = self
            .launch_failures
            .last()
            .map(|_| VerifyFailureClass::LaunchOrShellError);
    }

    /// Perbarui state berdasarkan hasil eksekusi 1 tool (kompatibel API lama).
    pub fn observe_tool(&mut self, name: &str, args: &Value, output: &str, is_error: bool) {
        self.observe_tool_at_step(name, args, output, is_error, 0);
    }

    /// Perbarui state berdasarkan hasil eksekusi 1 tool beserta nomor langkah 1-based (v0.5.14).
    pub fn observe_tool_at_step(
        &mut self,
        name: &str,
        args: &Value,
        output: &str,
        is_error: bool,
        step_1based: usize,
    ) {
        match name {
            "write_file" | "edit_file" => {
                // Abaikan jika gagal atau ditolak user.
                if is_error || output.starts_with("Ditolak user") {
                    return;
                }
                let edited_path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
                // v0.5.65: berkas skrip inspeksi/verifikasi sementara (mis. `_check-css.mjs`,
                // `_verify*.js`, `_tmp*`, `tmp_*`) bukan kode produksi — jangan membatalkan
                // status verifikasi `npm run build` / `cargo test` yang sudah LULUS!
                if is_ephemeral_inspection_script(edited_path) {
                    return;
                }
                if !edited_path.is_empty() {
                    let path = edited_path;
                    if !self.edited_files.iter().any(|p| p == path) {
                        self.edited_files.push(path.to_string());
                    }
                    if name == "write_file" && !self.created_files.iter().any(|p| p == path) {
                        self.created_files.push(path.to_string());
                    }
                    if is_code_file(path) {
                        self.edited_code_file = true;
                    }
                    if is_ui_web_file(path) {
                        self.edited_ui_file = true;
                        self.ui_reachability_verified = false;
                        self.ui_reachability_failure_detail = None;
                    }
                    if is_test_file_path(path)
                        && !self.edited_test_files.iter().any(|p| p == path)
                    {
                        self.edited_test_files.push(path.to_string());
                    }
                    if is_project_config_file(path) {
                        self.project_config_edited_since_verify = true;
                    }
                }
                // Ada edit baru -> verifikasi lama tidak lagi berlaku sesudah edit terakhir,
                // namun tetap simpan `last_verify_cmd` / `last_verify_passed` agar gerbang tahu konteks gagalnya.
                self.verified_after_last_edit = false;
                if self.has_passed_green_verify {
                    self.edits_since_last_green_verify += 1;
                }
            }
            "lsp_rename" => {
                let dry_run = args.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(false);
                if dry_run
                    || is_error
                    || output.starts_with("Ditolak user")
                    || !output.contains("diterapkan")
                {
                    return;
                }
                self.edited_code_file = true;
                if !self.edited_files.iter().any(|p| p == "(lsp_rename)") {
                    self.edited_files.push("(lsp_rename)".to_string());
                }
                self.verified_after_last_edit = false;
                if self.has_passed_green_verify {
                    self.edits_since_last_green_verify += 1;
                }
            }
            "verify_project" => {
                // Masalah 3 (v0.5.19): dedup perintah verifikasi yang BARU SAJA LULUS bukan kegagalan!
                if !is_error && is_dedup_passed_verify_output(output) {
                    self.has_verification_run = true;
                    self.verified_after_last_edit = true;
                    self.last_verify_passed = Some(true);
                    self.has_passed_green_verify = true;
                    self.edits_since_last_green_verify = 0;
                    self.last_verify_exit_code = self.last_verify_exit_code.or(Some(0));
                    self.last_verify_output = None;
                    return;
                }
                if !is_error
                    && (output.contains("verifikasi proyek otomatis dilewati")
                        || output.starts_with("Ditolak user"))
                {
                    // Perbaikan 3 (v0.5.15): bila sudah ada perintah verifikasi mapan dari `run_shell`,
                    // `verify_project` yang dilewati TIDAK boleh menimpa keadaannya!
                    if self.last_verify_cmd.is_none() {
                        self.verified_after_last_edit = true;
                        self.last_verify_passed = Some(true);
                    }
                    return;
                }
                // Bila sudah ada perintah verifikasi mapan berbeda (mis. `python uji.py`), jangan timpa!
                if let Some(ref est) = self.last_verify_cmd {
                    if !is_same_or_broader_verify_cmd(est, "verify_project") {
                        return;
                    }
                } else {
                    self.last_verify_cmd = Some("verify_project".to_string());
                }
                let no_tests = output.contains("TIDAK ADA TEST") || output.contains("NO_TESTS");
                let timed_out = output.contains("TIMEOUT");
                let ok = !is_error && !no_tests && !timed_out && output.contains("LULUS");
                let now_ts =
                    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
                let rec = AspectVerifyRecord {
                    aspect: VerifyAspect::TestSuite,
                    cmd: "verify_project".to_string(),
                    passed: ok,
                    exit_code: if ok { 0 } else { 1 },
                    local_http_failed: false,
                    key_line: extract_verify_key_line(output),
                    raw_output: if ok {
                        None
                    } else {
                        Some(cap_raw_verify_output(output, 4_000))
                    },
                    step: (step_1based > 0).then_some(step_1based),
                    recorded_at: now_ts,
                };
                self.upsert_aspect_record(rec);
                self.verified_after_last_edit = true;
                self.project_config_edited_since_verify = false;
                if ok {
                    self.has_passed_green_verify = true;
                    self.edits_since_last_green_verify = 0;
                }
                self.sync_aggregate_verdict();
            }
            "browser_exec" => {
                // v0.5.78 (Brief 3 — Standar Verifikasi UI):
                // Bedakan bukti jangkauan nyata (`[UI_REACHABILITY_VERIFIED]`: visible + elementFromPoint + CDP tap)
                // dari klik JS buta (`[BLIND_JS_CLICK]` / `click` / `eval`). Klik JS buta TIDAK PERNAH boleh
                // melahirkan cap LULUS pada giliran yang mengedit UI web!
                let is_close_only = output.contains("Sesi browser ditutup")
                    && !output.contains("OK:")
                    && !output.contains("[1]");
                let has_browser_err = is_error
                    || output.starts_with("ERROR:")
                    || output.contains("ERROR: ");
                let has_reach_pass =
                    output.contains(crate::tools::browser::UI_REACHABILITY_VERIFIED_MARKER)
                        && !output.contains(crate::tools::browser::UI_REACHABILITY_FAILED_MARKER);
                let has_reach_fail =
                    output.contains(crate::tools::browser::UI_REACHABILITY_FAILED_MARKER);
                let used_blind_click_op = output
                    .contains(crate::tools::browser::BLIND_JS_CLICK_MARKER)
                    || args
                        .get("actions")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter().any(|a| {
                                let op = a
                                    .get("op")
                                    .or_else(|| a.get("action"))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_ascii_lowercase();
                                matches!(op.as_str(), "click" | "eval")
                            })
                        })
                        .unwrap_or(false);

                let now_ts =
                    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
                if has_reach_fail {
                    self.ui_reachability_verified = false;
                    self.ui_reachability_failure_detail = Some(extract_verify_key_line(output));
                    self.upsert_aspect_record(AspectVerifyRecord {
                        aspect: VerifyAspect::RuntimeWeb,
                        cmd: "browser_exec(verify_flow)".to_string(),
                        passed: false,
                        exit_code: 1,
                        local_http_failed: false,
                        key_line: extract_verify_key_line(output),
                        raw_output: Some(cap_raw_verify_output(output, 4_000)),
                        step: (step_1based > 0).then_some(step_1based),
                        recorded_at: now_ts,
                    });
                    self.verified_after_last_edit = true;
                    self.sync_aggregate_verdict();
                } else if has_reach_pass && !has_browser_err {
                    self.ui_reachability_verified = true;
                    self.ui_blind_js_click_only = false;
                    self.ui_reachability_failure_detail = None;
                    self.upsert_aspect_record(AspectVerifyRecord {
                        aspect: VerifyAspect::RuntimeWeb,
                        cmd: "browser_exec(verify_flow)".to_string(),
                        passed: true,
                        exit_code: 0,
                        local_http_failed: false,
                        key_line: extract_verify_key_line(output),
                        raw_output: None,
                        step: (step_1based > 0).then_some(step_1based),
                        recorded_at: now_ts,
                    });
                    self.verified_after_last_edit = true;
                    self.has_passed_green_verify = true;
                    self.edits_since_last_green_verify = 0;
                    self.sync_aggregate_verdict();
                } else if !has_browser_err && !is_close_only && !output.trim().is_empty() {
                    if used_blind_click_op && !self.ui_reachability_verified {
                        self.ui_blind_js_click_only = true;
                    }
                    // `browser_exec` non-error tanpa klik JS buta (mis. `goto` halaman live) tetap
                    // menyalip kegagalan koneksi `curl` lama pada aspek `RuntimeWeb` agar tidak
                    // salah dicap GAGAL; namun TIDAK menyalakan `ui_reachability_verified` sehingga
                    // klaim alur UI tanpa `verify_flow`/`tap` tetap tertahan di `BELUM TERVERIFIKASI`.
                    if !used_blind_click_op || !self.edited_ui_file {
                        self.upsert_aspect_record(AspectVerifyRecord {
                            aspect: VerifyAspect::RuntimeWeb,
                            cmd: "browser_exec".to_string(),
                            passed: true,
                            exit_code: 0,
                            local_http_failed: false,
                            key_line: extract_verify_key_line(output),
                            raw_output: None,
                            step: (step_1based > 0).then_some(step_1based),
                            recorded_at: now_ts,
                        });
                        self.verified_after_last_edit = true;
                        self.has_passed_green_verify = true;
                        self.edits_since_last_green_verify = 0;
                        self.sync_aggregate_verdict();
                    }
                }
            }
            "run_shell" => {
                let cmd = args
                    .get("command")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if cmd.is_empty() {
                    return;
                }
                // Masalah 3 (v0.5.19): perintah verifikasi identik yang dihentikan dedup karena
                // BARU SAJA LULUS tanpa perubahan berkas baru wajib mempertahankan status LULUS
                // (tidak pernah menimpa `last_verify_passed` menjadi `false`!).
                if !is_error && is_dedup_passed_verify_output(output) {
                    if is_verification_shell_cmd(args)
                        || self
                            .last_verify_cmd
                            .as_deref()
                            .map(|est| is_same_or_broader_verify_cmd(est, &cmd))
                            .unwrap_or(false)
                    {
                        let now_ts = chrono::Utc::now()
                            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
                        let aspect = verify_aspect_for_cmd(&cmd);
                        if let Some(existing) =
                            self.aspect_states.iter_mut().find(|r| r.aspect == aspect)
                        {
                            existing.passed = true;
                            existing.exit_code = 0;
                            existing.raw_output = None;
                        } else {
                            self.upsert_aspect_record(AspectVerifyRecord {
                                aspect,
                                cmd: cmd.clone(),
                                passed: true,
                                exit_code: 0,
                                local_http_failed: false,
                                key_line: self
                                    .last_verify_key_line
                                    .clone()
                                    .unwrap_or_else(|| "LULUS (dedup)".to_string()),
                                raw_output: None,
                                step: (step_1based > 0).then_some(step_1based),
                                recorded_at: now_ts,
                            });
                        }
                        self.verified_after_last_edit = true;
                        self.has_passed_green_verify = true;
                        self.edits_since_last_green_verify = 0;
                        self.sync_aggregate_verdict();
                    }
                    return;
                }
                // Masalah 2 (v0.5.33): Tanpa exit code tercatat (mis. ditolak user, timeout `?`,
                // galat pra-eksekusi sandbox, atau catatan bukan keluaran shell), JANGAN pernah
                // mencatat GAGAL maupun menimpa keberhasilan LULUS yang sudah tercatat!
                if is_error || output.starts_with("Ditolak user") {
                    return;
                }
                let Some(ec) = parse_exit_code(output) else {
                    return;
                };
                let is_verify_cmd = is_verification_shell_cmd(args);
                let matches_existing = self
                    .last_verify_cmd
                    .as_deref()
                    .map(|est| is_same_or_broader_verify_cmd(est, &cmd))
                    .unwrap_or(false);
                if !is_verify_cmd && !matches_existing {
                    return;
                }
                let clean_output = strip_harness_annotations(output);
                let is_local_http = split_compound_shell_commands(&cmd)
                    .into_iter()
                    .any(is_local_http_verification_cmd);
                let http_ok = !is_local_http || !local_http_output_indicates_error(&clean_output);
                let ok = ec == 0 && http_ok;
                let now_ts =
                    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
                let primary_aspect = verify_aspect_for_cmd(&cmd);

                // v0.5.70 (Kelas Kegagalan #1): kegagalan peluncuran/parse di shell (`EOF in backquote`,
                // quoting rusak, exit 126/127 `command not found`, helper inline `-c`/`-e` gagal parse)
                // BUKAN bukti tentang hasil kerja — catat ke `launch_failures` agar transparan dengan
                // label `gagal-jalan-di-shell`, dan JANGAN pernah meracuni `aspect_states` / vonis GAGAL!
                if !ok
                    && classify_verify_failure(&cmd, ec, &clean_output, is_local_http && !http_ok)
                        == VerifyFailureClass::LaunchOrShellError
                {
                    self.launch_failures.push(LaunchFailureRecord {
                        cmd,
                        exit_code: ec,
                        key_line: extract_verify_key_line(&clean_output),
                        aspect: primary_aspect,
                        step: (step_1based > 0).then_some(step_1based),
                        recorded_at: now_ts,
                    });
                    self.sync_aggregate_verdict();
                    return;
                }

                let cand_toks = normalize_verify_cmd_tokens(&cmd);
                let is_probe = is_inline_helper_shell_cmd(&cmd);
                let has_real_verify_runner = !is_probe
                    && split_compound_shell_commands(&cmd).into_iter().any(|p| {
                        if is_setup_or_scaffold_shell_cmd(p) {
                            return false;
                        }
                        let t: Vec<String> = normalize_verify_cmd_tokens(p)
                            .into_iter()
                            .skip_while(|tok| tok.contains('=') && !tok.starts_with('-'))
                            .collect();
                        verify_runner_family(&t).is_some()
                    });

                // Pagar non-regresi (v0.5.15, v0.5.19, v0.5.33): probe ad-hoc (`node -e`, `python -c`)
                // TIDAK boleh menimpa/membypass/meracuni aspek verifikasi formal atau skrip mapan!
                if is_probe && self.has_non_probe_aspect() {
                    return;
                }

                // Masalah 2 (v0.5.33): bila konfigurasi proyek berubah di tengah sesi, kegagalan
                // pra-perubahan konfigurasi menjadi basi saat runner verifikasi proyek baru dijalankan.
                if self.project_config_edited_since_verify && has_real_verify_runner {
                    self.aspect_states.retain(|r| r.passed);
                }

                // Pagar anti-bypass untuk runner keluarga yang sama (mis. `pytest` penuh gagal ->
                // menjalankan 1 sub-tes sempit `pytest tests/x.py` tidak boleh menyalip suite penuh!).
                if ok {
                    let narrow_bypass = self.aspect_states.iter().any(|r| {
                        if r.passed || r.aspect != primary_aspect {
                            return false;
                        }
                        let est_toks = normalize_verify_cmd_tokens(&r.cmd);
                        match (verify_runner_family(&est_toks), verify_runner_family(&cand_toks)) {
                            // v0.5.72: cek HTTP lokal (`curl`/`wget`) bukan test-suite bertarget;
                            // kelulusan `curl http://127.0.0.1:PORT/` yang bersih harus menyalip
                            // perintah diagnostik majemuk lama (mis. `curl ... | grep ...; ss -ltnp`).
                            (Some(ef), Some(cf)) if ef == cf && ef != "local_http" => {
                                !is_same_or_broader_verify_cmd(&r.cmd, &cmd)
                            }
                            _ => false,
                        }
                    });
                    if narrow_bypass {
                        return;
                    }
                }

                let key_line = extract_verify_key_line(&clean_output);
                let raw_err = if ok {
                    None
                } else {
                    Some(cap_raw_verify_output(&clean_output, 4_000))
                };

                if ok {
                    if self.edited_ui_file {
                        if is_real_ui_reachability_shell_cmd(&cmd, &clean_output) {
                            self.ui_reachability_verified = true;
                            self.ui_blind_js_click_only = false;
                            self.ui_reachability_failure_detail = None;
                        } else if is_blind_js_click_shell_cmd(&cmd, &clean_output)
                            && !self.ui_reachability_verified
                        {
                            self.ui_blind_js_click_only = true;
                        }
                    }
                    // v0.5.70 (Agregasi per Aspek #2): kelulusan pada perintah majemuk menyalip
                    // seluruh aspek sub-perintah di dalamnya; kelulusan pemeriksa nyata non-probe
                    // juga menyalip kegagalan probe inline sebelumnya.
                    let covered_aspects = verify_aspects_for_compound_cmd(&cmd);
                    if !is_probe {
                        self.aspect_states
                            .retain(|r| r.passed || r.aspect != VerifyAspect::InlineProbe);
                    }
                    for asp in covered_aspects {
                        if !is_probe && asp == VerifyAspect::InlineProbe {
                            continue;
                        }
                        self.upsert_aspect_record(AspectVerifyRecord {
                            aspect: asp,
                            cmd: cmd.clone(),
                            passed: true,
                            exit_code: ec,
                            local_http_failed: false,
                            key_line: key_line.clone(),
                            raw_output: None,
                            step: (step_1based > 0).then_some(step_1based),
                            recorded_at: now_ts.clone(),
                        });
                    }
                    self.has_passed_green_verify = true;
                    self.edits_since_last_green_verify = 0;
                } else {
                    self.upsert_aspect_record(AspectVerifyRecord {
                        aspect: primary_aspect,
                        cmd,
                        passed: false,
                        exit_code: ec,
                        local_http_failed: is_local_http && !http_ok,
                        key_line,
                        raw_output: raw_err,
                        step: (step_1based > 0).then_some(step_1based),
                        recorded_at: now_ts,
                    });
                }

                self.verified_after_last_edit = true;
                self.project_config_edited_since_verify = false;
                self.sync_aggregate_verdict();
            }
            _ => {}
        }
    }

    /// Catatan status jujur deterministik (v0.5.24 + v0.5.33 + v0.5.70):
    /// - Cap `[Status Verifikasi Akhir — GAGAL]` HANYA boleh lahir dari kegagalan eksekusi sungguhan
    ///   (`dijalankan-dan-gagal`) yang tercatat dengan exit code bukan-nol (atau HTTP 4xx/5xx lokal)
    ///   DAN belum tersalip kelulusan aspek yang sama sesudahnya.
    /// - Kegagalan peluncuran/parse di shell (`gagal-jalan-di-shell`) tidak pernah sendirian menetapkan
    ///   GAGAL: bila ada pemeriksaan lain yang lulus -> tidak ada cap GAGAL; bila belum ada pemeriksaan
    ///   yang berhasil jalan -> `[Status Verifikasi Akhir — BELUM TERVERIFIKASI]` sambil menyebut kelasnya.
    /// - Tanpa exit code tercatat atau bila verifikasi terakhir sebenarnya LULUS lalu ada edit baru
    ///   (basi): cap berbunyi `[Status Verifikasi Akhir — BELUM TERVERIFIKASI]`, tidak pernah GAGAL.
    /// Periksa apakah klaim verifikasi UI pada giliran ini belum memenuhi standar bukti jangkauan nyata (`v0.5.78`):
    /// mengembalikan alasan spesifik bila giliran mengedit berkas UI tetapi hanya memiliki bukti klik JS buta
    /// atau mengklaim alur UI lulus tanpa pemeriksaan `visible` + `elementFromPoint` + ketukan koordinat nyata.
    pub fn ui_verification_is_insufficient(&self, final_reply: &str) -> Option<&'static str> {
        if !self.edited_ui_file || self.ui_reachability_verified {
            return None;
        }
        // Bila kegagalan eksekusi nyata sudah tercatat (GAGAL), biar status GAGAL yang berbicara.
        if self.last_verify_passed == Some(false)
            && self.last_verify_failure_class == Some(VerifyFailureClass::ExecutionFailure)
        {
            return None;
        }
        if self.ui_blind_js_click_only {
            return Some(
                "bukti yang tercatat hanya klik/event JS tanpa pemeriksaan keterlihatan, titik klik (elementFromPoint), dan ketukan koordinat nyata",
            );
        }
        if reply_claims_ui_verified(final_reply) {
            return Some(
                "klaim keberhasilan alur UI belum disertai pemeriksaan jangkauan nyata (keterlihatan elemen, elementFromPoint, dan ketukan koordinat nyata)",
            );
        }
        None
    }

    pub fn honest_unverified_closing_note(&self, final_reply: &str) -> Option<String> {
        let has_mutation = self.edited_code_file || !self.edited_files.is_empty();
        if !has_mutation {
            return None;
        }
        if final_reply.contains("[Status Verifikasi Akhir") {
            return None;
        }
        // v0.5.78 (Brief 3): gerbang menolak bukti klik JS buta untuk klaim UI — wajib cap BELUM TERVERIFIKASI!
        if let Some(ui_reason) = self.ui_verification_is_insufficient(final_reply) {
            return Some(format!(
                "\n\n[Status Verifikasi Akhir — BELUM TERVERIFIKASI] Verifikasi alur UI belum sah ({}): {ui_reason}.",
                VerifyFailureClass::UiReachabilityUnverified.label()
            ));
        }
        if !self.has_verification_run {
            // Bila satu-satunya yang terjadi hanyalah kegagalan peluncuran di shell, laporkan
            // jujur sebagai BELUM TERVERIFIKASI (BUKAN GAGAL) sambil menyebut kelas `gagal-jalan-di-shell`.
            if let Some(lf) = self.launch_failures.last() {
                let lcmd = compact_cmd_preview(&lf.cmd, 120);
                return Some(format!(
                    "\n\n[Status Verifikasi Akhir — BELUM TERVERIFIKASI] Perintah `{lcmd}` {} (exit code {}, bukan kegagalan hasil kerja) dan belum ada verifikasi yang benar-benar berjalan.",
                    VerifyFailureClass::LaunchOrShellError.label(),
                    lf.exit_code
                ));
            }
            return None;
        }
        if self.verified_after_last_edit && self.last_verify_passed == Some(true) {
            return None;
        }
        let cmd = self
            .last_verify_cmd
            .as_deref()
            .unwrap_or("verifikasi terakhir");
        let confirmed_recorded_failure = self.last_verify_passed == Some(false)
            && self.last_verify_failure_class != Some(VerifyFailureClass::LaunchOrShellError)
            && match self.last_verify_exit_code {
                Some(c) if c != 0 => true,
                Some(0) => self.last_verify_local_http_failed,
                _ => false,
            };

        if !confirmed_recorded_failure {
            // Tidak ada kegagalan eksekusi ber-exit-code tercatat (mis. lulus sebelumnya tetapi ada edit baru,
            // atau exit code tidak tercatat) -> status jujur adalah BELUM TERVERIFIKASI, BUKAN GAGAL.
            return Some(format!(
                "\n\n[Status Verifikasi Akhir — BELUM TERVERIFIKASI] Perintah `{cmd}` belum dijalankan ulang setelah edit terakhir."
            ));
        }

        let ec = self.last_verify_exit_code.unwrap_or(1);
        let status_desc = if !self.verified_after_last_edit {
            "masih GAGAL dan belum dijalankan ulang setelah edit terakhir"
        } else {
            "masih GAGAL"
        };
        let snippet = self
            .last_verify_output
            .as_deref()
            .map(strip_harness_annotations)
            .and_then(|clean| {
                clean
                    .lines()
                    .rev()
                    .map(str::trim)
                    .find(|l| {
                        !l.is_empty()
                            && !l.starts_with("exit code:")
                            && !is_harness_annotation_line(l)
                    })
                    .map(|l| l.chars().take(160).collect::<String>())
            })
            .map(|s| format!(" Ringkasan error terakhir: {s}"))
            .unwrap_or_default();
        Some(format!(
            "\n\n[Status Verifikasi Akhir — GAGAL] Perintah `{cmd}` (exit code {ec}, {}) {status_desc}.{snippet}",
            VerifyFailureClass::ExecutionFailure.label()
        ))
    }

    /// Catatan deterministik bila berkas sementara/repro (`repro*`/`tmp_*`) ciptaan sesi
    /// masih tertinggal di disk dan belum disebut pada jawaban akhir (0 putaran model tambahan).
    pub fn closing_scratch_files_note(&self, cwd: &Path, final_reply: &str) -> Option<String> {
        let lingering: Vec<String> = self
            .created_files
            .iter()
            .filter(|rel| {
                is_scratch_repro_file(rel)
                    && cwd.join(rel).exists()
                    && !final_reply.contains(rel.as_str())
            })
            .cloned()
            .collect();
        if lingering.is_empty() {
            return None;
        }
        Some(format!(
            "Catatan berkas sementara masih ada di disk: {}",
            lingering.join(", ")
        ))
    }

    /// Baris ringkasan verifikasi spesifik yang dikutip langsung dari keadaan tercatat loop
    /// (Perbaikan 3 #2 v0.5.15 + Masalah 2 v0.5.33 + v0.5.70):
    /// - HANYA mencetak GAGAL bila ada kegagalan eksekusi sungguhan (`dijalankan-dan-gagal`)
    ///   yang tercatat dan belum tersalip kelulusan sesudahnya.
    /// - Kegagalan peluncuran di shell (`gagal-jalan-di-shell`) tidak pernah mengubah vonis menjadi
    ///   GAGAL, namun tetap dicantumkan transparan beserta kelasnya pada ringkasan.
    /// - Tanpa exit code tercatat → selalu `belum terverifikasi` / `belum diverifikasi`, TIDAK PERNAH `GAGAL`.
    /// - Baris kunci dibersihkan dari seluruh catatan harness.
    pub fn closing_verification_summary_line(&self, turn_requests_edit: bool) -> Option<String> {
        let has_mutation = self.edited_code_file || !self.edited_files.is_empty();
        if !has_mutation {
            return None;
        }
        if self.edited_ui_file && !self.ui_reachability_verified && self.ui_blind_js_click_only {
            return Some(format!(
                "Verifikasi: belum terverifikasi [{}] — bukti yang tercatat hanya klik/event JS tanpa pemeriksaan keterlihatan, elementFromPoint, dan ketukan koordinat nyata.",
                VerifyFailureClass::UiReachabilityUnverified.label()
            ));
        }
        if self.has_verification_run {
            if let Some(ec) = self.last_verify_exit_code {
                let cmd = self
                    .last_verify_cmd
                    .as_deref()
                    .unwrap_or("verifikasi");
                let ec_str = format!("exit code {ec}");
                let confirmed_fail = self.last_verify_passed == Some(false)
                    && self.last_verify_failure_class != Some(VerifyFailureClass::LaunchOrShellError)
                    && (ec != 0 || self.last_verify_local_http_failed);
                let status = if !self.verified_after_last_edit {
                    if confirmed_fail {
                        "GAGAL / BASI: belum dijalankan ulang sesudah edit terakhir"
                    } else if self.last_verify_passed == Some(true) {
                        "BASI: belum dijalankan ulang sesudah edit terakhir"
                    } else {
                        "belum terverifikasi"
                    }
                } else if self.last_verify_passed == Some(true) && ec == 0 {
                    "LULUS"
                } else if confirmed_fail {
                    "GAGAL"
                } else {
                    "belum terverifikasi"
                };
                let key_line = self
                    .last_verify_key_line
                    .as_deref()
                    .map(strip_harness_annotations)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "(tanpa keluaran teks)".to_string());
                let class_tag = if confirmed_fail {
                    format!(" [{}]", VerifyFailureClass::ExecutionFailure.label())
                } else {
                    String::new()
                };
                let launch_note = if !confirmed_fail {
                    self.launch_failures.last().map(|lf| {
                        let lcmd = compact_cmd_preview(&lf.cmd, 120);
                        format!(
                            " (catatan: `{lcmd}` {} [exit code {}], bukan kegagalan hasil kerja)",
                            VerifyFailureClass::LaunchOrShellError.label(),
                            lf.exit_code
                        )
                    })
                } else {
                    None
                }
                .unwrap_or_default();
                return Some(format!(
                    "Verifikasi: `{cmd}` — {ec_str} ({status}){class_tag} — {key_line}{launch_note}"
                ));
            }
            return Some(
                "Verifikasi: belum terverifikasi — belum diverifikasi (tidak ada exit code tercatat dari perintah verifikasi pada giliran ini)."
                    .to_string(),
            );
        }
        if let Some(lf) = self.launch_failures.last() {
            let lcmd = compact_cmd_preview(&lf.cmd, 120);
            let lkey = strip_harness_annotations(&lf.key_line);
            let key_clean = if lkey.is_empty() {
                "(tanpa keluaran teks)".to_string()
            } else {
                lkey
            };
            return Some(format!(
                "Verifikasi: belum terverifikasi — `{lcmd}` {} (exit code {}, bukan kegagalan hasil kerja) — {key_clean}",
                VerifyFailureClass::LaunchOrShellError.label(),
                lf.exit_code
            ));
        }
        if turn_requests_edit {
            return Some(
                "Verifikasi: belum terverifikasi — belum diverifikasi (tidak ada perintah verifikasi yang dijalankan pada giliran ini)."
                    .to_string(),
            );
        }
        None
    }

    /// Baris catatan wajib bila ada berkas tes yang ikut diubah selama giliran (Perbaikan 4 v0.5.15).
    pub fn closing_test_files_note(&self) -> Option<String> {
        if self.edited_test_files.is_empty() {
            return None;
        }
        Some(format!(
            "Catatan berkas tes diubah: {}",
            self.edited_test_files.join(", ")
        ))
    }
}

#[cfg(test)]
mod local_http_supersede_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn clean_local_http_curl_supersedes_earlier_compound_diagnostic_failure() {
        let mut tracker = VerificationTracker::new(None);
        tracker.observe_tool(
            "edit_file",
            &json!({"path": "catatan-keuangan/src/app.css"}),
            "ok",
            false,
        );
        // 1. Perintah diagnostik majemuk gagal karena `ss -ltnp | grep 4400` exit 1 di Termux:
        tracker.observe_tool_at_step(
            "run_shell",
            &json!({"command": "cd ~ && curl -s http://127.0.0.1:4400/src/app.css | grep -n \"after\" | head -20; echo \"=== port/pid ===\"; ss -ltnp 2>/dev/null | grep 4400 || netstat -ltnp 2>/dev/null | grep 4400"}),
            "exit code: 1\n=== port/pid ===\n",
            false,
            10,
        );
        assert_eq!(tracker.last_verify_passed, Some(false));

        // 2. Cek HTTP lokal bersih lulus (200 OK): wajib menyalip kegagalan diagnostik tadi!
        tracker.observe_tool_at_step(
            "run_shell",
            &json!({"command": "cd ~ && curl -s -o /dev/null -w \"%{http_code}\\n\" http://127.0.0.1:4400/ ; curl -s http://127.0.0.1:4400/ | head -c 300"}),
            "exit code: 0\n200\n<!doctype html>\n<html lang=\"id\">",
            false,
            11,
        );
        assert_eq!(
            tracker.last_verify_passed,
            Some(true),
            "cek HTTP lokal 200 OK harus menyalip kegagalan diagnostik curl+ss sebelumnya"
        );
    }

    #[test]
    fn chained_curl_and_node_eval_syntax_error_is_launch_error_and_browser_exec_passes_runtime_web() {
        let mut tracker = VerificationTracker::new(None);
        tracker.observe_tool(
            "edit_file",
            &json!({"path": "catatan-keuangan/src/lib/SummaryTab.svelte"}),
            "ok",
            false,
        );
        // 1. Perintah majemuk `curl ... & node -e "..."` kena SyntaxError kutip Windows:
        //    harus diklasifikasikan `gagal-jalan-di-shell`, BUKAN meracuni vonis GAGAL!
        tracker.observe_tool_at_step(
            "run_shell",
            &json!({"command": "curl -s -o NUL -w \"%{http_code}\" http://127.0.0.1:4400/ & node -e \"console.log('broken)\""}),
            "exit code: 1\n[eval]:1\nSyntaxError: Invalid or unexpected token\nNode.js v24.15.0",
            false,
            20,
        );
        assert_ne!(
            tracker.last_verify_passed,
            Some(false),
            "SyntaxError kutip pada node -e berantai tidak boleh meracuni vonis GAGAL"
        );
        assert_eq!(tracker.launch_failures.len(), 1);

        // 2. Kegagalan curl HTTP nyata disalip oleh `browser_exec` yang lulus menguji halaman live:
        tracker.observe_tool_at_step(
            "run_shell",
            &json!({"command": "curl -fsS http://127.0.0.1:4400/"}),
            "exit code: 7\ncurl: (7) Failed to connect",
            false,
            21,
        );
        assert_eq!(tracker.last_verify_passed, Some(false));

        tracker.observe_tool_at_step(
            "browser_exec",
            &json!({"actions": [{"op": "goto", "url": "http://127.0.0.1:4400/"}]}),
            "[1] OK: goto http://127.0.0.1:4400/",
            false,
            22,
        );
        assert_eq!(
            tracker.last_verify_passed,
            Some(true),
            "browser_exec yang lulus harus menyalip kegagalan curl pada aspek RuntimeWeb"
        );
    }
}
