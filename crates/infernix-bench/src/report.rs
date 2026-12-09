//! Versioned JSON receipts (`schema_version = 1`), Markdown tables, and
//! two-receipt comparison output.

use std::fs;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use chrono::Utc;
use serde::{Deserialize, Serialize};

use crate::suites::EndpointBenchReport;
use crate::sweep::SweepReport;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum ReceiptPayload {
    Endpoint(Box<EndpointBenchReport>),
    Sweep(SweepReport),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchReceipt {
    pub schema_version: u32,
    pub timestamp: String,
    pub host: String,
    pub payload: ReceiptPayload,
}

impl BenchReceipt {
    pub fn new(payload: ReceiptPayload) -> Self {
        let host = fs::read_to_string("/etc/hostname")
            .unwrap_or_else(|_| "unknown".to_string())
            .trim()
            .to_string();
        Self {
            schema_version: 1,
            timestamp: Utc::now().to_rfc3339(),
            host,
            payload,
        }
    }
}

pub fn save_receipt(receipt: &BenchReceipt, path: &Path) -> Result<()> {
    let json = serde_json::to_string_pretty(receipt).context("serialize receipt")?;
    fs::write(path, format!("{json}\n"))
        .with_context(|| format!("write receipt {}", path.display()))?;
    Ok(())
}

pub fn load_receipt(path: &Path) -> Result<BenchReceipt> {
    let raw =
        fs::read_to_string(path).with_context(|| format!("read receipt {}", path.display()))?;
    let receipt: BenchReceipt =
        serde_json::from_str(&raw).with_context(|| format!("parse receipt {}", path.display()))?;
    ensure!(
        receipt.schema_version == 1,
        "unsupported receipt schema_version {}",
        receipt.schema_version
    );
    Ok(receipt)
}

pub fn render_endpoint_markdown(r: &EndpointBenchReport) -> String {
    let mut s = String::new();
    s.push_str(&format!(
        "### Endpoint Benchmark: `{}` (`{}`)\n\n",
        r.model, r.url
    ));
    s.push_str("| Metric | Cold | Warm |\n");
    s.push_str("|---|---:|---:|\n");
    s.push_str(&format!(
        "| Status | {} | {} |\n",
        r.cold.status, r.warm.status
    ));
    s.push_str(&format!(
        "| Prompt / Cache tokens | {} / {} | {} / {} |\n",
        r.cold.prompt_tokens, r.cold.cache_tokens, r.warm.prompt_tokens, r.warm.cache_tokens
    ));
    s.push_str(&format!(
        "| Wall TTFT (ms) | {:.1} | {:.1} |\n",
        r.cold.wall_ttft_ms, r.warm.wall_ttft_ms
    ));
    s.push_str(&format!(
        "| Prefill (tok/s) | {:.1} | {:.1} |\n",
        r.cold.prompt_tps, r.warm.prompt_tps
    ));
    s.push_str(&format!(
        "| Decode (tok/s) | {:.1} | {:.1} |\n",
        r.cold.decode_tps, r.warm.decode_tps
    ));

    let t = &r.telemetry;
    s.push_str("\n| Telemetry | Value |\n|---|---:|\n");
    s.push_str(&format!("| Vendor | {:?} |\n", t.vendor));
    if let (Some(peak), Some(total)) = (t.peak_vram_used_mib, t.vram_total_mib) {
        s.push_str(&format!("| Peak VRAM | {:.0} / {:.0} MiB |\n", peak, total));
    }
    if let Some(gtt_d) = t.gtt_delta_mib {
        s.push_str(&format!("| Peak GTT delta | +{:.0} MiB |\n", gtt_d));
    }
    if let Some(temp) = t.peak_gpu_temp_c {
        s.push_str(&format!("| Peak GPU temp | {:.1} C |\n", temp));
    }
    if let Some(junc) = t.peak_gpu_junction_temp_c {
        s.push_str(&format!("| Peak GPU junction | {:.1} C |\n", junc));
    }
    if let Some(pwr) = t.peak_gpu_power_w {
        s.push_str(&format!(
            "| GPU power (avg / peak) | {:.1} / {:.1} W |\n",
            t.avg_gpu_power_w.unwrap_or(pwr),
            pwr
        ));
    }
    if let Some(cpu) = t.peak_cpu_tctl_c {
        s.push_str(&format!("| Peak CPU Tctl | {:.1} C |\n", cpu));
    }
    if let Some(ram) = t.peak_sys_ram_used_mib {
        s.push_str(&format!("| Peak Sys RAM | {:.0} MiB |\n", ram));
    }
    if let Some(hwm) = t.peak_proc_hwm_mib {
        s.push_str(&format!("| Peak Process VmHWM | {:.0} MiB |\n", hwm));
    }

    if !r.context_probes.is_empty() {
        s.push_str("\n| Context probe | Status | Prompt tok | TTFT (ms) | Prefill tok/s |\n|---:|---:|---:|---:|---:|\n");
        for p in &r.context_probes {
            s.push_str(&format!(
                "| {} | {} ({}) | {} | {:.1} | {:.1} |\n",
                p.target_tokens,
                if p.ok { "PASS" } else { "FAIL" },
                p.status,
                p.prompt_tokens,
                p.wall_ttft_ms,
                p.prompt_tps
            ));
        }
    }

    if !r.gates.is_empty() {
        s.push_str("\n| Acceptance gate | Result | Detail |\n|---|---|---|\n");
        for g in &r.gates {
            s.push_str(&format!(
                "| {} | {} | {} |\n",
                g.name,
                if g.passed { "PASS" } else { "FAIL" },
                g.detail
            ));
        }
    }
    s
}

pub fn render_sweep_markdown(r: &SweepReport) -> String {
    let mut s = String::new();
    s.push_str(&format!(
        "### Sweep Summary (VRAM ceiling: {:.0} MiB, GTT spill ceiling: {:.0} MiB)\n\n",
        r.max_vram_mib, r.max_gtt_spill_mib
    ));
    s.push_str("| `-c` | `-np` | per-slot | `cpu-moe` | MTP | Peak VRAM (MiB) | GTT Δ | Cold prefill | Warm decode | Result |\n");
    s.push_str("|---:|---:|---:|---:|---|---:|---:|---:|---:|---|\n");
    for c in &r.candidates {
        let moe = c
            .params
            .cpu_moe
            .map(|v| v.to_string())
            .unwrap_or_else(|| "0".to_string());
        let vram = c
            .bench
            .as_ref()
            .and_then(|b| b.telemetry.peak_vram_used_mib)
            .map(|v| format!("{v:.0}"))
            .unwrap_or_else(|| "-".to_string());
        let gtt = c
            .bench
            .as_ref()
            .and_then(|b| b.telemetry.gtt_delta_mib)
            .map(|v| format!("+{v:.0}"))
            .unwrap_or_else(|| "-".to_string());
        let prefill = c
            .bench
            .as_ref()
            .map(|b| format!("{:.1}", b.cold.prompt_tps))
            .unwrap_or_else(|| "-".to_string());
        let decode = c
            .bench
            .as_ref()
            .map(|b| format!("{:.1}", b.warm.decode_tps))
            .unwrap_or_else(|| "-".to_string());
        let verdict = if c.passed {
            "PASS".to_string()
        } else {
            format!("FAIL ({})", c.fail_reason.as_deref().unwrap_or("unknown"))
        };
        s.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |\n",
            c.params.ctx_size,
            c.params.parallel_slots,
            c.params.per_slot_ctx,
            moe,
            if c.params.mtp { "on" } else { "off" },
            vram,
            gtt,
            prefill,
            decode,
            verdict
        ));
    }
    s
}

pub fn render_compare_markdown(left: &BenchReceipt, right: &BenchReceipt) -> Result<String> {
    match (&left.payload, &right.payload) {
        (ReceiptPayload::Endpoint(a), ReceiptPayload::Endpoint(b)) => {
            let mut s = String::new();
            s.push_str(&format!(
                "### Compare: `{}` ({}) vs `{}` ({})\n\n",
                a.model, left.host, b.model, right.host
            ));
            s.push_str("| Metric | Left | Right | Delta |\n");
            s.push_str("|---|---:|---:|---:|\n");
            let row = |out: &mut String, label: &str, l: f64, r: f64, unit: &str| {
                let d = r - l;
                let sign = if d >= 0.0 { "+" } else { "" };
                out.push_str(&format!(
                    "| {label} | {l:.1} {unit} | {r:.1} {unit} | {sign}{d:.1} {unit} |\n"
                ));
            };
            row(
                &mut s,
                "Cold TTFT",
                a.cold.wall_ttft_ms,
                b.cold.wall_ttft_ms,
                "ms",
            );
            row(
                &mut s,
                "Warm TTFT",
                a.warm.wall_ttft_ms,
                b.warm.wall_ttft_ms,
                "ms",
            );
            row(
                &mut s,
                "Cold prefill",
                a.cold.prompt_tps,
                b.cold.prompt_tps,
                "tok/s",
            );
            row(
                &mut s,
                "Warm decode",
                a.warm.decode_tps,
                b.warm.decode_tps,
                "tok/s",
            );
            if let (Some(lv), Some(rv)) = (
                a.telemetry.peak_vram_used_mib,
                b.telemetry.peak_vram_used_mib,
            ) {
                row(&mut s, "Peak VRAM", lv, rv, "MiB");
            }
            if let (Some(lp), Some(rp)) =
                (a.telemetry.peak_gpu_power_w, b.telemetry.peak_gpu_power_w)
            {
                row(&mut s, "Peak GPU Power", lp, rp, "W");
            }
            Ok(s)
        }
        _ => anyhow::bail!("compare currently expects two endpoint receipts"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::suites::ThroughputRun;
    use crate::telemetry::TelemetrySummary;

    fn sample_endpoint(model: &str, decode: f64, vram: f64) -> BenchReceipt {
        BenchReceipt {
            schema_version: 1,
            timestamp: "2026-12-09T00:00:00Z".into(),
            host: "atlas".into(),
            payload: ReceiptPayload::Endpoint(Box::new(EndpointBenchReport {
                url: "http://127.0.0.1:8013".into(),
                model: model.into(),
                cold: ThroughputRun {
                    ok: true,
                    status: 200,
                    prompt_tokens: 15000,
                    completion_tokens: 128,
                    cache_tokens: 0,
                    wall_ttft_ms: 4000.0,
                    wall_total_ms: 6000.0,
                    prompt_tps: 3500.0,
                    decode_tps: decode,
                    error: None,
                },
                warm: ThroughputRun {
                    ok: true,
                    status: 200,
                    prompt_tokens: 15000,
                    completion_tokens: 128,
                    cache_tokens: 14900,
                    wall_ttft_ms: 200.0,
                    wall_total_ms: 2200.0,
                    prompt_tps: 5000.0,
                    decode_tps: decode,
                    error: None,
                },
                context_probes: vec![],
                gates: vec![],
                telemetry: TelemetrySummary {
                    peak_vram_used_mib: Some(vram),
                    peak_gpu_power_w: Some(220.0),
                    ..Default::default()
                },
                all_passed: true,
            })),
        }
    }

    #[test]
    fn compare_renders_delta_table() {
        let a = sample_endpoint("qwen4-nomad", 36.0, 14440.0);
        let b = sample_endpoint("qwen4-atlas", 78.0, 21200.0);
        let md = render_compare_markdown(&a, &b).unwrap();
        assert!(md.contains("+42.0 tok/s"));
        assert!(md.contains("+6760.0 MiB"));
    }
}
