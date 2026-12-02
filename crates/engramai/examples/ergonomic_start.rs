//! Ergonomic first-run (journey J1): open → note → search. No LLM, no config.
//!
//! ```bash
//! cargo run --example ergonomic_start
//! ```

use engramai::Memory;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // One line — no Option<Config>, no services.
    let mut mem = Memory::open("./ergonomic_start.db")?;

    // Jot things down; type + importance are inferred.
    mem.note("Rust 1.75 introduced async fn in traits")?;
    mem.note("TODO: benchmark the new recall path before release")?;
    mem.note("I prefer PostgreSQL over MySQL for this project")?;

    // Search — contents only, zero friction.
    println!("search('async traits'):");
    for line in mem.search("async traits")? {
        println!("  • {line}");
    }

    // Want ids / confidence / type? one call deeper.
    println!("\nsearch_detailed('database'):");
    for r in mem.search_detailed("database preference")? {
        println!("  • [{:?} conf={:.2}] {}", r.record.memory_type, r.confidence, r.record.content);
    }

    let _ = std::fs::remove_file("./ergonomic_start.db");
    Ok(())
}
