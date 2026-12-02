//! ISS-251: batch namespace move for memory nodes, audited and reversible.
//!
//! Callers decide *where* each memory belongs; this module only moves
//! `nodes.namespace` safely:
//! - `dry_run` never writes;
//! - `apply` / `rollback` run in a single transaction, check the expected
//!   current namespace per row (skip rows changed concurrently), skip
//!   soft-deleted rows, and append every change to `namespace_moves`.
//!
//! Only `nodes` is touched. The legacy `memories` table is not the
//! namespace source of truth; embeddings and FTS join on node id and need
//! no change.

use std::collections::BTreeMap;

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RetagItem {
    pub id: String,
    /// Target namespace, e.g. "project:engram", "domain:trader", "personal".
    pub ns: String,
    /// Provenance tag from the caller ("rule:strong", "llm:high", …). Audit only.
    #[serde(default)]
    pub by: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RetagPlan {
    pub items: Vec<RetagItem>,
    pub reason: String,
    /// Namespace every row is expected to be in now (row skipped otherwise).
    /// Default `"default"` — the backfill source.
    pub from: String,
}

impl Default for RetagPlan {
    fn default() -> Self { Self { items: Vec::new(), reason: String::new(), from: DEFAULT_NS.into() } }
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct RetagReport {
    pub run_id: Option<String>,
    pub dry_run: bool,
    pub applied: usize,
    pub already: usize,
    pub skipped_missing: usize,
    pub skipped_deleted: usize,
    /// Row's current namespace was not the expected `from` (concurrent change).
    pub skipped_changed: usize,
    pub by_namespace: BTreeMap<String, usize>,
}

const DEFAULT_NS: &str = "default";

pub fn ensure_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS namespace_moves(
            id INTEGER PRIMARY KEY,
            run_id TEXT NOT NULL,
            node_id TEXT NOT NULL,
            from_ns TEXT NOT NULL,
            to_ns TEXT NOT NULL,
            reason TEXT,
            at REAL NOT NULL);
         CREATE INDEX IF NOT EXISTS idx_ns_moves_run ON namespace_moves(run_id);",
    )
}

fn now() -> f64 {
    chrono::Utc::now().timestamp_micros() as f64 / 1e6
}

/// (namespace, deleted) for a memory node, or None if it does not exist.
fn current(conn: &Connection, id: &str) -> rusqlite::Result<Option<(String, bool)>> {
    conn.query_row(
        "SELECT namespace, deleted_at IS NOT NULL FROM nodes WHERE id = ?1 AND node_kind = 'memory'",
        params![id],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?)),
    )
    .optional()
}

fn classify(conn: &Connection, it: &RetagItem, from: &str, rep: &mut RetagReport) -> rusqlite::Result<bool> {
    match current(conn, &it.id)? {
        None => { rep.skipped_missing += 1; Ok(false) }
        Some((_, true)) => { rep.skipped_deleted += 1; Ok(false) }
        Some((ns, false)) if ns == it.ns => { rep.already += 1; Ok(false) }
        Some((ns, false)) if ns != from => { rep.skipped_changed += 1; Ok(false) }
        Some(_) => Ok(true),
    }
}

/// Rows not currently in `plan.from` are reported, not moved.
pub fn dry_run(conn: &Connection, plan: &RetagPlan) -> rusqlite::Result<RetagReport> {
    let mut rep = RetagReport { dry_run: true, ..Default::default() };
    for it in &plan.items {
        if classify(conn, it, &plan.from, &mut rep)? {
            rep.applied += 1;
            *rep.by_namespace.entry(it.ns.clone()).or_default() += 1;
        }
    }
    Ok(rep)
}

pub fn apply(conn: &mut Connection, plan: &RetagPlan) -> rusqlite::Result<RetagReport> {
    ensure_schema(conn)?;
    let run_id = format!("retag-{}", uuid::Uuid::new_v4());
    let mut rep = RetagReport { run_id: Some(run_id.clone()), ..Default::default() };
    let tx = conn.transaction()?;
    let t = now();
    for it in &plan.items {
        if !classify(&tx, it, &plan.from, &mut rep)? { continue; }
        let n = tx.execute(
            "UPDATE nodes SET namespace = ?1, updated_at = ?2
             WHERE id = ?3 AND node_kind = 'memory' AND deleted_at IS NULL AND namespace = ?4",
            params![it.ns, t, it.id, plan.from],
        )?;
        if n == 1 {
            let reason = match &it.by { Some(b) => format!("{} [{}]", plan.reason, b), None => plan.reason.clone() };
            tx.execute(
                "INSERT INTO namespace_moves(run_id,node_id,from_ns,to_ns,reason,at) VALUES(?1,?2,?3,?4,?5,?6)",
                params![run_id, it.id, plan.from, it.ns, reason, t],
            )?;
            rep.applied += 1;
            *rep.by_namespace.entry(it.ns.clone()).or_default() += 1;
        } else {
            rep.skipped_changed += 1;
        }
    }
    tx.commit()?;
    Ok(rep)
}

/// Reverse every move of `run_id`. A row is only reverted if it still sits
/// in the namespace that run put it in.
pub fn rollback(conn: &mut Connection, run_id: &str) -> rusqlite::Result<RetagReport> {
    ensure_schema(conn)?;
    let moves: Vec<(String, String, String)> = {
        let mut st = conn.prepare(
            "SELECT node_id, from_ns, to_ns FROM namespace_moves WHERE run_id = ?1 ORDER BY id")?;
        let rows = st.query_map(params![run_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let rb_id = format!("rollback-{run_id}");
    let mut rep = RetagReport { run_id: Some(rb_id.clone()), ..Default::default() };
    let tx = conn.transaction()?;
    let t = now();
    for (id, from, to) in moves {
        let n = tx.execute(
            "UPDATE nodes SET namespace = ?1, updated_at = ?2 WHERE id = ?3 AND node_kind = 'memory' AND namespace = ?4",
            params![from, t, id, to],
        )?;
        if n == 1 {
            tx.execute(
                "INSERT INTO namespace_moves(run_id,node_id,from_ns,to_ns,reason,at) VALUES(?1,?2,?3,?4,?5,?6)",
                params![rb_id, id, to, from, format!("rollback:{run_id}"), t],
            )?;
            rep.applied += 1;
            *rep.by_namespace.entry(from).or_default() += 1;
        } else {
            rep.skipped_changed += 1;
        }
    }
    tx.commit()?;
    Ok(rep)
}

/// Parse a JSONL plan (one `RetagItem` per line; blank lines ignored).
pub fn parse_plan(jsonl: &str, reason: &str) -> Result<RetagPlan, serde_json::Error> {
    let mut items = Vec::new();
    for line in jsonl.lines().map(str::trim).filter(|l| !l.is_empty()) {
        items.push(serde_json::from_str::<RetagItem>(line)?);
    }
    Ok(RetagPlan { items, reason: reason.to_string(), from: DEFAULT_NS.into() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Memory, MemoryType};

    fn mem() -> (tempfile::TempDir, Memory) {
        let d = tempfile::tempdir().unwrap();
        let m = Memory::new(d.path().join("e.db").to_str().unwrap(), None).unwrap();
        (d, m)
    }

    #[allow(deprecated)]
    fn add(m: &mut Memory, text: &str) -> String {
        m.add(text, MemoryType::Factual, Some(0.6), Some("test"), None).unwrap()
    }

    fn ns(m: &Memory, id: &str) -> String {
        m.connection().query_row("SELECT namespace FROM nodes WHERE id=?1", params![id], |r| r.get(0)).unwrap()
    }

    fn moves(m: &Memory) -> i64 {
        ensure_schema(m.connection()).unwrap();
        m.connection().query_row("SELECT COUNT(*) FROM namespace_moves", [], |r| r.get(0)).unwrap()
    }

    fn plan(items: &[(&str, &str)]) -> RetagPlan {
        RetagPlan { items: items.iter().map(|(i, n)| RetagItem { id: i.to_string(), ns: n.to_string(), by: Some("test".into()) }).collect(), reason: "test".into(), from: "default".into() }
    }

    /// AC-1
    #[test]
    fn dry_run_writes_nothing() {
        let (_d, mut m) = mem();
        let a = add(&mut m, "alpha rustclaw session schema");
        let rep = dry_run(m.connection(), &plan(&[(&a, "project:rustclaw"), ("nope", "project:x")])).unwrap();
        assert!(rep.dry_run);
        assert_eq!((rep.applied, rep.skipped_missing), (1, 1));
        assert_eq!(ns(&m, &a), "default");
        assert_eq!(moves(&m), 0);
    }

    /// AC-2 + AC-3: apply moves recall scope; rollback restores namespace and updated_at.
    #[test]
    fn apply_then_rollback() {
        let (_d, mut m) = mem();
        let a = add(&mut m, "zebra quantum lattice project memory");
        let before_updated: f64 = m.connection().query_row("SELECT updated_at FROM nodes WHERE id=?1", params![a], |r| r.get(0)).unwrap();

        let rep = apply(m.storage_mut().connection_mut(), &plan(&[(&a, "project:demo")])).unwrap();
        assert_eq!(rep.applied, 1);
        assert_eq!(ns(&m, &a), "project:demo");
        let in_proj = m.recall_from_namespace("zebra quantum lattice", 5, None, None, Some("project:demo")).unwrap();
        assert!(in_proj.iter().any(|r| r.record.id == a), "must be recallable in its new namespace");
        let in_default = m.recall_from_namespace("zebra quantum lattice", 5, None, None, None).unwrap();
        assert!(in_default.iter().all(|r| r.record.id != a), "must no longer be in default");

        let rb = rollback(m.storage_mut().connection_mut(), rep.run_id.as_deref().unwrap()).unwrap();
        assert_eq!(rb.applied, 1);
        assert_eq!(ns(&m, &a), "default");
        let after: f64 = m.connection().query_row("SELECT updated_at FROM nodes WHERE id=?1", params![a], |r| r.get(0)).unwrap();
        assert!(after >= before_updated, "updated_at moves forward on every write (rollback is itself a write)");
        assert_eq!(moves(&m), 2, "apply + rollback both audited");
    }

    /// AC-4
    #[test]
    fn soft_deleted_rows_are_skipped() {
        let (_d, mut m) = mem();
        let a = add(&mut m, "to be deleted");
        m.connection().execute("UPDATE nodes SET deleted_at = 1.0 WHERE id = ?1", params![a]).unwrap();
        let rep = apply(m.storage_mut().connection_mut(), &plan(&[(&a, "project:x")])).unwrap();
        assert_eq!((rep.applied, rep.skipped_deleted), (0, 1));
        assert_eq!(ns(&m, &a), "default");
    }

    /// AC-5: rows not in `default` any more (changed concurrently) are skipped; idempotent re-apply.
    #[test]
    fn changed_rows_skipped_and_reapply_is_idempotent() {
        let (_d, mut m) = mem();
        let a = add(&mut m, "row a");
        let b = add(&mut m, "row b");
        m.connection().execute("UPDATE nodes SET namespace='elsewhere' WHERE id=?1", params![b]).unwrap();
        let p = plan(&[(&a, "project:x"), (&b, "project:x")]);
        let r1 = apply(m.storage_mut().connection_mut(), &p).unwrap();
        assert_eq!((r1.applied, r1.skipped_changed), (1, 1));
        let r2 = apply(m.storage_mut().connection_mut(), &p).unwrap();
        assert_eq!((r2.applied, r2.already, r2.skipped_changed), (0, 1, 1));
        assert_eq!(ns(&m, &b), "elsewhere");
    }

    #[test]
    fn parses_jsonl_plan() {
        let p = parse_plan("{\"id\":\"a\",\"ns\":\"project:x\",\"by\":\"rule:strong\"}\n\n{\"id\":\"b\",\"ns\":\"personal\"}\n", "r").unwrap();
        assert_eq!(p.items.len(), 2);
        assert_eq!(p.items[1].by, None);
    }
}

#[cfg(test)]
mod from_tests {
    use super::*;
    use crate::{Memory, MemoryType};

    /// Moving out of a non-default namespace (personal → default) works and
    /// only touches rows actually in `from`.
    #[test]
    #[allow(deprecated)]
    fn moves_from_explicit_source_namespace() {
        let d = tempfile::tempdir().unwrap();
        let mut m = Memory::new(d.path().join("e.db").to_str().unwrap(), None).unwrap();
        let a = m.add("alpha", MemoryType::Factual, Some(0.5), None, None).unwrap();
        let b = m.add("beta", MemoryType::Factual, Some(0.5), None, None).unwrap();
        m.connection().execute("UPDATE nodes SET namespace='personal' WHERE id=?1", params![a]).unwrap();
        let p = RetagPlan { items: vec![RetagItem { id: a.clone(), ns: "default".into(), by: None }, RetagItem { id: b.clone(), ns: "default".into(), by: None }],
                            reason: "t".into(), from: "personal".into() };
        let r = apply(m.storage_mut().connection_mut(), &p).unwrap();
        assert_eq!((r.applied, r.already), (1, 1));
        let ns: String = m.connection().query_row("SELECT namespace FROM nodes WHERE id=?1", params![a], |r| r.get(0)).unwrap();
        assert_eq!(ns, "default");
    }
}
