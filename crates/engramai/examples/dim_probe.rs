//! Probe: does a 1024-d Memory read the existing (768-d) knowledge topics?
use engramai::{Memory, MemoryConfig};
fn main() {
    let db = std::env::args().nth(1).expect("db path");
    let mut cfg = MemoryConfig::default();
    cfg.embedding = engramai::embeddings::EmbeddingConfig::ollama("bge-m3", 1024);
    let mut m = Memory::new(&db, Some(cfg)).expect("open");
    for ns in ["default", "project:rustclaw", "project:engram"] {
        match m.list_knowledge_topics(ns, false, 10_000) {
            Ok(t) => println!("{ns}: list_knowledge_topics OK ({} topics)", t.len()),
            Err(e) => println!("{ns}: list_knowledge_topics ERR {e}"),
        }
    }
}
