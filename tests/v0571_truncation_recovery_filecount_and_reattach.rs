//! Uji otomatis SelenCode v0.5.71 — Pemulihan Pemotongan `max_output_tokens` di Giliran yang Sama
//! (adaptasi Hermes `turn_truncation.py`, `turn_tool_validation.py`, `repetition_guard.py`, `TurnRetryState`)
//! + Bagian 2 (`fileCount` akurat di `/api/runs/active` & reattach reload di tengah run).

use anyhow::Result;
use async_trait::async_trait;
use selencode::agent::truncation::{
    boosted_output_cap, detect_truncated_tool_calls, is_repetition_dominated,
    is_synthetic_continuation_nudge, join_truncated_parts, MAX_TRUNCATED_TOOL_CALL_RETRIES,
};
use selencode::agent::{
    build_output_truncation_closing_message, run_turn_counted, OUTPUT_TRUNCATION_HEADER,
};
use selencode::providers::{
    AssistantReply, Message, Provider, Role, StreamEvent, ToolCall, ToolSpec, Usage,
};
use selencode::store::Store;
use selencode::tools::{default_registry, Ctx};
use selencode::web::server::{
    start_web_server, WebChatExecutor, WebChatRequest, WebServerConfig, WebStreamEvent,
};
use selencode::web::ui_assets;
use serde_json::{json, Value};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "selencode_v0571_{tag}_{}",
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
        active_model: "nd/nemotron-3-ultra".into(),
        key_configured: true,
        models: Vec::new(),
    }
}

#[test]
fn v0571_b1_boosted_cap_repetition_guard_overlap_dedup_and_no_config_advice() {
    // 1. Hermes `boosted_output_cap` formula: 8192 -> 16384 -> 32768, respects ceiling
    assert_eq!(boosted_output_cap(8_192, None, 1, None), 16_384);
    assert_eq!(boosted_output_cap(8_192, Some(16_384), 2, None), 32_768);
    assert_eq!(boosted_output_cap(8_192, Some(32_768), 3, None), 65_536);
    assert_eq!(boosted_output_cap(8_192, None, 2, Some(16_384)), 16_384);

    // 2. Hermes `is_repetition_dominated`: fail-open on short text, catches verbatim loops, passes normal code
    assert!(!is_repetition_dominated("ulang ".repeat(20).as_str()));
    let loop_txt = "Baris berulang persis sama panjangnya demi menguji repetition guard Hermes.\n".repeat(12);
    assert!(is_repetition_dominated(&loop_txt));
    let normal_code: String = (0..40)
        .map(|i| format!("function calcItem{i}(price, qty) {{ return price * qty + {i}; }}\n"))
        .collect();
    assert!(!is_repetition_dominated(&normal_code));

    // 3. Seam overlap deduplication on continuation fragments
    let joined = join_truncated_parts(&[
        "Bagian pertama selesai sampai baris transaksi harian.".into(),
        "sampai baris transaksi harian.\nBagian kedua melanjutkan laporan kasir.".into(),
    ]);
    assert_eq!(
        joined,
        "Bagian pertama selesai sampai baris transaksi harian.\nBagian kedua melanjutkan laporan kasir."
    );

    // 4. Router disguising `finish_reason: "length"` as `"tool_calls"` with truncated `_raw` JSON
    let disguised = AssistantReply {
        text: String::new(),
        tool_calls: vec![ToolCall {
            id: "tc1".into(),
            name: "write_file".into(),
            args: json!({"_raw": "{\"path\":\"warungku.html\",\"content\":\"<!doctype html>..."}),
        }],
        finish_reason: Some("tool_calls".into()),
        usage: None,
    };
    assert!(detect_truncated_tool_calls(&disguised));

    // 5. Honest closing message NEVER tells owner to edit `[agent] max_output_tokens` config!
    let msg = build_output_truncation_closing_message(
        Some("length"),
        &["write_file(warungku.html)".into()],
        &[],
        "",
    );
    assert!(msg.contains(OUTPUT_TRUNCATION_HEADER));
    assert!(
        !msg.contains("naikkan `[agent] max_output_tokens`")
            && !msg.contains("naikkan [agent] max_output_tokens"),
        "pesan penutup DILARANG menyuruh pemilik mengedit config max_output_tokens: {msg}"
    );
}

#[tokio::test]
async fn v0571_b1_truncated_tool_call_recovers_in_same_turn_with_auto_boost_and_escalating_nudges() {
    let dir = temp_dir("b1-tool-recover");
    let store = Arc::new(Store::open_at(&dir.join("selen.db")).unwrap());
    let sid = store
        .create_session(&dir.to_string_lossy(), "router", "nd/nemotron", "WarungKu")
        .unwrap();

    struct EscalatingMonolithProvider {
        step: AtomicUsize,
        seen_overrides: Arc<Mutex<Vec<Option<u32>>>>,
        seen_user_tails: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl Provider for EscalatingMonolithProvider {
        fn model_name(&self) -> &str {
            "nd/nemotron-3-ultra"
        }
        fn configured_max_output_tokens(&self) -> u32 {
            8_192
        }
        async fn stream_chat(
            &self,
            msgs: &[Message],
            tools: &[ToolSpec],
            tx: mpsc::Sender<StreamEvent>,
        ) -> Result<AssistantReply> {
            self.stream_chat_with_max_tokens(msgs, tools, tx, None).await
        }
        async fn stream_chat_with_max_tokens(
            &self,
            msgs: &[Message],
            _tools: &[ToolSpec],
            _tx: mpsc::Sender<StreamEvent>,
            max_output_override: Option<u32>,
        ) -> Result<AssistantReply> {
            self.seen_overrides.lock().unwrap().push(max_output_override);
            if let Some(last_u) = msgs.iter().rev().find(|m| m.role == Role::User) {
                self.seen_user_tails.lock().unwrap().push(last_u.plain_text());
            }
            match self.step.fetch_add(1, Ordering::SeqCst) {
                // Attempt 0: monolitik terpotong di 8.192 (finish_reason=length)
                0 => Ok(AssistantReply {
                    text: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "c0".into(),
                        name: "write_file".into(),
                        args: json!({"_raw": "{\"path\":\"warungku.html\",\"content\":\"<html>monolit1"}),
                    }],
                    finish_reason: Some("length".into()),
                    usage: Some(Usage { input_tokens: 1_500, output_tokens: 8_192, ..Default::default() }),
                }),
                // Attempt 1: masih terpotong lagi (router menyamarkan length -> tool_calls!)
                1 => Ok(AssistantReply {
                    text: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "c1".into(),
                        name: "write_file".into(),
                        args: json!({"_raw": "{\"path\":\"warungku.html\",\"content\":\"<html>monolit2"}),
                    }],
                    finish_reason: Some("tool_calls".into()),
                    usage: Some(Usage { input_tokens: 1_600, output_tokens: 16_384, ..Default::default() }),
                }),
                // Attempt 2: sesudah auto-boost + bimbingan ketat <=250 baris, model memecah ke kerangka + placeholder!
                2 => Ok(AssistantReply {
                    text: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "c2".into(),
                        name: "write_file".into(),
                        args: json!({
                            "path": "warungku.html",
                            "content": "<!doctype html>\n<html>\n<body>\n<h1>WarungKu</h1>\n<!-- SECTION_SCRIPT -->\n</body>\n</html>\n"
                        }),
                    }],
                    finish_reason: Some("tool_calls".into()),
                    usage: Some(Usage { input_tokens: 1_700, output_tokens: 450, ..Default::default() }),
                }),
                // Attempt 3: isi bagian kedua via edit_file
                3 => Ok(AssistantReply {
                    text: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "c3".into(),
                        name: "edit_file".into(),
                        args: json!({
                            "path": "warungku.html",
                            "old": "<!-- SECTION_SCRIPT -->",
                            "new": "<script>const APP = 'WarungKu POS';</script>"
                        }),
                    }],
                    finish_reason: Some("tool_calls".into()),
                    usage: Some(Usage { input_tokens: 1_900, output_tokens: 220, ..Default::default() }),
                }),
                // Attempt 4: selesai tuntas di giliran yang sama!
                _ => Ok(AssistantReply {
                    text: "Aplikasi WarungKu selesai ditulis bertahap ke `warungku.html`.".into(),
                    tool_calls: Vec::new(),
                    finish_reason: Some("stop".into()),
                    usage: Some(Usage { input_tokens: 2_000, output_tokens: 60, ..Default::default() }),
                }),
            }
        }
    }

    let overrides = Arc::new(Mutex::new(Vec::new()));
    let tails = Arc::new(Mutex::new(Vec::new()));
    let prov: Arc<dyn Provider> = Arc::new(EscalatingMonolithProvider {
        step: AtomicUsize::new(0),
        seen_overrides: overrides.clone(),
        seen_user_tails: tails.clone(),
    });
    let reg = default_registry();
    let ctx = Ctx::new(dir.clone(), true).with_store(store.clone(), sid.clone());
    let mut msgs = Vec::new();
    let (ans, _) = run_turn_counted(
        prov,
        &reg,
        &ctx,
        &mut msgs,
        "Buat aplikasi WarungKu satu berkas lengkap",
        10,
    )
    .await
    .unwrap();

    // 1. Giliran TUNTAS di satu giliran tanpa ditutup prematur oleh OUTPUT_TRUNCATION_HEADER!
    assert!(!ans.contains(OUTPUT_TRUNCATION_HEADER), "giliran wajib pulih & tuntas: {ans}");
    assert!(ans.contains("warungku.html"));

    // 2. Berkas utuh diterapkan di disk (bagian 1 + bagian 2, tanpa konten monolit terpotong!)
    let content = std::fs::read_to_string(dir.join("warungku.html")).unwrap();
    assert!(content.contains("<h1>WarungKu</h1>") && content.contains("WarungKu POS"));
    assert!(!content.contains("monolit1") && !content.contains("monolit2"));

    // 3. Pagu output benar-benar dinaikkan otomatis: None -> Some(16384) -> Some(32768) -> dipertahankan!
    let ovs = overrides.lock().unwrap().clone();
    assert_eq!(ovs[0], None);
    assert_eq!(ovs[1], Some(16_384));
    assert_eq!(ovs[2], Some(32_768));
    assert_eq!(ovs[3], Some(32_768));

    // 4. Bimbingan korektif meningkat (berbeda & makin konkret: ~400 baris -> <=250 baris)!
    let ts = tails.lock().unwrap().clone();
    assert!(ts[1].contains("400 baris"), "nudge 1 wajib konkret ~400 baris: {}", ts[1]);
    assert!(ts[2].contains("250 baris"), "nudge 2 wajib meningkat <=250 baris: {}", ts[2]);
    assert_ne!(ts[1], ts[2], "nudge tidak boleh mengulang teks identik");
}

#[tokio::test]
async fn v0571_b1_control_stuck_truncations_stop_honestly_after_retry_limit() {
    let dir = temp_dir("b1-honest-stop");
    struct AlwaysTruncatedToolProvider {
        calls: Arc<AtomicUsize>,
    }
    #[async_trait]
    impl Provider for AlwaysTruncatedToolProvider {
        fn model_name(&self) -> &str {
            "nd/nemotron-3-ultra"
        }
        fn configured_max_output_tokens(&self) -> u32 {
            8_192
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
                tool_calls: vec![ToolCall {
                    id: "tc_stuck".into(),
                    name: "write_file".into(),
                    args: json!({"_raw": "{\"path\":\"gagal.html\",\"content\":\"terpotong"}),
                }],
                finish_reason: Some("length".into()),
                usage: Some(Usage { input_tokens: 1_000, output_tokens: 8_192, ..Default::default() }),
            })
        }
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let prov: Arc<dyn Provider> = Arc::new(AlwaysTruncatedToolProvider {
        calls: calls.clone(),
    });
    let reg = default_registry();
    let ctx = Ctx::new(dir.clone(), true);
    let mut msgs = Vec::new();
    let (ans, _) = run_turn_counted(prov, &reg, &ctx, &mut msgs, "Tulis gagal.html", 10)
        .await
        .unwrap();

    // 1 panggilan awal + MAX_TRUNCATED_TOOL_CALL_RETRIES (4) percobaan pemulihan = 5 panggilan!
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1 + MAX_TRUNCATED_TOOL_CALL_RETRIES
    );
    assert!(!dir.join("gagal.html").exists(), "tool call terpotong dilarang menulis sebagian");
    assert!(ans.contains(OUTPUT_TRUNCATION_HEADER), "wajib ditutup jujur sesudah batas habis: {ans}");
    assert!(!ans.contains("naikkan `[agent] max_output_tokens`"));
}

#[tokio::test]
async fn v0571_b1_text_continuation_collapses_and_guards_repetition_and_overflow() {
    // 1. Kelanjutan teks normal (2 potongan dengan tumpang tindih + penutup stop) -> 1 pesan utuh di DB, 0 nudge tersisa!
    let dir = temp_dir("b1-text-cont");
    let store = Arc::new(Store::open_at(&dir.join("selen.db")).unwrap());
    let sid = store
        .create_session(&dir.to_string_lossy(), "router", "mock-m", "TextCont")
        .unwrap();

    struct MultiPartTextProvider(AtomicUsize);
    #[async_trait]
    impl Provider for MultiPartTextProvider {
        fn model_name(&self) -> &str {
            "mock-text-cont"
        }
        async fn stream_chat(
            &self,
            _msgs: &[Message],
            _tools: &[ToolSpec],
            _tx: mpsc::Sender<StreamEvent>,
        ) -> Result<AssistantReply> {
            match self.0.fetch_add(1, Ordering::SeqCst) {
                0 => Ok(AssistantReply {
                    text: "Bagian satu: ringkasan arsitektur modul kasir.".into(),
                    tool_calls: Vec::new(),
                    finish_reason: Some("length".into()),
                    usage: Some(Usage { input_tokens: 500, output_tokens: 400, ..Default::default() }),
                }),
                _ => Ok(AssistantReply {
                    text: "arsitektur modul kasir.\nBagian dua: selesai tuntas.".into(),
                    tool_calls: Vec::new(),
                    finish_reason: Some("stop".into()),
                    usage: Some(Usage { input_tokens: 700, output_tokens: 150, ..Default::default() }),
                }),
            }
        }
    }

    let reg = default_registry();
    let ctx = Ctx::new(dir.clone(), true).with_store(store.clone(), sid.clone());
    let mut msgs = Vec::new();
    let (ans, _) = run_turn_counted(
        Arc::new(MultiPartTextProvider(AtomicUsize::new(0))),
        &reg,
        &ctx,
        &mut msgs,
        "Jelaskan arsitektur",
        6,
    )
    .await
    .unwrap();
    assert!(ans.contains("Bagian satu:") && ans.contains("Bagian dua: selesai tuntas."));
    assert!(!ans.contains(OUTPUT_TRUNCATION_HEADER));
    // Pastikan tidak ada nudge sintetis tersisa di `messages` maupun SQLite!
    assert!(!msgs.iter().any(|m| is_synthetic_continuation_nudge(&m.plain_text())));
    let db_msgs = store.load_messages(&sid).unwrap();
    assert!(!db_msgs.iter().any(|m| is_synthetic_continuation_nudge(&m.plain_text())));

    // 2. Penjaga repetition loop: berhenti di panggilan 1 (0 kelanjutan bodong)!
    struct LoopTextProvider(Arc<AtomicUsize>);
    #[async_trait]
    impl Provider for LoopTextProvider {
        fn model_name(&self) -> &str {
            "mock-loop"
        }
        async fn stream_chat(
            &self,
            _msgs: &[Message],
            _tools: &[ToolSpec],
            _tx: mpsc::Sender<StreamEvent>,
        ) -> Result<AssistantReply> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(AssistantReply {
                text: "Pengulangan degeneratif panjang yang terus diulang tanpa ujung oleh model.\n".repeat(12),
                tool_calls: Vec::new(),
                finish_reason: Some("length".into()),
                usage: Some(Usage { input_tokens: 500, output_tokens: 2_000, ..Default::default() }),
            })
        }
    }
    let loop_calls = Arc::new(AtomicUsize::new(0));
    let mut msgs_loop = Vec::new();
    let (ans_loop, _) = run_turn_counted(
        Arc::new(LoopTextProvider(loop_calls.clone())),
        &reg,
        &Ctx::new(dir.clone(), true),
        &mut msgs_loop,
        "Tulis cerita",
        6,
    )
    .await
    .unwrap();
    assert_eq!(loop_calls.load(Ordering::SeqCst), 1, "repetition loop tidak boleh dilanjutkan");
    assert!(ans_loop.contains("pengulangan beruntun"));

    // 3. Penjaga luapan konteks (<512 token tersisa): berhenti di panggilan 1!
    struct OverflowPartialProvider(Arc<AtomicUsize>);
    #[async_trait]
    impl Provider for OverflowPartialProvider {
        fn model_name(&self) -> &str {
            "mock-ovf"
        }
        async fn stream_chat(
            &self,
            _msgs: &[Message],
            _tools: &[ToolSpec],
            _tx: mpsc::Sender<StreamEvent>,
        ) -> Result<AssistantReply> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(AssistantReply {
                text: "Sebagian jawaban sebelum jendela penuh.".into(),
                tool_calls: Vec::new(),
                finish_reason: Some("length".into()),
                usage: Some(Usage { input_tokens: 19_700, output_tokens: 200, ..Default::default() }),
            })
        }
    }
    let ovf_calls = Arc::new(AtomicUsize::new(0));
    let mut ctx_ovf = Ctx::new(dir.clone(), true);
    ctx_ovf.context_limit_tokens = 20_000;
    let mut msgs_ovf = Vec::new();
    let (ans_ovf, _) = run_turn_counted(
        Arc::new(OverflowPartialProvider(ovf_calls.clone())),
        &reg,
        &ctx_ovf,
        &mut msgs_ovf,
        "Analisis besar",
        6,
    )
    .await
    .unwrap();
    assert_eq!(ovf_calls.load(Ordering::SeqCst), 1, "prompt memenuhi jendela konteks tidak boleh dilanjutkan");
    assert!(ans_ovf.contains("Jendela konteks model penuh"));
}

#[tokio::test]
async fn v0571_b2_active_runs_filecount_and_mid_run_reload_reattach() {
    let dir = temp_dir("b2-filecount-reattach");
    let store = Arc::new(Store::open_at(&dir.join("selen.db")).unwrap());
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let (finish_tx, finish_rx) = tokio::sync::oneshot::channel();

    struct FileCountReattachExecutor {
        store: Arc<Store>,
        ready_tx: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        finish_rx: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    }

    #[async_trait]
    impl WebChatExecutor for FileCountReattachExecutor {
        async fn run_chat(
            &self,
            req: WebChatRequest,
            events: mpsc::Sender<WebStreamEvent>,
            _approvals: mpsc::Sender<selencode::security::ApprovalRequest>,
        ) {
            let sid = self
                .store
                .create_session(&req.cwd.to_string_lossy(), "router", "nd/nemotron", "WarungKu")
                .unwrap();
            let _ = self
                .store
                .save_message(&sid, &Message::text(Role::User, &req.message));
            let _ = events
                .send(WebStreamEvent::Start {
                    run_id: req.run_id.clone(),
                    session_id: sid.clone(),
                })
                .await;

            // Tulis `warungku.html` (59.640 byte), lalu edit `warungku.html` lagi (tetap 1 file unik),
            // lalu tulis `styles.css` (file ke-2), lalu 1 panggilan write_file yang gagal/ditolak (tidak dihitung!).
            for (name, st, sum) in [
                ("write_file", "running", "warungku.html"),
                ("write_file", "done", "OK: warungku.html ditulis (59640 byte)"),
                ("edit_file", "running", "warungku.html"),
                ("edit_file", "done", "OK: warungku.html diedit (1 patch diterapkan)"),
                ("write_file", "running", "styles.css"),
                ("write_file", "done", "OK: styles.css ditulis (1200 byte)"),
                ("write_file", "running", "ditolak.js"),
                ("write_file", "done", "Ditolak user — file ditolak.js TIDAK ditulis."),
                ("write_file", "running", "error.js"),
                ("write_file", "error", "permission denied"),
            ] {
                let _ = events
                    .send(WebStreamEvent::ToolEvent {
                        name: name.into(),
                        status: st.into(),
                        summary: sum.into(),
                    })
                    .await;
            }
            let _ = events
                .send(WebStreamEvent::Delta {
                    text: "Sedang memverifikasi WarungKu...".into(),
                })
                .await;

            if let Some(tx) = self.ready_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let rx_opt = self.finish_rx.lock().unwrap().take();
            if let Some(rx) = rx_opt {
                let _ = rx.await;
            }
            let final_txt = "WarungKu selesai utuh.";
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
    }

    let exec = Arc::new(FileCountReattachExecutor {
        store: Arc::clone(&store),
        ready_tx: Mutex::new(Some(ready_tx)),
        finish_rx: Mutex::new(Some(finish_rx)),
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

    // Mulai streaming di tab 1 (simulasi sebelum reload)
    let tab1_client = client.clone();
    let tab1_url = format!("{base}/api/chat/stream");
    let tab1 = tokio::spawn(async move {
        let _ = tab1_client
            .post(tab1_url)
            .json(&json!({"message": "Buat WarungKu"}))
            .send()
            .await;
    });

    ready_rx.await.unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;

    // 1. Cek Bagian 2.1: `/api/runs/active` WAJIB melaporkan `fileCount == 2` (BUKAN 0!)
    let active: Value = client
        .get(format!("{base}/api/runs/active"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let runs = active["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(
        runs[0]["fileCount"].as_u64(),
        Some(2),
        "fileCount harus akurat menghitung 2 berkas unik yang benar-benar ditulis (warungku.html + styles.css): {active}"
    );
    let run_id = runs[0]["runId"].as_str().unwrap().to_string();
    let db_sid = runs[0]["dbSessionId"].as_str().unwrap().to_string();
    assert!(!db_sid.is_empty());

    // 2. Cek Bagian 2.2: Simulasi muat ulang di tengah run -> tab 2 reattach ke `/api/runs/:id/stream`!
    let reattach_client = client.clone();
    let reattach_url = format!("{base}/api/runs/{run_id}/stream");
    let reattach_task = tokio::spawn(async move {
        reattach_client
            .get(reattach_url)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    let _ = finish_tx.send(());

    let reattach_sse = tokio::time::timeout(Duration::from_secs(5), reattach_task)
        .await
        .expect("reattach stream wajib selesai saat run tuntas")
        .unwrap();
    assert!(
        reattach_sse.contains("\"reattached\":true")
            && reattach_sse.contains(&format!("\"dbSessionId\":\"{db_sid}\""))
            && reattach_sse.contains("Sedang memverifikasi WarungKu...")
            && reattach_sse.contains("event: done")
            && reattach_sse.contains("WarungKu selesai utuh."),
        "stream reattach wajib membawa snapshot + kelanjutan hingga done: {reattach_sse}"
    );

    // 3. Cek bundel SPA tertanam `nodes/2` memuat pre-fetch `initialActiveRun` di load() & tutup drawer `d(Wt,!1)` di Qr()
    let nodes2 = ui_assets::lookup_embedded("/_app/immutable/nodes/2.CsDuP7Aq.js")
        .expect("nodes/2 harus tertanam di webui-spa.bin");
    let nodes2_str = std::str::from_utf8(nodes2).unwrap();
    assert!(
        nodes2_str.contains("initialActiveRun") && nodes2_str.contains("d(Wt,!1)"),
        "nodes/2 wajib memuat pre-fetch active run saat load & menutup drawer saat reattach"
    );

    let _ = tab1.await;
    srv.shutdown().await;
}
