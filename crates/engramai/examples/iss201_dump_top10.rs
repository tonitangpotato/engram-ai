//! Dump the classifier top-10 for a small set so we can eyeball whether the
//! loose token "graph hit" in iss201_shortcircuit_classify is the TRUE gold
//! answer or a spurious common-token match. Prints every top-10 line + which
//! gold token (if any) it matched.

use engramai::retrieval::api::{GraphQuery, ScoredResult};
use engramai::{Memory, MemoryConfig};

fn main() {
    let db = std::env::var("SUBSTRATE_DB").expect("SUBSTRATE_DB");
    let path = std::env::var("QUERIES_JSON").expect("QUERIES_JSON");
    let mut cfg = MemoryConfig::default();
    cfg.unified_substrate = std::env::var("ENGRAM_BENCH_UNIFIED_SUBSTRATE").as_deref() == Ok("1");
    let memory = Memory::new(&db, Some(cfg))
        .expect("open")
        .with_graph_store(&db)
        .expect("graph");

    let raw = std::fs::read_to_string(&path).unwrap();
    let arr: serde_json::Value = serde_json::from_str(&raw).unwrap();
    for q in arr.as_array().unwrap() {
        let qid = q["id"].as_str().unwrap_or("?");
        let qtext = q["question"].as_str().unwrap_or("");
        let gold = q["gold"].as_str().unwrap_or("");
        let toks: Vec<String> = gold
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| w.len() >= 4)
            .map(|w| w.to_lowercase())
            .collect();
        println!("\n===== {qid}: {qtext}");
        println!("      GOLD: {gold:?}  tokens={toks:?}");
        let r = block_on(memory.graph_query_locked(GraphQuery::new(qtext).with_limit(10))).unwrap();
        println!("      plan={:?}", r.plan_used);
        for (i, sr) in r.results.iter().enumerate() {
            let c = match sr {
                ScoredResult::Memory { record, .. } => record.content.clone(),
                ScoredResult::Topic { topic, .. } => format!("[TOPIC] {}", topic.title),
            };
            let lc = c.to_lowercase();
            let matched: Vec<&String> = toks.iter().filter(|t| lc.contains(*t)).collect();
            let m = if matched.is_empty() {
                String::new()
            } else {
                format!("   <<MATCH {matched:?}")
            };
            let snip: String = c.chars().take(110).collect();
            println!("  [{i}] {snip}{m}");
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
