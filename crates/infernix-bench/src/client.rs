//! OpenAI-compatible HTTP client with streaming SSE TTFT measurement and
//! `llama.cpp` server timings extraction.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlamaTimings {
    #[serde(default)]
    pub prompt_n: u64,
    #[serde(default)]
    pub prompt_ms: f64,
    #[serde(default)]
    pub prompt_per_second: f64,
    #[serde(default)]
    pub predicted_n: u64,
    #[serde(default)]
    pub predicted_ms: f64,
    #[serde(default)]
    pub predicted_per_second: f64,
    #[serde(default)]
    pub cache_n: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallRecord {
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatOutcome {
    pub status: u16,
    pub ok: bool,
    pub error_body: Option<String>,
    pub wall_ttft_ms: f64,
    pub wall_total_ms: f64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cache_tokens: u64,
    pub prompt_tps: f64,
    pub decode_tps: f64,
    pub content: String,
    pub reasoning_content: String,
    pub tool_calls: Vec<ToolCallRecord>,
}

#[derive(Debug, Clone)]
pub struct ChatOptions<'a> {
    pub model: &'a str,
    pub prompt: &'a str,
    pub system: Option<&'a str>,
    pub max_tokens: u32,
    pub temperature: f32,
    pub stream: bool,
    pub tools: Option<Value>,
    pub tool_choice: Option<Value>,
    pub reasoning_effort: Option<&'a str>,
}

pub struct OpenAiClient {
    base_url: String,
    http: reqwest::Client,
}

impl OpenAiClient {
    pub fn new(base_url: impl Into<String>, timeout: Duration) -> Result<Self> {
        let base_url = base_url.into().trim_end_matches('/').to_string();
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .context("build reqwest client")?;
        Ok(Self { base_url, http })
    }

    fn chat_completions_url(&self) -> String {
        if self.base_url.ends_with("/v1") {
            format!("{}/chat/completions", self.base_url)
        } else {
            format!("{}/v1/chat/completions", self.base_url)
        }
    }

    pub async fn chat(&self, opts: ChatOptions<'_>) -> Result<ChatOutcome> {
        let mut messages = Vec::new();
        if let Some(sys) = opts.system {
            messages.push(json!({ "role": "system", "content": sys }));
        }
        messages.push(json!({ "role": "user", "content": opts.prompt }));

        let mut body = json!({
            "model": opts.model,
            "messages": messages,
            "max_tokens": opts.max_tokens,
            "temperature": opts.temperature,
            "stream": opts.stream,
        });
        if opts.stream {
            body["stream_options"] = json!({ "include_usage": true });
        }
        if let Some(tools) = opts.tools {
            body["tools"] = tools;
        }
        if let Some(choice) = opts.tool_choice {
            body["tool_choice"] = choice;
        }
        if let Some(effort) = opts.reasoning_effort {
            body["reasoning_effort"] = json!(effort);
        }

        let start = Instant::now();
        let resp = self
            .http
            .post(self.chat_completions_url())
            .json(&body)
            .send()
            .await
            .context("send chat/completions request")?;

        let status = resp.status().as_u16();
        if !resp.status().is_success() {
            let err_text = resp.text().await.unwrap_or_default();
            let elapsed = start.elapsed().as_secs_f64() * 1000.0;
            return Ok(ChatOutcome {
                status,
                ok: false,
                error_body: Some(err_text),
                wall_ttft_ms: elapsed,
                wall_total_ms: elapsed,
                prompt_tokens: 0,
                completion_tokens: 0,
                cache_tokens: 0,
                prompt_tps: 0.0,
                decode_tps: 0.0,
                content: String::new(),
                reasoning_content: String::new(),
                tool_calls: Vec::new(),
            });
        }

        if opts.stream {
            parse_sse_stream(resp, status, start).await
        } else {
            parse_json_response(resp, status, start).await
        }
    }
}

async fn parse_sse_stream(
    resp: reqwest::Response,
    status: u16,
    start: Instant,
) -> Result<ChatOutcome> {
    let mut stream = resp.bytes_stream();
    let mut line_buf = String::new();
    let mut ttft_ms: Option<f64> = None;
    let mut content = String::new();
    let mut reasoning_content = String::new();
    let mut timings: Option<LlamaTimings> = None;
    let mut usage_prompt: u64 = 0;
    let mut usage_completion: u64 = 0;
    let mut tool_acc: Vec<(String, String)> = Vec::new();
    let mut chunks_seen: u64 = 0;

    while let Some(next) = stream.next().await {
        let bytes = next.context("read SSE chunk")?;
        line_buf.push_str(&String::from_utf8_lossy(&bytes));
        while let Some(nl) = line_buf.find('\n') {
            let line = line_buf[..nl].trim().to_string();
            line_buf.drain(..=nl);
            let Some(data) = line.strip_prefix("data:") else {
                continue;
            };
            let data = data.trim();
            if data.is_empty() || data == "[DONE]" {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(data) else {
                continue;
            };
            if let Some(t) = v.get("timings") {
                if let Ok(parsed) = serde_json::from_value::<LlamaTimings>(t.clone()) {
                    timings = Some(parsed);
                }
            }
            if let Some(u) = v.get("usage") {
                if let Some(p) = u.get("prompt_tokens").and_then(Value::as_u64) {
                    usage_prompt = p;
                }
                if let Some(c) = u.get("completion_tokens").and_then(Value::as_u64) {
                    usage_completion = c;
                }
            }
            if let Some(choice) = v
                .get("choices")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
            {
                if let Some(delta) = choice.get("delta") {
                    let mut got_token = false;
                    if let Some(c) = delta.get("content").and_then(Value::as_str) {
                        if !c.is_empty() {
                            content.push_str(c);
                            got_token = true;
                        }
                    }
                    if let Some(r) = delta.get("reasoning_content").and_then(Value::as_str) {
                        if !r.is_empty() {
                            reasoning_content.push_str(r);
                            got_token = true;
                        }
                    }
                    if let Some(tcs) = delta.get("tool_calls").and_then(Value::as_array) {
                        for tc in tcs {
                            let idx = tc.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                            while tool_acc.len() <= idx {
                                tool_acc.push((String::new(), String::new()));
                            }
                            if let Some(func) = tc.get("function") {
                                if let Some(n) = func.get("name").and_then(Value::as_str) {
                                    tool_acc[idx].0.push_str(n);
                                    got_token = true;
                                }
                                if let Some(a) = func.get("arguments").and_then(Value::as_str) {
                                    tool_acc[idx].1.push_str(a);
                                    got_token = true;
                                }
                            }
                        }
                    }
                    if got_token {
                        chunks_seen += 1;
                        if ttft_ms.is_none() {
                            ttft_ms = Some(start.elapsed().as_secs_f64() * 1000.0);
                        }
                    }
                }
            }
        }
    }

    let wall_total_ms = start.elapsed().as_secs_f64() * 1000.0;
    let wall_ttft_ms = ttft_ms.unwrap_or(wall_total_ms);
    let (prompt_tokens, completion_tokens, cache_tokens, prompt_tps, decode_tps) = compute_metrics(
        timings.as_ref(),
        usage_prompt,
        usage_completion,
        chunks_seen,
        wall_ttft_ms,
        wall_total_ms,
    );

    let tool_calls = tool_acc
        .into_iter()
        .filter(|(n, _)| !n.is_empty())
        .map(|(name, arguments)| ToolCallRecord { name, arguments })
        .collect();

    Ok(ChatOutcome {
        status,
        ok: true,
        error_body: None,
        wall_ttft_ms,
        wall_total_ms,
        prompt_tokens,
        completion_tokens,
        cache_tokens,
        prompt_tps,
        decode_tps,
        content,
        reasoning_content,
        tool_calls,
    })
}

async fn parse_json_response(
    resp: reqwest::Response,
    status: u16,
    start: Instant,
) -> Result<ChatOutcome> {
    let v: Value = resp
        .json()
        .await
        .context("parse JSON completion response")?;
    let wall_total_ms = start.elapsed().as_secs_f64() * 1000.0;

    let timings = v
        .get("timings")
        .and_then(|t| serde_json::from_value::<LlamaTimings>(t.clone()).ok());
    let usage_prompt = v
        .pointer("/usage/prompt_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let usage_completion = v
        .pointer("/usage/completion_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let msg = v
        .pointer("/choices/0/message")
        .cloned()
        .unwrap_or(Value::Null);
    let content = msg
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let reasoning_content = msg
        .get("reasoning_content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let tool_calls = msg
        .get("tool_calls")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|tc| {
                    let name = tc.pointer("/function/name")?.as_str()?.to_string();
                    let arguments = tc
                        .pointer("/function/arguments")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    Some(ToolCallRecord { name, arguments })
                })
                .collect()
        })
        .unwrap_or_default();

    let wall_ttft_ms = timings
        .as_ref()
        .map(|t| t.prompt_ms)
        .unwrap_or(wall_total_ms);
    let (prompt_tokens, completion_tokens, cache_tokens, prompt_tps, decode_tps) = compute_metrics(
        timings.as_ref(),
        usage_prompt,
        usage_completion,
        usage_completion,
        wall_ttft_ms,
        wall_total_ms,
    );

    Ok(ChatOutcome {
        status,
        ok: true,
        error_body: None,
        wall_ttft_ms,
        wall_total_ms,
        prompt_tokens,
        completion_tokens,
        cache_tokens,
        prompt_tps,
        decode_tps,
        content,
        reasoning_content,
        tool_calls,
    })
}

fn compute_metrics(
    timings: Option<&LlamaTimings>,
    usage_prompt: u64,
    usage_completion: u64,
    fallback_completion: u64,
    wall_ttft_ms: f64,
    wall_total_ms: f64,
) -> (u64, u64, u64, f64, f64) {
    if let Some(t) = timings {
        let prompt_tokens = if usage_prompt > 0 {
            usage_prompt
        } else {
            t.prompt_n + t.cache_n
        };
        let completion_tokens = if t.predicted_n > 0 {
            t.predicted_n
        } else {
            usage_completion
        };
        let prompt_tps = if t.prompt_per_second > 0.0 {
            t.prompt_per_second
        } else if t.prompt_ms > 0.0 {
            (t.prompt_n as f64 / t.prompt_ms) * 1000.0
        } else {
            0.0
        };
        let decode_tps = if t.predicted_per_second > 0.0 {
            t.predicted_per_second
        } else if t.predicted_ms > 0.0 {
            (completion_tokens as f64 / t.predicted_ms) * 1000.0
        } else {
            0.0
        };
        return (
            prompt_tokens,
            completion_tokens,
            t.cache_n,
            prompt_tps,
            decode_tps,
        );
    }

    let comp = if usage_completion > 0 {
        usage_completion
    } else {
        fallback_completion
    };
    let decode_ms = (wall_total_ms - wall_ttft_ms).max(1.0);
    let prompt_tps = if wall_ttft_ms > 0.0 && usage_prompt > 0 {
        (usage_prompt as f64 / wall_ttft_ms) * 1000.0
    } else {
        0.0
    };
    let decode_tps = (comp as f64 / decode_ms) * 1000.0;
    (usage_prompt, comp, 0, prompt_tps, decode_tps)
}
