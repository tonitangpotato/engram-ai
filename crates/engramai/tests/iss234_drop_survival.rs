//! ISS-234 (Phase F / T39 prep): the storage layer must SURVIVE the legacy
//! `memories` table being dropped.
//!
//! These tests simulate the post-T39 shape — `DROP TABLE memories` (+ FTS
//! shadow) on a live DB — and exercise every Class-B/C site from the AC-3
//! audit (unguarded dual-writes + legacy utilities) to prove the
//! table-presence gating works. Pre-gating, each of these paths errored
//! with `no such table: memories`.
//!
//! NOTE: `Storage::new` re-creates `memories` at open (bootstrap still
//! creates legacy tables until AC-4 lands), so these tests drop the table
//! AFTER open and then drive the write paths on the live connection.

use engramai::storage::Storage;
use engramai::types::{MemoryLayer, MemoryRecord, MemoryType};
use rusqlite::params;
use tempfile::tempdir;

fn mk_record(id: &str, content: &str) -> MemoryRecord {
    MemoryRecord {
        id: id.to_string(),
        content: content.to_string(),
        memory_type: MemoryType::Factual,
        layer: MemoryLayer::Working,
        created_at: chrono::Utc::now(),
        occurred_at: None,
        access_times: vec![chrono::Utc::now()],
        working_strength: 1.0,
        core_strength: 0.0,
        importance: 0.5,
        pinned: false,
        consolidation_count: 0,
        last_consolidated: None,
        source: "iss234-test".to_string(),
        contradicts: None,
        contradicted_by: None,
        superseded_by: None,
        metadata: None,
    }
}

/// Open a unified-substrate Storage, seed `n` memories, then simulate T39:
/// drop the legacy tables on the live connection.
fn storage_with_memories_dropped(seed: &[&str]) -> (Storage, tempfile::TempDir) {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("iss234.db");
    let mut storage = Storage::with_unified_substrate(&db_path, true).unwrap();
    for id in seed {
        storage.add(&mk_record(id, &format!("content-{id}")), "default").unwrap();
    }
    storage
        .connection()
        .execute_batch(
            "DROP TABLE IF EXISTS memories_fts; \
             DROP TABLE IF EXISTS memories;",
        )
        .expect("simulate T39 drop");
    (storage, dir)
}

#[test]
fn iss234_supersede_survives_drop() {
    let (mut storage, _dir) = storage_with_memories_dropped(&["old-1", "new-1"]);
    storage
        .supersede("old-1", "new-1")
        .expect("ISS-234 Class-B: supersede must work without the memories table");

    // The nodes side carries the supersession.
    let sb: Option<String> = storage
        .connection()
        .query_row(
            "SELECT superseded_by FROM nodes WHERE id = 'old-1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(sb.as_deref(), Some("new-1"));
}

#[test]
fn iss234_supersede_bulk_and_unsupersede_survive_drop() {
    let (storage, _dir) = storage_with_memories_dropped(&["a", "b", "winner"]);
    let n = storage
        .supersede_bulk(&["a", "b"], "winner")
        .expect("ISS-234 Class-B: supersede_bulk must work without memories");
    assert_eq!(n, 2);

    storage
        .unsupersede("a")
        .expect("ISS-234 Class-B: unsupersede must work without memories");
    let sb: Option<String> = storage
        .connection()
        .query_row("SELECT superseded_by FROM nodes WHERE id = 'a'", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert!(sb.is_none(), "unsupersede clears nodes.superseded_by");
}

#[test]
fn iss234_store_raw_insight_survives_drop() {
    let (storage, _dir) = storage_with_memories_dropped(&[]);
    storage
        .store_raw("ins-1", "synthesized insight", "insight", 0.8, None)
        .expect("ISS-234 Class-B: store_raw must work without memories");

    let kind: String = storage
        .connection()
        .query_row(
            "SELECT node_kind FROM nodes WHERE id = 'ins-1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(kind, "insight");
    // access_log row landed (FK → nodes, not memories).
    let n: i64 = storage
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM access_log WHERE memory_id = 'ins-1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(n, 1);
}

#[test]
fn iss234_upsert_set_memory_survives_drop() {
    let (storage, _dir) = storage_with_memories_dropped(&[]);
    storage
        .upsert_set_memory(
            "eset-melanie-hobbies",
            "Melanie's hobbies: painting, running, pottery",
            0.7,
            None,
            Some("default"),
        )
        .expect("ISS-234 Class-B: upsert_set_memory must work without memories");

    let content: String = storage
        .connection()
        .query_row(
            "SELECT content FROM nodes WHERE id = 'eset-melanie-hobbies'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(content.contains("painting"));
}

#[test]
fn iss234_reopen_after_drop_bootstraps_cleanly() {
    // Class-C: rebuild_fts_if_needed runs at every open. After a T39-style
    // drop + version-key wipe it must early-return instead of erroring.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("iss234.db");
    {
        let mut storage = Storage::with_unified_substrate(&db_path, true).unwrap();
        storage.add(&mk_record("m1", "hello"), "default").unwrap();
        storage
            .connection()
            .execute_batch(
                "DROP TABLE IF EXISTS memories_fts; \
                 DROP TABLE IF EXISTS memories; \
                 DELETE FROM engram_meta WHERE key = 'fts_cjk_version';",
            )
            .unwrap();
    }
    // Reopen: bootstrap re-creates the (empty) legacy tables for now —
    // the point is that no migration step errors on the dropped state.
    let storage = Storage::with_unified_substrate(&db_path, true)
        .expect("ISS-234 Class-C: reopen after drop must not error");
    // The unified row survived the round-trip.
    let content: String = storage
        .connection()
        .query_row("SELECT content FROM nodes WHERE id = 'm1'", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(content, "hello");
}

#[test]
fn iss234_class_d_backfill_returns_empty_run_after_drop() {
    // Class-D: the Phase-C backfill EXISTS to read `memories`. Post-drop
    // it must return an empty completed run, not error.
    let (mut storage, _dir) = storage_with_memories_dropped(&[]);
    let run = engramai::substrate::backfill::backfill_memories_to_nodes(&mut storage, None)
        .expect("ISS-234 Class-D: backfill must no-op without memories");
    assert_eq!(run.rows_read, 0);
    assert_eq!(run.rows_inserted, 0);
    assert_eq!(run.legacy_table, "memories");
}

#[test]
fn iss234_class_d_v1_scan_returns_empty_page_after_drop() {
    // Class-D: the v1-metadata scan pages through `memories` looking for
    // rows to enqueue for backfill. Post-drop: empty page (terminates the
    // caller's pagination loop), not an error.
    let (storage, _dir) = storage_with_memories_dropped(&[]);
    let page = storage
        .list_v1_candidates_page(None, 100)
        .expect("ISS-234 Class-D: v1 scan must no-op without memories");
    assert!(page.is_empty());
}

#[test]
fn iss234_merge_enriched_into_survives_drop() {
    // Class-B: the dedup merge path (prod route for write-time dedup)
    // must merge on the nodes side only when memories is gone.
    let (mut storage, _dir) = storage_with_memories_dropped(&["keep-1"]);
    let em = engramai::enriched::EnrichedMemory::minimal(
        "content-keep-1 restated",
        engramai::dimensions::Importance::new(0.9),
        Some("iss234-test".to_string()),
        Some("default".to_string()),
    )
    .expect("minimal EnrichedMemory");
    storage
        .merge_enriched_into("keep-1", &em, 0.97)
        .expect("ISS-234 Class-B: merge_enriched_into must work without memories");

    // Importance merged onto the nodes row (max semantics).
    let imp: f64 = storage
        .connection()
        .query_row(
            "SELECT importance FROM nodes WHERE id = 'keep-1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(imp >= 0.9 - 1e-9, "merge must land on nodes (got {imp})");
}

// ---------------------------------------------------------------
// ISS-234 AC-4: the real drop API (drop_legacy_memories_tables)
// ---------------------------------------------------------------

#[test]
fn iss234_ac4_drop_api_happy_path_and_sticky() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("iss234.db");
    {
        let mut storage = Storage::with_unified_substrate(&db_path, true).unwrap();
        storage.add(&mk_record("m1", "hello"), "default").unwrap();
        storage.add(&mk_record("m2", "world"), "default").unwrap();

        // Under unified mode T34a means memories has no rows for these adds
        // (nodes only) — the projection precondition is trivially satisfied.
        let report = storage
            .drop_legacy_memories_tables()
            .expect("drop must succeed when all live rows are projected");
        assert!(report.dropped);
        assert_eq!(report.unprojected_rows, 0);

        // Tables gone.
        let n: i64 = storage
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('memories','memories_fts')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(n, 0, "legacy tables must be dropped");

        // Idempotent re-run.
        let again = storage.drop_legacy_memories_tables().expect("idempotent");
        assert!(!again.dropped);
    }

    // STICKY across reopen: create_schema must NOT resurrect the tables.
    {
        let storage = Storage::with_unified_substrate(&db_path, true)
            .expect("reopen after real drop");
        let n: i64 = storage
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('memories','memories_fts')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            n, 0,
            "ISS-234 AC-4: the drop marker must prevent create_schema from \
             resurrecting empty legacy tables on reopen"
        );
        // And the unified data still reads.
        let content: String = storage
            .connection()
            .query_row("SELECT content FROM nodes WHERE id = 'm1'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(content, "hello");
    }
}

#[test]
fn iss234_ac4_drop_refuses_when_rows_unprojected() {
    // A live legacy row with NO nodes counterpart must abort the drop —
    // dropping would destroy it.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("iss234.db");
    let storage = Storage::with_unified_substrate(&db_path, true).unwrap();
    // Raw legacy INSERT that bypasses the dual-write (simulates an
    // unbackfilled pre-unified row).
    storage
        .connection()
        .execute(
            "INSERT INTO memories (id, content, memory_type, layer, created_at) \
             VALUES ('legacy-orphan', 'unprojected', 'factual', 'working', 1000.0)",
            [],
        )
        .unwrap();

    let err = storage
        .drop_legacy_memories_tables()
        .expect_err("drop must refuse to destroy unprojected rows");
    assert!(
        err.to_string().contains("unprojected") || err.to_string().contains("nodes counterpart"),
        "error must explain the refusal: {err}"
    );

    // Table still there — nothing was dropped.
    let n: i64 = storage
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM memories",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(n, 1);
}

#[test]
fn iss234_ac4_soft_deleted_legacy_rows_do_not_block_drop() {
    // Soft-deleted legacy rows are NOT live data — they must not block.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("iss234-ac4-softdel.db");
    let storage = Storage::with_unified_substrate(&db_path, true).unwrap();
    storage
        .connection()
        .execute(
            "INSERT INTO memories (id, content, memory_type, layer, created_at, deleted_at) \
             VALUES ('dead-1', 'soft-deleted orphan', 'factual', 'working', 1000.0, '2026-01-01T00:00:00Z')",
            [],
        )
        .unwrap();

    let report = storage
        .drop_legacy_memories_tables()
        .expect("soft-deleted orphans must not block the drop");
    assert!(report.dropped);
    assert_eq!(report.live_rows_checked, 0);
}
