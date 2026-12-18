//! Deterministic code-shaped prompt corpus generator and file loader.

use std::fs;
use std::path::Path;

use anyhow::{Context, Result};

/// Average characters per token for Rust/Nix source code on Qwen/BPE tokenizers.
const CHARS_PER_TOKEN: f64 = 3.6;

/// Load a prompt corpus from a file, or synthesize a deterministic Rust/Nix
/// code corpus sized to approximately `target_tokens` tokens.
pub fn load_or_generate(
    corpus_file: Option<&Path>,
    target_tokens: usize,
    seed: u64,
) -> Result<String> {
    if let Some(path) = corpus_file {
        let content = fs::read_to_string(path)
            .with_context(|| format!("read corpus file {}", path.display()))?;
        return Ok(content);
    }
    Ok(generate_code_corpus(target_tokens, seed))
}

/// Generate a deterministic, realistic Rust/Nix source corpus sized to
/// approximately `target_tokens` tokens without repetitive degenerate lines.
pub fn generate_code_corpus(target_tokens: usize, seed: u64) -> String {
    let target_chars = ((target_tokens as f64) * CHARS_PER_TOKEN).round() as usize;
    let mut out = String::with_capacity(target_chars + 1024);
    out.push_str("// Synthetic deterministic repository snapshot for inference benchmarking.\n");

    let mut state = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut idx: usize = 0;

    while out.len() < target_chars {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let budget_mib = 1024 + ((state >> 32) as usize % 20480);
        let timeout_ms = 250 + ((state >> 16) as usize % 4500);
        let slot_count = 1 + ((state >> 8) as usize % 4);
        let quant = match (state >> 4) % 4 {
            0 => "q8_0",
            1 => "q4_0",
            2 => "iq4_xs",
            _ => "q5_k_m",
        };
        out.push_str(&format!(
            "\n/// Module node_{idx}: admission & cache shard controller.\n\
             pub struct ShardPolicy{idx} {{\n\
                 pub name: &'static str,\n\
                 pub budget_mib: usize,\n\
                 pub timeout_ms: u64,\n\
                 pub slots: usize,\n\
                 pub quant: &'static str,\n\
             }}\n\
             impl ShardPolicy{idx} {{\n\
                 pub fn default_policy() -> Self {{\n\
                     Self {{ name: \"node_{idx}\", budget_mib: {budget_mib}, timeout_ms: {timeout_ms}, slots: {slot_count}, quant: \"{quant}\" }}\n\
                 }}\n\
                 pub fn admits(&self, free_mib: usize, active_holds: usize) -> bool {{\n\
                     active_holds == 0 && free_mib >= self.budget_mib && self.slots > 0\n\
                 }}\n\
             }}\n"
        ));
        idx += 1;
    }

    if out.len() > target_chars {
        let mut cut = target_chars;
        while cut > 0 && !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out.truncate(cut);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_deterministic_sized_corpus() {
        let a = generate_code_corpus(1000, 42);
        let b = generate_code_corpus(1000, 42);
        let c = generate_code_corpus(1000, 99);
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert!(a.len() >= 3400 && a.len() <= 3700, "len={}", a.len());
    }
}
