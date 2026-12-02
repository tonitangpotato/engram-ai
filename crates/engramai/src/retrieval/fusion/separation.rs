//! # Separation reorder (ISS-245, Consumer 2)
//!
//! The read-side half of the vmPFC integrate-vs-separate decider. Where
//! [`crate::event_identity::classify_pair`] flags a candidate PAIR as
//! `DistinctFar` (distinct event instances, dated far apart), and the
//! query is a **point query** (single-answer intent, NOT list/enumeration),
//! the lower-relevance member of the pair is a *sibling-instance
//! distractor*: it competes with the gold answer for the head of the
//! ranking. This reorder demotes it below the higher-scored sibling.
//!
//! ## Why a separate step, not an MMR extension
//!
//! [`MmrReranker`](crate::retrieval::fusion::MmrReranker) is a clean,
//! embedding-only, intent-blind component. Separation needs the candidate
//! `content` + `occurred_at` (to build event signatures) and the query
//! text (to detect list intent) — neither of which the `Reranker` trait
//! carries. Threading them through would pollute a well-tested contract.
//! This is an independent post-fusion reorder (Stage C.5b), score-
//! preserving like MMR, invoked only when `separation_enabled`.
//!
//! ## The list guard (design §4.2, mandatory)
//!
//! Enumeration/list questions ("which dates did Caroline attend parades?",
//! "what foods does X eat?") NEED all sibling instances co-present —
//! demoting them would actively hurt list completeness (the ISS-235
//! failure bucket). A lexical guard on the query text suppresses
//! separation for such queries. The guard is deliberately conservative:
//! a false "this is a list" reading only means "don't separate" (safe,
//! byte-identical), while a missed list would demote siblings (harmful) —
//! so the guard errs toward classifying as list.

use crate::retrieval::api::ScoredResult;

/// Lexical markers that a query wants an ENUMERATION / list of items. When
/// any is present we suppress separation (siblings must stay co-present).
/// Conservative by design — see module docs.
const LIST_MARKERS: &[&str] = &[
    "list",
    "which ",
    "what ", // "what activities / foods / places…" — broad but safe
    "all the",
    "all of",
    "how many",
    "name the",
    "name all",
    "every ",
    "each ",
    "types of",
    "kinds of",
    "ways ",
];

/// Returns `true` when the query text reads as a list/enumeration ask, so
/// separation must be suppressed. Case-insensitive substring match.
pub fn query_wants_list(query_text: &str) -> bool {
    let q = query_text.to_lowercase();
    LIST_MARKERS.iter().any(|m| q.contains(m))
}

/// Reorder `candidates` for a point query, demoting sibling-instance
/// distractors identified by the persisted `distinct_instance_of` edges
/// (design v2 §3.3). `sibling_pairs` is the order-normalized
/// `(min_id, max_id)` set the caller loaded from the edge store (already
/// filtered to time-far pairs via the θ threshold). Ordering-only: output
/// is a permutation of the input with scores untouched (same contract as
/// MMR). No-op (returns input order) when the query wants a list, when
/// there are fewer than two candidates, or when `sibling_pairs` is empty.
///
/// Algorithm: a candidate is a "demotion target" if it is the lower-scored
/// member of at least one sibling pair present in the pool. Stable-
/// partition so demotion targets sink below non-targets while otherwise
/// preserving the incoming (fused-score) order — the higher-scored sibling
/// keeps its rank, only the redundant competitor sinks.
pub fn separate_point_query(
    candidates: &[ScoredResult],
    query_text: &str,
    sibling_pairs: &std::collections::HashSet<(String, String)>,
) -> Vec<ScoredResult> {
    // Guard 1: list queries keep all siblings.
    if query_wants_list(query_text) {
        return candidates.to_vec();
    }
    if candidates.len() < 2 || sibling_pairs.is_empty() {
        return candidates.to_vec();
    }

    // Collect (original index, id, score) for Memory candidates.
    let mut mem: Vec<(usize, String, f64)> = Vec::new();
    for (i, c) in candidates.iter().enumerate() {
        if let ScoredResult::Memory { record, score, .. } = c {
            mem.push((i, record.id.clone(), *score));
        }
    }
    if mem.len() < 2 {
        return candidates.to_vec();
    }

    // Demotion targets = lower-scored member of any sibling pair present.
    let mut demote: std::collections::HashSet<usize> = std::collections::HashSet::new();
    for i in 0..mem.len() {
        for j in (i + 1)..mem.len() {
            let (a_idx, a_id, a_score) = (mem[i].0, &mem[i].1, mem[i].2);
            let (b_idx, b_id, b_score) = (mem[j].0, &mem[j].1, mem[j].2);
            let key = if a_id <= b_id {
                (a_id.clone(), b_id.clone())
            } else {
                (b_id.clone(), a_id.clone())
            };
            if sibling_pairs.contains(&key) {
                // Lower fused score sinks; tie → later original index sinks.
                let loser = if a_score < b_score || (a_score == b_score && a_idx > b_idx) {
                    a_idx
                } else {
                    b_idx
                };
                demote.insert(loser);
            }
        }
    }

    if demote.is_empty() {
        return candidates.to_vec();
    }

    // Stable partition: non-demoted keep order, then demoted (also in
    // original order). Score-preserving, permutation-only.
    let mut kept: Vec<ScoredResult> = Vec::with_capacity(candidates.len());
    let mut sunk: Vec<ScoredResult> = Vec::new();
    for (i, c) in candidates.iter().enumerate() {
        if demote.contains(&i) {
            sunk.push(c.clone());
        } else {
            kept.push(c.clone());
        }
    }
    kept.extend(sunk);
    kept
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::retrieval::api::SubScores;
    use crate::types::{MemoryLayer, MemoryRecord, MemoryType};
    use chrono::{TimeZone, Utc};

    fn rec(id: &str, content: &str, ymd: Option<(i32, u32, u32)>, score: f64) -> ScoredResult {
        let occ = ymd.map(|(y, m, d)| Utc.with_ymd_and_hms(y, m, d, 12, 0, 0).unwrap());
        let created = occ.unwrap_or_else(Utc::now);
        ScoredResult::Memory {
            record: MemoryRecord {
                id: id.to_string(),
                content: content.to_string(),
                memory_type: MemoryType::Factual,
                layer: MemoryLayer::Working,
                created_at: created,
                occurred_at: occ,
                access_times: vec![created],
                working_strength: 1.0,
                core_strength: 0.0,
                importance: 0.5,
                pinned: false,
                consolidation_count: 0,
                last_consolidated: None,
                source: "test".to_string(),
                contradicts: None,
                contradicted_by: None,
                superseded_by: None,
                metadata: None,
            },
            score,
            sub_scores: SubScores::default(),
            embedding: None,
            reserved: false,
        }
    }

    fn ids(v: &[ScoredResult]) -> Vec<String> {
        v.iter()
            .map(|c| match c {
                ScoredResult::Memory { record, .. } => record.id.clone(),
                _ => "topic".to_string(),
            })
            .collect()
    }

    fn pairs(list: &[(&str, &str)]) -> std::collections::HashSet<(String, String)> {
        list.iter()
            .map(|(a, b)| {
                if a <= b {
                    (a.to_string(), b.to_string())
                } else {
                    (b.to_string(), a.to_string())
                }
            })
            .collect()
    }

    #[test]
    fn list_query_is_noop() {
        let cands = vec![
            rec("a", "Caroline attended Stockholm Pride", Some((2023, 7, 15)), 0.9),
            rec("b", "Caroline attended Gothenburg Pride", Some((2023, 8, 14)), 0.8),
        ];
        // "which" → list → no reorder even though (a,b) is a sibling edge.
        let sib = pairs(&[("a", "b")]);
        let out = separate_point_query(&cands, "which parades did Caroline attend?", &sib);
        assert_eq!(ids(&out), vec!["a", "b"]);
    }

    #[test]
    fn point_query_demotes_lower_scored_sibling() {
        let sib = pairs(&[("a", "b")]);
        // b outranks a in input; (a,b) is a sibling edge → a (lower) sinks below x.
        let cands2 = vec![
            rec("b", "Caroline attended Gothenburg Pride", Some((2023, 8, 14)), 0.7),
            rec("x", "unrelated fact about weather", None, 0.6),
            rec("a", "Caroline attended Stockholm Pride", Some((2023, 7, 15)), 0.5),
        ];
        let out2 = separate_point_query(&cands2, "when was the pride parade?", &sib);
        assert_eq!(ids(&out2), vec!["b", "x", "a"]);
        // a outranks b → b (lower) sinks past x.
        let cands3 = vec![
            rec("a", "Caroline attended Stockholm Pride", Some((2023, 7, 15)), 0.9),
            rec("b", "Caroline attended Gothenburg Pride", Some((2023, 8, 14)), 0.8),
            rec("x", "unrelated fact", None, 0.85),
        ];
        let out3 = separate_point_query(&cands3, "when was the parade?", &sib);
        assert_eq!(ids(&out3), vec!["a", "x", "b"]);
    }

    #[test]
    fn no_sibling_edges_is_noop() {
        let cands = vec![
            rec("a", "Caroline attended Stockholm Pride", Some((2023, 7, 15)), 0.9),
            rec("b", "Caroline attended Gothenburg Pride", Some((2023, 7, 17)), 0.8),
        ];
        // Empty sibling set (reader filtered them out, e.g. within θ) → no demotion.
        let out = separate_point_query(&cands, "when was the parade?", &pairs(&[]));
        assert_eq!(ids(&out), vec!["a", "b"]);
    }

    #[test]
    fn only_pool_present_pairs_demoted() {
        // Sibling edge exists for (a,c) but c is not in the pool → no-op.
        let cands = vec![
            rec("a", "Caroline attended Stockholm Pride", Some((2023, 7, 15)), 0.9),
            rec("b", "unrelated", None, 0.8),
        ];
        let out = separate_point_query(&cands, "when?", &pairs(&[("a", "c")]));
        assert_eq!(ids(&out), vec!["a", "b"]);
    }

    #[test]
    fn no_op_preserves_order_and_scores() {
        let cands = vec![
            rec("a", "unrelated one", None, 0.9),
            rec("b", "unrelated two", None, 0.8),
        ];
        let out = separate_point_query(&cands, "when was it?", &pairs(&[]));
        assert_eq!(ids(&out), vec!["a", "b"]);
        assert_eq!(out[0].score(), 0.9);
        assert_eq!(out[1].score(), 0.8);
    }
}
