//! Uji regresi & penerimaan v0.5.35:
//! Kesegaran resume deterministik — harness sendiri yang menyegarkan konteks:
//! 1. Anotasi `[ISI BASI]` di tempat pada riwayat tampilan model (tanpa menghapus/memutasi DB).
//! 2. Suntikan isi terbaru oleh harness dengan label sumber + cap waktu jelas.
//! 3. Pembaruan sidik SHA-256 tracker saat penyegaran (tepat 1× per perubahan, tidak berulang).
//! 4. Berkas terhapus ditandai hilang/tidak ada di disk tanpa suntikan isi.
//! 5. Disiplin ukuran keras: pagu per berkas (`16_000` char) & pagu total (`24_000` char).
//! 6. Berkas tak berubah: nol suntikan, nol anotasi, nol pertumbuhan token.

use anyhow::Result;
use async_trait::async_trait;
use selencode::agent::context::analyze_token_breakdown;
use selencode::agent::run_turn_counted;
use selencode::providers::{
    AssistantReply, Block, Message, Provider, Role, StreamEvent, ToolSpec,
};
use selencode::store::Store;
use selencode::tools::file::ReadFile;
use selencode::tools::read_tracker::{
    format_refreshed_files_snapshot_section, DEFAULT_REFRESH_PER_FILE_MAX_CHARS,
    MAX_TOTAL_REFRESH_INJECT_CHARS,
};
use selencode::tools::{default_registry, Ctx, Tool};
use serde_json::json;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "selencode_v0535_{tag}_{}_{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct CaptureSingleCallProv {
    seen_snapshots: Arc<Mutex<Vec<Vec<Message>>>>,
    reply_text: String,
}

#[async_trait]
impl Provider for CaptureSingleCallProv {
    fn model_name(&self) -> &str {
        "mock-v0535"
    }
    async fn stream_chat(
        &self,
        msgs: &[Message],
        _tools: &[ToolSpec],
        _tx: mpsc::Sender<StreamEvent>,
    ) -> Result<AssistantReply> {
        self.seen_snapshots.lock().unwrap().push(msgs.to_vec());
        Ok(AssistantReply {
            text: self.reply_text.clone(),
            tool_calls: Vec::new(),
            finish_reason: Some("stop".into()),
            usage: None,
        })
    }
}

#[tokio::test]
async fn v0535_resume_auto_injects_fresh_content_annotates_stale_and_updates_tracker_once() {
    let dir = temp_dir("auto-refresh");
    std::fs::write(dir.join("kata.txt"), "Melati#4821").unwrap();
    std::fs::write(dir.join("tetap.txt"), "nilai-stabil-001").unwrap();

    let store = Arc::new(Store::open_at(&dir.join("selen.db")).unwrap());
    let sid = store
        .create_session(&dir.to_string_lossy(), "mock", "mock-v0535", "Resume E")
        .unwrap();

    // Giliran 1: baca `kata.txt` dan `tetap.txt` -> keduanya tersimpan di `session_read_files`.
    {
        let ctx1 = Ctx::new(dir.clone(), true).with_store(store.clone(), sid.clone());
        assert_eq!(
            ReadFile.run(json!({"path": "kata.txt"}), &ctx1).await.unwrap(),
            "Melati#4821"
        );
        assert_eq!(
            ReadFile.run(json!({"path": "tetap.txt"}), &ctx1).await.unwrap(),
            "nilai-stabil-001"
        );
    }

    // Ubah `kata.txt` dari luar di antara giliran; biarkan `tetap.txt` utuh.
    std::fs::write(dir.join("kata.txt"), "Anggrek#9907").unwrap();

    let history_template = vec![
        Message::text(Role::System, "sys lama"),
        Message::text(Role::User, "Baca kata.txt dan sebutkan kata sandinya"),
        Message {
            role: Role::Assistant,
            content: vec![Block::ToolUse {
                id: "tc1".into(),
                name: "read_file".into(),
                args: json!({"path": "kata.txt"}),
            }],
        },
        Message {
            role: Role::Tool,
            content: vec![Block::ToolResult {
                id: "tc1".into(),
                content: "Melati#4821".into(),
                is_error: false,
            }],
        },
        Message::text(
            Role::Assistant,
            "Kata sandi di kata.txt adalah Melati#4821.",
        ),
    ];

    // Giliran 2 (Resume): model TIDAK memanggil `read_file` sama sekali — harness WAJIB
    // sudah menyuntikkan isi terbaru `Anggrek#9907` dan menandai riwayat lama `[ISI BASI]`!
    let snaps2 = Arc::new(Mutex::new(Vec::new()));
    let prov2: Arc<dyn Provider> = Arc::new(CaptureSingleCallProv {
        seen_snapshots: snaps2.clone(),
        reply_text: "Kata sandi terbaru adalah Anggrek#9907.".into(),
    });
    let reg = default_registry();
    let ctx2 = Ctx::new(dir.clone(), true)
        .with_resumed_session(true)
        .with_store(store.clone(), sid.clone());
    let mut msgs = history_template.clone();
    let _ = run_turn_counted(prov2, &reg, &ctx2, &mut msgs, "Apa kata sandinya?", 3)
        .await
        .unwrap();

    let snap2 = snaps2.lock().unwrap()[0].clone();
    let snap2_sys = snap2
        .iter()
        .filter(|m| {
            m.role == Role::System || m.plain_text().contains("[RUNTIME_CONTEXT")
        })
        .map(|m| m.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    let snap2_asst = snap2
        .iter()
        .filter(|m| m.role == Role::Assistant)
        .map(|m| m.plain_text())
        .collect::<Vec<_>>()
        .join("\n");

    // 1. Suntikan isi terbaru oleh harness di snapshot dinamis.
    assert!(
        snap2_sys.contains("Isi terbaru `kata.txt` per ")
            && snap2_sys.contains("disegarkan otomatis karena berkas berubah:")
            && snap2_sys.contains("Anggrek#9907"),
        "harness wajib menyuntik isi terbaru kata.txt ke snapshot: {snap2_sys}"
    );
    // Berkas tak berubah TIDAK disebut dan TIDAK disuntik!
    assert!(
        !snap2_sys.contains("tetap.txt") && !snap2_sys.contains("nilai-stabil-001"),
        "berkas tak berubah tidak boleh disentuh/disuntik: {snap2_sys}"
    );
    // 2. Anotasi `[ISI BASI]` di tempat pada jawaban Assistant lama dalam snapshot (bukan di DB!).
    assert!(
        snap2_asst.contains("[ISI BASI"),
        "riwayat lama di snapshot wajib diberi anotasi [ISI BASI]: {snap2_asst}"
    );
    // Audit history asli di `msgs` tetap utuh (tidak dihapus/dimutasi menjadi [ISI BASI])!
    assert_eq!(
        msgs[4].plain_text(),
        "Kata sandi di kata.txt adalah Melati#4821.",
        "riwayat asli tidak boleh dihapus/dimutasi"
    );

    // 3. Pembaruan sidik tracker: pada Giliran 3 (sesi dilanjutkan lagi tanpa perubahan baru),
    //    TIDAK boleh ada penyegaran ulang (tepat 1× per perubahan) & `read_file` kembali terdedup!
    let snaps3 = Arc::new(Mutex::new(Vec::new()));
    let prov3: Arc<dyn Provider> = Arc::new(CaptureSingleCallProv {
        seen_snapshots: snaps3.clone(),
        reply_text: "Masih Anggrek#9907.".into(),
    });
    let ctx3 = Ctx::new(dir.clone(), true)
        .with_resumed_session(true)
        .with_store(store.clone(), sid.clone());
    let _ = run_turn_counted(prov3, &reg, &ctx3, &mut msgs, "Masih sama?", 3)
        .await
        .unwrap();

    let snap3_sys = snaps3.lock().unwrap()[0]
        .iter()
        .filter(|m| {
            m.role == Role::System || m.plain_text().contains("[RUNTIME_CONTEXT")
        })
        .map(|m| m.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !snap3_sys.contains("Isi terbaru `kata.txt`")
            && !snap3_sys.contains("--- Perubahan Berkas Sejak Terakhir Dibaca ---"),
        "penyegaran hanya boleh terjadi 1x per perubahan, tidak berulang di giliran berikut: {snap3_sys}"
    );
    let stub = ReadFile
        .run(json!({"path": "kata.txt"}), &ctx3)
        .await
        .unwrap();
    assert!(
        stub.contains("\"status\":\"unchanged\""),
        "sidik SHA-256 baru wajib aktif untuk dedup di giliran berikut: {stub}"
    );
}

#[tokio::test]
async fn v0535_unchanged_resume_has_zero_injection_and_zero_annotation() {
    let dir = temp_dir("unchanged-zero-overhead");
    std::fs::write(dir.join("kata.txt"), "Melati#4821").unwrap();
    let store = Arc::new(Store::open_at(&dir.join("selen.db")).unwrap());
    let sid = store
        .create_session(&dir.to_string_lossy(), "mock", "mock-v0535", "Unchanged")
        .unwrap();

    {
        let ctx1 = Ctx::new(dir.clone(), true).with_store(store.clone(), sid.clone());
        assert_eq!(
            ReadFile.run(json!({"path": "kata.txt"}), &ctx1).await.unwrap(),
            "Melati#4821"
        );
    }

    let snaps = Arc::new(Mutex::new(Vec::new()));
    let prov: Arc<dyn Provider> = Arc::new(CaptureSingleCallProv {
        seen_snapshots: snaps.clone(),
        reply_text: "Melati#4821.".into(),
    });
    let reg = default_registry();
    let ctx2 = Ctx::new(dir.clone(), true)
        .with_resumed_session(true)
        .with_store(store.clone(), sid.clone());
    let mut msgs = vec![
        Message::text(Role::System, "sys lama"),
        Message::text(Role::User, "Baca kata.txt"),
        Message::text(Role::Assistant, "Sudah kubaca: Melati#4821."),
    ];
    let _ = run_turn_counted(prov, &reg, &ctx2, &mut msgs, "Apa kata sandinya?", 3)
        .await
        .unwrap();

    let snap = snaps.lock().unwrap()[0].clone();
    let all_text: String = snap
        .iter()
        .map(|m| m.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!all_text.contains("[ISI BASI"));
    assert!(!all_text.contains("Isi terbaru"));
    assert!(!all_text.contains("Perubahan Berkas Sejak Terakhir Dibaca"));

    // Ukur biaya token internal saat berkas kecil berubah vs tak berubah (bukti laporan v0.5.35).
    let bd_unchanged = analyze_token_breakdown(&snap, &[], reg.names().len());
    std::fs::write(dir.join("kata.txt"), "Anggrek#9907").unwrap();
    let snaps_chg = Arc::new(Mutex::new(Vec::new()));
    let prov_chg: Arc<dyn Provider> = Arc::new(CaptureSingleCallProv {
        seen_snapshots: snaps_chg.clone(),
        reply_text: "Anggrek#9907.".into(),
    });
    let ctx3 = Ctx::new(dir.clone(), true)
        .with_resumed_session(true)
        .with_store(store.clone(), sid.clone());
    let mut msgs_chg = vec![
        Message::text(Role::System, "sys lama"),
        Message::text(Role::User, "Baca kata.txt"),
        Message::text(Role::Assistant, "Sudah kubaca: Melati#4821."),
    ];
    let _ = run_turn_counted(prov_chg, &reg, &ctx3, &mut msgs_chg, "Apa kata sandinya?", 3)
        .await
        .unwrap();
    let bd_changed =
        analyze_token_breakdown(&snaps_chg.lock().unwrap()[0], &[], reg.names().len());
    let delta = bd_changed
        .total_tokens()
        .saturating_sub(bd_unchanged.total_tokens());
    assert!(
        delta > 0 && delta < 250,
        "biaya token penyegaran berkas kecil harus ringan (< 250 token), dapat delta={delta}"
    );
}

#[tokio::test]
async fn v0535_deleted_file_is_annotated_stale_without_content_injection() {
    let dir = temp_dir("deleted-file");
    std::fs::write(dir.join("catatan_lama.txt"), "RAHASIA-LAMA-555").unwrap();
    let store = Arc::new(Store::open_at(&dir.join("selen.db")).unwrap());
    let sid = store
        .create_session(&dir.to_string_lossy(), "mock", "mock-v0535", "Deleted")
        .unwrap();

    {
        let ctx1 = Ctx::new(dir.clone(), true).with_store(store.clone(), sid.clone());
        assert_eq!(
            ReadFile
                .run(json!({"path": "catatan_lama.txt"}), &ctx1)
                .await
                .unwrap(),
            "RAHASIA-LAMA-555"
        );
    }
    // Hapus berkas sebelum resume!
    std::fs::remove_file(dir.join("catatan_lama.txt")).unwrap();

    let snaps = Arc::new(Mutex::new(Vec::new()));
    let prov: Arc<dyn Provider> = Arc::new(CaptureSingleCallProv {
        seen_snapshots: snaps.clone(),
        reply_text: "Berkas catatan_lama.txt sudah terhapus dari disk.".into(),
    });
    let reg = default_registry();
    let ctx2 = Ctx::new(dir.clone(), true)
        .with_resumed_session(true)
        .with_store(store.clone(), sid.clone());
    let mut msgs = vec![
        Message::text(Role::System, "sys lama"),
        Message::text(Role::User, "Baca catatan_lama.txt"),
        Message {
            role: Role::Assistant,
            content: vec![Block::ToolUse {
                id: "d1".into(),
                name: "read_file".into(),
                args: json!({"path": "catatan_lama.txt"}),
            }],
        },
        Message {
            role: Role::Tool,
            content: vec![Block::ToolResult {
                id: "d1".into(),
                content: "RAHASIA-LAMA-555".into(),
                is_error: false,
            }],
        },
        Message::text(
            Role::Assistant,
            "Isi catatan_lama.txt adalah RAHASIA-LAMA-555.",
        ),
    ];
    let _ = run_turn_counted(prov, &reg, &ctx2, &mut msgs, "Apa isi catatan_lama.txt?", 3)
        .await
        .unwrap();

    let snap = snaps.lock().unwrap()[0].clone();
    let sys_txt = snap
        .iter()
        .filter(|m| {
            m.role == Role::System || m.plain_text().contains("[RUNTIME_CONTEXT")
        })
        .map(|m| m.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    let asst_txt = snap
        .iter()
        .filter(|m| m.role == Role::Assistant)
        .map(|m| m.plain_text())
        .collect::<Vec<_>>()
        .join("\n");

    assert!(
        sys_txt.contains("terhapus/hilang") && sys_txt.contains("`catatan_lama.txt`"),
        "snapshot harus menyebut berkas terhapus: {sys_txt}"
    );
    assert!(
        !sys_txt.contains("Isi terbaru `catatan_lama.txt`"),
        "berkas terhapus tidak boleh mendapat suntikan isi baru: {sys_txt}"
    );
    assert!(
        asst_txt.contains("[ISI BASI") && asst_txt.contains("tidak ada di disk"),
        "riwayat lama berkas terhapus harus dianotasi [ISI BASI]: {asst_txt}"
    );
    // Entri sudah dihapus dari `session_read_files` -> tidak terus-terusan muncul lagi di sesi berikut.
    assert!(store.load_session_read_files(&sid).unwrap().is_empty());
}

#[tokio::test]
async fn v0535_size_discipline_enforces_per_file_and_total_caps() {
    let dir = temp_dir("size-caps");
    std::fs::write(dir.join("a_besar.txt"), "awal-a").unwrap();
    std::fs::write(dir.join("b_sedang.txt"), "awal-b").unwrap();
    std::fs::write(dir.join("c_ekstra.txt"), "awal-c").unwrap();

    let store = Arc::new(Store::open_at(&dir.join("selen.db")).unwrap());
    let sid = store
        .create_session(&dir.to_string_lossy(), "mock", "mock-v0535", "Caps")
        .unwrap();
    {
        let ctx1 = Ctx::new(dir.clone(), true).with_store(store.clone(), sid.clone());
        for f in ["a_besar.txt", "b_sedang.txt", "c_ekstra.txt"] {
            let _ = ReadFile.run(json!({"path": f}), &ctx1).await.unwrap();
        }
    }

    // Ubah ketiga berkas: A = 25.000 char (> 16.000 per-file cap), B = 12.000 char, C = 5.000 char
    // -> total melampaui pagu total 24.000 char!
    let big_a = "A".repeat(25_000);
    let med_b = "B".repeat(12_000);
    let ext_c = "C".repeat(5_000);
    std::fs::write(dir.join("a_besar.txt"), &big_a).unwrap();
    std::fs::write(dir.join("b_sedang.txt"), &med_b).unwrap();
    std::fs::write(dir.join("c_ekstra.txt"), &ext_c).unwrap();

    let ctx2 = Ctx::new(dir.clone(), true)
        .with_resumed_session(true)
        .with_store(store.clone(), sid.clone());
    let res = {
        let mut tr = ctx2.read_tracker.lock().unwrap();
        tr.hydrate_from_store(&store, &sid);
        tr.check_and_refresh_tracked_files(
            &dir,
            Some(&store),
            Some(&sid),
            DEFAULT_REFRESH_PER_FILE_MAX_CHARS,
            MAX_TOTAL_REFRESH_INJECT_CHARS,
        )
    };

    let total_injected_chars: usize = res
        .refreshed_files
        .iter()
        .filter_map(|rf| rf.content.as_deref())
        .map(|s| s.chars().count())
        .sum();
    assert!(
        total_injected_chars <= MAX_TOTAL_REFRESH_INJECT_CHARS,
        "total suntikan ({total_injected_chars}) dilarang melebihi pagu total {MAX_TOTAL_REFRESH_INJECT_CHARS}"
    );
    let rf_a = res
        .refreshed_files
        .iter()
        .find(|rf| rf.rel_path == "a_besar.txt")
        .unwrap();
    assert!(rf_a.truncated, "berkas 25k char wajib terpotong");
    if let Some(ref body) = rf_a.content {
        assert!(body.chars().count() <= DEFAULT_REFRESH_PER_FILE_MAX_CHARS);
    }

    let sec = format_refreshed_files_snapshot_section(
        &res.statuses,
        &res.refreshed_files,
        DEFAULT_REFRESH_PER_FILE_MAX_CHARS,
        MAX_TOTAL_REFRESH_INJECT_CHARS,
    )
    .unwrap();
    assert!(
        sec.contains("TERPOTONG") && sec.contains("read_file"),
        "potongan berkas besar wajib memuat catatan eksplisit untuk memanggil read_file: {sec}"
    );

    // Berkas terpotong (`a_besar.txt`) TIDAK ditandai sudah terbaca penuh -> `read_file` tetap berjalan normal!
    let full_a = ReadFile
        .run(json!({"path": "a_besar.txt"}), &ctx2)
        .await
        .unwrap();
    assert!(
        !full_a.contains("\"status\":\"unchanged\""),
        "berkas yang terpotong saat penyegaran wajib tetap bisa dibaca via read_file"
    );
}

#[tokio::test]
async fn v0535_mid_session_non_resume_annotates_tool_result_and_injects_fresh_content() {
    let dir = temp_dir("mid-session-refresh");
    std::fs::write(dir.join("status.txt"), "PENDING-001").unwrap();
    let store = Arc::new(Store::open_at(&dir.join("selen.db")).unwrap());
    let sid = store
        .create_session(&dir.to_string_lossy(), "mock", "mock-v0535", "Live")
        .unwrap();
    let ctx = Ctx::new(dir.clone(), true).with_store(store.clone(), sid.clone());

    assert_eq!(
        ReadFile.run(json!({"path": "status.txt"}), &ctx).await.unwrap(),
        "PENDING-001"
    );
    std::fs::write(dir.join("status.txt"), "DONE-999").unwrap();

    let snaps = Arc::new(Mutex::new(Vec::new()));
    let prov: Arc<dyn Provider> = Arc::new(CaptureSingleCallProv {
        seen_snapshots: snaps.clone(),
        reply_text: "Status kini DONE-999.".into(),
    });
    let reg = default_registry();
    let mut msgs = vec![
        Message::text(Role::System, "sys awal"),
        Message::text(Role::User, "Baca status.txt"),
        Message {
            role: Role::Assistant,
            content: vec![Block::ToolUse {
                id: "s1".into(),
                name: "read_file".into(),
                args: json!({"path": "status.txt"}),
            }],
        },
        Message {
            role: Role::Tool,
            content: vec![Block::ToolResult {
                id: "s1".into(),
                content: "PENDING-001".into(),
                is_error: false,
            }],
        },
        Message::text(Role::Assistant, "Status masih PENDING-001."),
    ];
    let _ = run_turn_counted(prov, &reg, &ctx, &mut msgs, "Gimana statusnya sekarang?", 3)
        .await
        .unwrap();

    let snap = snaps.lock().unwrap()[0].clone();
    let extract_tool_results = |m: &Message| -> String {
        m.content
            .iter()
            .filter_map(|b| match b {
                Block::ToolResult { content, .. } => Some(content.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let tool_txt = snap
        .iter()
        .filter(|m| m.role == Role::Tool)
        .map(extract_tool_results)
        .collect::<Vec<_>>()
        .join("\n");
    let asst_txt = snap
        .iter()
        .filter(|m| m.role == Role::Assistant)
        .map(|m| m.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    let sys_txt = snap
        .iter()
        .filter(|m| {
            m.role == Role::System || m.plain_text().contains("[RUNTIME_CONTEXT")
        })
        .map(|m| m.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        tool_txt.contains("[ISI BASI") && tool_txt.contains("PENDING-001"),
        "ToolResult lama di snapshot non-resume wajib diberi prefiks [ISI BASI]: {tool_txt}"
    );
    assert!(
        asst_txt.contains("[ISI BASI") && asst_txt.contains("PENDING-001"),
        "pesan asisten lama di snapshot non-resume wajib diberi prefiks [ISI BASI]: {asst_txt}"
    );
    assert!(
        sys_txt.contains("Isi terbaru `status.txt` per ") && sys_txt.contains("DONE-999"),
        "snapshot non-resume wajib memuat isi terbaru status.txt: {sys_txt}"
    );
    // Riwayat asli di `msgs` tetap bersih untuk audit!
    assert_eq!(extract_tool_results(&msgs[3]), "PENDING-001");
    assert_eq!(msgs[4].plain_text(), "Status masih PENDING-001.");
}
