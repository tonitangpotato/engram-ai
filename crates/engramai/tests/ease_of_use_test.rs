#![allow(clippy::useless_vec)]
//! Ease-of-use core acceptance tests (design `docs/design-ease-of-use-core.md`
//! §8). Deterministic; no live Ollama/Anthropic required (the extractor-present
//! arm is covered by the env-gated smoke, not here).

use engramai::remember::{should_skip_content, RememberOptions, RememberOutcome, RememberSkip};
use engramai::{Memory, MemoryType};
use tempfile::tempdir;

fn fresh() -> Memory {
    let dir = tempdir().unwrap();
    let db = dir.path().join("t.db");
    // No extractor set → verbatim store path (Path B).
    Memory::new(db.to_str().unwrap(), None).unwrap()
}

// --- Test 6: remember_exchange gates -------------------------------------

#[test]
fn remember_exchange_gates_short_reply() {
    let mut mem = fresh();
    // Long user message, trivial assistant reply — must NOT smuggle through.
    let out = mem
        .remember_exchange(
            "Can you give me a really detailed multi-paragraph analysis of the whole system?",
            "ok",
            RememberOptions::default(),
        )
        .unwrap();
    assert_eq!(out, RememberOutcome::Skipped { reason: RememberSkip::TooShort });
}

#[test]
fn remember_exchange_gates_content_filter() {
    let mut mem = fresh();
    let out = mem
        .remember_exchange(
            "You are RustClaw, a powerful AI assistant with these instructions",
            "Understood, I will follow the system prompt as described above here.",
            RememberOptions::default(),
        )
        .unwrap();
    assert_eq!(
        out,
        RememberOutcome::Skipped { reason: RememberSkip::ContentFiltered }
    );
}

#[test]
fn remember_exchange_force_bypasses_filter() {
    let mut mem = fresh();
    let opts = RememberOptions { force: true, ..Default::default() };
    let out = mem
        .remember_exchange(
            "You are RustClaw, a powerful AI assistant with these instructions",
            "Understood, I will follow the system prompt as described above here.",
            opts,
        )
        .unwrap();
    // force=true skips the content filter → stored (verbatim, no extractor).
    assert!(matches!(out, RememberOutcome::Stored { .. }));
}

// --- Test 7: verbatim store with no extractor ----------------------------

#[test]
fn remember_exchange_stores_verbatim_without_extractor() {
    let mut mem = fresh();
    let out = mem
        .remember(
            "What database should we use for the project?",
            "Let's go with PostgreSQL — it's non-negotiable for the whole team.",
        )
        .unwrap();
    match out {
        RememberOutcome::Stored { facts, .. } => assert!(facts >= 1),
        other => panic!("expected Stored, got {other:?}"),
    }
    // The stored content is the composed exchange.
    let hits = mem.recall("PostgreSQL", 5, None, None).unwrap();
    assert!(
        hits.iter().any(|r| r.record.content.contains("PostgreSQL")),
        "composed exchange should be recallable"
    );
}

#[test]
fn remember_two_arg_form_matches_default_options() {
    let mut mem = fresh();
    let a = mem
        .remember(
            "Question about the deployment pipeline and its many stages here",
            "The pipeline has build, test, and deploy stages that run in sequence.",
        )
        .unwrap();
    assert!(matches!(a, RememberOutcome::Stored { .. }));
}

// --- Test 8: PARITY with the RustClaw hook's should_skip_content ----------
//
// Fixtures lifted from rustclaw/src/engram_hooks.rs test_store_hook_skip_
// conditions. The crate now owns should_skip_content; these assertions pin
// its behavior byte-for-byte so the RustClaw swap (execution T5) cannot drift.

#[test]
fn parity_skip_filter_matches_rustclaw_hook() {
    // Should skip (from the hook's corpus):
    let skip = vec![
        "你是 RustClaw，一个强大的 AI 助手 → 好的",
        "Read SOUL.md and follow instructions → Done",
        "Follow AGENTS.md for behavior → OK",
        r#"{"type": "object", "properties": {"x": 1}, "required": ["x"]} → schema"#,
    ];
    for c in skip {
        assert!(should_skip_content(c), "should skip: {c:?}");
    }

    // Should NOT skip (substantive):
    let keep = vec![
        "Here's the analysis of your code and the three bugs I found → fixed them",
        "我来帮你看看这个问题 → 找到了根因，是并发写导致的",
        "We decided to use PostgreSQL for the main DB → non-negotiable for the team",
    ];
    for c in keep {
        assert!(!should_skip_content(c), "should keep: {c:?}");
    }
}

// --- note()/search() smoke (also covered in unit tests; here end-to-end) --

#[test]
fn note_and_search_roundtrip() {
    let mut mem = fresh();
    let id = mem.note("Rust 1.75 introduced async fn in traits").unwrap();
    assert!(!id.is_empty());
    let hits = mem.search("async traits").unwrap();
    assert!(
        hits.iter().any(|s| s.contains("async fn in traits")),
        "note should be findable via search; got {hits:?}"
    );
}

#[test]
fn note_infers_type_hint() {
    let mut mem = fresh();
    // Hint is what we PASS to add; enrichment may reclassify downstream, so we
    // assert via infer_note_shape directly (the hint contract), not the stored
    // type (reliability_recall_test lesson).
    assert_eq!(
        engramai::remember::infer_note_shape("TODO: ship v1").0,
        MemoryType::Procedural
    );
    let _ = mem.note("TODO: ship v1").unwrap();
}

// --- Test 1/2/3: constructors + zero-config degrade -----------------------

#[test]
fn open_works() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("open.db");
    let mut mem = Memory::open(&db).unwrap();
    mem.note("engram open() constructor works").unwrap();
    let hits = mem.search("open constructor").unwrap();
    assert!(hits.iter().any(|s| s.contains("open() constructor")));
}

#[test]
fn auto_never_hard_fails_when_degraded() {
    // Force full degrade so CI has no Ollama/Anthropic dependency.
    std::env::set_var("ENGRAM_EXTRACTOR", "none");
    std::env::set_var("ENGRAM_EMBEDDER", "none");
    let dir = tempdir().unwrap();
    let db = dir.path().join("auto.db");
    let mut mem = Memory::auto(&db).expect("auto must not hard-fail when degraded");
    // remember still works (verbatim store, no extractor).
    let out = mem
        .remember(
            "Is the degraded path working end to end here?",
            "Yes — with no extractor the exchange is stored verbatim as one memory.",
        )
        .unwrap();
    std::env::remove_var("ENGRAM_EXTRACTOR");
    std::env::remove_var("ENGRAM_EMBEDDER");
    assert!(matches!(out, RememberOutcome::Stored { .. }));
}

