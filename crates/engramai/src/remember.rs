//! High-level "remember this" primitives (ease-of-use core, GOAL-3 / GOAL-2).
//!
//! This module hosts the intelligence that used to live in
//! `rustclaw/src/engram_hooks.rs`: the content-quality skip filter and the
//! option/outcome types for [`crate::Memory::remember_exchange`]. Moving it
//! into the crate means every host (RustClaw, the `engram` CLI, the MCP
//! server, future Python bindings) shares one definition of "what's worth
//! remembering" — the write-side of ISS-248.
//!
//! Design: `docs/design-ease-of-use-core.md` §5.

use crate::types::MemoryType;

/// Options for [`crate::Memory::remember_exchange`].
///
/// Construct with [`RememberOptions::default`] for the common case, or set
/// fields for multi-agent isolation / provenance / importance tuning.
#[derive(Debug, Clone)]
pub struct RememberOptions {
    /// Namespace for multi-agent isolation. `None` → `"default"`.
    pub namespace: Option<String>,
    /// Base importance if the extractor does not override it.
    pub importance: f64,
    /// Source tag written on stored memories.
    pub source: String,
    /// Bypass the content-quality pre-filter (rarely needed).
    pub force: bool,
}

impl Default for RememberOptions {
    fn default() -> Self {
        Self {
            namespace: None,
            importance: 0.5,
            source: "auto".to_string(),
            force: false,
        }
    }
}

/// Result of a [`crate::Memory::remember_exchange`] call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RememberOutcome {
    /// The exchange was stored. `facts` = number of extraction results
    /// (may exceed newly-inserted rows when dedup merges into existing
    /// memories); `emotions` = number of emotional-valence signals recorded.
    Stored { facts: usize, emotions: usize },
    /// Nothing was stored; `reason` says why.
    Skipped { reason: RememberSkip },
}

/// Why a [`crate::Memory::remember_exchange`] call stored nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RememberSkip {
    /// The assistant reply was too short to be memory-worthy (< 20 chars).
    TooShort,
    /// The content matched the operational-noise pre-filter.
    ContentFiltered,
    /// The extractor itself judged the content not memory-worthy.
    ExtractorSkipped,
}

/// Infer a `(MemoryType, importance)` shape for a bare [`crate::Memory::note`]
/// call. Deliberately a fast, offline heuristic — `note` must be instant. The
/// smart-classification path is the extractor (via `remember_exchange`); this
/// hint is only a hint and may be reclassified by downstream enrichment (same
/// semantics as the `memory_type_hint` on `add`).
pub fn infer_note_shape(text: &str) -> (MemoryType, f64) {
    let t = text.trim();
    let lower = t.to_lowercase();

    // Imperative / TODO shape → Procedural.
    if lower.starts_with("todo")
        || lower.contains("remember to")
        || lower.contains("don't forget")
        || lower.contains("记得")
        || lower.contains("别忘")
        || lower.contains("待办")
    {
        return (MemoryType::Procedural, 0.6);
    }

    // First-person preference → Opinion.
    if lower.starts_with("i prefer")
        || lower.starts_with("i like")
        || lower.starts_with("i hate")
        || lower.starts_with("i think")
        || lower.contains("我觉得")
        || lower.contains("我喜欢")
        || lower.contains("我讨厌")
        || lower.contains("我认为")
    {
        return (MemoryType::Opinion, 0.5);
    }

    // Causal connective → Causal.
    if lower.contains("because")
        || lower.contains("therefore")
        || lower.contains("导致")
        || lower.contains("因为")
        || lower.contains("所以")
    {
        return (MemoryType::Causal, 0.5);
    }

    // Interrogative → Episodic (a question captured as an event).
    if t.ends_with('?') || t.ends_with('？') {
        return (MemoryType::Episodic, 0.4);
    }

    // Default → Factual.
    (MemoryType::Factual, 0.5)
}

/// Content-quality pre-filter: `true` = skip (operational noise, not a
/// memory). Moved verbatim from `rustclaw/src/engram_hooks.rs` so the crate
/// owns the contract; the RustClaw-workspace-specific literals (SOUL.md,
/// heartbeat, TELEGRAM headers) are harmless in other workspaces and kept so
/// the RustClaw hook's behavior is preserved byte-for-byte (parity test,
/// design §8 test 8).
pub fn should_skip_content(content: &str) -> bool {
    // --- Group 1: System instruction patterns ---
    // These are injected system prompts / identity docs, not real conversations.
    if content.contains("你是 RustClaw") || content.contains("You are RustClaw") {
        return true;
    }
    if content.contains("Read SOUL.md")
        || content.contains("Read AGENTS.md")
        || content.contains("Read USER.md")
        || content.contains("Read MEMORY.md")
    {
        return true;
    }
    if content.contains("Follow AGENTS.md") || content.contains("Follow SOUL.md") {
        return true;
    }
    if content.contains("IDENTITY.md")
        && (content.contains("Who Am I") || content.contains("Who I Am"))
    {
        return true;
    }
    // Content that starts with known system doc headers
    let trimmed_start = content.trim_start();
    if trimmed_start.starts_with("# SOUL.md")
        || trimmed_start.starts_with("# AGENTS.md")
        || trimmed_start.starts_with("# USER.md")
        || trimmed_start.starts_with("# TOOLS.md")
        || trimmed_start.starts_with("# IDENTITY.md")
        || trimmed_start.starts_with("# MEMORY.md")
    {
        return true;
    }

    // --- Group 2: Tool call format descriptions ---
    // XML tool schemas and JSON schema fragments — structural noise, not memories.
    if content.contains("antml:function_calls")
        || content.contains("antml:invoke")
        || content.contains("antml:parameter")
    {
        return true;
    }
    if content.contains(r#""type": "object""#)
        && content.contains(r#""properties""#)
        && content.contains(r#""required""#)
    {
        return true;
    }

    // --- Group 3: Template status reports with no substance ---
    // Ultra-short operational boilerplate that carries zero useful information.
    if content.len() < 100 {
        if content.contains("所有系统正常")
            || content.contains("所有测试通过")
            || content.contains("无新 commit")
        {
            return true;
        }
    }
    // Pure operational metric line with nothing else worth storing.
    // e.g. "Disk: 42GB free" as the ONLY substantive content.
    {
        let disk_re = regex::Regex::new(r"^Disk:\s*\d+GB free$").unwrap();
        let is_only_disk = content.trim().split('→').all(|segment| {
            segment.trim().lines().all(|line| {
                let l = line.trim();
                l.is_empty() || disk_re.is_match(l)
            })
        });
        if is_only_disk && content.contains("Disk:") {
            return true;
        }
    }

    // --- Group 4: Agent self-description / role assignment ---
    // Runtime context injection blocks that get prepended to every request.
    if content.contains("You are an AI assistant") && content.contains("running on RustClaw") {
        return true;
    }
    if content.contains("Current time:")
        && content.contains("Workspace:")
        && content.contains("Runtime:")
    {
        return true;
    }

    // --- Group 5: Trivial Q&A with no informational value ---
    // Single-punctuation questions with filler responses — pure noise.
    {
        // Pattern: "？ → 嗯？怎么了" or "? → What's up?"
        // The user sent a single "?" and we replied with a non-answer.
        let parts: Vec<&str> = content.splitn(2, '→').collect();
        if parts.len() == 2 {
            let user_part = parts[0].trim();
            let agent_part = parts[1].trim();
            // User part is just punctuation/emoji (possibly with [TELEGRAM...] header)
            let user_text = if let Some(idx) = user_part.rfind("]\n") {
                user_part[idx + 2..].trim()
            } else if let Some(idx) = user_part.rfind("] ") {
                user_part[idx + 2..].trim()
            } else {
                user_part
            };
            // If user sent only punctuation/single-char and response is short filler
            if user_text.len() <= 6
                && user_text.chars().all(|c| "？?!！.。…👍👌🫡ok".contains(c))
                && agent_part.len() < 100
            {
                return true;
            }
        }
    }

    // --- Group 6: Heartbeat noise that leaked through ---
    // Heartbeat reports with no actual findings or decisions.
    if content.contains("Heartbeat") || content.contains("heartbeat") || content.contains("🫀") {
        // Only skip if it's a routine check with no real content.
        // Keep heartbeats that found actual issues.
        let has_real_finding = content.contains("🔴")
            || content.contains("critical")
            || content.contains("failure")
            || content.contains("failing")
            || content.contains("error")
            || content.contains("broke")
            || content.contains("fixed")
            || content.contains("decision")
            || content.contains("TODO");
        if !has_real_finding && content.len() < 500 {
            return true;
        }
    }

    // --- Group 7: Duplicate identity facts ---
    // "用户名为 alice" / duplicate identity — these are in USER.md/IDENTITY.md already.
    if content.len() < 100 {
        if content.contains("用户昵称为")
            || content.contains("Telegram用户名为")
            || content.contains("Telegram ID")
            || content.contains("自称名字为")
            || content.contains("用户正在测试")
            || content.contains("用户要求查看")
        {
            return true;
        }
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn infer_note_shape_classifies_by_shape() {
        assert_eq!(infer_note_shape("TODO: ship the release").0, MemoryType::Procedural);
        assert_eq!(infer_note_shape("remember to water the plants").0, MemoryType::Procedural);
        assert_eq!(infer_note_shape("I prefer PostgreSQL over MySQL").0, MemoryType::Opinion);
        assert_eq!(infer_note_shape("我觉得这个方案更好").0, MemoryType::Opinion);
        assert_eq!(
            infer_note_shape("the build failed because the cache was stale").0,
            MemoryType::Causal
        );
        assert_eq!(infer_note_shape("what database should we use?").0, MemoryType::Episodic);
        assert_eq!(
            infer_note_shape("Rust 1.75 introduced async fn in traits").0,
            MemoryType::Factual
        );
    }

    #[test]
    fn infer_note_shape_importance_in_range() {
        for s in [
            "TODO x",
            "I like x",
            "x because y",
            "x?",
            "plain fact",
        ] {
            let (_, imp) = infer_note_shape(s);
            assert!((0.0..=1.0).contains(&imp), "importance out of range for {s:?}");
        }
    }

    #[test]
    fn skip_filter_drops_system_docs_and_schemas() {
        assert!(should_skip_content("You are RustClaw, an AI agent"));
        assert!(should_skip_content("# SOUL.md\n\nWho You Are"));
        assert!(should_skip_content(
            r#"{"type": "object", "properties": {}, "required": []}"#
        ));
        assert!(should_skip_content("Please Read AGENTS.md before starting"));
    }

    #[test]
    fn skip_filter_keeps_substantive_content() {
        assert!(!should_skip_content(
            "We decided to use PostgreSQL for the main DB — non-negotiable for the team."
        ));
        assert!(!should_skip_content(
            "The LoCoMo benchmark hit 77.9% accuracy; the main bottleneck is temporal reasoning."
        ));
    }

    #[test]
    fn skip_filter_drops_trivial_qa() {
        assert!(should_skip_content("？ → 嗯？怎么了"));
        assert!(should_skip_content("ok → Got it, anything else?"));
    }

    #[test]
    fn skip_filter_keeps_heartbeat_with_findings() {
        // A heartbeat that found a real problem must NOT be skipped.
        assert!(!should_skip_content(
            "🫀 Heartbeat: 🔴 critical — the trader engine failed to reconcile positions"
        ));
        // A routine empty heartbeat IS skipped.
        assert!(should_skip_content("🫀 Heartbeat: all quiet, nothing to report"));
    }
}
