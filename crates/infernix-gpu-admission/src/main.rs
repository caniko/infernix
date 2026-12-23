use anyhow::Result;
use clap::Parser;
use infernix_gpu_admission::Cli;

fn main() -> Result<std::process::ExitCode> {
    let code = u8::try_from(Cli::parse().run()?)?;
    Ok(std::process::ExitCode::from(code))
}
