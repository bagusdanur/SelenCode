//! Tes integrasi regresi v0.5.56 (Paket B — Manajemen Sesi Lengkap & Custom Slash Commands, 0 Pemborosan Token):
//! 1. Custom slash commands (`.selencode/commands/*.md` & `~/.selencode/commands/*.md`):
//!    - prioritas proyek > user, parsing frontmatter `description:`, substitusi `$ARGUMENTS` / `{{args}}`,
//!      fallback argumen tambahan, dan penolakan nama perintah tidak valid.
//! 2. Web API Manajemen Sesi (`GET /api/sessions/search` FTS5, `POST /api/sessions/:id/rename`,
//!    `GET /api/sessions/:id/export` Markdown ter-redaksi secret, `DELETE /api/sessions/:id`).
//! 3. Web API `GET /api/commands` & `POST /api/command` (`/commands`, `/rename`, `/export`, serta
//!    ekspansi perintah kustom `/deploy staging` yang mengembalikan `runPrompt`).
//! 4. Pagar estimasi token awal tugas ringan tetap `< 2.000` token (0 pemborosan token tambahan).

use async_trait::async_trait;
use selencode::agent::context::{analyze_token_breakdown, build_system_prompt};
use selencode::agent::plan::TurnMode;
use selencode::custom_commands::{expand_custom_command, list_custom_commands};
use selencode::providers::{Message, Role};
use selencode::security::ApprovalRequest;
use selencode::store::Store;
use selencode::tools::default_registry;
use selencode::tools::toolsets::{active_tool_specs, select_initial_toolsets};
use selencode::web::server::{
    start_web_server, WebChatExecutor, WebChatRequest, WebModelOption, WebServerConfig,
    WebStreamEvent,
};
use serde_json::{json, Value};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::mpsc;

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "selen_v0556_{label}_{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct NoopExec;
#[async_trait]
impl WebChatExecutor for NoopExec {
    async fn run_chat(
        &self,
        _req: WebChatRequest,
        _events: mpsc::Sender<WebStreamEvent>,
        _approvals: mpsc::Sender<ApprovalRequest>,
    ) {
    }
}

#[test]
fn custom_slash_commands_discover_and_expand_arguments_cleanly() {
    let ws = temp_dir("custom_cmds");
    let cmds_dir = ws.join(".selencode").join("commands");
    std::fs::create_dir_all(&cmds_dir).unwrap();

    // 1. Perintah dengan frontmatter YAML & placeholder $ARGUMENTS
    std::fs::write(
        cmds_dir.join("deploy.md"),
        "---\ndescription: Deploy aplikasi ke target lingkungan tertentu\n---\n\nJalankan pengecekan build lalu deploy ke target **$ARGUMENTS**.\n",
    )
    .unwrap();

    // 2. Perintah tanpa placeholder (argumen tambahan ditempel rapi)
    std::fs::write(
        cmds_dir.join("review-pr.md"),
        "# Review PR\nPeriksa diff keamanan dan potensi regresi performa.",
    )
    .unwrap();

    // 3. Nama berkas tak valid (spasi / karakter aneh) diabaikan
    std::fs::write(cmds_dir.join("invalid name!.md"), "abaikan").unwrap();

    let list = list_custom_commands(&ws);
    let deploy = list
        .iter()
        .find(|c| c.name == "deploy")
        .expect("perintah /deploy wajib terdeteksi");
    assert_eq!(deploy.scope, "project");
    assert!(deploy.takes_args);
    assert_eq!(
        deploy.description,
        "Deploy aplikasi ke target lingkungan tertentu"
    );
    assert!(list.iter().any(|c| c.name == "review-pr" && !c.takes_args));
    assert!(!list.iter().any(|c| c.name.contains(' ')));

    let exp1 = expand_custom_command(&ws, "/deploy staging-eu").expect("ekspansi /deploy wajib cocok");
    assert!(exp1.prompt.contains("target **staging-eu**"), "{}", exp1.prompt);

    let exp2 = expand_custom_command(&ws, "/review-pr modul auth").expect("ekspansi /review-pr wajib cocok");
    assert!(exp2.prompt.contains("Periksa diff keamanan"));
    assert!(exp2.prompt.contains("modul auth"));

    assert!(expand_custom_command(&ws, "/tidak-ada").is_none());

    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn web_session_management_fts_search_rename_export_delete_and_custom_commands() {
    let ws = temp_dir("web_v0556");
    let cmds_dir = ws.join(".selencode").join("commands");
    std::fs::create_dir_all(&cmds_dir).unwrap();
    std::fs::write(
        cmds_dir.join("audit-api.md"),
        "---\ndescription: Audit endpoint REST & autentikasi\n---\nAudit semua endpoint REST untuk: $ARGUMENTS\n",
    )
    .unwrap();

    let store = Arc::new(Store::open_at(&ws.join("selen.db")).unwrap());
    let sid1 = store
        .create_session(&ws.to_string_lossy(), "router", "m1", "Sesi Pembayaran")
        .unwrap();
    store
        .save_messages(
            &sid1,
            &[
                Message::text(
                    Role::User,
                    "Periksa webhook midtrans_invoice_9981 pada modul checkout.",
                ),
                Message::text(
                    Role::Assistant,
                    "Sudah dicek! Jangan simpan sk-1234567890abcdef1234567890abcdef di log.",
                ),
            ],
        )
        .unwrap();

    let sid2 = store
        .create_session(&ws.to_string_lossy(), "router", "m1", "Sesi Sementara")
        .unwrap();
    store
        .save_messages(&sid2, &[Message::text(Role::User, "Tes sementara saja")])
        .unwrap();

    let cfg = WebServerConfig {
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        default_workspace: ws.clone(),
        extra_workspaces: Vec::new(),
        env_allowed_workspaces: None,
        auth_token: None,
        ui_dir: None,
        active_provider: "router".into(),
        active_model: "m1".into(),
        key_configured: true,
        models: vec![WebModelOption {
            id: "m1".into(),
            label: "m1".into(),
        }],
    };
    let srv = start_web_server(cfg, store.clone(), Arc::new(NoopExec))
        .await
        .unwrap();
    let base = format!("http://{}", srv.addr);
    let client = reqwest::Client::new();

    // 1. /api/status melaporkan capability Paket B
    let st: Value = client
        .get(format!("{base}/api/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(st["capabilities"]["sessionSearch"], json!(true));
    assert_eq!(st["capabilities"]["sessionManage"], json!(true));
    assert_eq!(st["capabilities"]["customCommands"], json!(true));

    // 2. GET /api/commands mengembalikan `/audit-api`
    let cmds_res: Value = client
        .get(format!("{base}/api/commands"))
        .query(&[("cwd", ws.to_string_lossy().as_ref())])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let cmds = cmds_res["commands"].as_array().unwrap();
    assert!(cmds.iter().any(|c| c["cmd"] == json!("/audit-api")));

    // 3. POST /api/command `/audit-api billing` mengekspansi menjadi `runPrompt`
    let run_custom: Value = client
        .post(format!("{base}/api/command"))
        .json(&json!({"command": "/audit-api billing", "sessionId": sid1, "cwd": ws}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(run_custom["ok"], json!(true));
    assert!(
        run_custom["runPrompt"]
            .as_str()
            .unwrap_or("")
            .contains("Audit semua endpoint REST untuk: billing"),
        "{run_custom}"
    );

    // 4. GET /api/sessions/search?q=midtrans_invoice_9981 menemukan sid1 lewat FTS5 isi pesan!
    let search_res: Value = client
        .get(format!("{base}/api/sessions/search"))
        .query(&[("q", "midtrans_invoice_9981"), ("scope", "all")])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let hits = search_res["results"].as_array().unwrap();
    assert!(
        hits.iter().any(|h| h["id"] == json!(sid1)),
        "FTS5 search wajib menemukan sesi berdasarkan isi pesan: {search_res}"
    );

    // 5. POST /api/sessions/:id/rename memperbarui judul di SQLite
    let ren_res: Value = client
        .post(format!("{base}/api/sessions/{sid1}/rename"))
        .json(&json!({"title": "Audit Webhook Midtrans"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ren_res["ok"], json!(true));
    assert_eq!(
        store.session_by_id(&sid1).unwrap().unwrap().title,
        "Audit Webhook Midtrans"
    );

    // 6. GET /api/sessions/:id/export menghasilkan Markdown rapi & meredaksi secret
    let exp_resp = client
        .get(format!("{base}/api/sessions/{sid1}/export"))
        .send()
        .await
        .unwrap();
    assert_eq!(exp_resp.status().as_u16(), 200);
    let ct = exp_resp
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(ct.contains("text/markdown"), "{ct}");
    let md = exp_resp.text().await.unwrap();
    assert!(md.contains("# Audit Webhook Midtrans"), "{md}");
    assert!(md.contains("midtrans_invoice_9981"), "{md}");
    assert!(
        !md.contains("sk-1234567890abcdef1234567890abcdef"),
        "secret wajib ter-redaksi di ekspor Markdown: {md}"
    );

    // 7. DELETE /api/sessions/:id menghapus sid2 secara permanen
    let del_res: Value = client
        .delete(format!("{base}/api/sessions/{sid2}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(del_res["ok"], json!(true));
    assert!(store.session_by_id(&sid2).unwrap().is_none());

    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn lean_initial_prompt_stays_under_2000_tokens_v0556() {
    let ws = temp_dir("lean_2000");
    // Bahkan bila ada custom commands terpasang, prompt awal TIDAK boleh membesar sedikit pun!
    let cmds_dir = ws.join(".selencode").join("commands");
    std::fs::create_dir_all(&cmds_dir).unwrap();
    std::fs::write(cmds_dir.join("huge-cmd.md"), "instruksi panjang ".repeat(400)).unwrap();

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
        "regresi pagu token awal v0.5.56: {est} >= 2000"
    );
    let _ = std::fs::remove_dir_all(&ws);
}
