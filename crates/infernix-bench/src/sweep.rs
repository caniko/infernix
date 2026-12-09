//! Managed `llama-server` sweep runner with GPU-gate locking, `llama-swap`
//! unloading, `-lv 4` buffer/spillover parsing, and VRAM/GTT ceiling enforcement.

use std::fs::{File, OpenOptions};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};

use crate::suites::{EndpointBenchConfig, EndpointBenchReport, run_endpoint_bench};

#[derive(Debug, Clone)]
pub struct SweepConfig {
    pub llama_server_bin: PathBuf,
    pub model_path: PathBuf,
    pub ple_path: Option<PathBuf>,
    pub alias: String,
    pub port: u16,
    pub ctx_sizes: Vec<u32>,
    pub parallel_slots: Vec<u32>,
    pub cpu_moe: Vec<Option<u32>>,
    pub moe_cache_mib: Option<u32>,
    pub cache_k: String,
    pub cache_v: String,
    pub batch_size: u32,
    pub ubatch_size: u32,
    pub mtp_modes: Vec<bool>,
    pub extra_args: Vec<String>,
    pub max_vram_mib: f64,
    pub max_gtt_spill_mib: f64,
    pub gpu_lock: Option<PathBuf>,
    pub unload_url: Option<String>,
    pub prompt_tokens: usize,
    pub max_tokens: u32,
    pub context_probes: Vec<usize>,
    pub run_gates: bool,
    pub reasoning_effort: Option<String>,
    pub pci_filter: Option<String>,
    pub startup_timeout_secs: u64,
    pub request_timeout_secs: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ServerLogAnalysis {
    pub n_ctx: Option<u64>,
    pub gpu_buffer_mib: f64,
    pub cpu_buffer_mib: f64,
    pub oom_detected: bool,
    pub spillover_lines: Vec<String>,
    pub stderr_tail: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateParams {
    pub ctx_size: u32,
    pub parallel_slots: u32,
    pub per_slot_ctx: u32,
    pub cpu_moe: Option<u32>,
    pub cache_k: String,
    pub cache_v: String,
    pub mtp: bool,
    pub args: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SweepCandidateResult {
    pub params: CandidateParams,
    pub passed: bool,
    pub fail_reason: Option<String>,
    pub log_analysis: ServerLogAnalysis,
    pub bench: Option<EndpointBenchReport>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SweepReport {
    pub model_path: String,
    pub ple_path: Option<String>,
    pub llama_server_bin: String,
    pub max_vram_mib: f64,
    pub max_gtt_spill_mib: f64,
    pub candidates: Vec<SweepCandidateResult>,
}

pub struct GpuLock {
    file: File,
}

impl GpuLock {
    pub fn acquire_exclusive(path: &Path) -> Result<Self> {
        let file = if path.exists() {
            OpenOptions::new().read(true).open(path)
        } else {
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(path)
        }
        .with_context(|| format!("open GPU lock {}", path.display()))?;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            bail!(
                "GPU lock {} is currently held by another workload ({err}); stop or unload it first",
                path.display()
            );
        }
        Ok(Self { file })
    }
}

impl Drop for GpuLock {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

struct ChildGuard {
    child: Child,
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

/// Parse `llama-server` stderr (`-lv 4`) for buffer sizes, `n_ctx`, OOM errors,
/// and unexpected CPU/host buffer allocations.
pub fn parse_llama_server_log(log: &str) -> ServerLogAnalysis {
    let mut out = ServerLogAnalysis::default();
    for line in log.lines() {
        let lower = line.to_ascii_lowercase();
        if lower.contains("out of memory")
            || lower.contains("cudamalloc failed")
            || lower.contains("hipmalloc failed")
            || lower.contains("failed to allocate")
        {
            out.oom_detected = true;
        }
        if let Some(pos) = line.find("n_ctx") {
            let rest = &line[pos + 5..];
            if let Some(eq) = rest.find('=') {
                let digits: String = rest[eq + 1..]
                    .trim_start()
                    .chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect();
                if let Ok(v) = digits.parse::<u64>() {
                    out.n_ctx = Some(v);
                }
            }
        }
        if let Some((backend, mib)) = parse_buffer_size_line(line) {
            let b = backend.to_ascii_uppercase();
            if b.starts_with("ROCM") || b.starts_with("CUDA") || b.starts_with("VULKAN") {
                out.gpu_buffer_mib += mib;
            } else if b.starts_with("CPU") || b.contains("HOST") || b.contains("GTT") {
                out.cpu_buffer_mib += mib;
                if b.contains("GTT") || line.contains("KV buffer size") && b.starts_with("CPU") {
                    out.spillover_lines.push(line.trim().to_string());
                }
            }
        }
    }
    let lines: Vec<&str> = log.lines().collect();
    let tail_start = lines.len().saturating_sub(12);
    out.stderr_tail = lines[tail_start..]
        .iter()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    out
}

fn parse_buffer_size_line(line: &str) -> Option<(&str, f64)> {
    // Matches lines like:
    //   load_tensors: ROCM0 model buffer size = 18725.40 MiB
    //   llama_kv_cache_unified: ROCM0 KV buffer size = 1280.00 MiB
    //   llama_context: CPU_Mapped compute buffer size = 120.50 MiB
    let idx = line.find("buffer size =")?;
    let before = line[..idx].trim();
    let after = line[idx + "buffer size =".len()..].trim();
    let val_str = after.split_whitespace().next()?;
    let unit = after.split_whitespace().nth(1).unwrap_or("MiB");
    let raw = val_str.parse::<f64>().ok()?;
    let mib = if unit.eq_ignore_ascii_case("GiB") {
        raw * 1024.0
    } else if unit.eq_ignore_ascii_case("KiB") {
        raw / 1024.0
    } else {
        raw
    };
    let tokens: Vec<&str> = before.split_whitespace().collect();
    // Backend name sits 2 tokens before "buffer size =" (e.g. "<BACKEND> model" or "<BACKEND> KV")
    let backend = tokens.iter().rev().nth(1).copied()?;
    Some((backend, mib))
}

async fn unload_llama_swap(unload_url: &str) -> Result<()> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;
    let url = format!("{}/unload", unload_url.trim_end_matches('/'));
    let resp = client
        .get(&url)
        .send()
        .await
        .with_context(|| format!("GET {url}"))?;
    if !resp.status().is_success() {
        bail!("llama-swap unload returned HTTP {}", resp.status());
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    Ok(())
}

pub async fn run_sweep(cfg: &SweepConfig) -> Result<SweepReport> {
    if let Some(ref unload_url) = cfg.unload_url {
        unload_llama_swap(unload_url).await?;
    }
    let _lock = match cfg.gpu_lock {
        Some(ref path) => Some(GpuLock::acquire_exclusive(path)?),
        None => None,
    };

    let mut candidates = Vec::new();
    for &ctx_size in &cfg.ctx_sizes {
        for &parallel_slots in &cfg.parallel_slots {
            for &cpu_moe in &cfg.cpu_moe {
                for &mtp in &cfg.mtp_modes {
                    let port = pick_port(cfg.port)?;
                    let params =
                        build_candidate_params(cfg, port, ctx_size, parallel_slots, cpu_moe, mtp);
                    let res = run_single_candidate(cfg, port, params).await;
                    candidates.push(res);
                }
            }
        }
    }

    Ok(SweepReport {
        model_path: cfg.model_path.display().to_string(),
        ple_path: cfg.ple_path.as_ref().map(|p| p.display().to_string()),
        llama_server_bin: cfg.llama_server_bin.display().to_string(),
        max_vram_mib: cfg.max_vram_mib,
        max_gtt_spill_mib: cfg.max_gtt_spill_mib,
        candidates,
    })
}

fn pick_port(requested: u16) -> Result<u16> {
    if requested != 0 {
        return Ok(requested);
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0")
        .context("bind ephemeral port for llama-server")?;
    Ok(listener.local_addr()?.port())
}

fn build_candidate_params(
    cfg: &SweepConfig,
    port: u16,
    ctx_size: u32,
    parallel_slots: u32,
    cpu_moe: Option<u32>,
    mtp: bool,
) -> CandidateParams {
    let mut args = vec![
        "-m".to_string(),
        cfg.model_path.display().to_string(),
        "--alias".to_string(),
        cfg.alias.clone(),
        "-c".to_string(),
        ctx_size.to_string(),
        "-np".to_string(),
        parallel_slots.to_string(),
        "-ngl".to_string(),
        "999".to_string(),
        "--flash-attn".to_string(),
        "on".to_string(),
        "--cache-type-k".to_string(),
        cfg.cache_k.clone(),
        "--cache-type-v".to_string(),
        cfg.cache_v.clone(),
        "-b".to_string(),
        cfg.batch_size.to_string(),
        "-ub".to_string(),
        cfg.ubatch_size.to_string(),
        "--poll".to_string(),
        "0".to_string(),
        "--jinja".to_string(),
        "--no-context-shift".to_string(),
        "--no-webui".to_string(),
        "--cache-ram".to_string(),
        "0".to_string(),
        "-lv".to_string(),
        "4".to_string(),
        "--host".to_string(),
        "127.0.0.1".to_string(),
        "--port".to_string(),
        port.to_string(),
    ];
    if let Some(ref ple) = cfg.ple_path {
        args.push("--ple".to_string());
        args.push(ple.display().to_string());
    }
    if let Some(n) = cpu_moe {
        args.push("--n-cpu-moe".to_string());
        args.push(n.to_string());
    }
    if let Some(cache) = cfg.moe_cache_mib {
        args.push("--moe-cache-mib".to_string());
        args.push(cache.to_string());
    }
    if mtp {
        args.push("--spec-type".to_string());
        args.push("draft-mtp".to_string());
        args.push("--spec-draft-n-max".to_string());
        args.push("2".to_string());
    }
    args.extend(cfg.extra_args.iter().cloned());

    CandidateParams {
        ctx_size,
        parallel_slots,
        per_slot_ctx: ctx_size / parallel_slots.max(1),
        cpu_moe,
        cache_k: cfg.cache_k.clone(),
        cache_v: cfg.cache_v.clone(),
        mtp,
        args,
    }
}

async fn run_single_candidate(
    cfg: &SweepConfig,
    port: u16,
    params: CandidateParams,
) -> SweepCandidateResult {
    let child_res = Command::new(&cfg.llama_server_bin)
        .args(&params.args)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn();

    let mut child = match child_res {
        Ok(c) => c,
        Err(e) => {
            return SweepCandidateResult {
                params,
                passed: false,
                fail_reason: Some(format!("failed to spawn llama-server: {e}")),
                log_analysis: ServerLogAnalysis::default(),
                bench: None,
            };
        }
    };

    let pid = child.id();
    let stderr = child.stderr.take();
    let log_buf = std::sync::Arc::new(tokio::sync::Mutex::new(String::new()));
    let log_buf_bg = std::sync::Arc::clone(&log_buf);
    let stderr_task = tokio::spawn(async move {
        if let Some(err) = stderr {
            let mut reader = BufReader::new(err).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                let mut guard = log_buf_bg.lock().await;
                if guard.len() < 512 * 1024 {
                    guard.push_str(&line);
                    guard.push('\n');
                }
            }
        }
    });

    let mut guard = ChildGuard { child };
    let url = format!("http://127.0.0.1:{port}");
    let ready = wait_for_health(
        &url,
        &mut guard.child,
        Duration::from_secs(cfg.startup_timeout_secs),
    )
    .await;

    let (bench, mut fail_reason) = match ready {
        Ok(()) => {
            let b = run_endpoint_bench(&EndpointBenchConfig {
                url,
                model: cfg.alias.clone(),
                prompt_tokens: cfg.prompt_tokens,
                max_tokens: cfg.max_tokens,
                corpus_file: None,
                seed: 42,
                context_probes: cfg.context_probes.clone(),
                run_gates: cfg.run_gates,
                reasoning_effort: cfg.reasoning_effort.clone(),
                pci_filter: cfg.pci_filter.clone(),
                pid,
                timeout_secs: cfg.request_timeout_secs,
            })
            .await;
            match b {
                Ok(rep) => {
                    let reason = if !rep.all_passed {
                        Some("endpoint benchmark or acceptance gates failed".to_string())
                    } else if let Some(vram) = rep.telemetry.peak_vram_used_mib {
                        if vram > cfg.max_vram_mib {
                            Some(format!(
                                "peak VRAM {:.0} MiB exceeded ceiling {:.0} MiB",
                                vram, cfg.max_vram_mib
                            ))
                        } else if let Some(gtt_delta) = rep.telemetry.gtt_delta_mib {
                            if gtt_delta > cfg.max_gtt_spill_mib {
                                Some(format!(
                                    "GTT spillover +{:.0} MiB exceeded ceiling {:.0} MiB",
                                    gtt_delta, cfg.max_gtt_spill_mib
                                ))
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    (Some(rep), reason)
                }
                Err(e) => (None, Some(format!("benchmark error: {e}"))),
            }
        }
        Err(e) => (None, Some(e.to_string())),
    };

    let _ = guard.child.kill().await;
    let _ = guard.child.wait().await;
    let _ = stderr_task.await;

    let raw_log = log_buf.lock().await.clone();
    let log_analysis = parse_llama_server_log(&raw_log);
    if let Some(ref mut reason) = fail_reason {
        if reason.contains("exited early") {
            if let Some(last_err) = log_analysis.stderr_tail.iter().rev().find(|l| {
                l.contains(" E ")
                    || l.to_ascii_lowercase().contains("error")
                    || l.to_ascii_lowercase().contains("failed")
            }) {
                reason.push_str(": ");
                reason.push_str(last_err);
            }
        }
    }
    if fail_reason.is_none() && log_analysis.oom_detected {
        fail_reason = Some("OOM detected in llama-server stderr".to_string());
    }
    if fail_reason.is_none() && !log_analysis.spillover_lines.is_empty() {
        fail_reason = Some(format!(
            "unexpected CPU/GTT spillover: {}",
            log_analysis.spillover_lines[0]
        ));
    }

    let passed = fail_reason.is_none() && bench.as_ref().map(|b| b.all_passed).unwrap_or(false);
    SweepCandidateResult {
        params,
        passed,
        fail_reason,
        log_analysis,
        bench,
    }
}

async fn wait_for_health(base_url: &str, child: &mut Child, timeout: Duration) -> Result<()> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()?;
    let deadline = Instant::now() + timeout;
    let health_url = format!("{base_url}/health");

    while Instant::now() < deadline {
        if let Some(status) = child.try_wait()? {
            bail!("llama-server exited early with {status}");
        }
        if let Ok(resp) = client.get(&health_url).send().await {
            if resp.status().is_success() {
                return Ok(());
            }
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    bail!(
        "timed out waiting for llama-server /health after {}s",
        timeout.as_secs()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_llama_server_log_buffers_and_oom() {
        let log = "\
llama_context: n_ctx = 131072\n\
load_tensors: ROCM0 model buffer size = 18725.40 MiB\n\
llama_kv_cache_unified: ROCM0 KV buffer size = 1600.00 MiB\n\
llama_context: CPU_Mapped compute buffer size = 128.00 MiB\n";
        let a = parse_llama_server_log(log);
        assert_eq!(a.n_ctx, Some(131072));
        assert!((a.gpu_buffer_mib - 20325.40).abs() < 0.01);
        assert!((a.cpu_buffer_mib - 128.0).abs() < 0.01);
        assert!(!a.oom_detected);
        assert!(a.spillover_lines.is_empty());

        let oom = parse_llama_server_log("ggml_cuda_op: cudaMalloc failed: out of memory\n");
        assert!(oom.oom_detected);

        let spill =
            parse_llama_server_log("llama_kv_cache_unified: CPU KV buffer size = 1024.00 MiB\n");
        assert_eq!(spill.spillover_lines.len(), 1);
    }
}
