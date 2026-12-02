//! ISS-249 post-backfill verification — proves the live recall path
//! (unified_substrate=true, reading nodes/nodes_fts) can now retrieve the
//! previously-orphaned early memories after the T30 backfill runner.
//!
//! Read-only against a COPY. Never point --source at the live DB.

use std::env;
use std::process::ExitCode;

use engramai::{Memory, MemoryConfig};

fn main() -> ExitCode {
    let args: Vec<String> = env::args().collect();
    let mut source: Option<String> = None;
    let mut i = 1;
    while i < args.len() {
        if args[i] == "--source" {
            source = Some(args[i + 1].clone());
            i += 2;
        } else {
            i += 1;
        }
    }
    let source = source.expect("--source <copy.db> required");
    assert!(
        !source.contains("rustclaw/engram-memory.db") || source.contains(".bak") || source.starts_with("/tmp"),
        "refusing to run against what looks like the live DB"
    );

    // Live-agent config: unified_substrate defaults true, reliability channel on.
    let mut cfg = MemoryConfig::default();
    cfg.reliability_weight = 0.15;
    let mut mem = Memory::new(&source, Some(cfg)).expect("open copy");

    // Query terms that only match a formerly-orphaned early memory
    // (the "77.9%" LoCoMo memory, id ee8e7b9c, created 2026-04-22, was
    // memories-only before the backfill).
    let probes = [
        ("77.9 LoCoMo accuracy", "77.9"),
        ("LoCoMo benchmark error rate bottleneck", "LoCoMo"),
    ];

    let mut all_ok = true;
    for (q, needle) in probes {
        let results = mem.recall(q, 10, None, None).expect("recall");
        let hit = results
            .iter()
            .any(|r| r.record.content.contains(needle));
        println!(
            "probe {:<44} -> {} results, contains '{}': {}",
            q,
            results.len(),
            needle,
            if hit { "YES ✓" } else { "NO ✗" }
        );
        if !hit {
            all_ok = false;
        }
        // Show the top-3 for eyeballing.
        for (rank, r) in results.iter().take(3).enumerate() {
            println!(
                "    #{rank} [{:?} conf={:.2}] {}",
                r.record.memory_type,
                r.confidence,
                r.record.content.chars().take(64).collect::<String>()
            );
        }
    }

    if all_ok {
        println!("\nOK: live recall path retrieves the formerly-orphaned early memories.");
        ExitCode::SUCCESS
    } else {
        println!("\nFAIL: at least one early memory is still unreachable via recall.");
        ExitCode::from(1)
    }
}
