//! ISS-238 AC-2: enumeration-completeness END-TO-END through the full store path.
//!
//! AC-1 (unit + live extractor fixtures, `extractor.rs`) proved the extractor
//! NAMES every co-listed member. AC-2 proves those members SURVIVE the full
//! ingest pipeline — extraction → dimensions → dedup/merge → storage — and are
//! present in the stored memories a query would retrieve. The specific worry
//! is that write-time dedup/merge could collapse two per-item memories
//! ("John played Overwatch" / "John played Apex Legends") back into one and
//! drop a member, re-introducing the ISS-235 undercount at the storage layer
//! even though extraction did the right thing.
//!
//! Requires a live extractor (ANTHROPIC_AUTH_TOKEN) — `#[ignore]`d so CI
//! without a key stays green. Run:
//!   ANTHROPIC_AUTH_TOKEN=$(...) cargo test -p engramai --test iss238_enumeration_e2e -- --ignored --nocapture

use engramai::store_api::StorageMeta;
use engramai::types::MemoryType;
use engramai::{Memory, MemoryConfig};
use tempfile::tempdir;

/// Ingest `turn` through the full store path (live extractor auto-configured
/// from ANTHROPIC_AUTH_TOKEN), then return the concatenated text of every
/// stored memory in the namespace. `dedup` toggles write-time dedup/merge so
/// a failing run can distinguish an extraction miss from a dedup collapse.
fn ingest_and_dump_cfg(turn: &str, dedup: bool) -> String {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("iss238.db");
    let mut config = MemoryConfig::default();
    config.dedup_enabled = dedup;
    let mut mem = Memory::new(db_path.to_str().unwrap(), Some(config)).unwrap();
    mem.auto_configure_extractor();

    let meta = StorageMeta {
        memory_type_hint: Some(MemoryType::Episodic),
        ..Default::default()
    };
    mem.store_raw(turn, meta).expect("store_raw failed");

    let records = mem.recall_recent(100, None).unwrap();
    assert!(
        !records.is_empty(),
        "no memories stored — extraction returned nothing"
    );
    records
        .iter()
        .map(|r| r.content.clone())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Default-config ingest (dedup ON, production behavior).
fn ingest_and_dump(turn: &str) -> String {
    ingest_and_dump_cfg(turn, true)
}

/// ISS-238 fix ingest: dedup ON + enumeration guard ON. Proves the guard
/// stops the merge collapse while leaving normal dedup on.
fn ingest_and_dump_enum_guard(turn: &str) -> String {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("iss238.db");
    let mut config = MemoryConfig::default();
    config.dedup_enabled = true;
    config.dedup_enumeration_guard = true;
    let mut mem = Memory::new(db_path.to_str().unwrap(), Some(config)).unwrap();
    mem.auto_configure_extractor();

    let meta = StorageMeta {
        memory_type_hint: Some(MemoryType::Episodic),
        ..Default::default()
    };
    mem.store_raw(turn, meta).expect("store_raw failed");

    let records = mem.recall_recent(100, None).unwrap();
    assert!(!records.is_empty(), "no memories stored");
    records
        .iter()
        .map(|r| r.content.clone())
        .collect::<Vec<_>>()
        .join("\n")
}

fn assert_all_present(blob: &str, members: &[&str], fixture: &str) {
    let lower = blob.to_lowercase();
    let missing: Vec<&str> = members
        .iter()
        .copied()
        .filter(|m| !lower.contains(&m.to_lowercase()))
        .collect();
    assert!(
        missing.is_empty(),
        "ISS-238 AC-2 [{fixture}]: members dropped somewhere in the store path: {missing:?}\n\
         Stored memories:\n{blob}"
    );
}

/// ISS-238 BUG REPRODUCTION (expected to FAIL until the enumeration guard
/// is the default): dedup ON + guard OFF = production default before this
/// fix ships as default-on. The extractor names both members but dedup
/// merges the two per-item memories and drops Apex Legends. Kept as the
/// living repro of the storage-layer collapse; the passing counterpart is
/// `iss238_ac2_gaming_tournament_enum_guard_keeps_both`. `#[should_panic]`
/// so the suite is GREEN while the default stays legacy — flip to a plain
/// assertion when `dedup_enumeration_guard` becomes the default.
#[test]
#[ignore] // live extractor — requires ANTHROPIC_AUTH_TOKEN
#[should_panic(expected = "members dropped somewhere in the store path")]
fn iss238_ac2_gaming_tournament_dedup_on_guard_off_drops_member() {
    let blob = ingest_and_dump(
        "John: Thanks! We all pulled together for a great cause. My gaming pals \
         and I also played Overwatch and Apex Legends. Everyone had a blast \
         raising money for the kids' hospital. The atmosphere was awesome and \
         everyone was so competitive. In the end, we raised a good amount. \
         Feels good to use our love of gaming for good!",
    );
    assert_all_present(&blob, &["Overwatch", "Apex Legends"], "gaming-tournament");
}

/// ISS-238 AC-2 root-cause probe: the same gaming turn with dedup DISABLED.
/// If this passes while the dedup-ON test fails, the member loss is a
/// write-time dedup/merge collapse (two per-item memories "played Overwatch"
/// / "played Apex Legends" are >0.95 similar → merged, longer content wins,
/// the second member's memory is dropped) — NOT an extraction miss. This is
/// the storage-layer sibling of the ISS-239 count-undercount defect.
#[test]
#[ignore] // live extractor — requires ANTHROPIC_AUTH_TOKEN
fn iss238_ac2_gaming_tournament_no_dedup_keeps_both() {
    let blob = ingest_and_dump_cfg(
        "John: Thanks! We all pulled together for a great cause. My gaming pals \
         and I also played Overwatch and Apex Legends. Everyone had a blast \
         raising money for the kids' hospital. The atmosphere was awesome and \
         everyone was so competitive. In the end, we raised a good amount. \
         Feels good to use our love of gaming for good!",
        false, // dedup OFF
    );
    assert_all_present(
        &blob,
        &["Overwatch", "Apex Legends"],
        "gaming-tournament (dedup off)",
    );
}

/// ISS-238 FIX verification: dedup ON + enumeration guard ON. The extractor
/// tags the two per-item memories with a shared enumeration_group; the guard
/// refuses to merge same-group memories, so both members survive even with
/// dedup active. This is the passing counterpart to the dedup-ON bug case.
#[test]
#[ignore] // live extractor — requires ANTHROPIC_AUTH_TOKEN
fn iss238_ac2_gaming_tournament_enum_guard_keeps_both() {
    let blob = ingest_and_dump_enum_guard(
        "John: Thanks! We all pulled together for a great cause. My gaming pals \
         and I also played Overwatch and Apex Legends. Everyone had a blast \
         raising money for the kids' hospital. The atmosphere was awesome and \
         everyone was so competitive. In the end, we raised a good amount. \
         Feels good to use our love of gaming for good!",
    );
    assert_all_present(
        &blob,
        &["Overwatch", "Apex Legends"],
        "gaming-tournament (enum guard on)",
    );
}

#[test]
#[ignore] // live extractor — requires ANTHROPIC_AUTH_TOKEN
fn iss238_ac2_book_recommendations_members_survive_ingest() {
    // conv-47 turn — the conditionally-recommended "Expanse" was the member
    // dropped pre-fix. All three must be present in stored memories.
    let blob = ingest_and_dump(
        "John: Definitely! Two of my favorites are \"The Stormlight Archive\" \
         and \"Kingkiller Chronicle\". If SF is your thing, check out \
         \"The Expanse\" series. It's epic!",
    );
    assert_all_present(
        &blob,
        &["Stormlight Archive", "Kingkiller Chronicle", "Expanse"],
        "book-recommendations",
    );
}

/// ROOT FIX verification: dedup ON + event-identity gate ON (both shim
/// guards OFF). The DistinctObject rule must keep both enumeration
/// members via the capitalized-span signature alone — no enumeration_group
/// tag, no temporal window. This is the gate that supersedes both shims.
#[test]
#[ignore] // live extractor — requires ANTHROPIC_AUTH_TOKEN
fn iss238_event_identity_gate_keeps_both_members() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("iss238-ei.db");
    let mut config = MemoryConfig::default();
    config.dedup_enabled = true;
    config.dedup_event_identity = true; // the root fix, shims stay off
    let mut mem = Memory::new(db_path.to_str().unwrap(), Some(config)).unwrap();
    mem.auto_configure_extractor();

    let meta = engramai::store_api::StorageMeta {
        memory_type_hint: Some(MemoryType::Episodic),
        ..Default::default()
    };
    mem.store_raw(
        "John: Thanks! We all pulled together for a great cause. My gaming pals \
         and I also played Overwatch and Apex Legends. Everyone had a blast \
         raising money for the kids' hospital. The atmosphere was awesome and \
         everyone was so competitive. In the end, we raised a good amount. \
         Feels good to use our love of gaming for good!",
        meta,
    )
    .unwrap();

    let records = mem.recall_recent(100, None).unwrap();
    let blob = records
        .iter()
        .map(|r| r.content.clone())
        .collect::<Vec<_>>()
        .join("\n");
    assert_all_present(
        &blob,
        &["Overwatch", "Apex Legends"],
        "gaming-tournament (event-identity gate)",
    );
}
