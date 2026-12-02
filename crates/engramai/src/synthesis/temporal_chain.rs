//! Temporal-chain aggregate-memory synthesis
//! (memory-consolidation-reasoning §5, the 2nd composer after ISS-201
//! entity-sets).
//!
//! Temporal multi-hop questions ("what happened before X?", "list X's events
//! in order") fail in retrieval because the dated fragments scatter across
//! ranks and never co-locate in top-K (ISS-235: 76% of missing members are
//! absent from the top-100 pool). ISS-204 already made each event's date a
//! first-class `occurred_on` graph edge, but a dense subject owns *many*
//! sibling `occurred_on` edges (Caroline: 31), so multi-hop still degrades to
//! reading scattered dated prose.
//!
//! This pass composes the *chain*: given all of a subject's `occurred_on`
//! edges, it emits one date-ordered timeline memory per subject
//! (`Melanie's timeline: 2023-03-12 — started pottery class → 2023-07-05 —
//! took kids to the museum → …`), collapsing the temporal multi-hop into a
//! single high-ranking candidate.
//!
//! ## Why no LLM (unlike entity-sets)
//! The entity-set composer needs Haiku to separate co-members from noise in a
//! flat `related_to` bag. The temporal chain needs no such judgment: the
//! `occurred_on` edges already passed ISS-204's mechanical point-precision
//! gate (`Day`/`Exact` only), and ordering is purely a date sort. The whole
//! pass is deterministic — surface string included (§5.4). This keeps it
//! cheap and reproducible, and satisfies the "no LLM-judgment gate" principle
//! of the design (§3): the gate is mechanical, so composition is eager.
//!
//! ## Statelessness (design §5.2a)
//! Each pass re-derives every subject's chain from the *currently-live*
//! `occurred_on` edges (idempotent by deterministic `tchain-` id). A source
//! fragment decaying simply drops out of the next recomposition; the chain is
//! never patched in place. See `mcr-t5` for the decay/removal path.

use crate::embeddings::EmbeddingProvider;
use crate::storage::{Storage, TemporalChainCandidate, TemporalChainEvent};

/// Settings for the temporal-chain synthesis pass.
#[derive(Debug, Clone)]
pub struct TemporalChainSettings {
    /// Master switch — composer is opt-in during rollout (§5.3 roadmap).
    pub enabled: bool,
    /// Minimum `occurred_on` events for a subject to form a chain (design
    /// §5.2 gate 3: a 1-event chain has no compose value). Floored at 2.
    pub min_events: usize,
    /// Hard cap on events pulled per subject (bounds chain length / cost).
    pub max_events_per_subject: usize,
    /// Cap on subjects composed per pass.
    pub max_subjects_per_run: usize,
    /// Namespace filter (`None` = all).
    pub namespace: Option<String>,
    /// Importance assigned to the composed chain memory.
    pub chain_memory_importance: f64,
    /// Char budget for the text handed to the embedder. The stored timeline is
    /// always the full surface form (FTS-complete, audit-complete), but a
    /// high-density subject's full timeline can exceed the embedder's context
    /// window (nomic-embed-text caps at 2048 tokens). Embedding then 400s and
    /// the chain becomes vector-invisible — the exact failure ISS-201 lever-(b)
    /// warns against. We embed a bounded proxy (subject + head/tail events +
    /// an elision marker) so embedding never overflows while keeping the
    /// recall-critical signal (subject name + first/last temporal anchors).
    /// ~6000 chars ≈ 1500 tokens, a safe margin under 2048 for mixed CJK/Latin.
    pub embed_max_chars: usize,
}

impl Default for TemporalChainSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            min_events: 2,
            max_events_per_subject: 64,
            max_subjects_per_run: 256,
            namespace: None,
            chain_memory_importance: 0.6,
            embed_max_chars: 6000,
        }
    }
}

/// Outcome of one temporal-chain synthesis pass.
#[derive(Debug, Default, Clone)]
pub struct TemporalChainReport {
    /// Subjects that qualified for the gate (had ≥ `min_events`).
    pub candidates_considered: usize,
    /// New chain memories written this pass.
    pub chains_written: usize,
    /// Existing chain memories refreshed in place this pass.
    pub chains_updated: usize,
    /// Chains whose embedding was stored (vector-recall visible).
    pub chains_embedded: usize,
    /// Chains whose embed text was truncated to a bounded proxy because the
    /// full timeline would overflow the embedder context window. The *stored*
    /// timeline is still full; only the embedded representation is elided.
    pub chains_embed_truncated: usize,
    /// Chains graph-linked to their subject entity (graph_score = 1.0).
    pub chains_linked: usize,
    /// Link attempts that no-op'd (subject node absent / non-UUID id).
    pub chains_link_skipped: usize,
    /// Provenance edges written (chain → source fragment, `derived_from`)
    /// across all chains this pass (mcr-t4). Couples the chain to its Tier-1
    /// sources for decay/recompose (mcr-t5) and audit traceability.
    pub provenance_edges_written: usize,
    /// Source fragments skipped for provenance-linking because their node was
    /// absent in `nodes` (dangling endpoint — self-recovers on a later pass).
    pub provenance_sources_skipped: usize,
    /// Stale chains removed this pass because their subject dropped below the
    /// `min_events` floor (all/most sources decayed — design §5.2a "all sources
    /// gone → chain gone"). The chain node + its edges are hard-deleted.
    pub chains_removed: usize,
    /// Non-fatal per-subject errors (composition continues).
    pub errors: Vec<String>,
}

/// Deterministic id for a subject's temporal chain, keyed on the subject
/// entity id so re-running the pass UPDATEs in place rather than duplicating.
pub fn chain_memory_id(subject_entity_id: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    "temporal_chain".hash(&mut h);
    subject_entity_id.hash(&mut h);
    format!("tchain-{:016x}", h.finish())
}

/// Render the canonical timeline surface form (design §5.4), e.g.
/// `Melanie's timeline: 2023-03-12 — started pottery class → 2023-07-05 —
/// took kids to the museum`.
///
/// Deterministic: events are emitted verbatim in the (already date-sorted)
/// order they arrive. **No semantic dedup of near-duplicate events** — two
/// fragments describing one event on the same date produce two adjacent
/// entries. Accepted for v1 (§5.4): a slightly redundant timeline still
/// collapses the multi-hop, and dedup would require LLM judgment the gate
/// forbids.
pub fn render_chain_memory(subject_name: &str, events: &[TemporalChainEvent]) -> String {
    let body = events
        .iter()
        .map(|e| format!("{} — {}", e.occurred_at, e.event_text.trim()))
        .collect::<Vec<_>>()
        .join(" → ");
    format!("{}'s timeline: {}", subject_name, body)
}

/// Render a length-bounded proxy of the timeline for embedding only.
///
/// The embedder (nomic-embed-text, 2048-token context) 400s on a high-density
/// subject's full timeline. The *stored* memory keeps the full surface form;
/// this proxy is what feeds `embed()`. It preserves the recall-critical signal:
/// the subject name plus the head and tail events (first/last temporal anchors
/// dominate temporal-query relevance). When the budget forces a cut, the elided
/// middle is replaced by a `(… K more events …)` marker so the vector still
/// reflects that this is a multi-event chain, not just two events.
///
/// Returns `(text, truncated)`. `truncated == false` means the full timeline
/// fit the budget and the proxy is byte-identical to [`render_chain_memory`].
pub fn render_chain_embed_text(
    subject_name: &str,
    events: &[TemporalChainEvent],
    max_chars: usize,
) -> (String, bool) {
    let full = render_chain_memory(subject_name, events);
    if full.chars().count() <= max_chars {
        return (full, false);
    }

    // Budget exceeded: build a head/tail proxy. Grow head and tail symmetrically
    // from the ends until the next event would breach the budget. We always keep
    // at least the first and last event (the temporal anchors).
    let render_event =
        |e: &TemporalChainEvent| format!("{} — {}", e.occurred_at, e.event_text.trim());
    let prefix = format!("{}'s timeline: ", subject_name);
    let sep = " → ";

    let n = events.len();
    let mut head: Vec<String> = Vec::new();
    let mut tail: Vec<String> = Vec::new();
    let mut head_i = 0usize;
    let mut tail_i = n; // exclusive lower bound for tail (events[tail_i..] are in tail)
                        // Reserve room for the elision marker that will sit between head and tail.
    let marker_budget = "(… 999 more events …)".chars().count() + sep.len() * 2;

    loop {
        // Stop when head and tail meet.
        if head_i >= tail_i {
            break;
        }
        // Try to add the next head event.
        let next_head = render_event(&events[head_i]);
        let candidate_len = prefix.chars().count()
            + head
                .iter()
                .map(|s| s.chars().count() + sep.len())
                .sum::<usize>()
            + next_head.chars().count()
            + marker_budget
            + tail
                .iter()
                .map(|s| s.chars().count() + sep.len())
                .sum::<usize>();
        if candidate_len <= max_chars {
            head.push(next_head);
            head_i += 1;
        } else if head.is_empty() {
            // Even one head event overflows — force-keep it (anchor) and stop.
            head.push(render_event(&events[0]));
            head_i = 1;
            break;
        } else {
            break;
        }

        if head_i >= tail_i {
            break;
        }
        // Try to add the next tail event (from the end).
        let next_tail = render_event(&events[tail_i - 1]);
        let candidate_len = prefix.chars().count()
            + head
                .iter()
                .map(|s| s.chars().count() + sep.len())
                .sum::<usize>()
            + marker_budget
            + next_tail.chars().count()
            + tail
                .iter()
                .map(|s| s.chars().count() + sep.len())
                .sum::<usize>();
        if candidate_len <= max_chars {
            tail.insert(0, next_tail);
            tail_i -= 1;
        } else if tail.is_empty() {
            // Force-keep the last event as the closing anchor.
            tail.insert(0, render_event(&events[n - 1]));
            tail_i = n - 1;
            break;
        } else {
            break;
        }
    }

    let elided = tail_i.saturating_sub(head_i);
    let mut parts = head;
    if elided > 0 {
        parts.push(format!("(… {elided} more events …)"));
    }
    parts.extend(tail);
    (format!("{}{}", prefix, parts.join(sep)), true)
}

/// Run one temporal-chain synthesis pass over qualifying subjects.
///
/// For each subject with ≥ `min_events` `occurred_on` edges (gathered already
/// date-ordered by [`Storage::gather_temporal_chain_candidates`]):
/// 1. render the deterministic timeline surface form,
/// 2. upsert it as a `tchain-` memory (idempotent by id),
/// 3. embed it so it competes in vector recall (ISS-201 lever-(b) lesson: an
///    un-embedded synthesized memory is structurally invisible),
/// 4. graph-link it to the subject entity so it earns `graph_score(hops=0)=1.0`
///    (ISS-201 FIX A).
///
/// Degrades gracefully without an embedder (FTS-only). Per-subject failures
/// are recorded and the pass continues.
pub fn synthesize_temporal_chains(
    storage: &mut Storage,
    settings: &TemporalChainSettings,
    embedder: Option<&EmbeddingProvider>,
) -> Result<TemporalChainReport, Box<dyn std::error::Error>> {
    let mut report = TemporalChainReport::default();
    if !settings.enabled {
        return Ok(report);
    }

    let namespace = settings.namespace.as_deref();
    let mut candidates = storage.gather_temporal_chain_candidates(
        namespace,
        settings.min_events,
        settings.max_events_per_subject,
    )?;
    report.candidates_considered = candidates.len();
    candidates.truncate(settings.max_subjects_per_run);

    // Subjects that currently qualify — used both to compose (below) and to
    // garbage-collect stale chains (design §5.2a). A subject is keyed by its
    // entity id; the composed chain node id is `chain_memory_id(entity_id)`.
    let live_subjects: std::collections::HashSet<String> = candidates
        .iter()
        .map(|c| c.subject_entity_id.clone())
        .collect();

    for cand in &candidates {
        emit_chain(storage, settings, embedder, namespace, cand, &mut report);
    }

    // mcr-t5 — decay/recompose GC. A chain is a stateless derivation of the
    // *currently-live* fragment set (§5.2a): if a subject's source fragments
    // have decayed below the `min_events` floor since the last pass, its chain
    // no longer qualifies and must be removed — it has no remaining compose
    // value and is never the only copy of its sources. Re-deriving qualifying
    // chains already happens in-place via the deterministic `tchain-{subject}`
    // upsert; this pass handles the "dropped out entirely" case the compose
    // loop can't see (it only iterates subjects that still qualify).
    match storage.list_temporal_chain_node_ids(namespace) {
        Ok(existing) => {
            for (chain_id, subject_entity_id) in existing {
                if !live_subjects.contains(&subject_entity_id) {
                    match storage.hard_delete_cascade(&chain_id) {
                        Ok(()) => report.chains_removed += 1,
                        Err(e) => report.errors.push(format!("gc-remove {chain_id}: {e}")),
                    }
                }
            }
        }
        Err(e) => report.errors.push(format!("gc-list: {e}")),
    }

    Ok(report)
}

/// Compose + persist a single subject's chain. Split out so the gate/ordering
/// guarantees are testable in isolation and the emit loop stays flat.
fn emit_chain(
    storage: &mut Storage,
    settings: &TemporalChainSettings,
    embedder: Option<&EmbeddingProvider>,
    namespace: Option<&str>,
    cand: &TemporalChainCandidate,
    report: &mut TemporalChainReport,
) {
    // Defensive: the gather query already enforces ≥ min_events, but never
    // emit a degenerate chain if a caller hands us a short candidate.
    if cand.events.len() < settings.min_events.max(2) {
        return;
    }
    debug_assert!(
        cand.events
            .windows(2)
            .all(|w| w[0].occurred_at <= w[1].occurred_at),
        "gather_temporal_chain_candidates must return date-ordered events"
    );

    let id = chain_memory_id(&cand.subject_entity_id);
    let content = render_chain_memory(&cand.subject_name, &cand.events);
    let metadata = serde_json::json!({
        "is_temporal_chain": true,
        "entity_id": cand.subject_entity_id,
        "entity_name": cand.subject_name,
        "event_count": cand.events.len(),
        "first_date": cand.events.first().map(|e| &e.occurred_at),
        "last_date": cand.events.last().map(|e| &e.occurred_at),
        "source_memory_ids": cand
            .events
            .iter()
            .filter_map(|e| e.source_memory_id.clone())
            .collect::<Vec<_>>(),
    });

    let existed = storage.memory_exists(&id).unwrap_or(false);
    let metadata_str = match serde_json::to_string(&metadata) {
        Ok(s) => s,
        Err(e) => {
            report
                .errors
                .push(format!("metadata {}: {e}", cand.subject_name));
            return;
        }
    };

    match storage.upsert_set_memory(
        &id,
        &content,
        settings.chain_memory_importance,
        Some(&metadata_str),
        namespace,
    ) {
        Ok(()) => {
            if existed {
                report.chains_updated += 1;
            } else {
                report.chains_written += 1;
            }
        }
        Err(e) => {
            report
                .errors
                .push(format!("write chain {}: {e}", cand.subject_name));
            return;
        }
    }

    // Embed so the chain competes in vector recall (ISS-201 lever-(b) root fix).
    // The stored memory is the full timeline; the embedded text is a bounded
    // proxy so a high-density subject never overflows the embedder context
    // window (the conv-44 Audrey 400 failure, mcr-t7).
    if let Some(emb) = embedder {
        let (embed_text, truncated) =
            render_chain_embed_text(&cand.subject_name, &cand.events, settings.embed_max_chars);
        match emb.embed(&embed_text) {
            Ok(vector) => {
                let model = emb.config().model_id();
                let dims = emb.config().dimensions;
                match storage.store_embedding(&id, &vector, &model, dims) {
                    Ok(()) => {
                        report.chains_embedded += 1;
                        if truncated {
                            report.chains_embed_truncated += 1;
                        }
                    }
                    Err(e) => report
                        .errors
                        .push(format!("embed-store {}: {e}", cand.subject_name)),
                }
            }
            Err(e) => report
                .errors
                .push(format!("embed {}: {e}", cand.subject_name)),
        }
    }

    // Graph-link to the subject entity so the chain earns graph_score(hops=0)=1.0
    // (ISS-201 FIX A). Without this the chain wins cosine but FACTUAL_REWEIGHT's
    // graph channel buries it. Reuses the entity-set linker (it is composer-
    // agnostic — links a memory node to an entity node by a 0-hop mention edge).
    match storage.link_set_memory_to_entity(&id, &cand.subject_entity_id, namespace) {
        Ok(true) => report.chains_linked += 1,
        Ok(false) => report.chains_link_skipped += 1,
        Err(e) => report
            .errors
            .push(format!("graph-link {}: {e}", cand.subject_name)),
    }

    // mcr-t4 — provenance-link the chain back to each Tier-1 source fragment
    // (`chain --derived_from--> source`). This couples the chain to its sources
    // for decay/recompose (mcr-t5) and makes every timeline entry auditable to
    // the raw memory it came from. Back-reference only — never a retention lock
    // (design §5.2a). De-duplicated so a source cited by multiple same-date
    // events yields one edge.
    let mut source_ids: Vec<String> = cand
        .events
        .iter()
        .filter_map(|e| e.source_memory_id.clone())
        .collect();
    source_ids.sort();
    source_ids.dedup();
    if !source_ids.is_empty() {
        match storage.link_chain_to_sources(&id, &source_ids, namespace) {
            Ok((linked, skipped)) => {
                report.provenance_edges_written += linked;
                report.provenance_sources_skipped += skipped;
            }
            Err(e) => report
                .errors
                .push(format!("provenance-link {}: {e}", cand.subject_name)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(date: &str, text: &str, src: Option<&str>) -> TemporalChainEvent {
        TemporalChainEvent {
            occurred_at: date.to_string(),
            event_text: text.to_string(),
            source_memory_id: src.map(|s| s.to_string()),
        }
    }

    #[test]
    fn chain_id_is_stable_and_keyed() {
        let a = chain_memory_id("ent-melanie");
        let b = chain_memory_id("ent-melanie");
        let c = chain_memory_id("ent-caroline");
        assert_eq!(a, b, "same subject → same id (idempotent upsert)");
        assert_ne!(a, c, "different subject → different id");
        assert!(a.starts_with("tchain-"));
    }

    #[test]
    fn render_produces_ordered_arrow_timeline() {
        let events = vec![
            ev("2023-03-12", "started pottery class", Some("m1")),
            ev("2023-07-05", "took kids to the museum", Some("m2")),
            ev("2023-09-30", "ran a marathon", Some("m3")),
        ];
        let s = render_chain_memory("Melanie", &events);
        assert_eq!(
            s,
            "Melanie's timeline: 2023-03-12 — started pottery class → \
             2023-07-05 — took kids to the museum → 2023-09-30 — ran a marathon"
        );
    }

    #[test]
    fn embed_text_equals_full_when_under_budget() {
        let events = vec![
            ev("2023-03-12", "started pottery class", Some("m1")),
            ev("2023-07-05", "took kids to the museum", Some("m2")),
        ];
        let full = render_chain_memory("Melanie", &events);
        let (proxy, truncated) = render_chain_embed_text("Melanie", &events, 6000);
        assert!(!truncated, "short chain must not truncate");
        assert_eq!(proxy, full, "untruncated proxy is byte-identical to full");
    }

    #[test]
    fn embed_text_truncates_high_density_subject_under_budget() {
        // 200 events × ~40 chars each ≫ a small budget — must clamp.
        let events: Vec<_> = (0..200)
            .map(|i| {
                ev(
                    &format!("2023-{:02}-01", (i % 12) + 1),
                    "did a notable thing today",
                    Some("m"),
                )
            })
            .collect();
        let budget = 400;
        let (proxy, truncated) = render_chain_embed_text("Audrey", &events, budget);
        assert!(truncated, "high-density chain must truncate");
        assert!(
            proxy.chars().count() <= budget,
            "proxy {} chars must be ≤ budget {}",
            proxy.chars().count(),
            budget
        );
    }

    #[test]
    fn embed_text_keeps_first_and_last_anchors() {
        let mut events: Vec<_> = (0..100)
            .map(|i| {
                ev(
                    &format!("2023-{:02}-15", (i % 12) + 1),
                    "middle filler event text here",
                    None,
                )
            })
            .collect();
        // distinctive first/last anchors
        events[0] = ev("2020-01-01", "the very first anchor event", Some("first"));
        let last = events.len() - 1;
        events[last] = ev("2026-12-31", "the very last anchor event", Some("last"));
        let (proxy, truncated) = render_chain_embed_text("Audrey", &events, 300);
        assert!(truncated);
        assert!(
            proxy.contains("2020-01-01"),
            "must keep first temporal anchor"
        );
        assert!(
            proxy.contains("2026-12-31"),
            "must keep last temporal anchor"
        );
        assert!(
            proxy.starts_with("Audrey's timeline: "),
            "subject prefix preserved"
        );
    }

    #[test]
    fn embed_text_marks_elided_middle() {
        let events: Vec<_> = (0..50)
            .map(|i| {
                ev(
                    &format!("2023-{:02}-10", (i % 12) + 1),
                    "an event with a moderately long description",
                    None,
                )
            })
            .collect();
        let (proxy, truncated) = render_chain_embed_text("Audrey", &events, 350);
        assert!(truncated);
        assert!(
            proxy.contains("more events …)"),
            "elided middle must carry a count marker, got: {proxy}"
        );
    }

    #[test]
    fn render_trims_event_text_whitespace() {
        let events = vec![
            ev("2023-01-01", "  new year party  ", None),
            ev("2023-02-14", "valentine dinner", None),
        ];
        let s = render_chain_memory("Andrew", &events);
        assert_eq!(
            s,
            "Andrew's timeline: 2023-01-01 — new year party → 2023-02-14 — valentine dinner"
        );
    }

    #[test]
    fn render_keeps_same_date_co_listed_events() {
        // Two distinct events on the same day are co-listed, not collapsed
        // (design §5.2: equal-instant → co-list, never drop). No semantic
        // dedup in v1 (§5.4).
        let events = vec![
            ev("2023-05-07", "joined support group", Some("m1")),
            ev("2023-05-07", "met Caroline", Some("m2")),
        ];
        let s = render_chain_memory("Caroline", &events);
        assert_eq!(
            s,
            "Caroline's timeline: 2023-05-07 — joined support group → \
             2023-05-07 — met Caroline"
        );
    }

    #[test]
    fn disabled_pass_is_a_noop() {
        let mut storage = Storage::new(":memory:").expect("in-memory storage");
        let settings = TemporalChainSettings::default(); // enabled = false
        let report = synthesize_temporal_chains(&mut storage, &settings, None).expect("noop ok");
        assert_eq!(report.candidates_considered, 0);
        assert_eq!(report.chains_written, 0);
    }
}
