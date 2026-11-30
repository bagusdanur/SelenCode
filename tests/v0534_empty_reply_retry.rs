//! Uji regresi & penerimaan v0.5.34:
//! - Retry otomatis tepat SATU KALI di loop agent saat model mengembalikan penyelesaian kosong
//!   nol-konten (tanpa teks, tanpa tool call, dan bukan terpotong `finish_reason=length`).
//! - Menggunakan baik mock Provider langsung maupun mock HTTP server OpenAI-compatible nyata
//!   (`OpenAiProvider`) sebagaimana harness penerimaan Muse.

use anyhow::Result;
use async_trait::async_trait;
use selencode::agent::ui::UiEvent;
use selencode::agent::{run_turn_counted, run_turn_ui};
use selencode::config::SandboxCfg;
use selencode::providers::openai::OpenAiProvider;
use selencode::providers::{
    AssistantReply, Message, Provider, ProviderTimeouts, StreamEvent, ToolCall, ToolSpec, Usage,
};
use selencode::sandbox::SandboxController;
use selencode::store::Store;
use selencode::tools::{default_registry, Ctx, Registry, Tool};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "selencode_v0534_{tag}_{}_{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Jalankan server HTTP lokal OpenAI-compatible tiruan (SSE streaming) yang membalas
/// sesuai daftar `sse_bodies` berdasarkan urutan permintaan masuk, sambil menghitung total request.
async fn spawn_mock_openai_sse_server(
    sse_bodies: Vec<String>,
) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}/v1");
    let req_count = Arc::new(AtomicUsize::new(0));
    let req_count_bg = req_count.clone();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let idx = req_count_bg.fetch_add(1, Ordering::SeqCst);
            let body = sse_bodies
                .get(idx)
                .or_else(|| sse_bodies.last())
                .cloned()
                .unwrap_or_default();
            tokio::spawn(async move {
                let mut buf = [0u8; 8192];
                let _ = stream.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\n\
                     Content-Type: text/event-stream\r\n\
                     Content-Length: {}\r\n\
                     Connection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (base_url, req_count, handle)
}

fn sse_empty_completion() -> String {
    "data: {\"id\":\"e1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n\
     data: [DONE]\n\n"
        .to_string()
}

fn sse_text_completion(text: &str) -> String {
    let escaped = serde_json::to_string(text).unwrap();
    format!(
        "data: {{\"id\":\"ok1\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":{escaped}}},\"finish_reason\":null}}]}}\n\n\
         data: {{\"id\":\"ok1\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}],\"usage\":{{\"prompt_tokens\":120,\"completion_tokens\":18}}}}\n\n\
         data: [DONE]\n\n"
    )
}

#[tokio::test]
async fn v0534_openai_mock_empty_then_normal_recovers_without_cap_and_logs_trace() {
    let dir = temp_dir("empty-then-ok");
    let store = Arc::new(Store::open_at(&dir.join("selen.db")).unwrap());
    let sid = store
        .create_session(&dir.to_string_lossy(), "mock", "mock-openai", "Retry kosong")
        .unwrap();
    let audit_path = dir.join("audit.jsonl");
    let sandbox = Arc::new(SandboxController::from_config(
        &SandboxCfg::default(),
        audit_path.clone(),
    ));

    let (base_url, req_count, server_handle) = spawn_mock_openai_sse_server(vec![
        sse_empty_completion(),
        sse_text_completion("Disk VPS tersedia 42 GB, RAM 8 GB."),
    ])
    .await;

    let prov: Arc<dyn Provider> = Arc::new(OpenAiProvider::with_timeouts(
        base_url,
        "mock-key".into(),
        "mock-openai".into(),
        1024,
        ProviderTimeouts::default(),
    ));
    let reg = default_registry();
    let mut single_retry_guard = selencode::config::GuardCfg::default();
    single_retry_guard.empty_reply_max_retries = 1;
    let ctx = Ctx::new(dir.clone(), true)
        .with_guard(single_retry_guard)
        .with_api_retry(3, 0)
        .with_store(store.clone(), sid.clone())
        .with_sandbox(sandbox.clone());

    let (ui_tx, mut ui_rx) = mpsc::channel::<UiEvent>(64);
    let mut msgs = Vec::new();
    let ans = run_turn_ui(
        prov,
        &reg,
        &ctx,
        &mut msgs,
        "Disk atau Spec vps sekarang brpa",
        4,
        ui_tx,
    )
    .await
    .unwrap();
    server_handle.abort();

    // 1. Tepat 2 permintaan ke mock (1 kosong + 1 retry) dan jawaban asli tanpa cap!
    assert_eq!(req_count.load(Ordering::SeqCst), 2);
    assert_eq!(ans.trim(), "Disk VPS tersedia 42 GB, RAM 8 GB.");
    assert!(
        !ans.contains("[Respons model kosong]"),
        "retry berhasil tidak boleh memasang cap kosong: {ans}"
    );

    // 2. Riwayat pesan bersih: tidak ada pesan pengguna palsu / bisikan tersimpan.
    let user_msgs: Vec<_> = msgs
        .iter()
        .filter(|m| m.role == selencode::providers::Role::User)
        .collect();
    assert_eq!(user_msgs.len(), 1);

    // 3. Jejak retry tercatat di UiEvent::Info, audit.jsonl, dan call_token_metrics (2 baris)!
    let mut infos = Vec::new();
    while let Ok(ev) = ui_rx.try_recv() {
        if let UiEvent::Info(s) = ev {
            infos.push(s);
        }
    }
    assert!(
        infos
            .iter()
            .any(|s| s.contains("Respons model kosong") && s.contains("(1/")),
        "harus ada jejak UiEvent::Info retry kosong, dapat: {infos:?}"
    );
    let audits = sandbox.recent_audit_entries(20);
    assert!(
        audits
            .iter()
            .any(|e| e.action == "empty_reply_retry" && e.detail.contains("attempt=1/")),
        "harus ada jejak empty_reply_retry di audit.jsonl: {audits:?}"
    );
    let metrics = store.session_token_metrics(&sid).unwrap();
    assert_eq!(
        metrics.calls,
        2,
        "kedua percobaan (kosong + retry) wajib tercatat di call_token_metrics"
    );
}

#[tokio::test]
async fn v0534_openai_mock_always_empty_retries_exactly_once_then_installs_cap() {
    let dir = temp_dir("always-empty");
    let store = Arc::new(Store::open_at(&dir.join("selen.db")).unwrap());
    let sid = store
        .create_session(&dir.to_string_lossy(), "mock", "mock-openai", "Selalu kosong")
        .unwrap();
    let audit_path = dir.join("audit.jsonl");
    let sandbox = Arc::new(SandboxController::from_config(
        &SandboxCfg::default(),
        audit_path.clone(),
    ));

    let (base_url, req_count, server_handle) =
        spawn_mock_openai_sse_server(vec![sse_empty_completion()]).await;

    let prov: Arc<dyn Provider> = Arc::new(OpenAiProvider::with_timeouts(
        base_url,
        "mock-key".into(),
        "mock-openai".into(),
        1024,
        ProviderTimeouts::default(),
    ));
    let reg = default_registry();
    let mut single_retry_guard = selencode::config::GuardCfg::default();
    single_retry_guard.empty_reply_max_retries = 1;
    let ctx = Ctx::new(dir.clone(), true)
        .with_guard(single_retry_guard)
        .with_api_retry(3, 0)
        .with_store(store.clone(), sid.clone())
        .with_sandbox(sandbox.clone());

    let mut msgs = Vec::new();
    let (ans, _) = run_turn_counted(prov, &reg, &ctx, &mut msgs, "Kenapa gitu", 4)
        .await
        .unwrap();
    server_handle.abort();

    // Batas keras: TEPAT 1 retry -> total permintaan ke mock untuk langkah itu = 2!
    assert_eq!(
        req_count.load(Ordering::SeqCst),
        2,
        "mock selalu kosong wajib berhenti sesudah tepat 1 retry (total 2 request)"
    );
    assert!(
        ans.contains("[Respons model kosong] Model tidak menghasilkan teks maupun aksi tool pada langkah ini."),
        "cap kosong wajib terpasang persis seperti perilaku semula: {ans}"
    );
    let audits = sandbox.recent_audit_entries(20);
    let retry_audits: Vec<_> = audits
        .iter()
        .filter(|e| e.action == "empty_reply_retry")
        .collect();
    assert_eq!(retry_audits.len(), 1, "audit retry kosong harus tepat 1 kali");
    assert_eq!(store.session_token_metrics(&sid).unwrap().calls, 2);
}

#[tokio::test]
async fn v0534_retry_does_not_repeat_prior_tool_step_and_accounts_both_usages() {
    let dir = temp_dir("no-double-side-effect");
    let store = Arc::new(Store::open_at(&dir.join("selen.db")).unwrap());
    let sid = store
        .create_session(&dir.to_string_lossy(), "mock", "mock-seq", "No side effect")
        .unwrap();
    let tool_execs = Arc::new(AtomicUsize::new(0));

    struct CountingTool {
        hits: Arc<AtomicUsize>,
    }
    #[async_trait]
    impl Tool for CountingTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "read_file".into(),
                description: "counting tool".into(),
                parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}),
            }
        }
        async fn run(&self, _args: Value, _ctx: &Ctx) -> Result<String> {
            self.hits.fetch_add(1, Ordering::SeqCst);
            Ok("isi berkas OK".into())
        }
    }

    struct StepThenEmptyThenOkProv {
        calls: Arc<AtomicUsize>,
    }
    #[async_trait]
    impl Provider for StepThenEmptyThenOkProv {
        fn model_name(&self) -> &str {
            "mock-seq"
        }
        async fn stream_chat(
            &self,
            _msgs: &[Message],
            _tools: &[ToolSpec],
            _tx: mpsc::Sender<StreamEvent>,
        ) -> Result<AssistantReply> {
            match self.calls.fetch_add(1, Ordering::SeqCst) {
                // Langkah 0: panggil tool 1x.
                0 => Ok(AssistantReply {
                    text: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "c1".into(),
                        name: "read_file".into(),
                        args: json!({"path": "a.txt"}),
                    }],
                    finish_reason: Some("tool_calls".into()),
                    usage: Some(Usage {
                        input_tokens: 100,
                        output_tokens: 10,
                        ..Default::default()
                    }),
                }),
                // Langkah 1 percobaan 1: kosong nol-konten dengan usage dilaporkan.
                1 => Ok(AssistantReply {
                    text: String::new(),
                    tool_calls: Vec::new(),
                    finish_reason: Some("stop".into()),
                    usage: Some(Usage {
                        input_tokens: 150,
                        output_tokens: 0,
                        ..Default::default()
                    }),
                }),
                // Langkah 1 percobaan 2 (retry): jawaban normal.
                _ => Ok(AssistantReply {
                    text: "Isi berkas sudah kubaca: OK.".into(),
                    tool_calls: Vec::new(),
                    finish_reason: Some("stop".into()),
                    usage: Some(Usage {
                        input_tokens: 150,
                        output_tokens: 25,
                        ..Default::default()
                    }),
                }),
            }
        }
    }

    let prov_calls = Arc::new(AtomicUsize::new(0));
    let prov: Arc<dyn Provider> = Arc::new(StepThenEmptyThenOkProv {
        calls: prov_calls.clone(),
    });
    let reg = Registry::new().register(Arc::new(CountingTool {
        hits: tool_execs.clone(),
    }));
    let ctx = Ctx::new(dir.clone(), true).with_store(store.clone(), sid.clone());
    let mut msgs = Vec::new();
    let (ans, usage_opt) = run_turn_counted(prov, &reg, &ctx, &mut msgs, "Baca a.txt", 4)
        .await
        .unwrap();

    // Tool pada langkah 0 TIDAK pernah dieksekusi ulang saat langkah 1 di-retry!
    assert_eq!(tool_execs.load(Ordering::SeqCst), 1);
    assert_eq!(prov_calls.load(Ordering::SeqCst), 3);
    assert_eq!(ans.trim(), "Isi berkas sudah kubaca: OK.");
    assert!(!ans.contains("[Respons model kosong]"));

    // Akuntansi jujur: ketiga panggilan (100+150+150 in = 400; 10+0+25 out = 35) tercatat utuh!
    let u = usage_opt.unwrap();
    assert_eq!(u.input_tokens, 400);
    assert_eq!(u.output_tokens, 35);
    assert_eq!(store.total_usage(&sid).unwrap(), (400, 35));
}

#[tokio::test]
async fn v0534_truncated_length_reply_is_not_retried() {
    let dir = temp_dir("truncated-no-retry");
    let prov_calls = Arc::new(AtomicUsize::new(0));

    struct TruncatedProv {
        calls: Arc<AtomicUsize>,
    }
    #[async_trait]
    impl Provider for TruncatedProv {
        fn model_name(&self) -> &str {
            "mock-trunc"
        }
        async fn stream_chat(
            &self,
            _msgs: &[Message],
            _tools: &[ToolSpec],
            _tx: mpsc::Sender<StreamEvent>,
        ) -> Result<AssistantReply> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(AssistantReply {
                text: String::new(),
                tool_calls: Vec::new(),
                finish_reason: Some("length".into()),
                usage: None,
            })
        }
    }

    let prov: Arc<dyn Provider> = Arc::new(TruncatedProv {
        calls: prov_calls.clone(),
    });
    let reg = default_registry();
    let ctx = Ctx::new(dir, true);
    let mut msgs = Vec::new();
    let (ans, _) = run_turn_counted(prov, &reg, &ctx, &mut msgs, "Tulis panjang", 4)
        .await
        .unwrap();

    // Generasi terpotong (`finish_reason=length`) BUKAN penyelesaian kosong nol-konten -> 0 retry!
    assert_eq!(prov_calls.load(Ordering::SeqCst), 1);
    assert!(
        ans.contains("max_output_tokens"),
        "jalur penutup terpotong harus tetap berjalan apa adanya: {ans}"
    );
}
