//! Uji regresi & penerimaan v0.5.33:
//! - Masalah 1: Kesegaran resume & giliran lanjutan — berkas terlacak yang berubah atau terhapus
//!   muncul jelas di snapshot dinamis sesi (bukan berkas tak berubah), dibaca ulang penuh, dan
//!   tracker diperbarui ke sidik SHA-256 baru.
//! - Masalah 2: Integritas cap verifikasi akhir — GAGAL hanya lahir dari exit code bukan-nol
//!   tercatat; keberhasilan exit 0 (termasuk saat output spill over) tidak pernah dikalahkan oleh
//!   catatan `[PEMULIHAN PERKAKAS]` atau probe gagal tak berkaitan; tanpa exit code tercatat ->
//!   `belum terverifikasi` / `belum diverifikasi`; teks panduan harness tidak pernah dikutip sebagai error.

use anyhow::Result;
use async_trait::async_trait;
use selencode::agent::corrector::{
    detect_tooling_config_error_hint, strip_harness_annotations, VerificationTracker,
};
use selencode::agent::run_turn_counted;
use selencode::providers::{
    AssistantReply, Block, Message, Provider, Role, StreamEvent, ToolCall, ToolSpec, Usage,
};
use selencode::store::Store;
use selencode::tools::file::ReadFile;
use selencode::tools::read_tracker::format_changed_files_snapshot_section;
use selencode::tools::{default_registry, Ctx, Registry, Tool};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "selencode_v0533_{tag}_{}_{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

// =========================================================================
// MASALAH 1: Sinyal "berkas berubah" & "berkas terhapus" di snapshot dinamis
// =========================================================================

#[tokio::test]
async fn m1_dynamic_snapshot_signals_modified_and_deleted_but_not_unchanged() {
    let dir = temp_dir("m1-snapshot");
    std::fs::write(dir.join("kata.txt"), "Melati#4821").unwrap();
    std::fs::write(dir.join("tetap.txt"), "stabil-123").unwrap();
    std::fs::write(dir.join("hapus.txt"), "akan-hilang").unwrap();

    let store = Arc::new(Store::open_at(&dir.join("selen.db")).unwrap());
    let sid = store
        .create_session(&dir.to_string_lossy(), "mock", "mock-m", "Kesegaran")
        .unwrap();

    // Giliran 1: baca ketiga berkas -> ketiganya tercatat di `session_read_files`.
    {
        let ctx1 = Ctx::new(dir.clone(), true).with_store(store.clone(), sid.clone());
        assert_eq!(
            ReadFile.run(json!({"path": "kata.txt"}), &ctx1).await.unwrap(),
            "Melati#4821"
        );
        assert_eq!(
            ReadFile.run(json!({"path": "tetap.txt"}), &ctx1).await.unwrap(),
            "stabil-123"
        );
        assert_eq!(
            ReadFile.run(json!({"path": "hapus.txt"}), &ctx1).await.unwrap(),
            "akan-hilang"
        );
    }

    // Tidak ada perubahan -> `format_changed_files_snapshot_section` WAJIB `None` (0 token tambahan!).
    {
        let ctx_same = Ctx::new(dir.clone(), true)
            .with_resumed_session(true)
            .with_store(store.clone(), sid.clone());
        let statuses = {
            let mut tr = ctx_same.read_tracker.lock().unwrap();
            tr.hydrate_from_store(&store, &sid);
            tr.check_tracked_freshness(&dir, Some(&store), Some(&sid))
        };
        assert!(
            format_changed_files_snapshot_section(&statuses).is_none(),
            "saat tidak ada perubahan, bagian snapshot perubahan wajib None"
        );
    }

    // Ubah `kata.txt` -> `Anggrek#9907`, hapus `hapus.txt`, biarkan `tetap.txt` utuh!
    std::fs::write(dir.join("kata.txt"), "Anggrek#9907").unwrap();
    std::fs::remove_file(dir.join("hapus.txt")).unwrap();

    struct InspectSnapshotProv {
        step: AtomicUsize,
        seen_sys: Arc<Mutex<Vec<String>>>,
        seen_reads: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl Provider for InspectSnapshotProv {
        fn model_name(&self) -> &str {
            "mock-v0533-m1"
        }
        async fn stream_chat(
            &self,
            msgs: &[Message],
            _tools: &[ToolSpec],
            _tx: mpsc::Sender<StreamEvent>,
        ) -> Result<AssistantReply> {
            let n = self.step.fetch_add(1, Ordering::SeqCst);
            let sys_text = msgs
                .iter()
                .filter(|m| {
                    m.role == Role::System
                        || m.plain_text().contains("[RUNTIME_CONTEXT")
                })
                .map(|m| m.plain_text())
                .collect::<Vec<_>>()
                .join("\n");
            self.seen_sys.lock().unwrap().push(sys_text);

            for m in msgs {
                if m.role == Role::Tool {
                    for b in &m.content {
                        if let Block::ToolResult { content, .. } = b {
                            self.seen_reads.lock().unwrap().push(content.clone());
                        }
                    }
                }
            }

            if n == 0 {
                Ok(AssistantReply {
                    text: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "r_fresh".into(),
                        name: "read_file".into(),
                        args: json!({"path": "kata.txt"}),
                    }],
                    finish_reason: Some("tool_calls".into()),
                    usage: Some(Usage {
                        input_tokens: 1800,
                        output_tokens: 20,
                        ..Default::default()
                    }),
                })
            } else {
                Ok(AssistantReply {
                    text: "Kata sandi terbaru adalah Anggrek#9907.".into(),
                    tool_calls: Vec::new(),
                    finish_reason: Some("stop".into()),
                    usage: Some(Usage {
                        input_tokens: 1900,
                        output_tokens: 15,
                        ..Default::default()
                    }),
                })
            }
        }
    }

    let seen_sys = Arc::new(Mutex::new(Vec::new()));
    let seen_reads = Arc::new(Mutex::new(Vec::new()));
    let prov: Arc<dyn Provider> = Arc::new(InspectSnapshotProv {
        step: AtomicUsize::new(0),
        seen_sys: seen_sys.clone(),
        seen_reads: seen_reads.clone(),
    });
    let reg = default_registry();
    let ctx2 = Ctx::new(dir.clone(), true)
        .with_resumed_session(true)
        .with_store(store.clone(), sid.clone());
    let mut msgs = vec![
        Message::text(Role::System, "sys lama"),
        Message::text(Role::User, "Baca kata.txt, tetap.txt, dan hapus.txt"),
        Message::text(Role::Assistant, "Sudah kubaca. Kata sandi kata.txt: Melati#4821."),
    ];

    let (ans, _) = run_turn_counted(prov, &reg, &ctx2, &mut msgs, "Apa kata sandinya sekarang?", 4)
        .await
        .unwrap();
    assert!(ans.contains("Anggrek#9907"));

    // Panggilan 0: snapshot dinamis WAJIB menyebut `kata.txt` (berubah) & `hapus.txt` (terhapus),
    // dan TIDAK boleh menyebut `tetap.txt` (tidak berubah)!
    let all_sys = seen_sys.lock().unwrap().clone();
    let sys0 = &all_sys[0];
    assert!(
        sys0.contains("--- Perubahan Berkas Sejak Terakhir Dibaca ---"),
        "snapshot dinamis wajib memuat bagian perubahan berkas: {sys0}"
    );
    assert!(sys0.contains("`kata.txt`"), "berkas berubah wajib disebut: {sys0}");
    assert!(
        sys0.contains("terhapus/hilang") && sys0.contains("`hapus.txt`"),
        "berkas terhapus wajib disebut sebagai hilang/terhapus: {sys0}"
    );
    assert!(
        !sys0.contains("`tetap.txt`"),
        "berkas tidak berubah TIDAK boleh disebut di daftar perubahan: {sys0}"
    );

    // Hasil `read_file("kata.txt")` wajib mengembalikan isi BARU penuh (`Anggrek#9907`).
    assert!(
        seen_reads.lock().unwrap().iter().any(|r| r.contains("Anggrek#9907")),
        "read_file ulang harus mengembalikan isi baru"
    );

    // Pada langkah 1 sesudah `kata.txt` dibaca ulang segar, `kata.txt` tidak lagi ditandai berubah!
    let sys1 = &all_sys[1];
    assert!(
        !sys1.contains("Berkas berubah sejak terakhir dibaca di sesi ini: `kata.txt`"),
        "sesudah dibaca ulang segar, kata.txt tidak boleh lagi ditandai basi di langkah berikutnya: {sys1}"
    );

    // Pembacaan berikutnya atas `kata.txt` (tidak berubah lagi) -> tracker kini memegang sidik BARU -> stub unchanged!
    let stub = ReadFile
        .run(json!({"path": "kata.txt"}), &ctx2)
        .await
        .unwrap();
    assert!(
        stub.contains("\"status\":\"unchanged\""),
        "tracker wajib terbarui ke sidik SHA-256 baru, dapat: {stub}"
    );
    // Dan `tetap.txt` tetap terdedup seperti v0.5.32!
    let stub_tetap = ReadFile
        .run(json!({"path": "tetap.txt"}), &ctx2)
        .await
        .unwrap();
    assert!(stub_tetap.contains("\"status\":\"unchanged\""));
}

#[tokio::test]
async fn m1_mid_session_non_resume_turn_detects_external_file_change() {
    // Sesi hidup berumur panjang (mis. Telegram gateway tanpa `/resume`):
    // giliran 1 membaca `kata.txt`, lalu berkas berubah di disk sebelum giliran 2.
    let dir = temp_dir("m1-mid-session");
    std::fs::write(dir.join("kata.txt"), "VersiLama#1111").unwrap();
    let store = Arc::new(Store::open_at(&dir.join("selen.db")).unwrap());
    let sid = store
        .create_session(&dir.to_string_lossy(), "mock", "mock-m", "Sesi Panjang")
        .unwrap();
    let ctx = Ctx::new(dir.clone(), true).with_store(store.clone(), sid.clone());

    // Giliran 1 membaca berkas.
    assert_eq!(
        ReadFile.run(json!({"path": "kata.txt"}), &ctx).await.unwrap(),
        "VersiLama#1111"
    );
    // Perubahan eksternal di tengah sesi hidup!
    std::fs::write(dir.join("kata.txt"), "VersiBaru#2222").unwrap();

    struct CaptureMidTurnProv {
        seen_all_sys: Arc<Mutex<Vec<String>>>,
    }
    #[async_trait]
    impl Provider for CaptureMidTurnProv {
        fn model_name(&self) -> &str {
            "mock-mid"
        }
        async fn stream_chat(
            &self,
            msgs: &[Message],
            _tools: &[ToolSpec],
            _tx: mpsc::Sender<StreamEvent>,
        ) -> Result<AssistantReply> {
            let sys: String = msgs
                .iter()
                .filter(|m| {
                    m.role == Role::System
                        || m.plain_text().contains("[RUNTIME_CONTEXT")
                })
                .map(|m| m.plain_text())
                .collect::<Vec<_>>()
                .join("\n");
            self.seen_all_sys.lock().unwrap().push(sys);
            Ok(AssistantReply {
                text: "Oke.".into(),
                tool_calls: Vec::new(),
                finish_reason: Some("stop".into()),
                usage: None,
            })
        }
    }

    let seen = Arc::new(Mutex::new(Vec::new()));
    let prov: Arc<dyn Provider> = Arc::new(CaptureMidTurnProv {
        seen_all_sys: seen.clone(),
    });
    let reg = default_registry();
    let mut msgs = vec![
        Message::text(Role::System, "sys awal"),
        Message::text(Role::User, "Baca kata.txt"),
        Message::text(Role::Assistant, "Isinya VersiLama#1111."),
    ];
    let _ = run_turn_counted(prov, &reg, &ctx, &mut msgs, "Apa isinya sekarang?", 2)
        .await
        .unwrap();

    let sys_sent = &seen.lock().unwrap()[0];
    assert!(
        sys_sent.contains("--- Perubahan Berkas Sejak Terakhir Dibaca ---")
            && sys_sent.contains("`kata.txt`"),
        "giliran lanjutan pada sesi hidup wajib mendapat sinyal perubahan berkas: {sys_sent}"
    );
    // Pastikan catatan efemeral tidak mencemari `messages` permanen.
    assert!(
        !msgs.iter().any(|m| m.plain_text().contains("Perubahan Berkas Sejak Terakhir Dibaca")),
        "catatan efemeral giliran tidak boleh tersimpan permanen di riwayat pesan"
    );
}

// =========================================================================
// MASALAH 2: Integritas Cap Verifikasi Akhir (3 kasus + spillover + config edit)
// =========================================================================

#[test]
fn m2_verification_cap_three_core_cases_and_no_harness_text_leak() {
    // Kasus (a): Build Svelte (`cd catatan-keuangan && npm run build`) LULUS exit 0,
    // lalu terjadi probe tak terkait yang gagal / pesan tanpa exit code / catatan harness ->
    // cap WAJIB tetap LULUS mengutip exit code 0!
    let mut tr_pass = VerificationTracker::new(None);
    tr_pass.observe_tool_at_step(
        "edit_file",
        &json!({"path": "catatan-keuangan/src/routes/+page.svelte"}),
        "OK: diedit.",
        false,
        1,
    );
    tr_pass.observe_tool_at_step(
        "run_shell",
        &json!({"command": "cd catatan-keuangan && npm run build"}),
        "exit code: 0\nvite v6.0.0 building SSR bundle for production...\n.svelte-kit/output/server/index.js\n✓ built in 1.26s",
        false,
        2,
    );
    // Probe tak terkait gagal (exit 1) & panggilan ditolak user (tanpa exit code) tidak boleh mengalahkan LULUS!
    tr_pass.observe_tool_at_step(
        "run_shell",
        &json!({"command": "node -e \"process.exit(1)\""}),
        "exit code: 1\nError: probe gagal",
        false,
        3,
    );
    tr_pass.observe_tool_at_step(
        "run_shell",
        &json!({"command": "cd catatan-keuangan && npm run build"}),
        "Ditolak user — perintah TIDAK dijalankan: cd catatan-keuangan && npm run build",
        false,
        4,
    );
    tr_pass.observe_tool_at_step(
        "run_shell",
        &json!({"command": "cd catatan-keuangan && npm run build"}),
        "exit code: ?\n(timeout tanpa exit code)",
        false,
        5,
    );

    assert_eq!(tr_pass.last_verify_passed, Some(true));
    assert_eq!(tr_pass.last_verify_exit_code, Some(0));
    assert!(tr_pass.last_verify_recorded_at.is_some());
    assert!(
        tr_pass.honest_unverified_closing_note("Selesai.").is_none(),
        "build sukses tercatat tidak boleh memunculkan cap GAGAL"
    );
    let line_a = tr_pass.closing_verification_summary_line(true).unwrap();
    assert!(
        line_a.contains("exit code 0 (LULUS)") && line_a.contains("built in 1.26s"),
        "cap kasus (a) wajib LULUS mengutip exit code 0: {line_a}"
    );
    assert!(!line_a.contains("[PEMULIHAN PERKAKAS]"));

    // Kasus (b): Build GAGAL beneran (exit code 1) bahkan bila teks `[PEMULIHAN PERKAKAS]` ikut lewat ->
    // cap GAGAL HANYA mengutip ekor error ASLI build, BUKAN `[PEMULIHAN PERKAKAS]`!
    let mut tr_fail = VerificationTracker::new(None);
    tr_fail.observe_tool_at_step(
        "edit_file",
        &json!({"path": "catatan-keuangan/src/app.css"}),
        "OK",
        false,
        1,
    );
    let annotated_fail = "exit code: 1\n\
        [vite:css] Failed to resolve import \"./hilang.css\" from \"src/app.css\"\n\
        error during build:\n\
        RollupError: Could not resolve \"./hilang.css\" from \"src/app.css\"\n\n\
        [PEMULIHAN PERKAKAS] Galat ini tampak berasal dari konfigurasi/perkakas proyek. Baca galat teratas...";
    tr_fail.observe_tool_at_step(
        "run_shell",
        &json!({"command": "cd catatan-keuangan && npm run build"}),
        annotated_fail,
        false,
        2,
    );
    assert_eq!(tr_fail.last_verify_passed, Some(false));
    assert_eq!(tr_fail.last_verify_exit_code, Some(1));
    let note_b = tr_fail.honest_unverified_closing_note("Selesai.").unwrap();
    assert!(
        note_b.contains("[Status Verifikasi Akhir — GAGAL]")
            && note_b.contains("exit code 1")
            && note_b.contains("RollupError"),
        "cap kasus (b) wajib GAGAL mengutip error asli build: {note_b}"
    );
    assert!(
        !note_b.contains("[PEMULIHAN PERKAKAS]"),
        "teks harness `[PEMULIHAN PERKAKAS]` DILARANG dikutip pada cap: {note_b}"
    );
    let line_b = tr_fail.closing_verification_summary_line(true).unwrap();
    assert!(
        line_b.contains("exit code 1 (GAGAL)") && !line_b.contains("[PEMULIHAN PERKAKAS]"),
        "ringkasan kasus (b) wajib bebas teks harness: {line_b}"
    );

    // Kasus (c): Tanpa eksekusi verifikasi tercatat (atau hanya timeout `?` / ditolak user tanpa exit code) ->
    // status WAJIB `belum terverifikasi` / `belum diverifikasi`, TIDAK PERNAH GAGAL!
    let mut tr_none = VerificationTracker::new(None);
    tr_none.observe_tool_at_step(
        "edit_file",
        &json!({"path": "catatan-keuangan/src/routes/+page.svelte"}),
        "OK",
        false,
        1,
    );
    tr_none.observe_tool_at_step(
        "run_shell",
        &json!({"command": "cd catatan-keuangan && npm run build"}),
        "exit code: ?\nterputus sebelum selesai",
        false,
        2,
    );
    assert!(!tr_none.has_verification_run);
    assert!(tr_none.last_verify_exit_code.is_none());
    assert!(
        tr_none.honest_unverified_closing_note("Selesai.").is_none(),
        "tanpa exit code tercatat tidak boleh memunculkan cap GAGAL"
    );
    let line_c = tr_none.closing_verification_summary_line(true).unwrap();
    assert!(
        line_c.contains("belum terverifikasi") && !line_c.contains("GAGAL"),
        "tanpa exit code tercatat wajib `belum terverifikasi`, bukan GAGAL: {line_c}"
    );

    // Kasus (d): `detect_tooling_config_error_hint` tidak boleh memicu pada exit code 0 maupun tanpa exit code
    // (termasuk output besar yang sudah dibungkus `[Spillover ...]`).
    let spilled_ok = "[Spillover `run_shell` (20000 char) — arsip penuh: /tmp/x.txt]\n\
        (Catatan: bagian tengah tidak ditampilkan)\n\
        exit code: 0\n\
        .svelte-kit/output/client/app.js\n\
        ✓ built in 1.26s";
    assert!(
        detect_tooling_config_error_hint("cd catatan-keuangan && npm run build", spilled_ok)
            .is_none(),
        "build sukses yang spill-over tidak boleh memicu [PEMULIHAN PERKAKAS]"
    );
    assert!(
        detect_tooling_config_error_hint(
            "cd catatan-keuangan && npm run build",
            "exit code: ?\n.svelte-kit/output/"
        )
        .is_none(),
        "keluaran tanpa exit code tercatat tidak boleh memicu [PEMULIHAN PERKAKAS]"
    );
    assert!(!strip_harness_annotations(annotated_fail).contains("[PEMULIHAN PERKAKAS]"));

    // Kasus (e): Edit konfigurasi proyek di tengah sesi -> perintah verifikasi baru menggantikan perintah lama yang basi.
    let mut tr_cfg = VerificationTracker::new(None);
    tr_cfg.observe_tool_at_step(
        "edit_file",
        &json!({"path": "src/index.ts"}),
        "OK",
        false,
        1,
    );
    tr_cfg.observe_tool_at_step(
        "run_shell",
        &json!({"command": "npm test"}),
        "exit code: 1\nMissing script: test",
        false,
        2,
    );
    assert_eq!(tr_cfg.last_verify_passed, Some(false));
    tr_cfg.observe_tool_at_step(
        "edit_file",
        &json!({"path": "package.json"}),
        "OK",
        false,
        3,
    );
    tr_cfg.observe_tool_at_step(
        "run_shell",
        &json!({"command": "npm run build"}),
        "exit code: 0\n✓ built in 1.1s",
        false,
        4,
    );
    assert_eq!(tr_cfg.last_verify_cmd.as_deref(), Some("npm run build"));
    assert_eq!(tr_cfg.last_verify_passed, Some(true));
    assert_eq!(tr_cfg.last_verify_exit_code, Some(0));
    assert!(tr_cfg.honest_unverified_closing_note("Selesai.").is_none());
}

#[tokio::test]
async fn m2_loop_spilled_svelte_build_exit_zero_stays_lulus_without_pemulihan_perkakas() {
    // Reproduksi persis skenario produksi Svelte: `cd catatan-keuangan && npm run build`
    // keluar dengan `exit code: 0` + output besar (>12KB mengandung `.svelte-kit/`) yang memicu spillover!
    let dir = temp_dir("m2-loop-spillover");
    std::fs::create_dir_all(dir.join("catatan-keuangan/src")).unwrap();
    std::fs::write(dir.join("catatan-keuangan/src/page.svelte"), "<h1>Old</h1>").unwrap();

    struct FakeHugeBuildShell;
    #[async_trait]
    impl Tool for FakeHugeBuildShell {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "run_shell".into(),
                description: "mock shell".into(),
                parameters: json!({"type": "object", "properties": {"command": {"type": "string"}}, "required": ["command"]}),
            }
        }
        async fn run(&self, _args: Value, _ctx: &Ctx) -> Result<String> {
            let mut out = String::from("exit code: 0\nvite v6.0.0 building for production...\n");
            for i in 0..320 {
                out.push_str(&format!(
                    ".svelte-kit/output/client/_app/immutable/chunks/chunk-{i:03}.js   12.34 kB | gzip: 4.56 kB\n"
                ));
            }
            out.push_str("✓ built in 1.26s\n");
            Ok(out)
        }
    }

    struct SvelteEditBuildProv {
        step: AtomicUsize,
    }
    #[async_trait]
    impl Provider for SvelteEditBuildProv {
        fn model_name(&self) -> &str {
            "mock-svelte-v0533"
        }
        async fn stream_chat(
            &self,
            _msgs: &[Message],
            _tools: &[ToolSpec],
            _tx: mpsc::Sender<StreamEvent>,
        ) -> Result<AssistantReply> {
            match self.step.fetch_add(1, Ordering::SeqCst) {
                0 => Ok(AssistantReply {
                    text: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "e1".into(),
                        name: "edit_file".into(),
                        args: json!({
                            "path": "catatan-keuangan/src/page.svelte",
                            "old": "<h1>Old</h1>",
                            "new": "<h1 class=\"clay\">New</h1>"
                        }),
                    }],
                    finish_reason: Some("tool_calls".into()),
                    usage: None,
                }),
                1 => Ok(AssistantReply {
                    text: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "b1".into(),
                        name: "run_shell".into(),
                        args: json!({"command": "cd catatan-keuangan && npm run build"}),
                    }],
                    finish_reason: Some("tool_calls".into()),
                    usage: None,
                }),
                _ => Ok(AssistantReply {
                    text: "Perombakan gaya clay selesai dan build berhasil.".into(),
                    tool_calls: Vec::new(),
                    finish_reason: Some("stop".into()),
                    usage: None,
                }),
            }
        }
    }

    let mut reg = Registry::new();
    reg = reg
        .register(Arc::new(selencode::tools::file::EditFile))
        .register(Arc::new(FakeHugeBuildShell));
    let ctx = Ctx::new(dir.clone(), true).with_self_correct(true);
    let prov: Arc<dyn Provider> = Arc::new(SvelteEditBuildProv {
        step: AtomicUsize::new(0),
    });
    let mut msgs = Vec::new();
    let (ans, _) = run_turn_counted(
        prov,
        &reg,
        &ctx,
        &mut msgs,
        "Ubah tampilan halaman ke gaya clay lalu build",
        6,
    )
    .await
    .unwrap();

    assert!(
        !ans.contains("[Status Verifikasi Akhir — GAGAL]"),
        "build exit 0 yang spill-over TIDAK BOLEH dicap GAGAL: {ans}"
    );
    assert!(
        !ans.contains("[PEMULIHAN PERKAKAS]"),
        "build exit 0 yang spill-over TIDAK BOLEH memicu [PEMULIHAN PERKAKAS]: {ans}"
    );
    assert!(
        ans.contains("exit code 0 (LULUS)"),
        "cap penutup wajib mencatat exit code 0 (LULUS): {ans}"
    );
}
