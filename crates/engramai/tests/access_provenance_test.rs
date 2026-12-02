//! ISS-252: background recalls must not inflate ACT-R activation.
//!
//! Live failure (rustclaw, 2026-11-18): hourly heartbeat recalls wrote an
//! access row per returned memory; activation rose; the same memories won
//! every later recall. These tests pin the fix: provenance on access rows,
//! only user accesses feed activation, bursts count once.

use engramai::{AccessSource, Memory, MemoryType};
use tempfile::tempdir;

fn mem() -> (tempfile::TempDir, Memory) {
    let dir = tempdir().unwrap();
    let p = dir.path().join("t.db");
    let m = Memory::new(p.to_str().unwrap(), None).unwrap();
    (dir, m)
}

fn accesses(m: &Memory, id: &str) -> usize {
    m.storage().get_access_times(id).unwrap().len()
}

#[test]
fn background_recalls_do_not_raise_activation() {
    let (_d, mut m) = mem();
    let id = m.add("heartbeat alert: disk recovered, thirty gigabytes free", MemoryType::Episodic, Some(0.5), Some("test"), None).unwrap();
    let before = accesses(&m, &id);
    let rec_before = m.get(&id).unwrap().unwrap().access_times.len();

    for _ in 0..25 {
        let r = m.with_access_source(AccessSource::Background, |m| m.recall("heartbeat disk", 5, None, None).unwrap());
        assert!(r.iter().any(|x| x.record.id == id), "the memory is still recallable");
    }
    assert_eq!(accesses(&m, &id), before, "background recalls must not feed activation");
    assert_eq!(m.get(&id).unwrap().unwrap().access_times.len(), rec_before);

    // …but they are still recorded, for observability.
    let n: i64 = m.storage().connection()
        .query_row("SELECT COUNT(*) FROM access_log WHERE memory_id = ? AND source = 'background'", [&id], |r| r.get(0))
        .unwrap();
    assert!(n >= 25, "background rows kept: {n}");

    // The source is restored afterwards: a user recall counts again.
    m.recall("heartbeat disk", 5, None, None).unwrap();
    assert_eq!(m.storage().access_source(), AccessSource::User);
}

#[test]
fn burst_of_user_accesses_counts_once() {
    // Ten accesses inside 60 s are one use, not ten.
    let ts: Vec<f64> = (0..10).map(|i| 1_000_000.0 + i as f64 * 3.0).collect();
    assert_eq!(engramai::storage::coalesce_accesses(&ts).len(), 1);
    let spread: Vec<f64> = (0..5).map(|i| 1_000_000.0 + i as f64 * 120.0).collect();
    assert_eq!(engramai::storage::coalesce_accesses(&spread).len(), 5);
    let mixed = vec![0.0, 10.0, 59.0, 61.0, 200.0, 230.0];
    assert_eq!(engramai::storage::coalesce_accesses(&mixed), vec![0.0, 61.0, 200.0]);
}
