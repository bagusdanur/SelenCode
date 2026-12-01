//! Tes integrasi v0.5.45 — Unggah Berkas Web UI (`POST /api/uploads` + lampiran `POST /api/chat/stream`):
//! 1. Unggah `SKILL.md`, arsip `.zip` (base64), dan gambar `.png` (data URI base64) tersimpan
//!    aman di `<workspace>/.selencode/web_uploads/`, menolak workspace di luar allowlist (403),
//!    serta mensanitasi nama berbahaya (`../../etc/passwd`, `..\evil.sh`, `.env`) tanpa path traversal.
//! 2. `POST /api/chat/stream` menerima lampiran walau teks pesan kosong, memformat referensi
//!    `.md` (`read_file`), `.zip` (periksa/ekstrak arsip), dan gambar (`@<rel_path>`), serta
//!    menolak `relPath` traversal dengan 400.
//! 3. Penjaga prompt awal ramping agent utama (`< 2.000` token) tetap tak tersentuh.

use async_trait::async_trait;
use futures::StreamExt;
use selencode::agent::context::{analyze_token_breakdown, build_system_prompt};
use selencode::agent::plan::TurnMode;
use selencode::providers::{Message, Role};
use selencode::security::ApprovalRequest;
use selencode::store::Store;
use selencode::tools::default_registry;
use selencode::tools::toolsets::{active_tool_specs, select_initial_toolsets};
use selencode::web::server::{
    start_web_server, WebChatExecutor, WebChatRequest, WebModelOption, WebServerConfig,
    WebStreamEvent,
};
use selencode::web::uploads::DEFAULT_WEB_UPLOAD_CAPTION;
use serde_json::{json, Value};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "selen_v0545_{label}_{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn make_cfg(default_ws: PathBuf) -> WebServerConfig {
    WebServerConfig {
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        default_workspace: default_ws,
        extra_workspaces: Vec::new(),
        env_allowed_workspaces: None,
        auth_token: None,
        ui_dir: None,
        active_provider: "router".into(),
        active_model: "ag/gemini-4-neon-high".into(),
        key_configured: true,
        models: vec![WebModelOption {
            id: "ag/gemini-4-neon-high".into(),
            label: "neon-high".into(),
        }],
    }
}

struct CapturePromptExecutor {
    last_prompt: Arc<Mutex<String>>,
}

#[async_trait]
impl WebChatExecutor for CapturePromptExecutor {
    async fn run_chat(
        &self,
        req: WebChatRequest,
        events: mpsc::Sender<WebStreamEvent>,
        _approvals: mpsc::Sender<ApprovalRequest>,
    ) {
        if let Ok(mut g) = self.last_prompt.lock() {
            *g = req.message.clone();
        }
        let _ = events
            .send(WebStreamEvent::Start {
                run_id: req.run_id.clone(),
                session_id: "sess-upload".into(),
            })
            .await;
        let _ = events
            .send(WebStreamEvent::Done {
                session_id: "sess-upload".into(),
                final_text: "ok".into(),
            })
            .await;
    }
}

#[tokio::test]
async fn upload_api_saves_skill_md_zip_image_and_sanitizes_dangerous_names() {
    let root = temp_dir("upload_api");
    let ws = root.join("sandbox");
    let outside = root.join("outside");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let store = Arc::new(Store::open_at(&root.join("selen.db")).unwrap());
    let captured = Arc::new(Mutex::new(String::new()));

    let handle = start_web_server(
        make_cfg(ws.clone()),
        Arc::clone(&store),
        Arc::new(CapturePromptExecutor {
            last_prompt: Arc::clone(&captured),
        }),
    )
    .await
    .unwrap();
    let base = format!("http://{}", handle.addr);
    let client = reqwest::Client::new();

    // 0. /api/status melaporkan capabilities.fileUpload = true
    let st: Value = client
        .get(format!("{base}/api/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(st["capabilities"]["fileUpload"], true);

    // 1. Unggah SKILL.md lewat contentText
    let skill_md = "---\nname: demo-skill\ndescription: Skill contoh\n---\n# Demo Skill\n";
    let r_md: Value = client
        .post(format!("{base}/api/uploads"))
        .json(&json!({
            "cwd": ws.to_string_lossy(),
            "fileName": "SKILL.md",
            "mimeType": "text/markdown",
            "contentText": skill_md
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r_md["ok"], true);
    assert_eq!(r_md["file"]["isSkill"], true);
    assert_eq!(r_md["file"]["isImage"], false);
    assert_eq!(r_md["file"]["isArchive"], false);
    let md_rel = r_md["file"]["relPath"].as_str().unwrap();
    assert!(md_rel.starts_with(".selencode/web_uploads/web_"));
    assert_eq!(std::fs::read_to_string(ws.join(md_rel)).unwrap(), skill_md);

    // 2. Unggah berkas .zip lewat contentBase64 ("PK\x03\x04demo" -> base64 "UEsDBGRlbW8=")
    let r_zip: Value = client
        .post(format!("{base}/api/uploads"))
        .json(&json!({
            "cwd": ws.to_string_lossy(),
            "fileName": "my-skill-pack.zip",
            "mimeType": "application/zip",
            "contentBase64": "UEsDBGRlbW8="
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r_zip["ok"], true);
    assert_eq!(r_zip["file"]["isArchive"], true);
    let zip_rel = r_zip["file"]["relPath"].as_str().unwrap();
    assert_eq!(std::fs::read(ws.join(zip_rel)).unwrap(), b"PK\x03\x04demo");

    // 3. Unggah gambar PNG lewat data URI base64
    let r_img: Value = client
        .post(format!("{base}/api/uploads"))
        .json(&json!({
            "cwd": ws.to_string_lossy(),
            "fileName": "capture.png",
            "mimeType": "image/png",
            "contentBase64": "data:image/png;base64,iVBORw0KGgo="
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r_img["ok"], true);
    assert_eq!(r_img["file"]["isImage"], true);
    let img_rel = r_img["file"]["relPath"].as_str().unwrap();
    assert!(ws.join(img_rel).is_file());

    // 4. Nama berbahaya disanitasi ketat di dalam .selencode/web_uploads/ (0 traversal)
    for evil in ["../../etc/passwd", "..\\evil.sh", "C:\\win\\a.txt", ".env"] {
        let r_evil: Value = client
            .post(format!("{base}/api/uploads"))
            .json(&json!({
                "cwd": ws.to_string_lossy(),
                "fileName": evil,
                "contentText": "safe"
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(r_evil["ok"], true);
        let rel = r_evil["file"]["relPath"].as_str().unwrap();
        assert!(rel.starts_with(".selencode/web_uploads/web_"));
        assert!(!rel.contains(".."));
        assert_eq!(
            ws.join(rel).parent().unwrap(),
            ws.join(".selencode").join("web_uploads").as_path()
        );
    }

    // 5. Workspace di luar allowlist wajib ditolak 403
    let r_bad_ws = client
        .post(format!("{base}/api/uploads"))
        .json(&json!({
            "cwd": outside.to_string_lossy(),
            "fileName": "test.md",
            "contentText": "x"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r_bad_ws.status().as_u16(), 403);

    // 6. Kirim chat dengan 3 lampiran (SKILL.md + .zip + .png) TANPA teks -> prompt tersusun otomatis
    let r_chat = client
        .post(format!("{base}/api/chat/stream"))
        .json(&json!({
            "message": "",
            "cwd": ws.to_string_lossy(),
            "attachments": [r_md["file"], r_zip["file"], r_img["file"]]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r_chat.status().as_u16(), 200);
    let mut stream = r_chat.bytes_stream();
    while stream.next().await.is_some() {}

    let prompt = captured.lock().unwrap().clone();
    assert!(
        prompt.contains("[berkas diterima: SKILL.md") && prompt.contains("read_file"),
        "prompt harus menyertakan petunjuk baca SKILL.md: {prompt}"
    );
    assert!(
        prompt.contains("[berkas arsip diterima: my-skill-pack.zip")
            && prompt.contains("ekstrak"),
        "prompt harus menyertakan petunjuk arsip zip: {prompt}"
    );
    assert!(
        prompt.contains(&format!("@{img_rel}")),
        "prompt harus menyertakan referensi gambar @{img_rel}: {prompt}"
    );
    assert!(prompt.contains(DEFAULT_WEB_UPLOAD_CAPTION));

    // 7. Lampiran palsu dengan traversal `../../etc/passwd` wajib ditolak 400
    let r_forged = client
        .post(format!("{base}/api/chat/stream"))
        .json(&json!({
            "message": "baca ini",
            "cwd": ws.to_string_lossy(),
            "attachments": [{
                "name": "passwd",
                "relPath": "../../etc/passwd",
                "sizeBytes": 10
            }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r_forged.status().as_u16(), 400);

    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn main_agent_lean_prompt_cap_unchanged_v0545() {
    let dir = temp_dir("lean");
    let reg = default_registry();
    let all_specs = reg.specs();
    let simple_ts = select_initial_toolsets(
        "buat file hello.txt berisi Halo Dunia",
        &dir,
        false,
        TurnMode::Execute,
    );
    let simple_specs = active_tool_specs(&reg, &simple_ts, TurnMode::Execute);
    let sys = build_system_prompt(&dir, &simple_specs);
    let msgs = vec![
        Message::text(Role::System, sys),
        Message::text(Role::User, "buat file hello.txt berisi Halo Dunia"),
    ];
    let bd = analyze_token_breakdown(&msgs, &simple_specs, all_specs.len());
    assert!(bd.total_tokens() < 2_000, "total={}", bd.total_tokens());
    let _ = std::fs::remove_dir_all(&dir);
}
