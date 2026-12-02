//! Integrasi native opsional Termux Android (`termux-api`, v0.5.57):
//! - Otomatis menahan Android wake-lock (`termux-wake-lock` / `termux-wake-unlock`) lewat RAII guard
//!   selama giliran agent berjalan di Termux agar proses panjang tidak dibunuh OS saat layar HP mati.
//! - Mengirim notifikasi HP lokal (`termux-notification`) secara non-blocking ketika giliran panjang
//!   (>= 15 detik) selesai atau saat persetujuan diperlukan.
//! - 100% no-op (0 biaya, 0 proses anak) di luar Termux (Windows/macOS/Linux server) maupun bila
//!   `SELEN_TERMUX_API=0` atau paket `termux-api` tidak terpasang.

use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

/// Ambang durasi giliran (detik) agar notifikasi selesai Termux dikirim (hindari spam jawaban cepat).
pub const TERMUX_NOTIFY_MIN_ELAPSED_SECS: u64 = 15;

static ACTIVE_WAKELOCKS: AtomicUsize = AtomicUsize::new(0);

/// Deteksi apakah proses berjalan di lingkungan Termux Android (dapat dimatikan via `SELEN_TERMUX_API=0`).
pub fn is_termux_env() -> bool {
    let opt_out = std::env::var("SELEN_TERMUX_API").ok();
    let termux_ver = std::env::var("TERMUX_VERSION").ok();
    let prefix = std::env::var("PREFIX").ok();
    detect_termux_env(opt_out.as_deref(), termux_ver.as_deref(), prefix.as_deref())
}

/// Fungsi murni untuk uji unit deterministik deteksi Termux Android.
pub fn detect_termux_env(
    selen_termux_api: Option<&str>,
    termux_version: Option<&str>,
    prefix: Option<&str>,
) -> bool {
    if let Some(flag) = selen_termux_api {
        let low = flag.trim().to_ascii_lowercase();
        if matches!(low.as_str(), "0" | "false" | "off" | "no") {
            return false;
        }
    }
    if termux_version.map(|s| !s.trim().is_empty()).unwrap_or(false) {
        return true;
    }
    prefix
        .map(|p| p.to_ascii_lowercase().contains("com.termux"))
        .unwrap_or(false)
}

fn spawn_detached_quiet(bin: &str, args: &[&str]) {
    let _ = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

/// RAII guard untuk `termux-wake-lock` / `termux-wake-unlock` berbasis reference count global.
/// Aman bila beberapa giliran berjalan tumpang tindih; selalu melepaskan wake-lock saat `Drop`.
pub struct TermuxWakeLockGuard {
    held: bool,
}

impl TermuxWakeLockGuard {
    pub fn acquire() -> Self {
        if !is_termux_env() {
            return Self { held: false };
        }
        let prev = ACTIVE_WAKELOCKS.fetch_add(1, Ordering::SeqCst);
        if prev == 0 {
            spawn_detached_quiet("termux-wake-lock", &[]);
        }
        Self { held: true }
    }

    pub fn is_active(&self) -> bool {
        self.held
    }
}

impl Drop for TermuxWakeLockGuard {
    fn drop(&mut self) {
        if self.held {
            let prev = ACTIVE_WAKELOCKS.fetch_sub(1, Ordering::SeqCst);
            if prev == 1 {
                spawn_detached_quiet("termux-wake-unlock", &[]);
            }
        }
    }
}

/// Bersihkan teks notifikasi menjadi 1 baris pendek ter-redaksi (maks 120 char, tanpa karakter kontrol).
pub fn sanitize_notification_text(raw: &str, max_chars: usize) -> String {
    let redacted = crate::security::redact_secrets(raw);
    let collapsed: String = redacted
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| !c.is_control())
        .take(max_chars.max(16))
        .collect();
    if collapsed.is_empty() {
        "Giliran selesai.".to_string()
    } else {
        collapsed
    }
}

/// Kirim notifikasi lokal Termux bila berjalan di Termux dan giliran berlangsung >= 15 detik.
pub fn maybe_notify_turn_done(elapsed_secs: u64, summary: &str) {
    if !is_termux_env() || elapsed_secs < TERMUX_NOTIFY_MIN_ELAPSED_SECS {
        return;
    }
    let body = sanitize_notification_text(summary, 120);
    spawn_detached_quiet(
        "termux-notification",
        &[
            "--id",
            "selen-turn-done",
            "--title",
            "SelenCode Selesai",
            "--content",
            &body,
        ],
    );
}

/// Kirim notifikasi lokal Termux bila giliran membutuhkan persetujuan pengguna.
pub fn maybe_notify_approval_needed(action: &str) {
    if !is_termux_env() {
        return;
    }
    let body = sanitize_notification_text(action, 100);
    spawn_detached_quiet(
        "termux-notification",
        &[
            "--id",
            "selen-approval",
            "--title",
            "SelenCode Butuh Izin",
            "--content",
            &body,
            "--priority",
            "high",
        ],
    );
}
