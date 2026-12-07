//! Uji otomatis SelenCode v0.5.70 — Semantik Cap Verifikasi Akhir:
//! 1. Pemisahan kelas kegagalan: `gagal-jalan-di-shell` (`LaunchOrShellError`) vs
//!    `dijalankan-dan-gagal` (`ExecutionFailure`).
//! 2. Agregasi status akhir per aspek: kegagalan yang tersalip kelulusan belakangan pada aspek sama
//!    (termasuk lewat cara alternatif) tidak menentukan vonis akhir.
//! 3. Reproduksi penuh skenario kambuhan sesi produksi `f171a9da` (aplikasi kasir satu berkas):
//!    cek JS LULUS + perintah validator HTML Python mati di shell (`EOF in backquote substitution`)
//!    -> cap akhir LULUS (BUKAN GAGAL) sambil menyebut kelas `gagal-jalan-di-shell`.
//! 4. Kontrol gigi cap: kegagalan build/tes asli yang tidak diperbaiki tetap dicap GAGAL (`dijalankan-dan-gagal`).
//! 5. Kontrol tersalip & non-regresi v0.5.33 (bebas teks harness, exit code hilang = belum terverifikasi).

use anyhow::Result;
use async_trait::async_trait;
use selencode::agent::corrector::{
    classify_verify_failure, verify_aspect_for_cmd, VerificationTracker, VerifyAspect,
    VerifyFailureClass,
};
use selencode::agent::run_turn_counted;
use selencode::providers::{
    AssistantReply, Message, Provider, StreamEvent, ToolCall, ToolSpec,
};
use selencode::tools::{Ctx, Registry, Tool};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "selencode_v0570_{tag}_{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn v0570_classify_verify_failure_distinguishes_shell_launch_vs_execution_failure() {
    // Kelas 1: gagal-jalan-di-shell (shell parse/quoting/command-not-found/helper inline gagal parse)
    assert_eq!(
        classify_verify_failure(
            "python3 -c \"from html.parser import HTMLParser; `broken`\"",
            2,
            "sh: 1: Syntax error: EOF in backquote substitution",
            false
        ),
        VerifyFailureClass::LaunchOrShellError
    );
    assert_eq!(
        classify_verify_failure(
            "python3 -c \"print('ok\"",
            2,
            "bash: -c: line 1: unexpected EOF while looking for matching `\"'",
            false
        ),
        VerifyFailureClass::LaunchOrShellError
    );
    assert_eq!(
        classify_verify_failure(
            "htmlhint kasir.html",
            127,
            "sh: 1: htmlhint: not found",
            false
        ),
        VerifyFailureClass::LaunchOrShellError
    );
    assert_eq!(
        classify_verify_failure(
            "./scripts/check.sh",
            126,
            "bash: ./scripts/check.sh: Permission denied",
            false
        ),
        VerifyFailureClass::LaunchOrShellError
    );
    assert_eq!(
        classify_verify_failure(
            "python3 -c \"from html.parser import HTMLParser; x = 'unterminated\"",
            1,
            "  File \"<string>\", line 1\n    x = 'unterminated\n        ^\nSyntaxError: unterminated string literal",
            false
        ),
        VerifyFailureClass::LaunchOrShellError
    );
    assert_eq!(
        classify_verify_failure(
            "node -e \"const x = (;\"",
            1,
            "[eval]:1\nconst x = (;\n           ^\nSyntaxError: Unexpected token ';'",
            false
        ),
        VerifyFailureClass::LaunchOrShellError
    );

    // Kelas 2: dijalankan-dan-gagal (alat pemeriksa benar-benar jalan dan gagal pada hasil kerja)
    assert_eq!(
        classify_verify_failure(
            "npm test",
            1,
            "FAIL src/cart.test.ts\nAssertionError: expected 15000 to be 20000",
            false
        ),
        VerifyFailureClass::ExecutionFailure
    );
    assert_eq!(
        classify_verify_failure(
            "cargo test",
            101,
            "test result: FAILED. 3 passed; 1 failed;",
            false
        ),
        VerifyFailureClass::ExecutionFailure
    );
    assert_eq!(
        classify_verify_failure(
            "node --check kasir.js",
            1,
            "/work/kasir.js:42\nconst total = ;\n              ^\nSyntaxError: Unexpected token ';'",
            false
        ),
        VerifyFailureClass::ExecutionFailure
    );

    // Kelas 1 (Windows): exit code 9009 / Microsoft Store Python alias / cmd.exe syntax error
    assert_eq!(
        classify_verify_failure(
            "python3 rekap.py",
            9009,
            "Python was not found; run without arguments to install from the Microsoft Store, or disable this shortcut from Settings > Manage App Execution Aliases.",
            false
        ),
        VerifyFailureClass::LaunchOrShellError
    );
    assert_eq!(
        classify_verify_failure("pytest", 9009, "", false),
        VerifyFailureClass::LaunchOrShellError
    );
    assert_eq!(
        classify_verify_failure(
            "python3 rekap.py",
            1,
            "Python was not found; run without arguments to install from the Microsoft Store.",
            false
        ),
        VerifyFailureClass::LaunchOrShellError
    );
    assert_eq!(
        classify_verify_failure("for %i in (", 1, "( was unexpected at this time.", false),
        VerifyFailureClass::LaunchOrShellError
    );
    // Kontrol: kegagalan runtime Python nyata tetap ExecutionFailure!
    assert_eq!(
        classify_verify_failure(
            "python rekap.py",
            1,
            "Traceback (most recent call last):\n  File \"rekap.py\", line 4\nZeroDivisionError: division by zero",
            false
        ),
        VerifyFailureClass::ExecutionFailure
    );
    assert_eq!(
        classify_verify_failure(
            "python3 -c \"assert 1 + 1 == 3\"",
            1,
            "Traceback (most recent call last):\n  File \"<string>\", line 1, in <module>\nAssertionError",
            false
        ),
        VerifyFailureClass::ExecutionFailure
    );
    assert_eq!(
        classify_verify_failure(
            "curl -s -i http://127.0.0.1:4173",
            0,
            "HTTP/1.1 500 Internal Server Error",
            true
        ),
        VerifyFailureClass::ExecutionFailure
    );
}

#[test]
fn v0570_recurrence_js_pass_plus_shell_backquote_error_verdict_is_lulus_with_launch_class() {
    // Reproduksi persis urutan sesi produksi `f171a9da`:
    // 1. Tulis berkas aplikasi kasir satu berkas (`kasir.html`).
    // 2. Cek struktur JS -> LULUS (exit code 0).
    // 3. Perintah validator HTML Python mati di shell karena quoting backtick (`EOF in backquote substitution`).
    let mut tr = VerificationTracker::new(None);
    tr.observe_tool_at_step(
        "write_file",
        &json!({"path": "kasir.html"}),
        "OK: wrote kasir.html (34479 bytes)",
        false,
        1,
    );
    tr.observe_tool_at_step(
        "run_shell",
        &json!({"command": "node --check /tmp/kasir_extracted.js"}),
        "exit code: 0\nJS syntax OK (346 lines, 16216 chars)",
        false,
        2,
    );
    tr.observe_tool_at_step(
        "run_shell",
        &json!({"command": "python3 -c \"from html.parser import HTMLParser; s = `kasir.html`\""}),
        "exit code: 2\nsh: 1: Syntax error: EOF in backquote substitution",
        false,
        3,
    );

    assert_eq!(tr.last_verify_passed, Some(true));
    assert_eq!(tr.launch_failures.len(), 1);
    assert!(
        tr.honest_unverified_closing_note("Aplikasi kasir selesai.").is_none(),
        "kegagalan shell quoting TIDAK boleh menghasilkan [Status Verifikasi Akhir — GAGAL]"
    );
    let summary = tr.closing_verification_summary_line(true).unwrap();
    assert!(
        summary.contains("exit code 0 (LULUS)")
            && !summary.contains("(GAGAL)")
            && summary.contains("gagal-jalan-di-shell"),
        "ringkasan wajib LULUS sambil menyebut kelas gagal-jalan-di-shell: {summary}"
    );
}

#[test]
fn v0570_shell_launch_error_first_then_heredoc_workaround_passes_is_lulus() {
    // Urutan terbalik: validator pertama mati di shell karena backtick, lalu agent memutar lewat
    // heredoc `python3 - <<'EOF'` yang LULUS -> cap akhir LULUS + menyebut kelas gagal-jalan-di-shell.
    let mut tr = VerificationTracker::new(None);
    tr.observe_tool_at_step(
        "write_file",
        &json!({"path": "kasir.html"}),
        "OK",
        false,
        1,
    );
    tr.observe_tool_at_step(
        "run_shell",
        &json!({"command": "python3 -c \"from html.parser import HTMLParser; `broken`\""}),
        "exit code: 2\nsh: 1: Syntax error: EOF in backquote substitution",
        false,
        2,
    );
    // Sebelum cara alternatif lulus, status wajib BELUM TERVERIFIKASI (BUKAN GAGAL!).
    let mid_note = tr
        .honest_unverified_closing_note("Sementara.")
        .expect("tanpa verifikasi yang benar-benar berjalan harus ada catatan BELUM TERVERIFIKASI");
    assert!(
        mid_note.contains("[Status Verifikasi Akhir — BELUM TERVERIFIKASI]")
            && !mid_note.contains("GAGAL]")
            && mid_note.contains("gagal-jalan-di-shell"),
        "hanya kegagalan peluncuran shell tidak boleh jadi GAGAL: {mid_note}"
    );
    let mid_sum = tr.closing_verification_summary_line(true).unwrap();
    assert!(
        mid_sum.contains("belum terverifikasi")
            && mid_sum.contains("gagal-jalan-di-shell")
            && !mid_sum.contains("(GAGAL)"),
        "ringkasan saat hanya ada launch failure wajib belum terverifikasi: {mid_sum}"
    );

    // Agent memutar lewat heredoc -> LULUS!
    tr.observe_tool_at_step(
        "run_shell",
        &json!({"command": "python3 - <<'EOF'\nfrom html.parser import HTMLParser\nprint('HTML OK')\nEOF"}),
        "exit code: 0\nHTML OK",
        false,
        3,
    );
    assert_eq!(tr.last_verify_passed, Some(true));
    assert!(tr.honest_unverified_closing_note("Selesai.").is_none());
    let final_sum = tr.closing_verification_summary_line(true).unwrap();
    assert!(
        final_sum.contains("exit code 0 (LULUS)") && final_sum.contains("gagal-jalan-di-shell"),
        "sesudah workaround heredoc lulus, cap wajib LULUS + catatan gagal-jalan-di-shell: {final_sum}"
    );
}

#[test]
fn v0570_control_real_failure_stays_gagal_and_superseded_failure_becomes_lulus() {
    // 1. Kontrol gigi cap: kegagalan tes/build asli yang TIDAK diperbaiki -> WAJIB GAGAL (`dijalankan-dan-gagal`).
    let mut tr_fail = VerificationTracker::new(None);
    tr_fail.observe_tool_at_step("edit_file", &json!({"path": "src/kasir.ts"}), "OK", false, 1);
    tr_fail.observe_tool_at_step(
        "run_shell",
        &json!({"command": "npm run build"}),
        "exit code: 0\n✓ built in 0.9s",
        false,
        2,
    );
    tr_fail.observe_tool_at_step(
        "run_shell",
        &json!({"command": "npm test"}),
        "exit code: 1\nFAIL src/kasir.test.ts: expected total 25000 got 24000",
        false,
        3,
    );
    assert_eq!(verify_aspect_for_cmd("npm run build"), VerifyAspect::BuildCheck);
    assert_eq!(verify_aspect_for_cmd("npm test"), VerifyAspect::TestSuite);
    assert_eq!(tr_fail.last_verify_passed, Some(false));
    assert_eq!(
        tr_fail.last_verify_failure_class,
        Some(VerifyFailureClass::ExecutionFailure)
    );
    let note_fail = tr_fail.honest_unverified_closing_note("Selesai.").unwrap();
    assert!(
        note_fail.contains("[Status Verifikasi Akhir — GAGAL]")
            && note_fail.contains("dijalankan-dan-gagal")
            && note_fail.contains("npm test"),
        "kegagalan nyata yang belum diperbaiki wajib dicap GAGAL [dijalankan-dan-gagal]: {note_fail}"
    );
    let sum_fail = tr_fail.closing_verification_summary_line(true).unwrap();
    assert!(
        sum_fail.contains("exit code 1 (GAGAL)") && sum_fail.contains("dijalankan-dan-gagal"),
        "ringkasan kegagalan nyata wajib memuat (GAGAL) & dijalankan-dan-gagal: {sum_fail}"
    );

    // 2. Kontrol tersalip: agent memperbaiki bug lalu menjalankan ulang `npm test` (atau `npx vitest run`) -> LULUS!
    tr_fail.observe_tool_at_step("edit_file", &json!({"path": "src/kasir.ts"}), "OK", false, 4);
    tr_fail.observe_tool_at_step(
        "run_shell",
        &json!({"command": "npx vitest run"}),
        "exit code: 0\n✓ 8 passed",
        false,
        5,
    );
    assert_eq!(tr_fail.last_verify_passed, Some(true));
    assert!(
        tr_fail.honest_unverified_closing_note("Selesai.").is_none(),
        "kegagalan yang sudah tersalip kelulusan pada aspek yang sama tidak boleh dicap GAGAL"
    );
    let sum_fixed = tr_fail.closing_verification_summary_line(true).unwrap();
    assert!(
        sum_fixed.contains("exit code 0 (LULUS)") && !sum_fixed.contains("GAGAL"),
        "cap akhir sesudah perbaikan & lulus wajib LULUS: {sum_fixed}"
    );

    // 3. Kontrol tersalip lintas cara pada aspek cek ad-hoc: gagal AssertionError lalu diperbaiki & lulus lewat heredoc!
    let mut tr_alt = VerificationTracker::new(None);
    tr_alt.observe_tool_at_step("write_file", &json!({"path": "kasir.html"}), "OK", false, 1);
    tr_alt.observe_tool_at_step(
        "run_shell",
        &json!({"command": "python3 -c \"assert 'receipt' in open('kasir.html').read()\""}),
        "exit code: 1\nAssertionError",
        false,
        2,
    );
    assert_eq!(tr_alt.last_verify_passed, Some(false));
    tr_alt.observe_tool_at_step("edit_file", &json!({"path": "kasir.html"}), "OK", false, 3);
    tr_alt.observe_tool_at_step(
        "run_shell",
        &json!({"command": "python3 - <<'EOF'\nassert 'receipt' in open('kasir.html').read()\nprint('OK')\nEOF"}),
        "exit code: 0\nOK",
        false,
        4,
    );
    assert_eq!(tr_alt.last_verify_passed, Some(true));
    assert!(tr_alt.honest_unverified_closing_note("Selesai.").is_none());
}

#[tokio::test]
async fn v0570_end_to_end_turn_kasir_recurrence_produces_lulus_not_false_gagal() {
    let dir = temp_dir("e2e-kasir");

    struct MockKasirShell;
    #[async_trait]
    impl Tool for MockKasirShell {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "run_shell".into(),
                description: "mock shell".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {"command": {"type": "string"}},
                    "required": ["command"]
                }),
            }
        }
        async fn run(&self, args: Value, _ctx: &Ctx) -> Result<String> {
            let cmd = args["command"].as_str().unwrap_or("");
            if cmd.contains("EOF in backquote") || cmd.contains("`kasir.html`") {
                Ok("exit code: 2\nsh: 1: Syntax error: EOF in backquote substitution".into())
            } else {
                Ok("exit code: 0\nJS structure OK (16216 chars / 346 lines)".into())
            }
        }
    }

    struct KasirTurnProvider(AtomicUsize);
    #[async_trait]
    impl Provider for KasirTurnProvider {
        fn model_name(&self) -> &str {
            "mock-nemotron-v0570"
        }
        async fn stream_chat(
            &self,
            _msgs: &[Message],
            _tools: &[ToolSpec],
            _tx: mpsc::Sender<StreamEvent>,
        ) -> Result<AssistantReply> {
            match self.0.fetch_add(1, Ordering::SeqCst) {
                0 => Ok(AssistantReply {
                    text: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "w1".into(),
                        name: "write_file".into(),
                        args: json!({
                            "path": "kasir.html",
                            "content": "<!doctype html><html><body><script>console.log('kasir');</script></body></html>"
                        }),
                    }],
                    finish_reason: Some("tool_calls".into()),
                    usage: None,
                }),
                1 => Ok(AssistantReply {
                    text: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "c1".into(),
                        name: "run_shell".into(),
                        args: json!({"command": "node --check kasir.js"}),
                    }],
                    finish_reason: Some("tool_calls".into()),
                    usage: None,
                }),
                2 => Ok(AssistantReply {
                    text: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "c2".into(),
                        name: "run_shell".into(),
                        args: json!({"command": "python3 -c \"from html.parser import HTMLParser; x = `kasir.html`\""}),
                    }],
                    finish_reason: Some("tool_calls".into()),
                    usage: None,
                }),
                _ => Ok(AssistantReply {
                    text: "Aplikasi kasir satu berkas `kasir.html` selesai dibuat dan dicek.".into(),
                    tool_calls: Vec::new(),
                    finish_reason: Some("stop".into()),
                    usage: None,
                }),
            }
        }
    }

    let reg = Registry::new()
        .register(Arc::new(selencode::tools::file::WriteFile))
        .register(Arc::new(MockKasirShell));
    let ctx = Ctx::new(dir.clone(), true).with_self_correct(true);
    let prov: Arc<dyn Provider> = Arc::new(KasirTurnProvider(AtomicUsize::new(0)));
    let mut msgs = Vec::new();
    let (ans, _) = run_turn_counted(
        prov,
        &reg,
        &ctx,
        &mut msgs,
        "Buat aplikasi kasir satu berkas HTML lengkap",
        6,
    )
    .await
    .unwrap();

    assert!(
        !ans.contains("[Status Verifikasi Akhir — GAGAL]"),
        "skenario kambuhan f171a9da TIDAK BOLEH berakhir dengan [Status Verifikasi Akhir — GAGAL]: {ans}"
    );
    assert!(
        ans.contains("exit code 0 (LULUS)"),
        "ringkasan akhir wajib LULUS dari cek JS yang benar-benar berjalan: {ans}"
    );
    assert!(
        ans.contains("gagal-jalan-di-shell"),
        "ringkasan akhir wajib menyebut kelas gagal-jalan-di-shell untuk validator Python yang mati di shell: {ans}"
    );
}
