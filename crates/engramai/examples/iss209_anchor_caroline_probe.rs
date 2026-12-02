//! ISS-209 focused probe: does `search_candidates("Caroline")` return
//! the unified Caroline entity node with `alias_match=true` through the
//! REAL SqliteGraphStore (unified, namespace=default)?
//!
//! Background: the iss205_anchor_probe shows GraphEntityResolver::resolve
//! returns 4 anchors (support/group/support group/LGBTQ support group) but
//! NOT Caroline — even though the entity-store merge (ce9075fd) unified
//! caroline/Caroline into ONE node 3b017c3e owning the gold occurred_on
//! edge. This probe isolates whether the per-mention candidate lookup is
//! the drop point.
//!
//! Run:
//!   export PATH="$HOME/.cargo/bin:$PATH"
//!   ISS209_DB_PATH=/var/folders/.../substrate.db \
//!     cargo run -p engramai --example iss209_anchor_caroline_probe
//!
//! Read-only, deterministic, no LLM.

use engramai::graph::store::{CandidateQuery, GraphRead, SqliteGraphStore};

fn default_db() -> String {
    std::env::var("ISS209_DB_PATH").unwrap_or_else(|_| {
        "/var/folders/48/npr42z0967b376x1rc7wbp6m0000gn/T/.tmpKQ4zq9/substrate.db".into()
    })
}

fn probe_mention(conn: &mut rusqlite::Connection, mention: &str) {
    let store: SqliteGraphStore<'_> = SqliteGraphStore::new(conn)
        .with_namespace("default")
        .with_unified_substrate(true);

    let q = CandidateQuery {
        mention_text: mention.to_string(),
        mention_embedding: None,
        kind_filter: None,
        namespace: "default".to_string(),
        top_k: 8,
        recency_window: None,
        now: 1780500000.0,
    };

    match store.search_candidates(&q) {
        Ok(rows) => {
            println!("mention {mention:?} => {} candidate(s)", rows.len());
            for m in &rows {
                println!(
                    "   id={}  name={:?}  alias_match={}  last_seen={}",
                    &m.entity_id.to_string()[..8],
                    m.canonical_name,
                    m.alias_match,
                    m.last_seen,
                );
            }
        }
        Err(e) => println!("mention {mention:?} => ERROR {e:?}"),
    }
}

fn main() {
    let db = default_db();
    println!("=== ISS-209 Caroline anchor candidate probe ===");
    println!("DB: {db}\n");

    let mut conn =
        rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("open DB read-only");

    for m in [
        "Caroline",
        "caroline",
        "LGBTQ support group",
        "support",
        "group",
    ] {
        probe_mention(&mut conn, m);
        println!();
    }
}
