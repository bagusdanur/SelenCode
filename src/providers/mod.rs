pub mod anthropic;
pub mod gemini;
pub mod openai;
pub mod router;

use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;
use tokio::sync::mpsc;

/// Tenggat waktu panggilan HTTP/streaming ke provider (Perbaikan 1 v0.5.10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderTimeouts {
    /// Tenggat sambung TCP/TLS (default: 20s).
    pub connect: Duration,
    /// Tenggat menunggu respons header awal (default: 60s).
    pub response: Duration,
    /// Tenggat ketidakaktifan streaming tanpa potongan data baru (default: 180s, dasar standar 180s).
    pub stream_idle: Duration,
    /// Tenggat keras total satu panggilan ke provider (default: 600s).
    pub total: Duration,
}

impl Default for ProviderTimeouts {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(20),
            response: Duration::from_secs(60),
            stream_idle: Duration::from_secs(180),
            total: Duration::from_secs(600),
        }
    }
}

impl ProviderTimeouts {
    /// Skalasi batas diam streaming berbasis estimasi ukuran konteks permintaan
    /// (desain internal SelenCode).
    ///
    /// - Nilai uji pendek (`stream_idle < 30s`) TIDAK dinaikkan agar tes timeout tetap cepat.
    pub fn effective_stream_idle(&self, est_context_tokens: usize) -> Duration {
        let base_secs = self.stream_idle.as_secs();
        if base_secs < 30 {
            return self.stream_idle;
        }
        let scaled_secs = if est_context_tokens > 100_000 {
            base_secs.max(300)
        } else if est_context_tokens > 50_000 {
            base_secs.max(240)
        } else {
            base_secs
        };
        Duration::from_secs(scaled_secs)
    }

    /// Pastikan tenggat total operasional memberi ruang cukup bagi `effective_stream_idle`
    /// yang sudah diskalakan pada konteks besar, tanpa mengubah tenggat uji pendek (`total < 60s`).
    pub fn effective_total(&self, est_context_tokens: usize) -> Duration {
        let idle = self.effective_stream_idle(est_context_tokens);
        if self.total.as_secs() < 60 {
            return self.total;
        }
        self.total.max(idle + Duration::from_secs(60))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Block {
    Text(String),
    /// Lampiran gambar multimodal (`@screenshot.png` / foto Telegram) untuk model vision.
    Image {
        media_type: String,
        data_base64: String,
    },
    /// Jejak penalaran model thinking (`reasoning_content` DeepSeek/OpenAI-compat & `thought_signature`
    /// Gemini/Anthropic — v0.5.50 pola DeepSeek Harness & Hermes `anthropic_thinking_replay.py`).
    /// Hanya diputar ulang pada giliran aktif saat ada `tool_calls`; otomatis dibuang di giliran lama.
    Reasoning {
        content: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    ToolUse {
        id: String,
        name: String,
        args: Value,
    },
    ToolResult {
        id: String,
        content: String,
        is_error: bool,
    },
}

/// Deteksi tipe MIME gambar dari ekstensi file.
pub fn detect_image_mime(path: &std::path::Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        _ => None,
    }
}

/// Encoder Base64 standar RFC 4648 murni Rust (tanpa dependency eksternal ekstra).
pub fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: Vec<Block>,
}

impl Message {
    pub fn text(role: Role, s: impl Into<String>) -> Self {
        Self {
            role,
            content: vec![Block::Text(s.into())],
        }
    }
    pub fn plain_text(&self) -> String {
        self.content
            .iter()
            .filter_map(|b| match b {
                Block::Text(t) => Some(t.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// JSON Schema objek argumen.
    pub parameters: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub args: Value,
}

/// Pemakaian token 1 panggilan provider (bila provider melaporkannya).
/// Mencakup token cache read/write (Masalah 2 v0.5.19 — pola terstruktur `agent/usage_pricing.py`).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Token input yang dilayani dari prompt cache provider (`cached_tokens` / `cache_read_input_tokens` / `cachedContentTokenCount`).
    #[serde(default)]
    pub cache_read_tokens: u64,
    /// Token input yang ditulis ke prompt cache provider (`cache_creation_input_tokens` / `cache_write_tokens`).
    #[serde(default)]
    pub cache_write_tokens: u64,
}

#[derive(Debug, Clone, Default)]
pub struct AssistantReply {
    pub text: String,
    pub tool_calls: Vec<ToolCall>,
    pub finish_reason: Option<String>,
    /// Usage token panggilan ini (Fase 3); None bila provider tidak melapor.
    pub usage: Option<Usage>,
}

#[derive(Debug, Clone)]
pub enum StreamEvent {
    Token(String),
    /// Potongan penalaran (`reasoning_content` / `thought_signature`) yang dikumpulkan provider
    /// untuk diputar ulang pada rantai tool call di giliran aktif (v0.5.50).
    Reasoning {
        content: String,
        signature: Option<String>,
    },
}

/// Kontrak provider (Blueprint Bagian 5). Semua provider tunduk ke bentuk ini;
/// loop agent tidak pernah tahu provider mana yang dipakai.
#[async_trait]
pub trait Provider: Send + Sync {
    async fn stream_chat(
        &self,
        msgs: &[Message],
        tools: &[ToolSpec],
        tx: mpsc::Sender<StreamEvent>,
    ) -> Result<AssistantReply>;

    fn model_name(&self) -> &str {
        ""
    }

    /// Pagu `max_output_tokens` dasar yang dikonfigurasi pada provider (0 bila tak diketahui).
    fn configured_max_output_tokens(&self) -> u32 {
        0
    }

    /// Varian `stream_chat` dengan override `max_output_tokens` efemeral per panggilan
    /// (adaptasi Hermes `_ephemeral_max_output_tokens` / `boosted_output_cap` untuk pemulihan
    /// `finish_reason == "length"` di giliran yang sama — tidak pernah mengubah config permanen).
    async fn stream_chat_with_max_tokens(
        &self,
        msgs: &[Message],
        tools: &[ToolSpec],
        tx: mpsc::Sender<StreamEvent>,
        _max_output_override: Option<u32>,
    ) -> Result<AssistantReply> {
        self.stream_chat(msgs, tools, tx).await
    }
}

/// Provider placeholder saat user pertama kali menjalankan `selen` tanpa config /
/// tanpa API key agar TUI tetap terbuka bersih dan langsung membuka Wizard `/setup`.
pub struct UnconfiguredProvider {
    pub reason: String,
}

#[async_trait]
impl Provider for UnconfiguredProvider {
    async fn stream_chat(
        &self,
        _msgs: &[Message],
        _tools: &[ToolSpec],
        _tx: mpsc::Sender<StreamEvent>,
    ) -> Result<AssistantReply> {
        anyhow::bail!(
            "Provider AI belum dikonfigurasi ({}). Jalankan `/setup` untuk mengisi API provider & key.",
            self.reason
        )
    }

    fn model_name(&self) -> &str {
        "(belum diatur)"
    }
}
