//! Zero-config extractor/embedder resolution for [`crate::Memory::auto`]
//! (ease-of-use core, GOAL-4). Design `docs/design-ease-of-use-core.md` §3.
//!
//! Resolution order:
//!   1. `ENGRAM_EXTRACTOR` env (`ollama:MODEL` | `anthropic:MODEL` | `none`).
//!   2. Else probe a local Ollama (`:11434`, 300 ms timeout) and pick a model.
//!   3. Else degrade to no extractor (verbatim store), with a one-time note.
//!
//! Embeddings are already probed-and-degraded inside `Memory::new`
//! (memory.rs), so this only adds an `ENGRAM_EMBEDDER` override.

use crate::extractor::{AnthropicExtractor, MemoryExtractor, OllamaExtractor};
use crate::embeddings::EmbeddingConfig;

/// Outcome of auto-resolution, consumed by [`crate::Memory::auto`].
pub(crate) struct AutoConfig {
    pub extractor: Option<Box<dyn MemoryExtractor>>,
    /// Only set when `ENGRAM_EMBEDDER` overrides the default.
    pub embedding_override: Option<EmbeddingConfig>,
    /// One-time messages to print to stderr at construction.
    pub notes: Vec<String>,
}

const OLLAMA_HOST: &str = "http://127.0.0.1:11434";
/// Extractor model preference order when probing (first installed wins).
const EXTRACTOR_PREF: &[&str] = &["llama3.2:3b", "llama3.1", "llama3", "qwen2.5"];

/// Resolve the auto configuration from environment + local probing.
pub(crate) fn resolve_auto_config() -> AutoConfig {
    let mut notes = Vec::new();
    let extractor = resolve_extractor(&mut notes);
    let embedding_override = resolve_embedding_override(&mut notes);
    AutoConfig { extractor, embedding_override, notes }
}

fn resolve_extractor(notes: &mut Vec<String>) -> Option<Box<dyn MemoryExtractor>> {
    // 1. Env wins.
    if let Ok(spec) = std::env::var("ENGRAM_EXTRACTOR") {
        let spec = spec.trim();
        if spec.eq_ignore_ascii_case("none") {
            return None;
        }
        if let Some(model) = spec.strip_prefix("ollama:") {
            return Some(Box::new(OllamaExtractor::new(model.trim())));
        }
        if let Some(model) = spec.strip_prefix("anthropic:") {
            return build_anthropic(model.trim(), notes);
        }
        notes.push(format!(
            "engram: unrecognized ENGRAM_EXTRACTOR={spec:?} (use ollama:MODEL, \
             anthropic:MODEL, or none) — falling back to auto-probe"
        ));
    }

    // 2. Probe local Ollama.
    match probe_ollama_models() {
        Some(installed) if !installed.is_empty() => {
            let model = pick_extractor_model(&installed);
            Some(Box::new(OllamaExtractor::new(&model)))
        }
        _ => {
            // 3. Degrade.
            notes.push(
                "engram: no extractor configured — storing verbatim. Set \
                 ENGRAM_EXTRACTOR=ollama:llama3.2:3b (or run Ollama) for smart \
                 extraction."
                    .to_string(),
            );
            None
        }
    }
}

fn build_anthropic(model: &str, notes: &mut Vec<String>) -> Option<Box<dyn MemoryExtractor>> {
    if let Ok(token) = std::env::var("ANTHROPIC_AUTH_TOKEN") {
        let cfg = crate::extractor::AnthropicExtractorConfig {
            model: model.to_string(),
            ..Default::default()
        };
        return Some(Box::new(AnthropicExtractor::with_config(&token, true, cfg)));
    }
    if let Ok(key) = std::env::var("ANTHROPIC_API_KEY") {
        let cfg = crate::extractor::AnthropicExtractorConfig {
            model: model.to_string(),
            ..Default::default()
        };
        return Some(Box::new(AnthropicExtractor::with_config(&key, false, cfg)));
    }
    notes.push(
        "engram: ENGRAM_EXTRACTOR=anthropic:* but neither ANTHROPIC_AUTH_TOKEN \
         nor ANTHROPIC_API_KEY is set — storing verbatim."
            .to_string(),
    );
    None
}

fn resolve_embedding_override(notes: &mut Vec<String>) -> Option<EmbeddingConfig> {
    let spec = std::env::var("ENGRAM_EMBEDDER").ok()?;
    let spec = spec.trim();
    if spec.eq_ignore_ascii_case("none") {
        // Point at an unreachable host so Memory::new's `is_available()` probe
        // fails fast and embeddings degrade to FTS+ACT-R.
        let mut cfg = EmbeddingConfig::ollama("nomic-embed-text", 768);
        cfg.host = "http://127.0.0.1:1".to_string();
        return Some(cfg);
    }
    // Form: ollama:MODEL:DIM
    if let Some(rest) = spec.strip_prefix("ollama:") {
        let mut parts = rest.rsplitn(2, ':');
        let dim_str = parts.next().unwrap_or("");
        let model = parts.next().unwrap_or("");
        match (model.is_empty(), dim_str.parse::<usize>()) {
            (false, Ok(dim)) => return Some(EmbeddingConfig::ollama(model, dim)),
            _ => notes.push(format!(
                "engram: bad ENGRAM_EMBEDDER={spec:?} (want ollama:MODEL:DIM) — \
                 using default embedder"
            )),
        }
    } else {
        notes.push(format!(
            "engram: unrecognized ENGRAM_EMBEDDER={spec:?} — using default embedder"
        ));
    }
    None
}

/// Probe the local Ollama `/api/tags`. Returns installed model names, or
/// `None` if Ollama is unreachable within the timeout. Bounded to 300 ms so a
/// fresh-machine `auto()` is never slow.
fn probe_ollama_models() -> Option<Vec<String>> {
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_millis(300))
        .build()
        .ok()?;
    let resp = client.get(format!("{OLLAMA_HOST}/api/tags")).send().ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let json: serde_json::Value = resp.json().ok()?;
    let models = json.get("models")?.as_array()?;
    Some(
        models
            .iter()
            .filter_map(|m| m.get("name")?.as_str().map(|s| s.to_string()))
            .collect(),
    )
}

/// Pick an extractor model from the installed set: first preference-list hit,
/// else the first non-embedding model, else the first model.
fn pick_extractor_model(installed: &[String]) -> String {
    for pref in EXTRACTOR_PREF {
        if let Some(hit) = installed.iter().find(|m| m.starts_with(pref)) {
            return hit.clone();
        }
    }
    installed
        .iter()
        .find(|m| !m.contains("embed"))
        .or_else(|| installed.first())
        .cloned()
        .unwrap_or_else(|| "llama3.2:3b".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_prefers_pref_list() {
        let installed = vec![
            "nomic-embed-text:latest".to_string(),
            "llama3.2:3b".to_string(),
            "qwen2.5:7b".to_string(),
        ];
        assert_eq!(pick_extractor_model(&installed), "llama3.2:3b");
    }

    #[test]
    fn pick_skips_embedding_models() {
        let installed = vec!["nomic-embed-text:latest".to_string(), "mistral:7b".to_string()];
        assert_eq!(pick_extractor_model(&installed), "mistral:7b");
    }

    #[test]
    fn env_none_disables_extractor() {
        // Serialize env access: set, resolve, unset.
        std::env::set_var("ENGRAM_EXTRACTOR", "none");
        let mut notes = Vec::new();
        let ex = resolve_extractor(&mut notes);
        std::env::remove_var("ENGRAM_EXTRACTOR");
        assert!(ex.is_none(), "ENGRAM_EXTRACTOR=none must yield no extractor");
    }

    #[test]
    fn embedder_none_points_at_dead_host() {
        std::env::set_var("ENGRAM_EMBEDDER", "none");
        let mut notes = Vec::new();
        let cfg = resolve_embedding_override(&mut notes);
        std::env::remove_var("ENGRAM_EMBEDDER");
        let cfg = cfg.expect("none yields an override config");
        assert!(cfg.host.contains(":1"), "dead host to force degrade");
    }
}
