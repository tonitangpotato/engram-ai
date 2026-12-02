//! Integration tests for the v0.3 Knowledge Compiler.
//!
//! Drives `compile()` end-to-end against an in-memory `Memory` instance
//! using the deterministic stub `Summarizer` / `Embedder` shipped in
//! `summarizer.rs`. The default `EmbeddingInfomapClusterer` is the K2
//! engine under test; tests assert observable behavior at the
//! `CompileReport` + `list_topics` boundary, not internal counters.

use crate::knowledge_compile::*;
use crate::memory::Memory;

/// Build a `Memory` backed by a temp sqlite db. Mirrors the test-helper
/// pattern used in `compiler::api::tests`.
fn fresh_memory() -> Memory {
    Memory::new(":memory:", None).expect("in-memory Memory")
}

#[test]
fn empty_namespace_returns_zero_report() {
    let mut m = fresh_memory();
    let cfg = KnowledgeCompileConfig::for_test();
    let metrics = CompileMetrics::new();
    let clusterer = EmbeddingInfomapClusterer::default();
    let summarizer = FirstSentenceSummarizer;
    let embedder = IdentityEmbedder::new(384);

    let report = compile(
        &mut m,
        "test-ns",
        &cfg,
        &clusterer,
        &summarizer,
        &embedder,
        &metrics,
    )
    .expect("compile on empty namespace should not error");

    assert_eq!(report.candidates_considered, 0);
    assert_eq!(report.clusters_formed, 0);
    assert_eq!(report.topics_written, 0);
    assert_eq!(report.topics_superseded, 0);
    assert_eq!(report.llm_calls, 0);
}

#[test]
fn list_topics_initially_empty() {
    let mut m = fresh_memory();
    let topics = list_topics(&mut m, "test-ns", false, 100).expect("list_topics ok");
    assert!(topics.is_empty(), "fresh namespace must have no topics");
}

#[test]
fn config_defaults_match_design() {
    let cfg = KnowledgeCompileConfig::default();
    assert_eq!(cfg.compile_min_importance, 0.3);
    assert_eq!(cfg.compile_max_candidates_per_run, 5000);
    assert_eq!(cfg.topic_supersede_threshold, 0.5);
}

#[test]
fn metrics_start_at_zero() {
    let m = CompileMetrics::new();
    assert_eq!(m.candidates_total(), 0);
    assert_eq!(m.clusters_total(), 0);
    assert_eq!(m.topics_written_total(), 0);
    assert_eq!(m.topics_superseded_total(), 0);
    assert_eq!(m.llm_calls_total(), 0);
}

// ════════════════════════════════════════════════════════════════════════
//  Memory::compile_knowledge wiring tests (ISS-051 §A.2)
//
//  These tests assert that the public `Memory::compile_knowledge*` entry
//  points actually drive the K1→K3 pipeline (write a row into
//  `graph_pipeline_runs`) — not the old zero-counter stub.
//
//  We test against `compile_knowledge_with` (deterministic injection)
//  rather than `compile_knowledge` (env-based) to avoid touching
//  process-global env state, which is racy under parallel `cargo test`
//  and would interact with `Memory::auto_configure_extractor` reading
//  `ANTHROPIC_*` in other tests in this crate.
// ════════════════════════════════════════════════════════════════════════

/// Count rows in `graph_pipeline_runs` for a given namespace.
fn count_pipeline_runs(m: &mut Memory, namespace: &str) -> i64 {
    let conn = m.storage_mut().connection_mut();
    conn.query_row(
        "SELECT COUNT(*) FROM graph_pipeline_runs
         WHERE namespace = ?1 AND kind = 'knowledge_compile'",
        [namespace],
        |row| row.get(0),
    )
    .expect("count query")
}

/// Build a Memory that has a non-functional but `is_some()` embedding
/// provider — sufficient for the empty-namespace path that never
/// actually calls `embed()`. We point it at a non-existent Ollama host
/// so accidentally activating the embed path errors loudly instead of
/// silently hitting a real model.
fn memory_with_dummy_embedder() -> Memory {
    let mut m = fresh_memory();
    let cfg = crate::embeddings::EmbeddingConfig::ollama("nonexistent-model", 768);
    let provider = crate::embeddings::EmbeddingProvider::new(cfg);
    m.set_embedding_provider_for_test(provider);
    m
}

#[test]
fn compile_knowledge_with_drives_real_pipeline_not_stub() {
    // Stub-buster: the pre-ISS-051 implementation returned a zero-counter
    // `CompileReport` without touching the database. A real run *must*
    // write a `graph_pipeline_runs` row even on an empty namespace.
    let mut m = memory_with_dummy_embedder();
    let summarizer = FirstSentenceSummarizer; // Never actually called here.

    let pre = count_pipeline_runs(&mut m, "test-ns");
    let report = m
        .compile_knowledge_with("test-ns", &summarizer)
        .expect("empty-namespace compile must succeed");
    let post = count_pipeline_runs(&mut m, "test-ns");

    assert_eq!(
        post - pre,
        1,
        "compile_knowledge must write exactly one graph_pipeline_runs row \
         (proves the stub was replaced); got delta={}",
        post - pre
    );
    assert_eq!(report.candidates_considered, 0);
    assert_eq!(report.clusters_formed, 0);
    assert_eq!(report.topics_written, 0);
    assert_ne!(
        report.run_id,
        uuid::Uuid::nil(),
        "run_id must be a real ledger uuid, not nil"
    );
}

#[test]
fn compile_knowledge_with_errors_when_no_embedder() {
    let mut m = fresh_memory();
    // Force embedding to None even if Ollama happens to be running on
    // this host (otherwise Memory::new auto-detects and configures one).
    m.clear_embedding_provider_for_test();
    let summarizer = FirstSentenceSummarizer;

    let err = m
        .compile_knowledge_with("test-ns", &summarizer)
        .expect_err("must error when embedding=None");
    let msg = err.to_string();
    assert!(
        msg.contains("embedding") || msg.contains("embedder"),
        "error must mention the embedder requirement; got: {msg}"
    );
}

#[test]
fn compile_knowledge_restores_embedder_on_success() {
    // Regression guard for the `take()` / restore pattern: after a
    // successful run, `Memory::embedding` must still be `Some` so
    // subsequent calls (e.g. memory store + embed) keep working.
    let mut m = memory_with_dummy_embedder();
    let summarizer = FirstSentenceSummarizer;

    assert!(
        m.has_embedding_support(),
        "precondition: embedder installed"
    );
    let _ = m
        .compile_knowledge_with("test-ns", &summarizer)
        .expect("compile ok");
    assert!(
        m.has_embedding_support(),
        "embedder must be restored after compile_knowledge"
    );
}

// ─────────────────────────────────────────────────────────────────────
// ISS-244: K1 watermark round-trip. The watermark is written into
// `output_summary.high_water_created_at` ONLY on a successful, non-empty
// run so that the next run's candidate selection is incremental.
// ─────────────────────────────────────────────────────────────────────

/// Read the latest `knowledge_compile` run's `output_summary` JSON.
fn latest_output_summary(m: &mut Memory, namespace: &str) -> Option<serde_json::Value> {
    let conn = m.storage_mut().connection_mut();
    let raw: Option<String> = conn
        .query_row(
            "SELECT output_summary FROM graph_pipeline_runs \
             WHERE namespace = ?1 AND kind = 'knowledge_compile' \
             ORDER BY started_at DESC LIMIT 1",
            [namespace],
            |row| row.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten();
    raw.and_then(|s| serde_json::from_str(&s).ok())
}

#[test]
fn iss244_empty_run_does_not_write_watermark() {
    // AC-3 (empty-batch arm): a successful run over an empty namespace
    // must NOT emit a watermark — there is nothing to advance past, and a
    // spurious watermark would be indistinguishable from real progress.
    let mut m = memory_with_dummy_embedder();
    let summarizer = FirstSentenceSummarizer;

    let _ = m
        .compile_knowledge_with("iss244-empty", &summarizer)
        .expect("empty compile ok");

    let summary = latest_output_summary(&mut m, "iss244-empty")
        .expect("run row must exist with an output_summary");
    assert!(
        summary.get("high_water_created_at").is_none(),
        "empty run must not write high_water_created_at; got {summary}"
    );
    // Base counters still present (regression: we didn't break the schema).
    assert_eq!(summary["topics_written"], serde_json::json!(0));
}

#[test]
fn iss244_successful_nonempty_run_writes_watermark() {
    // AC-1: a successful run that actually compiled candidates writes
    // `high_water_created_at` = the newest created_at of the batch.
    let mut m = memory_with_dummy_embedder();

    // Two related memories above the 0.3 importance floor so K2 can form a
    // cluster. IdentityEmbedder makes embeddings deterministic.
    m.add_to_namespace(
        "The trader engine reconciles positions against the IBKR gateway each morning.",
        crate::types::MemoryType::Episodic,
        Some(0.8),
        None,
        None,
        Some("iss244-nonempty"),
    )
    .expect("add m1");
    m.add_to_namespace(
        "Position reconciliation compares the trader database against the live IBKR account.",
        crate::types::MemoryType::Episodic,
        Some(0.8),
        None,
        None,
        Some("iss244-nonempty"),
    )
    .expect("add m2");

    let cfg = KnowledgeCompileConfig::for_test();
    let metrics = CompileMetrics::new();
    let clusterer = EmbeddingInfomapClusterer::default();
    let summarizer = FirstSentenceSummarizer;
    let embedder = IdentityEmbedder::new(384);

    let report = compile(
        &mut m,
        "iss244-nonempty",
        &cfg,
        &clusterer,
        &summarizer,
        &embedder,
        &metrics,
    )
    .expect("compile ok");
    assert!(
        report.candidates_considered >= 2,
        "both memories must be eligible; got {}",
        report.candidates_considered
    );

    let summary = latest_output_summary(&mut m, "iss244-nonempty")
        .expect("run row must exist");
    let wm = summary
        .get("high_water_created_at")
        .and_then(|v| v.as_f64());
    assert!(
        wm.is_some(),
        "successful non-empty run must write high_water_created_at; got {summary}"
    );
    assert!(
        wm.unwrap() > 0.0,
        "watermark must be a real created_at timestamp; got {wm:?}"
    );
}

#[test]
fn iss244_second_run_is_incremental() {
    // AC-2 + AC-4: after run 1 sets the watermark, run 2 over the SAME
    // namespace with NO new memories must consider ZERO candidates — proof
    // that selection advanced past the first batch instead of re-scanning
    // it forever (the pre-fix bug).
    let mut m = memory_with_dummy_embedder();

    for i in 0..3 {
        m.add_to_namespace(
            &format!("Micron earnings analysis note number {i} about revenue and EPS beats."),
            crate::types::MemoryType::Episodic,
            Some(0.7),
            None,
            None,
            Some("iss244-incr"),
        )
        .expect("add");
    }

    let cfg = KnowledgeCompileConfig::for_test();
    let metrics = CompileMetrics::new();
    let clusterer = EmbeddingInfomapClusterer::default();
    let summarizer = FirstSentenceSummarizer;
    let embedder = IdentityEmbedder::new(384);

    let run1 = compile(&mut m, "iss244-incr", &cfg, &clusterer, &summarizer, &embedder, &metrics)
        .expect("run1 ok");
    assert!(
        run1.candidates_considered >= 3,
        "run1 must see all 3 memories; got {}",
        run1.candidates_considered
    );

    // No new memories added → the watermark from run1 must make run2
    // effectively incremental. Because `read_watermark` uses `>= wm`
    // (to never drop a same-second memory), at most the single boundary
    // memory whose created_at == watermark may be re-considered — this is
    // the intentional, idempotent boundary behavior (K3 supersession
    // dedups it). The pre-fix bug re-scanned ALL 3 every run; the fix
    // bounds it to the boundary tie only.
    let run2 = compile(&mut m, "iss244-incr", &cfg, &clusterer, &summarizer, &embedder, &metrics)
        .expect("run2 ok");
    assert!(
        run2.candidates_considered <= 1,
        "run2 must be incremental — at most the same-second boundary \
         memory may re-appear, not the whole batch; got {} of 3 \
         (this is the ISS-244 regression if it's 3)",
        run2.candidates_considered
    );
}

// ---------------------------------------------------------------------------
// ISS-078 — cluster-collapse guard.
//
// The guard predicate `is_oversized_cluster` decides whether a K2 cluster is
// the corpus restated (skip) or a genuine theme (compile). These tests pin
// the boundary behavior deterministically, then a smoke test proves a normal
// small run is unaffected (guard does not fire on healthy clusters).
// ---------------------------------------------------------------------------

#[test]
fn iss078_guard_skips_super_cluster_covering_all_memories() {
    // 40 same-topic memories collapse into ONE cluster of 40 out of 40
    // candidates = 100% coverage > 50% default → oversized → skip.
    assert!(
        is_oversized_cluster(40, 40, 0.5, 20),
        "a cluster covering 100% of candidates must be oversized"
    );
    // Exactly at the boundary is NOT oversized (strict `>`): 20 of 40 = 50%.
    assert!(
        !is_oversized_cluster(20, 40, 0.5, 20),
        "a cluster at exactly the coverage threshold is kept (strict >)"
    );
    // Just over the boundary IS oversized: 21 of 40 = 52.5%.
    assert!(
        is_oversized_cluster(21, 40, 0.5, 20),
        "a cluster just over the coverage threshold is oversized"
    );
}

#[test]
fn iss078_guard_keeps_balanced_four_topic_clusters() {
    // 4 topics × 10 memories = 40 candidates, each cluster covers 25% < 50%
    // → none oversized → all four compile.
    for _ in 0..4 {
        assert!(
            !is_oversized_cluster(10, 40, 0.5, 20),
            "a 25%-coverage cluster (4-topic split) must be kept"
        );
    }
}

#[test]
fn iss078_guard_disabled_at_coverage_one() {
    // `max_cluster_coverage = 1.0` disables the guard entirely — even a
    // full-corpus cluster is compiled (restores pre-guard behavior).
    assert!(!is_oversized_cluster(40, 40, 1.0, 20));
    assert!(!is_oversized_cluster(1000, 1000, 1.0, 20));
}

#[test]
fn iss078_guard_zero_candidates_never_oversized() {
    // Defensive: never divides by zero. The real compile path returns early
    // on an empty candidate set, but the predicate must be total.
    assert!(!is_oversized_cluster(0, 0, 0.5, 20));
}

#[test]
fn iss078_guard_does_not_punish_small_runs() {
    // The small-namespace false-positive the guard must avoid: a small run
    // legitimately forms one topic covering most/all of it. Below the
    // `min_run` floor the guard NEVER fires, regardless of coverage.
    // 2-of-2 (100%), 3-of-3 (100%), 3-of-5 (60%) are all normal for small
    // corpora — NOT the homogeneous-collapse pathology (which needs many
    // memories collapsing into one super-cluster).
    assert!(!is_oversized_cluster(2, 2, 0.5, 20), "2-memory run: never guarded");
    assert!(!is_oversized_cluster(3, 3, 0.5, 20), "3-memory run: never guarded");
    assert!(!is_oversized_cluster(3, 5, 0.5, 20), "5-memory run: never guarded");
    // Exactly at the floor with a super-cluster → the guard now applies.
    assert!(
        is_oversized_cluster(20, 20, 0.5, 20),
        "at the floor a 100% cluster is the collapse pathology"
    );
    // One below the floor → still not guarded even at 100% coverage.
    assert!(
        !is_oversized_cluster(19, 19, 0.5, 20),
        "just below the floor: single topic is still legitimate"
    );
}

#[test]
fn iss078_healthy_small_run_is_unaffected_by_guard() {
    // Two distinct-but-related memories → at most a 2-of-2 cluster. The
    // default IdentityEmbedder gives distinct texts orthogonal vectors, so
    // the clusterer forms per-topic clusters, none covering >50% of a
    // multi-candidate run. The guard must never skip on a normal small run:
    // `clusters_skipped_oversized` stays 0 and topics can still be written.
    let mut m = memory_with_dummy_embedder();
    for i in 0..4 {
        m.add_to_namespace(
            &format!(
                "Distinct theme number {i}: an unrelated subject with its own vocabulary and ideas."
            ),
            crate::types::MemoryType::Episodic,
            Some(0.8),
            None,
            None,
            Some("iss078-healthy"),
        )
        .expect("add distinct memory");
    }

    let cfg = KnowledgeCompileConfig::for_test();
    let metrics = CompileMetrics::new();
    let clusterer = EmbeddingInfomapClusterer::default();
    let summarizer = FirstSentenceSummarizer;
    let embedder = IdentityEmbedder::new(384);

    let report = compile(
        &mut m,
        "iss078-healthy",
        &cfg,
        &clusterer,
        &summarizer,
        &embedder,
        &metrics,
    )
    .expect("compile ok");

    assert_eq!(
        report.clusters_skipped_oversized, 0,
        "guard must not fire on a healthy multi-topic run; report={report:?}"
    );
}

// ---------------------------------------------------------------------
// Non-default embedding dimension (bge-m3 = 1024).
// ---------------------------------------------------------------------

/// A topic written with a 1024-d embedder must be readable by the next
/// compile run. Before the fix every `SqliteGraphStore` in this module was
/// built at the crate-default 768, so the first persist failed the dim
/// check and — had one slipped in — every later `list_topics` (the
/// supersession scan) failed with `Invariant("entity embedding dim mismatch")`.
#[test]
fn persist_cluster_round_trips_non_default_dim() {
    const DIM: usize = 1024;
    let mut m = fresh_memory();
    let cfg = crate::embeddings::EmbeddingConfig::ollama("nonexistent-1024", DIM);
    m.set_embedding_config_for_test(cfg);

    let mut ids = Vec::new();
    for i in 0..3 {
        ids.push(
            m.add_to_namespace(
                &format!("Seedream 5 rejects sequential_image_generation, note {i}."),
                crate::types::MemoryType::Factual,
                Some(0.7),
                None,
                None,
                Some("dim-ns"),
            )
            .expect("add"),
        );
    }
    let run_id = {
        let conn = m.storage_mut().connection_mut();
        let mut store = crate::graph::store::SqliteGraphStore::new(conn)
            .with_namespace("dim-ns")
            .with_embedding_dim(DIM);
        store
            .begin_pipeline_run(
                crate::graph::audit::PipelineKind::KnowledgeCompile,
                serde_json::json!({}),
            )
            .expect("begin run")
    };
    let cluster = ProtoCluster { memory_ids: ids, cluster_weights: serde_json::json!({}) };
    let metrics = CompileMetrics::new();
    persist_cluster(
        &mut m,
        "dim-ns",
        run_id,
        &cluster,
        &KnowledgeCompileConfig::for_test(),
        &FirstSentenceSummarizer,
        &IdentityEmbedder::new(DIM),
        &metrics,
    )
    .expect("persist at 1024-d must succeed");

    // Read back through the same path the next run's supersession scan uses.
    let topics = list_topics(&mut m, "dim-ns", false, 100).expect("list_topics at 1024-d");
    assert_eq!(topics.len(), 1);
    assert_eq!(topics[0].embedding.as_ref().map(|v| v.len()), Some(DIM));
}
