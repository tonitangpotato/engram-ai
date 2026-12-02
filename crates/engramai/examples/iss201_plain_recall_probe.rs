//! ISS-201 decisive test: does the PLAIN semantic channel (FTS+embedding+ACT-R,
//! `Memory::recall`) surface the conversational gold that the typed graph plans
//! (Hybrid/Abstract via `graph_query_locked`) miss?
//!
//! recall() finds gold but graph_query_locked() misses → typed plans lack a
//! baseline semantic sub-plan channel (or classifier over-routes the factoid).
//! recall() ALSO misses → retrieval itself can't reach the gold (deeper bug).
//!
//! Usage:
//!   ENGRAM_BENCH_UNIFIED_SUBSTRATE=1 SUBSTRATE_DB=<path> \
//!   cargo run --release --example iss201_plain_recall_probe

use engramai::retrieval::api::{GraphQuery, ScoredResult};
use engramai::retrieval::classifier::Intent;
use engramai::{Memory, MemoryConfig};

fn main() {
    let db = std::env::var("SUBSTRATE_DB").expect("set SUBSTRATE_DB to the substrate.db path");
    let unified = std::env::var("ENGRAM_BENCH_UNIFIED_SUBSTRATE").as_deref() == Ok("1");

    let mut cfg = MemoryConfig::default();
    cfg.unified_substrate = unified;
    let mut memory = Memory::new(&db, Some(cfg))
        .expect("open existing substrate")
        .with_graph_store(&db)
        .expect("install graph store on substrate");

    let queries = [
        ("q52", "What are Melanie's pets' names?"),
        ("q52b", "What are the names of Melanie's cats?"),
        ("q52c", "Melanie pets Luna Oliver Bailey"), // keyword form
    ];
    let gold = ["luna", "oliver", "bailey"];
    let is_gold = |s: &str| {
        let c = s.to_lowercase();
        gold.iter().any(|m| c.contains(m))
    };

    for (qid, qtext) in queries {
        println!("\n================ {qid}: {qtext:?} ================");

        // --- Channel A: plain semantic recall (no graph classifier) ---
        println!("--- PLAIN recall() (FTS+embed+ACT-R) ---");
        match memory.recall(qtext, 10, None, None) {
            Ok(results) => {
                let mut any = false;
                for (i, r) in results.iter().enumerate() {
                    let hit = is_gold(&r.record.content);
                    any |= hit;
                    let snippet: String = r.record.content.chars().take(90).collect();
                    println!(
                        "  [{i}] act={:.4} conf={:.3} {snippet}{}",
                        r.activation,
                        r.confidence,
                        if hit { "  <<< GOLD" } else { "" }
                    );
                }
                println!("  PLAIN gold-in-top10: {any}");
            }
            Err(e) => println!("  recall error: {e}"),
        }

        // --- Channel B: graph_query_locked (full classifier + typed plans) ---
        println!("--- graph_query_locked() (classifier + typed plans) ---");
        match block_on(memory.graph_query_locked(GraphQuery::new(qtext).with_limit(10))) {
            Ok(r) => {
                let mut any = false;
                for (i, sr) in r.results.iter().enumerate() {
                    let (content, is_topic) = match sr {
                        ScoredResult::Memory { record, .. } => (record.content.clone(), false),
                        ScoredResult::Topic { topic, .. } => (topic.title.clone(), true),
                    };
                    let hit = is_gold(&content);
                    any |= hit;
                    let snippet: String = content.chars().take(90).collect();
                    let tag = if is_topic { "[TOPIC] " } else { "" };
                    println!(
                        "  [{i}] score={:.4} {tag}{snippet}{}",
                        sr.score(),
                        if hit { "  <<< GOLD" } else { "" }
                    );
                }
                println!("  plan_used={:?} GRAPH gold-in-top10: {any}", r.plan_used);
            }
            Err(e) => println!("  graph_query error: {e:?}"),
        }

        // --- Channel C: FORCE Factual (isolate routing from reachability) ---
        println!("--- graph_query_locked() FORCED Factual ---");
        match block_on(
            memory.graph_query_locked(
                GraphQuery::new(qtext)
                    .with_limit(10)
                    .with_intent(Intent::Factual),
            ),
        ) {
            Ok(r) => {
                let mut any = false;
                for (i, sr) in r.results.iter().enumerate() {
                    let content = match sr {
                        ScoredResult::Memory { record, .. } => record.content.clone(),
                        ScoredResult::Topic { topic, .. } => format!("[TOPIC] {}", topic.title),
                    };
                    let hit = is_gold(&content);
                    any |= hit;
                    let snippet: String = content.chars().take(90).collect();
                    println!(
                        "  [{i}] score={:.4} {snippet}{}",
                        sr.score(),
                        if hit { "  <<< GOLD" } else { "" }
                    );
                }
                println!("  FORCED-Factual gold-in-top10: {any}");
            }
            Err(e) => println!("  forced graph_query error: {e:?}"),
        }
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
