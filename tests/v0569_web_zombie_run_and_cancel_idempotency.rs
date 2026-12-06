//! Uji otomatis SelenCode v0.5.69 — Perbaikan Z1 (Run Zombie Mengunci Pemilih Model) &
//! Z2 (Cancel Menggandakan Pesan Tuntas dengan Penanda Batal Palsu):
//! 1. Z1-A: `run_background_review` dengan model yang mengalirkan >100 chunk token TIDAK boleh
//!    deadlock di kanal `mpsc::channel::<StreamEvent>` (sebelumnya `_rx` tetap hidup & macet pada chunk #33).
//! 2. Z1-B: Executor yang berhenti/keluar lebih awal tanpa mengirim `Done`/`Error` (termasuk jika
//!    kanal `approvals` masih dipegang) WAJIB segera menutup siklus hidup run & mengosongkan `/api/runs/active`.
//! 3. Z2-A: `POST /api/runs/:id/cancel` pada run yang SUDAH selesai (di masa tenggang 120 detik)
//!    WAJIB idempoten — isi & jumlah pesan SQLite tidak berubah sama sekali, tanpa penanda batal palsu.
//! 4. Z2-B: `POST /api/runs/:id/cancel` pada celah race sesudah pesan asisten akhir sudah tersimpan di SQLite
//!    namun sebelum `Done` tiba TIDAK boleh menggandakan pesan di DB atau menempelkan penanda batal palsu.
//! 5. Z2-C: Cancel pada run yang benar-benar masih berjalan TETAP menyimpan parsial + penanda batal (regresi B2).

use anyhow::Result;
use async_trait::async_trait;
use selencode::agent::run_background_review;
use selencode::config::Config;
use selencode::providers::{AssistantReply, Block, Message, Provider, Role, StreamEvent, ToolSpec, Usage};
use selencode::store::Store;
use selencode::web::server::{
    start_web_server, WebChatExecutor, WebChatRequest, WebServerConfig, WebStreamEvent,
};
use serde_json::{json, Value};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

fn temp_dir(label: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "selen-v0569-{label}-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn test_web_cfg(ws: PathBuf) -> WebServerConfig {
    WebServerConfig {
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        default_workspace: ws,
        extra_workspaces: Vec::new(),
        env_allowed_workspaces: None,
        auth_token: None,
        ui_dir: None,
        active_provider: "router".into(),
        active_model: "oc/deepseek-v4.1-flash-free".into(),
        key_configured: true,
        models: Vec::new(),
    }
}

/// Provider tiruan yang mengalirkan >120 chunk token (melampaui kapasitas kanal 32/64 lama)
/// memakai `tx.send(...).await` persis seperti `OpenAiProvider`/`RouterProvider` nyata.
struct ManyChunksReviewProvider {
    chunk_count: usize,
    calls: AtomicUsize,
}

#[async_trait]
impl Provider for ManyChunksReviewProvider {
    fn model_name(&self) -> &str {
        "oc/deepseek-v4.1-flash-free"
    }

    async fn stream_chat(
        &self,
        _messages: &[Message],
        _tools: &[ToolSpec],
        tx: mpsc::Sender<StreamEvent>,
    ) -> Result<AssistantReply> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let mut full = String::from("TIDAK_BERUBAH: ");
        for i in 0..self.chunk_count {
            let piece = format!("chunk-{i} ");
            full.push_str(&piece);
            // Persis seperti `openai.rs:644`: jika receiver `_rx` masih hidup tanpa pembaca,
            // panggilan ini deadlock selamanya begitu kapasitas kanal penuh!
            let _ = tx.send(StreamEvent::Token(piece)).await;
        }
        Ok(AssistantReply {
            text: full,
            tool_calls: Vec::new(),
            usage: Some(Usage {
                input_tokens: 1200,
                output_tokens: 180,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            }),
            finish_reason: Some("stop".into()),
        })
    }
}

#[tokio::test]
async fn v0569_z1_background_review_many_stream_chunks_never_deadlocks() {
    let dir = temp_dir("z1-review-no-deadlock");
    let store = Store::open_at(&dir.join("selen.db")).unwrap();
    let sid = store
        .create_session(
            &dir.to_string_lossy(),
            "router",
            "oc/deepseek-v4.1-flash-free",
            "Angka favorit",
        )
        .unwrap();

    let mut cfg = Config::empty();
    cfg.aux.review_model = Some("oc/deepseek-v4.1-flash-free".into());
    cfg.review.enabled = true;
    cfg.review.cooldown_mins = 0;
    cfg.review.min_tool_calls = 1;

    // Bangun sesi memakai tool `memory` seperti skenario penerimaan Muse.
    let messages = vec![
        Message::text(Role::User, "Berapa angka favorit saya?"),
        Message {
            role: Role::Assistant,
            content: vec![Block::ToolUse {
                id: "call-mem-1".into(),
                name: "memory".into(),
                args: json!({"action": "view", "target": "memory"}),
            }],
        },
        Message {
            role: Role::Tool,
            content: vec![Block::ToolResult {
                id: "call-mem-1".into(),
                content: "Angka favorit pemilik adalah 42.".into(),
                is_error: false,
            }],
        },
        Message::text(Role::Assistant, "Angka favoritmu **42**. 🎯"),
    ];
    for m in &messages {
        store.save_message(&sid, m).unwrap();
    }

    let raw_prov = Arc::new(ManyChunksReviewProvider {
        chunk_count: 150,
        calls: AtomicUsize::new(0),
    });
    let prov: Arc<dyn Provider> = raw_prov.clone();
    let res = tokio::time::timeout(
        Duration::from_secs(5),
        run_background_review(prov, &cfg, &store, &dir, &sid, &messages, true),
    )
    .await;

    assert!(
        res.is_ok(),
        "run_background_review DEADLOCK saat model mengalirkan >32 chunk token!"
    );
    assert!(res.unwrap().is_ok());
    assert!(
        raw_prov.calls.load(Ordering::SeqCst) >= 1,
        "Provider review harus benar-benar dipanggil agar uji 150 chunk valid!"
    );
}

/// Executor yang sengaja keluar tanpa mengirim `Done`/`Error` sambil menahan sender `approvals`.
struct EarlyExitExecutor {
    store: Arc<Store>,
    leaked_approvals: Mutex<Vec<mpsc::Sender<selencode::security::ApprovalRequest>>>,
}

#[async_trait]
impl WebChatExecutor for EarlyExitExecutor {
    async fn run_chat(
        &self,
        req: WebChatRequest,
        events: mpsc::Sender<WebStreamEvent>,
        approvals: mpsc::Sender<selencode::security::ApprovalRequest>,
    ) {
        let sid = self
            .store
            .create_session(&req.cwd.to_string_lossy(), "router", "mock", "EarlyExit")
            .unwrap();
        let _ = events
            .send(WebStreamEvent::Start {
                run_id: req.run_id.clone(),
                session_id: sid,
            })
            .await;
        // Sengaja tahan `approvals` agar `app_rx` tetap terbuka saat `events` di-drop.
        self.leaked_approvals.lock().unwrap().push(approvals);
        // Keluar tanpa `Done`/`Error` -> `events` di-drop!
    }
}

#[tokio::test]
async fn v0569_z1_early_exit_executor_closes_run_and_clears_active_runs() {
    let dir = temp_dir("z1-early-exit");
    let store = Arc::new(Store::open_at(&dir.join("selen.db")).unwrap());
    let exec = Arc::new(EarlyExitExecutor {
        store: Arc::clone(&store),
        leaked_approvals: Mutex::new(Vec::new()),
    });
    let srv = start_web_server(
        test_web_cfg(dir.clone()),
        Arc::clone(&store),
        exec as Arc<dyn WebChatExecutor>,
    )
    .await
    .unwrap();
    let base = format!("http://{}", srv.addr);
    let client = reqwest::Client::new();

    let sse_res = tokio::time::timeout(
        Duration::from_secs(5),
        client
            .post(format!("{base}/api/chat/stream"))
            .json(&json!({ "message": "Halo" }))
            .send(),
    )
    .await
    .expect("SSE stream tidak boleh menggantung saat executor keluar tanpa Done")
    .unwrap();
    assert_eq!(sse_res.status(), 200);
    let body = tokio::time::timeout(Duration::from_secs(5), sse_res.text())
        .await
        .expect("Body SSE wajib segera selesai ketika ev_tx tertutup")
        .unwrap();
    assert!(
        body.contains("event: error"),
        "Koordinator wajib memancarkan frame error terminal agar UI tidak terkunci, body: {body}"
    );

    let active: Value = client
        .get(format!("{base}/api/runs/active"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        active["runs"].as_array().unwrap().is_empty(),
        "/api/runs/active WAJIB kosong sesudah executor selesai: {active}"
    );
    srv.shutdown().await;
}

/// Executor serbaguna untuk menguji Z2-A (cancel sesudah Done), Z2-B (cancel di celah race sesudah
/// balasan akhir sudah masuk SQLite tapi sebelum Done), dan Z2-C (cancel sah di tengah streaming).
#[derive(Clone, Copy)]
enum CancelTestMode {
    FinishNormally,
    PersistFinalThenHangBeforeDone,
    MidStreamHangWithoutPersist,
}

struct CancelScenarioExecutor {
    store: Arc<Store>,
    mode: CancelTestMode,
    last_run_id: Mutex<Option<String>>,
    last_sid: Mutex<Option<String>>,
    ready_tx: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

#[async_trait]
impl WebChatExecutor for CancelScenarioExecutor {
    async fn run_chat(
        &self,
        req: WebChatRequest,
        events: mpsc::Sender<WebStreamEvent>,
        _approvals: mpsc::Sender<selencode::security::ApprovalRequest>,
    ) {
        let sid = match req.session_id {
            Some(s) if !s.trim().is_empty() => s,
            _ => self
                .store
                .create_session(&req.cwd.to_string_lossy(), "router", "mock", "Uji Z2")
                .unwrap(),
        };
        *self.last_run_id.lock().unwrap() = Some(req.run_id.clone());
        *self.last_sid.lock().unwrap() = Some(sid.clone());

        let _ = events
            .send(WebStreamEvent::Start {
                run_id: req.run_id.clone(),
                session_id: sid.clone(),
            })
            .await;

        let _ = self
            .store
            .save_message(&sid, &Message::text(Role::User, &req.message));

        match self.mode {
            CancelTestMode::FinishNormally => {
                let final_txt = "Angka favoritmu **42**. 🎯";
                let _ = events
                    .send(WebStreamEvent::ToolEvent {
                        name: "memory".into(),
                        status: "running".into(),
                        summary: "view memory".into(),
                    })
                    .await;
                let _ = events
                    .send(WebStreamEvent::ToolEvent {
                        name: "memory".into(),
                        status: "done".into(),
                        summary: "42".into(),
                    })
                    .await;
                let _ = events
                    .send(WebStreamEvent::Delta {
                        text: final_txt.into(),
                    })
                    .await;
                let _ = self
                    .store
                    .save_message(&sid, &Message::text(Role::Assistant, final_txt));
                let _ = events
                    .send(WebStreamEvent::Done {
                        session_id: sid,
                        final_text: final_txt.into(),
                    })
                    .await;
            }
            CancelTestMode::PersistFinalThenHangBeforeDone => {
                let final_txt = "Angka favoritmu **42**. 🎯";
                let _ = events
                    .send(WebStreamEvent::Delta {
                        text: final_txt.into(),
                    })
                    .await;
                let _ = self
                    .store
                    .save_message(&sid, &Message::text(Role::Assistant, final_txt));
                if let Some(tx) = self.ready_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                // Simulasi celah race sebelum `Done` tiba (mis. post-turn lambat).
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
            CancelTestMode::MidStreamHangWithoutPersist => {
                let _ = events
                    .send(WebStreamEvent::Delta {
                        text: "Paragraf parsial yang masih mengalir".into(),
                    })
                    .await;
                if let Some(tx) = self.ready_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
        }
    }
}

#[tokio::test]
async fn v0569_z2_cancel_on_completed_run_never_duplicates_message_in_db() {
    let dir = temp_dir("z2-after-done");
    let store = Arc::new(Store::open_at(&dir.join("selen.db")).unwrap());
    let exec = Arc::new(CancelScenarioExecutor {
        store: Arc::clone(&store),
        mode: CancelTestMode::FinishNormally,
        last_run_id: Mutex::new(None),
        last_sid: Mutex::new(None),
        ready_tx: Mutex::new(None),
    });
    let srv = start_web_server(
        test_web_cfg(dir.clone()),
        Arc::clone(&store),
        Arc::clone(&exec) as Arc<dyn WebChatExecutor>,
    )
    .await
    .unwrap();
    let base = format!("http://{}", srv.addr);
    let client = reqwest::Client::new();

    // 1. Jalankan giliran tool sampai tuntas.
    let sse_body = client
        .post(format!("{base}/api/chat/stream"))
        .json(&json!({ "message": "Berapa angka favorit saya?" }))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(sse_body.contains("event: done"));

    // 2. Pastikan `/api/runs/active` langsung kosong (Z1).
    let active: Value = client
        .get(format!("{base}/api/runs/active"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(active["runs"].as_array().unwrap().is_empty());

    let run_id = exec.last_run_id.lock().unwrap().clone().unwrap();
    let sid = exec.last_sid.lock().unwrap().clone().unwrap();
    let before = store.load_messages(&sid).unwrap();
    assert_eq!(before.len(), 2);

    // 3. Panggil `/api/runs/:id/cancel` pada run yang SUDAH tuntas (masih dalam masa tenggang 120s).
    let cancel_resp = client
        .post(format!("{base}/api/runs/{run_id}/cancel"))
        .send()
        .await
        .unwrap();
    assert_eq!(cancel_resp.status(), 200);
    let cancel_json: Value = cancel_resp.json().await.unwrap();
    assert_eq!(cancel_json["alreadyFinished"], json!(true));
    assert_eq!(cancel_json["cancelled"], json!(false));

    // 4. Isi DB sesi WAJIB 100% sama persis (tanpa duplikat, tanpa penanda batal palsu).
    let after = store.load_messages(&sid).unwrap();
    assert_eq!(
        after.len(),
        before.len(),
        "Cancel pada run selesai TIDAK boleh menambah pesan duplikat di DB!"
    );
    let asst_text = after[1]
        .content
        .iter()
        .filter_map(|b| match b {
            Block::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("");
    assert_eq!(asst_text, "Angka favoritmu **42**. 🎯");
    assert!(!asst_text.contains("Dibatalkan oleh pengguna"));

    srv.shutdown().await;
}

#[tokio::test]
async fn v0569_z2_cancel_after_db_persist_before_done_never_duplicates_message() {
    let dir = temp_dir("z2-race-persisted");
    let store = Arc::new(Store::open_at(&dir.join("selen.db")).unwrap());
    let (rtx, rrx) = tokio::sync::oneshot::channel();
    let exec = Arc::new(CancelScenarioExecutor {
        store: Arc::clone(&store),
        mode: CancelTestMode::PersistFinalThenHangBeforeDone,
        last_run_id: Mutex::new(None),
        last_sid: Mutex::new(None),
        ready_tx: Mutex::new(Some(rtx)),
    });
    let srv = start_web_server(
        test_web_cfg(dir.clone()),
        Arc::clone(&store),
        Arc::clone(&exec) as Arc<dyn WebChatExecutor>,
    )
    .await
    .unwrap();
    let base = format!("http://{}", srv.addr);
    let client = reqwest::Client::new();

    let sse_client = client.clone();
    let sse_url = format!("{base}/api/chat/stream");
    let sse_task = tokio::spawn(async move {
        sse_client
            .post(sse_url)
            .json(&json!({ "message": "Berapa angka favorit saya?" }))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
    });

    // Tunggu sampai balasan asisten akhir sudah ditulis ke SQLite (namun `Done` belum terkirim).
    rrx.await.unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;

    let run_id = exec.last_run_id.lock().unwrap().clone().unwrap();
    let sid = exec.last_sid.lock().unwrap().clone().unwrap();
    assert_eq!(store.load_messages(&sid).unwrap().len(), 2);

    let cancel_resp = client
        .post(format!("{base}/api/runs/{run_id}/cancel"))
        .send()
        .await
        .unwrap();
    assert_eq!(cancel_resp.status(), 200);
    let cancel_json: Value = cancel_resp.json().await.unwrap();
    assert_eq!(cancel_json["alreadyFinished"], json!(true));
    assert_eq!(cancel_json["cancelled"], json!(false));

    // SSE klien juga wajib langsung selesai (tidak macet).
    let sse_body = tokio::time::timeout(Duration::from_secs(5), sse_task)
        .await
        .expect("SSE harus segera terbuka setelah cancel")
        .unwrap();
    assert!(sse_body.contains("event: done"));

    // `/api/runs/active` wajib kosong.
    let active: Value = client
        .get(format!("{base}/api/runs/active"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(active["runs"].as_array().unwrap().is_empty());

    // Jumlah & isi pesan DB sesi WAJIB utuh tanpa duplikat maupun penanda batal palsu!
    let msgs = store.load_messages(&sid).unwrap();
    assert_eq!(
        msgs.len(),
        2,
        "DB tidak boleh berisi pesan asisten ganda sesudah cancel pada balasan yang sudah tersimpan!"
    );
    let asst_text = msgs[1]
        .content
        .iter()
        .filter_map(|b| match b {
            Block::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("");
    assert_eq!(asst_text, "Angka favoritmu **42**. 🎯");
    assert!(!asst_text.contains("Dibatalkan oleh pengguna"));

    srv.shutdown().await;
}

#[tokio::test]
async fn v0569_z2_legitimate_mid_stream_cancel_still_persists_partial_with_marker() {
    let dir = temp_dir("z2-legit-cancel");
    let store = Arc::new(Store::open_at(&dir.join("selen.db")).unwrap());
    let (rtx, rrx) = tokio::sync::oneshot::channel();
    let exec = Arc::new(CancelScenarioExecutor {
        store: Arc::clone(&store),
        mode: CancelTestMode::MidStreamHangWithoutPersist,
        last_run_id: Mutex::new(None),
        last_sid: Mutex::new(None),
        ready_tx: Mutex::new(Some(rtx)),
    });
    let srv = start_web_server(
        test_web_cfg(dir.clone()),
        Arc::clone(&store),
        Arc::clone(&exec) as Arc<dyn WebChatExecutor>,
    )
    .await
    .unwrap();
    let base = format!("http://{}", srv.addr);
    let client = reqwest::Client::new();

    let sse_client = client.clone();
    let sse_url = format!("{base}/api/chat/stream");
    let sse_task = tokio::spawn(async move {
        sse_client
            .post(sse_url)
            .json(&json!({ "message": "Tulis ringkasan panjang" }))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
    });

    rrx.await.unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;

    let run_id = exec.last_run_id.lock().unwrap().clone().unwrap();
    let sid = exec.last_sid.lock().unwrap().clone().unwrap();

    let cancel_resp = client
        .post(format!("{base}/api/runs/{run_id}/cancel"))
        .send()
        .await
        .unwrap();
    assert_eq!(cancel_resp.status(), 200);
    let cancel_json: Value = cancel_resp.json().await.unwrap();
    assert_eq!(cancel_json["cancelled"], json!(true));

    let _ = tokio::time::timeout(Duration::from_secs(5), sse_task)
        .await
        .unwrap()
        .unwrap();

    let active: Value = client
        .get(format!("{base}/api/runs/active"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(active["runs"].as_array().unwrap().is_empty());

    let msgs = store.load_messages(&sid).unwrap();
    assert_eq!(msgs.len(), 2);
    let asst_text = msgs[1]
        .content
        .iter()
        .filter_map(|b| match b {
            Block::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("");
    assert!(asst_text.contains("Paragraf parsial yang masih mengalir"));
    assert!(asst_text.contains("[Dibatalkan oleh pengguna]"));

    srv.shutdown().await;
}
