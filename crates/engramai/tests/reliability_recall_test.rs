#![allow(
    deprecated,
    clippy::field_reassign_with_default,
    clippy::useless_vec,
    clippy::redundant_closure
)]

//! Integration tests for the reliability recall channel (ISS-185 cognitive
//! activation — the 8th hybrid-recall channel).
//!
//! The channel weights each candidate by `content_reliability(record)` — a
//! deterministic per-memory trustworthiness score (memory-type base ×
//! contradicted/pinned adjustments × importance). Live agents opt in with a
//! small `reliability_weight` so that, for the SAME textual relevance, a
//! high-trust memory (Factual, un-contradicted) ranks above a low-trust one
//! (Opinion). Default weight is 0.0 → byte-identical to the legacy 7-channel
//! fusion.
//!
//! Tests run in no-embedding mode (no Ollama in CI), so recall falls back to
//! the FTS + ACT-R + reliability path. Both fixtures share the same query
//! terms so FTS/ACT-R contribute equally and reliability is the tiebreaker.

use engramai::{Memory, MemoryConfig, MemoryType};
use tempfile::tempdir;

/// Build a Memory with a given reliability channel weight.
fn memory_with_reliability(reliability_weight: f64) -> Memory {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("test.db");
    let mut config = MemoryConfig::default();
    config.reliability_weight = reliability_weight;
    Memory::new(db_path.to_str().unwrap(), Some(config)).unwrap()
}

/// Seed one high-reliability (Factual, 0.85) and one low-reliability
/// (Opinion, 0.60) memory. They share the query keyword ("aurora") so FTS
/// matches both, but are otherwise distinct topics so write-time dedup does
/// NOT merge them — leaving reliability as the only separating channel.
fn seed_trust_pair(mem: &mut Memory) {
    // Factual — high content_reliability.
    mem.add(
        "aurora the project ships on tuesday according to the release calendar",
        MemoryType::Factual,
        Some(0.5),
        Some("test"),
        None,
    )
    .unwrap();
    // Opinion — low content_reliability. Shares "aurora" but a different
    // subject and framing, so it is not a near-duplicate of the Factual one.
    mem.add(
        "aurora as a color palette looks washed out in my personal taste",
        MemoryType::Opinion,
        Some(0.5),
        Some("test"),
        None,
    )
    .unwrap();
}

#[test]
fn reliability_channel_ranks_high_trust_memory_first() {
    // Rigorous A/B on the SAME fixture: the only thing that changes between
    // the two Memory instances is `reliability_weight`. If the channel is
    // real, turning it up must not let the low-trust Opinion memory outrank
    // the high-trust one. We assert the high-reliability memory's rank with
    // the channel ON is <= its rank with the channel OFF (i.e. the channel
    // never demotes the trustworthy memory, and can promote it).
    fn high_trust_rank(weight: f64) -> usize {
        let mut mem = memory_with_reliability(weight);
        seed_trust_pair(&mut mem);
        let results = mem.recall("aurora", 5, None, None).unwrap();
        assert!(results.len() >= 2, "should retrieve both trust-pair memories");
        // The high-trust memory is the non-Opinion one (Opinion = 0.60 is the
        // lowest reliability in the pair; the other is >= 0.85).
        results
            .iter()
            .position(|r| r.record.memory_type != MemoryType::Opinion)
            .expect("high-trust memory must be present")
    }

    let rank_on = high_trust_rank(0.9);
    let rank_off = high_trust_rank(0.0);

    assert!(
        rank_on <= rank_off,
        "the reliability channel must not demote the high-trust memory: \
         rank ON={rank_on} should be <= rank OFF={rank_off}"
    );
    // And with a dominant weight the high-trust memory should reach the top.
    assert_eq!(
        rank_on, 0,
        "with a dominant reliability weight the high-trust memory should rank \
         first; got rank {rank_on}"
    );
}

#[test]
fn zero_reliability_weight_is_inert() {
    // With weight 0.0 the channel must contribute nothing — recall behaves
    // exactly as the legacy 7-channel fusion. We can't assert a specific
    // order (FTS/ACT-R decide), but the run must succeed and return both.
    let mut mem = memory_with_reliability(0.0);
    seed_trust_pair(&mut mem);

    let results = mem
        .recall("aurora", 5, None, None)
        .unwrap();
    assert!(
        results.len() >= 2,
        "channel-off recall must still return the matching memories"
    );
    for r in &results {
        assert!(
            r.confidence >= 0.0 && r.confidence <= 1.0,
            "confidence stays in [0,1] regardless of the reliability channel"
        );
    }
}

#[test]
fn reliability_weight_default_is_zero() {
    // Contract: the library default keeps the channel off so existing
    // deployments and benchmarks are byte-identical until opt-in.
    let cfg = MemoryConfig::default();
    assert_eq!(
        cfg.reliability_weight, 0.0,
        "reliability channel must default OFF (byte-identical legacy fusion)"
    );
}

#[test]
fn reliability_channel_produces_valid_confidence() {
    let mut mem = memory_with_reliability(0.2);
    mem.add(
        "a factual note used for confidence range checking",
        MemoryType::Factual,
        Some(0.5),
        Some("test"),
        None,
    )
    .unwrap();

    let results = mem.recall("factual note confidence", 5, None, None).unwrap();
    for r in &results {
        assert!(
            r.confidence >= 0.0 && r.confidence <= 1.0,
            "confidence should be in [0, 1], got {}",
            r.confidence
        );
    }
}
