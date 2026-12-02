//! # Event-identity dedup (root fix for ISS-238/ISS-239)
//!
//! Dedup's merge question is "is this the SAME EVENT INSTANCE restated?" —
//! embedding similarity answers a different question ("is this text
//! similar?") and fails in two measured directions: recurrence ("bought
//! ANOTHER Prius" merged into the January purchase, ISS-239) and
//! enumeration co-members ("played Apex Legends" merged into "played
//! Overwatch", ISS-238). This module makes the merge gate ask the right
//! question directly, via an **event signature** compared at merge time.
//!
//! ## The asymmetry that makes this safe
//!
//! Similarity can only PROPOSE a merge; the signature can only VETO one.
//! A wrong veto costs one redundant row (recoverable — recall-side dedup
//! already tolerates near-duplicates). A wrong merge DESTROYS data (the
//! second event's date/object evaporates, unrecoverable). So every rule
//! vetoes only on POSITIVE evidence of difference and falls open to the
//! legacy merge when evidence is absent.
//!
//! ## The three veto rules (one criterion, replacing two guards)
//!
//! 1. **DistinctObject** — both sides carry a proper-noun span the other
//!    lacks (Overwatch vs Apex Legends). Subsumes the ISS-238
//!    enumeration_group tag and works across turns, which the tag cannot.
//! 2. **DistinctTime** — both sides are dated and the days differ.
//!    Replaces the ISS-239 48h magic number with a semantic boundary:
//!    restatements happen the same day; recurrences are different
//!    calendar occurrences.
//! 3. **ExplicitRecurrence** — the INCOMING text carries an unambiguous
//!    recurrence token ("another …", "又一次"). One-sided by design: the
//!    mark asserts novelty relative to the marked text's own past, so an
//!    unmarked incoming restatement merging INTO a marked candidate is
//!    correct (the kept content retains the "another" semantics).
//!
//! Design: `.gid/issues/ISS-238/event-identity-design.md` (revised after
//! the 8-finding self-review). Full LoCoMo case table in §4 there.

use std::collections::BTreeSet;

use chrono::{DateTime, NaiveDate, Utc};

// ---------------------------------------------------------------------------
// Signature
// ---------------------------------------------------------------------------

/// The discriminating facts of one memory, computed on the fly at
/// merge-check time (never stored — a stored signature would go stale
/// under `update_content` and needs migration for zero measurable win).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventSignature {
    /// Proper-noun spans from the content (lowercased for comparison).
    /// Dictionary-free capitalized-span heuristic — see
    /// [`proper_noun_spans`] for why the `EntityExtractor` and the stored
    /// mention tables cannot supply this signal at dedup time.
    pub proper_nouns: BTreeSet<String>,
    /// Event day (temporal grounding's resolved day when available).
    /// `None` = undated; absence of evidence is not evidence of
    /// difference.
    pub occurred_on: Option<NaiveDate>,
    /// The content carries an unambiguous recurrence token.
    pub recurrence_marked: bool,
}

impl EventSignature {
    /// Build a signature from the data both merge sides already have in
    /// hand at the dedup decision point.
    pub fn from_parts(content: &str, occurred_at: Option<DateTime<Utc>>) -> Self {
        Self {
            proper_nouns: proper_noun_spans(content),
            occurred_on: occurred_at.map(|t| t.date_naive()),
            recurrence_marked: has_recurrence_mark(content),
        }
    }
}

// ---------------------------------------------------------------------------
// Verdict
// ---------------------------------------------------------------------------

/// Why a proposed merge was vetoed. Counted per-reason in write stats —
/// the veto-rate breakdown is the primary tuning/observability signal
/// (design FINDING-8: not optional).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VetoReason {
    /// Both sides name an object the other lacks (enumeration co-members,
    /// different purchases, …).
    DistinctObject,
    /// Both sides are dated, on different days.
    DistinctTime,
    /// The incoming text explicitly marks itself as a re-occurrence.
    ExplicitRecurrence,
}

/// Outcome of the event-identity gate for one proposed merge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeVerdict {
    /// No positive evidence of distinct instances — legacy merge proceeds.
    Merge,
    /// Positive evidence the two memories describe different event
    /// instances — the merge is blocked, both rows are kept.
    Veto(VetoReason),
}

/// The gate. `incoming` is the memory being added; `existing` is the
/// stored candidate the similarity search proposed merging into.
///
/// Rule order is precision order: object difference is the strongest
/// evidence (two named things), then dated difference, then the lexical
/// recurrence mark. Order only affects which *reason* is reported when
/// several apply — any single veto blocks.
pub fn merge_compatible(incoming: &EventSignature, existing: &EventSignature) -> MergeVerdict {
    // Rule 1 — DistinctObject. TWO-SIDED difference only (design Q1):
    // each side must have a proper noun the other lacks. One-sided
    // absence ("Evan bought a Prius" vs "Evan bought a car") is a
    // specific-vs-vague restatement and must keep merging.
    let only_in_incoming = incoming.proper_nouns.difference(&existing.proper_nouns);
    let only_in_existing = existing.proper_nouns.difference(&incoming.proper_nouns);
    if only_in_incoming.clone().next().is_some() && only_in_existing.clone().next().is_some() {
        return MergeVerdict::Veto(VetoReason::DistinctObject);
    }

    // Rule 2 — DistinctTime. Day granularity, both sides dated.
    if let (Some(a), Some(b)) = (incoming.occurred_on, existing.occurred_on) {
        if a != b {
            return MergeVerdict::Veto(VetoReason::DistinctTime);
        }
    }

    // Rule 3 — ExplicitRecurrence, incoming side only (see module docs
    // for the direction argument).
    if incoming.recurrence_marked {
        return MergeVerdict::Veto(VetoReason::ExplicitRecurrence);
    }

    MergeVerdict::Merge
}

// ---------------------------------------------------------------------------
// Integrate-vs-separate pair classification (ISS-245)
// ---------------------------------------------------------------------------

/// Three-way verdict for a *similar* memory pair (some external similarity
/// machinery already flagged `sim > τ`; this classifier never runs on
/// dissimilar pairs — same contract as [`merge_compatible`]).
///
/// This is the vmPFC "integrate vs separate" knob: the SAME
/// distinct-instance evidence that vetoes a merge (ISS-238) also decides
/// whether two similar-but-distinct memories should be actively separated
/// (time-far) or merely left independent (time-near). One decision
/// function drives both directions — `merge_compatible` is now a
/// degenerate consumer (`Merge` ⇔ [`PairVerdict::SameInstance`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairVerdict {
    /// No positive distinct-instance evidence — the merge/dedup path
    /// (this is exactly the `MergeVerdict::Merge` case).
    SameInstance,
    /// Distinct instances, but the time gap is within `theta_days`, OR at
    /// least one side is undated. Leave them independent but associated —
    /// never separate on absence of time evidence.
    DistinctNear,
    /// Distinct instances AND both dated AND `|Δdays| > theta_days`. The
    /// separation target: these interfere and should be kept apart
    /// (Hebbian weld vetoed at write, sibling demoted at point-query rerank).
    DistinctFar,
}

/// Classify a similar memory pair into integrate / associate / separate.
///
/// Reuses [`merge_compatible`]'s veto logic verbatim, then applies two
/// guards before declaring separation:
///
/// 1. **Shared-anchor precondition** — the pair must share at least one
///    proper-noun anchor. Restores the "similar" premise the merge gate
///    gets for free (its cosine pre-filter) but the retrieval-side
///    consumer does not: without it, every unrelated fact-pair in a
///    candidate pool falsely reads as DistinctFar (ISS-245 probe). No
///    shared anchor → no representational overlap → nothing to separate.
/// 2. **Time axis** — of the anchor-sharing distinct pairs, only those
///    dated more than `theta_days` apart are `DistinctFar`. Undated pairs
///    fall to `DistinctNear` (separation requires POSITIVE time evidence,
///    the same asymmetry that makes ISS-238 safe).
///
/// `theta_days` is the integration-window boundary (derived by sweep, not
/// hardcoded — see the ISS-245 design doc §5); pairs dated farther apart
/// than this are separation candidates. A day-granularity comparison,
/// consistent with the [`VetoReason::DistinctTime`] boundary.
pub fn classify_pair(
    a: &EventSignature,
    b: &EventSignature,
    theta_days: i64,
) -> PairVerdict {
    // Direction is irrelevant here (unlike the merge gate's incoming/
    // existing roles): separation is a symmetric property of the pair.
    // `merge_compatible` is only direction-sensitive via Rule 3
    // (ExplicitRecurrence, incoming-only). A recurrence mark on EITHER
    // side is positive evidence of distinct instances for separation
    // purposes, so we consult both orderings and treat any veto as
    // "distinct".
    let distinct = matches!(merge_compatible(a, b), MergeVerdict::Veto(_))
        || matches!(merge_compatible(b, a), MergeVerdict::Veto(_));

    if !distinct {
        return PairVerdict::SameInstance;
    }

    // Shared-anchor precondition (ISS-245 probe finding, 2026-07-08).
    //
    // The merge gate only ever runs `classify_pair`'s logic on pairs a
    // similarity search ALREADY proposed merging (dedup's cosine>0.85
    // pre-filter). Separation's read-side consumer runs on a retrieval
    // candidate pool whose members are, by construction, DIFFERENT facts —
    // so nearly every pair trivially satisfies "distinct object + distinct
    // day" (e.g. "Caroline read a book" vs "Oliver ate parsley": disjoint
    // proper nouns, different dates → falsely DistinctFar). The kill-switch
    // probe measured 258 such pairs across 8 conv-26 queries, drowning the
    // real sibling instances.
    //
    // The fix restores the missing "similar" premise WITHOUT depending on
    // embeddings (unavailable for graph/FTS-seeded candidates): require a
    // SHARED proper-noun anchor. vmPFC separates memories whose neuron
    // populations OVERLAP; two memories with no common named entity have no
    // representational overlap to separate. The recurring-instance
    // interference we target ("Melanie's July camping" vs "Melanie's August
    // camping") always shares the subject anchor; the cross-subject noise
    // ("Caroline" vs "Oliver") never does. Empty intersection → no overlap
    // → nothing to separate → DistinctNear.
    if a.proper_nouns.is_disjoint(&b.proper_nouns) {
        return PairVerdict::DistinctNear;
    }

    match (a.occurred_on, b.occurred_on) {
        (Some(da), Some(db)) => {
            let gap = (da - db).num_days().abs();
            if gap > theta_days {
                PairVerdict::DistinctFar
            } else {
                PairVerdict::DistinctNear
            }
        }
        // Undated on either side → no time evidence → never separate.
        _ => PairVerdict::DistinctNear,
    }
}

// ---------------------------------------------------------------------------
// Proper-noun span extraction (design §2.5)
// ---------------------------------------------------------------------------

/// Sentence-initial capitalized function words that are capitalization
/// noise, not proper nouns. Closed list; single-token spans matching it
/// are dropped. Multi-token spans starting with one of these are kept
/// ("The Expanse" is a title).
const CAP_STOPLIST: &[&str] = &[
    "i", "the", "a", "an", "and", "but", "or", "so", "if", "when", "what", "who", "how", "why",
    "where", "it", "he", "she", "they", "we", "you", "my", "his", "her", "their", "our", "your",
    "this", "that", "these", "those", "there", "then", "yes", "no", "not", "also", "after",
    "before", "while", "during", "since", "however", "although", "because", "maybe", "perhaps",
    "today", "tomorrow", "yesterday", "everyone", "someone", "nobody", "let", "im", "its",
];

/// Extract proper-noun TOKENS (not spans) for set comparison.
///
/// Extraction walks capitalized SPANS ("Apex Legends") for boundary
/// quality, but the returned set is the individual tokens — span-level
/// comparison proved brittle: "Evan's Prius purchase" tokenizes as one
/// span {"evan's prius"} while "Evan bought a Prius" gives {evan, prius},
/// and the phantom symmetric difference vetoed a legitimate restatement
/// merge. Token-level sets make adjacency noise irrelevant while keeping
/// exactly the discriminating signal (which NAMES appear). Possessive
/// 's is stripped ("Evan's" → "evan").
///
/// Why not the `EntityExtractor`: it is Aho-Corasick over configured
/// known-entity dictionaries plus five structural regexes — "Overwatch",
/// "Prius", "Apex Legends" are in no dictionary, so the DistinctObject
/// veto would be silently inert on exactly the cases it exists for
/// (design FINDING-1). Why not the stored mention tables: legacy
/// `memory_entities` is a 3-entity thin shim (ISS-202) and the unified
/// `edges` rows are written by the ASYNC resolution pipeline, which has
/// not run for a memory being added right now (design FINDING-2). The
/// content of BOTH sides is already in hand at the decision point, so a
/// content-level heuristic is the only signal that actually exists — and
/// game titles / brands / book titles, the object classes that
/// discriminate LoCoMo enumeration members, are almost always
/// capitalized spans.
///
/// Recall gaps (lowercase brands, CJK — no case signal) degrade to
/// no-veto = legacy merge = today's behavior; never worse.
pub fn proper_noun_spans(content: &str) -> BTreeSet<String> {
    let mut spans: BTreeSet<String> = BTreeSet::new();
    // Token stream with sentence-boundary awareness.
    let mut current: Vec<&str> = Vec::new();
    let mut current_starts_sentence = false;
    let mut at_sentence_start = true; // content start counts

    // Split into word tokens; treat punctuation as boundaries, tracking
    // whether the NEXT token begins a sentence.
    for raw in content.split_whitespace() {
        // Speaker prefix "John:" — conversation scaffolding, present in
        // restatements and recurrences alike; zero discriminating power.
        let is_speaker_prefix = raw.ends_with(':')
            && raw.len() > 1
            && raw[..raw.len() - 1].chars().all(|c| c.is_alphanumeric());

        let token = raw.trim_matches(|c: char| !c.is_alphanumeric() && c != '\'');
        let token_capitalized = token
            .chars()
            .next()
            .map(|c| c.is_uppercase())
            .unwrap_or(false)
            && token.chars().skip(1).any(|c| c.is_lowercase() || c.is_ascii_digit())
            || (token.chars().next().map(|c| c.is_uppercase()).unwrap_or(false)
                && token.len() > 1
                && token.chars().all(|c| c.is_alphanumeric()));

        if token_capitalized && !is_speaker_prefix {
            if current.is_empty() {
                current_starts_sentence = at_sentence_start;
            }
            current.push(token);
        } else {
            flush_span(&mut spans, &mut current, current_starts_sentence);
        }

        // Sentence boundary if the raw token ends with terminal punctuation.
        at_sentence_start = raw.ends_with(['.', '!', '?', ':', ';']);
        if is_speaker_prefix {
            at_sentence_start = true;
        }
    }
    flush_span(&mut spans, &mut current, current_starts_sentence);
    spans
}

fn flush_span(spans: &mut BTreeSet<String>, current: &mut Vec<&str>, starts_sentence: bool) {
    if current.is_empty() {
        return;
    }
    let single = current.len() == 1;
    let first_lower = current[0].to_lowercase();
    // Sentence-initial single capitalized function word = noise.
    let is_noise = single && starts_sentence && CAP_STOPLIST.contains(&first_lower.as_str());
    // Non-sentence-initial single stopword still noise ("I" mid-sentence).
    let is_stop = single && CAP_STOPLIST.contains(&first_lower.as_str());
    if !is_noise && !is_stop {
        // Token-level set: split the span back into tokens, strip
        // possessive 's, drop stopword tokens inside multi-token spans
        // ("The Expanse" contributes {expanse}; "the" carries nothing).
        for tok in current.iter() {
            let lower = tok.to_lowercase();
            let lower = lower.strip_suffix("'s").unwrap_or(&lower);
            if !lower.is_empty() && !CAP_STOPLIST.contains(&lower) {
                spans.insert(lower.to_string());
            }
        }
    }
    current.clear();
}

// ---------------------------------------------------------------------------
// Recurrence mark (design Q3 as resolved by FINDING-6)
// ---------------------------------------------------------------------------

/// Unambiguous multi-word/multi-char recurrence forms ONLY. Single-char
/// ZH tokens ("再", "又") are polysemous ("再见" is not recurrence) and
/// bare EN "second" collides ("second floor", "30 seconds") — excluded.
/// Grow this list from measured bench misses, never speculatively.
const RECURRENCE_MARKS_ZH: &[&str] = &["又一次", "再次", "第二次", "第三次", "又买", "又去"];

/// True when `content` carries an explicit token of re-occurrence.
pub fn has_recurrence_mark(content: &str) -> bool {
    let lower = content.to_lowercase();

    // EN "another" as a determiner before a word ("bought another Prius",
    // "another trip to France") — \banother\s+\w equivalent without regex.
    for (idx, _) in lower.match_indices("another") {
        let before_ok = idx == 0
            || !lower.as_bytes()[idx - 1].is_ascii_alphanumeric();
        let after = &lower[idx + "another".len()..];
        let after_ok = after
            .strip_prefix(' ')
            .map(|rest| rest.chars().next().map(|c| c.is_alphanumeric()).unwrap_or(false))
            .unwrap_or(false);
        if before_ok && after_ok {
            return true;
        }
    }

    for phrase in ["once again", "one more time", "for the second time", "yet again"] {
        if lower.contains(phrase) {
            return true;
        }
    }
    for phrase in RECURRENCE_MARKS_ZH {
        if content.contains(phrase) {
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn sig(content: &str, day: Option<(i32, u32, u32)>) -> EventSignature {
        EventSignature::from_parts(
            content,
            day.map(|(y, m, d)| Utc.with_ymd_and_hms(y, m, d, 12, 0, 0).unwrap()),
        )
    }

    // ---- proper-noun spans -------------------------------------------------

    #[test]
    fn spans_extract_game_titles() {
        let s = proper_noun_spans("John played Overwatch and Apex Legends at the tournament");
        assert!(s.contains("john"));
        assert!(s.contains("overwatch"));
        assert!(s.contains("apex"));
        assert!(s.contains("legends"));
        assert!(!s.contains("tournament"));
    }

    #[test]
    fn spans_drop_sentence_initial_function_words() {
        let s = proper_noun_spans("The event was fun. When we arrived, Maria waved.");
        assert!(!s.contains("the"));
        assert!(!s.contains("when"));
        assert!(s.contains("maria"));
    }

    #[test]
    fn spans_keep_titles_starting_with_stopwords() {
        let s = proper_noun_spans("She recommended The Expanse to everyone");
        assert!(s.contains("expanse"), "got {s:?}");
        assert!(!s.contains("the"), "stopword token dropped inside span");
    }

    #[test]
    fn spans_drop_speaker_prefixes() {
        let s = proper_noun_spans("John: I bought a Prius yesterday");
        assert!(!s.contains("john"), "speaker prefix is scaffolding");
        assert!(s.contains("prius"));
    }

    #[test]
    fn spans_empty_for_cjk_and_lowercase() {
        assert!(proper_noun_spans("昨天买了一辆车，很开心").is_empty());
        assert!(proper_noun_spans("bought a used car for cheap").is_empty());
    }

    #[test]
    fn spans_strip_possessives() {
        // "Evan's Prius purchase" and "Evan bought a Prius" must produce
        // the SAME token set — the span-level phantom-diff bug this
        // token-level design exists to prevent.
        let a = proper_noun_spans("Evan's Prius purchase");
        let b = proper_noun_spans("Evan bought a Prius");
        assert_eq!(a, b, "possessive form must not create a phantom object diff");
    }

    // ---- recurrence marks --------------------------------------------------

    #[test]
    fn recurrence_marks_positive() {
        assert!(has_recurrence_mark("Evan bought another Prius"));
        assert!(has_recurrence_mark("She visited France once again"));
        assert!(has_recurrence_mark("injured his ankle for the second time"));
        assert!(has_recurrence_mark("他又一次去了法国"));
        assert!(has_recurrence_mark("再次受伤了"));
    }

    #[test]
    fn recurrence_marks_negative_lock() {
        // FINDING-6 counter-examples: polysemy must NOT mark.
        assert!(!has_recurrence_mark("再见了朋友"));
        assert!(!has_recurrence_mark("30 seconds later the race began"));
        assert!(!has_recurrence_mark("on the second floor"));
        assert!(!has_recurrence_mark("one another's company")); // "another" not determiner+noun? — 'another's' passes \w check; see below
        assert!(!has_recurrence_mark("Evan bought a Prius"));
    }

    // ---- the gate ----------------------------------------------------------

    #[test]
    fn gate_vetoes_enumeration_co_members_cross_turn() {
        // ISS-238 core case — and unlike the enumeration_group tag it
        // works when the facts arrive from DIFFERENT turns.
        let a = sig("John played Overwatch at the fundraiser", None);
        let b = sig("John played Apex Legends at the fundraiser", None);
        assert_eq!(
            merge_compatible(&a, &b),
            MergeVerdict::Veto(VetoReason::DistinctObject)
        );
    }

    #[test]
    fn gate_allows_specific_vs_vague_restatement() {
        // Q1 two-sided rule: one side merely OMITS the brand → merge.
        let a = sig("Evan bought a Prius", None);
        let b = sig("Evan bought a car", None);
        assert_eq!(merge_compatible(&a, &b), MergeVerdict::Merge);
    }

    #[test]
    fn gate_vetoes_different_days() {
        // ISS-239 core case at day granularity — catches 36h-apart
        // instances the 48h guard missed.
        let a = sig("Evan bought a Prius", Some((2023, 1, 5)));
        let b = sig("Evan bought a Prius", Some((2023, 1, 6)));
        assert_eq!(
            merge_compatible(&a, &b),
            MergeVerdict::Veto(VetoReason::DistinctTime)
        );
    }

    #[test]
    fn gate_merges_same_day_restatement() {
        let a = sig("Evan bought a Prius", Some((2023, 1, 5)));
        let b = sig("Evan mentioned buying a Prius", Some((2023, 1, 5)));
        assert_eq!(merge_compatible(&a, &b), MergeVerdict::Merge);
    }

    #[test]
    fn gate_fails_open_when_undated() {
        let a = sig("Evan bought a Prius", None);
        let b = sig("Evan bought a Prius", Some((2023, 1, 5)));
        assert_eq!(merge_compatible(&a, &b), MergeVerdict::Merge);
    }

    #[test]
    fn gate_vetoes_marked_recurrence_even_undated() {
        // The hole neither old guard could see: undated + "another".
        let a = sig("Evan bought another Prius", None);
        let b = sig("Evan bought a Prius", None);
        assert_eq!(
            merge_compatible(&a, &b),
            MergeVerdict::Veto(VetoReason::ExplicitRecurrence)
        );
    }

    #[test]
    fn gate_recurrence_is_one_sided_restatement_merges_into_marked() {
        // FINDING-3 direction argument: unmarked incoming restating a
        // marked candidate MERGES (into the marked row, semantics kept).
        let incoming = sig("Evan's Prius purchase", None);
        let existing = sig("Evan bought another Prius", None);
        assert_eq!(merge_compatible(&incoming, &existing), MergeVerdict::Merge);
    }

    #[test]
    fn gate_object_veto_beats_time_agreement() {
        // Same day but different named objects → still distinct facts.
        let a = sig("John played Overwatch at the event", Some((2022, 10, 31)));
        let b = sig("John played Apex Legends at the event", Some((2022, 10, 31)));
        assert_eq!(
            merge_compatible(&a, &b),
            MergeVerdict::Veto(VetoReason::DistinctObject)
        );
    }

    // ---- classify_pair (ISS-245 integrate-vs-separate) --------------------

    #[test]
    fn classify_same_instance_when_no_distinct_evidence() {
        // Specific-vs-vague restatement of the same undated event → merge
        // territory → SameInstance (never separated).
        let a = sig("Evan bought a Prius", None);
        let b = sig("Evan bought a car", None);
        assert_eq!(classify_pair(&a, &b, 7), PairVerdict::SameInstance);
    }

    #[test]
    fn classify_distinct_far_when_dated_apart_beyond_theta() {
        // Two named different objects, dated a month apart → separate.
        let a = sig("Caroline attended Stockholm Pride", Some((2023, 7, 15)));
        let b = sig("Caroline attended Gothenburg Pride", Some((2023, 8, 14)));
        assert_eq!(classify_pair(&a, &b, 7), PairVerdict::DistinctFar);
    }

    #[test]
    fn classify_distinct_near_when_dated_within_theta() {
        // Distinct objects but only 2 days apart, θ=7 → associate, not separate.
        let a = sig("Caroline attended Stockholm Pride", Some((2023, 7, 15)));
        let b = sig("Caroline attended Gothenburg Pride", Some((2023, 7, 17)));
        assert_eq!(classify_pair(&a, &b, 7), PairVerdict::DistinctNear);
    }

    #[test]
    fn classify_distinct_never_separates_when_undated() {
        // Distinct objects but no dates → no time evidence → DistinctNear
        // (the ISS-238 positive-evidence-only asymmetry carries through).
        let a = sig("Caroline attended Stockholm Pride", None);
        let b = sig("Caroline attended Gothenburg Pride", None);
        assert_eq!(classify_pair(&a, &b, 7), PairVerdict::DistinctNear);
    }

    #[test]
    fn classify_distinct_near_when_one_side_undated() {
        // One dated, one not → cannot compute a gap → DistinctNear.
        let a = sig("Caroline attended Stockholm Pride", Some((2023, 7, 15)));
        let b = sig("Caroline attended Gothenburg Pride", None);
        assert_eq!(classify_pair(&a, &b, 7), PairVerdict::DistinctNear);
    }

    #[test]
    fn classify_time_veto_drives_far_even_without_object_difference() {
        // Same activity, no distinct object, but dated on different days
        // beyond θ → DistinctTime veto → DistinctFar (recurring same event).
        let a = sig("Melanie went camping", Some((2023, 7, 6)));
        let b = sig("Melanie went camping", Some((2023, 7, 17)));
        assert_eq!(classify_pair(&a, &b, 7), PairVerdict::DistinctFar);
    }

    #[test]
    fn classify_is_symmetric() {
        let a = sig("Caroline attended Stockholm Pride", Some((2023, 7, 15)));
        let b = sig("Caroline attended Gothenburg Pride", Some((2023, 8, 14)));
        assert_eq!(classify_pair(&a, &b, 7), classify_pair(&b, &a, 7));
    }

    #[test]
    fn classify_recurrence_mark_on_either_side_counts_as_distinct() {
        // Marked recurrence on the second arg (which merge_compatible's
        // one-sided Rule 3 would MISS in b,a order) is still caught because
        // classify_pair consults both orderings.
        let a = sig("Evan bought a Prius", Some((2023, 1, 10)));
        let b = sig("Evan bought another Prius", Some((2023, 6, 20)));
        // Dated apart + recurrence → separate.
        assert_eq!(classify_pair(&a, &b, 7), PairVerdict::DistinctFar);
    }

    #[test]
    fn classify_theta_boundary_is_strict_greater_than() {
        // Exactly θ days apart → NOT beyond → DistinctNear (boundary is
        // strict `> theta_days`, mirroring the design doc).
        let a = sig("Caroline attended Stockholm Pride", Some((2023, 7, 8)));
        let b = sig("Caroline attended Gothenburg Pride", Some((2023, 7, 15)));
        assert_eq!(classify_pair(&a, &b, 7), PairVerdict::DistinctNear);
        // One more day → beyond → DistinctFar.
        let c = sig("Caroline attended Gothenburg Pride", Some((2023, 7, 16)));
        assert_eq!(classify_pair(&a, &c, 7), PairVerdict::DistinctFar);
    }

    #[test]
    fn classify_disjoint_anchors_never_separate() {
        // ISS-245 probe finding: unrelated facts in a candidate pool share
        // NO proper noun. Distinct objects + far-apart dates would trip the
        // old logic into DistinctFar; the shared-anchor guard blocks it.
        let a = sig("Caroline read a book", Some((2023, 7, 12)));
        let b = sig("Oliver ate parsley", Some((2023, 8, 23)));
        assert_eq!(classify_pair(&a, &b, 7), PairVerdict::DistinctNear);
    }

    #[test]
    fn classify_shared_anchor_required_for_far() {
        // Same subject, different-day sibling instances → DistinctFar
        // (shares "melanie"). This is the interference we DO target.
        let a = sig("Melanie went camping at the lake", Some((2023, 7, 6)));
        let b = sig("Melanie went camping in the forest", Some((2023, 7, 17)));
        assert_eq!(classify_pair(&a, &b, 7), PairVerdict::DistinctFar);
        // Drop the shared subject from one side → disjoint anchors → the
        // guard demotes to DistinctNear even though dates are far apart.
        let c = sig("Went camping in the forest", Some((2023, 7, 17)));
        // "a" has proper noun "melanie"; "c" has none → disjoint.
        assert_eq!(classify_pair(&a, &c, 7), PairVerdict::DistinctNear);
    }
}
