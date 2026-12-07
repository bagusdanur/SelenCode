//! Tes integrasi v0.5.78 — PAKET BRIEF "BERESKAN SEMUA" (4 pekerjaan):
//! 1. Paket Perbaikan Kecil: `/undo` CLI memakai `run_changes` (termasuk berkas terhapus lewat shell),
//!    `selen run` di folder sama melanjutkan sesi terakhir (opt-out `--new`), dan jendela konteks
//!    seragam (`resolve_effective_context_limit`: Nemotron 131.072 di banner, sesi, & doctor).
//! 2. Pemicu Skill Konsisten (2/3 -> 3/3): gerbang kelas desain `frontend-design` memuat skill
//!    secara verbatim (`source='gate'`) saat model melewatkan `skill_view`, sambil menjaga 0 pemuatan
//!    pada tugas non-UI (Skenario A/E).
//! 3. Standar Verifikasi UI yang Diwajibkan Harness: `browser_exec` `verify_flow`/`tap`/`check_reachability`
//!    (`visible` + `elementFromPoint` + ketukan koordinat CDP), dan gerbang menolak bukti klik JS buta
//!    dengan cap jujur `BELUM TERVERIFIKASI` (`belum-terverifikasi-jangkauan-ui`), bukan `LULUS`.
//! 4. Kecepatan Run + Poles Desain: approval berkelas/per-run yang tetap menjaga gerbang destruktif,
//!    skala `max_output_tokens` awal ke kapasitas model aktif (32k), hilangkan aturan potong mikro 150 baris,
//!    dan batas keras tinjau visual `MAX_VISUAL_REVIEW_SCREENSHOTS = 2`.

use async_trait::async_trait;
use selencode::agent::context::{
    build_system_prompt, recommended_initial_max_output_tokens, resolve_effective_context_limit,
};
use selencode::agent::corrector::{
    is_blind_js_click_shell_cmd, is_real_ui_reachability_shell_cmd, is_ui_web_file,
    VerificationTracker, VerifyFailureClass,
};
use selencode::agent::plan::TurnMode;
use selencode::agent::{
    classify_required_skill_for_turn, is_frontend_ui_prompt, run_turn_ui_mode,
};
use selencode::config::{Config, ProviderCfg};
use selencode::doctor::run_doctor;
use selencode::providers::{AssistantReply, Message, Provider, StreamEvent, ToolCall, ToolSpec, Usage};
use selencode::run_changes::PreRunSnapshot;
use selencode::sandbox::SandboxController;
use selencode::security::{
    classify_approval, ApprovalClass, ApprovalMode, ApprovalPolicy,
};
use selencode::skills::{scan_skills_in_dirs, seed_builtin_skills_to};
use selencode::store::Store;
use selencode::tools::browser::{
    build_reachability_probe_js, BLIND_JS_CLICK_MARKER, MAX_VISUAL_REVIEW_SCREENSHOTS,
    UI_REACHABILITY_FAILED_MARKER, UI_REACHABILITY_VERIFIED_MARKER,
};
use selencode::tools::{default_registry, Ctx};
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "selen_v0578_{label}_{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn brief1_cli_undo_shell_delete_run_resume_and_consistent_context_window() {
    let ws = temp_dir("brief1");
    let store = Store::open_at(&ws.join("selen.db")).unwrap();
    let cwd_str = ws.to_string_lossy().to_string();

    // 1.1: `/undo` CLI memakai `latest_unrestored_run_changes` + `restore_run_changes`
    let sid = store
        .create_session(&cwd_str, "9router", "oc/nemotron-3.5-super-vl-free", "uji undo")
        .unwrap();
    let orig_a = b"awal-a\n".to_vec();
    let orig_lama = b"berkas lama terhapus lewat shell\n".to_vec();
    std::fs::write(ws.join("a.txt"), &orig_a).unwrap();
    std::fs::write(ws.join("lama.txt"), &orig_lama).unwrap();

    let snap = PreRunSnapshot::capture(&ws);
    std::fs::write(ws.join("a.txt"), b"diubah-a\nbaris-2\n").unwrap();
    std::fs::write(ws.join("baru.txt"), b"baru\n").unwrap();
    std::fs::remove_file(ws.join("lama.txt")).unwrap(); // simulasi hapus lewat shell!

    let rec = snap.diff_against_disk("run-cli-b4", &sid, 1, &[]);
    store.save_run_changes(&rec).unwrap();

    let unrestored = store
        .latest_unrestored_run_changes(&sid)
        .unwrap()
        .expect("run belum pulih wajib ditemukan");
    assert_eq!(unrestored.run_id, "run-cli-b4");
    assert_eq!(unrestored.file_count, 3);

    let rep = store.restore_run_changes(&unrestored.run_id, Some(&ws)).unwrap();
    assert!(rep.recreated_files.contains(&"lama.txt".to_string()));
    assert!(rep.restored_files.contains(&"a.txt".to_string()));
    assert!(rep.removed_files.contains(&"baru.txt".to_string()));
    assert_eq!(std::fs::read(ws.join("a.txt")).unwrap(), orig_a);
    assert_eq!(std::fs::read(ws.join("lama.txt")).unwrap(), orig_lama);
    assert!(!ws.join("baru.txt").exists());
    assert!(store.latest_unrestored_run_changes(&sid).unwrap().is_none());

    // 1.2: `selen run` di folder sama melanjutkan sesi terakhir lewat pointer `cli_last_session`
    store.set_cli_last_session(&cwd_str, &sid).unwrap();
    let resumed = store
        .resolve_cli_resume_session(&cwd_str, false)
        .unwrap()
        .expect("selen run kedua di folder sama wajib menemukan sesi terakhir");
    assert_eq!(resumed.id, sid);

    // 1.3: Sumber tunggal ukuran jendela konteks untuk Nemotron (131.072 konsisten walau cache router 128.000)
    let lim_no_cache =
        resolve_effective_context_limit(None, None, 100_000, "oc/nemotron-3.5-super-vl-free");
    let lim_rounded_cache = resolve_effective_context_limit(
        None,
        Some(128_000),
        100_000,
        "oc/nemotron-3.5-super-vl-free",
    );
    let lim_exact_cache = resolve_effective_context_limit(
        None,
        Some(131_072),
        100_000,
        "oc/nemotron-3.5-super-vl-free",
    );
    assert_eq!(lim_no_cache, 131_072);
    assert_eq!(lim_rounded_cache, 131_072);
    assert_eq!(lim_exact_cache, 131_072);

    // Doctor melaporkan angka jendela yang persis sama!
    let mut cfg = Config::empty();
    let pcfg = ProviderCfg {
        kind: "openai".into(),
        base_url: Some("http://127.0.0.1:9999/v1".into()),
        api_key: Some("dummy".into()),
        api_key_env: String::new(),
        model: "oc/nemotron-3.5-super-vl-free".into(),
        models: vec!["oc/nemotron-3.5-super-vl-free".into()],
        fallback: Vec::new(),
        context_limit: None,
        price_in: None,
        price_out: None,
    };
    cfg.default_provider = "9router".into();
    cfg.providers.insert("9router".into(), pcfg.clone());
    let doc = run_doctor(
        &cfg,
        &ws,
        "9router",
        &pcfg,
        &store,
        &SandboxController::default(),
    );
    let prov_check = doc
        .checks
        .iter()
        .find(|c| c.name == "Provider")
        .expect("Provider check wajib ada");
    assert!(
        prov_check.detail.contains("131,072"),
        "doctor wajib menampilkan jendela konteks konsisten 131,072: {}",
        prov_check.detail
    );

    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn brief2_frontend_skill_gate_fires_3_of_3_and_zero_on_non_ui() {
    let ws = temp_dir("brief2-gate");
    let skills_root = ws.join("skills");
    seed_builtin_skills_to(&skills_root);
    // Tambahkan `frontend-design` lokal di workspace (seperti skill terpasang pengguna)
    let fd_dir = ws.join(".selencode").join("skills").join("frontend-design");
    std::fs::create_dir_all(&fd_dir).unwrap();
    let fd_body = "---\nname: frontend-design\ndescription: Desain frontend/UI production-grade dengan estetika tajam.\n---\n# Panduan Frontend Design\nGunakan tipografi editorial dan kontras kuat.\n";
    std::fs::write(fd_dir.join("SKILL.md"), fd_body).unwrap();

    let scan = scan_skills_in_dirs(&ws, Some(&skills_root));

    // 3/3 sampel tugas frontend WAJIB memicu gerbang `frontend-design`:
    for prompt in [
        "Buatkan landing page kafe Kopi Senja dalam index.html yang elegan.",
        "Buatkan halaman website barbershop klasik lengkap dengan daftar layanan dan booking.",
        "Bangun aplikasi web kasir WarungKu (HTML/CSS/JS) mobile-first.",
    ] {
        assert!(is_frontend_ui_prompt(prompt), "harus terdeteksi UI: {prompt}");
        assert_eq!(
            classify_required_skill_for_turn(prompt, &scan.skills).as_deref(),
            Some("frontend-design"),
            "gerbang frontend-design wajib aktif untuk: {prompt}"
        );
    }

    // Tugas non-UI (Skenario A & E) WAJIB tetap nol pemuatan!
    for non_ui in [
        "Buat skrip rekap.py yang membaca nilai.csv dan mencetak rata-rata ke stdout.",
        "Apa kata sandi di kata.txt?",
        "Jelaskan apa itu CSS flexbox secara singkat.",
        "Buatkan landing page barbershop tanpa skill.",
    ] {
        assert_eq!(
            classify_required_skill_for_turn(non_ui, &scan.skills),
            None,
            "tugas non-UI / opt-out dilarang memicu skill: {non_ui}"
        );
    }

    // Kelas debug tidak mundur: tetap `systematic-debugging`!
    assert_eq!(
        classify_required_skill_for_turn(
            "Perbaiki bug pada halaman hitung.js yang hasilnya salah.",
            &scan.skills
        )
        .as_deref(),
        Some("systematic-debugging")
    );

    // Uji loop nyata: model langsung menulis index.html barbershop TANPA memanggil `skill_view` ->
    // gerbang harness WAJIB menahan tulis berkas, memuat `frontend-design` verbatim, dan mencatat `source='gate'`!
    let store = Arc::new(Store::open_at(&ws.join("selen.db")).unwrap());
    let sid = store
        .create_session(&ws.to_string_lossy(), "9router", "oc/nemotron-3.5-super-vl-free", "barbershop")
        .unwrap();

    struct SkipSkillBarbershopProv {
        calls: AtomicUsize,
    }
    #[async_trait]
    impl Provider for SkipSkillBarbershopProv {
        fn model_name(&self) -> &str {
            "oc/nemotron-3.5-super-vl-free"
        }
        async fn stream_chat(
            &self,
            _msgs: &[Message],
            _tools: &[ToolSpec],
            _tx: mpsc::Sender<StreamEvent>,
        ) -> anyhow::Result<AssistantReply> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                // Langsung mencoba write_file tanpa skill_view (persis pola gagal CLI barbershop di v0.5.75!)
                Ok(AssistantReply {
                    text: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "w1".into(),
                        name: "write_file".into(),
                        args: json!({"path": "index.html", "content": "<h1>Barber</h1>"}),
                    }],
                    finish_reason: Some("tool_calls".into()),
                    usage: Some(Usage { input_tokens: 1200, output_tokens: 40, ..Default::default() }),
                })
            } else if n == 1 {
                Ok(AssistantReply {
                    text: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "w2".into(),
                        name: "write_file".into(),
                        args: json!({"path": "index.html", "content": "<!doctype html><html><body><h1>Barber Klasik</h1></body></html>"}),
                    }],
                    finish_reason: Some("tool_calls".into()),
                    usage: Some(Usage { input_tokens: 1500, output_tokens: 50, ..Default::default() }),
                })
            } else {
                Ok(AssistantReply {
                    text: "Halaman website barbershop sudah dibuat.".into(),
                    tool_calls: vec![],
                    finish_reason: Some("stop".into()),
                    usage: Some(Usage { input_tokens: 1600, output_tokens: 20, ..Default::default() }),
                })
            }
        }
    }

    let prov: Arc<dyn Provider> = Arc::new(SkipSkillBarbershopProv {
        calls: AtomicUsize::new(0),
    });
    let reg = default_registry();
    let mut ctx = Ctx::new(ws.clone(), true).with_store(store.clone(), sid.clone());
    ctx.guard.enabled = true;
    let (ui_tx, _ui_rx) = mpsc::channel(64);
    let mut msgs = Vec::new();
    let _ = run_turn_ui_mode(
        prov,
        &reg,
        &ctx,
        &mut msgs,
        "Buatkan halaman website barbershop klasik lengkap dengan daftar layanan.",
        8,
        ui_tx,
        TurnMode::Execute,
    )
    .await
    .unwrap();

    let events = store.list_session_skill_loads(&sid).unwrap();
    let gate_ev = events
        .iter()
        .find(|e| e.skill_name == "frontend-design" && e.source == "gate")
        .expect("gerbang frontend-design wajib tercatat dengan source='gate' di skill_usage_events");
    assert_eq!(gate_ev.delivered_chars, gate_ev.file_chars, "isi skill dari gerbang wajib verbatim utuh");

    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn brief3_ui_verification_gate_rejects_blind_js_click_and_accepts_reachability() {
    // 1. Skrip probe jangkauan memuat display:none, visibility, getBoundingClientRect, & elementFromPoint
    let probe_js = build_reachability_probe_js(Some("#btn-cart"), None);
    assert!(probe_js.contains("elementFromPoint"));
    assert!(probe_js.contains("display === 'none'"));
    assert!(probe_js.contains("visibility === 'hidden'"));
    assert!(probe_js.contains("getBoundingClientRect"));

    // 2. Uji jebakan (kelas run b Nemotron): edit HTML + klik JS buta -> WAJIB ditolak sebagai BELUM TERVERIFIKASI!
    let mut trap = VerificationTracker::default();
    assert!(is_ui_web_file("index.html"));
    assert!(!is_ui_web_file("rekap.py"));
    trap.observe_tool_at_step(
        "write_file",
        &json!({"path": "index.html", "content": "<button style='display:none' id='cart'>Cart</button>"}),
        "OK: index.html ditulis (60 byte).",
        false,
        1,
    );
    trap.observe_tool_at_step(
        "browser_exec",
        &json!({"actions": [{"op": "click", "selector": "#cart"}]}),
        &format!("[1] {BLIND_JS_CLICK_MARKER} diklik: #cart"),
        false,
        2,
    );
    assert!(trap.edited_ui_file);
    assert!(!trap.ui_reachability_verified);
    assert!(trap.ui_blind_js_click_only);
    assert!(trap.ui_verification_is_insufficient("Semua alur 50/50 lulus!").is_some());

    let note = trap
        .honest_unverified_closing_note("Semua alur 50/50 lulus!")
        .expect("gerbang wajib memberi catatan BELUM TERVERIFIKASI");
    assert!(note.contains("BELUM TERVERIFIKASI"), "{note}");
    assert!(
        note.contains(VerifyFailureClass::UiReachabilityUnverified.label()),
        "{note}"
    );
    assert!(!note.contains("LULUS"), "klik JS buta dilarang mendapat cap LULUS: {note}");

    let summary = trap.closing_verification_summary_line(true).unwrap();
    assert!(summary.contains("belum terverifikasi"), "{summary}");
    assert!(!summary.contains("LULUS"), "{summary}");

    // 3. Jika `verify_flow` menemukan elemen tersembunyi/tertutup -> tercatat GAGAL nyata!
    let mut caught = VerificationTracker::default();
    caught.observe_tool_at_step(
        "write_file",
        &json!({"path": "index.html", "content": "<button style='display:none' id='cart'>Cart</button>"}),
        "OK: index.html ditulis (60 byte).",
        false,
        1,
    );
    caught.observe_tool_at_step(
        "browser_exec",
        &json!({"actions": [{"op": "verify_flow", "steps": [{"selector": "#cart"}]}]}),
        &format!("[1] {UI_REACHABILITY_FAILED_MARKER} verify_flow gagal: tersembunyi (display:none)"),
        false,
        2,
    );
    assert!(!caught.ui_reachability_verified);
    assert_eq!(caught.last_verify_passed, Some(false));

    // 4. Bukti jangkauan nyata (`[UI_REACHABILITY_VERIFIED]` atau Playwright real locator click) -> LULUS sah!
    let mut valid = VerificationTracker::default();
    valid.observe_tool_at_step(
        "write_file",
        &json!({"path": "index.html", "content": "<button id='cart'>Cart</button>"}),
        "OK: index.html ditulis (40 byte).",
        false,
        1,
    );
    valid.observe_tool_at_step(
        "browser_exec",
        &json!({"actions": [{"op": "verify_flow", "viewport": "mobile", "steps": [{"selector": "#cart"}]}]}),
        &format!("[1] {UI_REACHABILITY_VERIFIED_MARKER} verify_flow LULUS (1/1 langkah nyata)"),
        false,
        2,
    );
    assert!(valid.ui_reachability_verified);
    assert!(valid.ui_verification_is_insufficient("Semua alur 50/50 lulus!").is_none());
    let valid_sum = valid.closing_verification_summary_line(true).unwrap();
    assert!(valid_sum.contains("(LULUS)"), "{valid_sum}");

    // Helper klasifikasi perintah shell Playwright nyata vs klik JS buta
    assert!(is_real_ui_reachability_shell_cmd(
        "node verify.mjs",
        "playwright page.locator('#cart').click() passed"
    ));
    assert!(is_blind_js_click_shell_cmd(
        "node check.mjs",
        "page.evaluate(() => document.querySelector('#cart').click())"
    ));
}

#[test]
fn brief4_class_approvals_output_scaling_and_bounded_visual_review() {
    // 4.1: Approval berkelas & per-run menurunkan friksi sambil tetap melindungi aksi destruktif
    assert_eq!(
        classify_approval("write_file index.html", "diff"),
        ApprovalClass::WorkspaceWrite
    );
    assert_eq!(
        classify_approval("run_shell: pytest -q", ""),
        ApprovalClass::WorkspaceTestCmd
    );
    assert_eq!(
        classify_approval("browser_exec", "verify_flow"),
        ApprovalClass::BrowserVerify
    );
    assert_eq!(
        classify_approval("run_shell: rm -rf ./build", ""),
        ApprovalClass::DestructiveOrExternal
    );
    assert_eq!(
        classify_approval("run_shell: git push --force origin main", ""),
        ApprovalClass::DestructiveOrExternal
    );
    assert_eq!(
        classify_approval("write_file ../outside.txt", ""),
        ApprovalClass::DestructiveOrExternal
    );

    let mut pol = ApprovalPolicy::new(ApprovalMode::Ask);
    assert!(!pol.is_auto_allowed_for("write_file app.js", ""));
    assert!(pol.grant_class(ApprovalClass::WorkspaceWrite));
    assert!(!pol.grant_class(ApprovalClass::DestructiveOrExternal));
    assert!(pol.is_auto_allowed_for("write_file app.js", ""));
    assert!(pol.is_auto_allowed_for("edit_file styles.css", ""));
    assert!(!pol.is_auto_allowed_for("run_shell: pytest", ""));

    // grant_all_safe_for_run mengizinkan semua kelas aman, TETAPI destruktif/eksternal tetap minta izin!
    pol.grant_all_safe_for_run();
    assert!(pol.is_auto_allowed_for("run_shell: pytest", ""));
    assert!(pol.is_auto_allowed_for("browser_exec", "verify_flow"));
    assert!(!pol.is_auto_allowed_for("run_shell: rm -rf /tmp/x", ""));
    assert!(!pol.is_auto_allowed_for("run_shell: git push --force", ""));

    // Pencabutan izin mengembalikan semua kelas ke Ask + tercatat di audit log
    pol.revoke_run_grants();
    assert!(!pol.is_auto_allowed_for("write_file app.js", ""));
    assert!(pol.grant_audit_log.iter().any(|e| e == "revoke_run_grants"));

    // 4.2: Pagu output awal mengikuti kapasitas model aktif + prompt tidak memaksa pecah mikro 150 baris
    assert_eq!(recommended_initial_max_output_tokens("ds/deepseek-flash", 16_384), 32_768);
    assert_eq!(
        recommended_initial_max_output_tokens("oc/nemotron-3.5-super-vl-free", 16_384),
        32_768
    );
    assert_eq!(recommended_initial_max_output_tokens("ds/deepseek-flash", 8_192), 8_192);

    let sys = build_system_prompt(std::path::Path::new("."), &[]);
    assert!(!sys.contains("≤150 baris/panggilan"));
    assert!(sys.contains("verify_flow"));
    assert!(sys.contains("maks 2 screenshot"));

    // 4.3: Batas keras tinjau visual <= 2 tangkapan layar
    assert_eq!(MAX_VISUAL_REVIEW_SCREENSHOTS, 2);
}
