//! Tes integrasi regresi v0.5.52:
//! 1. Persistent Shell Session (`shell_session_open`, `shell_session_exec`, `shell_session_list`, `shell_session_close`):
//!    mempertahankan `cwd` dan variabel lingkungan lintas pemanggilan pada Linux maupun Windows,
//!    menolak perintah destruktif (`is_forbidden_command`), dan menutup proses anak bersih tanpa kebocoran.
//! 2. Lightweight Visual Preview (`visual_preview`):
//!    menjaga batas keamanan (tolak `.env`, tolak traversal `..`, tolak SSRF metadata IP,
//!    tolak ekstensi tak didukung, wajib approval untuk URL), serta deteksi kapabilitas host aman.
//! 3. Progressive Disclosure Toolsets:
//!    `shell_session` & `visual_preview` aktif otomatis saat intent relevan dan tetap 0 token pada
//!    prompt ringan sehingga pagu prompt awal `< 2.000` token tetap terjaga.

use selencode::agent::context::{analyze_token_breakdown, build_system_prompt};
use selencode::agent::plan::TurnMode;
use selencode::providers::{Message, Role};
use selencode::tools::shell_session::{
    ShellSessionClose, ShellSessionExec, ShellSessionList, ShellSessionOpen,
};
use selencode::tools::toolsets::{active_tool_specs, select_initial_toolsets};
use selencode::tools::visual_preview::{detect_preview_capabilities, VisualPreview};
use selencode::tools::{default_registry, Ctx, Tool};
use serde_json::json;
use std::path::PathBuf;

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "selen_v0552_{label}_{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn persistent_shell_session_preserves_cwd_and_env_across_exec_calls() {
    let ws = temp_dir("shell_sess");
    let sub = ws.join("sub_alpha");
    std::fs::create_dir_all(&sub).unwrap();
    let ctx = Ctx::new(ws.clone(), true);

    let open = ShellSessionOpen;
    let exec = ShellSessionExec;
    let list = ShellSessionList;
    let close = ShellSessionClose;

    let open_out = open
        .run(json!({"name": "dev"}), &ctx)
        .await
        .expect("shell_session_open harus berhasil");
    assert!(open_out.contains("dev"));

    // Langkah 1: ubah cwd ke sub_alpha & set variabel lingkungan
    #[cfg(windows)]
    let cmd1 = "Set-Location sub_alpha; $env:SELEN_PERSIST_TOKEN = 'ok_v0552'";
    #[cfg(not(windows))]
    let cmd1 = "cd sub_alpha && export SELEN_PERSIST_TOKEN=ok_v0552";

    let out1 = exec
        .run(json!({"name": "dev", "command": cmd1, "timeout_secs": 15}), &ctx)
        .await
        .expect("exec #1 harus sukses");
    assert!(
        out1.contains("exit code: 0"),
        "exec #1 harus exit code 0: {out1}"
    );

    // Langkah 2: verifikasi cwd & env var BERTAHAN dari langkah 1!
    #[cfg(windows)]
    let cmd2 = "(Get-Location).Path; Write-Output $env:SELEN_PERSIST_TOKEN";
    #[cfg(not(windows))]
    let cmd2 = "pwd && echo $SELEN_PERSIST_TOKEN";

    let out2 = exec
        .run(json!({"name": "dev", "command": cmd2, "timeout_secs": 15}), &ctx)
        .await
        .expect("exec #2 harus sukses");
    assert!(
        out2.contains("sub_alpha"),
        "cwd harus bertahan di sub_alpha lintas pemanggilan: {out2}"
    );
    assert!(
        out2.contains("ok_v0552"),
        "env var harus bertahan lintas pemanggilan: {out2}"
    );

    // Daftar sesi menunjukkan 'dev' aktif dengan 2 perintah
    let ls_out = list.run(json!({}), &ctx).await.unwrap();
    assert!(ls_out.contains("dev") && ls_out.contains("alive") && ls_out.contains("cmds=2"));

    // Perintah destruktif wajib ditolak
    let bad = exec
        .run(json!({"name": "dev", "command": "rm -rf /"}), &ctx)
        .await;
    assert!(bad.is_err(), "perintah terlarang wajib ditolak di sesi persisten");

    // Tutup sesi dengan bersih
    let closed = close.run(json!({"name": "dev"}), &ctx).await.unwrap();
    assert!(closed.contains("Menutup 1"));
    let ls_after = list.run(json!({}), &ctx).await.unwrap();
    assert!(ls_after.contains("Tidak ada sesi"));

    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn visual_preview_security_guards_and_capability_detection() {
    let ws = temp_dir("visual_preview");
    std::fs::write(ws.join(".env"), "API_KEY=secret123\n").unwrap();
    std::fs::write(ws.join("main.rs"), "fn main() {}\n").unwrap();
    let ctx = Ctx::new(ws.clone(), true);

    // Deteksi kapabilitas host tidak boleh panik
    let _caps = detect_preview_capabilities();

    let tool = VisualPreview;
    assert!(tool.needs_approval(&json!({"target": "https://example.com"})));
    assert!(tool.needs_approval(&json!({"target": "http://127.0.0.1:4320"})));
    assert!(!tool.needs_approval(&json!({"target": "index.html"})));

    // 1. Tolak berkas rahasia (.env)
    let err_env = tool.run(json!({"target": ".env"}), &ctx).await.unwrap_err();
    assert!(
        err_env.to_string().contains("rahasia") || err_env.to_string().contains("ditolak"),
        "harus menolak .env: {err_env}"
    );

    // 2. Tolak path traversal luar sandbox
    let err_trav = tool
        .run(json!({"target": "../../etc/passwd"}), &ctx)
        .await
        .unwrap_err();
    assert!(!err_trav.to_string().is_empty());

    // 3. Tolak SSRF metadata IP
    let err_ssrf = tool
        .run(
            json!({"target": "http://169.254.169.254/latest/meta-data/"}),
            &ctx,
        )
        .await
        .unwrap_err();
    assert!(
        err_ssrf.to_string().contains("SSRF") || err_ssrf.to_string().contains("ditolak"),
        "harus memblokir metadata SSRF: {err_ssrf}"
    );

    // 4. Tolak ekstensi yang tidak didukung (.rs)
    let err_ext = tool.run(json!({"target": "main.rs"}), &ctx).await.unwrap_err();
    assert!(err_ext.to_string().contains("belum didukung"));

    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn toolsets_progressive_activation_and_lean_prompt_cap_v0552() {
    let ws = temp_dir("toolsets_v0552");
    let reg = default_registry();
    let all_specs = reg.specs();

    // Prompt ringan TIDAK boleh mengaktifkan shell_session atau visual_preview -> tetap < 2.000 token!
    let simple_ts = select_initial_toolsets("Halo Selena, cek versi saja.", &ws, false, TurnMode::Execute);
    assert!(!simple_ts.contains("shell_session"));
    assert!(!simple_ts.contains("visual_preview"));
    let simple_specs = active_tool_specs(&reg, &simple_ts, TurnMode::Execute);
    let sys = build_system_prompt(&ws, &simple_specs);
    let msgs = vec![
        Message::text(Role::System, sys),
        Message::text(Role::User, "Halo Selena, cek versi saja."),
    ];
    let bd = analyze_token_breakdown(&msgs, &simple_specs, all_specs.len());
    assert!(
        bd.total_tokens() < 2_000,
        "pagu prompt awal ramping < 2.000 token wajib terjaga, aktual={}",
        bd.total_tokens()
    );

    // Prompt venv mengaktifkan shell_session (4 tool)
    let sh_ts = select_initial_toolsets(
        "Aktifkan venv lalu jalankan pytest di folder backend",
        &ws,
        false,
        TurnMode::Execute,
    );
    assert!(sh_ts.contains("shell_session"));
    let sh_specs = active_tool_specs(&reg, &sh_ts, TurnMode::Execute);
    assert!(sh_specs.iter().any(|t| t.name == "shell_session_open"));
    assert!(sh_specs.iter().any(|t| t.name == "shell_session_exec"));

    // Prompt screenshot/QA visual mengaktifkan visual_preview
    let vp_ts = select_initial_toolsets(
        "Ambil screenshot index.html untuk qa visual tampilan",
        &ws,
        false,
        TurnMode::Execute,
    );
    assert!(vp_ts.contains("visual_preview"));
    let vp_specs = active_tool_specs(&reg, &vp_ts, TurnMode::Execute);
    assert!(vp_specs.iter().any(|t| t.name == "visual_preview"));

    let _ = std::fs::remove_dir_all(&ws);
}
