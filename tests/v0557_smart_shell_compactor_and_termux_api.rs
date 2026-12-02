//! Tes integrasi regresi v0.5.57 (Paket C — Smart Error-Aware Shell Compactor & Termux Native API):
//! 1. `compact_shell_output_error_aware` mempertahankan baris error Rust (`error[E0308]`),
//!    Python (`Traceback` / `SyntaxError`), TypeScript (`TS2304:`), dan test `FAILED` yang
//!    terkubur di TENGAH log panjang (> 8 KB) sambil menjaga ukuran output ketat hemat token.
//! 2. `spillover_with_preview` untuk `run_shell` / `shell_session_exec` otomatis memakai
//!    pratinjau error-aware sehingga model melihat akar galat pada panggilan pertama tanpa
//!    perlu membaca ulang file arsip spillover.
//! 3. `termux_api`: deteksi deterministik lingkungan Termux (`TERMUX_VERSION` / `PREFIX`),
//!    opt-out `SELEN_TERMUX_API=0`, sanitasi & redaksi secret teks notifikasi, dan guard
//!    wake-lock no-op di luar Termux.
//! 4. Pagar estimasi token awal tugas ringan tetap `< 2.000` token (0 pemborosan token tambahan).

use selencode::agent::context::{
    analyze_token_breakdown, build_system_prompt, compact_shell_output_error_aware,
    is_shell_diagnostic_line, spillover_with_preview,
};
use selencode::agent::plan::TurnMode;
use selencode::providers::{Message, Role};
use selencode::termux_api::{detect_termux_env, sanitize_notification_text, TermuxWakeLockGuard};
use selencode::tools::default_registry;
use selencode::tools::toolsets::{active_tool_specs, select_initial_toolsets};
use std::path::PathBuf;

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "selen_v0557_{label}_{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn smart_shell_compactor_preserves_middle_rust_python_and_ts_errors() {
    assert!(is_shell_diagnostic_line("error[E0308]: mismatched types"));
    assert!(is_shell_diagnostic_line("Traceback (most recent call last):"));
    assert!(is_shell_diagnostic_line("src/app.ts(14,5): error TS2304: Cannot find name 'foo'."));
    assert!(is_shell_diagnostic_line("test parser::smoke ... FAILED"));
    assert!(!is_shell_diagnostic_line("   Compiling serde v1.0.210"));

    // Bangun log build panjang (~14 KB) di mana error Rust nyata berada TEPAT di tengah!
    let mut log = String::from("exit code: 101\n   Compiling selencode v0.5.57\n");
    for i in 1..=90 {
        log.push_str(&format!(
            "   Compiling dep_crate_{i:03} v1.2.{i} (/home/user/.cargo/registry/src/dep_crate_{i:03})\n"
        ));
    }
    log.push_str("error[E0308]: mismatched types in src/core/engine.rs:412\n");
    log.push_str("  --> src/core/engine.rs:412:18\n");
    log.push_str("   | expected `Result<usize>`, found `Result<()>`\n");
    for i in 91..=190 {
        log.push_str(&format!(
            "   Compiling trailing_crate_{i:03} v0.9.{i} (/home/user/.cargo/registry/src/trailing_{i:03})\n"
        ));
    }
    log.push_str("warning: build failed, waiting for other jobs to finish...\n");

    let cap = 2_000usize;
    let compacted = compact_shell_output_error_aware(&log, cap);
    assert!(
        compacted.chars().count() < log.chars().count() / 3,
        "output panjang wajib terkompres signifikan: {} vs {}",
        compacted.chars().count(),
        log.chars().count()
    );
    assert!(compacted.contains("exit code: 101"), "{compacted}");
    assert!(
        compacted.contains("error[E0308]: mismatched types in src/core/engine.rs:412"),
        "error di tengah log WAJIB dipertahankan: {compacted}"
    );
    assert!(
        compacted.contains("expected `Result<usize>`, found `Result<()>`"),
        "konteks tepat di bawah error WAJIB dipertahankan: {compacted}"
    );
    assert!(
        compacted.contains("ekstraksi diagnostik error-aware"),
        "{compacted}"
    );

    // Uji juga jalur Python Traceback melalui `spillover_with_preview("run_shell", ...)`!
    let mut py_log = String::from("exit code: 1\nCollecting packages...\n");
    for i in 0..80 {
        py_log.push_str(&format!("info: running migration step {i:03} successfully without warnings\n"));
    }
    py_log.push_str("Traceback (most recent call last):\n");
    py_log.push_str("  File \"build_slides.py\", line 88, in build_deck\n");
    py_log.push_str("ModuleNotFoundError: No module named 'pptx_charts_custom'\n");
    for i in 0..80 {
        py_log.push_str(&format!("cleanup: closing temp handle {i:03} finished cleanly\n"));
    }
    let spilled = spillover_with_preview("test-v0557", "call_py", "run_shell", &py_log, 2_000, 1_800)
        .expect("log > 2000 char wajib masuk spillover");
    assert!(
        spilled.contains("ModuleNotFoundError: No module named 'pptx_charts_custom'"),
        "pratinjau spillover run_shell wajib mempertahankan Traceback Python di tengah: {spilled}"
    );
}

#[test]
fn smart_shell_compactor_falls_back_cleanly_when_no_errors_exist() {
    let mut clean_log = String::from("exit code: 0\n");
    for i in 0..120 {
        clean_log.push_str(&format!(
            "ok: processed asset item_{i:03}.png (2048 bytes, checksum verified)\n"
        ));
    }
    let compacted = compact_shell_output_error_aware(&clean_log, 1_500);
    assert!(compacted.contains("exit code: 0"));
    assert!(compacted.contains("karakter tengah dipotong"));
    assert!(compacted.chars().count() <= 1_700);
}

#[test]
fn termux_api_detection_opt_out_and_notification_sanitization() {
    // 1. Deteksi Termux dari TERMUX_VERSION atau PREFIX
    assert!(detect_termux_env(None, Some("0.118.1"), None));
    assert!(detect_termux_env(
        None,
        None,
        Some("/data/data/com.termux/files/usr")
    ));
    // 2. Non-Termux (Linux/Windows/macOS normal)
    assert!(!detect_termux_env(None, None, Some("/usr/local")));
    assert!(!detect_termux_env(None, None, None));
    // 3. Opt-out eksplisit SELEN_TERMUX_API=0 selalu mematikan meski di Termux
    assert!(!detect_termux_env(
        Some("0"),
        Some("0.118.1"),
        Some("/data/data/com.termux/files/usr")
    ));
    assert!(!detect_termux_env(Some("false"), Some("0.118.1"), None));

    // 4. Sanitasi & redaksi secret untuk notifikasi lokal
    let clean = sanitize_notification_text(
        "Build selesai!\nJangan bocorkan sk-1234567890abcdef1234567890abcdef ke HP.",
        100,
    );
    assert!(!clean.contains('\n'));
    assert!(!clean.contains("sk-1234567890abcdef1234567890abcdef"), "{clean}");
    assert!(clean.contains("Build selesai!"));

    // 5. Di mesin CI non-Termux, TermuxWakeLockGuard adalah no-op 0-biaya
    if !selencode::termux_api::is_termux_env() {
        let g = TermuxWakeLockGuard::acquire();
        assert!(!g.is_active());
    }
}

#[test]
fn lean_initial_prompt_stays_under_2000_tokens_v0557() {
    let ws = temp_dir("lean_2000");
    let reg = default_registry();
    let prompt = "Halo Selena, cek versi saja.";
    let active = select_initial_toolsets(prompt, &ws, false, TurnMode::Execute);
    let specs = active_tool_specs(&reg, &active, TurnMode::Execute);
    let sys = build_system_prompt(&ws, &specs);
    let msgs = vec![
        Message::text(Role::System, sys),
        Message::text(Role::User, prompt),
    ];
    let est = analyze_token_breakdown(&msgs, &specs, reg.names().len()).total_tokens();
    assert!(
        est < 2_000,
        "regresi pagu token awal v0.5.57: {est} >= 2000"
    );
    let _ = std::fs::remove_dir_all(&ws);
}
