use super::cli::Cli;
use super::session::Session;
use anyhow::Result;
use selencode::agent::plan::{approved_plan_prompt, extract_plan, TurnMode};
use selencode::agent::{run_turn, run_turn_mode};
use selencode::repl::{
    help_menu_markup, parse_model_action, parse_slash_command, strip_menu_markup, ModelAction,
    SlashCommand,
};
use selencode::tui::app::{SetupResult, SETUP_PRESETS};
use std::io::Write;
/// Hasil pencegatan perintah garis-miring harness untuk mode sekali jalan (`selen run` / `selen run --plain`).
pub(crate) enum SingleShotSlashOutcome {
    /// Perintah harness sudah dijalankan langsung oleh harness (0 panggilan LLM).
    Handled,
    /// Perintah kustom `.selencode/commands/<nama>.md` diekspansi menjadi prompt LLM.
    ExpandedPrompt(String),
    /// Bukan perintah garis-miring — teruskan sebagai prompt LLM normal.
    NotCommand,
}

/// Jalankan perintah garis-miring harness pada mode `selen run` / `selen run --plain` (`v0.5.83`).
/// Menjamin perintah bawaan (termasuk `/undo`, `/diff`, `/usage`, `/doctor`, dll.) dijalankan
/// oleh harness secara deterministik dan perintah tak dikenal ditolak harness tanpa pernah
/// menyentuh model LLM.
pub(crate) async fn execute_single_shot_slash_command(
    s: &mut Session,
    raw_line: &str,
) -> Result<SingleShotSlashOutcome> {
    let line = raw_line.trim();
    match parse_slash_command(line) {
        SlashCommand::NotCommand => Ok(SingleShotSlashOutcome::NotCommand),
        SlashCommand::Exit => Ok(SingleShotSlashOutcome::Handled),
        SlashCommand::Help => {
            println!("{}", strip_menu_markup(&help_menu_markup()));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Plan => {
            println!("Mode plan sekali jalan: gunakan `selen run --plan \"<prompt>\"`.");
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Stop => {
            println!("Tidak ada task latar belakang yang berjalan pada mode `selen run`.");
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Details => {
            println!("Perintah /details hanya berlaku pada mode TUI.");
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Setup => {
            anyhow::bail!("Wizard /setup bersifat interaktif — jalankan `selen` (tanpa subperintah `run`) untuk membuka /setup.");
        }
        SlashCommand::Model(None) => {
            s.print_models();
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Model(Some(arg)) => {
            let card = if let ModelAction::FetchList(filter) = parse_model_action(&arg) {
                s.fetch_remote_models_menu(filter.as_deref()).await?
            } else {
                s.apply_model_arg(&arg)?
            };
            println!("{}", strip_menu_markup(&card));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Models(filter) => {
            let card = s.fetch_remote_models_menu(filter.as_deref()).await?;
            println!("{}", strip_menu_markup(&card));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Provider(arg) => {
            let card = s.handle_provider(arg.as_deref())?;
            println!("{}", strip_menu_markup(&card));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Telegram(arg) => {
            let card = s.handle_telegram(arg.as_deref()).await?;
            println!("{}", strip_menu_markup(&card));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::InlineShell(cmd) => {
            let card = s.handle_inline_shell(&cmd).await?;
            println!("{}", strip_menu_markup(&card));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Undo => {
            let card = s.handle_undo()?;
            println!("{}", strip_menu_markup(&card));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Diff(arg) => {
            let card = s.handle_diff(arg.as_deref())?;
            println!("{}", strip_menu_markup(&card));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Todo => {
            println!("{}", strip_menu_markup(&s.handle_todo()));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Redo => {
            let card = s.handle_redo()?;
            println!("{}", strip_menu_markup(&card));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Checkpoint(arg) => {
            let card = s.handle_checkpoint(arg.as_deref())?;
            println!("{}", strip_menu_markup(&card));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Rollback(arg) => {
            let card = s.handle_rollback(arg.as_deref())?;
            println!("{}", strip_menu_markup(&card));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Worktree(arg) => {
            let card = s.handle_worktree(arg.as_deref()).await?;
            println!("{}", strip_menu_markup(&card));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Mcp => {
            println!("{}", strip_menu_markup(&s.handle_mcp_status()));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Doctor => {
            println!("{}", strip_menu_markup(&s.handle_doctor()));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Verify(arg) => {
            let card = s.handle_verify(arg.as_deref()).await?;
            println!("{}", strip_menu_markup(&card));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Index(arg) => {
            let card = s.handle_index(arg.as_deref())?;
            println!("{}", strip_menu_markup(&card));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Jobs(arg) => {
            let card = s.handle_jobs(arg.as_deref())?;
            println!("{}", strip_menu_markup(&card));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Route(arg) => {
            let card = s.handle_route(arg.as_deref())?;
            println!("{}", strip_menu_markup(&card));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Lsp(arg) => {
            let card = s.handle_lsp(arg.as_deref()).await?;
            println!("{}", strip_menu_markup(&card));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Task(arg) => {
            let (card, resume_prompt) = s.handle_task(arg.as_deref())?;
            println!("{}", strip_menu_markup(&card));
            if let Some(prompt) = resume_prompt {
                return Ok(SingleShotSlashOutcome::ExpandedPrompt(prompt));
            }
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Memory(arg) => {
            let card = s.handle_memory(arg.as_deref())?;
            println!("{}", strip_menu_markup(&card));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Skills(arg) => {
            let card = s.handle_skills(arg.as_deref()).await?;
            println!("{}", strip_menu_markup(&card));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Review(arg) => {
            let card = s.handle_review(arg.as_deref())?;
            println!("{}", strip_menu_markup(&card));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Cron(arg) => {
            let card = s.handle_cron(arg.as_deref(), None)?;
            println!("{}", strip_menu_markup(&card));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Watch(arg) => {
            let card = s.handle_watch(arg.as_deref(), None)?;
            println!("{}", strip_menu_markup(&card));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Usage => {
            let card = s.handle_usage()?;
            println!("{}", strip_menu_markup(&card));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Search(arg) => {
            let card = s.handle_search(arg.as_deref())?;
            println!("{}", strip_menu_markup(&card));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Skill(arg) => {
            let card = s.handle_use_skill(arg.as_deref())?;
            println!("{}", strip_menu_markup(&card));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Learn(arg) => {
            let card = s.handle_learn_skill(arg.as_deref())?;
            println!("{}", strip_menu_markup(&card));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Init => {
            let card = s.handle_init()?;
            println!("{}", strip_menu_markup(&card));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Export(arg) => {
            let card = s.handle_export(arg.as_deref())?;
            println!("{}", strip_menu_markup(&card));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Approve(arg) => {
            let card = s.handle_approve(arg.as_deref())?;
            println!("{}", strip_menu_markup(&card));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Sandbox(arg) => {
            let card = s.handle_sandbox(arg.as_deref())?;
            println!("{}", strip_menu_markup(&card));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Cd(arg) => {
            let card = s.handle_cd(arg.as_deref())?;
            println!("{}", strip_menu_markup(&card));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Workspace(arg) => {
            let card = s.handle_workspace(arg.as_deref())?;
            println!("{}", strip_menu_markup(&card));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Env(arg) => {
            let card = s.handle_env(arg.as_deref())?;
            println!("{}", strip_menu_markup(&card));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Think(arg) => {
            let card = s.handle_think(arg.as_deref())?;
            println!("{}", strip_menu_markup(&card));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Rewind(arg) => {
            let card = s.handle_rewind(arg.as_deref())?;
            println!("{}", strip_menu_markup(&card));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Fork(arg) => {
            let card = s.handle_fork(arg.as_deref())?;
            println!("{}", strip_menu_markup(&card));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::New => {
            let sid = s.reset_session()?;
            let cwd_str = s.ctx.cwd.to_string_lossy().to_string();
            let _ = s.store.set_cli_last_session(
                &cwd_str,
                selencode::store::Store::SESSION_POINTER_NEW,
            );
            println!("{}", strip_menu_markup(&s.new_session_card(&sid)));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Compact => {
            println!("{}", strip_menu_markup(&s.compact_now_smart().await));
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Sessions => {
            s.print_sessions()?;
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Resume(arg) => {
            match s.handle_resume(arg.as_deref())? {
                super::commands::ResumeOutcome::Menu(card) => {
                    println!("{}", strip_menu_markup(&card));
                }
                super::commands::ResumeOutcome::Switched(data) => {
                    let cwd_str = s.ctx.cwd.to_string_lossy().to_string();
                    let _ = s.store.set_cli_last_session(&cwd_str, &data.session_id);
                    println!(
                        "Melanjutkan sesi: \"{}\" ({}) — {} pesan dimuat.",
                        data.title,
                        data.session_id.chars().take(10).collect::<String>(),
                        data.total_messages
                    );
                }
            }
            Ok(SingleShotSlashOutcome::Handled)
        }
        SlashCommand::Unknown(name) => {
            if let Some(exp) =
                selencode::custom_commands::expand_custom_command(&s.ctx.cwd, line)
            {
                println!("[perintah kustom /{} ({})]", exp.name, exp.scope);
                Ok(SingleShotSlashOutcome::ExpandedPrompt(exp.prompt))
            } else {
                anyhow::bail!(
                    "Perintah '/{name}' tidak dikenal oleh harness (tidak diteruskan ke model). Ketik `selen run \"/help\"` untuk daftar perintah bawaan."
                )
            }
        }
    }
}

fn run_plain_setup_wizard(s: &mut Session) -> Result<()> {
    let stdin = std::io::stdin();
    let prompt_line = |label: &str, default_val: &str| -> Result<String> {
        if default_val.is_empty() {
            print!("{label}: ");
        } else {
            print!("{label} [{default_val}]: ");
        }
        std::io::stdout().flush()?;
        let mut buf = String::new();
        stdin.read_line(&mut buf)?;
        let v = buf.trim();
        Ok(if v.is_empty() {
            default_val.to_string()
        } else {
            v.to_string()
        })
    };

    println!("\n=== ☾ Setup Provider SelenCode ===");
    for (i, p) in SETUP_PRESETS.iter().enumerate() {
        println!("  {}. {} — {}", i + 1, p.label, p.desc);
    }
    let pick_str = prompt_line("Pilih jenis API (1-8)", "1")?;
    let idx = pick_str
        .parse::<usize>()
        .ok()
        .filter(|&n| n >= 1 && n <= SETUP_PRESETS.len())
        .map(|n| n - 1)
        .unwrap_or(0);
    let preset = SETUP_PRESETS[idx];

    let name = prompt_line("Nama provider", preset.default_name)?;
    let base_url = if preset.kind == "openai" {
        let u = prompt_line("Base URL (https://.../v1)", preset.default_url)?;
        if u.trim().is_empty() {
            anyhow::bail!("Base URL wajib diisi untuk OpenAI-compatible");
        }
        Some(u)
    } else {
        None
    };
    let key_default = if preset.needs_key { "" } else { "ollama" };
    let api_key_or_env = prompt_line("API Key (atau nama ENV var)", key_default)?;
    if preset.needs_key && api_key_or_env.trim().is_empty() {
        anyhow::bail!("API key wajib diisi");
    }
    let model = prompt_line("ID Model utama", preset.default_model)?;
    if model.trim().is_empty() {
        anyhow::bail!("ID Model wajib diisi");
    }
    let card = s.apply_setup_result(SetupResult {
        name,
        kind: preset.kind.to_string(),
        base_url,
        api_key_or_env,
        model,
    })?;
    println!("{}", strip_menu_markup(&card));
    Ok(())
}

pub(crate) async fn interactive_plain(
    cli: Cli,
    resume: bool,
    explicit_resume: bool,
    resume_target: Option<String>,
) -> Result<()> {
    let mut s = Session::build_with_target(
        cli.provider.as_deref(),
        cli.yes,
        resume,
        explicit_resume,
        resume_target.as_deref(),
        None,
        None,
        true,
    )
    .await?;
    let init_cwd_str = s.ctx.cwd.to_string_lossy().to_string();
    if !resume {
        let _ = s
            .store
            .set_cli_last_session(&init_cwd_str, selencode::store::Store::SESSION_POINTER_NEW);
    } else if s.resumed_note.is_some() {
        let _ = s.store.set_cli_last_session(&init_cwd_str, &s.session_id);
    }
    // Perbaikan 2 (v0.5.9): jalankan 1 putaran polling pantauan aktif milik folder ini +
    // laporkan perubahan/selesai/gagal persis satu kali (0 token LLM; diam bila tak ada perubahan).
    for rep in s.poll_cli_watches_on_open().await {
        println!("{rep}");
    }
    // Mode CLI polos interaktif (TTY): `ask_user` membaca pilihan bernomor/teks bebas dari stdin;
    // bila dijalankan lewat pipe (non-TTY), tetap non-interaktif agar tidak menggantung.
    if std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        s.ctx.asker = std::sync::Arc::new(selencode::tools::ask::UserAsker::stdin());
    }
    if s.needs_setup {
        println!(
            "☾ Provider belum siap ({}). Mulai setup interaktif…",
            s.setup_reason.as_deref().unwrap_or("belum dikonfigurasi")
        );
        if let Err(e) = run_plain_setup_wizard(&mut s) {
            eprintln!("[setup] {e} — kamu bisa ulangi kapan saja lewat `/setup`.");
        }
    }
    if let Some(note) = &s.resumed_note {
        println!("{note}");
    }
    for notice in &s.cfg.startup_notices {
        println!("[selen] {notice}");
    }
    // Auto-probe latar context window model (non-blocking, simpan ke SQLite untuk giliran & restart berikutnya).
    if let Some((kind, base_url, api_key, st)) = s.background_context_probe_params() {
        tokio::spawn(async move {
            let res = tokio::time::timeout(std::time::Duration::from_secs(8), async move {
                match kind.as_str() {
                    "openai" => {
                        let u = base_url.as_deref()?;
                        selencode::providers::openai::fetch_models_with_context(u, &api_key)
                            .await
                            .ok()
                    }
                    "gemini" => {
                        let u = base_url
                            .as_deref()
                            .unwrap_or(selencode::providers::gemini::DEFAULT_BASE_URL);
                        selencode::providers::gemini::fetch_models_with_context(u, &api_key)
                            .await
                            .ok()
                    }
                    "anthropic" => {
                        let u = base_url
                            .as_deref()
                            .unwrap_or(selencode::providers::anthropic::DEFAULT_BASE_URL);
                        selencode::providers::anthropic::fetch_models_with_context(u, &api_key)
                            .await
                            .ok()
                    }
                    _ => None,
                }
            })
            .await;
            if let Ok(Some(items)) = res {
                let discovered: Vec<(String, usize)> = items
                    .into_iter()
                    .filter_map(|(id, lim)| lim.map(|n| (id, n)))
                    .collect();
                if !discovered.is_empty() {
                    let _ = st.upsert_model_context_cache(&discovered);
                }
            }
        });
    }
    println!(
        "{}",
        selencode::tui::moonlit::plain_banner_with_context(
            &s.provider_name,
            &s.pcfg.model,
            s.ctx.context_limit_tokens,
        )
    );
    // Tampilkan laporan Background Self-Improvement Review tertunda dari sesi sebelumnya (v0.5.1).
    let cwd_str_init = s.ctx.cwd.to_string_lossy().to_string();
    if let Ok(pending_reports) = s.store.take_undelivered_review_reports(&cwd_str_init) {
        for rep in pending_reports {
            println!("{rep}");
        }
    }
    let mut plan_next = cli.plan;
    if plan_next {
        println!("Mode plan aktif untuk giliran pertama (--plan).");
    }
    // Penjaga anti-tembak ganda (Masalah 1 v0.5.25): lacak task review latar terakhir agar penutupan
    // REPL (`/exit` / EOF / `/new`) menunggu task yang sudah berjalan alih-alih memicu review ke-2.
    let mut pending_bg_review: Option<tokio::task::JoinHandle<()>> = None;
    let stdin = std::io::stdin();
    loop {
        print!("\n> ");
        std::io::stdout().flush()?;
        let mut line = String::new();
        if stdin.read_line(&mut line)? == 0 {
            break; // EOF
        }
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match parse_slash_command(line) {
            SlashCommand::Exit => break,
            SlashCommand::Model(None) => s.print_models(),
            SlashCommand::Model(Some(arg)) => {
                if let ModelAction::FetchList(filter) = parse_model_action(&arg) {
                    match s.fetch_remote_models_menu(filter.as_deref()).await {
                        Ok(card) => println!("{}", strip_menu_markup(&card)),
                        Err(e) => eprintln!("[error] {e}"),
                    }
                } else {
                    match s.apply_model_arg(&arg) {
                        Ok(card) => println!("{}", strip_menu_markup(&card)),
                        Err(e) => eprintln!("[error] {e}"),
                    }
                }
            }
            SlashCommand::Models(filter) => {
                match s.fetch_remote_models_menu(filter.as_deref()).await {
                    Ok(card) => println!("{}", strip_menu_markup(&card)),
                    Err(e) => eprintln!("[error] {e}"),
                }
            }
            SlashCommand::Provider(arg) => match s.handle_provider(arg.as_deref()) {
                Ok(card) => println!("{}", strip_menu_markup(&card)),
                Err(e) => eprintln!("[error] {e}"),
            },
            SlashCommand::Setup => {
                if let Err(e) = run_plain_setup_wizard(&mut s) {
                    eprintln!("[error] {e}");
                }
            }
            SlashCommand::Telegram(arg) => match s.handle_telegram(arg.as_deref()).await {
                Ok(card) => println!("{}", strip_menu_markup(&card)),
                Err(e) => eprintln!("[error] {e}"),
            },
            SlashCommand::InlineShell(cmd) => match s.handle_inline_shell(&cmd).await {
                Ok(card) => println!("{}", strip_menu_markup(&card)),
                Err(e) => eprintln!("[error] {e}"),
            },
            SlashCommand::Undo => match s.handle_undo() {
                Ok(card) => println!("{}", strip_menu_markup(&card)),
                Err(e) => eprintln!("[error] {e}"),
            },
            SlashCommand::Diff(arg) => match s.handle_diff(arg.as_deref()) {
                Ok(card) => println!("{}", strip_menu_markup(&card)),
                Err(e) => eprintln!("[error] {e}"),
            },
            SlashCommand::Todo => {
                println!("{}", strip_menu_markup(&s.handle_todo()));
            }
            SlashCommand::Redo => match s.handle_redo() {
                Ok(card) => println!("{}", strip_menu_markup(&card)),
                Err(e) => eprintln!("[error] {e}"),
            },
            SlashCommand::Checkpoint(arg) => match s.handle_checkpoint(arg.as_deref()) {
                Ok(card) => println!("{}", strip_menu_markup(&card)),
                Err(e) => eprintln!("[error] {e}"),
            },
            SlashCommand::Rollback(arg) => match s.handle_rollback(arg.as_deref()) {
                Ok(card) => println!("{}", strip_menu_markup(&card)),
                Err(e) => eprintln!("[error] {e}"),
            },
            SlashCommand::Worktree(arg) => match s.handle_worktree(arg.as_deref()).await {
                Ok(card) => println!("{}", strip_menu_markup(&card)),
                Err(e) => eprintln!("[error] {e}"),
            },
            SlashCommand::Mcp => {
                println!("{}", strip_menu_markup(&s.handle_mcp_status()));
            }
            SlashCommand::Doctor => {
                println!("{}", strip_menu_markup(&s.handle_doctor()));
            }
            SlashCommand::Verify(arg) => match s.handle_verify(arg.as_deref()).await {
                Ok(card) => println!("{}", strip_menu_markup(&card)),
                Err(e) => eprintln!("[error] {e}"),
            },
            SlashCommand::Index(arg) => match s.handle_index(arg.as_deref()) {
                Ok(card) => println!("{}", strip_menu_markup(&card)),
                Err(e) => eprintln!("[error] {e}"),
            },
            SlashCommand::Jobs(arg) => match s.handle_jobs(arg.as_deref()) {
                Ok(card) => println!("{}", strip_menu_markup(&card)),
                Err(e) => eprintln!("[error] {e}"),
            },
            SlashCommand::Route(arg) => match s.handle_route(arg.as_deref()) {
                Ok(card) => println!("{}", strip_menu_markup(&card)),
                Err(e) => eprintln!("[error] {e}"),
            },
            SlashCommand::Lsp(arg) => match s.handle_lsp(arg.as_deref()).await {
                Ok(card) => println!("{}", strip_menu_markup(&card)),
                Err(e) => eprintln!("[error] {e}"),
            },
            SlashCommand::Task(arg) => match s.handle_task(arg.as_deref()) {
                Ok((card, resume_prompt)) => {
                    println!("{}", strip_menu_markup(&card));
                    if let Some(prompt) = resume_prompt {
                        let cwd_str = s.ctx.cwd.to_string_lossy().to_string();
                        let _ = s.store.set_cli_last_session(&cwd_str, &s.session_id);
                        match run_turn(
                            s.provider.clone(),
                            &s.registry,
                            &s.ctx,
                            &mut s.messages,
                            &prompt,
                            0,
                        )
                        .await
                        {
                            Ok(_) => println!("[{}]", s.usage_line()),
                            Err(e) => eprintln!("[error] {e}"),
                        }
                    }
                }
                Err(e) => eprintln!("[error] {e}"),
            },
            SlashCommand::Memory(arg) => match s.handle_memory(arg.as_deref()) {
                Ok(card) => println!("{}", strip_menu_markup(&card)),
                Err(e) => eprintln!("[error] {e}"),
            },
            SlashCommand::Skills(arg) => match s.handle_skills(arg.as_deref()).await {
                Ok(card) => println!("{}", strip_menu_markup(&card)),
                Err(e) => eprintln!("[error] {e}"),
            },
            SlashCommand::Review(arg) => match s.handle_review(arg.as_deref()) {
                Ok(card) => println!("{}", strip_menu_markup(&card)),
                Err(e) => eprintln!("[error] {e}"),
            },
            SlashCommand::Cron(arg) => match s.handle_cron(arg.as_deref(), None) {
                Ok(card) => println!("{}", strip_menu_markup(&card)),
                Err(e) => eprintln!("[error] {e}"),
            },
            SlashCommand::Watch(arg) => match s.handle_watch(arg.as_deref(), None) {
                Ok(card) => println!("{}", strip_menu_markup(&card)),
                Err(e) => eprintln!("[error] {e}"),
            },
            SlashCommand::Usage => match s.handle_usage() {
                Ok(card) => println!("{}", strip_menu_markup(&card)),
                Err(e) => eprintln!("[error] {e}"),
            },
            SlashCommand::Search(arg) => match s.handle_search(arg.as_deref()) {
                Ok(card) => println!("{}", strip_menu_markup(&card)),
                Err(e) => eprintln!("[error] {e}"),
            },
            SlashCommand::Skill(arg) => match s.handle_use_skill(arg.as_deref()) {
                Ok(card) => println!("{}", strip_menu_markup(&card)),
                Err(e) => eprintln!("[error] {e}"),
            },
            SlashCommand::Learn(arg) => match s.handle_learn_skill(arg.as_deref()) {
                Ok(card) => println!("{}", strip_menu_markup(&card)),
                Err(e) => eprintln!("[error] {e}"),
            },
            SlashCommand::Init => match s.handle_init() {
                Ok(card) => println!("{}", strip_menu_markup(&card)),
                Err(e) => eprintln!("[error] {e}"),
            },
            SlashCommand::Export(arg) => match s.handle_export(arg.as_deref()) {
                Ok(card) => println!("{}", strip_menu_markup(&card)),
                Err(e) => eprintln!("[error] {e}"),
            },
            SlashCommand::Approve(arg) => match s.handle_approve(arg.as_deref()) {
                Ok(card) => println!("{}", strip_menu_markup(&card)),
                Err(e) => eprintln!("[error] {e}"),
            },
            SlashCommand::Sandbox(arg) => match s.handle_sandbox(arg.as_deref()) {
                Ok(card) => println!("{}", strip_menu_markup(&card)),
                Err(e) => eprintln!("[error] {e}"),
            },
            SlashCommand::Cd(arg) => match s.handle_cd(arg.as_deref()) {
                Ok(card) => println!("{}", strip_menu_markup(&card)),
                Err(e) => eprintln!("[error] {e}"),
            },
            SlashCommand::Workspace(arg) => match s.handle_workspace(arg.as_deref()) {
                Ok(card) => println!("{}", strip_menu_markup(&card)),
                Err(e) => eprintln!("[error] {e}"),
            },
            SlashCommand::Env(arg) => match s.handle_env(arg.as_deref()) {
                Ok(card) => println!("{}", strip_menu_markup(&card)),
                Err(e) => eprintln!("[error] {e}"),
            },
            SlashCommand::Think(arg) => match s.handle_think(arg.as_deref()) {
                Ok(card) => println!("{}", strip_menu_markup(&card)),
                Err(e) => eprintln!("[error] {e}"),
            },
            SlashCommand::Rewind(arg) => match s.handle_rewind(arg.as_deref()) {
                Ok(card) => println!("{}", strip_menu_markup(&card)),
                Err(e) => eprintln!("[error] {e}"),
            },
            SlashCommand::Fork(arg) => match s.handle_fork(arg.as_deref()) {
                Ok(card) => println!("{}", strip_menu_markup(&card)),
                Err(e) => eprintln!("[error] {e}"),
            },
            SlashCommand::Details => {
                println!("Perintah /details hanya berlaku pada mode TUI.");
            }
            SlashCommand::New => {
                if let Some(h) = pending_bg_review.take() {
                    let _ = tokio::time::timeout(std::time::Duration::from_secs(60), h).await;
                }
                if let Some(job) = s.prepare_bg_review_job(true) {
                    let store_bg = s.store.clone();
                    tokio::spawn(async move {
                        if let Ok(Ok(Some(outcome))) = tokio::time::timeout(
                            std::time::Duration::from_secs(60),
                            job.run(false),
                        )
                        .await
                        {
                            if let Some(msg) = outcome.report_message {
                                eprintln!("\n{msg}");
                                if let Some(rid) = outcome.run_id {
                                    let _ = store_bg.mark_review_run_delivered(rid);
                                }
                            }
                        }
                    });
                }
                match s.reset_session() {
                    Ok(sid) => {
                        let cwd_str = s.ctx.cwd.to_string_lossy().to_string();
                        let _ = s.store.set_cli_last_session(
                            &cwd_str,
                            selencode::store::Store::SESSION_POINTER_NEW,
                        );
                        println!("{}", strip_menu_markup(&s.new_session_card(&sid)));
                    }
                    Err(e) => eprintln!("[error] {e}"),
                }
            }
            SlashCommand::Compact => {
                println!("{}", strip_menu_markup(&s.compact_now_smart().await));
            }
            SlashCommand::Stop => {
                plan_next = false;
                println!("Tidak ada task latar belakang yang berjalan (mode polos sinkron).");
            }
            SlashCommand::Sessions => {
                if let Err(e) = s.print_sessions() {
                    eprintln!("[error] {e}");
                }
            }
            SlashCommand::Resume(arg) => match s.handle_resume(arg.as_deref()) {
                Ok(super::commands::ResumeOutcome::Menu(card)) => {
                    println!("{}", strip_menu_markup(&card));
                }
                Ok(super::commands::ResumeOutcome::Switched(data)) => {
                    let cwd_str = s.ctx.cwd.to_string_lossy().to_string();
                    let _ = s.store.set_cli_last_session(&cwd_str, &data.session_id);
                    println!(
                        "Melanjutkan sesi: \"{}\" ({}) — {} pesan dimuat.",
                        data.title,
                        data.session_id.chars().take(10).collect::<String>(),
                        data.total_messages
                    );
                    for (role, text) in data.preview_lines {
                        let prefix = if role == "user" { ">" } else { "☾" };
                        println!("  {prefix} {text}");
                    }
                }
                Err(e) => eprintln!("[error] {e}"),
            },
            SlashCommand::Plan => {
                plan_next = true;
                println!("Mode plan aktif untuk giliran berikutnya (baca-saja, diakhiri rencana).");
            }
            SlashCommand::Help => {
                println!("{}", strip_menu_markup(&help_menu_markup()));
            }
            SlashCommand::Unknown(name) => {
                if let Some(exp) =
                    selencode::custom_commands::expand_custom_command(&s.ctx.cwd, line)
                {
                    println!("[perintah kustom /{} ({})]", exp.name, exp.scope);
                    let cwd_str = s.ctx.cwd.to_string_lossy().to_string();
                    let _ = s.store.set_cli_last_session(&cwd_str, &s.session_id);
                    if plan_next {
                        plan_next = false;
                        match run_turn_mode(
                            s.provider.clone(),
                            &s.registry,
                            &s.ctx,
                            &mut s.messages,
                            &exp.prompt,
                            0,
                            TurnMode::Plan,
                        )
                        .await
                        {
                            Ok(text) => {
                                println!("[{}]", s.usage_line());
                                if let Some(plan) = extract_plan(&text) {
                                    print!("\nJalankan rencana ini? [y/N] ");
                                    std::io::stdout().flush()?;
                                    let mut ans = String::new();
                                    let _ = stdin.read_line(&mut ans);
                                    if matches!(ans.trim().to_lowercase().as_str(), "y" | "yes") {
                                        let exec_prompt = approved_plan_prompt(&plan);
                                        if let Err(e) = run_turn(
                                            s.provider.clone(),
                                            &s.registry,
                                            &s.ctx,
                                            &mut s.messages,
                                            &exec_prompt,
                                            0,
                                        )
                                        .await
                                        {
                                            eprintln!("Error: {e}");
                                        }
                                    }
                                }
                            }
                            Err(e) => eprintln!("Error: {e}"),
                        }
                    } else if let Err(e) = run_turn(
                        s.provider.clone(),
                        &s.registry,
                        &s.ctx,
                        &mut s.messages,
                        &exp.prompt,
                        0,
                    )
                    .await
                    {
                        eprintln!("Error: {e}");
                    } else {
                        println!("[{}]", s.usage_line());
                    }
                } else {
                    eprintln!(
                        "Perintah /{name} tidak dikenal. Ketik /help untuk daftar semua perintah."
                    );
                }
            }
            SlashCommand::NotCommand => {
                let cwd_str = s.ctx.cwd.to_string_lossy().to_string();
                let _ = s.store.set_cli_last_session(&cwd_str, &s.session_id);
                if plan_next {
                    plan_next = false;
                    match run_turn_mode(
                        s.provider.clone(),
                        &s.registry,
                        &s.ctx,
                        &mut s.messages,
                        line,
                        0,
                        TurnMode::Plan,
                    )
                    .await
                    {
                        Ok(text) => {
                            println!("[{}]", s.usage_line());
                            match extract_plan(&text) {
                                Some(plan) => {
                                    print!("\nJalankan rencana ini? [y/N] ");
                                    std::io::stdout().flush()?;
                                    let mut ans = String::new();
                                    let _ = stdin.read_line(&mut ans);
                                    if matches!(ans.trim().to_lowercase().as_str(), "y" | "yes") {
                                        let exec_prompt = approved_plan_prompt(&plan);
                                        match run_turn(
                                            s.provider.clone(),
                                            &s.registry,
                                            &s.ctx,
                                            &mut s.messages,
                                            &exec_prompt,
                                            0,
                                        )
                                        .await
                                        {
                                            Ok(_) => println!("[{}]", s.usage_line()),
                                            Err(e) => eprintln!("[error] {e}"),
                                        }
                                    } else {
                                        println!("Rencana dibuang.");
                                    }
                                }
                                None => println!("(giliran plan selesai tanpa teks rencana)"),
                            }
                        }
                        Err(e) => eprintln!("[error] {e}"),
                    }
                    continue;
                }
                match run_turn(
                    s.provider.clone(),
                    &s.registry,
                    &s.ctx,
                    &mut s.messages,
                    line,
                    0,
                )
                .await
                {
                    Ok(_) => {
                        println!("[{}]", s.usage_line());
                        s.turns_since_review += 1;
                        if let Some(job) = s.prepare_bg_review_job(false) {
                            let store_bg = s.store.clone();
                            pending_bg_review = Some(tokio::spawn(async move {
                                if let Ok(Ok(Some(outcome))) = tokio::time::timeout(
                                    std::time::Duration::from_secs(60),
                                    job.run(false),
                                )
                                .await
                                {
                                    if let Some(msg) = outcome.report_message {
                                        eprintln!("\n{msg}");
                                        if let Some(rid) = outcome.run_id {
                                            let _ = store_bg.mark_review_run_delivered(rid);
                                        }
                                    }
                                }
                            }));
                        }
                    }
                    Err(e) => eprintln!("[error] {e}"),
                }
            }
        }
    }
    // Akhir sesi REPL polos (`/exit` atau EOF): jalankan 1 putaran polling watch bila ada pantauan aktif,
    // tunggu task review latar yang sudah berjalan (anti-tembak ganda), lalu jalankan 1x review penutup
    // hanya bila snapshot sesi belum tercakup.
    for rep in s.poll_cli_watches_on_close(true).await {
        println!("{rep}");
    }
    if let Some(h) = pending_bg_review.take() {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(60), h).await;
    }
    if let Some(job) = s.prepare_bg_review_job(true) {
        if let Ok(Ok(Some(outcome))) =
            tokio::time::timeout(std::time::Duration::from_secs(60), job.run(false)).await
        {
            if let Some(msg) = outcome.report_message {
                println!("\n{msg}");
                if let Some(rid) = outcome.run_id {
                    let _ = s.store.mark_review_run_delivered(rid);
                }
            }
        }
    }
    if let Ok(rows) = s.store.usage_by_model(&s.session_id) {
        let total_calls: usize = rows.iter().map(|r| r.calls).sum();
        if total_calls > 0 {
            println!("[Ringkasan penutup — {}]", s.usage_line());
        }
    }
    Ok(())
}
