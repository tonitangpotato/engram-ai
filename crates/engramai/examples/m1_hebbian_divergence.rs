//! ISS-241 / unified-memory-graph design §6.3 — M1 Hebbian divergence census.
//!
//! Question: does the Hebbian recall channel (weight 0.10, 7th of 7 signals)
//! change what recall returns, at all? If top-K sets don't diverge when the
//! channel is toggled on/off, the channel is inert and no quality A/B (nor
//! the decay-trace root fix) is justified.
//!
//! Method (read-only, zero LLM): for each memory that participates in a
//! FORMED hebbian link (strength >= 0.1), use its content head as a recall
//! query. Run recall twice — hebbian_recall_weight = 0.10 vs 0.0 — and
//! compare the top-10 ID SETS. This biases TOWARD divergence (querying with
//! linked-memory content maximizes the chance the channel matters), so a
//! low divergence here is an upper bound: if even these queries barely move,
//! the channel is inert in general.
//!
//! Run: cp engram-memory.db /tmp/m1-copy.db
//!      cargo run --example m1_hebbian_divergence --release -- /tmp/m1-copy.db

use std::collections::HashSet;

use engramai::{Memory, MemoryConfig};

fn top10_ids(mem: &mut Memory, query: &str) -> Vec<String> {
    match mem.recall(query, 10, None, None) {
        Ok(results) => results.into_iter().map(|r| r.record.id).collect(),
        Err(e) => {
            eprintln!("recall error for {query:?}: {e}");
            Vec::new()
        }
    }
}

fn jaccard(a: &[String], b: &[String]) -> f64 {
    let sa: HashSet<&String> = a.iter().collect();
    let sb: HashSet<&String> = b.iter().collect();
    let inter = sa.intersection(&sb).count() as f64;
    let uni = sa.union(&sb).count() as f64;
    if uni == 0.0 {
        1.0
    } else {
        inter / uni
    }
}

fn main() {
    let path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "/tmp/m1-copy.db".to_string());
    eprintln!("M1 divergence census on {path}");

    // 1. Collect the query set: content heads of memories in formed links.
    // Read them via a throwaway storage handle (raw SQL) so we don't depend
    // on a public list API.
    let linked_ids: Vec<String> = {
        let storage = engramai::storage::Storage::new(&path).expect("open storage");
        let conn = storage.connection();
        let mut stmt = conn
            .prepare(
                "SELECT DISTINCT id FROM (\
                     SELECT source_id AS id FROM hebbian_links WHERE strength >= 0.1 \
                     UNION \
                     SELECT target_id AS id FROM hebbian_links WHERE strength >= 0.1)",
            )
            .expect("prepare");
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .expect("query");
        rows.filter_map(|r| r.ok()).collect()
    };
    eprintln!("linked memories (query seeds): {}", linked_ids.len());

    // Resolve each id → content head (first ~120 chars) as the query text.
    let queries: Vec<(String, String)> = {
        let storage = engramai::storage::Storage::new(&path).expect("open storage");
        linked_ids
            .iter()
            .filter_map(|id| {
                storage.get(id).ok().flatten().map(|rec| {
                    let head: String = rec.content.chars().take(120).collect();
                    (id.clone(), head)
                })
            })
            .collect()
    };
    eprintln!("resolved query texts: {}", queries.len());

    // 2. Two Memory handles on the SAME db: channel ON (0.10) vs OFF (0.0).
    let mut cfg_on = MemoryConfig::default();
    cfg_on.hebbian_enabled = true;
    cfg_on.hebbian_recall_weight = 0.10;
    let mut mem_on = Memory::new(&path, Some(cfg_on)).expect("mem on");

    let mut cfg_off = MemoryConfig::default();
    cfg_off.hebbian_enabled = true; // still form/consume, but weight 0
    cfg_off.hebbian_recall_weight = 0.0;
    let mut mem_off = Memory::new(&path, Some(cfg_off)).expect("mem off");

    // 3. Census.
    let mut n = 0usize;
    let mut diverged = 0usize;
    let mut jaccard_sum = 0.0f64;
    let mut flips: Vec<(String, f64)> = Vec::new();

    for (qid, qtext) in &queries {
        if qtext.trim().is_empty() {
            continue;
        }
        let ids_on = top10_ids(&mut mem_on, qtext);
        let ids_off = top10_ids(&mut mem_off, qtext);
        if ids_on.is_empty() && ids_off.is_empty() {
            continue;
        }
        n += 1;
        let j = jaccard(&ids_on, &ids_off);
        jaccard_sum += j;
        if j < 1.0 {
            diverged += 1;
            flips.push((qid.clone(), j));
        }
        if n % 50 == 0 {
            eprintln!("  ...{n} queries processed, {diverged} diverged");
        }
    }

    // 4. Report.
    let pct = if n > 0 {
        100.0 * diverged as f64 / n as f64
    } else {
        0.0
    };
    let mean_j = if n > 0 { jaccard_sum / n as f64 } else { 1.0 };
    println!("\n==== M1 HEBBIAN DIVERGENCE CENSUS ====");
    println!("queries scored:        {n}");
    println!("diverged (top-10 set): {diverged} ({pct:.1}%)");
    println!("mean Jaccard:          {mean_j:.4}");
    println!();
    println!("VERDICT:");
    if pct < 2.0 {
        println!("  <2% divergence → channel INERT → STOP the Hebbian arm.");
        println!("  Keep the TTL patch as hygiene; do NOT build decay-trace.");
    } else {
        println!("  >=2% divergence → channel touches real queries.");
        println!("  Save the {} divergent queries below for M2 judgment.", flips.len());
    }
    println!();
    // Emit divergent query ids (for M2), most-divergent first.
    flips.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap());
    println!("divergent queries (qid, jaccard), up to 40:");
    for (qid, j) in flips.iter().take(40) {
        println!("  {qid}  jaccard={j:.3}");
    }
}
