//! ISS-201 short-circuit bucket classifier: for each of the 32 <150ms-retrieve
//! "I don't know" failures, run 3 channels (plain recall / classifier graph /
//! forced-Factual) on the FRESH fixed-extractor substrate and emit a compact
//! verdict per query: which channels surfaced the gold.
//!
//! Gold-detection: substring match on gold tokens (lowercased, words >=4 chars,
//! plus any quoted phrase). Reported as PLAIN/GRAPH/FORCED hit booleans + the
//! routed plan kind. Lets us bucket the 32 into:
//!   * REACHABLE-misrouted: FORCED hit but GRAPH miss → routing/regex fix
//!   * SEMANTIC-GAP:        all three miss → query↔gold embedding gap
//!   * RANKING:             PLAIN/FORCED hit but below classifier top-K
//!
//! Usage:
//!   ENGRAM_BENCH_UNIFIED_SUBSTRATE=1 SUBSTRATE_DB=<path> \
//!   QUERIES_JSON=/tmp/iss201_shortcircuit.json \
//!   cargo run --release --example iss201_shortcircuit_classify

use engramai::retrieval::api::{GraphQuery, ScoredResult};
use engramai::retrieval::classifier::Intent;
use engramai::{Memory, MemoryConfig};

fn gold_tokens(gold: &str) -> Vec<String> {
    let mut toks: Vec<String> = gold
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() >= 4)
        .map(|w| w.to_lowercase())
        .collect();
    // also keep quoted phrases verbatim (lowercased)
    if let (Some(a), Some(b)) = (gold.find('"'), gold.rfind('"')) {
        if b > a + 1 {
            toks.push(gold[a + 1..b].to_lowercase());
        }
    }
    toks.sort();
    toks.dedup();
    toks
}

fn hit(content: &str, toks: &[String]) -> bool {
    let c = content.to_lowercase();
    // require >=1 distinctive token match; for multi-token gold require >=1
    toks.iter().any(|t| c.contains(t))
}

fn main() {
    let db = std::env::var("SUBSTRATE_DB").expect("set SUBSTRATE_DB");
    let unified = std::env::var("ENGRAM_BENCH_UNIFIED_SUBSTRATE").as_deref() == Ok("1");
    let path = std::env::var("QUERIES_JSON").expect("set QUERIES_JSON");

    let mut cfg = MemoryConfig::default();
    cfg.unified_substrate = unified;
    let mut memory = Memory::new(&db, Some(cfg))
        .expect("open substrate")
        .with_graph_store(&db)
        .expect("graph store");

    let raw = std::fs::read_to_string(&path).expect("read QUERIES_JSON");
    let queries: serde_json::Value = serde_json::from_str(&raw).expect("parse");
    let arr = queries.as_array().expect("array");

    println!(
        "{:14} {:6} {:5} {:5} {:6} {:9}  bucket",
        "id", "plain", "graph", "force", "plan", "cat"
    );

    let mut counts = std::collections::BTreeMap::<&str, usize>::new();

    for q in arr {
        let qid = q["id"].as_str().unwrap_or("?");
        let qtext = q["question"].as_str().unwrap_or("");
        let cat = q["category"].as_str().unwrap_or("");
        let gold = match &q["gold"] {
            serde_json::Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        let toks = gold_tokens(&gold);

        // plain
        let plain = memory
            .recall(qtext, 10, None, None)
            .map(|rs| rs.iter().any(|r| hit(&r.record.content, &toks)))
            .unwrap_or(false);

        // classifier
        let (graph, plan) =
            match block_on(memory.graph_query_locked(GraphQuery::new(qtext).with_limit(10))) {
                Ok(r) => {
                    let h = r.results.iter().any(|sr| hit(&content_of(sr), &toks));
                    (h, format!("{:?}", r.plan_used))
                }
                Err(_) => (false, "ERR".into()),
            };

        // forced factual
        let force = block_on(
            memory.graph_query_locked(
                GraphQuery::new(qtext)
                    .with_limit(10)
                    .with_intent(Intent::Factual),
            ),
        )
        .map(|r| r.results.iter().any(|sr| hit(&content_of(sr), &toks)))
        .unwrap_or(false);

        let bucket = if graph {
            "OK-but-failed-gen" // gold in classifier top-10 yet bench said IDK → generation
        } else if force && !graph {
            "REACHABLE-misrouted" // forcing factual surfaces it → routing/regex
        } else if plain || force {
            "RANKING-edge" // some channel sees it but classifier truncates
        } else {
            "SEMANTIC-GAP" // no channel surfaces gold → embedding/extraction gap
        };
        *counts.entry(bucket).or_default() += 1;

        println!(
            "{qid:14} {:6} {:5} {:5} {plan:9} {cat:9}  {bucket}",
            yn(plain),
            yn(graph),
            yn(force),
        );
    }

    println!("\n=== bucket counts ===");
    for (k, v) in &counts {
        println!("  {v:3}  {k}");
    }
}

fn content_of(sr: &ScoredResult) -> String {
    match sr {
        ScoredResult::Memory { record, .. } => record.content.clone(),
        ScoredResult::Topic { topic, .. } => topic.title.clone(),
    }
}

fn yn(b: bool) -> &'static str {
    if b {
        "Y"
    } else {
        "."
    }
}

fn block_on<F: std::future::Future>(mut fut: F) -> F::Output {
    use std::pin::Pin;
    use std::sync::Arc;
    use std::task::{Context, Poll, Wake, Waker};
    struct W;
    impl Wake for W {
        fn wake(self: Arc<Self>) {}
    }
    let mut fut = unsafe { Pin::new_unchecked(&mut fut) };
    let waker = Waker::from(Arc::new(W));
    let mut cx = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(out) = fut.as_mut().poll(&mut cx) {
            return out;
        }
    }
}
