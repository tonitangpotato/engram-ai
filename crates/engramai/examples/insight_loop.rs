//! The insight loop (journey J3): remember a conversation → synthesize →
//! insights. This is engram's flagship: memories grow their own insights.
//!
//! Needs embeddings (a local Ollama with `nomic-embed-text`) for the
//! synthesis clusterer to form communities. Without it, synthesis has nothing
//! to cluster and prints no insights — the run says so rather than failing.
//!
//! ```bash
//! cargo run --example insight_loop
//! ```

use engramai::Memory;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut mem = Memory::auto("./insight_loop.db")?;

    // A conversation that repeatedly circles one theme — enough related
    // memories for the clusterer to form at least one community.
    let convo = [
        ("What DB should we use?", "PostgreSQL — it's non-negotiable for the team."),
        ("Why Postgres specifically?", "Strong consistency and the team's deep experience with it."),
        ("Any concerns about Postgres at scale?", "We'll add read replicas; the team is confident in Postgres tuning."),
        ("What about the cache layer?", "Redis, again because the team already operates it well."),
        ("So the stack is settled?", "Yes — Postgres primary, Redis cache, both team-preferred and battle-tested."),
    ];
    for (u, a) in convo {
        mem.remember(u, a)?;
    }

    // Cluster memories → surface patterns.
    mem.synthesize()?;

    let insights = mem.insights()?;
    if insights.is_empty() {
        println!("(no insights yet — run with a local Ollama + nomic-embed-text so the");
        println!(" synthesis clusterer has embeddings to work with.)");
    } else {
        println!("insights surfaced from the conversation:");
        for i in insights {
            println!("  💡 {i}");
        }
    }

    let _ = std::fs::remove_file("./insight_loop.db");
    Ok(())
}
