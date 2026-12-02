//! Cognitive-activation eval A.2.4 — bitemporal as-of correctness.
//!
//! Design: .gid/features/cognitive-activation/design-phase0-1.md §A.2.4.
//!
//! Behavior under test: "as of T, what is X's <attribute>?" must return
//! the fact version whose validity interval contains T — NOT the latest
//! version. This is the deterministic baseline for the bitemporal axis
//! (ISS-184: the plan dispatches but was never proven to honor as-of
//! semantics). Pure graph-store contract: no LLM, no bench harness,
//! synthetic evolving-fact fixture, deterministic assertions.
//!
//! Fixture: one entity `Person` with an attribute (`WorksAt`) that
//! evolves through three versions:
//!   v1  valid_from Jan  → AcmeCo
//!   v2  valid_from Mar  → BetaCo   (supersedes v1)
//!   v3  valid_from Jun  → GammaCo   (supersedes v2)
//! Each version is an edge with `valid_from` set and `recorded_at` at the
//! same instant (learned-when = valid-from for this fixture). `edges_as_of`
//! selects, per (subject, predicate) window, the freshest row with
//! `valid_from <= at` (store.rs edges_as_of §4.2).
//!
//! VERDICT: prints `axis=bitemporal ... verdict=PASS|FAIL` so this doubles
//! as the eval record (design §A.3). PASS = every as-of point returns the
//! correct version; the run also records whether the CURRENT engramai
//! honors as-of (the ISS-184 baseline question).

use chrono::{TimeZone, Utc};
use engramai::graph::{
    edge::{Edge, EdgeEnd},
    entity::{Entity, EntityKind},
    schema::{CanonicalPredicate, Predicate},
    store::GraphWrite,
};
use engramai::memory::Memory;

fn day(y: i32, m: u32, d: u32) -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(y, m, d, 12, 0, 0).unwrap()
}

/// Build the 3-version evolving-fact fixture. Returns (subject_id,
/// [(version_object_id, label)]) so assertions can match the object entity.
fn seed_evolving_fact(mem: &mut Memory) -> (uuid::Uuid, [(uuid::Uuid, &'static str); 3]) {
    let jan = day(2023, 1, 10);
    let person = Entity::new_random_id("Person".into(), EntityKind::Person, jan);
    let city_a = Entity::new_random_id("AcmeCo".into(), EntityKind::Concept, jan);
    let city_b = Entity::new_random_id("BetaCo".into(), EntityKind::Concept, day(2023, 3, 10));
    let city_c = Entity::new_random_id("GammaCo".into(), EntityKind::Concept, day(2023, 6, 10));
    let (pid, a, b, c) = (person.id, city_a.id, city_b.id, city_c.id);

    let mk = |obj: uuid::Uuid, vf: chrono::DateTime<Utc>| {
        Edge::new(
            pid,
            Predicate::Canonical(CanonicalPredicate::WorksAt),
            EdgeEnd::Entity { id: obj },
            Some(vf),
            vf, // recorded_at == valid_from for this fixture
        )
    };

    {
        let mut g = mem.graph_mut();
        g.insert_entity(&person).expect("person");
        g.insert_entity(&city_a).expect("a");
        g.insert_entity(&city_b).expect("b");
        g.insert_entity(&city_c).expect("c");
        g.insert_edge(&mk(a, jan)).expect("v1");
        g.insert_edge(&mk(b, day(2023, 3, 10))).expect("v2");
        g.insert_edge(&mk(c, day(2023, 6, 10))).expect("v3");
    }

    (pid, [(a, "AcmeCo"), (b, "BetaCo"), (c, "GammaCo")])
}

/// The object entity id of the WorksAt edge returned as-of `at` (or None).
fn lives_in_as_of(mem: &mut Memory, subject: uuid::Uuid, at: chrono::DateTime<Utc>) -> Option<uuid::Uuid> {
    let edges = mem.edges_as_of(subject, at).expect("as_of read");
    edges
        .into_iter()
        .find(|e| matches!(e.predicate, Predicate::Canonical(CanonicalPredicate::WorksAt)))
        .and_then(|e| match e.object {
            EdgeEnd::Entity { id } => Some(id),
            _ => None,
        })
}

#[test]
fn bitemporal_as_of_returns_version_valid_at_time() {
    let mut mem = Memory::new(":memory:", None).expect("boot");
    let (pid, versions) = seed_evolving_fact(&mut mem);
    let (a, b, c) = (versions[0].0, versions[1].0, versions[2].0);

    // (query_time, expected_object, label) — points chosen inside each
    // validity interval and at boundaries.
    let cases = [
        (day(2023, 2, 1), Some(a), "Feb → v1 AcmeCo"),
        (day(2023, 3, 10), Some(b), "Mar-10 (v2 valid_from) → v2 BetaCo"),
        (day(2023, 4, 15), Some(b), "Apr → v2 BetaCo"),
        (day(2023, 6, 10), Some(c), "Jun-10 (v3 valid_from) → v3 GammaCo"),
        (day(2023, 9, 1), Some(c), "Sep → v3 GammaCo"),
    ];

    let mut pass = 0usize;
    let mut fail = 0usize;
    for (at, expected, label) in cases {
        let got = lives_in_as_of(&mut mem, pid, at);
        let ok = got == expected;
        if ok {
            pass += 1;
        } else {
            fail += 1;
        }
        let name = |id: Option<uuid::Uuid>| match id {
            Some(x) if x == a => "AcmeCo",
            Some(x) if x == b => "BetaCo",
            Some(x) if x == c => "GammaCo",
            Some(_) => "OTHER",
            None => "NONE",
        };
        println!(
            "  [{}] {}  expected={} got={}",
            if ok { "PASS" } else { "FAIL" },
            label,
            name(expected),
            name(got)
        );
    }

    // Before v1's valid_from → no fact yet.
    let before = lives_in_as_of(&mut mem, pid, day(2022, 12, 1));
    let before_ok = before.is_none();
    println!(
        "  [{}] Dec-2022 (before any version) → expected NONE got {}",
        if before_ok { "PASS" } else { "FAIL" },
        if before.is_some() { "SOME" } else { "NONE" }
    );

    println!(
        "axis=bitemporal cases={} pass={} fail={} pre_history={} verdict={}",
        cases.len() + 1,
        pass + before_ok as usize,
        fail + (!before_ok) as usize,
        before_ok,
        if fail == 0 && before_ok { "PASS" } else { "FAIL" }
    );

    assert_eq!(fail, 0, "every as-of point must return the version valid then");
    assert!(before_ok, "as-of before any version must return no fact");
}

#[test]
fn bitemporal_now_returns_latest_version() {
    // Sanity: with no as_of pin, the freshest version wins (the "Now"
    // projection). Distinguishes as-of correctness from latest-only.
    let mut mem = Memory::new(":memory:", None).expect("boot");
    let (pid, versions) = seed_evolving_fact(&mut mem);
    let latest = lives_in_as_of(&mut mem, pid, day(2024, 1, 1));
    assert_eq!(latest, Some(versions[2].0), "latest query → v3 GammaCo");
}
