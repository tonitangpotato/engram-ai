//! Automatic memory (journey J2): auto → remember_exchange.
//!
//! With a local Ollama running, `Memory::auto` wires an extractor and each
//! exchange is smart-extracted into structured facts. Without Ollama it still
//! works — the exchange is stored verbatim (the run prints which path it took).
//!
//! ```bash
//! # smart extraction:
//! ENGRAM_EXTRACTOR=ollama:llama3.2:3b cargo run --example auto_memory
//! # verbatim (no setup):
//! ENGRAM_EXTRACTOR=none cargo run --example auto_memory
//! ```

use engramai::{Memory, RememberOutcome};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Probes the environment: ENGRAM_EXTRACTOR → local Ollama → graceful
    // degrade. Never hard-fails.
    let mut mem = Memory::auto("./auto_memory.db")?;

    let exchanges = [
        ("What database should we use?",
         "Let's go with PostgreSQL — it's non-negotiable for the whole team."),
        ("And for caching?",
         "Redis. We already run it in staging and the team knows it well."),
    ];

    for (user, assistant) in exchanges {
        match mem.remember(user, assistant)? {
            RememberOutcome::Stored { facts, emotions } => {
                println!("stored: {facts} fact(s), {emotions} emotion signal(s)");
            }
            RememberOutcome::Skipped { reason } => {
                println!("skipped: {reason:?}");
            }
        }
    }

    println!("\nrecall('database'):");
    for line in mem.search("database")? {
        println!("  • {line}");
    }

    let _ = std::fs::remove_file("./auto_memory.db");
    Ok(())
}
