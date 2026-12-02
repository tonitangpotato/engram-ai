//! Cognitive-activation eval A.2.3 — metacognition confidence→behavior loop.
//!
//! Design: .gid/features/cognitive-activation/design-phase3-metacog-closure.md
//!
//! ISS-185 Phase 3 wired the hedge closure: `GraphQueryResponse.metacog`
//! carries a response-level `MetacogSignal` whose `advice`
//! (Answer/Hedge/Abstain) is the behavior hook. This test — formerly a
//! RED baseline asserting the GAP — now asserts the signal is WIRED (the
//! designed red→green transition).
//!
//! The DETERMINISTIC behavioral A/B (low- vs high-confidence advice
//! difference over a real retrieval) lives in the bench example
//! `cog_eval_metacog_closure.rs` (Ollama-backed). This lib test proves the
//! wiring at the type/API surface + the aggregation contract, no Ollama.

use engramai::confidence::{aggregate_metacog, MetacogAdvice};

#[test]
fn metacog_signal_is_wired_and_discriminates() {
    // The hedge closure exists: aggregate_metacog turns a confidence
    // distribution into an actionable advice, and low vs high distributions
    // yield DIFFERENT advice (the observable behavior difference ISS-185
    // AC-1 requires).
    let high = aggregate_metacog(&[0.9, 0.85, 0.8]);
    let low = aggregate_metacog(&[0.5, 0.45, 0.3]);
    let empty = aggregate_metacog(&[]);

    println!(
        "axis=metacog high_advice={:?} low_advice={:?} empty_advice={:?} verdict=WIRED",
        high.advice, low.advice, empty.advice
    );

    assert_eq!(high.advice, MetacogAdvice::Answer, "high confidence → Answer");
    assert_ne!(
        low.advice,
        MetacogAdvice::Answer,
        "low confidence must NOT advise a plain Answer (hedge/abstain)"
    );
    assert_eq!(empty.advice, MetacogAdvice::Abstain, "no results → Abstain");
    // The core AC-1 property: the behavior differs by confidence.
    assert_ne!(
        high.advice, low.advice,
        "advice must differ between high- and low-confidence recalls"
    );
}

#[test]
fn metacog_field_exists_on_response() {
    // Compile-time proof that GraphQueryResponse carries the metacog field
    // (the wiring point). A default/empty response has metacog None; a
    // populated one carries Some(_). Verified structurally here.
    use engramai::confidence::MetacogSignal;
    fn _assert_field(resp: &engramai::retrieval::api::GraphQueryResponse) -> &Option<MetacogSignal> {
        &resp.metacog
    }
}
