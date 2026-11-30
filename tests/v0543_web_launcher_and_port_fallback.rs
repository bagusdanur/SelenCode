//! Tes integrasi v0.5.43 — Auto-open browser lintas platform (`selen web`),
//! tampilan URL lokal + LAN, fallback port otomatis (`4320..=4330`), dan pagar token awal.

use selencode::agent::context::{analyze_token_breakdown, build_system_prompt};
use selencode::agent::plan::TurnMode;
use selencode::agent::toolsets::{active_tool_specs, select_initial_toolsets};
use selencode::providers::{Message, Role};
use selencode::tools::default_registry;
use selencode::web::launcher::{
    build_display_urls, candidate_ports, format_startup_banner, resolve_browser_commands,
    LaunchEnvironment, DEFAULT_WEB_PORT, FALLBACK_PORT_SPAN,
};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;

#[test]
fn browser_open_plans_cover_termux_desktop_and_skip_ssh_headless() {
    let url = "http://127.0.0.1:4320";

    // Termux lokal: coba termux-open-url dulu, lalu fallback Android intent `am start`
    let termux = LaunchEnvironment {
        os: "android",
        is_termux: true,
        is_ssh: false,
        has_gui_display: false,
    };
    let plans = resolve_browser_commands(url, &termux);
    assert_eq!(plans.len(), 2);
    assert_eq!(plans[0].program, "termux-open-url");
    assert_eq!(plans[0].args, vec![url.to_string()]);
    assert_eq!(plans[1].program, "am");
    assert!(plans[1].args.contains(&"android.intent.action.VIEW".to_string()));
    assert_eq!(plans[1].args.last().map(String::as_str), Some(url));

    // Windows lokal: `cmd /C start "" <url>`
    let win = LaunchEnvironment {
        os: "windows",
        is_termux: false,
        is_ssh: false,
        has_gui_display: true,
    };
    let win_plans = resolve_browser_commands(url, &win);
    assert_eq!(win_plans.len(), 1);
    assert_eq!(win_plans[0].program, "cmd");
    assert_eq!(
        win_plans[0].args,
        vec![
            "/C".to_string(),
            "start".to_string(),
            String::new(),
            url.to_string()
        ]
    );

    // macOS lokal: `open <url>`
    let mac = LaunchEnvironment {
        os: "macos",
        is_termux: false,
        is_ssh: false,
        has_gui_display: true,
    };
    let mac_plans = resolve_browser_commands(url, &mac);
    assert_eq!(mac_plans.len(), 1);
    assert_eq!(mac_plans[0].program, "open");

    // Linux desktop dengan DISPLAY/WAYLAND: `xdg-open <url>`
    let linux_gui = LaunchEnvironment {
        os: "linux",
        is_termux: false,
        is_ssh: false,
        has_gui_display: true,
    };
    let linux_plans = resolve_browser_commands(url, &linux_gui);
    assert_eq!(linux_plans.len(), 1);
    assert_eq!(linux_plans[0].program, "xdg-open");

    // Linux headless tanpa display -> jangan spawn browser
    let linux_headless = LaunchEnvironment {
        os: "linux",
        is_termux: false,
        is_ssh: false,
        has_gui_display: false,
    };
    assert!(resolve_browser_commands(url, &linux_headless).is_empty());

    // Sesi SSH (walaupun di Termux/Linux/macOS) -> jangan spawn browser
    let ssh_termux = LaunchEnvironment {
        os: "android",
        is_termux: true,
        is_ssh: true,
        has_gui_display: true,
    };
    assert!(resolve_browser_commands(url, &ssh_termux).is_empty());
}

#[test]
fn display_urls_port_candidates_and_banner_are_accurate() {
    // 1. Default port candidates: 4320..=4330 (11 kandidat)
    let auto_ports = candidate_ports(None);
    assert_eq!(auto_ports.first().copied(), Some(DEFAULT_WEB_PORT));
    assert_eq!(
        auto_ports.last().copied(),
        Some(DEFAULT_WEB_PORT + FALLBACK_PORT_SPAN)
    );
    assert_eq!(auto_ports.len(), usize::from(FALLBACK_PORT_SPAN) + 1);

    // 2. Explicit port: ketat hanya 1 port
    assert_eq!(candidate_ports(Some(8080)), vec![8080]);

    // 3. Wildcard bind 0.0.0.0:4321 -> Local tetap 127.0.0.1:4321, Network pakai LAN IP
    let wildcard = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 4321);
    let lan = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 25));
    let urls = build_display_urls(wildcard, Some(lan));
    assert_eq!(urls.local_url, "http://127.0.0.1:4321");
    assert_eq!(urls.network_url.as_deref(), Some("http://192.168.1.25:4321"));

    // 4. Loopback bind -> Network None
    let loopback = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 4320);
    let local_only = build_display_urls(loopback, Some(lan));
    assert_eq!(local_only.local_url, "http://127.0.0.1:4320");
    assert!(local_only.network_url.is_none());

    // 5. Banner berisi info lengkap + catatan fallback port + peringatan wildcard tanpa token
    let banner = format_startup_banner(
        "0.5.43",
        46,
        &urls,
        Path::new("/tmp/proyek"),
        false,
        true,
        Some(4320),
    );
    assert!(banner.contains("v0.5.43"));
    assert!(banner.contains("http://127.0.0.1:4321"));
    assert!(banner.contains("http://192.168.1.25:4321"));
    assert!(banner.contains("--token <rahasia>"));
    assert!(banner.contains("port 4320 sedang dipakai"));
}

#[test]
fn main_agent_lean_prompt_cap_unchanged_v0543() {
    let dir = std::env::temp_dir().join(format!("selen_v0543_{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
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
    assert!(
        bd.total_tokens() < 2_000,
        "Prompt sistem awal wajib tetap ramping (< 2.000 token), terukur {}",
        bd.total_tokens()
    );
    let _ = std::fs::remove_dir_all(&dir);
}
