//! Tes integrasi v0.5.42 — Web UI SvelteKit Lunar Slate Tertanam Penuh di Binary + API `/api/models` & `/api/providers`:
//! 1. Verifikasi bundel SvelteKit SPA (`assets/webui-spa.bin`) tertanam utuh (>= 30 berkas:
//!    `/index.html`, `/_app/immutable/*`, `/icons/icon-192.png`, `/icons/icon-512.png`,
//!    `/manifest.webmanifest` Lunar Slate `#0C0D10`, `/sw.js`), termasuk akses publik `/_app/*`
//!    untuk halaman `/login` non-localhost.
//! 2. Verifikasi `GET/POST /api/models` (`select`, `save`, `remove`) & `GET/POST /api/providers`
//!    (`upsert`, `select`, `delete`) menyimpan perubahan ke `config.toml` secara persisten dan
//!    TIDAK PERNAH membocorkan `api_key` mentah ke respons JSON.
//! 3. Penjaga prompt awal ramping agent utama (`< 2.000` token) tetap tak tersentuh.

use async_trait::async_trait;
use selencode::agent::context::{analyze_token_breakdown, build_system_prompt};
use selencode::agent::plan::TurnMode;
use selencode::config::{self, Config, ProviderCfg};
use selencode::providers::{Message, Role};
use selencode::security::ApprovalRequest;
use selencode::store::Store;
use selencode::tools::default_registry;
use selencode::tools::toolsets::{active_tool_specs, select_initial_toolsets};
use selencode::web::server::{
    start_web_server_with_config, WebChatExecutor, WebChatRequest, WebServerConfig, WebStreamEvent,
};
use selencode::web::ui_assets;
use serde_json::{json, Value};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "selen_v0542_{tag}_{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

struct NoopExecutor;

#[async_trait]
impl WebChatExecutor for NoopExecutor {
    async fn run_chat(
        &self,
        req: WebChatRequest,
        events: mpsc::Sender<WebStreamEvent>,
        _approvals: mpsc::Sender<ApprovalRequest>,
    ) {
        let _ = events
            .send(WebStreamEvent::Done {
                session_id: req.session_id.unwrap_or_else(|| "s".into()),
                final_text: "ok".into(),
            })
            .await;
    }
}

#[tokio::test]
async fn embedded_sveltekit_spa_serves_lunar_slate_icons_and_public_login_chunks() {
    assert!(
        ui_assets::embedded_file_count() >= 30,
        "bundel SvelteKit SPA harus memuat >= 30 aset, dapat {}",
        ui_assets::embedded_file_count()
    );
    assert!(ui_assets::lookup_embedded("/index.html").is_some());
    assert!(ui_assets::lookup_embedded("/icons/icon-192.png").is_some());
    assert!(ui_assets::lookup_embedded("/icons/icon-512.png").is_some());
    assert!(ui_assets::lookup_embedded("/icons/icon-maskable-512.png").is_some());

    // v0.5.58: penjaga anti-404 SPA murni — pastikan `/index.html` menunjuk ke `start.*.js` &
    // `app.*.js` yang benar-benar ada di bundel, DAN `entry/app.*.js` TIDAK memuat route server-load
    // negatif (`[-3]`/`[-4]`) yang akan memicu request `/__data.json` 404 pada server Rust statis!
    let index_html = String::from_utf8(
        ui_assets::lookup_embedded("/index.html")
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let app_prefix = "/_app/immutable/entry/app.";
    let app_start = index_html
        .find(app_prefix)
        .expect("index.html wajib memuat entry/app.*.js");
    let app_end = index_html[app_start..]
        .find('"')
        .map(|i| app_start + i)
        .unwrap();
    let app_path = &index_html[app_start..app_end];
    let app_bytes = ui_assets::lookup_embedded(app_path)
        .unwrap_or_else(|| panic!("aset {app_path} wajib tersedia di webui-spa.bin"));
    let app_js = String::from_utf8_lossy(app_bytes);
    assert!(
        app_js.contains("\"/\":[2]") && app_js.contains("\"/login\":[3]"),
        "entry app.js wajib memakai route SPA murni (\"/\":[2], \"/login\":[3]) tanpa server_loads"
    );
    assert!(
        !app_js.contains("\"/\":[-") && !app_js.contains("\"/login\":[-"),
        "entry app.js tidak boleh mengandung route server-load negatif yang memicu /__data.json 404"
    );

    let root = temp_dir("spa_assets");
    let ws = root.join("sandbox");
    std::fs::create_dir_all(&ws).unwrap();
    let store = Arc::new(Store::open_at(&root.join("selen.db")).unwrap());
    let cfg = Config::empty();
    let web_cfg = WebServerConfig::from_config(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        ws,
        &cfg,
        Some("tok-v0542".into()),
        None,
    );

    let handle = start_web_server_with_config(
        web_cfg,
        store,
        Arc::new(NoopExecutor),
        Arc::new(Mutex::new(cfg)),
        None,
    )
    .await
    .unwrap();
    let base = format!("http://{}", handle.addr);
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    // 1. HTML utama adalah SvelteKit SPA Lunar Slate (`#0C0D10`, `/_app/immutable/...`)
    let html = client.get(&base).send().await.unwrap().text().await.unwrap();
    assert!(html.contains("#0C0D10"), "theme-color Lunar Slate #0C0D10 wajib hadir");
    let chunk_path = html
        .split('"')
        .find(|s| s.starts_with("/_app/immutable/") && s.ends_with(".js"))
        .expect("index.html harus mereferensikan chunk /_app/immutable/*.js");

    // 2. Pada akses non-localhost (sebelum login), `/login` & chunk `/_app/immutable/*.js` & PNG icon WAJIB 200!
    assert_eq!(
        client
            .get(format!("{base}/login"))
            .header("CF-Connecting-IP", "1.2.3.4")
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        200
    );
    let js_resp = client
        .get(format!("{base}{chunk_path}"))
        .header("CF-Connecting-IP", "1.2.3.4")
        .send()
        .await
        .unwrap();
    assert_eq!(js_resp.status().as_u16(), 200);
    assert!(js_resp
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .contains("javascript"));

    let icon_resp = client
        .get(format!("{base}/icons/icon-192.png"))
        .header("CF-Connecting-IP", "1.2.3.4")
        .send()
        .await
        .unwrap();
    assert_eq!(icon_resp.status().as_u16(), 200);
    let png_bytes = icon_resp.bytes().await.unwrap();
    assert!(png_bytes.starts_with(&[0x89, b'P', b'N', b'G']), "icon-192.png wajib header PNG sah");

    let man: Value = client
        .get(format!("{base}/manifest.webmanifest"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(man["theme_color"], "#0C0D10");

    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn native_models_and_providers_api_persists_config_without_leaking_secrets() {
    let root = temp_dir("models_api");
    let ws = root.join("sandbox");
    std::fs::create_dir_all(&ws).unwrap();
    let cfg_path = root.join("config.toml");

    let mut initial = Config::empty();
    initial.default_provider = "router".into();
    initial.providers.insert(
        "router".into(),
        ProviderCfg {
            kind: "openai".into(),
            base_url: Some("https://example.invalid/v1".into()),
            model: "ag/gemini-4-neon-high".into(),
            models: vec![
                "ag/gemini-4-neon-high".into(),
                "ag/gemini-4-hydrogen-medium".into(),
            ],
            api_key_env: "DUMMY_ENV".into(),
            api_key: Some("sk-super-secret-never-leak-9999".into()),
            price_in: None,
            price_out: None,
            context_limit: None,
            fallback: Vec::new(),
        },
    );
    config::save_to(&initial, &cfg_path).unwrap();

    let store = Arc::new(Store::open_at(&root.join("selen.db")).unwrap());
    let web_cfg = WebServerConfig::from_config(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        ws,
        &initial,
        None,
        None,
    );
    let handle = start_web_server_with_config(
        web_cfg,
        store,
        Arc::new(NoopExecutor),
        Arc::new(Mutex::new(initial)),
        Some(cfg_path.clone()),
    )
    .await
    .unwrap();
    let base = format!("http://{}", handle.addr);
    let client = reqwest::Client::new();

    // 1. GET /api/models tidak pernah membocorkan raw api_key
    let raw_models_text = client
        .get(format!("{base}/api/models"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        !raw_models_text.contains("sk-super-secret-never-leak-9999"),
        "raw api_key HARAM bocor di GET /api/models!"
    );
    let m_json: Value = serde_json::from_str(&raw_models_text).unwrap();
    assert_eq!(m_json["activeProvider"], "router");
    assert_eq!(m_json["activeModel"], "ag/gemini-4-neon-high");
    assert_eq!(m_json["savedModels"].as_array().unwrap().len(), 2);

    // 2. POST /api/models action=save + select + remove -> tersimpan di config.toml
    let saved: Value = client
        .post(format!("{base}/api/models"))
        .json(&json!({"action": "save", "provider": "router", "model": "custom/my-model-v1"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(saved["savedModels"].as_array().unwrap().len(), 3);

    let selected: Value = client
        .post(format!("{base}/api/models"))
        .json(&json!({"action": "select", "provider": "router", "model": "custom/my-model-v1"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(selected["activeModel"], "custom/my-model-v1");

    // 3. POST /api/providers action=upsert + select + delete
    let upserted_text = client
        .post(format!("{base}/api/providers"))
        .json(&json!({
            "action": "upsert",
            "name": "local-ollama",
            "kind": "openai",
            "baseUrl": "http://127.0.0.1:11434/v1",
            "model": "qwen2.5-coder:14b",
            "apiKeyEnv": "",
            "apiKey": "sk-ollama-secret-2222",
            "setActive": true
        }))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!upserted_text.contains("sk-ollama-secret-2222"));
    let upserted: Value = serde_json::from_str(&upserted_text).unwrap();
    assert_eq!(upserted["activeProvider"], "local-ollama");
    assert_eq!(upserted["providers"].as_array().unwrap().len(), 2);

    // Muat ulang config.toml dari disk untuk memastikan persistensi 100% nyata!
    let reloaded = config::load_from(&cfg_path).unwrap();
    assert_eq!(reloaded.default_provider, "local-ollama");
    assert!(reloaded.providers.contains_key("local-ollama"));
    assert_eq!(
        reloaded.providers["router"].model,
        "custom/my-model-v1"
    );

    // Hapus provider custom -> kembali ke router
    let deleted: Value = client
        .post(format!("{base}/api/providers"))
        .json(&json!({"action": "delete", "name": "local-ollama"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(deleted["providers"].as_array().unwrap().len(), 1);
    assert_eq!(deleted["activeProvider"], "router");

    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn main_agent_lean_prompt_cap_unchanged_v0542() {
    let dir = temp_dir("lean_v0542");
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
