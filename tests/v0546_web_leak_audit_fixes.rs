//! Tes regresi & hardening menyeluruh v0.5.46:
//! 1. Sesi baru `selen web` memakai progressive toolsets & menyimpan `Role::System` ke SQLite.
//! 2. Emergency context-overflow compaction mem-persist hasil kompresi ke SQLite.
//! 3. `prune_stale_web_uploads` membatasi berkas `web_*` tanpa menyentuh berkas non-`web_`.
//! 4. Keamanan Web UI: CSRF `Origin`/`Sec-Fetch-Site` ditolak 403, Host IPv6 `[::1]:4320` lolos localhost.
//! 5. Ekonomi token & output: `effective_openai_max_output_tokens` menaikkan lantai model reasoning (`neon-medium` -> 32768),
//!    `cache_control` aktif untuk proxy Claude lokal + `tools.last()`, `strip_old_image_blocks_in_snapshot`,
//!    dan `reanchor_current_turn_user_idx` melewati pesan sintetis gambar `read_file`.
//! 6. Keamanan Sandbox/Secret/SSRF: redaksi YAML/header tanpa kutip + `sessions.title` teredaksi,
//!    `is_forbidden_command` (rm -rv -f /, $PREFIX, rd /s/q, /sbin/mkfs, /dev/block/), dan pagar prompt awal `< 2.000` token.

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use selencode::agent::context::{
    analyze_token_breakdown, build_system_prompt, reanchor_current_turn_user_idx,
    strip_old_image_blocks_in_snapshot,
};
use selencode::agent::plan::TurnMode;
use selencode::agent::ui::UiEvent;
use selencode::agent::{run_turn_mode, run_turn_ui_mode};
use selencode::providers::openai::{
    apply_openai_envelope_cache_control_with_tools, effective_openai_max_output_tokens,
    should_apply_openai_envelope_cache_control,
};
use selencode::providers::{
    AssistantReply, Block, Message, Provider, Role, StreamEvent, ToolSpec, Usage,
};
use selencode::security::{is_forbidden_command, redact_secrets};
use selencode::store::Store;
use selencode::tools::toolsets::{active_tool_specs, select_initial_toolsets};
use selencode::tools::{default_registry, Ctx};
use selencode::web::auth::{check_csrf_origin, is_direct_localhost};
use selencode::web::uploads::prune_stale_web_uploads;
use serde_json::json;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "selen_v0546_{tag}_{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

struct InspectProvider {
    seen_tool_counts: Mutex<Vec<usize>>,
}

#[async_trait]
impl Provider for InspectProvider {
    fn model_name(&self) -> &str {
        "test-lean-web"
    }

    async fn stream_chat(
        &self,
        _messages: &[Message],
        tools: &[ToolSpec],
        _tx: mpsc::Sender<StreamEvent>,
    ) -> Result<AssistantReply> {
        self.seen_tool_counts.lock().unwrap().push(tools.len());
        Ok(AssistantReply {
            text: "Halo!".into(),
            tool_calls: vec![],
            finish_reason: Some("stop".into()),
            usage: Some(Usage {
                input_tokens: 900,
                output_tokens: 20,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            }),
        })
    }
}

struct OverflowOnceProvider {
    calls: AtomicUsize,
}

#[async_trait]
impl Provider for OverflowOnceProvider {
    fn model_name(&self) -> &str {
        "test-overflow-model"
    }

    async fn stream_chat(
        &self,
        _messages: &[Message],
        _tools: &[ToolSpec],
        _tx: mpsc::Sender<StreamEvent>,
    ) -> Result<AssistantReply> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            return Err(anyhow!(
                "HTTP 400 Bad Request: maximum context length exceeded (please reduce the length of the messages)"
            ));
        }
        Ok(AssistantReply {
            text: "Pulih sesudah compaction darurat.".into(),
            tool_calls: vec![],
            finish_reason: Some("stop".into()),
            usage: Some(Usage {
                input_tokens: 1_500,
                output_tokens: 30,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            }),
        })
    }
}

#[tokio::test]
async fn web_new_session_uses_progressive_tools_and_persists_system_prompt() {
    let dir = temp_dir("web_lean");
    let store = Arc::new(Store::open_at(&dir.join("selen.db")).unwrap());
    let sid = store
        .create_session(&dir.to_string_lossy(), "router", "test-lean-web", "Halo web")
        .unwrap();

    let registry = default_registry();
    let all_tool_count = registry.specs().len();
    let prov = Arc::new(InspectProvider {
        seen_tool_counts: Mutex::new(Vec::new()),
    });

    let mut ctx = Ctx::new(dir.clone(), true);
    ctx.store = Some(Arc::clone(&store));
    ctx.session_id = Some(sid.clone());

    let mut messages: Vec<Message> = Vec::new();
    let (ui_tx, _ui_rx) = mpsc::channel::<UiEvent>(32);
    let reply = run_turn_ui_mode(
        prov.clone(),
        &registry,
        &ctx,
        &mut messages,
        "buat file hello.txt berisi Halo Dunia",
        4,
        ui_tx,
        TurnMode::Execute,
    )
    .await
    .unwrap();
    assert_eq!(reply, "Halo!");

    let sent_tools = prov.seen_tool_counts.lock().unwrap()[0];
    assert!(
        sent_tools < all_tool_count,
        "selen web wajib memakai progressive toolsets ({sent_tools} < {all_tool_count})"
    );

    let reloaded = store.load_messages(&sid).unwrap();
    assert!(reloaded.len() >= 3);
    assert_eq!(reloaded[0].role, Role::System);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn emergency_overflow_compaction_persists_to_sqlite() {
    let dir = temp_dir("overflow_persist");
    let store = Arc::new(Store::open_at(&dir.join("selen.db")).unwrap());
    let sid = store
        .create_session(
            &dir.to_string_lossy(),
            "router",
            "test-overflow-model",
            "Overflow test",
        )
        .unwrap();

    let mut messages = vec![Message::text(Role::System, "Sistem SelenCode")];
    for i in 0..14 {
        messages.push(Message::text(
            Role::User,
            format!("Pertanyaan panjang #{i}: {}", "detail ".repeat(40)),
        ));
        messages.push(Message::text(
            Role::Assistant,
            format!("Jawaban panjang #{i}: {}", "ringkasan ".repeat(40)),
        ));
    }
    for m in &messages {
        store.save_message(&sid, m).unwrap();
    }
    let before_db_count = store.load_messages(&sid).unwrap().len();
    assert_eq!(before_db_count, 29);

    let registry = default_registry();
    let prov = Arc::new(OverflowOnceProvider {
        calls: AtomicUsize::new(0),
    });
    let mut ctx = Ctx::new(dir.clone(), true);
    ctx.store = Some(Arc::clone(&store));
    ctx.session_id = Some(sid.clone());
    ctx.context_limit_tokens = 200_000;

    let reply = run_turn_mode(
        prov.clone(),
        &registry,
        &ctx,
        &mut messages,
        "lanjutkan ringkas",
        4,
        TurnMode::Execute,
    )
    .await
    .unwrap();
    assert!(reply.contains("Pulih sesudah compaction darurat"));
    assert_eq!(prov.calls.load(Ordering::SeqCst), 2);

    let after_db_count = store.load_messages(&sid).unwrap().len();
    assert!(
        after_db_count < before_db_count,
        "Emergency overflow compaction wajib mem-persist pesan terkompresi ke SQLite (before={before_db_count}, after={after_db_count})"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn web_csrf_ipv6_and_upload_retention_hardening() {
    // 1. IPv6 localhost `[::1]:4320` wajib terdeteksi sebagai localhost
    let mut h_v6 = HashMap::new();
    h_v6.insert("host".into(), "[::1]:4320".into());
    assert!(is_direct_localhost(IpAddr::V6(Ipv6Addr::LOCALHOST), &h_v6));

    // 2. CSRF cross-origin POST ke /api/chat/stream wajib ditolak
    let mut h_evil = HashMap::new();
    h_evil.insert("host".into(), "127.0.0.1:4320".into());
    h_evil.insert("origin".into(), "https://evil.example".into());
    assert!(check_csrf_origin("POST", "/api/chat/stream", &h_evil).is_err());

    let mut h_sfs = HashMap::new();
    h_sfs.insert("host".into(), "127.0.0.1:4320".into());
    h_sfs.insert("sec-fetch-site".into(), "cross-site".into());
    assert!(check_csrf_origin("POST", "/api/chat/stream", &h_sfs).is_err());

    // Same-origin POST wajib lolos
    let mut h_ok = HashMap::new();
    h_ok.insert("host".into(), "127.0.0.1:4320".into());
    h_ok.insert("origin".into(), "http://127.0.0.1:4320".into());
    h_ok.insert("sec-fetch-site".into(), "same-origin".into());
    assert!(check_csrf_origin("POST", "/api/chat/stream", &h_ok).is_ok());

    // 3. Retensi web_uploads membatasi jumlah berkas `web_*`
    let dir = temp_dir("prune_uploads");
    let up = dir.join(".selencode").join("web_uploads");
    std::fs::create_dir_all(&up).unwrap();
    for i in 0..6 {
        std::fs::write(up.join(format!("web_100000{i}_demo.md")), format!("isi {i}")).unwrap();
    }
    std::fs::write(up.join("README.txt"), "jangan dihapus").unwrap();
    assert_eq!(prune_stale_web_uploads(&dir, 0, 3), 3);
    assert!(up.join("README.txt").is_file());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn token_cache_reasoning_max_tokens_image_strip_and_security_hardening() {
    // 1. Model reasoning/Gemini-4/Neon otomatis terangkat ke 32768 walau config lama 8192
    assert_eq!(
        effective_openai_max_output_tokens("ag/gemini-4-neon-medium", 8192),
        32_768
    );
    assert_eq!(
        effective_openai_max_output_tokens("ag/claude-opus-4-6-thinking", 8192),
        32_768
    );
    assert_eq!(effective_openai_max_output_tokens("gpt-4o", 16384), 16_384);

    // 2. Proxy Claude lokal (9Router/LiteLLM) kini mendapat cache_control + tools.last() <= 4 marker
    assert!(should_apply_openai_envelope_cache_control(
        "http://127.0.0.1:20129/v1",
        "ag/claude-sonnet-4-6"
    ));
    let mut wire = vec![
        json!({"role": "system", "content": "Sistem"}),
        json!({"role": "user", "content": "Halo 1"}),
        json!({"role": "assistant", "content": "Jawab 1"}),
        json!({"role": "user", "content": "Halo 2"}),
    ];
    let mut tools = vec![json!({"type": "function", "function": {"name": "read_file"}})];
    apply_openai_envelope_cache_control_with_tools(&mut wire, &mut tools);
    assert_eq!(tools[0]["cache_control"]["type"], "ephemeral");

    // 3. Pemangkasan gambar base64 lama di snapshot (TUI/Plain/Web)
    let mut snap = vec![
        Message::text(Role::System, "Sys"),
        Message {
            role: Role::User,
            content: vec![
                Block::Text("lihat gambar lama".into()),
                Block::Image {
                    media_type: "image/png".into(),
                    data_base64: "AAAA".repeat(100),
                },
            ],
        },
        Message::text(Role::Assistant, "ok 1"),
        Message::text(Role::User, "pesan 2"),
        Message::text(Role::Assistant, "ok 2"),
        Message::text(Role::User, "pesan 3"),
    ];
    assert_eq!(strip_old_image_blocks_in_snapshot(&mut snap, 4), 1);
    assert!(snap[1]
        .content
        .iter()
        .all(|b| !matches!(b, Block::Image { .. })));

    // 4. `reanchor_current_turn_user_idx` melewati pesan sintetis gambar `read_file`
    let msgs = vec![
        Message::text(Role::System, "Sys"),
        Message::text(Role::User, "cek screenshot.png"),
        Message::text(Role::Assistant, "baik"),
        Message::text(
            Role::User,
            "[Lampiran gambar dari read_file: screenshot.png]",
        ),
    ];
    assert_eq!(reanchor_current_turn_user_idx(&msgs), Some(1));

    // 5. Redaksi rahasia YAML/HTTP header tanpa kutip + sessions.title tidak bocor rahasia
    let leaked = "api_key: supersecretvalue12345\nX-Api-Key: anothersecretvalue999";
    let redacted = redact_secrets(leaked);
    assert!(!redacted.contains("supersecretvalue12345"), "{redacted}");
    assert!(!redacted.contains("anothersecretvalue999"), "{redacted}");

    let dir = temp_dir("secret_title");
    let store = Store::open_at(&dir.join("selen.db")).unwrap();
    let sid = store
        .create_session(&dir.to_string_lossy(), "router", "m", "(sesi baru)")
        .unwrap();
    store
        .save_message(
            &sid,
            &Message::text(Role::User, "tolong cek api_key: sk-secret999999999999"),
        )
        .unwrap();
    let info = store.session_by_id(&sid).unwrap().unwrap();
    assert!(
        !info.title.contains("sk-secret999999999999"),
        "sessions.title tidak boleh menyimpan secret mentah: {}",
        info.title
    );
    let _ = std::fs::remove_dir_all(&dir);

    // 6. Hardening is_forbidden_command (Termux $PREFIX, /dev/block, Windows rd /s/q, /sbin/mkfs)
    assert!(is_forbidden_command("rm -rv -f /"));
    assert!(is_forbidden_command("rm -rf $PREFIX"));
    assert!(is_forbidden_command("rd /s/q C:\\"));
    assert!(is_forbidden_command("/sbin/mkfs.ext4 /dev/sda1"));
    assert!(is_forbidden_command("dd if=/dev/zero of=/dev/block/sda"));
}

#[test]
fn main_agent_lean_prompt_cap_unchanged_v0546() {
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
