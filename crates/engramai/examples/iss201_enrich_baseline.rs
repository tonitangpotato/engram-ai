//! ISS-201 SEMANTIC-GAP baseline: feed the real conv-26 multi-turn pet-names
//! exchange (turns 122-126) to the CURRENT extractor and show whether the
//! resulting core_fact is self-contained ("Melanie's pets are named Luna and
//! Oliver") or a bare un-anchored answer turn ("Luna and Oliver!").
//!
//! This is the LLM-level baseline before proposing a prompt-enrichment fix —
//! per the "verify at LLM level (seconds) before 12-min ingest" rule.
//!
//! Run:
//!   ANTHROPIC_AUTH_TOKEN=$(...oauth...) \
//!   cargo run -p engramai --release --example iss201_enrich_baseline

use chrono::{TimeZone, Utc};
use engramai::{AnthropicExtractor, MemoryExtractor};

fn main() {
    let token = std::env::var("ANTHROPIC_AUTH_TOKEN").expect("set ANTHROPIC_AUTH_TOKEN");
    let ex = AnthropicExtractor::new(&token, true);
    let reference = Utc.with_ymd_and_hms(2023, 7, 12, 16, 33, 0).unwrap();

    // Each case: the gold-bearing turn ALONE, then WITH 1-3 preceding turns of
    // context. Tests whether the extractor resolves "their/them" coref and
    // anchors the bare answer to a self-contained subject.
    let cases: &[(&str, &str)] = &[
        (
            "q52 gold turn ALONE (no context)",
            "Melanie: Luna and Oliver! They are so sweet and playful - they \
             really liven up the house! Just got some new shoes, too!",
        ),
        (
            "q52 gold turn WITH preceding question+context turns",
            "Caroline: That's so nice! What pet do you have?\n\
             Melanie: We've got a pup and a kitty. That's the dog, and here's \
             our cat! They brighten up our day and always make us smile.\n\
             Caroline: Ah, they're adorable! What are their names? Pets sure \
             do bring so much joy to us!\n\
             Melanie: Luna and Oliver! They are so sweet and playful - they \
             really liven up the house! Just got some new shoes, too!",
        ),
        (
            "q106 shoes turn WITH context (gold: shoes used for running)",
            "Melanie: Luna and Oliver! They are so sweet and playful. Just got \
             some new shoes, too!\n\
             Caroline: Love that purple color! For walking or running?\n\
             Melanie: For running! I just started training for a charity 5K.",
        ),
    ];

    for (label, text) in cases {
        println!("\n================ {label} ================");
        println!("INPUT:\n{text}\n");
        match ex.extract(text, Some(reference)) {
            Ok(facts) => {
                if facts.is_empty() {
                    println!("  (no facts extracted)");
                }
                for (i, f) in facts.iter().enumerate() {
                    println!("  fact[{i}] core_fact = {:?}", f.core_fact);
                    if let Some(p) = &f.participants {
                        println!("           participants = {p:?}");
                    }
                    // Self-containment heuristic: does the core_fact name BOTH a
                    // subject AND the pet-category word, so a "pets' names" query
                    // can match it?
                    let lc = f.core_fact.to_lowercase();
                    let has_subject = lc.contains("melanie") || lc.contains("mel");
                    let has_category =
                        lc.contains("pet") || lc.contains("cat") || lc.contains("dog");
                    let has_names = lc.contains("luna") || lc.contains("oliver");
                    println!(
                        "           self-contained? subject={has_subject} category={has_category} names={has_names}  => {}",
                        if has_subject && has_category && has_names {
                            "RETRIEVABLE"
                        } else {
                            "GAP (would miss 'pets names' query)"
                        }
                    );
                }
            }
            Err(e) => println!("  extract error: {e}"),
        }
    }
}
