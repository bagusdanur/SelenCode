//! Tool `update_plan` (Fase 6): agent mencatat daftar langkah pekerjaannya
//! ke state bersama di Ctx dan menampilkan checklist-nya.
//! Hanya tersedia di mode eksekusi — di plan mode rencana masih teks bebas.

use super::{schema, Ctx, Tool};
use crate::providers::ToolSpec;
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde_json::{json, Value};

/// Satu langkah rencana. Status: "pending" | "in_progress" | "done".
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PlanStep {
    pub text: String,
    pub status: String,
}

impl PlanStep {
    pub fn marker(&self) -> &'static str {
        match self.status.as_str() {
            "done" => "[x]",
            "in_progress" => "[>]",
            _ => "[ ]",
        }
    }
}

/// Render checklist teks dari daftar langkah (fungsi murni, mudah dites).
pub fn render_plan(steps: &[PlanStep]) -> String {
    if steps.is_empty() {
        return "Rencana: (kosong)".to_string();
    }
    let mut out = String::from("Rencana:");
    for s in steps {
        out.push_str(&format!("\n{} {}", s.marker(), s.text));
    }
    out
}

/// Parse daftar `PlanStep` dari argumen JSON tool `update_plan` (mendukung alias Hermes `content`
/// untuk `text` dan `completed`/`cancelled` -> `done`, v0.5.59).
pub fn parse_plan_steps_from_value(args: &Value) -> Result<Vec<PlanStep>> {
    let arr = args
        .get("steps")
        .or_else(|| args.get("todos"))
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow!("argumen 'steps' wajib berupa array"))?;
    let mut steps: Vec<PlanStep> = Vec::new();
    for (i, item) in arr.iter().enumerate() {
        let text = item
            .get("text")
            .or_else(|| item.get("content"))
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("steps[{i}].text wajib string non-kosong"))?;
        let raw_status = item
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("pending")
            .trim()
            .to_ascii_lowercase();
        let status = match raw_status.as_str() {
            "pending" => "pending".to_string(),
            "in_progress" => "in_progress".to_string(),
            "done" | "completed" | "cancelled" => "done".to_string(),
            other => {
                return Err(anyhow!(
                    "steps[{i}].status tidak valid: '{other}' (pilihan: pending, in_progress, done)"
                ));
            }
        };
        steps.push(PlanStep { text, status });
    }
    Ok(steps)
}

pub struct UpdatePlan;

#[async_trait]
impl Tool for UpdatePlan {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "update_plan".into(),
            description: "Catat / perbarui daftar langkah pekerjaanmu (checklist). \
Panggil di awal pekerjaan besar dan setiap status langkah berubah. \
steps menggantikan daftar sebelumnya secara penuh."
                .into(),
            parameters: schema(
                json!({"steps": {"type": "array", "items": {
                    "type": "object",
                    "properties": {
                        "text": {"type": "string"},
                        "status": {"type": "string", "enum": ["pending", "in_progress", "done"]}
                    },
                    "required": ["text"]
                }}}),
                &["steps"],
            ),
        }
    }
    async fn run(&self, args: Value, ctx: &Ctx) -> Result<String> {
        let steps = parse_plan_steps_from_value(&args)?;
        let rendered = render_plan(&steps);
        *ctx.plan_state.lock().unwrap() = steps;
        Ok(rendered)
    }
}
