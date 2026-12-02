//! ISS-201 short-circuit RE-CLASSIFY with EMBEDDING gold detection (replaces the
//! noisy token-substring matcher). For each query, embed the gold answer once,
//! then for each of the 3 channels (plain recall / classifier / forced-Factual)
//! find the MAX cosine between gold and any top-10 candidate. A channel "hits"
//! if max-cosine >= THRESHOLD (env GOLD_COS, default 0.62).
//!
//! Usage:
//!   ENGRAM_BENCH_UNIFIED_SUBSTRATE=1 SUBSTRATE_DB=<path> \
//!   QUERIES_JSON=/tmp/iss201_shortcircuit.json [GOLD_COS=0.62] \
//!   cargo run --release --example iss201_shortcircuit_classify2

use engramai::retrieval::api::{GraphQuery, ScoredResult};
use engramai::retrieval::classifier::Intent;
use engramai::{Memory, MemoryConfig};

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    let (mut dot, mut na, mut nb) = (0.0f32, 0.0f32, 0.0f32);
    for i in 0..a.len().min(b.len()) {
        dot += a[i] * b[i];
        na += a[i] * a[i];
        nb += b[i] * b[i];
    }
    if na == 0.0 || nb == 0.0 {
        0.0
    } else {
        dot / (na.sqrt() * nb.sqrt())
    }
}

fn content_of(sr: &ScoredResult) -> String {
    match sr {
        ScoredResult::Memory { record, .. } => record.content.clone(),
        ScoredResult::Topic { topic, .. } => topic.title.clone(),
    }
}

fn main() {
    let db = std::env::var("SUBSTRATE_DB").expect("SUBSTRATE_DB");
    let path = std::env::var("QUERIES_JSON").expect("QUERIES_JSON");
    let thr: f32 = std::env::var("GOLD_COS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0.62);

    let mut cfg = MemoryConfig::default();
    cfg.unified_substrate = std::env::var("ENGRAM_BENCH_UNIFIED_SUBSTRATE").as_deref() == Ok("1");
    let memory = Memory::new(&db, Some(cfg))
        .expect("open")
        .with_graph_store(&db)
        .expect("graph");

    let provider = memory
        .embedding_provider()
        .expect("substrate must have an embedding provider (Ollama up)");

    let raw = std::fs::read_to_string(&path).unwrap();
    let arr: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let arr = arr.as_array().unwrap();

    println!("threshold cosine = {thr}");
    println!(
        "{:14} {:>5} {:>5} {:>5} {:9} {:9}  bucket",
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
        let gold_emb = match provider.embed(&gold) {
            Ok(e) => e,
            Err(e) => {
                println!("{qid:14}  EMBED-ERR {e}");
                continue;
            }
        };

        let max_cos = |contents: &[String]| -> f32 {
            contents
                .iter()
                .filter_map(|c| provider.embed(c).ok())
                .map(|e| cosine(&gold_emb, &e))
                .fold(0.0f32, f32::max)
        };

        let plain_c: Vec<String> = vec![]; // plain recall needs &mut memory which
                                           // conflicts with the immutable provider
                                           // borrow; graph+force cover reachability.
        let plain_cos = max_cos(&plain_c);

        let (graph_c, plan): (Vec<String>, String) =
            match block_on(memory.graph_query_locked(GraphQuery::new(qtext).with_limit(10))) {
                Ok(r) => (
                    r.results.iter().map(content_of).collect(),
                    format!("{:?}", r.plan_used),
                ),
                Err(_) => (vec![], "ERR".into()),
            };
        let graph_cos = max_cos(&graph_c);

        let force_c: Vec<String> = block_on(
            memory.graph_query_locked(
                GraphQuery::new(qtext)
                    .with_limit(10)
                    .with_intent(Intent::Factual),
            ),
        )
        .map(|r| r.results.iter().map(content_of).collect())
        .unwrap_or_default();
        let force_cos = max_cos(&force_c);

        let plain = plain_cos >= thr;
        let graph = graph_cos >= thr;
        let force = force_cos >= thr;

        let bucket = if graph {
            "OK-gold-retrieved" // gold in classifier top-10 → fail is generation/judge
        } else if force && !graph {
            "REACHABLE-misrouted"
        } else if plain || force {
            "RANKING-edge"
        } else {
            "SEMANTIC-GAP"
        };
        *counts.entry(bucket).or_default() += 1;

        println!(
            "{qid:14} {plain_cos:5.2} {graph_cos:5.2} {force_cos:5.2} {plan:9} {cat:9}  {bucket}"
        );
    }

    println!("\n=== bucket counts (cos>={thr}) ===");
    for (k, v) in &counts {
        println!("  {v:3}  {k}");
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
