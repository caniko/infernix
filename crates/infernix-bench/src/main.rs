use std::path::PathBuf;

use anyhow::{Result, bail};
use clap::{Args, Parser, Subcommand};

use infernix_bench::report::{
    BenchReceipt, ReceiptPayload, load_receipt, render_compare_markdown, render_endpoint_markdown,
    render_sweep_markdown, save_receipt,
};
use infernix_bench::suites::{EndpointBenchConfig, run_endpoint_bench};
use infernix_bench::sweep::{SweepConfig, run_sweep};

#[derive(Parser)]
#[command(
    name = "infernix-bench",
    about = "On-demand local LLM benchmark and tuning CLI for Infernix"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Args)]
struct EndpointArgs {
    #[arg(long, default_value = "http://127.0.0.1:8013")]
    url: String,
    #[arg(long)]
    model: String,
    #[arg(long, default_value_t = 15000)]
    prompt_tokens: usize,
    #[arg(long, default_value_t = 256)]
    max_tokens: u32,
    #[arg(long)]
    corpus_file: Option<PathBuf>,
    #[arg(long, default_value_t = 42)]
    seed: u64,
    /// Comma-separated target token sizes for context-ceiling probes (e.g. 35000,75000).
    #[arg(long, value_delimiter = ',')]
    context_probe: Vec<usize>,
    /// Skip Jinja tool-calling / unified-diff / summary acceptance gates.
    #[arg(long)]
    no_gates: bool,
    #[arg(long)]
    reasoning_effort: Option<String>,
    /// Optional PCI slot address (e.g. 0000:03:00.0) for AMD DRM telemetry.
    #[arg(long)]
    pci: Option<String>,
    #[arg(long, default_value_t = 600)]
    timeout_secs: u64,
    /// Write a versioned JSON receipt to this path.
    #[arg(long)]
    out: Option<PathBuf>,
}

#[derive(Args)]
struct SweepArgs {
    #[arg(long, default_value = "llama-server")]
    llama_server_bin: PathBuf,
    #[arg(long)]
    model_path: PathBuf,
    #[arg(long)]
    ple_path: Option<PathBuf>,
    #[arg(long, default_value = "bench-candidate")]
    alias: String,
    /// Port for temporary llama-server (0 picks a free ephemeral localhost port).
    #[arg(long, default_value_t = 0)]
    port: u16,
    #[arg(long, value_delimiter = ',', default_value = "131072")]
    ctx_sizes: Vec<u32>,
    #[arg(long, value_delimiter = ',', default_value = "1")]
    parallel_slots: Vec<u32>,
    /// Optional comma-separated `--n-cpu-moe` values (omit for 100% GPU offload).
    #[arg(long, value_delimiter = ',')]
    cpu_moe: Vec<u32>,
    #[arg(long)]
    moe_cache_mib: Option<u32>,
    #[arg(long, default_value = "q8_0")]
    cache_k: String,
    #[arg(long, default_value = "q4_0")]
    cache_v: String,
    #[arg(long, default_value_t = 2048)]
    batch_size: u32,
    #[arg(long, default_value_t = 1024)]
    ubatch_size: u32,
    /// Comma-separated `off,on` values for `--spec-type draft-mtp --spec-draft-n-max 2`.
    #[arg(long, value_delimiter = ',', default_value = "off")]
    mtp: Vec<String>,
    #[arg(long = "extra-arg")]
    extra_args: Vec<String>,
    #[arg(long, default_value_t = 23040.0)]
    max_vram_mib: f64,
    #[arg(long, default_value_t = 512.0)]
    max_gtt_spill_mib: f64,
    #[arg(long)]
    gpu_lock: Option<PathBuf>,
    #[arg(long)]
    unload_url: Option<String>,
    #[arg(long, default_value_t = 15000)]
    prompt_tokens: usize,
    #[arg(long, default_value_t = 256)]
    max_tokens: u32,
    #[arg(long, value_delimiter = ',')]
    context_probe: Vec<usize>,
    #[arg(long)]
    no_gates: bool,
    #[arg(long)]
    reasoning_effort: Option<String>,
    #[arg(long)]
    pci: Option<String>,
    #[arg(long, default_value_t = 180)]
    startup_timeout_secs: u64,
    #[arg(long, default_value_t = 600)]
    request_timeout_secs: u64,
    #[arg(long)]
    out: Option<PathBuf>,
}

#[derive(Subcommand)]
enum Commands {
    /// Benchmark a live OpenAI-compatible inference endpoint (llama-swap, llama-server, infernix-lb).
    Endpoint(Box<EndpointArgs>),
    /// Spawn managed `llama-server` candidates and sweep context, slots, MoE offload, or MTP.
    Sweep(Box<SweepArgs>),
    /// Compare two endpoint benchmark JSON receipts side-by-side.
    Compare { left: PathBuf, right: PathBuf },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Endpoint(args) => {
            let report = run_endpoint_bench(&EndpointBenchConfig {
                url: args.url,
                model: args.model,
                prompt_tokens: args.prompt_tokens,
                max_tokens: args.max_tokens,
                corpus_file: args.corpus_file,
                seed: args.seed,
                context_probes: args.context_probe,
                run_gates: !args.no_gates,
                reasoning_effort: args.reasoning_effort,
                pci_filter: args.pci,
                pid: None,
                timeout_secs: args.timeout_secs,
            })
            .await?;
            println!("{}", render_endpoint_markdown(&report));
            let ok = report.all_passed;
            if let Some(path) = args.out {
                save_receipt(
                    &BenchReceipt::new(ReceiptPayload::Endpoint(Box::new(report))),
                    &path,
                )?;
            }
            if !ok {
                bail!("one or more endpoint checks failed");
            }
        }

        Commands::Sweep(args) => {
            let mtp_modes: Vec<bool> = args
                .mtp
                .iter()
                .map(|m| match m.trim().to_ascii_lowercase().as_str() {
                    "on" | "true" | "1" => Ok(true),
                    "off" | "false" | "0" => Ok(false),
                    other => bail!("invalid --mtp value {other:?}; expected off or on"),
                })
                .collect::<Result<_>>()?;
            let cpu_moe_grid: Vec<Option<u32>> = if args.cpu_moe.is_empty() {
                vec![None]
            } else {
                args.cpu_moe.into_iter().map(Some).collect()
            };
            let report = run_sweep(&SweepConfig {
                llama_server_bin: args.llama_server_bin,
                model_path: args.model_path,
                ple_path: args.ple_path,
                alias: args.alias,
                port: args.port,
                ctx_sizes: args.ctx_sizes,
                parallel_slots: args.parallel_slots,
                cpu_moe: cpu_moe_grid,
                moe_cache_mib: args.moe_cache_mib,
                cache_k: args.cache_k,
                cache_v: args.cache_v,
                batch_size: args.batch_size,
                ubatch_size: args.ubatch_size,
                mtp_modes,
                extra_args: args.extra_args,
                max_vram_mib: args.max_vram_mib,
                max_gtt_spill_mib: args.max_gtt_spill_mib,
                gpu_lock: args.gpu_lock,
                unload_url: args.unload_url,
                prompt_tokens: args.prompt_tokens,
                max_tokens: args.max_tokens,
                context_probes: args.context_probe,
                run_gates: !args.no_gates,
                reasoning_effort: args.reasoning_effort,
                pci_filter: args.pci,
                startup_timeout_secs: args.startup_timeout_secs,
                request_timeout_secs: args.request_timeout_secs,
            })
            .await?;
            println!("{}", render_sweep_markdown(&report));
            let any_passed = report.candidates.iter().any(|c| c.passed);
            if let Some(path) = args.out {
                save_receipt(&BenchReceipt::new(ReceiptPayload::Sweep(report)), &path)?;
            }
            if !any_passed {
                bail!("no sweep candidate passed");
            }
        }

        Commands::Compare { left, right } => {
            let l = load_receipt(&left)?;
            let r = load_receipt(&right)?;
            println!("{}", render_compare_markdown(&l, &r)?);
        }
    }
    Ok(())
}
