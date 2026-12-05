//! Mode Web UI native (`selen web` — Tahap W3-B, v0.5.40):
//! Server HTTP/1.1 + SSE murni berbasis Tokio (nol dependensi Node.js maupun crate baru)
//! yang menyatukan seluruh kontrak API Selen Web UI + autentikasi non-localhost + allowlist
//! workspace + PWA siap pasang langsung di dalam binary `selen`.

pub mod auth;
pub mod http;
pub mod launcher;
pub mod login_page;
pub mod server;
pub mod ui_assets;
pub mod uploads;
pub mod workspace;
