//! Benchmark suites: cold/warm throughput, context-ceiling probes, and
//! Jinja coding acceptance gates (tool-calling JSON, unified diff, summary).

use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::client::{ChatOptions, ChatOutcome, OpenAiClient};
use crate::corpus;
use crate::telemetry::{TelemetryPoller, TelemetrySummary};

#[derive(Debug, Clone)]
pub struct EndpointBenchConfig {
    pub url: String,
    pub model: String,
    pub prompt_tokens: usize,
    pub max_tokens: u32,
    pub corpus_file: Option<PathBuf>,
    pub seed: u64,
    pub context_probes: Vec<usize>,
    pub run_gates: bool,
    pub reasoning_effort: Option<String>,
    pub pci_filter: Option<String>,
    pub pid: Option<u32>,
    pub timeout_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThroughputRun {
    pub ok: bool,
    pub status: u16,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cache_tokens: u64,
    pub wall_ttft_ms: f64,
    pub wall_total_ms: f64,
    pub prompt_tps: f64,
    pub decode_tps: f64,
    pub error: Option<String>,
}

impl From<&ChatOutcome> for ThroughputRun {
    fn from(o: &ChatOutcome) -> Self {
        Self {
            ok: o.ok,
            status: o.status,
            prompt_tokens: o.prompt_tokens,
            completion_tokens: o.completion_tokens,
            cache_tokens: o.cache_tokens,
            wall_ttft_ms: o.wall_ttft_ms,
            wall_total_ms: o.wall_total_ms,
            prompt_tps: o.prompt_tps,
            decode_tps: o.decode_tps,
            error: o.error_body.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextProbeResult {
    pub target_tokens: usize,
    pub ok: bool,
    pub status: u16,
    pub prompt_tokens: u64,
    pub wall_ttft_ms: f64,
    pub prompt_tps: f64,
    pub decode_tps: f64,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GateResult {
    pub name: String,
    pub passed: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EndpointBenchReport {
    pub url: String,
    pub model: String,
    pub cold: ThroughputRun,
    pub warm: ThroughputRun,
    pub context_probes: Vec<ContextProbeResult>,
    pub gates: Vec<GateResult>,
    pub telemetry: TelemetrySummary,
    pub all_passed: bool,
}

pub async fn run_endpoint_bench(cfg: &EndpointBenchConfig) -> Result<EndpointBenchReport> {
    let client = OpenAiClient::new(&cfg.url, Duration::from_secs(cfg.timeout_secs))?;
    let poller =
        TelemetryPoller::start(cfg.pci_filter.clone(), cfg.pid, Duration::from_millis(500));

    let code = corpus::load_or_generate(cfg.corpus_file.as_deref(), cfg.prompt_tokens, cfg.seed)?;
    let bench_prompt = format!(
        "Analyze the following repository snapshot and summarize the 3 most critical admission invariants in concise bullets.\n\n```rust\n{code}\n```"
    );

    let cold_out = client
        .chat(ChatOptions {
            model: &cfg.model,
            prompt: &bench_prompt,
            system: Some("You are a concise Rust systems engineer."),
            max_tokens: cfg.max_tokens,
            temperature: 0.0,
            stream: true,
            tools: None,
            tool_choice: None,
            reasoning_effort: cfg.reasoning_effort.as_deref(),
        })
        .await?;

    let warm_out = client
        .chat(ChatOptions {
            model: &cfg.model,
            prompt: &bench_prompt,
            system: Some("You are a concise Rust systems engineer."),
            max_tokens: cfg.max_tokens,
            temperature: 0.0,
            stream: true,
            tools: None,
            tool_choice: None,
            reasoning_effort: cfg.reasoning_effort.as_deref(),
        })
        .await?;

    let mut context_probes = Vec::new();
    for &target_tokens in &cfg.context_probes {
        let big = corpus::generate_code_corpus(
            target_tokens,
            cfg.seed.wrapping_add(target_tokens as u64),
        );
        let prompt = format!(
            "Count the approximate number of ShardPolicy structs in the snippet below and reply in one sentence.\n\n```rust\n{big}\n```"
        );
        let out = client
            .chat(ChatOptions {
                model: &cfg.model,
                prompt: &prompt,
                system: Some("Reply concisely in one sentence."),
                max_tokens: 64,
                temperature: 0.0,
                stream: true,
                tools: None,
                tool_choice: None,
                reasoning_effort: cfg.reasoning_effort.as_deref(),
            })
            .await?;
        context_probes.push(ContextProbeResult {
            target_tokens,
            ok: out.ok,
            status: out.status,
            prompt_tokens: out.prompt_tokens,
            wall_ttft_ms: out.wall_ttft_ms,
            prompt_tps: out.prompt_tps,
            decode_tps: out.decode_tps,
            error: out.error_body,
        });
    }

    let mut gates = Vec::new();
    if cfg.run_gates {
        gates.push(run_tool_call_gate(&client, &cfg.model, cfg.reasoning_effort.as_deref()).await?);
        gates.push(
            run_unified_diff_gate(&client, &cfg.model, cfg.reasoning_effort.as_deref()).await?,
        );
        gates.push(run_summary_gate(&client, &cfg.model, cfg.reasoning_effort.as_deref()).await?);
    }

    let telemetry = poller.stop().await?;
    let cold = ThroughputRun::from(&cold_out);
    let warm = ThroughputRun::from(&warm_out);
    let all_passed =
        cold.ok && warm.ok && context_probes.iter().all(|p| p.ok) && gates.iter().all(|g| g.passed);

    Ok(EndpointBenchReport {
        url: cfg.url.clone(),
        model: cfg.model.clone(),
        cold,
        warm,
        context_probes,
        gates,
        telemetry,
        all_passed,
    })
}

async fn run_tool_call_gate(
    client: &OpenAiClient,
    model: &str,
    reasoning_effort: Option<&str>,
) -> Result<GateResult> {
    let tools = json!([{
        "type": "function",
        "function": {
            "name": "read_file",
            "description": "Read a line range from a file on disk.",
            "parameters": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "start_line": { "type": "integer" },
                    "end_line": { "type": "integer" }
                },
                "required": ["path", "start_line", "end_line"]
            }
        }
    }]);

    let out = client
        .chat(ChatOptions {
            model,
            prompt: "Call read_file on path \"src/main.rs\" for lines 10 through 40.",
            system: Some("You must use the provided tool instead of answering in prose."),
            max_tokens: 512,
            temperature: 0.0,
            stream: false,
            tools: Some(tools),
            tool_choice: Some(json!("auto")),
            reasoning_effort,
        })
        .await?;

    if !out.ok {
        return Ok(GateResult {
            name: "jinja_tool_call".to_string(),
            passed: false,
            detail: format!(
                "HTTP {}: {}",
                out.status,
                out.error_body.unwrap_or_default()
            ),
        });
    }

    let leaked_xml = out.content.contains("<tool_call>")
        || out.content.contains("<function=")
        || out.content.contains("</tool_call>");
    if leaked_xml {
        return Ok(GateResult {
            name: "jinja_tool_call".to_string(),
            passed: false,
            detail: "malformed raw XML tool tag leaked into assistant content".to_string(),
        });
    }

    let Some(first) = out.tool_calls.first() else {
        return Ok(GateResult {
            name: "jinja_tool_call".to_string(),
            passed: false,
            detail: format!(
                "no structured tool_calls returned (content={:?})",
                truncate(&out.content, 120)
            ),
        });
    };

    if first.name != "read_file" {
        return Ok(GateResult {
            name: "jinja_tool_call".to_string(),
            passed: false,
            detail: format!("unexpected tool name {:?}", first.name),
        });
    }

    match serde_json::from_str::<Value>(&first.arguments) {
        Ok(args) => {
            let path_ok = args.get("path").and_then(Value::as_str) == Some("src/main.rs");
            let start_ok = args.get("start_line").and_then(Value::as_i64) == Some(10);
            let end_ok = args.get("end_line").and_then(Value::as_i64) == Some(40);
            if path_ok && start_ok && end_ok {
                Ok(GateResult {
                    name: "jinja_tool_call".to_string(),
                    passed: true,
                    detail: format!("read_file({})", first.arguments),
                })
            } else {
                Ok(GateResult {
                    name: "jinja_tool_call".to_string(),
                    passed: false,
                    detail: format!("unexpected tool args: {}", first.arguments),
                })
            }
        }
        Err(e) => Ok(GateResult {
            name: "jinja_tool_call".to_string(),
            passed: false,
            detail: format!("invalid JSON arguments ({e}): {}", first.arguments),
        }),
    }
}

async fn run_unified_diff_gate(
    client: &OpenAiClient,
    model: &str,
    reasoning_effort: Option<&str>,
) -> Result<GateResult> {
    let prompt = "Return ONLY a valid unified diff (--- a/lib.rs / +++ b/lib.rs / @@ hunk) changing `TIMEOUT_SECS = 30` to `TIMEOUT_SECS = 45`.\n\n```rust\npub const TIMEOUT_SECS: u64 = 30;\npub fn timeout_ms() -> u64 {\n    TIMEOUT_SECS * 1000\n}\n```";
    let out = client
        .chat(ChatOptions {
            model,
            prompt,
            system: Some("Output only a unified diff without commentary."),
            max_tokens: 512,
            temperature: 0.0,
            stream: false,
            tools: None,
            tool_choice: None,
            reasoning_effort,
        })
        .await?;

    if !out.ok {
        return Ok(GateResult {
            name: "unified_diff".to_string(),
            passed: false,
            detail: format!("HTTP {}", out.status),
        });
    }

    let c = &out.content;
    let has_headers = c.contains("--- ") && c.contains("+++ ") && c.contains("@@ ");
    let has_change = c.contains("-pub const TIMEOUT_SECS: u64 = 30;")
        && c.contains("+pub const TIMEOUT_SECS: u64 = 45;");
    Ok(GateResult {
        name: "unified_diff".to_string(),
        passed: has_headers && has_change,
        detail: if has_headers && has_change {
            "valid unified diff hunk with exact replacement".to_string()
        } else {
            format!("diff mismatch: {:?}", truncate(c, 160))
        },
    })
}

async fn run_summary_gate(
    client: &OpenAiClient,
    model: &str,
    reasoning_effort: Option<&str>,
) -> Result<GateResult> {
    let prompt = "Summarize these two functions in exactly 2 bullet points:\n```rust\npub fn lock_shared(fd: i32) -> bool { fd >= 0 }\npub fn free_vram_mib(total: u64, used: u64) -> u64 { total.saturating_sub(used) / (1024 * 1024) }\n```";
    let out = client
        .chat(ChatOptions {
            model,
            prompt,
            system: Some("Be concise and factual."),
            max_tokens: 256,
            temperature: 0.0,
            stream: false,
            tools: None,
            tool_choice: None,
            reasoning_effort,
        })
        .await?;

    if !out.ok {
        return Ok(GateResult {
            name: "code_summary".to_string(),
            passed: false,
            detail: format!("HTTP {}", out.status),
        });
    }

    let bullets = out
        .content
        .lines()
        .filter(|l| {
            let t = l.trim_start();
            t.starts_with("- ") || t.starts_with("* ")
        })
        .count();
    let passed = bullets >= 2 && out.content.len() <= 1200;
    Ok(GateResult {
        name: "code_summary".to_string(),
        passed,
        detail: format!("{bullets} bullets, {} chars", out.content.len()),
    })
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        let mut end = max;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...", &s[..end])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Json, Router, extract::State, http::StatusCode, response::IntoResponse, routing::post,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[derive(Clone)]
    struct MockState {
        leak_xml: bool,
        reject_large_ctx: bool,
        calls: Arc<AtomicUsize>,
    }

    async fn mock_chat(State(st): State<MockState>, Json(req): Json<Value>) -> impl IntoResponse {
        let n = st.calls.fetch_add(1, Ordering::SeqCst);
        let prompt = req["messages"]
            .as_array()
            .and_then(|a| a.last())
            .and_then(|m| m["content"].as_str())
            .unwrap_or("");

        if st.reject_large_ctx && prompt.len() > 20_000 {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": { "type": "exceed_context_size_error", "message": "exceeds n_ctx" } })),
            )
                .into_response();
        }

        if req.get("tools").is_some() {
            if st.leak_xml {
                return Json(json!({
                    "choices": [{ "message": { "role": "assistant", "content": "<tool_call>read_file</tool_call>" } }]
                }))
                .into_response();
            }
            return Json(json!({
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "tool_calls": [{
                            "id": "call_1",
                            "type": "function",
                            "function": {
                                "name": "read_file",
                                "arguments": "{\"path\":\"src/main.rs\",\"start_line\":10,\"end_line\":40}"
                            }
                        }]
                    }
                }]
            }))
            .into_response();
        }

        if prompt.contains("TIMEOUT_SECS") {
            let diff = "--- a/lib.rs\n+++ b/lib.rs\n@@ -1,3 +1,3 @@\n-pub const TIMEOUT_SECS: u64 = 30;\n+pub const TIMEOUT_SECS: u64 = 45;\n pub fn timeout_ms() -> u64 {\n";
            return Json(json!({
                "choices": [{ "message": { "role": "assistant", "content": diff } }]
            }))
            .into_response();
        }

        if prompt.contains("lock_shared") {
            return Json(json!({
                "choices": [{ "message": { "role": "assistant", "content": "- `lock_shared` checks fd >= 0.\n- `free_vram_mib` returns available MiB.\n" } }]
            }))
            .into_response();
        }

        let is_stream = req.get("stream").and_then(Value::as_bool).unwrap_or(false);
        let cache_n = if n == 0 { 0 } else { 900 };
        if is_stream {
            let body = format!(
                "data: {{\"choices\":[{{\"delta\":{{\"content\":\"ok\"}}}}]}}\n\n\
                 data: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":1000,\"completion_tokens\":20}},\"timings\":{{\"prompt_n\":{},\"cache_n\":{cache_n},\"prompt_ms\":500.0,\"prompt_per_second\":2000.0,\"predicted_n\":20,\"predicted_ms\":400.0,\"predicted_per_second\":50.0}}}}\n\n\
                 data: [DONE]\n\n",
                1000 - cache_n
            );
            return (
                StatusCode::OK,
                [("content-type", "text/event-stream")],
                body,
            )
                .into_response();
        }

        Json(json!({
            "choices": [{ "message": { "role": "assistant", "content": "ok" } }],
            "usage": { "prompt_tokens": 1000, "completion_tokens": 20 },
            "timings": { "prompt_n": 1000, "prompt_ms": 500.0, "prompt_per_second": 2000.0, "predicted_n": 20, "predicted_ms": 400.0, "predicted_per_second": 50.0 }
        }))
        .into_response()
    }

    async fn spawn_mock(state: MockState) -> String {
        let app = Router::new()
            .route("/v1/chat/completions", post(mock_chat))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn endpoint_bench_passes_happy_path_and_flags_leaked_xml_and_ctx_overflow() {
        let url = spawn_mock(MockState {
            leak_xml: false,
            reject_large_ctx: false,
            calls: Arc::new(AtomicUsize::new(0)),
        })
        .await;
        let rep = run_endpoint_bench(&EndpointBenchConfig {
            url,
            model: "qwen4-atlas".into(),
            prompt_tokens: 500,
            max_tokens: 32,
            corpus_file: None,
            seed: 1,
            context_probes: vec![1000],
            run_gates: true,
            reasoning_effort: None,
            pci_filter: None,
            pid: None,
            timeout_secs: 15,
        })
        .await
        .unwrap();
        assert!(rep.all_passed, "{rep:#?}");
        assert_eq!(rep.cold.cache_tokens, 0);
        assert_eq!(rep.warm.cache_tokens, 900);
        assert_eq!(rep.gates.len(), 3);

        let url_bad = spawn_mock(MockState {
            leak_xml: true,
            reject_large_ctx: true,
            calls: Arc::new(AtomicUsize::new(0)),
        })
        .await;
        let rep_bad = run_endpoint_bench(&EndpointBenchConfig {
            url: url_bad,
            model: "qwen4-atlas".into(),
            prompt_tokens: 500,
            max_tokens: 32,
            corpus_file: None,
            seed: 1,
            context_probes: vec![10_000],
            run_gates: true,
            reasoning_effort: None,
            pci_filter: None,
            pid: None,
            timeout_secs: 15,
        })
        .await
        .unwrap();
        assert!(!rep_bad.all_passed);
        assert!(!rep_bad.context_probes[0].ok);
        assert_eq!(rep_bad.context_probes[0].status, 400);
        assert!(!rep_bad.gates[0].passed);
        assert!(rep_bad.gates[0].detail.contains("XML"));
    }
}
