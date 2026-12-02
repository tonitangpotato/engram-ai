//! # Pipeline Orchestrator (`ResolutionPipeline`)
//!
//! Upper layer that wires the staged primitives into a single per-job
//! execution path. Implements [`JobProcessor`] so the worker pool
//! ([`super::worker::WorkerPool`]) can call `process(job)` for each
//! dequeued [`PipelineJob`].
//!
//! ## Position in the architecture
//!
//! ```text
//!  store_raw ──► JobQueue ──► WorkerPool ──► JobProcessor::process
//!                                                  │
//!                                                  ▼
//!                                         ResolutionPipeline::run_job
//!                                                  │
//!  ┌─────────────────────────────────────────────────────────────────┐
//!  │  load memory ─► §3.2 entity extract ─► §3.3 edge extract        │
//!  │      │                                                          │
//!  │      ▼                                                          │
//!  │  §3.4 resolve (per-draft candidate retrieval + fusion + decide) │
//!  │      │                                                          │
//!  │      ▼                                                          │
//!  │  §3.5 atomic persist (build_delta ▻ apply_graph_delta)          │
//!  │      │                                                          │
//!  │      ▼                                                          │
//!  │  finish_pipeline_run + record_resolution_trace                  │
//!  └─────────────────────────────────────────────────────────────────┘
//! ```
//!
//! ## Boundary rules (mirrored from `mod.rs`)
//!
//! - `pipeline.rs` is the **only** module that combines IO + stage logic.
//!   Pure stage functions stay pure; pure decision functions stay pure;
//!   this file owns the orchestration.
//! - This module **never** writes graph rows directly. All writes go
//!   through [`super::stage_persist::drive_persist`] which in turn calls
//!   [`crate::graph::GraphStore::apply_graph_delta`].
//! - Failures inside a stage are recorded on the [`PipelineContext`]
//!   (`record_failure`) and surfaced via [`ProcessError`] when terminal.
//!   Non-fatal stage errors (e.g. edge extractor returns nothing)
//!   downgrade to "continue with empty results" per §3 design.
//!
//! ## Synchronization model
//!
//! `ResolutionPipeline` is `Send + Sync` and is shared by reference (in an
//! `Arc<dyn JobProcessor>`) across all worker threads. Mutable state
//! (the `GraphStore`) lives behind a `Mutex` because `apply_graph_delta`
//! requires `&mut self`. Holding the store lock for the duration of a
//! single job is acceptable: the v0.3 design serializes graph writes at
//! the SQLite layer anyway (one writer, GUARD-7).
//!
//! Read-side calls (`get_entity`, `search_candidates`, `find_edges`) also
//! go through the same store handle for now. A future refactor can split
//! the store into a `&self` reader handle + `&mut self` writer; that's
//! out of scope for the v0.3 MVP.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::entities::EntityExtractor;
use crate::graph::audit::{
    CATEGORY_CANDIDATE_RETRIEVAL_ERROR, CATEGORY_CANONICAL_FETCH_ERROR, CATEGORY_FIND_EDGES_ERROR,
    CATEGORY_UNRESOLVED_OBJECT, CATEGORY_UNRESOLVED_SUBJECT,
};
use crate::graph::{EdgeEnd, GraphStore, PipelineKind, RunStatus};
use crate::triple_extractor::TripleExtractor;
use crate::types::MemoryRecord;

use super::adapters::draft_entity_from_triple_endpoint;
use super::candidate_retrieval::{retrieve_candidates, RetrievalParams};
use super::context::{DraftEdgeEnd, PipelineContext, PipelineStage};
use super::decision::{decide, Decision, DecisionThresholds, ResolutionOutcome};
use super::edge_decision::{compute_edge_decision, EdgeDecision};
use super::fusion::{fuse, FusionResult, SignalWeights};
use super::queue::{JobMode, PipelineJob};
use super::stage_edge_extract::extract_edges;
use super::stage_extract::extract_entities;
use super::stage_persist::{
    build_delta_with_policy, drive_persist_with_policy, EdgeResolution, EntityResolution,
};
use super::stats::ResolutionStats;
use super::worker::{JobProcessor, ProcessError};

use crate::graph::delta::GraphDelta;

/// Derive a deterministic entity id from the case-folded canonical key
/// Deterministic, case-folding entity id for the resolution pipeline's
/// `CreateNew` mint — delegates to [`crate::graph::canonical_entity_id`]
/// (ISS-209).
///
/// Previously `CreateNew` minted a random `Uuid::new_v4()`. That made the
/// resolution-pipeline entity id non-deterministic across ingests AND
/// case-sensitive: `Caroline` and `caroline` produced different UUIDs, so
/// the same person fragmented into two nodes (the structural/`occurred_on`
/// edges hung off one, the mention/provenance edges off the other). See
/// ISS-209 AC-0.
///
/// A first ISS-209 attempt made *this* function deterministic over
/// `lowercase(name)|kind|namespace`, but that still did not unify with the
/// legacy `storage::upsert_entity` node, because the legacy path used a
/// different hash (FNV-1a → 16-hex) over `lowercase(name)|entity_type|ns`.
/// Two deterministic-but-different ids are still two nodes. The fix is for
/// **both** writers to call the one shared primitive, which keys on
/// `lowercase(name)|namespace` only (kind dropped — see
/// `canonical_entity_id` for why). The `kind` argument is retained for
/// call-site compatibility but no longer affects the id.
fn deterministic_entity_id(name: &str, _kind: &crate::graph::EntityKind, namespace: &str) -> Uuid {
    crate::graph::canonical_entity_id(name, namespace)
}

// ---------------------------------------------------------------------------
// PipelineError — surface for the migration backfill handoff (§6.5 +
// v03-migration §5.2). Distinct from `ProcessError` (worker-pool surface)
// so migration can pattern-match on `ExtractionFailure` (per-record, data,
// retryable) vs. `Fatal` (storage/IO, abort) cleanly.
// ---------------------------------------------------------------------------

/// Errors returned by [`ResolutionPipeline::resolve_for_backfill`].
///
/// Two-variant taxonomy from v03-migration §5.2:
///
/// - `ExtractionFailure` — per-record data failure. Migration logs it to
///   `graph_extraction_failures` and advances the checkpoint. Retryable
///   via `engramai migrate --retry-failed`.
/// - `Fatal` — storage / IO abort. Migration aborts the run and preserves
///   the checkpoint for resume.
///
/// **Note:** `resolve_for_backfill` never produces `ExtractionFailure`
/// today — per-stage data failures are recorded on `ctx.failures` and
/// flow through into `delta.stage_failures` (caller persists them via
/// `apply_graph_delta`). The variant exists for forward-compat with
/// future stages that may surface stop-the-record errors. Only fatal
/// store-call failures from `resolve_entities` / `resolve_edges` map to
/// `Fatal`.
#[derive(Debug)]
pub enum PipelineError {
    /// Per-record extraction failure. Carries the underlying detail as
    /// a string for now (taxonomy lives in `graph_extraction_failures`).
    ExtractionFailure(String),
    /// Storage / IO error. Halts the migration run.
    Fatal(String),
}

impl std::fmt::Display for PipelineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PipelineError::ExtractionFailure(m) => write!(f, "extraction failure: {m}"),
            PipelineError::Fatal(m) => write!(f, "fatal pipeline error: {m}"),
        }
    }
}

impl std::error::Error for PipelineError {}

impl From<ProcessError> for PipelineError {
    fn from(e: ProcessError) -> Self {
        // `ProcessError::Stage` arriving from `resolve_entities` /
        // `resolve_edges` means a store call (get_entity, find_edges,
        // search_candidates) returned `Err`. Those are storage-level
        // errors → `Fatal`. `NotFound` and `Other` are likewise treated
        // as fatal in the backfill context (the memory was just handed
        // to us by the orchestrator; missing dependent state is a
        // storage anomaly, not a per-record extraction failure).
        PipelineError::Fatal(e.to_string())
    }
}

// ---------------------------------------------------------------------------
// MemoryReader — narrow capability for fetching the v0.2 memory row.
// ---------------------------------------------------------------------------

/// Looks up a [`MemoryRecord`] by id. The pipeline depends on this rather
/// than `Memory` directly so tests can inject a `HashMap`-backed mock.
///
/// The blanket impl below covers `crate::memory::Memory` for production
/// callers.
pub trait MemoryReader: Send + Sync {
    /// Fetch the memory row written by the v0.2 admission path
    /// (`store_raw`). `Ok(None)` means the row was deleted between
    /// `enqueue` and `dispatch` — not an error, but the job becomes a
    /// terminal `NotFound` (see [`ProcessError::NotFound`]).
    ///
    /// Returns `(record, namespace)`. The namespace is the value of the
    /// `memories.namespace` column at the moment of fetch — the canonical
    /// source-of-truth that the resolution worker must use for all graph
    /// reads/writes (ISS-055). Implementations that do not track namespace
    /// (legacy stubs) must return an empty string.
    fn fetch(&self, memory_id: &str) -> Result<Option<(MemoryRecord, String)>, MemoryReadError>;
}

/// Errors surfaced by [`MemoryReader::fetch`]. Distinct from
/// [`crate::graph::GraphError`] because the L1/L2 read path is independent
/// of the graph schema.
#[derive(Debug)]
pub enum MemoryReadError {
    /// Underlying storage failed (IO, decode, etc.).
    Storage(String),
}

impl std::fmt::Display for MemoryReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Storage(m) => write!(f, "memory-read storage error: {m}"),
        }
    }
}

impl std::error::Error for MemoryReadError {}

/// Controls behaviour when `Decision::DeferToLlm` (entity) or
/// `EdgeDecision::DeferToLlm` (edge) reaches the persist stage.
///
/// The §3.4 resolver emits `DeferToLlm` when fused signals land in the
/// tier-B ambiguous band (above the auto-merge threshold but below the
/// confident-match floor). The §3.5 persist stage must then commit a
/// concrete outcome — `DeferToLlm` is not a write-able decision on its
/// own. Two policies, per design §8.1:
///
/// - [`OnTiebreakFailure::Conservative`] (default) — fall back to
///   `CreateNew` for entities and `Add` for edges, with `confidence =
///   low` (`identity_confidence = 0.1` on entities) and a visible trace
///   annotation (`StageFailureRow` with `category =
///   `[crate::graph::audit::CATEGORY_TIEBREAK_FALLBACK]`). Preserves
///   extractor + classifier work; the agent can curate the resulting
///   (possibly duplicate) entity later via `agent_curate_entity`
///   (§6.3). **GUARD-2 visible trace** — not silent.
/// - [`OnTiebreakFailure::Abort`] — record an `unresolved_defer`
///   `StageFailureRow` and skip the entry entirely (no entity/edge
///   row, no mention). This is the legacy fail-loud path; useful for
///   tests and dev diagnostics, not for production backfill (which
///   has no LLM tie-breaker and would lose every tier-B mention).
///
/// **Default is `Conservative`**: backfill (§6.5) never calls an LLM,
/// so without Conservative every ambiguous mention would be lost.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum OnTiebreakFailure {
    /// Fall back to `CreateNew` / `Add` with low confidence + visible
    /// trace annotation. See enum-level docs.
    #[default]
    Conservative,
    /// Emit `unresolved_defer` failure row and skip the entry.
    Abort,
}

// ---------------------------------------------------------------------------
// ResolutionPipeline — the JobProcessor implementation.
// ---------------------------------------------------------------------------

/// Configuration knobs the pipeline reads at construction time. Cheap to
/// clone; held by value inside [`ResolutionPipeline`].
#[derive(Clone, Debug)]
pub struct PipelineConfig {
    /// Decision thresholds for §3.4.3 entity decision.
    pub thresholds: DecisionThresholds,
    /// Fusion signal weights for §3.4.2.
    pub weights: SignalWeights,
    /// Candidate-retrieval parameters (top_k, recency window, kind filter).
    pub retrieval: RetrievalParams,
    /// Namespace tag passed to `search_candidates`. Production callers
    /// pin this to the memory's namespace; tests may use `""`.
    pub namespace: String,
    /// What persist does when `DeferToLlm` reaches §3.5. See
    /// [`OnTiebreakFailure`] for the policy split. Default is
    /// `Conservative` (matches design §8.1).
    pub on_tiebreak_failure: OnTiebreakFailure,
}

impl Default for PipelineConfig {
    fn default() -> Self {
        Self {
            thresholds: DecisionThresholds::default(),
            weights: SignalWeights::default(),
            retrieval: RetrievalParams::default(),
            namespace: String::new(),
            on_tiebreak_failure: OnTiebreakFailure::default(),
        }
    }
}

/// Owns one extractor pair + one shared store handle and turns a
/// [`PipelineJob`] into committed graph rows.
///
/// Construct via [`ResolutionPipeline::new`] and wrap in `Arc` before
/// passing to [`super::worker::WorkerPool::start`].
pub struct ResolutionPipeline<S: GraphStore + ?Sized + 'static> {
    /// Read path for the memory row — fetched at job start.
    memory_reader: Arc<dyn MemoryReader>,
    /// §3.2 entity extractor. Stateless after construction.
    entity_extractor: Arc<EntityExtractor>,
    /// §3.3 triple extractor. Trait object so production can swap LLM
    /// vs heuristic implementations without touching this file.
    triple_extractor: Arc<dyn TripleExtractor>,
    /// Shared graph store. `Mutex` because `apply_graph_delta` and the
    /// pipeline-run-row writes need `&mut`. See module-level note on
    /// the synchronization model.
    store: Arc<Mutex<S>>,
    /// ISS-076 Phase B: embedder used by `stage_extract` to compute one
    /// vector per draft entity (canonical_name as input). Trait object
    /// so production can wire an Ollama-backed embedder while tests use
    /// `IdentityEmbedder` from `knowledge_compile::summarizer`.
    ///
    /// Errors are non-fatal: the stage logs a warning and leaves
    /// `DraftEntity::embedding = None`, letting alias-exact lookup carry
    /// the resolution. Vector candidate retrieval simply misses for that
    /// entity until a later enrichment pass repairs it.
    embedder: Arc<dyn crate::knowledge_compile::Embedder + Send + Sync>,
    /// Static configuration captured at construction.
    config: PipelineConfig,
}

impl<S: GraphStore + ?Sized + 'static> ResolutionPipeline<S> {
    /// Build a new pipeline. All dependencies are injected; nothing is
    /// constructed implicitly. This makes the pipeline trivially testable
    /// with mocks for each port.
    pub fn new(
        memory_reader: Arc<dyn MemoryReader>,
        entity_extractor: Arc<EntityExtractor>,
        triple_extractor: Arc<dyn TripleExtractor>,
        store: Arc<Mutex<S>>,
        embedder: Arc<dyn crate::knowledge_compile::Embedder + Send + Sync>,
        config: PipelineConfig,
    ) -> Self {
        Self {
            memory_reader,
            entity_extractor,
            triple_extractor,
            store,
            embedder,
            config,
        }
    }

    /// Snapshot of the configured thresholds — exposed so tests can
    /// assert the pipeline is wired with the values they passed.
    pub fn config(&self) -> &PipelineConfig {
        &self.config
    }
}

// ---------------------------------------------------------------------------
// JobProcessor impl — the entry point the worker pool calls.
// ---------------------------------------------------------------------------

impl<S: GraphStore + Send + ?Sized + 'static> JobProcessor for ResolutionPipeline<S> {
    fn process(&self, job: PipelineJob) -> Result<(), ProcessError> {
        match self.run_job(&job) {
            Ok(_outcome) => Ok(()),
            Err(e) => Err(e),
        }
    }
}

// ---------------------------------------------------------------------------
// Internal orchestration — `run_job` + per-stage helpers.
// ---------------------------------------------------------------------------

/// Outcome of a successful job: stats + apply report fields. Returned from
/// the internal `run_job` for testability; the public `JobProcessor::process`
/// path discards it.
#[derive(Clone, Debug, Default)]
pub struct JobOutcome {
    pub run_id: Option<Uuid>,
    pub stats: ResolutionStats,
}

impl<S: GraphStore + Send + ?Sized + 'static> ResolutionPipeline<S> {
    /// Drive one job end-to-end. All errors flow through here so the
    /// public `process` impl is just a `?` translation.
    ///
    /// This function is `pub(crate)` so integration tests in `tests/` can
    /// drive the pipeline without spinning up a worker pool.
    pub fn run_job(&self, job: &PipelineJob) -> Result<JobOutcome, ProcessError> {
        let mut stats = ResolutionStats::default();

        // ── 1. Load memory row ────────────────────────────────────────────
        // ISS-055: capture the row's `namespace` alongside the record so
        // every graph read/write below uses the user-provided namespace
        // (e.g. `--ns conv26`) instead of the worker store's baked-in
        // `"default"`. The reader is the canonical source: namespace lives
        // on the `memories` row and is set by `store_raw` at admission.
        //
        // ISS-091: fetch BEFORE `begin_run` so we know the per-job
        // namespace at the moment the run row is INSERTed. Otherwise the
        // INSERT scopes to the store's default namespace and the later
        // `set_namespace(ctx.namespace)` in step 8 §3.5 (and the matching
        // stamp inside `finish_run_with_summary`) writes/queries under a
        // *different* namespace, making the begin/finish `WHERE
        // namespace = ?` filter return 0 rows.
        let (memory, namespace) = self
            .memory_reader
            .fetch(job.memory_id.as_str())
            .map_err(|e| ProcessError::Other(format!("memory fetch failed: {e}")))?
            .ok_or_else(|| {
                ProcessError::NotFound(format!("memory {} no longer exists", job.memory_id))
            })?;

        // ── 2. Begin pipeline run ─────────────────────────────────────────
        // ISS-091: pass `namespace` so `begin_run` stamps the store under
        // the same lock window as the INSERT (lock-and-stamp contract).
        let run_id = self.begin_run(job, namespace.as_str())?;

        // ── 3. Build context (affect snapshot wiring lands when v03 affect
        //      capture is plumbed end-to-end; for now Initial jobs pass
        //      `None` and the affect signal s6 is simply absent in fusion
        //      measurements — graceful degradation per §3.4.2).
        let mut ctx = PipelineContext::new(memory, job.episode_id, None, namespace);

        // ── 4. §3.2 entity extract ───────────────────────────────────────
        let t = Instant::now();
        // `extract_entities` only errors on future LLM-backed extractors;
        // the v0.2 pattern extractor is total. Either way, partial results
        // remain on `ctx` and we proceed.
        let _ = extract_entities(&self.entity_extractor, self.embedder.as_ref(), &mut ctx);
        stats.entity_extract_duration = t.elapsed();
        stats.entities_extracted = ctx.extracted_entities.len() as u64;

        // ── 5. §3.3 edge extract ─────────────────────────────────────────
        let t = Instant::now();
        // Edge extractor failure is non-fatal: `record_failure` already
        // logged it on `ctx`, we just continue with no triples.
        let _ = extract_edges(self.triple_extractor.as_ref(), &mut ctx);
        stats.edge_extract_duration = t.elapsed();
        stats.edges_extracted = ctx.extracted_triples.len() as u64;

        // ── 5b. ISS-048: lift novel triple endpoints into entity drafts ──
        // Triples may name subjects/objects that the EntityExtractor did
        // not surface as `ExtractedEntity` mentions. Without this step,
        // `resolve_edges` would drop those edges (UNRESOLVED_SUBJECT /
        // UNRESOLVED_OBJECT) even though the LLM clearly identified the
        // referent. Lift them as weak `Other("unknown")` drafts so they
        // flow through resolution alongside pattern-matched mentions.
        // Pure CPU work, no IO; counts skipped from `stats` (the lifted
        // count is implicit in `entities_extracted` after this point).
        lift_novel_endpoints(&mut ctx);
        stats.entities_extracted = ctx.entity_drafts.len() as u64;

        // ── 6. §3.4 resolve entities ─────────────────────────────────────
        let t = Instant::now();
        let entity_decisions = self.resolve_entities(&mut ctx, &mut stats)?;

        // ── 7. resolve subject/object UUIDs for edges, then §3.4.4 edge
        //      decisions.
        let edge_decisions = self.resolve_edges(&mut ctx, &entity_decisions, &mut stats)?;
        stats.resolve_duration = t.elapsed();

        // ── 8. §3.5 persist ──────────────────────────────────────────────
        // ISS-055: stamp the per-job namespace before the persist step so
        // every INSERT inside `apply_graph_delta` is scoped to the user's
        // namespace. The lock is held for the entire persist, satisfying
        // GraphWrite::set_namespace's "lock-and-stamp" contract.
        let t = Instant::now();
        let persist_outcome = {
            let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            store.set_namespace(ctx.namespace.clone());
            drive_persist_with_policy(
                &mut *store,
                &mut ctx,
                &entity_decisions,
                &edge_decisions,
                self.config.on_tiebreak_failure,
            )
        };
        stats.persist_duration = t.elapsed();

        let persist = persist_outcome.map_err(|e| {
            let _ = self.finish_run(run_id, RunStatus::Failed, Some(&e.to_string()));
            ProcessError::Stage(format!("persist: {e}"))
        })?;

        stats.stage_failures = ctx.failures.len() as u64;

        // ── 9. Finish pipeline run ───────────────────────────────────────
        let summary = serde_json::json!({
            "memory_id": ctx.memory.id,
            "episode_id": ctx.episode_id,
            "entities_extracted": stats.entities_extracted,
            "edges_extracted": stats.edges_extracted,
            "entities_merged": stats.entities_merged,
            "entities_created": stats.entities_created,
            "edges_added": stats.edges_added,
            "edges_updated": stats.edges_updated,
            "edges_preserved": stats.edges_preserved,
            "stage_failures": stats.stage_failures,
            "apply_report": {
                "entities_upserted": persist.report.entities_upserted,
                "edges_inserted": persist.report.edges_inserted,
                "edges_invalidated": persist.report.edges_invalidated,
                "mentions_inserted": persist.report.mentions_inserted,
                "predicates_registered": persist.report.predicates_registered,
                "failures_recorded": persist.report.failures_recorded,
                "already_applied": persist.report.already_applied,
            },
        });

        let final_status = if stats.stage_failures > 0 {
            // Non-fatal stage failures still count as a successful run —
            // the failures are recorded on `graph_extraction_failures`,
            // the run row reflects "completed with degraded results."
            RunStatus::Succeeded
        } else {
            RunStatus::Succeeded
        };

        self.finish_run_with_summary(run_id, final_status, Some(summary), None)?;

        Ok(JobOutcome {
            run_id: Some(run_id),
            stats,
        })
    }

    /// Start a pipeline-run audit row scoped to this memory. The kind is
    /// derived from `job.mode`. On failure we surface as `ProcessError`
    /// without trying to record anything (we never opened the run).
    ///
    /// ISS-091: `namespace` must be stamped onto the store BEFORE
    /// `begin_pipeline_run_for_memory` runs, under the same lock window.
    /// Without this stamp the row is INSERTed with the store's default
    /// (`"default"`) namespace, while the later `set_namespace(ctx.namespace)`
    /// in step 8 §3.5 persist (and the matching stamp inside
    /// `finish_run_with_summary`) writes/queries under the per-job
    /// namespace — the begin/finish `WHERE namespace = ?` filter then
    /// returns 0 rows and finish reports `"run not found"`. Stamping here
    /// makes begin/persist/finish all use the same namespace value.
    fn begin_run(&self, job: &PipelineJob, namespace: &str) -> Result<Uuid, ProcessError> {
        let kind = match job.mode {
            JobMode::Initial => PipelineKind::Resolution,
            JobMode::ReExtract => PipelineKind::Reextract,
        };
        let input_summary = serde_json::json!({
            "memory_id": job.memory_id,
            "episode_id": job.episode_id,
            "mode": job.mode.as_str(),
            "enqueued_at": job.enqueued_at.to_rfc3339(),
        });

        let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
        // ISS-091: stamp namespace inside the same lock window as the
        // INSERT — the lock-and-stamp contract from ISS-055 requires
        // these two operations to be observable as a single atomic step
        // by other workers.
        store.set_namespace(namespace.to_string());
        store
            .begin_pipeline_run_for_memory(
                kind,
                job.memory_id.as_str(),
                job.episode_id,
                input_summary,
            )
            .map_err(|e| ProcessError::Other(format!("begin_pipeline_run: {e}")))
    }

    /// Close out the pipeline-run audit row. Tolerates store errors
    /// without panicking (pool already counted the job; double-failure
    /// would just spam logs).
    fn finish_run(
        &self,
        run_id: Uuid,
        status: RunStatus,
        error_detail: Option<&str>,
    ) -> Result<(), ProcessError> {
        self.finish_run_with_summary(run_id, status, None, error_detail)
    }

    fn finish_run_with_summary(
        &self,
        run_id: Uuid,
        status: RunStatus,
        output_summary: Option<serde_json::Value>,
        error_detail: Option<&str>,
    ) -> Result<(), ProcessError> {
        let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
        store
            .finish_pipeline_run(run_id, status, output_summary, error_detail)
            .map_err(|e| ProcessError::Other(format!("finish_pipeline_run: {e}")))
    }
}

// ---------------------------------------------------------------------------
// Stage helpers — entity / edge resolution
// ---------------------------------------------------------------------------

impl<S: GraphStore + Send + ?Sized + 'static> ResolutionPipeline<S> {
    /// §3.4.1 + §3.4.2 + §3.4.3 — for each entity draft, retrieve
    /// candidates, fuse signals, decide. Produces one
    /// [`EntityResolution`] per draft, in the same order as
    /// `ctx.entity_drafts` (persist relies on this co-indexing).
    ///
    /// The `now` parameter passed to candidate retrieval is the memory's
    /// `created_at` (per GOAL-2.1 idempotence — re-running on the same
    /// memory at a different wall-clock time must produce the same
    /// recency scores).
    fn resolve_entities(
        &self,
        ctx: &mut PipelineContext,
        stats: &mut ResolutionStats,
    ) -> Result<Vec<EntityResolution>, ProcessError> {
        let now = ctx.memory.created_at.timestamp() as f64;
        let mut decisions: Vec<EntityResolution> = Vec::with_capacity(ctx.entity_drafts.len());

        // We borrow drafts immutably; the inner loop only touches `ctx`
        // via failure recording. Clone draft data we need before the
        // store lock is taken to keep the lock window short.
        let drafts = ctx.entity_drafts.clone();
        let extracted = ctx.extracted_entities.clone();

        for (i, draft) in drafts.iter().enumerate() {
            let mention_text = extracted
                .get(i)
                .map(|m| m.name.as_str())
                .unwrap_or(&draft.canonical_name);

            // Candidate retrieval: read-only, but `search_candidates` is
            // declared `&self` so we still go through the mutex. ISS-055:
            // the store's `namespace` field is stamped to the per-job
            // namespace inside the lock so cross-job calls (other workers
            // with other namespaces) cannot observe a stale value.
            let candidates_result = {
                let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                store.set_namespace(ctx.namespace.clone());
                retrieve_candidates(
                    &*store,
                    mention_text,
                    draft.embedding.as_deref(),
                    ctx.namespace.as_str(),
                    now,
                    &self.config.retrieval,
                )
            };

            let scored = match candidates_result {
                Ok(s) => s,
                Err(e) => {
                    ctx.record_failure(
                        PipelineStage::Resolve,
                        CATEGORY_CANDIDATE_RETRIEVAL_ERROR,
                        e.to_string(),
                    );
                    Vec::new()
                }
            };

            // Fuse each scored candidate. `fuse` takes the candidate's
            // measurement vector + signal weights and returns a
            // FusionResult.
            let fused: Vec<FusionResult> = scored
                .iter()
                .map(|c| fuse(c.match_row.entity_id, &self.config.weights, &c.measurements))
                .collect();

            // Decide: CreateNew / MergeInto / DeferToLlm.
            let outcome: ResolutionOutcome = decide(&self.config.thresholds, fused);

            // Tally stats by decision kind. DeferToLlm degrades to
            // CreateNew at persist time (§3.4.3 MVP behavior, see stats
            // doc comment).
            match &outcome.decision {
                Decision::CreateNew => {
                    stats.entities_created = stats.entities_created.saturating_add(1);
                }
                Decision::MergeInto { .. } => {
                    stats.entities_merged = stats.entities_merged.saturating_add(1);
                }
                Decision::DeferToLlm { .. } => {
                    stats.entities_deferred = stats.entities_deferred.saturating_add(1);
                }
            }

            // For MergeInto we need the canonical Entity row (persist
            // reuses its summary/attributes). Fetch under the lock.
            // ISS-055: stamp ns before the read so the lookup is scoped
            // to the per-job namespace.
            let canonical = match &outcome.decision {
                Decision::MergeInto { candidate_id } => {
                    let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                    store.set_namespace(ctx.namespace.clone());
                    match store.get_entity(*candidate_id) {
                        Ok(opt) => opt,
                        Err(e) => {
                            ctx.record_failure(
                                PipelineStage::Resolve,
                                CATEGORY_CANONICAL_FETCH_ERROR,
                                e.to_string(),
                            );
                            None
                        }
                    }
                }
                _ => None,
            };

            // ISS-076 single-mint: assign the canonical entity id here,
            // exactly once. All downstream stages (resolve_edges,
            // stage_persist mention rows, build_new_entity) consume
            // `assigned_id` instead of independently calling
            // `Uuid::new_v4()`. This is the structural fix for
            // dangling mention→entity edges.
            //
            // ISS-135: `DeferToLlm` under `OnTiebreakFailure::Conservative`
            // is treated as `CreateNew` for id-minting purposes — we
            // mint a fresh id rather than reusing `candidate_id`, so
            // edge endpoints lifted via `name_to_id` point at the new
            // (about-to-be-created) row rather than the candidate row
            // (which is the wrong target for a Conservative fallback —
            // that would silently merge). The persist stage detects the
            // same condition and emits the row + a visible
            // `tiebreak_fallback` audit annotation.
            //
            // `OnTiebreakFailure::Abort` preserves the legacy contract:
            // `assigned_id = candidate_id` (a placeholder; persist
            // records `unresolved_defer` and skips the entry).
            let assigned_id = match &outcome.decision {
                Decision::CreateNew => deterministic_entity_id(
                    &draft.canonical_name,
                    &draft.kind,
                    ctx.namespace.as_str(),
                ),
                Decision::MergeInto { candidate_id } => *candidate_id,
                Decision::DeferToLlm { candidate_id } => match self.config.on_tiebreak_failure {
                    OnTiebreakFailure::Conservative => deterministic_entity_id(
                        &draft.canonical_name,
                        &draft.kind,
                        ctx.namespace.as_str(),
                    ),
                    OnTiebreakFailure::Abort => *candidate_id,
                },
            };

            decisions.push(EntityResolution {
                draft_index: i,
                draft: draft.clone(),
                decision: outcome.decision,
                canonical,
                assigned_id,
            });
        }

        Ok(decisions)
    }

    /// §3.4.4 — resolve edge subjects/objects to UUIDs (using the entity
    /// decisions from §3.4.3) and compute per-slot edge decisions.
    ///
    /// Returns one [`EdgeResolution`] per edge draft (in order). Drafts
    /// whose subject or object cannot be mapped to an entity id are
    /// dropped from the result and recorded as stage failures — persist
    /// would otherwise build a malformed delta.
    fn resolve_edges(
        &self,
        ctx: &mut PipelineContext,
        entity_decisions: &[EntityResolution],
        stats: &mut ResolutionStats,
    ) -> Result<Vec<EdgeResolution>, ProcessError> {
        // Build a name → entity_id map from this run's entity decisions,
        // using the single canonical id assigned in `resolve_entities`
        // (`er.assigned_id`). This is the structural fix for ISS-076:
        // previously this loop minted a *fresh* `Uuid::new_v4()` for
        // every `CreateNew`, while `build_new_entity` in stage_persist
        // *also* minted its own — so edge endpoints pointed at
        // non-existent entity rows. With one mint site (resolve_entities)
        // and every downstream stage reading `er.assigned_id`, the
        // dangling-edge class of bug is structurally impossible.
        use std::collections::HashMap;
        let mut name_to_id: HashMap<String, Uuid> = HashMap::new();
        for er in entity_decisions {
            name_to_id.insert(er.draft.canonical_name.clone(), er.assigned_id);
        }

        let drafts = ctx.edge_drafts.clone();
        let mut decisions: Vec<EdgeResolution> = Vec::with_capacity(drafts.len());

        for (i, draft) in drafts.iter().enumerate() {
            // Resolve subject.
            let subject_id = match name_to_id.get(&draft.subject_name) {
                Some(id) => *id,
                None => {
                    ctx.record_failure(
                        PipelineStage::Resolve,
                        CATEGORY_UNRESOLVED_SUBJECT,
                        format!(
                            "subject `{}` did not appear in this run's entity drafts",
                            draft.subject_name
                        ),
                    );
                    continue;
                }
            };

            // Resolve object.
            let object: EdgeEnd = match &draft.object {
                DraftEdgeEnd::EntityName(name) => match name_to_id.get(name) {
                    Some(id) => EdgeEnd::Entity { id: *id },
                    None => {
                        ctx.record_failure(
                            PipelineStage::Resolve,
                            CATEGORY_UNRESOLVED_OBJECT,
                            format!(
                                "object `{}` did not appear in this run's entity drafts",
                                name
                            ),
                        );
                        continue;
                    }
                },
                DraftEdgeEnd::Literal(val) => EdgeEnd::Literal {
                    value: serde_json::Value::String(val.clone()),
                },
            };

            // Look up the existing slot for §3.4.4 decision.
            // ISS-055: stamp the per-job namespace before find_edges so
            // the slot lookup is scoped to the user's namespace.
            let existing = {
                let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                store.set_namespace(ctx.namespace.clone());
                match store.find_edges(
                    subject_id,
                    &draft.predicate,
                    None, // unfiltered slot — see ISS-035 note in edge_decision
                    /* valid_only */ true,
                ) {
                    Ok(rows) => rows,
                    Err(e) => {
                        ctx.record_failure(
                            PipelineStage::Resolve,
                            CATEGORY_FIND_EDGES_ERROR,
                            e.to_string(),
                        );
                        Vec::new()
                    }
                }
            };

            let decision = compute_edge_decision(
                &draft.predicate,
                &object,
                draft.source_confidence,
                &existing,
            );

            // Tally edge-decision stats.
            match &decision {
                EdgeDecision::Add => {
                    stats.edges_added = stats.edges_added.saturating_add(1);
                }
                EdgeDecision::Update { .. } => {
                    stats.edges_updated = stats.edges_updated.saturating_add(1);
                }
                EdgeDecision::None => {
                    stats.edges_preserved = stats.edges_preserved.saturating_add(1);
                }
                EdgeDecision::DeferToLlm => {
                    // Counted neither — it surfaces as a stage failure
                    // at persist time (`unresolved_defer`).
                }
            }

            decisions.push(EdgeResolution {
                draft_index: i,
                draft: draft.clone(),
                decision,
                subject_id,
                object,
            });
        }

        Ok(decisions)
    }

    // -----------------------------------------------------------------------
    // §6.5 Migration backfill entry point
    // -----------------------------------------------------------------------

    /// Resolve a historic v0.2 memory into a `GraphDelta` for the
    /// migration backfill orchestrator (v03-migration §5.2).
    ///
    /// Differs from the normal [`run_job`] in three respects (per
    /// v03-resolution design §6.5):
    ///
    /// 1. **No new L1 Episode is created.** The supplied `MemoryRecord`
    ///    has no `episode_id` field on the v0.2 type; backfill memories
    ///    typically map to NULL episode (master DESIGN §8.1). We seed
    ///    the `PipelineContext` with `Uuid::nil()` as the sentinel for
    ///    "no episode" — the persist layer interprets this however the
    ///    storage adapter chooses. **This is a deviation from the
    ///    task-brief signature** which suggested `Option<Uuid>`; see
    ///    "Deviations" note in the implementation summary.
    /// 2. **Forced synchronous execution.** No queue.enqueue, no worker
    ///    dispatch. All stages run inline on the calling thread.
    /// 3. **Returns `GraphDelta`, does not persist.** The caller
    ///    (`BackfillOrchestrator`) is responsible for invoking
    ///    `GraphStore::apply_graph_delta`. This keeps the per-record
    ///    transaction boundary in migration's hands and lets re-runs on
    ///    the same record produce identical deltas (idempotence per
    ///    §5.2 checkpoint-resume).
    ///
    /// No `ResolutionStats` is returned — migration owns its own
    /// progress telemetry (§5.5).
    ///
    /// ### Error mapping
    ///
    /// - Per-stage data failures (extract / resolve recorded on
    ///   `ctx.failures`) are **not** errors here: they propagate into
    ///   `delta.stage_failures` and the caller persists them as part of
    ///   the same atomic apply.
    /// - `resolve_entities` / `resolve_edges` returning `Err` (a store
    ///   call failed) maps to [`PipelineError::Fatal`] via
    ///   `From<ProcessError>`.
    pub fn resolve_for_backfill(
        &self,
        memory: &MemoryRecord,
        namespace: &str,
    ) -> Result<GraphDelta, PipelineError> {
        // Build context. Episode id: nil-UUID sentinel for "no episode"
        // (v0.2 MemoryRecord has no episode_id field; design §6.5
        // mandates we do NOT mint a new episode).
        // ISS-055: namespace is provided by the migration caller (which
        // batches rows by namespace) — backfill cannot read it from the
        // record because v0.2 `MemoryRecord` does not carry it.
        let mut ctx =
            PipelineContext::new(memory.clone(), Uuid::nil(), None, namespace.to_string());

        // §3.2 entity extract — total over v0.2 extractor; non-fatal
        // failures land on `ctx.failures`.
        let _ = extract_entities(&self.entity_extractor, self.embedder.as_ref(), &mut ctx);

        // §3.3 edge extract — failures non-fatal, recorded on ctx.
        let _ = extract_edges(self.triple_extractor.as_ref(), &mut ctx);

        // ISS-048: lift novel triple endpoints (see process() for rationale).
        lift_novel_endpoints(&mut ctx);

        // §3.4 resolve. We don't expose stats — pass a throwaway sink.
        let mut sink = ResolutionStats::default();
        let entity_decisions = self.resolve_entities(&mut ctx, &mut sink)?;
        let edge_decisions = self.resolve_edges(&mut ctx, &entity_decisions, &mut sink)?;

        // §3.5 build delta — pure, no IO. Idempotent on equal inputs.
        // Backfill never calls an LLM tie-breaker (§6.5), so the
        // policy decides whether tier-B drafts (`DeferToLlm`) become
        // low-confidence rows (`Conservative`, default) or get dropped
        // as `unresolved_defer` failures (`Abort`). ISS-135.
        let delta = build_delta_with_policy(
            &ctx,
            &entity_decisions,
            &edge_decisions,
            self.config.on_tiebreak_failure,
        );
        Ok(delta)
    }
}

// ---------------------------------------------------------------------------
// ISS-048 — lift novel edge endpoints into entity drafts.
// ---------------------------------------------------------------------------

/// For every subject/object name in `ctx.extracted_triples` that is not
/// already represented in `ctx.entity_drafts`, append a weak
/// `Other("unknown")` draft via `draft_entity_from_triple_endpoint`.
///
/// **Why:** the EntityExtractor (§3.2, pattern-based today) only surfaces
/// names matching its regex set. The TripleExtractor (§3.3, LLM-driven)
/// often names additional referents in subject/object slots. Without lift,
/// `resolve_edges` would log UNRESOLVED_SUBJECT / UNRESOLVED_OBJECT for
/// every such edge and persist drops them — exactly the gap ISS-048 fixes.
///
/// **Dedup key:** the lowercase form of the trimmed name. This matches the
/// `aliases` slot used by `draft_entity_from_mention` (which seeds aliases
/// with `mention.normalized`, lowercase for the default `EntityType`),
/// and the `aliases` slot used by `draft_entity_from_triple_endpoint`
/// itself. Same key on both sides → pattern-mention + edge-lift naming
/// the same entity collapse to a single draft (verified by
/// `pipeline_lift_dedup_against_pattern_drafts`).
///
/// **Mutation:** appends to `ctx.entity_drafts` only. Does not touch
/// `ctx.extracted_entities` (which is reserved for actual mentions in the
/// memory text — lifted endpoints are not mentions).
///
/// **No IO, no LLM calls.** Pure transformation over `ctx`.
pub(crate) fn lift_novel_endpoints(ctx: &mut PipelineContext) {
    if ctx.extracted_triples.is_empty() {
        return;
    }

    // Seed the seen-set from existing drafts. Each `DraftEntity` carries
    // its lowercase form in `aliases[0]` (per the two adapter functions).
    // Fall back to lowercasing `canonical_name` defensively in case a
    // future code path ever produces an alias-less draft.
    let mut seen: std::collections::HashSet<String> =
        std::collections::HashSet::with_capacity(ctx.entity_drafts.len() * 2);
    for draft in &ctx.entity_drafts {
        if let Some(a) = draft.aliases.first() {
            seen.insert(a.clone());
        } else {
            seen.insert(draft.canonical_name.trim().to_lowercase());
        }
    }

    let occurred_at = ctx.memory.created_at;
    let affect = ctx.affect_snapshot;

    // Collect (raw_name, kind_hint) pairs first to avoid borrowing `ctx`
    // immutably (triples) and mutably (entity_drafts) in the same scope.
    // ISS-072 GOAL-2: each endpoint carries the per-side kind hint parsed
    // by `triple_extractor::parse_kind_hint` and stored on `Triple`. When
    // a name shows up in multiple triples with different hints, the FIRST
    // hint wins — `seen` deduplicates by lowercased key, so the second
    // occurrence is skipped before its hint is read. This is intentional:
    // the merge-time precedence policy (design §8) is the canonical place
    // to reconcile conflicting hints later, not this pre-resolution stage.
    let endpoints: Vec<(String, Option<crate::graph::EntityKind>)> = ctx
        .extracted_triples
        .iter()
        .flat_map(|t| {
            [
                (t.subject.clone(), t.subject_kind_hint.clone()),
                (t.object.clone(), t.object_kind_hint.clone()),
            ]
        })
        .collect();

    for (raw, kind_hint) in endpoints {
        let key = raw.trim().to_lowercase();
        if key.is_empty() {
            continue;
        }
        if !seen.insert(key) {
            continue;
        }
        let draft = draft_entity_from_triple_endpoint(&raw, occurred_at, affect, kind_hint);
        ctx.entity_drafts.push(draft);
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod backfill_tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    use crate::entities::EntityExtractor;
    use crate::graph::audit::{ExtractionFailure, ResolutionTrace};
    use crate::graph::edge::Edge;
    use crate::graph::entity::{Entity, EntityKind};
    use crate::graph::schema::Predicate;
    use crate::graph::store::{
        CandidateMatch, CandidateQuery, EntityMentions, GraphRead, GraphWrite, PipelineRunRow,
        ProposedPredicateStats,
    };
    use crate::graph::topic::KnowledgeTopic;
    use crate::graph::{ApplyReport, EdgeEnd, GraphDelta, GraphError};
    use crate::triple::Triple;
    use crate::triple_extractor::TripleExtractor;
    use crate::types::{MemoryLayer, MemoryRecord, MemoryType};

    use std::error::Error as StdError;
    use std::sync::Mutex as StdMutex;

    // --- Stub TripleExtractor: scripted output, sync per real trait ---
    struct StubTriples(Vec<Triple>);
    impl TripleExtractor for StubTriples {
        fn extract_triples(
            &self,
            _content: &str,
        ) -> Result<Vec<Triple>, Box<dyn StdError + Send + Sync>> {
            Ok(self.0.clone())
        }
    }

    // --- Stub GraphStore: returns empty for everything; never written.
    // Sufficient for resolve_for_backfill testing because:
    //   - search_candidates → empty → all entities CreateNew
    //   - find_edges → empty → all edges Add
    //   - get_entity is never called (no MergeInto path)
    //   - persist is NOT invoked by resolve_for_backfill.
    // Methods not exercised by resolve_for_backfill panic via
    // `unimplemented!()` so accidental future call paths fail loudly.
    struct StubStore;

    impl GraphRead for StubStore {
        fn get_entity(&self, _id: Uuid) -> Result<Option<Entity>, GraphError> {
            Ok(None)
        }
        fn list_entities_by_kind(
            &self,
            _kind: &EntityKind,
            _limit: usize,
        ) -> Result<Vec<Entity>, GraphError> {
            Ok(vec![])
        }
        fn search_candidates(
            &self,
            _q: &CandidateQuery,
        ) -> Result<Vec<CandidateMatch>, GraphError> {
            Ok(vec![])
        }
        fn resolve_alias(&self, _n: &str) -> Result<Option<Uuid>, GraphError> {
            Ok(None)
        }
        fn get_edge(&self, _id: Uuid) -> Result<Option<Edge>, GraphError> {
            Ok(None)
        }
        fn find_edges(
            &self,
            _s: Uuid,
            _p: &Predicate,
            _o: Option<&EdgeEnd>,
            _v: bool,
        ) -> Result<Vec<Edge>, GraphError> {
            Ok(vec![])
        }
        fn edges_of(
            &self,
            _id: Uuid,
            _p: Option<&Predicate>,
            _inv: bool,
        ) -> Result<Vec<Edge>, GraphError> {
            unimplemented!("edges_of: not used by resolve_for_backfill")
        }
        fn edges_into(
            &self,
            _id: Uuid,
            _p: Option<&Predicate>,
            _inv: bool,
        ) -> Result<Vec<Edge>, GraphError> {
            unimplemented!("edges_into: not used by resolve_for_backfill")
        }
        fn edges_as_of(
            &self,
            _id: Uuid,
            _t: chrono::DateTime<Utc>,
        ) -> Result<Vec<Edge>, GraphError> {
            unimplemented!("edges_as_of: not used by resolve_for_backfill")
        }
        fn traverse(
            &self,
            _start: Uuid,
            _depth: usize,
            _max_results: usize,
            _filter: &[Predicate],
        ) -> Result<Vec<(Uuid, Edge)>, GraphError> {
            unimplemented!("traverse: not used by resolve_for_backfill")
        }
        fn entities_in_episode(&self, _e: Uuid) -> Result<Vec<Uuid>, GraphError> {
            unimplemented!()
        }
        fn edges_in_episode(&self, _e: Uuid) -> Result<Vec<Uuid>, GraphError> {
            unimplemented!()
        }
        fn mentions_of_entity(&self, _e: Uuid) -> Result<EntityMentions, GraphError> {
            unimplemented!()
        }
        fn entities_linked_to_memory(&self, _m: &str) -> Result<Vec<Uuid>, GraphError> {
            unimplemented!()
        }
        fn memories_mentioning_entity(
            &self,
            _e: Uuid,
            _lim: usize,
        ) -> Result<Vec<String>, GraphError> {
            unimplemented!()
        }
        fn edges_sourced_from_memory(&self, _m: &str) -> Result<Vec<Edge>, GraphError> {
            unimplemented!()
        }
        fn get_topic(&self, _id: Uuid) -> Result<Option<KnowledgeTopic>, GraphError> {
            unimplemented!()
        }
        fn list_topics(
            &self,
            _ns: &str,
            _include_superseded: bool,
            _lim: usize,
        ) -> Result<Vec<KnowledgeTopic>, GraphError> {
            unimplemented!()
        }
        fn latest_pipeline_run_for_memory(
            &self,
            _m: &str,
        ) -> Result<Option<PipelineRunRow>, GraphError> {
            unimplemented!()
        }
        fn list_proposed_predicates(
            &self,
            _min_usage: u64,
        ) -> Result<Vec<ProposedPredicateStats>, GraphError> {
            unimplemented!()
        }
        fn list_failed_episodes(&self, _unresolved_only: bool) -> Result<Vec<Uuid>, GraphError> {
            unimplemented!()
        }
        fn list_namespaces(&self) -> Result<Vec<String>, GraphError> {
            unimplemented!()
        }
    }

    impl GraphWrite for StubStore {
        fn insert_entity(&mut self, _e: &Entity) -> Result<(), GraphError> {
            unimplemented!("insert_entity: persist not invoked by resolve_for_backfill")
        }
        fn update_entity_cognitive(
            &mut self,
            _id: Uuid,
            _activation: f64,
            _importance: f64,
            _identity_confidence: f64,
            _agent_affect: Option<serde_json::Value>,
        ) -> Result<(), GraphError> {
            unimplemented!()
        }
        fn touch_entity_last_seen(
            &mut self,
            _id: Uuid,
            _ls: chrono::DateTime<Utc>,
        ) -> Result<(), GraphError> {
            unimplemented!()
        }
        fn update_entity_embedding(
            &mut self,
            _id: Uuid,
            _emb: Option<&[f32]>,
        ) -> Result<(), GraphError> {
            unimplemented!()
        }
        fn upsert_alias(
            &mut self,
            _normalized: &str,
            _alias_raw: &str,
            _canonical_id: Uuid,
            _source_episode: Option<Uuid>,
        ) -> Result<(), GraphError> {
            unimplemented!()
        }
        fn merge_entities(
            &mut self,
            _winner: Uuid,
            _loser: Uuid,
            _batch_size: usize,
        ) -> Result<crate::graph::store::MergeReport, GraphError> {
            unimplemented!()
        }
        fn insert_edge(&mut self, _e: &Edge) -> Result<(), GraphError> {
            unimplemented!()
        }
        fn invalidate_edge(
            &mut self,
            _prior_id: Uuid,
            _successor_id: Uuid,
            _now: chrono::DateTime<Utc>,
        ) -> Result<(), GraphError> {
            unimplemented!()
        }
        fn supersede_edge(
            &mut self,
            _old: Uuid,
            _successor: &Edge,
            _at: chrono::DateTime<Utc>,
        ) -> Result<(), GraphError> {
            unimplemented!()
        }
        fn link_memory_to_entities(
            &mut self,
            _memory_id: &str,
            _entity_ids: &[(Uuid, f64, Option<String>)],
            _at: chrono::DateTime<Utc>,
        ) -> Result<(), GraphError> {
            unimplemented!()
        }
        fn upsert_topic(&mut self, _t: &KnowledgeTopic) -> Result<(), GraphError> {
            unimplemented!()
        }
        fn upsert_topic_containment(
            &mut self,
            _topic_id: Uuid,
            _member_ids: &[String],
            _namespace: &str,
        ) -> Result<(), GraphError> {
            unimplemented!()
        }
        fn supersede_topic(
            &mut self,
            _old: Uuid,
            _successor: Uuid,
            _at: chrono::DateTime<Utc>,
        ) -> Result<(), GraphError> {
            unimplemented!()
        }
        fn begin_pipeline_run(
            &mut self,
            _kind: PipelineKind,
            _input_summary: serde_json::Value,
        ) -> Result<Uuid, GraphError> {
            unimplemented!()
        }
        fn begin_pipeline_run_for_memory(
            &mut self,
            _kind: PipelineKind,
            _memory_id: &str,
            _episode_id: Uuid,
            _input_summary: serde_json::Value,
        ) -> Result<Uuid, GraphError> {
            unimplemented!()
        }
        fn finish_pipeline_run(
            &mut self,
            _run: Uuid,
            _status: RunStatus,
            _summary: Option<serde_json::Value>,
            _err: Option<&str>,
        ) -> Result<(), GraphError> {
            unimplemented!()
        }
        fn record_resolution_trace(&mut self, _t: &ResolutionTrace) -> Result<(), GraphError> {
            unimplemented!()
        }
        fn record_predicate_use(
            &mut self,
            _p: &Predicate,
            _raw: &str,
            _at: chrono::DateTime<Utc>,
        ) -> Result<(), GraphError> {
            unimplemented!()
        }
        fn record_extraction_failure(&mut self, _f: &ExtractionFailure) -> Result<(), GraphError> {
            unimplemented!()
        }
        fn mark_failure_resolved(
            &mut self,
            _id: Uuid,
            _at: chrono::DateTime<Utc>,
        ) -> Result<(), GraphError> {
            unimplemented!()
        }
        fn with_transaction(
            &mut self,
            _f: &mut dyn FnMut(&rusqlite::Transaction<'_>) -> Result<(), GraphError>,
        ) -> Result<(), GraphError> {
            unimplemented!()
        }
        fn apply_graph_delta(&mut self, _d: &GraphDelta) -> Result<ApplyReport, GraphError> {
            // resolve_for_backfill must NOT call apply — surface loudly
            // if a future change accidentally wires it through.
            panic!("apply_graph_delta should not be called by resolve_for_backfill")
        }
        fn set_namespace(&mut self, _ns: String) {
            // No-op: StubStore is namespace-agnostic (resolve_for_backfill
            // tests do not exercise namespace partitioning).
        }
    }

    // GraphStore is auto-impl'd via blanket `impl<T: GraphWrite> GraphStore for T`.

    struct StubReader;
    impl MemoryReader for StubReader {
        fn fetch(&self, _id: &str) -> Result<Option<(MemoryRecord, String)>, MemoryReadError> {
            // resolve_for_backfill takes &MemoryRecord directly and never
            // hits the reader. Surface loudly if that changes.
            Ok(None)
        }
    }

    fn fixture_memory(id: &str, content: &str) -> MemoryRecord {
        MemoryRecord {
            id: id.into(),
            content: content.into(),
            memory_type: MemoryType::Episodic,
            layer: MemoryLayer::Working,
            created_at: Utc.with_ymd_and_hms(2026, 4, 26, 12, 0, 0).unwrap(),
            occurred_at: None,
            access_times: vec![],
            working_strength: 1.0,
            core_strength: 0.0,
            importance: 0.5,
            pinned: false,
            consolidation_count: 0,
            last_consolidated: None,
            source: "backfill_test".into(),
            contradicts: None,
            contradicted_by: None,
            superseded_by: None,
            metadata: None,
        }
    }

    fn build_pipeline(triples: Vec<Triple>) -> ResolutionPipeline<StubStore> {
        let mr: Arc<dyn MemoryReader> = Arc::new(StubReader);
        ResolutionPipeline::new(
            mr,
            Arc::new(EntityExtractor::new(
                &crate::entities::EntityConfig::default(),
            )),
            Arc::new(StubTriples(triples)),
            Arc::new(StdMutex::new(StubStore)),
            crate::resolution::default_embedder(),
            PipelineConfig::default(),
        )
    }

    #[test]
    fn test_resolve_for_backfill_null_episode() {
        // Memory whose episode_id semantically is None (v0.2 row).
        let mem = fixture_memory("mem-null", "Alice works at Acme Corp.");
        let pipe = build_pipeline(vec![]);
        let delta = pipe.resolve_for_backfill(&mem, "").expect("backfill ok");
        // For backfill all edges (if present) carry `Some(Uuid::nil())`
        // per current persist code; that is the documented sentinel
        // and not a "new episode."
        for e in &delta.edges {
            assert_eq!(
                e.episode_id,
                Some(Uuid::nil()),
                "backfill edges must not mint new episodes"
            );
        }
    }

    #[test]
    fn test_resolve_for_backfill_with_episode() {
        // The current MemoryRecord type has no episode_id field, so this
        // test asserts the "no episode minted" property — equivalent to
        // null-episode case at the Rust-type level. This test is kept to
        // document the semantic (and to fail loudly if a future change
        // adds episode_id to MemoryRecord and we forget to wire it).
        let mem = fixture_memory("mem-eps", "Bob uses Rust.");
        let pipe = build_pipeline(vec![]);
        let delta = pipe.resolve_for_backfill(&mem, "").expect("backfill ok");
        for e in &delta.edges {
            assert_eq!(e.episode_id, Some(Uuid::nil()));
        }
    }

    #[test]
    fn test_resolve_for_backfill_idempotent() {
        let mem = fixture_memory("mem-idem", "Alice works at Acme Corp using Rust.");
        let pipe = build_pipeline(vec![]);
        let d1 = pipe.resolve_for_backfill(&mem, "").expect("first ok");
        let d2 = pipe.resolve_for_backfill(&mem, "").expect("second ok");
        // Canonical names are stable; entity ids are minted fresh per
        // run (CreateNew path mints v4 uuids), so equivalence is on the
        // shape, not the ids. Match what the design calls "equivalent
        // GraphDelta": same canonical entity names, same edge predicates.
        let names1: Vec<_> = d1
            .entities
            .iter()
            .map(|e| (e.canonical_name.clone(), e.kind.clone()))
            .collect();
        let names2: Vec<_> = d2
            .entities
            .iter()
            .map(|e| (e.canonical_name.clone(), e.kind.clone()))
            .collect();
        assert_eq!(names1, names2, "canonical entity names must match");

        let preds1: Vec<_> = d1
            .edges
            .iter()
            .map(|e| format!("{:?}", e.predicate))
            .collect();
        let preds2: Vec<_> = d2
            .edges
            .iter()
            .map(|e| format!("{:?}", e.predicate))
            .collect();
        assert_eq!(preds1, preds2, "edge predicates must match");
        assert_eq!(
            d1.mentions.len(),
            d2.mentions.len(),
            "mention count must match"
        );
        // memory_id derivation is deterministic for the same memory.
        assert_eq!(d1.memory_id, d2.memory_id);
    }

    // -----------------------------------------------------------------
    // ISS-077 — same-episode duplicate mentions must NOT split entities.
    //
    // Filed 2026-04-30 when `CreateNew` minted `Uuid::new_v4()`: two
    // "Caroline" drafts in one batch each missed the (empty) store,
    // each went CreateNew, and each got a DIFFERENT random id → split
    // entity, split mention edges. The proposed fix was an in-batch
    // resolution map inside `resolve_entities`.
    //
    // ISS-209 closed the gap by a stronger structural route: CreateNew
    // now mints a DETERMINISTIC id (`canonical_entity_id` over
    // `lowercase(name)|namespace`), so N same-name drafts in one batch
    // — or across batches, or across processes — all mint the SAME id
    // without needing any in-batch map. `apply_graph_delta` upserts by
    // PK, collapsing the duplicate entity rows into one; every mention
    // row points at that one id. These tests pin the contract so a
    // future revert to random ids fails loudly.
    // -----------------------------------------------------------------

    #[test]
    fn iss077_duplicate_drafts_in_one_batch_resolve_to_one_entity_id() {
        use crate::resolution::context::{DraftEntity, KindSource};

        // Two identical "Caroline" drafts in the SAME batch — the exact
        // ISS-077 repro shape (extractor/lift dedup bypassed on purpose:
        // this pins resolve_entities' own behavior, not upstream filters).
        let mem = fixture_memory("mem-iss077", "Caroline talked to Caroline's group.");
        let mut ctx = PipelineContext::new(mem, Uuid::nil(), None, "default".to_string());
        let draft = DraftEntity {
            canonical_name: "Caroline".into(),
            kind: EntityKind::Person,
            aliases: vec!["caroline".into()],
            subtype_hint: None,
            kind_source: KindSource::DictionaryMatch,
            first_seen: Utc.with_ymd_and_hms(2026, 4, 26, 12, 0, 0).unwrap(),
            last_seen: Utc.with_ymd_and_hms(2026, 4, 26, 12, 0, 0).unwrap(),
            somatic_fingerprint: None,
            embedding: None,
        };
        ctx.entity_drafts = vec![draft.clone(), draft];

        let pipe = build_pipeline(vec![]);
        let mut stats = ResolutionStats::default();
        let decisions = pipe
            .resolve_entities(&mut ctx, &mut stats)
            .expect("resolve ok");

        // Both drafts miss the empty StubStore → both CreateNew — and
        // BOTH must carry the same deterministic id.
        assert_eq!(decisions.len(), 2, "one decision per draft");
        assert_eq!(
            decisions[0].assigned_id, decisions[1].assigned_id,
            "ISS-077: same-batch duplicate mentions must map to ONE entity id"
        );

        // The delta's mention rows must both point at that single id, so
        // spreading activation sees one node with two mentions — never a
        // split pair it can't bridge.
        let delta = build_delta_with_policy(
            &ctx,
            &decisions,
            &[],
            crate::resolution::pipeline::OnTiebreakFailure::Conservative,
        );
        assert_eq!(delta.mentions.len(), 2, "both mentions persisted");
        assert_eq!(
            delta.mentions[0].entity_id, delta.mentions[1].entity_id,
            "ISS-077: mention edges must not split across duplicate entities"
        );
        let distinct: std::collections::HashSet<Uuid> =
            delta.entities.iter().map(|e| e.id).collect();
        assert_eq!(
            distinct.len(),
            1,
            "ISS-077: delta must carry exactly one distinct entity id, got {distinct:?}"
        );
    }

    #[test]
    fn iss077_repeated_triple_endpoint_lifts_to_one_draft() {
        // Upstream layer: `lift_novel_endpoints` dedups by lowercased
        // key, so "Caroline" appearing as the subject of two triples in
        // one episode yields ONE draft (plus one per distinct object).
        let mem = fixture_memory("mem-iss077-lift", "irrelevant");
        let mut ctx = PipelineContext::new(mem, Uuid::nil(), None, "default".to_string());
        ctx.extracted_triples = vec![
            Triple::new(
                "Caroline".to_string(),
                crate::triple::Predicate::RelatedTo,
                "Acme".to_string(),
                0.9,
            ),
            Triple::new(
                "caroline".to_string(), // case variant on purpose
                crate::triple::Predicate::RelatedTo,
                "painting".to_string(),
                0.9,
            ),
        ];
        lift_novel_endpoints(&mut ctx);

        let caroline_drafts = ctx
            .entity_drafts
            .iter()
            .filter(|d| d.canonical_name.eq_ignore_ascii_case("caroline"))
            .count();
        assert_eq!(
            caroline_drafts, 1,
            "lift must dedup case-variant repeats of the same endpoint"
        );
        assert_eq!(
            ctx.entity_drafts.len(),
            3,
            "caroline + acme + painting; got {:?}",
            ctx.entity_drafts
                .iter()
                .map(|d| &d.canonical_name)
                .collect::<Vec<_>>()
        );
    }
}

// ---------------------------------------------------------------------------
// ISS-048 — lift_novel_endpoints unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod deterministic_id_tests {
    use super::deterministic_entity_id;
    use crate::graph::entity::EntityKind;

    #[test]
    fn iss209_case_fold_collapses_to_one_id() {
        // The whole point of ISS-209: Caroline / caroline / CAROLINE are
        // the same person and must produce the same entity id.
        let a = deterministic_entity_id("Caroline", &EntityKind::Person, "default");
        let b = deterministic_entity_id("caroline", &EntityKind::Person, "default");
        let c = deterministic_entity_id("CAROLINE", &EntityKind::Person, "default");
        assert_eq!(a, b);
        assert_eq!(b, c);
    }

    #[test]
    fn iss209_whitespace_trimmed() {
        let a = deterministic_entity_id("Caroline", &EntityKind::Person, "default");
        let b = deterministic_entity_id("  Caroline  ", &EntityKind::Person, "default");
        assert_eq!(a, b);
    }

    #[test]
    fn iss209_deterministic_across_calls() {
        // Same inputs → same id every time (no Uuid::new_v4 randomness).
        let first = deterministic_entity_id("Melanie", &EntityKind::Person, "default");
        let second = deterministic_entity_id("Melanie", &EntityKind::Person, "default");
        assert_eq!(first, second);
    }

    #[test]
    fn iss209_kind_does_not_discriminate() {
        // ISS-209 identity contract: the entity id keys on
        // `lowercase(name)|namespace` ONLY. Kind is deliberately NOT part
        // of the key, so the same name in the same namespace always
        // collapses to one node regardless of how either writer classified
        // it. This is what lets the legacy mention-path node (kind stored
        // as `entity_type`) and the resolution structural node (kind stored
        // as `_legacy_kind`) unify. A name-level homonym (Person "Mercury"
        // vs Place "Mercury") collapsing is the accepted, documented
        // tradeoff — kind-level disambiguation belongs in a later
        // resolution pass, not the id hash.
        let person = deterministic_entity_id("Mercury", &EntityKind::Person, "default");
        let place = deterministic_entity_id("Mercury", &EntityKind::Place, "default");
        assert_eq!(person, place);
    }

    #[test]
    fn iss209_namespace_discriminates() {
        let a = deterministic_entity_id("Caroline", &EntityKind::Person, "default");
        let b = deterministic_entity_id("Caroline", &EntityKind::Person, "tenant-x");
        assert_ne!(a, b);
    }

    #[test]
    fn iss209_kind_ignored_across_taxonomies() {
        // The crux of the bug: the two writers use divergent kind
        // taxonomies. The id must be identical whatever kind is passed, so
        // both writers land on one node even when they disagree on kind.
        let p = deterministic_entity_id("R2D2", &EntityKind::Person, "default");
        let robot = deterministic_entity_id("R2D2", &EntityKind::other("Robot"), "default");
        let droid = deterministic_entity_id("R2D2", &EntityKind::other("Droid"), "default");
        assert_eq!(p, robot);
        assert_eq!(robot, droid);
    }

    #[test]
    fn iss209_distinct_names_distinct_ids() {
        let caroline = deterministic_entity_id("Caroline", &EntityKind::Person, "default");
        let melanie = deterministic_entity_id("Melanie", &EntityKind::Person, "default");
        assert_ne!(caroline, melanie);
    }
}

#[cfg(test)]
mod lift_tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    use crate::graph::entity::EntityKind;
    use crate::resolution::context::DraftEntity;
    use crate::triple::{Predicate, Triple};
    use crate::types::{MemoryLayer, MemoryType};
    use uuid::Uuid;

    fn fixture_ctx() -> PipelineContext {
        let mem = MemoryRecord {
            id: "mem-lift".into(),
            content: "irrelevant for lift step".into(),
            memory_type: MemoryType::Episodic,
            layer: MemoryLayer::Working,
            created_at: Utc.with_ymd_and_hms(2026, 4, 28, 9, 0, 0).unwrap(),
            occurred_at: None,
            access_times: vec![],
            working_strength: 1.0,
            core_strength: 0.0,
            importance: 0.5,
            pinned: false,
            consolidation_count: 0,
            last_consolidated: None,
            source: "lift_test".into(),
            contradicts: None,
            contradicted_by: None,
            superseded_by: None,
            metadata: None,
        };
        PipelineContext::new(mem, Uuid::nil(), None, String::new())
    }

    fn triple(subject: &str, object: &str) -> Triple {
        Triple::new(
            subject.to_string(),
            Predicate::RelatedTo,
            object.to_string(),
            0.9,
        )
    }

    #[test]
    fn pipeline_lifts_novel_edge_subjects_into_drafts() {
        // Given: pipeline saw an edge ("Caroline Martinez", works_at, "Acme")
        // but the EntityExtractor surfaced no mentions (entity_drafts empty).
        let mut ctx = fixture_ctx();
        ctx.extracted_triples
            .push(triple("Caroline Martinez", "Acme"));

        // When: lift runs.
        lift_novel_endpoints(&mut ctx);

        // Then: both endpoints become weak drafts ready for resolution.
        assert_eq!(
            ctx.entity_drafts.len(),
            2,
            "subject + object both lifted; got {:?}",
            ctx.entity_drafts
                .iter()
                .map(|d| d.canonical_name.as_str())
                .collect::<Vec<_>>()
        );

        let aliases: Vec<&str> = ctx
            .entity_drafts
            .iter()
            .map(|d| d.aliases[0].as_str())
            .collect();
        assert!(
            aliases.contains(&"caroline martinez"),
            "subject not lifted: {:?}",
            aliases
        );
        assert!(
            aliases.contains(&"acme"),
            "object not lifted: {:?}",
            aliases
        );

        // Kind is the weak `Other("unknown")` per draft_entity_from_triple_endpoint.
        for d in &ctx.entity_drafts {
            assert_eq!(d.kind, EntityKind::Other("unknown".into()));
        }
    }

    #[test]
    fn pipeline_lift_dedup_against_pattern_drafts() {
        // Given: EntityExtractor already surfaced "Caroline Martinez" as a
        // pattern-matched mention (entity_drafts has it via
        // draft_entity_from_mention, whose alias is the lowercase form).
        let mut ctx = fixture_ctx();
        ctx.entity_drafts.push(DraftEntity {
            canonical_name: "Caroline Martinez".to_string(),
            kind: EntityKind::Person,
            aliases: vec!["caroline martinez".to_string()],
            subtype_hint: None,
            kind_source: crate::resolution::context::KindSource::DictionaryMatch,
            first_seen: ctx.memory.created_at,
            last_seen: ctx.memory.created_at,
            somatic_fingerprint: None,
            embedding: None,
        });

        // The same name appears as a triple subject; "Acme" is novel.
        ctx.extracted_triples
            .push(triple("Caroline Martinez", "Acme"));

        // When: lift runs.
        lift_novel_endpoints(&mut ctx);

        // Then: dedup wins for "Caroline Martinez"; only "Acme" is added.
        // Total drafts: 1 (original Caroline) + 1 (lifted Acme) = 2.
        assert_eq!(
            ctx.entity_drafts.len(),
            2,
            "expected pattern-matched Caroline + lifted Acme; got {:?}",
            ctx.entity_drafts
                .iter()
                .map(|d| (d.canonical_name.as_str(), d.kind.clone()))
                .collect::<Vec<_>>()
        );

        // The pattern-matched Caroline must keep its original `Person` kind —
        // lift must not overwrite a stronger draft.
        let caroline = ctx
            .entity_drafts
            .iter()
            .find(|d| d.canonical_name == "Caroline Martinez")
            .expect("Caroline preserved");
        assert!(
            matches!(caroline.kind, EntityKind::Person),
            "lift overwrote pattern-matched Person draft: {:?}",
            caroline.kind
        );

        // Acme is the lifted weak draft.
        let acme = ctx
            .entity_drafts
            .iter()
            .find(|d| d.canonical_name == "Acme")
            .expect("Acme lifted");
        assert_eq!(acme.kind, EntityKind::Other("unknown".into()));
    }

    // -----------------------------------------------------------------------
    // ISS-072 GOAL-2 (A-clean) — kind hint propagation through lift.
    // -----------------------------------------------------------------------

    #[test]
    fn lift_propagates_subject_and_object_kind_hints_to_drafts() {
        // End-to-end check that kind hints attached to a Triple by
        // triple_extractor flow through lift_novel_endpoints onto the lifted
        // DraftEntity with kind_source = TripleHint.
        use crate::resolution::context::KindSource;

        let mut ctx = fixture_ctx();
        let mut t = triple("Caroline Martinez", "Acme");
        t.subject_kind_hint = Some(EntityKind::Person);
        t.object_kind_hint = Some(EntityKind::Organization);
        ctx.extracted_triples.push(t);

        lift_novel_endpoints(&mut ctx);

        let caroline = ctx
            .entity_drafts
            .iter()
            .find(|d| d.canonical_name == "Caroline Martinez")
            .expect("Caroline lifted");
        assert_eq!(caroline.kind, EntityKind::Person);
        assert_eq!(caroline.kind_source, KindSource::TripleHint);

        let acme = ctx
            .entity_drafts
            .iter()
            .find(|d| d.canonical_name == "Acme")
            .expect("Acme lifted");
        assert_eq!(acme.kind, EntityKind::Organization);
        assert_eq!(acme.kind_source, KindSource::TripleHint);
    }

    #[test]
    fn lift_without_hints_uses_default_source() {
        // Backward compat: triples without hints still produce drafts with
        // Other("unknown") + KindSource::Default — design §8 will let any
        // future signal upgrade them on merge.
        use crate::resolution::context::KindSource;

        let mut ctx = fixture_ctx();
        ctx.extracted_triples.push(triple("X", "Y")); // no hints set

        lift_novel_endpoints(&mut ctx);

        for draft in &ctx.entity_drafts {
            assert_eq!(draft.kind, EntityKind::Other("unknown".into()));
            assert_eq!(draft.kind_source, KindSource::Default);
        }
    }
}
