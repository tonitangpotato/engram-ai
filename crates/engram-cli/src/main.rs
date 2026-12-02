#![allow(deprecated)]

//! Engram CLI — command-line interface for multi-agent memory.
//!
//! Usage:
//!   engram store "content" --ns trading --type factual --importance 0.8
//!   engram recall "query" --ns "*" --limit 5 --json
//!   engram stats --ns trading
//!   engram consolidate --ns trading
//!   engram grant agent-id --ns namespace --perm read
//!   engram revoke agent-id --ns namespace
//!   engram bus trends
//!   engram bus suggest
//!   engram bus log-outcome check_email --positive

use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};
use engramai::compiler::{
    self,
    api::MaintenanceApi,
    compilation::MemorySnapshot,
    conflict::ConflictDetector,
    decay::DecayEngine,
    discovery::TopicDiscovery,
    export::{ExportEngine, ExportOutput},
    health::HealthAuditor,
    import::{ImportPipeline, MarkdownImporter},
    llm::NoopProvider,
    privacy::{AccessContext, PrivacyGuard},
    storage::{KnowledgeStore, SqliteKnowledgeStore},
    types::*,
};
use engramai::{
    AnthropicExtractor, EmbeddingConfig, EmpathyBus, Memory, MemoryConfig, MemoryType,
    OllamaExtractor, Permission,
};

/// Engram — Neuroscience-grounded memory system for AI agents.
#[derive(Parser)]
#[command(name = "engram")]
#[command(author, version, about, long_about = None)]
struct Cli {
    /// Path to SQLite database file
    #[arg(short, long, env = "ENGRAM_DB", default_value = "engram.db")]
    database: PathBuf,

    /// Agent ID for this session (used for ACL)
    #[arg(short, long, env = "ENGRAM_AGENT_ID")]
    agent_id: Option<String>,

    /// Workspace directory for Empathy Bus (SOUL.md, HEARTBEAT.md, etc.)
    #[arg(short, long, env = "ENGRAM_WORKSPACE")]
    workspace: Option<PathBuf>,

    /// Ollama embedding model (default: nomic-embed-text)
    #[arg(long, env = "ENGRAM_EMBEDDING_MODEL")]
    embedding_model: Option<String>,

    /// Ollama host URL (default: http://localhost:11434)
    #[arg(long, env = "ENGRAM_EMBEDDING_HOST")]
    embedding_host: Option<String>,

    /// Embedding dimensions (default: 768). Must match --embedding-model:
    /// it is written to node_embeddings.dimensions and sizes the graph
    /// entity vectors. bge-m3 = 1024.
    #[arg(long, env = "ENGRAM_EMBEDDING_DIM")]
    embedding_dim: Option<usize>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Initialize config file (~/.config/engram/config.json)
    Init {
        /// Force overwrite existing config
        #[arg(long, short = 'f')]
        force: bool,
    },

    /// Store a new memory
    Store {
        /// Memory content (positional). Prefer `--content` for payloads
        /// that may start with `-` or `--` — clap parses leading-dash
        /// positionals as flags. See ISS-082.
        #[arg(value_name = "CONTENT", conflicts_with = "content_flag")]
        content: Option<String>,

        /// Memory content via flag. Use this when the payload starts
        /// with `-` (clap rejects such payloads as unknown flags when
        /// passed positionally, even with `--` sentinel in some shells).
        /// Mutually exclusive with the positional form.
        #[arg(long = "content", value_name = "CONTENT", allow_hyphen_values = true)]
        content_flag: Option<String>,

        /// Namespace to store in
        #[arg(long, short = 'n', default_value = "default")]
        ns: String,

        /// Memory type
        #[arg(long, short = 't', default_value = "factual")]
        r#type: MemoryTypeArg,

        /// Importance score (0.0-1.0)
        #[arg(long, short = 'i')]
        importance: Option<f64>,

        /// Source identifier
        #[arg(long, short = 's')]
        source: Option<String>,

        /// Emotional valence (-1.0 to 1.0)
        #[arg(long, short = 'e')]
        emotion: Option<f64>,

        /// Domain for emotional tracking
        #[arg(long)]
        domain: Option<String>,

        /// Use LLM extractor to extract facts (ollama, anthropic)
        #[arg(long, env = "ENGRAM_EXTRACTOR")]
        extractor: Option<ExtractorArg>,

        /// Ollama model for extraction (default: llama3.2:3b)
        #[arg(long, env = "ENGRAM_EXTRACTOR_MODEL")]
        extractor_model: Option<String>,

        /// Anthropic auth token (API key or OAuth token)
        #[arg(long, env = "ANTHROPIC_API_KEY")]
        auth_token: Option<String>,

        /// Use OAuth mode for Anthropic (Claude Max)
        #[arg(long)]
        oauth: bool,

        // === ISS-046: v0.3 graph layer plumbing ===
        /// Path to v0.3 graph SQLite DB. Default: <main_db>.graph.db
        /// (e.g. `foo.db` → `foo.graph.db`). Has no effect with --no-graph.
        #[arg(long, env = "ENGRAM_GRAPH_DB")]
        graph_db: Option<PathBuf>,

        /// Disable v0.3 graph writes entirely (v0.2-only mode). When set,
        /// `engram store` only writes the legacy `memories` row and skips
        /// the resolution pipeline. Useful for fast batch ingest where
        /// graph layer is not needed.
        #[arg(long)]
        no_graph: bool,

        /// Bounded drain timeout (seconds) for the resolution worker pool
        /// at process exit. After this expires, queued/in-flight jobs
        /// remain in `graph_pipeline_runs` (status=queued) and resume on
        /// next run (§5.1.1 crash recovery).
        #[arg(long, default_value = "60")]
        graph_drain_timeout_secs: u64,

        /// Caller-owned metadata side-channel (repeatable). Format: `key=value`.
        /// Values are parsed as JSON when valid (numbers, bools, arrays, objects),
        /// otherwise stored as a string. Stored under `user_metadata` in the
        /// memory record — opaque to engram's logic, used for back-mapping by
        /// callers (benchmark adapters, RAG pipelines, etc.). Repeating a key
        /// keeps the last value. See docs/metadata-channel.md.
        ///
        /// Example: --meta dia_id=D1:3 --meta turn_index=5 --meta tags='["a","b"]'
        #[arg(long = "meta", value_name = "KEY=VALUE")]
        meta: Vec<String>,

        /// ISS-087: override the memory's logical event time (replay/backfill).
        /// Format: RFC 3339 (e.g. `2023-05-08T00:00:00Z`). When omitted, the
        /// record's `created_at` is set to wall-clock now (default behavior).
        ///
        /// Use this when ingesting historical conversations so the temporal
        /// scoring dimension anchors relative expressions ("yesterday") to
        /// the original event date, not the ingestion date.
        #[arg(long = "occurred-at", value_name = "RFC3339")]
        occurred_at: Option<String>,
    },

    /// Recall memories by query
    Recall {
        /// Search query (positional). Prefer `--query` for payloads
        /// that may start with `-` — see ISS-082.
        #[arg(value_name = "QUERY", conflicts_with = "query_flag")]
        query: Option<String>,

        /// Search query via flag. Mutually exclusive with the positional
        /// form. Use this when the query starts with `-`.
        #[arg(long = "query", value_name = "QUERY", allow_hyphen_values = true)]
        query_flag: Option<String>,

        /// Namespace to search (use "*" for all)
        #[arg(long, short = 'n', default_value = "default")]
        ns: String,

        /// Maximum number of results
        #[arg(long, short = 'l', default_value = "5")]
        limit: usize,

        /// Minimum confidence threshold
        #[arg(long, short = 'c')]
        min_confidence: Option<f64>,

        /// Output as JSON
        #[arg(long, short = 'j')]
        json: bool,
    },

    /// Fetch the N most recent memories (chronological, no query needed)
    RecallRecent {
        /// Maximum number of results
        #[arg(long, short = 'l', default_value = "50")]
        limit: usize,

        /// Namespace to search (use "*" for all)
        #[arg(long, short = 'n', default_value = "default")]
        ns: String,

        /// Output as JSON
        #[arg(long, short = 'j')]
        json: bool,
    },

    /// Show memory statistics
    Stats {
        /// Namespace to show stats for (use "*" for all)
        #[arg(long, short = 'n')]
        ns: Option<String>,

        /// Output as JSON
        #[arg(long, short = 'j')]
        json: bool,
    },

    /// Run memory consolidation cycle
    Consolidate {
        /// Namespace to consolidate (omit for all)
        #[arg(long, short = 'n')]
        ns: Option<String>,

        /// Simulated days of consolidation
        #[arg(long, short = 'd', default_value = "1.0")]
        days: f64,
    },

    /// Grant access permission to an agent
    Grant {
        /// Agent ID to grant permission to
        agent_id: String,

        /// Namespace to grant access to
        #[arg(long, short = 'n')]
        ns: String,

        /// Permission level (read, write, admin)
        #[arg(long, short = 'p', default_value = "read")]
        perm: PermissionArg,
    },

    /// Revoke access permission from an agent
    Revoke {
        /// Agent ID to revoke permission from
        agent_id: String,

        /// Namespace to revoke access from
        #[arg(long, short = 'n')]
        ns: String,
    },

    /// List permissions for an agent
    Permissions {
        /// Agent ID to list permissions for
        agent_id: String,

        /// Output as JSON
        #[arg(long, short = 'j')]
        json: bool,
    },

    /// Pin a memory (prevent decay)
    Pin {
        /// Memory ID to pin
        memory_id: String,
    },

    /// Unpin a memory (allow decay)
    Unpin {
        /// Memory ID to unpin
        memory_id: String,
    },

    /// Delete a specific memory
    Forget {
        /// Memory ID to delete
        memory_id: String,
    },

    /// Update an existing memory's content
    Update {
        /// Memory ID to update
        memory_id: String,

        /// New content
        new_content: String,

        /// Reason for update (stored in metadata)
        #[arg(long, short = 'r', default_value = "manual update")]
        reason: String,
    },

    /// Export memories to JSON file
    Export {
        /// Output file path
        path: String,

        /// Namespace to export (omit for all)
        #[arg(long, short = 'n')]
        ns: Option<String>,
    },

    /// Recall associated memories
    RecallAssociated {
        /// Optional query to filter associated memories
        query: Option<String>,

        /// Maximum number of results
        #[arg(long, short = 'l', default_value = "5")]
        limit: usize,

        /// Minimum confidence threshold
        #[arg(long, short = 'c', default_value = "0.0")]
        min_confidence: f64,

        /// Namespace to search
        #[arg(long, short = 'n')]
        ns: Option<String>,

        /// Output as JSON
        #[arg(long, short = 'j')]
        json: bool,
    },

    /// Get a specific memory by ID
    Get {
        /// Memory ID
        memory_id: String,

        /// Output as JSON
        #[arg(long, short = 'j')]
        json: bool,
    },

    /// List all memories
    List {
        /// Maximum number of results
        #[arg(long, short = 'l', default_value = "20")]
        limit: usize,

        /// Namespace to list
        #[arg(long, short = 'n')]
        ns: Option<String>,

        /// Output as JSON
        #[arg(long, short = 'j')]
        json: bool,
    },

    /// Apply reward signal to recent memories
    Reward {
        /// Feedback text (positive/negative sentiment detected).
        /// Prefer `--feedback` for payloads starting with `-` — see ISS-082.
        #[arg(value_name = "FEEDBACK", conflicts_with = "feedback_flag")]
        feedback: Option<String>,

        /// Feedback via flag. Mutually exclusive with the positional form.
        #[arg(long = "feedback", value_name = "FEEDBACK", allow_hyphen_values = true)]
        feedback_flag: Option<String>,

        /// Number of recent memories to affect
        #[arg(long, short = 'n', default_value = "3")]
        recent: usize,
    },

    /// Empathy Bus commands
    Bus {
        #[command(subcommand)]
        action: BusAction,
    },

    // === Phase 3: Cross-Agent Intelligence ===
    /// Subscribe to namespace notifications
    Subscribe {
        /// Agent ID to subscribe
        agent_id: String,

        /// Namespace to watch ("*" for all)
        #[arg(long, short = 'n')]
        ns: String,

        /// Minimum importance to trigger notification (0.0-1.0)
        #[arg(long, short = 'i', default_value = "0.8")]
        min_importance: f64,
    },

    /// Unsubscribe from namespace notifications
    Unsubscribe {
        /// Agent ID to unsubscribe
        agent_id: String,

        /// Namespace to stop watching
        #[arg(long, short = 'n')]
        ns: String,
    },

    /// Check pending notifications for an agent
    Notifications {
        /// Agent ID to check notifications for
        agent_id: String,

        /// Just peek without marking as read
        #[arg(long)]
        peek: bool,

        /// Output as JSON
        #[arg(long, short = 'j')]
        json: bool,
    },

    /// Discover cross-namespace associations
    CrossLinks {
        /// First namespace
        #[arg(long)]
        ns_a: String,

        /// Second namespace
        #[arg(long)]
        ns_b: String,

        /// Output as JSON
        #[arg(long, short = 'j')]
        json: bool,
    },

    /// Recall with cross-namespace associations
    RecallAssoc {
        /// Search query
        query: String,

        /// Namespace to search (use "*" for all with cross-links)
        #[arg(long, short = 'n', default_value = "*")]
        ns: String,

        /// Maximum number of results
        #[arg(long, short = 'l', default_value = "5")]
        limit: usize,

        /// Output as JSON
        #[arg(long, short = 'j')]
        json: bool,
    },

    /// List subscriptions for an agent
    Subscriptions {
        /// Agent ID to list subscriptions for
        agent_id: String,

        /// Output as JSON
        #[arg(long, short = 'j')]
        json: bool,
    },

    // === Embedding Commands ===
    /// Reindex embeddings for all memories without embeddings
    Reindex {
        /// Show progress during reindexing
        #[arg(long, short = 'p')]
        progress: bool,
    },

    /// Show embedding status
    EmbeddingStatus {
        /// Output as JSON
        #[arg(long, short = 'j')]
        json: bool,
    },

    // === Entity Management ===
    /// Manage entity index
    Entities {
        #[command(subcommand)]
        command: Option<EntityCommand>,

        /// Filter by entity type (project, person, technology, etc.)
        #[arg(long, short = 't')]
        entity_type: Option<String>,
    },

    // === Knowledge Synthesis ===
    /// Run knowledge synthesis (discover clusters, gate check, generate insights)
    Synthesize {
        /// Dry run: show clusters and gate decisions without making changes
        #[arg(long)]
        dry_run: bool,

        /// Output as JSON
        #[arg(long, short = 'j')]
        json: bool,
    },

    /// List synthesized insights
    Insights {
        /// Maximum number of results
        #[arg(long, short = 'l', default_value = "20")]
        limit: usize,

        /// Output as JSON
        #[arg(long, short = 'j')]
        json: bool,
    },

    /// Show details and provenance of a specific insight
    Insight {
        /// Insight memory ID
        id: String,

        /// Show source memories
        #[arg(long)]
        sources: bool,

        /// Show provenance chain
        #[arg(long)]
        provenance: bool,

        /// Output as JSON
        #[arg(long, short = 'j')]
        json: bool,
    },

    /// Run unified sleep cycle (consolidation + synthesis)
    Sleep {
        /// Namespace (omit for all)
        #[arg(long, short = 'n')]
        ns: Option<String>,

        /// Simulated days of consolidation
        #[arg(long, short = 'd', default_value = "7.0")]
        days: f64,

        /// Output as JSON
        #[arg(long, short = 'j')]
        json: bool,
    },

    /// Reverse a synthesis (restore sources, archive insight)
    Unsynthesise {
        /// Insight memory ID to reverse
        id: String,
    },

    // === Memory Supersession ===
    /// Correct a wrong memory: store replacement and supersede the old one
    Correct {
        /// ID of the memory to correct
        old_id: String,

        /// New (correct) content
        new_content: String,

        /// Override importance (0.0-1.0)
        #[arg(long, short = 'i')]
        importance: Option<f64>,

        /// Override memory type
        #[arg(long, short = 't')]
        r#type: Option<MemoryTypeArg>,
    },

    /// Correct all memories matching a query (bulk supersession)
    CorrectBulk {
        /// Search query to find wrong memories
        query: String,

        /// New (correct) content to replace them with
        new_content: String,

        /// Namespace to search
        #[arg(long, short = 'n')]
        ns: Option<String>,

        /// Max memories to supersede
        #[arg(long, short = 'l', default_value = "10")]
        limit: usize,

        /// Skip confirmation prompt
        #[arg(long, short = 'y')]
        yes: bool,
    },

    /// List all superseded memories
    Superseded {
        /// Filter by namespace
        #[arg(long, short = 'n')]
        ns: Option<String>,

        /// Output as JSON
        #[arg(long, short = 'j')]
        json: bool,
    },

    /// Restore a superseded memory to active recall
    Unsupersede {
        /// Memory ID to restore
        memory_id: String,
    },

    /// Knowledge compiler — compile, query, maintain knowledge
    #[command(subcommand)]
    Knowledge(KnowledgeCommand),

    /// Batch-move memory nodes between namespaces (ISS-251; audited,
    /// reversible). Default is a dry run; pass --apply to write.
    Retag {
        /// JSONL plan: one {"id": "...", "ns": "project:x", "by": "..."} per line.
        #[arg(long, required_unless_present = "rollback")]
        plan: Option<PathBuf>,

        /// Write the changes (single transaction). Without this: dry run.
        #[arg(long, conflicts_with = "rollback")]
        apply: bool,

        /// Reverse every move of a previous run_id.
        #[arg(long)]
        rollback: Option<String>,

        /// Reason recorded in namespace_moves.
        #[arg(long, default_value = "retag")]
        reason: String,

        /// Namespace the rows must currently be in (others are skipped).
        #[arg(long, default_value = "default")]
        from: String,
    },

    /// Migrate database from v0.2.x to v0.3 (additive schema, idempotent, resumable).
    ///
    /// See `.gid/features/v03-migration/design.md` §9.1 for the full flag surface.
    /// This subcommand is a thin wrapper over the `engramai-migrate` library —
    /// all orchestration logic lives there.
    Migrate {
        /// Path to the SQLite database. Falls back to the top-level --database flag.
        #[arg(long)]
        db: Option<PathBuf>,

        /// Skip Phase 1 backup (operator must accept the warning).
        #[arg(long)]
        no_backup: bool,

        /// Skip the 5-second grace period after the --no-backup banner.
        #[arg(long, requires = "no_backup")]
        no_grace: bool,

        /// Acknowledge migration is forward-only (not in-place reversible).
        #[arg(long)]
        accept_forward_only: bool,

        /// Resume an interrupted migration from migration_state.
        #[arg(long)]
        resume: bool,

        /// Re-process records in graph_extraction_failures.
        #[arg(long)]
        retry_failed: bool,

        /// Abort Phase 4 on first per-record failure.
        #[arg(long)]
        stop_on_failure: bool,

        /// Run up to and including PHASE (0-5) then stop.
        #[arg(long, value_name = "PHASE")]
        gate: Option<u8>,

        /// Print current migration status and exit.
        #[arg(long)]
        status: bool,

        /// Plan the migration without executing (see §9.1a depth table).
        #[arg(long)]
        dry_run: bool,

        /// Phase 4 dry-run sample size (0 disables sampling).
        #[arg(long, default_value = "50")]
        dry_run_sample: u64,

        /// Output format: human (default) or json (§9.4 schema for benchmarks).
        #[arg(long, default_value = "human")]
        format: MigrateFormat,

        // -- ISS-044: Phase 4 backfill flags --------------------------------
        /// Path to the v0.3 graph SQLite store. Defaults to
        /// `<db stem>.graph.db` next to the v0.2 DB.
        #[arg(long, value_name = "PATH")]
        graph_db: Option<PathBuf>,

        /// Triple/edge extractor backend for backfill. None ⇒ entity-only
        /// (NoopTripleExtractor); the migration still produces entities and
        /// mention rows, but no edges. `anthropic` requires --auth-token
        /// (or ANTHROPIC_API_KEY); `ollama` uses local server.
        #[arg(long, value_name = "KIND")]
        extractor: Option<MigrateExtractorArg>,

        /// Optional model override for the chosen extractor (e.g.
        /// `claude-haiku-4-5-20251001`, `llama3.2:3b`).
        #[arg(long, value_name = "MODEL")]
        extractor_model: Option<String>,

        /// Anthropic API token / OAuth bearer. Falls back to
        /// ANTHROPIC_API_KEY env var.
        #[arg(long, value_name = "TOKEN")]
        auth_token: Option<String>,

        /// Treat --auth-token as an OAuth bearer (vs direct API key).
        #[arg(long)]
        oauth: bool,
    },
}

/// `--extractor` argument for the `migrate` subcommand.
#[derive(Clone, Debug, ValueEnum)]
enum MigrateExtractorArg {
    Anthropic,
    Ollama,
}

/// `--format` argument for the `migrate` subcommand. Mapped to
/// [`engramai_migrate::OutputFormat`] in the dispatch handler.
#[derive(Clone, Debug, ValueEnum)]
enum MigrateFormat {
    Human,
    Json,
}

#[derive(Subcommand)]
enum BusAction {
    /// Show empathy trends by domain
    Trends {
        /// Output as JSON
        #[arg(long, short = 'j')]
        json: bool,
    },

    /// Show suggested SOUL/HEARTBEAT updates
    Suggest {
        /// Output as JSON
        #[arg(long, short = 'j')]
        json: bool,
    },

    /// Log a behavior outcome
    LogOutcome {
        /// Action name (e.g., "check_email", "run_consolidation")
        action: String,

        /// Mark outcome as positive
        #[arg(long, conflicts_with = "negative")]
        positive: bool,

        /// Mark outcome as negative
        #[arg(long, conflicts_with = "positive")]
        negative: bool,
    },

    /// Show behavior statistics
    BehaviorStats {
        /// Output as JSON
        #[arg(long, short = 'j')]
        json: bool,
    },

    /// Record an emotional event
    RecordEmotion {
        /// Domain (e.g., "coding", "communication")
        domain: String,

        /// Emotional valence (-1.0 to 1.0)
        #[arg(long, short = 'v')]
        valence: f64,
    },

    /// Check drive alignment for content
    Alignment {
        /// Content to check alignment for
        content: String,

        /// Output as JSON
        #[arg(long, short = 'j')]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
enum EntityCommand {
    /// Run backfill on existing memories
    Backfill {
        /// Batch size (default: 500)
        #[arg(long, default_value = "500")]
        batch_size: usize,
    },
    /// Purge garbage entities (false-positive persons, orphans)
    Purge,
    /// Show entity statistics
    Stats,
    /// List entities (default view)
    List {
        /// Filter by entity type
        #[arg(long, short = 't')]
        entity_type: Option<String>,
        /// Max entities to show
        #[arg(long, default_value = "20")]
        limit: usize,
    },
}

#[derive(Clone, ValueEnum)]
enum MemoryTypeArg {
    Factual,
    Episodic,
    Relational,
    Emotional,
    Procedural,
    Opinion,
    Causal,
}

impl From<MemoryTypeArg> for MemoryType {
    fn from(arg: MemoryTypeArg) -> Self {
        match arg {
            MemoryTypeArg::Factual => MemoryType::Factual,
            MemoryTypeArg::Episodic => MemoryType::Episodic,
            MemoryTypeArg::Relational => MemoryType::Relational,
            MemoryTypeArg::Emotional => MemoryType::Emotional,
            MemoryTypeArg::Procedural => MemoryType::Procedural,
            MemoryTypeArg::Opinion => MemoryType::Opinion,
            MemoryTypeArg::Causal => MemoryType::Causal,
        }
    }
}

#[derive(Clone, ValueEnum)]
enum PermissionArg {
    Read,
    Write,
    Admin,
}

impl From<PermissionArg> for Permission {
    fn from(arg: PermissionArg) -> Self {
        match arg {
            PermissionArg::Read => Permission::Read,
            PermissionArg::Write => Permission::Write,
            PermissionArg::Admin => Permission::Admin,
        }
    }
}

/// LLM extractor backend for memory extraction.
#[derive(Clone, ValueEnum)]
enum ExtractorArg {
    /// Use local Ollama for extraction (default model: llama3.2:3b)
    Ollama,
    /// Use Anthropic Claude API for extraction (default model: claude-haiku-4-5-20251001)
    Anthropic,
}

#[derive(Clone, Debug, ValueEnum)]
enum OutputFormat {
    Text,
    Json,
    Md,
}

#[derive(Subcommand)]
enum KnowledgeCommand {
    /// Search compiled knowledge topics
    Query {
        /// Search term
        search: String,
        /// Max results
        #[arg(long, short = 'l', default_value = "10")]
        limit: usize,
        /// Output format
        #[arg(long, short = 'f', default_value = "text")]
        format: OutputFormat,
    },
    /// Inspect a specific topic page
    Inspect {
        /// Topic ID
        topic_id: String,
        /// Show source memories
        #[arg(long)]
        sources: bool,
        /// Show conflicts
        #[arg(long)]
        conflicts: bool,
    },
    /// Export knowledge to file
    Export {
        /// Output path
        #[arg(long, short = 'o', default_value = "knowledge-export")]
        output: String,
        /// Format: json, md
        #[arg(long, short = 'f', default_value = "md")]
        format: OutputFormat,
    },
    /// Import knowledge from file/directory
    Import {
        /// Path to import from
        path: String,
    },
    /// Health report
    Health {
        /// Scope: all, stale, conflicted
        #[arg(long, default_value = "all")]
        scope: String,
        /// Output format
        #[arg(long, short = 'f', default_value = "text")]
        format: OutputFormat,
        /// Output as JSON
        #[arg(long, short = 'j')]
        json: bool,
    },
    /// Evaluate or apply decay
    Decay {
        /// Evaluate only (don't apply)
        #[arg(long)]
        evaluate: bool,
        /// Apply decay
        #[arg(long)]
        apply: bool,
        /// Target specific topic
        #[arg(long)]
        topic: Option<String>,
    },
    /// Scan for conflicts between topics
    Conflicts {
        /// Scan for new conflicts
        #[arg(long)]
        scan: bool,
        /// Output as JSON
        #[arg(long, short = 'j')]
        json: bool,
    },
    /// Audit links and duplicates
    Audit {
        /// Check link integrity
        #[arg(long)]
        links: bool,
        /// Check for duplicates
        #[arg(long)]
        duplicates: bool,
        /// Auto-repair broken links
        #[arg(long)]
        repair: bool,
    },
    /// Privacy controls
    Privacy {
        /// Set privacy level for a topic
        #[arg(long)]
        set_level: Option<String>,
        /// Privacy level (public, private, sensitive, restricted)
        #[arg(long)]
        level: Option<String>,
        /// Show audit log
        #[arg(long)]
        audit_log: bool,
    },
    /// Compile memories into knowledge topics
    Compile {
        /// Topic ID to recompile (omit for auto-discovery)
        #[arg(long)]
        topic: Option<String>,
        /// Dry run
        #[arg(long)]
        dry_run: bool,
    },
    /// List all compiled topic pages
    List {
        /// Output as JSON
        #[arg(long, short = 'j')]
        json: bool,
        /// Max results
        #[arg(long, short = 'l', default_value = "50")]
        limit: usize,
    },
}

/// Compute the default v0.3 graph DB path from the main DB path (ISS-046).
///
/// Rule: replace the file extension with `.graph.db`. If no extension,
/// append `.graph.db`.
///
/// Examples:
/// - `foo.db`           → `foo.graph.db`
/// - `/tmp/x.sqlite`    → `/tmp/x.graph.db`
/// - `/tmp/no-ext`      → `/tmp/no-ext.graph.db`
fn default_graph_db_path(main_db: &std::path::Path) -> PathBuf {
    let stem = main_db
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "graph".to_string());
    let parent = main_db
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."));
    parent.join(format!("{}.graph.db", stem))
}

/// Parse repeated `--meta key=value` arguments into a JSON object suitable
/// for `StorageMeta::user_metadata` (see docs/metadata-channel.md).
///
/// Each entry is split on the first `=` (so values may contain `=`).
/// Values are parsed as JSON when valid (numbers, bools, null, arrays,
/// objects, quoted strings); otherwise stored as a JSON string preserving
/// the raw text. Empty keys are an error. Repeated keys: last write wins.
///
/// Returns `Ok(None)` when the input vector is empty so callers can pass
/// `None` to library APIs unchanged in the common case.
fn parse_meta_kv(entries: &[String]) -> Result<Option<serde_json::Value>, String> {
    if entries.is_empty() {
        return Ok(None);
    }
    let mut map = serde_json::Map::with_capacity(entries.len());
    for raw in entries {
        let (k, v) = raw
            .split_once('=')
            .ok_or_else(|| format!("--meta '{raw}': missing '='; expected key=value"))?;
        let key = k.trim();
        if key.is_empty() {
            return Err(format!("--meta '{raw}': empty key"));
        }
        // Try JSON parse first so callers can pass numbers, bools, arrays
        // verbatim; fall back to raw string preserves the LoCoMo adapter's
        // habit of `--meta dia_id=D1:3` (unquoted string).
        let value: serde_json::Value = match serde_json::from_str(v) {
            Ok(parsed) => parsed,
            Err(_) => serde_json::Value::String(v.to_string()),
        };
        map.insert(key.to_string(), value);
    }
    Ok(Some(serde_json::Value::Object(map)))
}

#[cfg(test)]
mod meta_kv_tests {
    use super::parse_meta_kv;
    use serde_json::json;

    #[test]
    fn empty_input_returns_none() {
        assert!(parse_meta_kv(&[]).unwrap().is_none());
    }

    #[test]
    fn parses_string_number_and_json_array() {
        let out = parse_meta_kv(&[
            "dia_id=D1:3".to_string(),
            "turn_index=5".to_string(),
            "tags=[\"a\",\"b\"]".to_string(),
            "is_first=true".to_string(),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(out["dia_id"], json!("D1:3"));
        assert_eq!(out["turn_index"], json!(5));
        assert_eq!(out["tags"], json!(["a", "b"]));
        assert_eq!(out["is_first"], json!(true));
    }

    #[test]
    fn value_with_equals_sign_kept_intact() {
        let out = parse_meta_kv(&["url=https://x.com/a?b=c".to_string()])
            .unwrap()
            .unwrap();
        assert_eq!(out["url"], json!("https://x.com/a?b=c"));
    }

    #[test]
    fn last_write_wins_on_duplicate_key() {
        let out = parse_meta_kv(&["k=1".to_string(), "k=2".to_string()])
            .unwrap()
            .unwrap();
        assert_eq!(out["k"], json!(2));
    }

    #[test]
    fn missing_equals_is_error() {
        assert!(parse_meta_kv(&["bare_key".to_string()]).is_err());
    }

    #[test]
    fn empty_key_is_error() {
        assert!(parse_meta_kv(&["=value".to_string()]).is_err());
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Initialize logger
    env_logger::init();

    let cli = Cli::parse();

    // ISS-251: retag needs only a raw connection — do not construct Memory
    // (embeddings/extractor init) against a large production db.
    if let Commands::Retag { ref plan, apply, ref rollback, ref reason, ref from } = cli.command {
        let mut conn = rusqlite::Connection::open(&cli.database)?;
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        let report = if let Some(run_id) = rollback {
            engramai::retag::rollback(&mut conn, run_id)?
        } else {
            let text = std::fs::read_to_string(plan.as_ref().expect("clap: plan required"))?;
            let mut p = engramai::retag::parse_plan(&text, reason)?;
            p.from = from.clone();
            if apply { engramai::retag::apply(&mut conn, &p)? } else { engramai::retag::dry_run(&conn, &p)? }
        };
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    // Migration short-circuit — runs against a v0.2 DB that the v0.3
    // Memory cannot open. Handle BEFORE constructing Memory.
    if let Commands::Migrate {
        ref db,
        no_backup,
        no_grace,
        accept_forward_only,
        resume,
        retry_failed,
        stop_on_failure,
        gate,
        status,
        dry_run,
        dry_run_sample,
        ref format,
        ref graph_db,
        ref extractor,
        ref extractor_model,
        ref auth_token,
        oauth,
    } = cli.command
    {
        return run_migrate_subcommand(
            db.clone().unwrap_or_else(|| cli.database.clone()),
            no_backup,
            no_grace,
            accept_forward_only,
            resume,
            retry_failed,
            stop_on_failure,
            gate,
            status,
            dry_run,
            dry_run_sample,
            format,
            graph_db.clone(),
            extractor.clone(),
            extractor_model.clone(),
            auth_token.clone(),
            oauth,
        );
    }

    let db_path = cli.database.to_str().ok_or("invalid database path")?;

    // Build embedding config from CLI args
    let mut embedding_config = EmbeddingConfig::default();
    if let Some(ref model) = cli.embedding_model {
        embedding_config.model = model.clone();
    }
    if let Some(ref host) = cli.embedding_host {
        embedding_config.host = host.clone();
    }
    if let Some(dim) = cli.embedding_dim {
        embedding_config.dimensions = dim;
    }

    // Build memory config with embedding settings
    let mem_config = MemoryConfig {
        embedding: embedding_config,
        ..Default::default()
    };

    // Create Memory with or without Empathy Bus
    let mut mem = if let Some(ref workspace) = cli.workspace {
        let ws_path = workspace.to_str().ok_or("invalid workspace path")?;
        Memory::with_empathy_bus(db_path, ws_path, Some(mem_config))?
    } else {
        Memory::new(db_path, Some(mem_config))?
    };

    if let Some(agent_id) = &cli.agent_id {
        mem.set_agent_id(agent_id);
    }

    // ISS-252: the CLI is an operator/diagnostic tool — its recalls must not
    // raise ACT-R activation of what it looks at.
    mem.storage_mut().set_access_source(engramai::AccessSource::Background);

    match cli.command {
        Commands::Init { force } => {
            // Create config directory
            let config_dir = dirs::config_dir()
                .ok_or("Could not determine config directory")?
                .join("engram");

            std::fs::create_dir_all(&config_dir)?;

            let config_path = config_dir.join("config.json");

            // Check if config already exists
            if config_path.exists() && !force {
                eprintln!("Config file already exists at: {}", config_path.display());
                eprintln!("Use --force to overwrite.");
                std::process::exit(1);
            }

            // Interactive prompts
            use std::io::{self, Write};

            fn prompt(question: &str, default: &str) -> String {
                print!("{} [{}]: ", question, default);
                io::stdout().flush().unwrap();
                let mut input = String::new();
                io::stdin().read_line(&mut input).unwrap();
                let trimmed = input.trim();
                if trimmed.is_empty() {
                    default.to_string()
                } else {
                    trimmed.to_string()
                }
            }

            println!("Engram Configuration Setup");
            println!("==========================\n");

            // Embedding provider
            let embedding_provider = prompt("Embedding provider (ollama/none)", "ollama");

            // Extractor provider
            let extractor_provider =
                prompt("Extractor provider (anthropic/ollama/none)", "anthropic");

            // Build config JSON
            let mut config = serde_json::json!({});

            if embedding_provider != "none" {
                let embedding_model = if embedding_provider == "ollama" {
                    prompt("Embedding model", "nomic-embed-text")
                } else {
                    "nomic-embed-text".to_string()
                };
                let embedding_host = if embedding_provider == "ollama" {
                    prompt("Ollama host", "http://localhost:11434")
                } else {
                    "http://localhost:11434".to_string()
                };

                config["embedding"] = serde_json::json!({
                    "provider": embedding_provider,
                    "model": embedding_model,
                    "host": embedding_host
                });
            }

            if extractor_provider != "none" {
                let extractor_model = match extractor_provider.as_str() {
                    "anthropic" => prompt("Extractor model", "claude-haiku-4-5-20251001"),
                    "ollama" => prompt("Extractor model", "llama3.2:3b"),
                    _ => "claude-haiku-4-5-20251001".to_string(),
                };

                let mut extractor_config = serde_json::json!({
                    "provider": extractor_provider,
                    "model": extractor_model
                });

                if extractor_provider == "ollama" {
                    let ollama_host =
                        prompt("Ollama host for extraction", "http://localhost:11434");
                    extractor_config["host"] = serde_json::json!(ollama_host);
                }

                config["extractor"] = extractor_config;
            }

            // Write config file
            let config_str = serde_json::to_string_pretty(&config)?;
            std::fs::write(&config_path, &config_str)?;

            println!("\n✅ Config written to: {}", config_path.display());
            println!("\nConfig contents:");
            println!("{}", config_str);

            // Remind about auth
            if extractor_provider == "anthropic" {
                println!("\n⚠️  Remember to set your Anthropic auth token:");
                println!("   export ANTHROPIC_API_KEY=sk-ant-...");
                println!("   # or for Claude Max:");
                println!("   export ANTHROPIC_AUTH_TOKEN=sk-ant-oat01-...");
            }

            return Ok(());
        }

        Commands::Store {
            content,
            content_flag,
            ns,
            r#type,
            importance,
            source,
            emotion,
            domain,
            extractor,
            extractor_model,
            auth_token,
            oauth,
            graph_db,
            no_graph,
            graph_drain_timeout_secs,
            meta,
            occurred_at,
        } => {
            // ISS-082: positional `<CONTENT>` or `--content` flag (clap
            // enforces mutual exclusion). Require at least one.
            let content: String =
                content
                    .or(content_flag)
                    .ok_or_else(|| -> Box<dyn std::error::Error> {
                        "store: missing content — provide as positional <CONTENT> or via --content"
                            .into()
                    })?;
            // === ISS-046: install v0.3 graph layer pipeline pool ===
            // Default ON: ingest writes to <main_db>.graph.db unless --no-graph.
            // Triple extractor: reuses --auth-token if Anthropic mode chosen,
            // else NoopTripleExtractor (entity-only graph; still answers
            // entity-anchored retrieval which is what LoCoMo needs).
            if !no_graph {
                let gdb_path = graph_db
                    .clone()
                    .unwrap_or_else(|| default_graph_db_path(&cli.database));

                // Choose triple extractor:
                // - If user explicitly enabled an LLM extractor (`--extractor`),
                //   reuse the same backend for triples (consistent semantics
                //   between fact extraction and edge extraction).
                // - Else: noop (entity-only graph).
                let triple_extractor: std::sync::Arc<dyn engramai::TripleExtractor> =
                    match (&extractor, &auth_token) {
                        (Some(ExtractorArg::Anthropic), Some(tok)) => {
                            std::sync::Arc::new(engramai::AnthropicTripleExtractor::new(tok, oauth))
                        }
                        (Some(ExtractorArg::Ollama), _) => {
                            let model = extractor_model.as_deref().unwrap_or("llama3.2:3b");
                            std::sync::Arc::new(engramai::OllamaTripleExtractor::new(model))
                        }
                        _ => std::sync::Arc::new(engramai::NoopTripleExtractor::new()),
                    };

                let resolution_cfg = engramai::resolution::ResolutionConfig::default();

                log::info!(
                    "ISS-046: installing v0.3 pipeline pool (graph_db={}, triple_extractor={})",
                    gdb_path.display(),
                    if matches!(
                        &extractor,
                        Some(ExtractorArg::Anthropic) | Some(ExtractorArg::Ollama)
                    ) {
                        "llm"
                    } else {
                        "noop"
                    }
                );

                mem = mem
                    .with_pipeline_pool(&gdb_path, triple_extractor, resolution_cfg)
                    .map_err(|e| {
                        format!(
                            "failed to install pipeline pool at {}: {}",
                            gdb_path.display(),
                            e
                        )
                    })?;
            } else {
                log::info!("ISS-046: --no-graph set, skipping v0.3 graph layer install");
            }

            // Set up extractor if requested
            if let Some(ext) = extractor {
                match ext {
                    ExtractorArg::Ollama => {
                        let model = extractor_model.as_deref().unwrap_or("llama3.2:3b");
                        let host = cli
                            .embedding_host
                            .as_deref()
                            .unwrap_or("http://localhost:11434");
                        let ollama_extractor = OllamaExtractor::with_host(model, host);
                        mem.set_extractor(Box::new(ollama_extractor));
                        log::info!("Using Ollama extractor with model: {}", model);
                    }
                    ExtractorArg::Anthropic => {
                        let token = auth_token.ok_or(
                            "Anthropic extractor requires --auth-token or ANTHROPIC_API_KEY",
                        )?;
                        let anthropic_extractor = if let Some(model) = extractor_model.as_deref() {
                            let mut config =
                                engramai::extractor::AnthropicExtractorConfig::default();
                            config.model = model.to_string();
                            AnthropicExtractor::with_config(&token, oauth, config)
                        } else {
                            AnthropicExtractor::new(&token, oauth)
                        };
                        let model_used = extractor_model
                            .as_deref()
                            .unwrap_or("claude-haiku-4-5-20251001");
                        mem.set_extractor(Box::new(anthropic_extractor));
                        log::info!(
                            "Using Anthropic extractor (model: {}, oauth: {})",
                            model_used,
                            oauth
                        );
                    }
                }
            }

            // === Parse --meta KEY=VALUE side-channel (ISS-081) ===
            // Caller-owned opaque metadata. Stored verbatim under
            // user_metadata for back-mapping. See docs/metadata-channel.md.
            let user_meta =
                parse_meta_kv(&meta).map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;

            // === ISS-087: parse --occurred-at RFC3339 if provided ===
            let occurred_at_dt: Option<chrono::DateTime<chrono::Utc>> = match occurred_at.as_deref() {
                Some(s) => Some(
                    chrono::DateTime::parse_from_rfc3339(s)
                        .map_err(|e| -> Box<dyn std::error::Error> {
                            format!("--occurred-at must be RFC 3339 (e.g. '2023-05-08T00:00:00Z'); got '{}': {}", s, e).into()
                        })?
                        .with_timezone(&chrono::Utc),
                ),
                None => None,
            };

            // === Build StorageMeta and dispatch ===
            // ISS-090: single call site. ALL writes route through
            // store_raw (full v0.3 pipeline: extractor + graph emit +
            // resolution enqueue). Emotion/domain/occurred_at all
            // travel as StorageMeta fields.
            let id = {
                use engramai::store_api::{RawStoreOutcome, StorageMeta, StoreOutcome};
                let storage_meta = StorageMeta {
                    importance_hint: importance,
                    source: source.clone(),
                    namespace: Some(ns.clone()),
                    user_metadata: user_meta.clone().unwrap_or(serde_json::Value::Null),
                    memory_type_hint: Some(r#type.into()),
                    occurred_at: occurred_at_dt,
                    emotion,
                    domain: domain.clone(),
                    context: Vec::new(),
                };
                match mem
                    .store_raw(&content, storage_meta)
                    .map_err(|e| -> Box<dyn std::error::Error> { e.to_string().into() })?
                {
                    RawStoreOutcome::Stored(outcomes) => {
                        // First outcome's id is the canonical record id;
                        // subsequent outcomes are additional facts from
                        // the same content (Path A may produce multiple).
                        outcomes
                            .first()
                            .map(|o| match o {
                                StoreOutcome::Inserted { id } => id.clone(),
                                StoreOutcome::Merged { id, .. } => id.clone(),
                            })
                            .unwrap_or_default()
                    }
                    RawStoreOutcome::Skipped {
                        reason,
                        content_hash,
                    } => {
                        log::warn!("store skipped: {:?} (hash={:?})", reason, content_hash);
                        String::new()
                    }
                    RawStoreOutcome::Quarantined { id, reason } => {
                        log::warn!("store quarantined: {:?} (qid={:?})", reason, id);
                        String::new()
                    }
                }
            };

            // Handle empty ID (extractor found nothing worth storing)
            if id.is_empty() {
                println!("(no facts extracted)");
            } else {
                println!("{}", id);
            }

            // === ISS-046: drain v0.3 pipeline pool before exit ===
            // Synchronous drain bounded by graph_drain_timeout_secs. Any jobs
            // not committed within the window stay in graph_pipeline_runs
            // (status=queued) and resume on next run (§5.1.1 crash recovery).
            if !no_graph {
                let deadline = std::time::Duration::from_secs(graph_drain_timeout_secs);
                match mem.shutdown_pipeline(deadline) {
                    Ok(Some(stats)) => {
                        log::info!(
                            "ISS-046: pipeline drained ({} processed, {} failed, {} dropped)",
                            stats.jobs_processed,
                            stats.jobs_failed,
                            stats.jobs_dropped_inbox_full
                        );
                    }
                    Ok(None) => {
                        log::debug!("ISS-046: no pipeline pool to drain");
                    }
                    Err(e) => {
                        log::warn!("ISS-046: pipeline drain error: {}", e);
                    }
                }
            }
        }

        Commands::Recall {
            query,
            query_flag,
            ns,
            limit,
            min_confidence,
            json,
        } => {
            // ISS-082: positional or --query flag (mutually exclusive).
            let query: String =
                query
                    .or(query_flag)
                    .ok_or_else(|| -> Box<dyn std::error::Error> {
                        "recall: missing query — provide as positional <QUERY> or via --query"
                            .into()
                    })?;
            let ns_opt = if ns == "default" {
                None
            } else {
                Some(ns.as_str())
            };
            let results = mem.recall_from_namespace(&query, limit, None, min_confidence, ns_opt)?;

            if json {
                println!("{}", serde_json::to_string_pretty(&results)?);
            } else {
                if results.is_empty() {
                    println!("No memories found.");
                } else {
                    for r in &results {
                        println!(
                            "[{}] ({:.2}) {}",
                            r.record.id, r.confidence, r.record.content
                        );
                        if !r.record.source.is_empty() {
                            println!("    source: {}", r.record.source);
                        }
                    }
                }
            }
        }

        Commands::RecallRecent { limit, ns, json } => {
            let ns_opt = if ns == "default" {
                None
            } else {
                Some(ns.as_str())
            };
            let records = mem.recall_recent(limit, ns_opt)?;

            if json {
                println!("{}", serde_json::to_string_pretty(&records)?);
            } else {
                if records.is_empty() {
                    println!("No recent memories.");
                } else {
                    println!("Recent {} memories (newest first):", records.len());
                    for r in &records {
                        let age = chrono::Utc::now() - r.created_at;
                        let age_str = if age.num_hours() < 1 {
                            format!("{}m ago", age.num_minutes())
                        } else if age.num_hours() < 24 {
                            format!("{}h ago", age.num_hours())
                        } else {
                            format!("{}d ago", age.num_days())
                        };
                        println!(
                            "[{}] ({}) [{}] {}",
                            age_str, r.memory_type, r.layer, r.content
                        );
                    }
                }
            }
        }

        Commands::Stats { ns, json } => {
            let stats = mem.stats_ns(ns.as_deref())?;

            if json {
                println!("{}", serde_json::to_string_pretty(&stats)?);
            } else {
                println!("Total memories: {}", stats.total_memories);
                println!("Pinned: {}", stats.pinned);
                println!("Uptime: {:.2} hours", stats.uptime_hours);
                println!("\nBy type:");
                for (type_name, type_stats) in &stats.by_type {
                    println!(
                        "  {}: {} (avg strength: {:.3}, avg importance: {:.3})",
                        type_name,
                        type_stats.count,
                        type_stats.avg_strength,
                        type_stats.avg_importance
                    );
                }
                println!("\nBy layer:");
                for (layer_name, layer_stats) in &stats.by_layer {
                    println!(
                        "  {}: {} (avg working: {:.3}, avg core: {:.3})",
                        layer_name,
                        layer_stats.count,
                        layer_stats.avg_working,
                        layer_stats.avg_core
                    );
                }
            }
        }

        Commands::Consolidate { ns, days } => {
            mem.consolidate_namespace(days, ns.as_deref())?;
            println!("Consolidation complete ({} days simulated)", days);
        }

        Commands::Grant { agent_id, ns, perm } => {
            let perm_str = match perm {
                PermissionArg::Read => "read",
                PermissionArg::Write => "write",
                PermissionArg::Admin => "admin",
            };
            mem.grant(&agent_id, &ns, perm.into())?;
            println!(
                "Granted {} permission to {} on namespace {}",
                perm_str, agent_id, ns
            );
        }

        Commands::Revoke { agent_id, ns } => {
            mem.revoke(&agent_id, &ns)?;
            println!("Revoked permission from {} on namespace {}", agent_id, ns);
        }

        Commands::Permissions { agent_id, json } => {
            let perms = mem.list_permissions(&agent_id)?;

            if json {
                println!("{}", serde_json::to_string_pretty(&perms)?);
            } else {
                if perms.is_empty() {
                    println!("No permissions found for {}", agent_id);
                } else {
                    println!("Permissions for {}:", agent_id);
                    for p in &perms {
                        println!(
                            "  {} on {} (granted by {} at {})",
                            p.permission, p.namespace, p.granted_by, p.created_at
                        );
                    }
                }
            }
        }

        Commands::Pin { memory_id } => {
            mem.pin(&memory_id)?;
            println!("Pinned memory {}", memory_id);
        }

        Commands::Unpin { memory_id } => {
            mem.unpin(&memory_id)?;
            println!("Unpinned memory {}", memory_id);
        }

        Commands::Forget { memory_id } => {
            mem.forget(Some(&memory_id), None)?;
            println!("Deleted memory {}", memory_id);
        }

        Commands::Reward {
            feedback,
            feedback_flag,
            recent,
        } => {
            // ISS-082: positional or --feedback flag (mutually exclusive).
            let feedback: String = feedback.or(feedback_flag).ok_or_else(
                || -> Box<dyn std::error::Error> {
                    "reward: missing feedback — provide as positional <FEEDBACK> or via --feedback"
                        .into()
                },
            )?;
            mem.reward(&feedback, recent)?;
            println!("Applied reward signal to {} recent memories", recent);
        }

        Commands::Update {
            memory_id,
            new_content,
            reason,
        } => {
            mem.update_memory(&memory_id, &new_content, &reason)?;
            println!("Updated memory {}", memory_id);
        }

        Commands::Export { path, ns } => {
            let count = mem.export_namespace(&path, ns.as_deref())?;
            println!("Exported {} memories to {}", count, path);
        }

        Commands::RecallAssociated {
            query,
            limit,
            min_confidence,
            ns,
            json,
        } => {
            let results =
                mem.recall_associated_ns(query.as_deref(), limit, min_confidence, ns.as_deref())?;

            if json {
                println!("{}", serde_json::to_string_pretty(&results)?);
            } else {
                if results.is_empty() {
                    println!("No associated memories found.");
                } else {
                    println!("Associated memories ({}):", results.len());
                    for r in &results {
                        println!(
                            "[{}] ({:.2}) {}",
                            r.record.id, r.confidence, r.record.content
                        );
                        if let Some(ref meta) = r.record.metadata {
                            if let Some(cause) = meta.get("cause_id") {
                                println!("    cause: {}", cause);
                            }
                            if let Some(effect) = meta.get("effect_id") {
                                println!("    effect: {}", effect);
                            }
                        }
                    }
                }
            }
        }

        Commands::Get { memory_id, json } => match mem.get(&memory_id)? {
            Some(record) => {
                if json {
                    println!("{}", serde_json::to_string_pretty(&record)?);
                } else {
                    println!("ID: {}", record.id);
                    println!("Content: {}", record.content);
                    println!("Type: {}", record.memory_type);
                    println!("Layer: {}", record.layer);
                    println!("Importance: {:.2}", record.importance);
                    println!("Pinned: {}", record.pinned);
                    println!("Working strength: {:.3}", record.working_strength);
                    println!("Core strength: {:.3}", record.core_strength);
                    println!("Created: {}", record.created_at);
                    println!("Access count: {}", record.access_times.len());
                    if !record.source.is_empty() {
                        println!("Source: {}", record.source);
                    }
                    if let Some(ref meta) = record.metadata {
                        println!("Metadata: {}", serde_json::to_string_pretty(meta)?);
                    }
                }
            }
            None => {
                eprintln!("Memory {} not found", memory_id);
                std::process::exit(1);
            }
        },

        Commands::List { limit, ns, json } => {
            let memories = mem.list_ns(ns.as_deref(), Some(limit))?;

            if json {
                println!("{}", serde_json::to_string_pretty(&memories)?);
            } else {
                if memories.is_empty() {
                    println!("No memories found.");
                } else {
                    println!("Memories ({}):", memories.len());
                    for m in &memories {
                        let content_preview = if m.content.len() > 60 {
                            format!("{}...", &m.content[..60])
                        } else {
                            m.content.clone()
                        };
                        println!("[{}] ({}) {}", m.id, m.memory_type, content_preview);
                    }
                }
            }
        }

        Commands::Bus { action } => {
            // Bus commands require workspace
            let workspace = cli
                .workspace
                .as_ref()
                .ok_or("Empathy Bus commands require --workspace")?;
            let ws_path = workspace.to_str().ok_or("invalid workspace path")?;

            // Create bus directly if not already attached
            let bus = EmpathyBus::new(ws_path, mem.connection())?;

            match action {
                BusAction::Trends { json } => {
                    let trends = bus.get_trends(mem.connection())?;

                    if json {
                        println!("{}", serde_json::to_string_pretty(&trends)?);
                    } else {
                        if trends.is_empty() {
                            println!("No empathy trends recorded yet.");
                        } else {
                            println!("Emotional Trends:");
                            for trend in &trends {
                                let flag = if trend.needs_soul_update() {
                                    " ⚠️ needs update"
                                } else {
                                    ""
                                };
                                println!(
                                    "  {}: {:.2} avg over {} events{}",
                                    trend.domain, trend.valence, trend.count, flag
                                );
                            }
                        }
                    }
                }

                BusAction::Suggest { json } => {
                    let soul_updates = bus.suggest_soul_updates(mem.connection())?;
                    let heartbeat_updates = bus.suggest_heartbeat_updates(mem.connection())?;

                    if json {
                        let combined = serde_json::json!({
                            "soul_updates": soul_updates,
                            "heartbeat_updates": heartbeat_updates,
                        });
                        println!("{}", serde_json::to_string_pretty(&combined)?);
                    } else {
                        if soul_updates.is_empty() && heartbeat_updates.is_empty() {
                            println!("No suggested updates at this time.");
                        } else {
                            if !soul_updates.is_empty() {
                                println!("SOUL.md Suggestions:");
                                for s in &soul_updates {
                                    println!("  [{}/{}] {}", s.domain, s.action, s.content);
                                }
                            }
                            if !heartbeat_updates.is_empty() {
                                println!("\nHEARTBEAT.md Suggestions:");
                                for h in &heartbeat_updates {
                                    println!(
                                        "  [{}] {} (score: {:.0}%, {} attempts)",
                                        h.suggestion,
                                        h.action,
                                        h.stats.score * 100.0,
                                        h.stats.total
                                    );
                                }
                            }
                        }
                    }
                }

                BusAction::LogOutcome {
                    action,
                    positive,
                    negative,
                } => {
                    let outcome = if positive {
                        true
                    } else if negative {
                        false
                    } else {
                        return Err("Must specify --positive or --negative".into());
                    };

                    bus.log_behavior(mem.connection(), &action, outcome)?;
                    let outcome_str = if outcome { "positive" } else { "negative" };
                    println!("Logged {} outcome for '{}'", outcome_str, action);
                }

                BusAction::BehaviorStats { json } => {
                    let stats = bus.get_behavior_stats(mem.connection())?;

                    if json {
                        println!("{}", serde_json::to_string_pretty(&stats)?);
                    } else {
                        if stats.is_empty() {
                            println!("No behavior statistics recorded yet.");
                        } else {
                            println!("Behavior Statistics:");
                            for s in &stats {
                                let flag = if s.should_deprioritize() {
                                    " ⚠️ deprioritize"
                                } else {
                                    ""
                                };
                                println!(
                                    "  {}: {:.0}% success ({}/{} positive){}",
                                    s.action,
                                    s.score * 100.0,
                                    s.positive,
                                    s.total,
                                    flag
                                );
                            }
                        }
                    }
                }

                BusAction::RecordEmotion { domain, valence } => {
                    bus.process_interaction(mem.connection(), "", valence, &domain)?;
                    println!("Recorded emotion {:.2} for domain '{}'", valence, domain);
                }

                BusAction::Alignment { content, json } => {
                    let score = bus.alignment_score(&content);
                    let boost = bus.align_importance(&content);
                    let aligned = bus.find_aligned(&content);

                    if json {
                        let result = serde_json::json!({
                            "score": score,
                            "importance_boost": boost,
                            "aligned_drives": aligned,
                        });
                        println!("{}", serde_json::to_string_pretty(&result)?);
                    } else {
                        println!("Alignment score: {:.2}", score);
                        println!("Importance boost: {:.2}x", boost);
                        if !aligned.is_empty() {
                            println!("Aligned drives:");
                            for (name, s) in &aligned {
                                println!("  {}: {:.2}", name, s);
                            }
                        }
                    }
                }
            }
        }

        // === Phase 3: Cross-Agent Intelligence ===
        Commands::Subscribe {
            agent_id,
            ns,
            min_importance,
        } => {
            mem.subscribe(&agent_id, &ns, min_importance)?;
            println!(
                "Subscribed {} to namespace '{}' (min_importance: {:.2})",
                agent_id, ns, min_importance
            );
        }

        Commands::Unsubscribe { agent_id, ns } => {
            let removed = mem.unsubscribe(&agent_id, &ns)?;
            if removed {
                println!("Unsubscribed {} from namespace '{}'", agent_id, ns);
            } else {
                println!(
                    "No subscription found for {} on namespace '{}'",
                    agent_id, ns
                );
            }
        }

        Commands::Notifications {
            agent_id,
            peek,
            json,
        } => {
            let notifs = if peek {
                mem.peek_notifications(&agent_id)?
            } else {
                mem.check_notifications(&agent_id)?
            };

            if json {
                println!("{}", serde_json::to_string_pretty(&notifs)?);
            } else {
                if notifs.is_empty() {
                    println!("No pending notifications for {}", agent_id);
                } else {
                    println!("Notifications for {} ({}):", agent_id, notifs.len());
                    for n in &notifs {
                        println!(
                            "  [{}:{}] ({:.2}) {}",
                            n.namespace,
                            n.memory_id,
                            n.importance,
                            if n.content.len() > 60 {
                                format!("{}...", &n.content[..60])
                            } else {
                                n.content.clone()
                            }
                        );
                    }
                    if peek {
                        println!("\n(peeked - not marked as read)");
                    }
                }
            }
        }

        Commands::CrossLinks { ns_a, ns_b, json } => {
            let links = mem.discover_cross_links(&ns_a, &ns_b)?;

            if json {
                println!("{}", serde_json::to_string_pretty(&links)?);
            } else {
                if links.is_empty() {
                    println!(
                        "No cross-namespace links found between '{}' and '{}'",
                        ns_a, ns_b
                    );
                } else {
                    println!(
                        "Cross-namespace links between '{}' and '{}' ({}):",
                        ns_a,
                        ns_b,
                        links.len()
                    );
                    for link in &links {
                        println!(
                            "  {} ↔ {} (strength: {:.2}, coactivations: {})",
                            link.source_id, link.target_id, link.strength, link.coactivation_count
                        );
                    }
                }
            }
        }

        Commands::RecallAssoc {
            query,
            ns,
            limit,
            json,
        } => {
            let ns_opt = if ns == "default" {
                None
            } else {
                Some(ns.as_str())
            };
            let result = mem.recall_with_associations(&query, ns_opt, limit)?;

            if json {
                println!("{}", serde_json::to_string_pretty(&result)?);
            } else {
                if result.memories.is_empty() {
                    println!("No memories found.");
                } else {
                    println!("Memories ({}):", result.memories.len());
                    for r in &result.memories {
                        println!(
                            "  [{}] ({:.2}) {}",
                            r.record.id, r.confidence, r.record.content
                        );
                    }

                    if !result.cross_links.is_empty() {
                        println!(
                            "\nCross-namespace associations ({}):",
                            result.cross_links.len()
                        );
                        for link in &result.cross_links {
                            let desc = link
                                .description
                                .as_ref()
                                .map(|d| {
                                    if d.len() > 40 {
                                        format!("{}...", &d[..40])
                                    } else {
                                        d.clone()
                                    }
                                })
                                .unwrap_or_default();
                            println!(
                                "  {}:{} → {}:{} ({:.2}) {}",
                                link.source_ns,
                                link.source_id,
                                link.target_ns,
                                link.target_id,
                                link.strength,
                                desc
                            );
                        }
                    }
                }
            }
        }

        Commands::Subscriptions { agent_id, json } => {
            let subs = mem.list_subscriptions(&agent_id)?;

            if json {
                println!("{}", serde_json::to_string_pretty(&subs)?);
            } else {
                if subs.is_empty() {
                    println!("No subscriptions for {}", agent_id);
                } else {
                    println!("Subscriptions for {} ({}):", agent_id, subs.len());
                    for sub in &subs {
                        println!(
                            "  {} (min_importance: {:.2}, since: {})",
                            sub.namespace,
                            sub.min_importance,
                            sub.created_at.format("%Y-%m-%d %H:%M")
                        );
                    }
                }
            }
        }

        // === Embedding Commands ===
        Commands::Reindex { progress } => {
            if !mem.has_embedding_support() {
                eprintln!("Error: Ollama not available. Cannot reindex embeddings.");
                eprintln!(
                    "Make sure Ollama is running at {}",
                    mem.embedding_config().host
                );
                std::process::exit(1);
            }

            if progress {
                let count = mem.reindex_embeddings_with_progress(|current, total| {
                    eprint!("\rReindexing: {}/{}", current, total);
                })?;
                eprintln!();
                println!("Reindexed {} memories", count);
            } else {
                let count = mem.reindex_embeddings()?;
                println!("Reindexed {} memories", count);
            }
        }

        Commands::EmbeddingStatus { json } => {
            let stats = mem.embedding_stats()?;
            let config = mem.embedding_config();
            let enabled = mem.has_embedding_support();
            let available = mem.is_embedding_available();

            if json {
                let result = serde_json::json!({
                    "enabled": enabled,
                    "available": available,
                    "provider": config.provider,
                    "model": config.model,
                    "host": config.host,
                    "dimensions": config.dimensions,
                    "total_memories": stats.total_memories,
                    "embedded_count": stats.embedded_count,
                    "pending_count": stats.total_memories - stats.embedded_count,
                });
                println!("{}", serde_json::to_string_pretty(&result)?);
            } else {
                println!("Embedding Status:");
                println!("  Provider: {}", config.provider);
                println!("  Model: {}", config.model);
                println!("  Host: {}", config.host);
                println!("  Dimensions: {}", config.dimensions);
                println!(
                    "  Enabled: {}",
                    if enabled {
                        "yes"
                    } else {
                        "no (Ollama not found at startup)"
                    }
                );
                println!(
                    "  Ollama available now: {}",
                    if available { "yes" } else { "no" }
                );
                println!();
                println!("Memory Coverage:");
                println!("  Total memories: {}", stats.total_memories);
                println!("  With embeddings: {}", stats.embedded_count);
                println!("  Pending: {}", stats.total_memories - stats.embedded_count);

                if stats.total_memories > 0 {
                    let coverage =
                        stats.embedded_count as f64 / stats.total_memories as f64 * 100.0;
                    println!("  Coverage: {:.1}%", coverage);
                }

                if !enabled {
                    println!();
                    println!(
                        "Note: Embedding is disabled because Ollama was not available when the"
                    );
                    println!(
                        "      memory system was initialized. Start Ollama and restart to enable."
                    );
                }
            }
        }

        // === Entity Management ===
        Commands::Entities {
            command,
            entity_type,
        } => {
            match command {
                Some(EntityCommand::Backfill { batch_size }) => {
                    println!("⏳ Backfilling entities from existing memories...");
                    let (processed, entities, relations) = mem.backfill_entities(batch_size)?;
                    println!(
                        "✅ Processed: {} memories, {} entities, {} relations",
                        processed, entities, relations
                    );
                }
                Some(EntityCommand::Purge) => {
                    println!("🧹 Purging garbage entities...");
                    let deleted = mem.purge_garbage_entities()?;
                    println!("✅ Deleted {} garbage entities", deleted);
                    let (entity_count, relation_count, link_count) = mem.entity_stats()?;
                    println!(
                        "📊 Remaining: {} entities, {} relations, {} links",
                        entity_count, relation_count, link_count
                    );
                }
                Some(EntityCommand::Stats) => {
                    let (entity_count, relation_count, link_count) = mem.entity_stats()?;
                    println!("📊 Entity Index:");
                    println!("  Entities:  {:>5}", entity_count);
                    println!("  Relations: {:>5}", relation_count);
                    println!("  Links:     {:>5}", link_count);
                }
                Some(EntityCommand::List {
                    entity_type: list_type,
                    limit,
                }) => {
                    let filter_type = list_type.as_deref();
                    let entities = mem.list_entities(filter_type, None, limit)?;

                    if entities.is_empty() {
                        println!("No entities found.");
                    } else {
                        let type_label =
                            filter_type.map(|t| format!(" [{}]", t)).unwrap_or_default();
                        println!("📊 Entities{} (top {}):", type_label, entities.len());
                        for (entity, mentions) in &entities {
                            println!(
                                "  {:<20} [{:<12}] {:>3} mentions",
                                entity.name, entity.entity_type, mentions
                            );
                        }
                    }
                }
                None => {
                    // Default: list top 20 entities by mention count, filtered by --type if given
                    let filter_type = entity_type.as_deref();
                    let entities = mem.list_entities(filter_type, None, 20)?;

                    if entities.is_empty() {
                        println!("No entities found.");
                    } else {
                        let type_label =
                            filter_type.map(|t| format!(" [{}]", t)).unwrap_or_default();
                        println!("📊 Entities{} (top {}):", type_label, entities.len());
                        for (entity, mentions) in &entities {
                            println!(
                                "  {:<20} [{:<12}] {:>3} mentions",
                                entity.name, entity.entity_type, mentions
                            );
                        }
                    }
                }
            }
        }

        Commands::Synthesize { dry_run, json } => {
            // Enable synthesis with defaults for this run
            let settings = engramai::SynthesisSettings {
                enabled: true,
                ..Default::default()
            };

            if dry_run {
                mem.set_synthesis_settings(settings);
                let report = mem.synthesize_dry_run()?;

                if json {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    println!(
                        "Cluster Discovery: found {} clusters",
                        report.clusters_found
                    );
                    println!();
                    let mut synth_count = 0;
                    let mut skip_count = 0;
                    let mut defer_count = 0;
                    let mut auto_count = 0;
                    for gr in &report.gate_results {
                        match &gr.decision {
                            engramai::GateDecision::Synthesize { .. } => synth_count += 1,
                            engramai::GateDecision::Skip { .. } => skip_count += 1,
                            engramai::GateDecision::Defer { .. } => defer_count += 1,
                            engramai::GateDecision::AutoUpdate { .. } => auto_count += 1,
                        }
                    }
                    println!("Gate Check:");
                    println!("  SYNTHESIZE:  {} clusters (ready for LLM)", synth_count);
                    println!(
                        "  AUTO_UPDATE: {} clusters (existing insight covers)",
                        auto_count
                    );
                    println!(
                        "  SKIP:        {} clusters (near-duplicate/covered)",
                        skip_count
                    );
                    println!("  DEFER:       {} clusters (too recent/small)", defer_count);
                    println!();
                    println!("Dry run — no changes made. Run without --dry-run to execute.");
                }
            } else {
                mem.set_synthesis_settings(settings);
                let report = mem.synthesize()?;

                if json {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    println!("Synthesis Cycle");
                    println!("  Duration:     {:.1}s", report.duration.as_secs_f64());
                    println!("  Clusters:     {} discovered, {} synthesized, {} auto-updated, {} skipped, {} deferred",
                        report.clusters_found, report.clusters_synthesized,
                        report.clusters_auto_updated, report.clusters_skipped, report.clusters_deferred);
                    println!("  Insights:     {} created", report.insights_created.len());
                    println!(
                        "  Demotions:    {} sources demoted",
                        report.sources_demoted.len()
                    );

                    if !report.insights_created.is_empty() {
                        println!();
                        for (i, id) in report.insights_created.iter().enumerate() {
                            if let Ok(Some(record)) = mem.get(id) {
                                let preview: String = record.content.chars().take(80).collect();
                                println!("  [{}] {} — \"{}\"", i + 1, id, preview);
                            }
                        }
                    }

                    if !report.errors.is_empty() {
                        println!();
                        println!("  Errors:");
                        for e in &report.errors {
                            println!("    ⚠️  {}", e);
                        }
                    }
                }
            }
        }

        Commands::Insights { limit, json } => {
            let insights = mem.list_insights(Some(limit))?;

            if json {
                println!("{}", serde_json::to_string_pretty(&insights)?);
            } else {
                if insights.is_empty() {
                    println!("No insights found. Run `engram synthesize` first.");
                } else {
                    println!(
                        "{:<12} {:<8} {:<8} {:<12} Content",
                        "ID", "Type", "Sources", "Created"
                    );
                    for insight in &insights {
                        let meta = insight.metadata.as_ref();
                        let synth_type = meta
                            .and_then(|m| m.get("insight_type"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("unknown");
                        let source_count = meta
                            .and_then(|m| m.get("source_count"))
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        let created = insight.created_at.format("%Y-%m-%d");
                        let preview: String = insight.content.chars().take(60).collect();
                        let short_id: String = insight.id.chars().take(10).collect();
                        println!(
                            "{:<12} {:<8} {:<8} {:<12} {}",
                            short_id, synth_type, source_count, created, preview
                        );
                    }
                    println!("\nTotal: {} insights", insights.len());
                }
            }
        }

        Commands::Insight {
            id,
            sources,
            provenance,
            json,
        } => {
            // Show insight details
            let record = mem.get(&id)?;
            match record {
                None => {
                    eprintln!("Error: memory '{}' not found", id);
                    std::process::exit(1);
                }
                Some(record) => {
                    if json {
                        let mut output = serde_json::to_value(&record)?;
                        if sources {
                            let src = mem.insight_sources(&id)?;
                            output["sources"] = serde_json::to_value(&src)?;
                        }
                        if provenance {
                            let chain = mem.get_provenance(&id, 5)?;
                            output["provenance"] = serde_json::to_value(&chain)?;
                        }
                        println!("{}", serde_json::to_string_pretty(&output)?);
                    } else {
                        println!("Insight: {}", record.id);
                        let meta = record.metadata.as_ref();
                        let synth_type = meta
                            .and_then(|m| m.get("insight_type"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("unknown");
                        let confidence = meta
                            .and_then(|m| m.get("confidence"))
                            .and_then(|v| v.as_f64())
                            .unwrap_or(0.0);
                        println!("Type:    {}", synth_type);
                        println!("Conf:    {:.2}", confidence);
                        println!(
                            "Created: {}",
                            record.created_at.format("%Y-%m-%dT%H:%M:%SZ")
                        );
                        println!("Content: {}", record.content);

                        if sources {
                            let src_records = mem.insight_sources(&id)?;
                            if src_records.is_empty() {
                                println!("\nNo provenance records found.");
                            } else {
                                println!("\nSources ({}):", src_records.len());
                                println!(
                                    "  {:<12} {:<10} {:<10} Content",
                                    "ID", "Orig Imp.", "Confidence"
                                );
                                for pr in &src_records {
                                    if let Ok(Some(src_mem)) = mem.get(&pr.source_id) {
                                        let preview: String =
                                            src_mem.content.chars().take(50).collect();
                                        let short_id: String =
                                            pr.source_id.chars().take(10).collect();
                                        let orig_imp = pr.source_original_importance.unwrap_or(0.0);
                                        println!(
                                            "  {:<12} {:<10.2} {:<10.2} {}",
                                            short_id, orig_imp, pr.confidence, preview
                                        );
                                    }
                                }
                            }
                        }

                        if provenance {
                            let chain = mem.get_provenance(&id, 5)?;
                            let total: usize = chain.layers.iter().map(|l| l.len()).sum();
                            println!(
                                "\nProvenance Chain ({} records across {} layers):",
                                total,
                                chain.layers.len()
                            );
                            for (depth, layer) in chain.layers.iter().enumerate() {
                                for pr in layer {
                                    let indent = "  ".repeat(depth + 1);
                                    println!(
                                        "{}← {} (confidence: {:.2})",
                                        indent, pr.source_id, pr.confidence
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }

        Commands::Sleep { ns, days, json } => {
            // Enable synthesis for the sleep cycle
            let settings = engramai::SynthesisSettings {
                enabled: true,
                ..Default::default()
            };
            mem.set_synthesis_settings(settings);

            let report = mem.sleep_cycle(days, ns.as_deref())?;

            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "consolidation_ok": report.consolidation_ok,
                        "synthesis": report.synthesis,
                    }))?
                );
            } else {
                println!("Sleep Cycle Complete");
                println!("  Consolidation: ✅ ({:.1} days)", days);
                match report.synthesis {
                    Some(synth) => {
                        println!(
                            "  Synthesis:     ✅ ({} clusters, {} insights, {:.1}s)",
                            synth.clusters_found,
                            synth.insights_created.len(),
                            synth.duration.as_secs_f64()
                        );
                    }
                    None => {
                        println!("  Synthesis:     ⏭️  (not enabled or no clusters)");
                    }
                }
            }
        }

        Commands::Unsynthesise { id } => {
            let result = mem.reverse_synthesis(&id)?;
            println!("✅ Reversed synthesis of insight {}", result.insight_id);
            println!("  Sources restored: {}", result.restored_sources.len());
            for src in &result.restored_sources {
                println!(
                    "    {} — original importance: {:.2}, restored: {}",
                    src.memory_id,
                    src.original_importance,
                    if src.restored { "✅" } else { "❌" }
                );
            }
        }

        // ── Memory Supersession Commands ──────────────────────────
        Commands::Correct {
            old_id,
            new_content,
            importance,
            r#type,
        } => {
            let type_override = r#type.map(|t| t.into());
            let new_id = mem.correct(&old_id, &new_content, importance, type_override)?;
            println!("✅ Corrected memory {} → {}", old_id, new_id);
        }

        Commands::CorrectBulk {
            query,
            new_content,
            ns,
            limit,
            yes,
        } => {
            // First, show what would be superseded
            let ns_ref = ns.as_deref();
            let matches = mem.recall_from_namespace(&query, limit, None, None, ns_ref)?;
            if matches.is_empty() {
                println!("❌ No matching memories found for query: {}", query);
                return Ok(());
            }

            println!("Found {} matching memories:", matches.len());
            for (i, m) in matches.iter().enumerate() {
                let content_preview: String = m.record.content.chars().take(80).collect();
                println!(
                    "  {}. [{}] {} (score: {:.2})",
                    i + 1,
                    m.record.id,
                    content_preview,
                    m.confidence
                );
            }
            println!("\nWill supersede all with: \"{}\"", new_content);

            if !yes {
                print!("\nProceed? [y/N] ");
                use std::io::Write;
                std::io::stdout().flush()?;
                let mut input = String::new();
                std::io::stdin().read_line(&mut input)?;
                if !input.trim().eq_ignore_ascii_case("y") {
                    println!("Cancelled.");
                    return Ok(());
                }
            }

            let result = mem.correct_bulk(&query, &new_content, ns_ref, limit)?;
            println!(
                "✅ Bulk corrected {} memories → {}",
                result.superseded_count, result.new_id
            );
            for id in &result.superseded_ids {
                println!("  ⊘ {}", id);
            }
        }

        Commands::Superseded { ns, json } => {
            let infos = mem.list_superseded(ns.as_deref())?;
            if json {
                let items: Vec<serde_json::Value> = infos
                    .iter()
                    .map(|info| {
                        serde_json::json!({
                            "id": info.superseded.id,
                            "content": info.superseded.content,
                            "superseded_by": info.superseded_by_id,
                            "chain_head": info.chain_head,
                            "created_at": info.superseded.created_at.to_rfc3339(),
                        })
                    })
                    .collect();
                println!("{}", serde_json::to_string_pretty(&items)?);
            } else {
                if infos.is_empty() {
                    println!("No superseded memories found.");
                } else {
                    println!("Superseded memories ({}):", infos.len());
                    for info in &infos {
                        let content_preview: String =
                            info.superseded.content.chars().take(60).collect();
                        let chain = info.chain_head.as_deref().unwrap_or("⚠️ cycle");
                        println!(
                            "  ⊘ {} → {} (head: {})",
                            info.superseded.id, info.superseded_by_id, chain
                        );
                        println!("    \"{}\"", content_preview);
                    }
                }
            }
        }

        Commands::Unsupersede { memory_id } => {
            mem.unsupersede(&memory_id)?;
            println!("✅ Restored memory {} to active recall", memory_id);
        }

        Commands::Knowledge(cmd) => {
            // Open knowledge store backed by the same database
            let kc_store = SqliteKnowledgeStore::open(&cli.database)
                .map_err(|e| format!("Failed to open knowledge store: {}", e))?;
            kc_store
                .init_schema()
                .map_err(|e| format!("Failed to init KC schema: {}", e))?;
            let kc_config = KcConfig::load();

            match cmd {
                KnowledgeCommand::Query {
                    search,
                    limit,
                    format,
                } => {
                    let api = MaintenanceApi::new(
                        SqliteKnowledgeStore::open(&cli.database)
                            .map_err(|e| format!("Failed to open store: {}", e))?,
                        kc_config.clone(),
                    );
                    let opts = engramai::compiler::api::QueryOpts {
                        limit,
                        include_archived: false,
                    };
                    let results = api
                        .query(&search, &opts)
                        .map_err(|e| format!("Query failed: {}", e))?;

                    match format {
                        OutputFormat::Json => {
                            println!("{}", serde_json::to_string_pretty(&results)?);
                        }
                        _ => {
                            if results.is_empty() {
                                println!("No topics matching '{}'.", search);
                            } else {
                                println!(
                                    "Knowledge topics matching '{}' ({}):",
                                    search,
                                    results.len()
                                );
                                for r in &results {
                                    println!(
                                        "  [{}] {} ({:?}, relevance: {:.1})",
                                        r.topic_id, r.title, r.status, r.relevance
                                    );
                                    if !r.summary.is_empty() {
                                        let preview: String = r.summary.chars().take(80).collect();
                                        println!("    {}", preview);
                                    }
                                }
                            }
                        }
                    }
                }

                KnowledgeCommand::Inspect {
                    topic_id,
                    sources,
                    conflicts,
                } => {
                    let tid = TopicId(topic_id.clone());
                    match kc_store
                        .get_topic_page(&tid)
                        .map_err(|e| format!("Failed to get topic: {}", e))?
                    {
                        Some(page) => {
                            println!("Topic: {} ({})", page.title, page.id);
                            println!("Status:  {:?}", page.status);
                            println!("Version: {}", page.version);
                            println!(
                                "Created: {}",
                                page.metadata.created_at.format("%Y-%m-%dT%H:%M:%SZ")
                            );
                            println!(
                                "Updated: {}",
                                page.metadata.updated_at.format("%Y-%m-%dT%H:%M:%SZ")
                            );
                            if let Some(q) = page.metadata.quality_score {
                                println!("Quality: {:.2}", q);
                            }
                            if !page.metadata.tags.is_empty() {
                                println!("Tags:    {}", page.metadata.tags.join(", "));
                            }
                            println!("\nSummary: {}", page.summary);
                            println!("\n{}", page.content);

                            if sources {
                                let refs = kc_store
                                    .get_source_refs(&tid)
                                    .map_err(|e| format!("Failed to get source refs: {}", e))?;
                                if refs.is_empty() {
                                    println!("\nNo source memories.");
                                } else {
                                    println!("\nSource memories ({}):", refs.len());
                                    for r in &refs {
                                        println!(
                                            "  {} (relevance: {:.3}, added: {})",
                                            r.memory_id,
                                            r.relevance_score,
                                            r.added_at.format("%Y-%m-%dT%H:%M:%SZ")
                                        );
                                    }
                                }
                            }

                            if conflicts {
                                let all_topics = kc_store
                                    .list_topic_pages()
                                    .map_err(|e| format!("Failed to list topics: {}", e))?;
                                let detector = ConflictDetector::new();
                                let scope = ConflictScope::WithinTopic(tid.clone());
                                match detector.detect_conflicts(&all_topics, &scope, None) {
                                    Ok(records) => {
                                        if records.is_empty() {
                                            println!("\nNo conflicts detected.");
                                        } else {
                                            println!("\nConflicts ({}):", records.len());
                                            for cr in &records {
                                                println!(
                                                    "  [{:?}] {} ({:?})",
                                                    cr.severity,
                                                    cr.conflict.description,
                                                    cr.conflict.conflict_type
                                                );
                                            }
                                        }
                                    }
                                    Err(e) => println!("\nConflict detection failed: {}", e),
                                }
                            }
                        }
                        None => {
                            eprintln!("Topic '{}' not found.", topic_id);
                            std::process::exit(1);
                        }
                    }
                }

                KnowledgeCommand::Export { output, format } => {
                    let privacy = PrivacyGuard::in_memory()
                        .map_err(|e| format!("Failed to create privacy guard: {}", e))?;
                    let ctx = AccessContext {
                        accessor: cli.agent_id.clone().unwrap_or_else(|| "cli".to_string()),
                        include_private: false,
                        is_export: true,
                    };
                    let filter = ExportFilter {
                        topics: None,
                        status: None,
                        tags: None,
                        since: None,
                    };
                    let export_fmt = match format {
                        OutputFormat::Json => compiler::types::ExportFormat::Json,
                        OutputFormat::Md | OutputFormat::Text => {
                            compiler::types::ExportFormat::Markdown
                        }
                    };
                    let result =
                        ExportEngine::export(&kc_store, &privacy, &ctx, &filter, export_fmt)
                            .map_err(|e| format!("Export failed: {}", e))?;

                    match result {
                        ExportOutput::Json(json_str) => {
                            let path = format!("{}.json", output);
                            std::fs::write(&path, &json_str)?;
                            println!("Exported knowledge to {}", path);
                        }
                        ExportOutput::Markdown(files) => {
                            std::fs::create_dir_all(&output)?;
                            for file in &files {
                                let path = std::path::Path::new(&output).join(&file.path);
                                std::fs::write(&path, &file.content)?;
                            }
                            println!("Exported {} topic(s) to {}/", files.len(), output);
                        }
                    }
                }

                KnowledgeCommand::Import { path } => {
                    let import_path = std::path::Path::new(&path);
                    if !import_path.exists() {
                        eprintln!("Path does not exist: {}", path);
                        std::process::exit(1);
                    }
                    let importer = MarkdownImporter {
                        split: kc_config.import.split_strategy.clone(),
                    };
                    let report =
                        ImportPipeline::run(&kc_store, &importer, import_path, &kc_config.import)
                            .map_err(|e| format!("Import failed: {}", e))?;
                    println!("Import complete:");
                    println!("  Processed: {}", report.total_processed);
                    println!("  Imported:  {}", report.imported);
                    println!("  Skipped:   {}", report.skipped);
                    if !report.errors.is_empty() {
                        println!("  Errors:    {}", report.errors.len());
                        for err in &report.errors {
                            println!("    - {}", err);
                        }
                    }
                }

                KnowledgeCommand::Health {
                    scope: _,
                    format,
                    json,
                } => {
                    let decay_engine = DecayEngine::new(kc_config.decay.clone());
                    let conflict_detector = ConflictDetector::new();
                    let auditor = HealthAuditor;

                    match auditor.health_report(&kc_store, &decay_engine, &conflict_detector) {
                        Ok(report) => {
                            if json || matches!(format, OutputFormat::Json) {
                                println!("{}", serde_json::to_string_pretty(&report)?);
                            } else {
                                println!("Knowledge Health Report");
                                println!("  Total topics:     {}", report.total_topics);
                                println!("  Stale topics:     {}", report.stale_topics.len());
                                println!("  Broken links:     {}", report.broken_links.len());
                                println!("  Recommendations:  {}", report.recommendations.len());
                                for rec in &report.recommendations {
                                    println!(
                                        "    [P{}] {} — {} ({})",
                                        rec.priority, rec.topic_id, rec.action, rec.reason
                                    );
                                }
                            }
                        }
                        Err(e) => {
                            eprintln!("Health report failed: {}", e);
                            std::process::exit(1);
                        }
                    }
                }

                KnowledgeCommand::Decay {
                    evaluate: _,
                    apply,
                    topic,
                } => {
                    let decay_engine = DecayEngine::new(kc_config.decay.clone());

                    if let Some(ref topic_id) = topic {
                        let tid = TopicId(topic_id.clone());
                        match kc_store
                            .get_topic_page(&tid)
                            .map_err(|e| format!("Failed to get topic: {}", e))?
                        {
                            Some(page) => {
                                let result = decay_engine
                                    .evaluate_topic(&page, &kc_store)
                                    .map_err(|e| format!("Decay evaluation failed: {}", e))?;
                                println!("Decay evaluation for '{}':", page.title);
                                println!("  Freshness:    {:.3}", result.freshness_score);
                                println!("  Sources:      {}", result.source_count);
                                println!("  Action:       {:?}", result.recommended_action);
                                if apply {
                                    decay_engine
                                        .apply_decay(&result.recommended_action, &kc_store)
                                        .map_err(|e| format!("Apply decay failed: {}", e))?;
                                    println!("  ✅ Applied.");
                                }
                            }
                            None => {
                                eprintln!("Topic '{}' not found.", topic_id);
                                std::process::exit(1);
                            }
                        }
                    } else {
                        let results = decay_engine
                            .evaluate_all(&kc_store)
                            .map_err(|e| format!("Decay evaluation failed: {}", e))?;
                        if results.is_empty() {
                            println!("No active topics to evaluate.");
                        } else {
                            println!("Decay evaluation ({} topics):", results.len());
                            for r in &results {
                                println!(
                                    "  [{}] freshness={:.3} sources={} action={:?}",
                                    r.topic_id,
                                    r.freshness_score,
                                    r.source_count,
                                    r.recommended_action
                                );
                            }
                            if apply {
                                for r in &results {
                                    decay_engine
                                        .apply_decay(&r.recommended_action, &kc_store)
                                        .map_err(|e| format!("Apply decay failed: {}", e))?;
                                }
                                println!("✅ Applied decay to {} topics.", results.len());
                            }
                        }
                    }
                }

                KnowledgeCommand::Conflicts { scan: _, json } => {
                    let all_topics = kc_store
                        .list_topic_pages()
                        .map_err(|e| format!("Failed to list topics: {}", e))?;
                    if all_topics.len() < 2 {
                        println!("Need at least 2 topics to detect conflicts.");
                        return Ok(());
                    }
                    let detector = ConflictDetector::new();
                    let mut all_conflicts = Vec::new();
                    for topic in &all_topics {
                        let scope = ConflictScope::WithinTopic(topic.id.clone());
                        match detector.detect_conflicts(&all_topics, &scope, None) {
                            Ok(mut conflicts) => all_conflicts.append(&mut conflicts),
                            Err(e) => eprintln!(
                                "Warning: conflict detection failed for {}: {}",
                                topic.id, e
                            ),
                        }
                    }
                    // Deduplicate by conflict id
                    all_conflicts.sort_by(|a, b| a.conflict.id.0.cmp(&b.conflict.id.0));
                    all_conflicts.dedup_by(|a, b| a.conflict.id.0 == b.conflict.id.0);

                    if json {
                        println!("{}", serde_json::to_string_pretty(&all_conflicts)?);
                    } else {
                        if all_conflicts.is_empty() {
                            println!("No conflicts detected.");
                        } else {
                            println!("Conflicts ({}):", all_conflicts.len());
                            for cr in &all_conflicts {
                                println!(
                                    "  [{:?}] {} ({:?})",
                                    cr.severity, cr.conflict.description, cr.conflict.conflict_type
                                );
                            }
                        }
                    }
                }

                KnowledgeCommand::Audit {
                    links,
                    duplicates,
                    repair,
                } => {
                    let auditor = HealthAuditor;
                    let all_topics = kc_store
                        .list_topic_pages()
                        .map_err(|e| format!("Failed to list topics: {}", e))?;

                    if links || !duplicates {
                        println!("Link Audit:");
                        let mut total_broken = 0usize;
                        let mut total_stale = 0usize;
                        for topic in &all_topics {
                            let entries = auditor
                                .audit_links(topic, &kc_store)
                                .map_err(|e| format!("Audit failed for {}: {}", topic.id, e))?;
                            let broken: Vec<_> = entries
                                .iter()
                                .filter(|e| e.status == LinkStatus::Broken)
                                .collect();
                            let stale: Vec<_> = entries
                                .iter()
                                .filter(|e| e.status == LinkStatus::Stale)
                                .collect();
                            if !broken.is_empty() || !stale.is_empty() {
                                println!(
                                    "  [{}] {} broken, {} stale links",
                                    topic.id,
                                    broken.len(),
                                    stale.len()
                                );
                            }
                            total_broken += broken.len();
                            total_stale += stale.len();
                        }
                        println!(
                            "  Total: {} broken, {} stale links across {} topics",
                            total_broken,
                            total_stale,
                            all_topics.len()
                        );
                    }

                    if duplicates {
                        let detector = ConflictDetector::new();
                        let dup_groups = detector.detect_duplicates(&all_topics);
                        if dup_groups.is_empty() {
                            println!("\nNo duplicate groups found.");
                        } else {
                            println!("\nDuplicate groups ({}):", dup_groups.len());
                            for group in &dup_groups {
                                println!(
                                    "  Canonical: {} (similarity: {:.1}%)",
                                    group.canonical,
                                    group.similarity * 100.0
                                );
                                for dup in &group.duplicates {
                                    println!("    duplicate: {}", dup);
                                }
                            }
                        }
                    }

                    if repair {
                        println!("\nAuto-repair:");
                        let mut repaired = 0usize;
                        let mut failed = 0usize;
                        let mut all_topics_mut = kc_store
                            .list_topic_pages()
                            .map_err(|e| format!("Failed to list topics for repair: {}", e))?;
                        for topic in &mut all_topics_mut {
                            let entries = auditor
                                .audit_links(topic, &kc_store)
                                .map_err(|e| format!("Audit failed for {}: {}", topic.id, e))?;
                            let problematic: Vec<_> = entries
                                .into_iter()
                                .filter(|e| {
                                    e.status == LinkStatus::Broken || e.status == LinkStatus::Stale
                                })
                                .collect();
                            for entry in &problematic {
                                let action = auditor.suggest_repair(entry, topic);
                                match auditor.repair_link(topic, entry, &action, &kc_store) {
                                    Ok(result) => {
                                        println!("  ✅ {}", result.details);
                                        repaired += 1;
                                    }
                                    Err(e) => {
                                        println!(
                                            "  ❌ Failed to repair {} in {}: {}",
                                            entry.memory_id, topic.id, e
                                        );
                                        failed += 1;
                                    }
                                }
                            }
                        }
                        if repaired == 0 && failed == 0 {
                            println!("  No broken or stale links to repair.");
                        } else {
                            println!("  Repaired: {}, Failed: {}", repaired, failed);
                        }
                    }
                }

                KnowledgeCommand::Privacy {
                    set_level,
                    level,
                    audit_log,
                } => {
                    let privacy = PrivacyGuard::in_memory()
                        .map_err(|e| format!("Failed to create privacy guard: {}", e))?;

                    if let Some(ref topic_id) = set_level {
                        let tid = TopicId(topic_id.clone());
                        match level.as_deref() {
                            Some(lvl) => {
                                // Privacy level is tag-based; update topic tags
                                match kc_store
                                    .get_topic_page(&tid)
                                    .map_err(|e| format!("Failed to get topic: {}", e))?
                                {
                                    Some(mut page) => {
                                        // Remove existing privacy tags
                                        page.metadata.tags.retain(|t| !t.starts_with("privacy:"));
                                        // Add new privacy tag
                                        let tag = match lvl {
                                            "private" => "privacy:private",
                                            "sensitive" => "privacy:sensitive",
                                            "internal" => "privacy:internal",
                                            "public" => "privacy:public",
                                            _ => {
                                                eprintln!("Invalid privacy level: {}. Use: public, internal, sensitive, private", lvl);
                                                std::process::exit(1);
                                            }
                                        };
                                        if tag != "privacy:public" {
                                            page.metadata.tags.push(tag.to_string());
                                        }
                                        kc_store.update_topic_page(&page).map_err(|e| {
                                            format!("Failed to update topic: {}", e)
                                        })?;
                                        println!(
                                            "Set privacy level for '{}' to '{}'.",
                                            topic_id, lvl
                                        );
                                    }
                                    None => {
                                        eprintln!("Topic '{}' not found.", topic_id);
                                        std::process::exit(1);
                                    }
                                }
                            }
                            None => {
                                eprintln!("--level is required when using --set-level. Use: public, internal, sensitive, private");
                                std::process::exit(1);
                            }
                        }
                    } else if audit_log {
                        let entries = privacy
                            .query_audit_log(None, 50)
                            .map_err(|e| format!("Failed to query audit log: {}", e))?;
                        if entries.is_empty() {
                            println!("No audit log entries.");
                        } else {
                            println!("Audit log ({} entries):", entries.len());
                            for entry in &entries {
                                let tid =
                                    entry.topic_id.as_ref().map(|t| t.0.as_str()).unwrap_or("-");
                                println!(
                                    "  {} [{}] topic={} actor={} {}",
                                    entry.timestamp.format("%Y-%m-%dT%H:%M:%SZ"),
                                    entry.operation,
                                    tid,
                                    entry.actor,
                                    entry.details
                                );
                            }
                        }
                    } else {
                        println!("Usage:");
                        println!(
                            "  engram knowledge privacy --set-level <TOPIC_ID> --level <LEVEL>"
                        );
                        println!("  engram knowledge privacy --audit-log");
                    }
                }

                KnowledgeCommand::Compile { topic, dry_run } => {
                    // Step 1: Read all memories
                    let all_memories = mem
                        .list_ns(None, None)
                        .map_err(|e| format!("Failed to read memories: {}", e))?;

                    if all_memories.is_empty() {
                        println!("No memories found. Add some memories first with `engram store`.");
                        return Ok(());
                    }

                    println!("📚 Found {} memories to analyze", all_memories.len());

                    // Step 2: Load real embeddings from memory_embeddings table
                    let engram_storage = engramai::storage::Storage::new(db_path)?;
                    let emb_config = engramai::embeddings::EmbeddingConfig::default();
                    let model_id = emb_config.model_id(); // "ollama/nomic-embed-text"
                    let embedding_map: std::collections::HashMap<String, Vec<f32>> = engram_storage
                        .get_all_embeddings(&model_id)
                        .unwrap_or_default()
                        .into_iter()
                        .collect();

                    // Step 3: Convert MemoryRecord → MemorySnapshot
                    //
                    // ISS-020 P0.3: pipe dimensional metadata from `metadata.dimensions`
                    // and `metadata.type_weights` into the snapshot so downstream KC stages
                    // (discovery, conflict, compilation prompt) can see structural signal.
                    //
                    // `updated_at` stopgap: `MemoryRecord` has no `updated_at` column
                    // (verified at src/types.rs:162 — only `created_at` + `access_times`).
                    // Use the most recent access time as a proxy; adding a real `updated_at`
                    // to `MemoryRecord` is deferred to a separate ticket.
                    let snapshots: Vec<MemorySnapshot> = all_memories
                        .iter()
                        .map(|m| {
                            let tags = m
                                .metadata
                                .as_ref()
                                .and_then(|v| v.get("tags"))
                                .and_then(|v| v.as_array())
                                .map(|arr| {
                                    arr.iter()
                                        .filter_map(|v| v.as_str().map(String::from))
                                        .collect()
                                })
                                .unwrap_or_default();

                            // Parse dimensional metadata. `None` when absent (legacy memory).
                            let dimensions =
                                engramai::compiler::types::Dimensions::from_metadata(&m.metadata);
                            let confidence = dimensions.as_ref().and_then(|d| d.confidence);
                            let valence = dimensions.as_ref().and_then(|d| d.valence);

                            // type_weights always succeeds — falls back to Default (all 1.0) if absent.
                            // We only populate Some when the JSON was actually present, so downstream
                            // code can distinguish "no data" from "neutral data".
                            let type_weights = m
                                .metadata
                                .as_ref()
                                .and_then(|v| v.get("type_weights"))
                                .and_then(|tw| {
                                    serde_json::from_value::<engramai::type_weights::TypeWeights>(
                                        tw.clone(),
                                    )
                                    .ok()
                                });

                            // updated_at stopgap from access_times.
                            let updated_at = m.access_times.last().copied().unwrap_or(m.created_at);

                            MemorySnapshot {
                                id: m.id.clone(),
                                content: m.content.clone(),
                                memory_type: format!("{:?}", m.memory_type).to_lowercase(),
                                importance: m.importance,
                                created_at: m.created_at,
                                updated_at,
                                tags,
                                embedding: embedding_map.get(&m.id).cloned(),
                                dimensions,
                                type_weights,
                                confidence,
                                valence,
                            }
                        })
                        .collect();

                    match topic {
                        Some(ref topic_id) => {
                            // Recompile a specific topic
                            let tid = TopicId(topic_id.clone());
                            let existing = kc_store
                                .get_topic_page(&tid)
                                .map_err(|e| format!("Failed to get topic: {}", e))?;
                            match existing {
                                Some(page) => {
                                    if dry_run {
                                        println!(
                                            "🔍 Dry run: would recompile topic '{}'",
                                            page.title
                                        );
                                        println!("   Current version: {}", page.version);
                                        println!(
                                            "   Source memories: {}",
                                            page.metadata.source_memory_ids.len()
                                        );
                                        println!(
                                            "   Available memories for matching: {}",
                                            snapshots.len()
                                        );
                                    } else {
                                        println!("🔄 Recompiling topic '{}'...", page.title);
                                        // Filter snapshots to those relevant to this topic
                                        let relevant: Vec<MemorySnapshot> = snapshots
                                            .iter()
                                            .filter(|s| {
                                                page.metadata.source_memory_ids.contains(&s.id)
                                            })
                                            .cloned()
                                            .collect();

                                        let api = MaintenanceApi::new(
                                            SqliteKnowledgeStore::open(&cli.database).map_err(
                                                |e| format!("Failed to open store: {}", e),
                                            )?,
                                            kc_config.clone(),
                                        );

                                        let pages = api
                                            .compile_all::<NoopProvider>(None, &relevant)
                                            .map_err(|e| format!("Compilation failed: {}", e))?;

                                        println!("✅ Recompiled {} topic(s)", pages.len());
                                        for p in &pages {
                                            let q = p
                                                .metadata
                                                .quality_score
                                                .map(|s| format!(" q={:.2}", s))
                                                .unwrap_or_default();
                                            println!(
                                                "   [{}] {} (v{}{})",
                                                p.id.0, p.title, p.version, q
                                            );
                                        }
                                    }
                                }
                                None => {
                                    eprintln!("Topic not found: {}", topic_id);
                                    std::process::exit(1);
                                }
                            }
                        }
                        None => {
                            // Auto-discovery mode
                            if dry_run {
                                // Run discovery only, show what would be compiled
                                let embeddings: Vec<(String, Vec<f32>)> = snapshots
                                    .iter()
                                    .map(|m| {
                                        let emb = m.embedding.clone().unwrap_or_else(|| {
                                            engramai::compiler::compilation::simple_hash_embedding(
                                                &m.content, 64,
                                            )
                                        });
                                        (m.id.clone(), emb)
                                    })
                                    .collect();

                                let discovery = TopicDiscovery::new(kc_config.min_cluster_size);
                                let candidates = discovery.discover(&embeddings);

                                if candidates.is_empty() {
                                    println!("🔍 No topic candidates discovered.");
                                    println!("   Try adding more related memories (min cluster size: {})", kc_config.min_cluster_size);
                                } else {
                                    println!(
                                        "🔍 Dry run: discovered {} topic candidate(s):",
                                        candidates.len()
                                    );
                                    for (i, c) in candidates.iter().enumerate() {
                                        let title =
                                            c.suggested_title.as_deref().unwrap_or("(untitled)");
                                        println!(
                                            "   {}. {} ({} memories)",
                                            i + 1,
                                            title,
                                            c.memories.len()
                                        );
                                        for mid in &c.memories {
                                            if let Some(snap) =
                                                snapshots.iter().find(|s| &s.id == mid)
                                            {
                                                let preview: String =
                                                    snap.content.chars().take(80).collect();
                                                println!("      - [{}] {}", mid, preview);
                                            }
                                        }
                                    }
                                }
                            } else {
                                // Full compilation
                                println!("🔬 Discovering topic clusters...");

                                let api = MaintenanceApi::new(
                                    SqliteKnowledgeStore::open(&cli.database)
                                        .map_err(|e| format!("Failed to open store: {}", e))?,
                                    kc_config.clone(),
                                );

                                let pages = api
                                    .compile_all::<NoopProvider>(None, &snapshots)
                                    .map_err(|e| format!("Compilation failed: {}", e))?;

                                if pages.is_empty() {
                                    println!(
                                        "No topic candidates discovered from {} memories.",
                                        snapshots.len()
                                    );
                                    println!("   Memories may not form clear clusters yet.");
                                    println!(
                                        "   Minimum cluster size: {}",
                                        kc_config.min_cluster_size
                                    );
                                } else {
                                    println!("✅ Compiled {} topic(s):", pages.len());
                                    for p in &pages {
                                        let q = p
                                            .metadata
                                            .quality_score
                                            .map(|s| format!(" q={:.2}", s))
                                            .unwrap_or_default();
                                        println!(
                                            "   [{}] {} ({} sources, v{}{})",
                                            p.id.0,
                                            p.title,
                                            p.metadata.source_memory_ids.len(),
                                            p.version,
                                            q
                                        );
                                    }
                                    println!("\nUse `engram knowledge list` to see all topics.");
                                    println!(
                                        "Use `engram knowledge inspect <topic-id>` for details."
                                    );
                                }
                            }
                        }
                    }
                }

                KnowledgeCommand::List { json, limit } => {
                    let topics = kc_store
                        .list_topic_pages()
                        .map_err(|e| format!("Failed to list topics: {}", e))?;
                    let topics: Vec<_> = topics.into_iter().take(limit).collect();

                    if json {
                        println!("{}", serde_json::to_string_pretty(&topics)?);
                    } else {
                        if topics.is_empty() {
                            println!("No compiled knowledge topics.");
                        } else {
                            println!("Knowledge topics ({}):", topics.len());
                            for t in &topics {
                                let quality = t
                                    .metadata
                                    .quality_score
                                    .map(|q| format!(" q={:.2}", q))
                                    .unwrap_or_default();
                                println!(
                                    "  [{}] {} (v{}, {:?}{})",
                                    t.id, t.title, t.version, t.status, quality
                                );
                            }
                        }
                    }
                }
            }
        }

        Commands::Retag { .. } => unreachable!("handled before Memory construction"),

        Commands::Migrate { .. } => {
            // Handled in early short-circuit at the top of main(). Reaching
            // this arm means we forgot to add the early-return for a new
            // flag; treat as a programming error.
            unreachable!("Migrate subcommand should have been handled before Memory init");
        }
    }

    Ok(())
}

/// Dispatch the `engram migrate` subcommand. Thin wrapper that builds a
/// [`MigrateOptions`] from clap-parsed argv, calls the library entry
/// points (`engramai_migrate::migrate` / `engramai_migrate::status`), and
/// renders the report in the requested format.
///
/// Mapping from §9.1 exit codes to process exit:
/// - `Ok(report)` with `report.migration_complete == true` → exit 0
/// - `Err(MigrationError)` → exit `error.exit_code() as i32`
/// - dry-run that projected failure → exit `EXIT_DRY_RUN_WOULD_FAIL`
#[allow(clippy::too_many_arguments)]
fn run_migrate_subcommand(
    db_path: PathBuf,
    no_backup: bool,
    no_grace: bool,
    accept_forward_only: bool,
    resume: bool,
    retry_failed: bool,
    stop_on_failure: bool,
    gate: Option<u8>,
    status_only: bool,
    dry_run: bool,
    dry_run_sample: u64,
    format: &MigrateFormat,
    graph_db: Option<PathBuf>,
    extractor: Option<MigrateExtractorArg>,
    extractor_model: Option<String>,
    auth_token: Option<String>,
    oauth: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    use engramai_migrate::progress::MigrationPhase;
    use engramai_migrate::{migrate, status, MigrateOptions, OutputFormat};

    // Translate clap argv into library options.
    let mut opts = MigrateOptions::new(&db_path);
    opts.no_backup = no_backup;
    opts.accept_no_grace = no_grace;
    opts.accept_forward_only = accept_forward_only;
    opts.resume = resume;
    opts.retry_failed = retry_failed;
    opts.stop_on_failure = stop_on_failure;
    opts.dry_run = dry_run;
    opts.dry_run_sample = dry_run_sample;
    opts.format = match format {
        MigrateFormat::Human => OutputFormat::Human,
        MigrateFormat::Json => OutputFormat::Json,
    };
    // ISS-044: Phase 4 wiring options.
    opts.graph_db_path = graph_db;
    opts.extractor = extractor.map(|e| match e {
        MigrateExtractorArg::Anthropic => engramai_migrate::MigrateExtractor::Anthropic,
        MigrateExtractorArg::Ollama => engramai_migrate::MigrateExtractor::Ollama,
    });
    opts.extractor_model = extractor_model;
    opts.auth_token = auth_token;
    opts.oauth = oauth;
    opts.gate = match gate {
        None => None,
        Some(0) => Some(MigrationPhase::PreFlight),
        Some(1) => Some(MigrationPhase::Backup),
        Some(2) => Some(MigrationPhase::SchemaTransition),
        Some(3) => Some(MigrationPhase::TopicCarryForward),
        Some(4) => Some(MigrationPhase::Backfill),
        Some(5) => Some(MigrationPhase::Verify),
        Some(other) => {
            return Err(format!("--gate must be 0..=5, got {other}").into());
        }
    };

    // 5-second grace banner for --no-backup unless --no-grace was set.
    if no_backup && !no_grace && !dry_run {
        eprintln!("⚠️  --no-backup was passed. The migration will run WITHOUT a backup file.");
        eprintln!("    You have 5 seconds to cancel (Ctrl-C). Pass --no-grace to skip.");
        std::thread::sleep(std::time::Duration::from_secs(5));
    }

    // --status short-circuit: read-only snapshot, never mutates the DB.
    if status_only {
        let report = status(&opts)?;
        render_migration_report(&report, &opts);
        return Ok(());
    }

    // Live (or dry-run) execution.
    let result = migrate(&opts);

    match result {
        Ok(report) => {
            render_migration_report(&report, &opts);
            Ok(())
        }
        Err(e) => {
            // Surface as a structured failure on stderr (human) or stdout
            // (json — benchmarks parses stdout). Exit code maps via the
            // error's stable taxonomy.
            match opts.format {
                OutputFormat::Json => {
                    // Best-effort partial report from a fresh status call —
                    // if even that fails, fall back to a minimal stub.
                    let mut partial = engramai_migrate::MigrationReport::empty(
                        &opts.db_path,
                        &opts.tool_version,
                        chrono::Utc::now(),
                    );
                    partial.errors.push(format!("{e}"));
                    println!("{}", partial.to_json_pretty()?);
                }
                OutputFormat::Human => {
                    eprintln!("✗ migration failed: {e}");
                    eprintln!("  exit code: {}", e.exit_code() as u8);
                    eprintln!("  error tag: {}", e.error_tag().as_str());
                }
            }
            std::process::exit(e.exit_code() as i32);
        }
    }
}

/// Render a [`engramai_migrate::MigrationReport`] in the operator's
/// requested format. Human format mirrors §9.1's sample text; JSON
/// emits the §9.4 stable schema.
fn render_migration_report(
    report: &engramai_migrate::MigrationReport,
    opts: &engramai_migrate::MigrateOptions,
) {
    use engramai_migrate::OutputFormat;
    match opts.format {
        OutputFormat::Json => {
            // Pretty JSON — benchmarks parses with serde_json which is
            // whitespace-tolerant. Pretty form is friendlier for ad-hoc
            // operator inspection too.
            match report.to_json_pretty() {
                Ok(s) => println!("{}", s),
                Err(e) => eprintln!("✗ failed to serialise report: {e}"),
            }
        }
        OutputFormat::Human => {
            println!("engramai migrate — {}", report.db_path);
            println!("  schema_version    : {}", report.schema_version);
            println!("  tool_version      : {}", report.tool_version);
            println!("  started_at        : {}", report.started_at);
            if let Some(ref ca) = report.completed_at {
                println!("  completed_at      : {}", ca);
            }
            println!("  duration_secs     : {}", report.duration_secs);
            println!("  final_phase       : {}", report.final_phase);
            println!("  migration_complete: {}", report.migration_complete);
            if let Some(ref bp) = report.backup_path {
                println!("  backup            : {}", bp);
            }
            if !report.phases_completed.is_empty() {
                println!(
                    "  phases_completed  : {}",
                    report.phases_completed.join(", ")
                );
            }
            println!(
                "  counts.pre        : memories={} kc_topics={} entities={} edges={} topics={}",
                report.counts.pre.memories,
                report.counts.pre.kc_topic_pages,
                report.counts.pre.entities,
                report.counts.pre.edges,
                report.counts.pre.knowledge_topics
            );
            println!("  counts.post       : memories={} entities={} edges={} topics={} legacy={} synth={}",
                report.counts.post.memories,
                report.counts.post.entities,
                report.counts.post.edges,
                report.counts.post.knowledge_topics,
                report.counts.post.knowledge_topics_legacy,
                report.counts.post.knowledge_topics_synthesized);
            if report.backfill.records_total > 0 || report.backfill.records_processed > 0 {
                println!(
                    "  backfill          : {}/{} processed, {} succeeded, {} failed",
                    report.backfill.records_processed,
                    report.backfill.records_total,
                    report.backfill.records_succeeded,
                    report.backfill.records_failed
                );
            }
            for w in &report.warnings {
                println!("  ⚠ {}", w);
            }
            for e in &report.errors {
                eprintln!("  ✗ {}", e);
            }
        }
    }
}
