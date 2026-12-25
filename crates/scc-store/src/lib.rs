//! SQLite persistence for the System Context Compiler.
//!
#![allow(clippy::type_complexity)]

//! Layer mapping (docs/DATA_STRATEGY.md):
//! - L0 repository snapshot: `repositories`, `snapshots`, `files`
//! - L1 evidence: `evidence`
//! - L2 reality graph: `entities`, `relationships`, `symbols`
//! - L3 system IR: `components`, `flows`, `invariants`, `tests`
//! - L4 context indexes: FTS5 (`symbols_fts`, `entities_fts`), `context_cache`
//! - L5 history: `intent_claims`, `drift_findings`

pub use rusqlite;

pub mod history;
pub mod snapshot;
// trace:exempt reason=module-facade  # pub mod declaration only; behavior traced per item in system.rs
pub mod system;

use rusqlite::{params, Connection, OptionalExtension};
use scc_core::{
    Entity, Evidence, Flow, Invariant, Provenance, Relationship, Repository, Severity, Snapshot,
};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use thiserror::Error;

// trace:exempt reason=internal-detail
pub const SCHEMA_VERSION: u32 = 13;
// trace:exempt reason=internal-detail
pub const FTS_ESCAPE: &str = "\"";
// trace:exempt reason=internal-detail
const MIGRATIONS: &[&str] = &[
    MIGRATION_1,
    MIGRATION_2,
    MIGRATION_3,
    MIGRATION_4,
    MIGRATION_5,
    MIGRATION_6,
    MIGRATION_7,
    MIGRATION_8,
    MIGRATION_9,
    MIGRATION_10,
    MIGRATION_11,
    MIGRATION_12,
    MIGRATION_13,
];

/// v4: model epoch. `context_cache.revision` becomes `epoch` — the cache is
/// keyed on the composite model state (source/semantic/evidence/intent/
/// runtime/derived generations), not the git revision alone, so any change
/// to system truth invalidates stale packs (docs/SYSTEM_DESIGN.md §5).
// trace:exempt reason=internal-detail
const MIGRATION_4: &str = r#"
ALTER TABLE context_cache RENAME COLUMN revision TO epoch;
"#;

/// v5: canonical causal flow graphs (Wave 3) — the behavioral truth from
/// which the `flows` projections are derived.
// trace:exempt reason=internal-detail
const MIGRATION_5: &str = r#"
CREATE TABLE IF NOT EXISTS flow_graphs (
  id TEXT PRIMARY KEY,
  kind TEXT NOT NULL,
  name TEXT NOT NULL,
  trigger TEXT,
  graph TEXT NOT NULL
);
"#;

/// v7: versioned reality graph (§XIX) — durable revision log plus full
/// member row sets per revision for introduction/removal history and
/// transactional historical views. Complements the model epoch (active
/// compiled view), it does not replace it.
// trace:exempt reason=internal-detail
const MIGRATION_7: &str = r#"
CREATE TABLE IF NOT EXISTS graph_revisions (
  rev INTEGER PRIMARY KEY,
  base_rev INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  source_hash TEXT NOT NULL DEFAULT '',
  extractor_version TEXT NOT NULL DEFAULT '',
  entity_count INTEGER NOT NULL DEFAULT 0,
  rel_count INTEGER NOT NULL DEFAULT 0,
  file_count INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS revision_members (
  rev INTEGER NOT NULL,
  kind TEXT NOT NULL,
  id TEXT NOT NULL,
  row_json TEXT NOT NULL DEFAULT '{}',
  PRIMARY KEY (rev, kind, id)
);
CREATE INDEX IF NOT EXISTS idx_revision_members_rev ON revision_members(rev);
CREATE TABLE IF NOT EXISTS context_snapshots (
  id TEXT PRIMARY KEY,
  created_at TEXT NOT NULL,
  task TEXT NOT NULL DEFAULT '',
  epoch TEXT NOT NULL DEFAULT '',
  revision INTEGER NOT NULL DEFAULT 0,
  artifact TEXT NOT NULL DEFAULT '',
  entity_ids TEXT NOT NULL DEFAULT '[]',
  budget INTEGER NOT NULL DEFAULT 0,
  warnings TEXT NOT NULL DEFAULT '[]'
);
"#;

/// v8: versioned-graph V2 + snapshot V2 (§XIX/§XXII hardening). Revisions
/// gain the semantic-config and graph-content hashes so extractor, config,
/// confidence, or provenance changes produce a revision even when source
/// files did not move. Snapshots gain entity/relationship/contract/state
/// fingerprints plus the artifact hash so diffs detect modification, not
/// just presence.
/// Version-gated (runs once per database), so plain ADD COLUMN is safe.
// trace:exempt reason=internal-detail
const MIGRATION_8: &str = r#"
ALTER TABLE graph_revisions ADD COLUMN semantic_config_hash TEXT NOT NULL DEFAULT '';
ALTER TABLE graph_revisions ADD COLUMN graph_content_hash TEXT NOT NULL DEFAULT '';
ALTER TABLE context_snapshots ADD COLUMN entity_fp TEXT NOT NULL DEFAULT '{}';
ALTER TABLE context_snapshots ADD COLUMN rel_fp TEXT NOT NULL DEFAULT '{}';
ALTER TABLE context_snapshots ADD COLUMN contract_fp TEXT NOT NULL DEFAULT '{}';
ALTER TABLE context_snapshots ADD COLUMN state_fp TEXT NOT NULL DEFAULT '{}';
ALTER TABLE context_snapshots ADD COLUMN flow_names TEXT NOT NULL DEFAULT '[]';
ALTER TABLE context_snapshots ADD COLUMN artifact_hash TEXT NOT NULL DEFAULT '';
"#;

/// v9: namespaced plugin state (§23) — key/value pairs scoped to
/// `(plugin_id, key)`. Plugins never create their own tables; the host
/// owns storage, the plugin id owns the namespace.
// trace:exempt reason=internal-detail
const MIGRATION_9: &str = r#"
CREATE TABLE IF NOT EXISTS plugin_state (
  plugin_id TEXT NOT NULL,
  key TEXT NOT NULL,
  value TEXT NOT NULL DEFAULT '{}',
  updated_at TEXT NOT NULL DEFAULT '',
  PRIMARY KEY (plugin_id, key)
);
CREATE INDEX IF NOT EXISTS idx_plugin_state_plugin ON plugin_state(plugin_id);
"#;

/// v10: namespaced sidecar facts (§124 item 35) — raw analyzer facts
/// (CPG nodes, findings, slices) scoped to `(plugin_id, graph, key)`.
/// Queryable + versioned + explicitly namespaced; NOT authoritative by
/// default. Promotion into the canonical graph goes through
/// `plugins.promote` (normal contribution path), never by reading here.
// trace:exempt reason=internal-detail
const MIGRATION_10: &str = r#"
CREATE TABLE IF NOT EXISTS sidecar_facts (
  plugin_id TEXT NOT NULL,
  graph TEXT NOT NULL DEFAULT 'default',
  key TEXT NOT NULL,
  value TEXT NOT NULL DEFAULT '{}',
  updated_at TEXT NOT NULL DEFAULT '',
  PRIMARY KEY (plugin_id, graph, key)
);
CREATE INDEX IF NOT EXISTS idx_sidecar_plugin_graph ON sidecar_facts(plugin_id, graph);
"#;

/// v11: rebuild both FTS indexes from their canonical rows. `entities_fts`
/// has no unique key on `id`, so earlier `INSERT OR REPLACE` writes appended
/// duplicate rows on every re-index; rebuilding also drops orphaned rows.
// trace:exempt reason=internal-detail
const MIGRATION_11: &str = r#"
DELETE FROM entities_fts;
INSERT INTO entities_fts (id, kind, name, attributes)
SELECT id, kind, name, attributes FROM entities;
DELETE FROM symbols_fts;
INSERT INTO symbols_fts (name, signature, symbol_kind, file)
SELECT name, COALESCE(signature, ''), symbol_kind, file FROM symbols;
"#;
/// v12: persist contributor origin provenance on entities and relationships
/// so plugin `_origin` survives typed decode instead of being dropped. Applied
/// conditionally in [`apply_migrations`] so replaying migrations is idempotent.
// trace:exempt reason=internal-detail
const MIGRATION_12: &str = "";

/// v13: record the callee token's 0-based UTF-8 byte column on call-site
/// evidence (issue #34) so semantic resolvers query the exact call site
/// instead of searching the source line for the callee text. Applied
/// conditionally in [`apply_migrations`] so replaying migrations is
/// idempotent.
// trace:exempt reason=internal-detail
const MIGRATION_13: &str = "";

/// v6: observed trace-path signatures (Wave 6) — canonical root-to-leaf
/// service paths per trace, aggregated across ingests. `count` is additive
/// per trace occurrence, `latency_ms` a count-weighted running average,
/// `errors` additive.
// trace:exempt reason=internal-detail
const MIGRATION_6: &str = r#"
CREATE TABLE IF NOT EXISTS trace_signatures (
  signature TEXT PRIMARY KEY,
  count INTEGER NOT NULL DEFAULT 1,
  latency_ms REAL NOT NULL DEFAULT 0,
  errors INTEGER NOT NULL DEFAULT 0,
  last_observed TEXT NOT NULL
);
"#;

/// v3: entity embeddings (f32 vector blobs) for the optional semantic ranker.
// trace:exempt reason=internal-detail
const MIGRATION_3: &str = r#"
CREATE TABLE IF NOT EXISTS embeddings (
  entity_id TEXT PRIMARY KEY,
  vector BLOB NOT NULL,
  model TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
"#;

/// v2: runtime edge aggregation columns (latency/error aggregates).
// trace:exempt reason=internal-detail
const MIGRATION_2: &str = r#"
ALTER TABLE runtime_edges ADD COLUMN latency_ms REAL NOT NULL DEFAULT 0;
ALTER TABLE runtime_edges ADD COLUMN errors INTEGER NOT NULL DEFAULT 0;
"#;

// trace:exempt reason=internal-detail
const MIGRATION_1: &str = r#"
CREATE TABLE IF NOT EXISTS meta (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS repositories (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  url TEXT,
  root TEXT NOT NULL,
  indexed_at TEXT
);

CREATE TABLE IF NOT EXISTS snapshots (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  revision TEXT NOT NULL,
  branch TEXT,
  indexed_at TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'active',
  file_count INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS files (
  path TEXT PRIMARY KEY,
  hash TEXT NOT NULL,
  language TEXT NOT NULL DEFAULT 'unknown',
  kind TEXT NOT NULL DEFAULT 'other',
  size INTEGER NOT NULL DEFAULT 0,
  indexed_at TEXT
);

CREATE TABLE IF NOT EXISTS symbols (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  file TEXT NOT NULL,
  name TEXT NOT NULL,
  symbol_kind TEXT NOT NULL,
  signature TEXT,
  start_line INTEGER NOT NULL,
  end_line INTEGER NOT NULL,
  exported INTEGER NOT NULL DEFAULT 0,
  docstring TEXT
);
CREATE INDEX IF NOT EXISTS idx_symbols_file ON symbols(file);
CREATE INDEX IF NOT EXISTS idx_symbols_name ON symbols(name);

CREATE TABLE IF NOT EXISTS imports (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  file TEXT NOT NULL,
  module TEXT NOT NULL,
  names TEXT NOT NULL DEFAULT '[]',
  line INTEGER NOT NULL DEFAULT 0,
  type TEXT NOT NULL DEFAULT 'member'
);
CREATE INDEX IF NOT EXISTS idx_imports_file ON imports(file);

CREATE TABLE IF NOT EXISTS entities (
  id TEXT PRIMARY KEY,
  kind TEXT NOT NULL,
  name TEXT NOT NULL,
  attributes TEXT NOT NULL DEFAULT '{}',
  evidence TEXT NOT NULL DEFAULT '[]',
  sources TEXT NOT NULL DEFAULT '[]'
);
CREATE INDEX IF NOT EXISTS idx_entities_kind ON entities(kind);

CREATE TABLE IF NOT EXISTS relationships (
  id TEXT PRIMARY KEY,
  subject TEXT NOT NULL,
  predicate TEXT NOT NULL,
  object TEXT NOT NULL,
  provenance TEXT NOT NULL,
  confidence REAL NOT NULL,
  evidence TEXT NOT NULL DEFAULT '[]',
  verified_at TEXT NOT NULL DEFAULT '',
  source_path TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_rel_subject ON relationships(subject);
CREATE INDEX IF NOT EXISTS idx_rel_object ON relationships(object);
CREATE INDEX IF NOT EXISTS idx_rel_predicate ON relationships(predicate);
CREATE INDEX IF NOT EXISTS idx_rel_source ON relationships(source_path);

CREATE TABLE IF NOT EXISTS evidence (
  id TEXT PRIMARY KEY,
  type TEXT NOT NULL,
  path TEXT,
  symbol TEXT,
  start_line INTEGER,
  end_line INTEGER,
  revision TEXT,
  content_hash TEXT,
  extractor TEXT,
  extractor_version TEXT
);
CREATE INDEX IF NOT EXISTS idx_evidence_path ON evidence(path);

CREATE TABLE IF NOT EXISTS components (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  kind TEXT NOT NULL,
  responsibility TEXT NOT NULL DEFAULT '[]',
  implementation TEXT NOT NULL DEFAULT '[]',
  evidence TEXT NOT NULL DEFAULT '[]',
  attributes TEXT NOT NULL DEFAULT '{}'
);

CREATE TABLE IF NOT EXISTS flows (
  id TEXT PRIMARY KEY,
  kind TEXT NOT NULL,
  name TEXT NOT NULL,
  trigger TEXT,
  steps TEXT NOT NULL DEFAULT '[]',
  attributes TEXT NOT NULL DEFAULT '{}'
);

CREATE TABLE IF NOT EXISTS invariants (
  id TEXT PRIMARY KEY,
  statement TEXT NOT NULL,
  severity TEXT NOT NULL,
  scope TEXT NOT NULL DEFAULT '[]',
  enforced_by TEXT NOT NULL DEFAULT '[]',
  provenance TEXT NOT NULL DEFAULT 'DECLARED',
  evidence TEXT NOT NULL DEFAULT '[]'
);

CREATE TABLE IF NOT EXISTS tests (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  file TEXT NOT NULL,
  kind TEXT NOT NULL DEFAULT 'unit',
  symbol TEXT
);
CREATE INDEX IF NOT EXISTS idx_tests_file ON tests(file);

CREATE TABLE IF NOT EXISTS context_cache (
  key TEXT PRIMARY KEY,
  pack TEXT NOT NULL,
  revision TEXT NOT NULL,
  created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS intent_claims (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  source TEXT NOT NULL,
  claim TEXT NOT NULL,
  created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS runtime_edges (
  source TEXT NOT NULL,
  target TEXT NOT NULL,
  count INTEGER NOT NULL DEFAULT 1,
  last_observed TEXT NOT NULL,
  PRIMARY KEY (source, target)
);

CREATE TABLE IF NOT EXISTS drift_findings (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  kind TEXT NOT NULL,
  severity TEXT NOT NULL,
  message TEXT NOT NULL,
  created_at TEXT NOT NULL,
  resolved INTEGER NOT NULL DEFAULT 0
);

CREATE VIRTUAL TABLE IF NOT EXISTS symbols_fts USING fts5(
  name, signature, symbol_kind UNINDEXED, file UNINDEXED
);

CREATE VIRTUAL TABLE IF NOT EXISTS entities_fts USING fts5(
  id UNINDEXED, kind UNINDEXED, name, attributes
);
"#;

#[derive(Debug, Error)]
// trace:exempt reason=internal-detail
pub enum StoreError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("repository not initialized: {0}")]
    NotInitialized(String),
    #[error("index cache is corrupt (refusing to fabricate an empty index): {0}")]
    Corrupt(String),
}

// trace:exempt reason=internal-detail
pub type Result<T> = std::result::Result<T, StoreError>;

#[derive(Debug, Clone, serde::Serialize)]
// trace:exempt reason=internal-detail
pub struct RuntimeEdgeRow {
    pub source: String,
    pub target: String,
    pub count: u64,
    pub latency_ms: f64,
    pub errors: u64,
    pub last_observed: String,
}

// trace:exempt reason=internal-detail

/// The independent truth sources whose generations compose the model epoch.
/// Any change to one of them invalidates previously cached context packs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
// trace:exempt reason=internal-detail
pub enum ModelEpochKind {
    /// Indexed file contents (snapshot completion).
    Source,
    /// Semantic resolver promotions (LSP/SCIP edge upgrades).
    Semantic,
    /// Imported external evidence (SCIP/CCG/GitNexus/Beads/CBM/Hindsight).
    Evidence,
    /// Declared intent (`.scc/intent.yaml` claims).
    Intent,
    /// Runtime trace ingestion.
    Runtime,
    /// Derived compilation (components/flows/invariants/drift/boundaries).
    Derived,
}

// trace:exempt reason=internal-detail
impl ModelEpochKind {
    // trace:exempt reason=internal-detail
    pub fn meta_key(&self) -> &'static str {
        match self {
            ModelEpochKind::Source => "source_generation",
            ModelEpochKind::Semantic => "semantic_generation",
            ModelEpochKind::Evidence => "evidence_generation",
            ModelEpochKind::Intent => "intent_generation",
            ModelEpochKind::Runtime => "runtime_generation",
            ModelEpochKind::Derived => "derived_generation",
        }
    }
}

// trace:exempt reason=internal-detail

/// Deterministic composite fingerprint of the model state. `composite()` is
/// the canonical cache-epoch string: it changes whenever any source of
/// system truth changes, so a previously fresh context pack can never be
/// served after its evidence is stale.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
// trace:exempt reason=internal-detail
pub struct ModelEpoch {
    pub source: u64,
    pub semantic: u64,
    pub evidence: u64,
    pub intent: u64,
    pub runtime: u64,
    pub derived: u64,
}

// trace:exempt reason=internal-detail
impl ModelEpoch {
    // trace:exempt reason=internal-detail
    pub fn zero() -> ModelEpoch {
        ModelEpoch {
            source: 0,
            semantic: 0,
            evidence: 0,
            intent: 0,
            runtime: 0,
            derived: 0,
        }
    }

    /// Composite hash over every generation. Prefix identifies the scheme so
    /// a future epoch-shape change cannot collide with old keys.
    // trace:exempt reason=internal-detail
    pub fn composite(&self, revision: &str) -> String {
        let mut h = blake3::Hasher::new();
        h.update(b"scc-model-epoch-v1");
        h.update(self.source.to_le_bytes().as_slice());
        h.update(self.semantic.to_le_bytes().as_slice());
        h.update(self.evidence.to_le_bytes().as_slice());
        h.update(self.intent.to_le_bytes().as_slice());
        h.update(self.runtime.to_le_bytes().as_slice());
        h.update(self.derived.to_le_bytes().as_slice());
        h.update(revision.as_bytes());
        format!("epoch:{}", &h.finalize().to_hex()[..24])
    }
}
// trace:v1 id=impl.scc.store work=WORK-SCC-001 satisfies=REQ-SCC-DATA implements=PLAN-SCC-001

#[derive(Debug)]
// trace:exempt reason=internal-detail
pub struct Store {
    pub conn: Connection,
    pub root: PathBuf,
    /// Repository id (repo:// id component).
    pub repo_id: String,
    pub repo_name: String,
    batch_depth: std::sync::atomic::AtomicUsize,
}

const SQLITE_MAGIC: &[u8] = b"SQLite format 3\0";

/// Refuse a non-empty existing file that is not a SQLite database. Empty
/// files are a fresh index. Truncation after the header is caught by
/// `probe_existing_schema` after open (not a full `PRAGMA quick_check`).
// trace:v1 id=impl.scc.store.refuse-corrupt work=WORK-phase-12-of-scc-x-ripwire-lessons-java-unprefixed-field-as-receiver-typ satisfies=REQ-implement-phase-12-of-scc-x-ripwire-lessons-java-unprefixed-field-as,REQ-implement-fix-pr-review-comments-without-collapsing-scc-type-script-no implements=PLAN-phase-12-of-scc-x-ripwire-lessons-java-unprefixed-field-as-receiver-typ
fn refuse_corrupt_existing_db(path: &Path) -> Result<()> {
    let Ok(meta) = std::fs::metadata(path) else {
        return Ok(());
    };
    if !meta.is_file() || meta.len() == 0 {
        return Ok(());
    }
    if meta.len() < 100 {
        return Err(StoreError::Corrupt("truncated sqlite header".into()));
    }
    let mut f = std::fs::File::open(path).map_err(|e| StoreError::Corrupt(e.to_string()))?;
    let mut magic = [0u8; 16];
    let n = f.read(&mut magic).map_err(|e| StoreError::Corrupt(e.to_string()))?;
    if n < SQLITE_MAGIC.len() || magic.as_slice() != SQLITE_MAGIC {
        return Err(StoreError::Corrupt(
            "file is not a SQLite database".into(),
        ));
    }
    Ok(())
}

/// Cheap existing-DB probe: the SCC `entities` table must already exist.
/// Missing schema on a nonempty file is corrupt — do not migrate it into
/// an empty index. Not a full integrity walk.
// trace:exempt reason=internal-detail
fn probe_existing_schema(conn: &Connection) -> Result<()> {
    match conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'entities' LIMIT 1",
        [],
        |_| Ok(()),
    ) {
        Ok(()) => Ok(()),
        Err(rusqlite::Error::QueryReturnedNoRows) => Err(StoreError::Corrupt(
            "existing database is missing SCC schema".into(),
        )),
        Err(e) => Err(StoreError::Corrupt(e.to_string())),
    }
}

// trace:exempt reason=internal-detail
struct NestGuard<'c> {
    conn: &'c Connection,
    committed: bool,
}

// trace:exempt reason=internal-detail
impl NestGuard<'_> {
    // trace:exempt reason=internal-detail
    fn commit(mut self) -> Result<()> {
        self.committed = true;
        self.conn.execute_batch("RELEASE scc_nest")?;
        Ok(())
    }
}

// trace:exempt reason=internal-detail
impl Drop for NestGuard<'_> {
    // trace:exempt reason=internal-detail
    fn drop(&mut self) {
        if !self.committed {
            let _ = self
                .conn
                .execute_batch("ROLLBACK TO scc_nest; RELEASE scc_nest;");
        }
    }
}

// trace:exempt reason=internal-detail
impl Store {
    /// Open (creating if needed) the SCC database at `path` for repository
    /// rooted at `root`. `root` must exist. A truncated or garbage existing
    /// file is refused rather than migrated into a fake empty index.
    // trace:exempt reason=internal-detail
    /// Open, quarantining a corrupt database aside and starting fresh.
    /// ONLY for the index write path: a malformed file is renamed to
    /// `<name>.corrupt-<epoch>` (evidence preserved, WAL sidecars moved
    /// with it) and indexing rebuilds from the working tree. Readers keep
    /// using [`Store::open`] and fail loudly — a freshly rebuilt index is
    /// temporarily incomplete and must never be silently presented as
    /// truth on a read path. Returns the quarantine path when recovery ran.
    // trace:v1 id=impl.scc.store.open-recovering work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    pub fn open_recovering(path: &Path, root: &Path) -> Result<(Store, Option<PathBuf>)> {
        match Self::open(path, root) {
            Ok(store) => Ok((store, None)),
            Err(e) if Self::is_corruption(&e) => {
                let quarantine = Self::quarantine_db(path)?;
                let store = Self::open(path, root)?;
                Ok((store, Some(quarantine)))
            }
            Err(e) => Err(e),
        }
    }

    /// Move a corrupt database (plus WAL sidecars) aside as
    /// `<name>.db.corrupt-<epoch>`. Evidence preserved; the path is free
    /// for a fresh rebuild.
    // trace:exempt reason=internal-detail
    pub fn quarantine_db(path: &Path) -> Result<PathBuf> {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let quarantine = path.with_extension(format!("db.corrupt-{stamp}"));
        let _ = std::fs::rename(path, &quarantine);
        for suffix in ["-wal", "-shm", "-journal"] {
            let sidecar = PathBuf::from(format!("{}{suffix}", path.display()));
            if sidecar.is_file() {
                let dest = PathBuf::from(format!("{}{suffix}", quarantine.display()));
                let _ = std::fs::rename(&sidecar, &dest);
            }
        }
        Ok(quarantine)
    }

    /// True for corruption (as opposed to e.g. missing files or permission
    /// errors): the explicit Corrupt refusal plus SQLite's own malformed /
    /// not-a-database errors, which surface lazily on first query despite a
    /// valid-looking header.
    // trace:exempt reason=internal-detail
    pub fn is_corruption(e: &StoreError) -> bool {
        match e {
            StoreError::Corrupt(_) => true,
            StoreError::Sqlite(inner) => {
                let m = inner.to_string();
                m.contains("malformed")
                    || m.contains("not a database")
                    || m.contains("database disk image")
            }
            _ => false,
        }
    }

    /// Begin a write batch: the outermost begin issues BEGIN IMMEDIATE,
    /// nested begins are depth-counted no-ops. Pair with [`Store::batch_end`]
    /// (commit at depth zero) or [`Store::batch_abort`] (full rollback).
    /// Lets one commit cover a whole file's facts instead of one fsync per
    /// row — the dominant index-time cost on fsync-bound disks.
    // trace:exempt reason=internal-detail
    pub fn batch_begin(&self) -> Result<()> {
        use std::sync::atomic::Ordering;
        if self.batch_depth.fetch_add(1, Ordering::SeqCst) == 0 {
            if let Err(e) = self.conn.execute_batch("BEGIN IMMEDIATE") {
                self.batch_depth.fetch_sub(1, Ordering::SeqCst);
                return Err(e.into());
            }
        }
        Ok(())
    }

    // trace:exempt reason=internal-detail
    pub fn batch_end(&self) -> Result<()> {
        use std::sync::atomic::Ordering;
        if self.batch_depth.load(Ordering::SeqCst) == 0 {
            return Ok(());
        }
        if self.batch_depth.fetch_sub(1, Ordering::SeqCst) == 1 {
            if let Err(e) = self.conn.execute_batch("COMMIT") {
                let _ = self.conn.execute_batch("ROLLBACK");
                return Err(e.into());
            }
        }
        Ok(())
    }

    // trace:exempt reason=internal-detail
    pub fn batch_abort(&self) {
        use std::sync::atomic::Ordering;
        if self.batch_depth.swap(0, Ordering::SeqCst) > 0 {
            let _ = self.conn.execute_batch("ROLLBACK");
        }
    }

    /// Run `f` inside a batch: commit on success, full rollback on error.
    /// Per-file callers use this so a failed file leaves no partial facts.
    // trace:v1 id=impl.scc.store.batch-writes work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-NX53P4B7
    pub fn batch_write<T, E>(&self, f: impl FnOnce() -> std::result::Result<T, E>) -> std::result::Result<T, E>
    where
        E: From<StoreError>,
    {
        self.batch_begin()?;
        match f() {
            Ok(v) => self.batch_end().map_err(E::from).map(|_| v),
            Err(e) => {
                self.batch_abort();
                Err(e)
            }
        }
    }

    /// Nest-safe unit of work inside a batch: a savepoint when a batch is
    /// open (plain statements join the batch directly), else a standalone
    /// transaction exactly as before. Replaces every `unchecked_transaction`
    /// so batched and unbatched callers share the code path.
    // trace:exempt reason=internal-detail
    fn nest(&self) -> Result<NestGuard<'_>> {
        self.conn.execute_batch("SAVEPOINT scc_nest")?;
        Ok(NestGuard { conn: &self.conn, committed: false })
    }

        // trace:v1 id=impl.scc.store.stable-identity work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    pub fn open(path: &Path, root: &Path) -> Result<Store> {
        let existed_nonempty = path.is_file()
            && std::fs::metadata(path).map(|m| m.len() > 0).unwrap_or(false);
        refuse_corrupt_existing_db(path)?;
        let conn = match Connection::open(path) {
            Ok(c) => c,
            Err(e) if existed_nonempty => {
                return Err(StoreError::Corrupt(e.to_string()));
            }
            Err(e) => return Err(e.into()),
        };
        if existed_nonempty {
            probe_existing_schema(&conn)?;
        }
        // A fresh database must opt into incremental auto-vacuum before the
        // first table exists; otherwise `reclaim_freelist`'s incremental
        // vacuum is a permanent no-op. Legacy databases need a one-time
        // `Store::convert_to_incremental_vacuum` from maintenance tooling.
        if !existed_nonempty {
            conn.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
        }
        conn.pragma_update(None, "journal_mode", "WAL")?;
        // 30s lock wait (issue: `scc index` failed instantly with
        // "database is locked" while a watch/daemon writer held the DB;
        // the old 5s timeout lost to multi-second index writes and the
        // bare sqlite message told the user nothing retryable). Locks
        // are transient contention, NOT corruption — never quarantine.
        conn.pragma_update(None, "busy_timeout", 30000)?;
        // FULL durability: the store is the product (agent context reads it
        // directly), not a rebuildable cache — an OS crash or power loss
        // must never leave a half-written index behind. Speed comes from
        // batching writes into one transaction per phase (see `batch_*`),
        // not from weakening the fsync contract.
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        apply_migrations(&conn)?;

        let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let name = root
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "repository".to_string());
        // Stable repository identity (§XIV): explicit operator id wins,
        // then the persistent id already stored in this database (checkout
        // moves keep their semantic identity), then basename fallback.
        let explicit = std::env::var("SCC_REPO_ID")
            .ok()
            .filter(|s| !s.trim().is_empty());
        let mut repo_id = scc_core::sanitize_key(&name);
        let mut id_source = "basename";
        if let Some(e) = explicit {
            repo_id = scc_core::sanitize_key(e.trim());
            id_source = "explicit";
        } else if existed_nonempty {
            if let Some(persisted) = Self::existing_repo_id(&conn)? {
                repo_id = persisted;
                id_source = "persistent";
            }
        }

        let mut store = Store {
            conn,
            root,
            repo_id,
            repo_name: name,
            batch_depth: std::sync::atomic::AtomicUsize::new(0),
        };
        store.ensure_repository()?;
        if id_source != "explicit" {
            if let Some(remote) = store.meta_get("remote_url")?.filter(|s| !s.is_empty()) {
                store.migrate_legacy_repo_id(None, Some(remote.as_str()))?;
            }
        }
        if id_source == "persistent" {
            store.refresh_repository_root()?;
        }
        store.meta_set("repo_id_source", id_source)?;
        Ok(store)
    }

    // trace:exempt reason=internal-detail
    fn ensure_repository(&mut self) -> Result<()> {
        let existing: Option<String> = self
            .conn
            .query_row(
                "SELECT id FROM repositories WHERE id = ?1",
                params![self.repo_id],
                |r| r.get(0),
            )
            .optional()?;
        if existing.is_none() {
            self.conn.execute(
                "INSERT INTO repositories (id, name, root, indexed_at) VALUES (?1, ?2, ?3, ?4)",
                params![
                    self.repo_id,
                    self.repo_name,
                    self.root.to_string_lossy(),
                    scc_core::now_rfc3339()
                ],
            )?;
        }
        Ok(())
    }
    /// The repository id already persisted in this database, if any.
    /// A moved checkout keeps the id its entities were written under.
    // trace:exempt reason=internal-detail
    fn existing_repo_id(conn: &Connection) -> Result<Option<String>> {
        let id: Option<String> = conn
            .query_row(
                "SELECT id FROM repositories ORDER BY rowid LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()?;
        Ok(id)
    }

    /// Point the persisted repository row at the current checkout path
    /// after a move. Identity (id) is untouched; only the provenance
    /// path (root) follows the checkout.
    // trace:exempt reason=internal-detail
    fn refresh_repository_root(&self) -> Result<()> {
        self.conn.execute(
            "UPDATE repositories SET root = ?1, name = ?2 WHERE id = ?3",
            params![
                self.root.to_string_lossy(),
                self.repo_name,
                self.repo_id
            ],
        )?;
        Ok(())
    }

    /// Adopt a stable identity derived from explicit config or the git
    /// remote. Only applies to a fresh database (no entities yet): once
    /// entity ids are written under an id, that id is load-bearing and
    /// must survive via the persistent rule in [`Store::open`] instead.
    /// Returns true when the identity changed.
    // trace:v1 id=impl.scc.store.adopt-stable-identity work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    pub fn adopt_stable_identity(
        &mut self,
        explicit: Option<&str>,
        remote_url: Option<&str>,
    ) -> Result<bool> {
        if self.meta_get("repo_id_source")?.as_deref() == Some("explicit") {
            return Ok(false);
        }
        let n: u64 = self.conn.query_row(
            "SELECT COUNT(*) FROM entities",
            [],
            |r| r.get(0),
        )?;
        if n > 0 {
            return Ok(false);
        }
        let basename = self
            .root
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "repository".to_string());
        let id = scc_core::identity::stable_repo_id(explicit, remote_url, &basename);
        if id == self.repo_id {
            return Ok(false);
        }
        self.conn.execute(
            "DELETE FROM repositories WHERE id = ?1",
            params![self.repo_id],
        )?;
        self.repo_id = id;
        self.ensure_repository()?;
        self.meta_set("repo_id_source", "remote")?;
        Ok(true)
    }

    /// Rewrite a persisted repository id produced by the pre-fix
    /// credential-leaking remote sanitizer, across every stored URI column.
    /// Returns true when a migration ran.
// trace:v1 id=impl.scc.store.migrate-legacy-repo-id work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    pub fn migrate_legacy_repo_id(
        &mut self,
        explicit: Option<&str>,
        remote_url: Option<&str>,
    ) -> Result<bool> {
        if self.meta_get("repo_id_source")?.as_deref() == Some("explicit") {
            return Ok(false);
        }
        let basename = self.repo_name.clone();
        let Some(new_id) = scc_core::identity::legacy_repo_id_correction(
            &self.repo_id,
            explicit,
            remote_url,
            &basename,
        ) else {
            return Ok(false);
        };
        let old_id = self.repo_id.clone();
        let old_prefix = format!("repo://{old_id}");
        let new_prefix = format!("repo://{new_id}");
        let _sp = self.nest()?;
        let tables: Vec<String> = {
            let mut stmt = self.conn.prepare(
                "SELECT name FROM sqlite_master
                 WHERE type = 'table'
                   AND name NOT LIKE 'sqlite_%'
                   AND name NOT LIKE 'entities_fts%'
                   AND name NOT LIKE 'symbols_fts%'
                   AND sql NOT LIKE 'CREATE VIRTUAL TABLE%'
                 ORDER BY name",
            )?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            let mut v = Vec::new();
            for r in rows {
                v.push(r?);
            }
            v
        };
        for table in tables {
            let qtable = sqlite_quote_ident(&table);
            let cols: Vec<(String, String)> = {
                let mut stmt = self.conn.prepare(&format!("PRAGMA table_info({qtable})"))?;
                let rows = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    ))
                })?;
                let mut v = Vec::new();
                for r in rows {
                    v.push(r?);
                }
                v
            };
            for (col, ty) in cols {
                let up = ty.to_ascii_uppercase();
                if !(up.is_empty()
                    || up.contains("TEXT")
                    || up.contains("CHAR")
                    || up.contains("CLOB"))
                {
                    continue;
                }
                let qcol = sqlite_quote_ident(&col);
                let sql = format!(
                    "UPDATE {qtable} SET {qcol} = replace({qcol}, ?1, ?2) WHERE instr({qcol}, ?1) > 0"
                );
                self.conn
                    .execute(&sql, params![&old_prefix, &new_prefix])?;
            }
        }
        self.conn.execute(
            "UPDATE repositories SET id = ?1 WHERE id = ?2",
            params![&new_id, &old_id],
        )?;
        self.conn.execute("DELETE FROM entities_fts", [])?;
        self.conn.execute(
            "INSERT INTO entities_fts (id, kind, name, attributes)
             SELECT id, kind, name, attributes FROM entities",
            [],
        )?;
        if let Some(url) = remote_url {
            self.meta_set(
                "remote_url",
                &scc_core::identity::strip_remote_credentials(url),
            )?;
        }
        self.meta_set("repo_id_source", "remote")?;
        _sp.commit()?;
        self.repo_id = new_id;
        Ok(true)
    }

    // trace:exempt reason=internal-detail
    pub fn repository(&self) -> Repository {
        Repository {
            id: self.repo_id.clone(),
            name: self.repo_name.clone(),
            url: self
                .meta_get("remote_url")
                .ok()
                .flatten()
                .filter(|s| !s.is_empty()),
        }
    }

    // ------------------------------------------------------------------
    // plugin state (§23): namespaced key/value storage. The host owns the
    // table; the plugin id owns the namespace. Keys are opaque strings;
    // values are JSON text (small config/cursor blobs, not artifacts).
    // ------------------------------------------------------------------

    // trace:exempt reason=internal-detail
    pub fn plugin_state_put(&self, plugin_id: &str, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO plugin_state (plugin_id, key, value, updated_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(plugin_id, key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            params![plugin_id, key, value, scc_core::now_rfc3339()],
        )?;
        Ok(())
    }

    // trace:exempt reason=internal-detail
    pub fn plugin_state_get(&self, plugin_id: &str, key: &str) -> Result<Option<String>> {
        let v = self
            .conn
            .query_row(
                "SELECT value FROM plugin_state WHERE plugin_id = ?1 AND key = ?2",
                params![plugin_id, key],
                |r| r.get(0),
            )
            .optional()?;
        Ok(v)
    }

    // ------------------------------------------------------------------
    // sidecar facts (§124 item 35): namespaced raw analyzer storage.
    // (plugin_id, graph, key) -> JSON value. Same host-owns-table pattern
    // as plugin_state; graphs are plugin-declared namespaces (e.g.
    // `joern-cpg`). Never read by ranking/context — promotion only.
    // ------------------------------------------------------------------

    // trace:exempt reason=internal-detail
    pub fn sidecar_put(&self, plugin_id: &str, graph: &str, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO sidecar_facts (plugin_id, graph, key, value, updated_at) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(plugin_id, graph, key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            params![plugin_id, graph, key, value, scc_core::now_rfc3339()],
        )?;
        Ok(())
    }

    // trace:exempt reason=internal-detail
    pub fn sidecar_get(&self, plugin_id: &str, graph: &str, key: &str) -> Result<Option<String>> {
        let v = self
            .conn
            .query_row(
                "SELECT value FROM sidecar_facts WHERE plugin_id = ?1 AND graph = ?2 AND key = ?3",
                params![plugin_id, graph, key],
                |r| r.get(0),
            )
            .optional()?;
        Ok(v)
    }

    // trace:exempt reason=internal-detail
    pub fn sidecar_scan(&self, plugin_id: &str, graph: &str, prefix: &str, limit: usize) -> Result<Vec<(String, String)>> {
        let esc = prefix.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
        let like = format!("{esc}%");
        let mut stmt = self.conn.prepare(
            "SELECT key, value FROM sidecar_facts WHERE plugin_id = ?1 AND graph = ?2 AND key LIKE ?3 ESCAPE '\\' ORDER BY key LIMIT ?4",
        )?;
        let rows = stmt.query_map(params![plugin_id, graph, like, limit.max(1) as i64], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>().map_err(|e| e.into())
    }

    // trace:exempt reason=internal-detail
    pub fn plugin_state_delete(&self, plugin_id: &str, key: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM plugin_state WHERE plugin_id = ?1 AND key = ?2",
            params![plugin_id, key],
        )?;
        Ok(())
    }

    // trace:exempt reason=internal-detail
    pub fn plugin_state_scan(&self, plugin_id: &str, prefix: &str, limit: usize) -> Result<Vec<(String, String)>> {
        let esc = prefix.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
        let like = format!("{esc}%");
        let mut stmt = self.conn.prepare(
            "SELECT key, value FROM plugin_state WHERE plugin_id = ?1 AND key LIKE ?2 ESCAPE '\\' ORDER BY key LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![plugin_id, like, limit.max(1) as i64], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>().map_err(|e| e.into())
    }

    // ------------------------------------------------------------------
    // meta
    // ------------------------------------------------------------------

    // trace:exempt reason=internal-detail
    pub fn meta_set(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    // trace:exempt reason=internal-detail
    pub fn meta_get(&self, key: &str) -> Result<Option<String>> {
        let v = self
            .conn
            .query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| {
                r.get(0)
            })
            .optional()?;
        Ok(v)
    }

    // trace:exempt reason=internal-detail
    pub fn meta_delete(&self, key: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM meta WHERE key = ?1", params![key])?;
        Ok(())
    }

    /// Meta keys starting with `prefix`, sorted.
    // trace:exempt reason=internal-detail
    pub fn meta_keys_with_prefix(&self, prefix: &str) -> Result<Vec<String>> {
        let esc = prefix.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
        let like = format!("{esc}%");
        let mut stmt = self.conn.prepare(
            "SELECT key FROM meta WHERE key LIKE ?1 ESCAPE '\\' ORDER BY key",
        )?;
        let rows = stmt.query_map(params![like], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Delete every meta row whose key starts with `prefix`, keeping `keep`.
    /// Returns the number of deleted rows.
    // trace:exempt reason=internal-detail
    pub fn meta_prune_prefix(&self, prefix: &str, keep: &str) -> Result<usize> {
        let n = self.conn.execute(
            "DELETE FROM meta WHERE substr(key, 1, length(?1)) = ?1 AND key <> ?2",
            params![prefix, keep],
        )?;
        Ok(n)
    }

    /// Bump one model-epoch generation. Called by every mutation path that
    /// changes system truth (index completion, LSP promotion, adapter
    /// import, intent load, runtime ingestion, derived recompilation).
    // trace:exempt reason=internal-detail
    pub fn bump_epoch(&self, kind: ModelEpochKind) -> Result<()> {
        let key = kind.meta_key();
        // Atomic read-modify-write in one statement: concurrent imports on
        // separate connections cannot both write the same generation.
        self.conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, '1')
             ON CONFLICT(key) DO UPDATE SET value =
               CAST(COALESCE(CAST(meta.value AS INTEGER), 0) + 1 AS TEXT)",
            params![key],
        )?;
        Ok(())
    }

    /// Remove every relationship attributed to `source_path`.
    // trace:exempt reason=internal-detail
    pub fn delete_relationships_with_source(&self, source_path: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM relationships WHERE source_path = ?1",
            params![source_path],
        )?;
        Ok(())
    }

    /// Current model epoch (all generations plus the latest snapshot
    /// revision). Never cached by the caller: it must reflect every change
    /// immediately.
    // trace:exempt reason=internal-detail
    pub fn model_epoch(&self) -> Result<ModelEpoch> {
        let g = |k: &str| -> Result<u64> {
            Ok(self
                .meta_get(k)?
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0))
        };
        Ok(ModelEpoch {
            source: g(ModelEpochKind::Source.meta_key())?,
            semantic: g(ModelEpochKind::Semantic.meta_key())?,
            evidence: g(ModelEpochKind::Evidence.meta_key())?,
            intent: g(ModelEpochKind::Intent.meta_key())?,
            runtime: g(ModelEpochKind::Runtime.meta_key())?,
            derived: g(ModelEpochKind::Derived.meta_key())?,
        })
    }

    // ------------------------------------------------------------------
    // snapshots
    // ------------------------------------------------------------------

    // trace:exempt reason=internal-detail
    pub fn begin_snapshot(&self, revision: &str, branch: Option<&str>) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO snapshots (revision, branch, indexed_at, status) VALUES (?1, ?2, ?3, 'active')",
            params![revision, branch, scc_core::now_rfc3339()],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    // trace:exempt reason=internal-detail
    pub fn finish_snapshot(&self, id: i64, file_count: usize) -> Result<()> {
        self.conn.execute(
            "UPDATE snapshots SET file_count = ?2, status = 'complete' WHERE id = ?1",
            params![id, file_count as i64],
        )?;
        // the indexed source tree changed — invalidate epoch-keyed packs
        self.bump_epoch(ModelEpochKind::Source)?;
        Ok(())
    }

    // trace:exempt reason=internal-detail
    pub fn latest_snapshot(&self) -> Result<Option<Snapshot>> {
        let row = self
            .conn
            .query_row(
                "SELECT revision, branch, indexed_at FROM snapshots
                 WHERE status = 'complete' ORDER BY id DESC LIMIT 1",
                [],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?;
        Ok(row.map(|(revision, branch, indexed_at)| Snapshot {
            revision,
            branch,
            indexed_at,
        }))
    }

    // trace:exempt reason=internal-detail
    pub fn snapshot_status(&self) -> Result<Option<(Snapshot, i64)>> {
        let row = self
            .conn
            .query_row(
                "SELECT revision, branch, indexed_at, (SELECT COUNT(*) FROM files) FROM snapshots
                 WHERE status = 'complete' ORDER BY id DESC LIMIT 1",
                [],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)?,
                    ))
                },
            )
            .optional()?;
        Ok(row.map(|(revision, branch, indexed_at, files)| {
            (
                Snapshot {
                    revision,
                    branch,
                    indexed_at,
                },
                files,
            )
        }))
    }

    // ------------------------------------------------------------------
    // files
    // ------------------------------------------------------------------

    // trace:exempt reason=internal-detail
    pub fn upsert_file(&self, path: &str, hash: &str, language: &str, kind: &str, size: u64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO files (path, hash, language, kind, size, indexed_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(path) DO UPDATE SET hash = excluded.hash, language = excluded.language,
               kind = excluded.kind, size = excluded.size, indexed_at = excluded.indexed_at",
            params![path, hash, language, kind, size as i64, scc_core::now_rfc3339()],
        )?;
        Ok(())
    }

    // trace:exempt reason=internal-detail
    pub fn file(&self, path: &str) -> Result<Option<(String, String, String, u64)>> {
        let row = self
            .conn
            .query_row(
                "SELECT hash, language, kind, size FROM files WHERE path = ?1",
                params![path],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, i64>(3)? as u64)),
            )
            .optional()?;
        Ok(row)
    }

    // trace:exempt reason=internal-detail
    pub fn all_files(&self) -> Result<Vec<(String, String, String, String, u64)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT path, hash, language, kind, size FROM files")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)? as u64,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    // trace:exempt reason=internal-detail
    pub fn delete_file(&self, path: &str) -> Result<()> {
        self.conn.execute("DELETE FROM files WHERE path = ?1", params![path])?;
        Ok(())
    }

// trace:exempt reason=internal-detail

    /// Remove everything tied to a source path: symbols, evidence,
    /// relationships derived from it, and symbol-level entities.
    ///
    /// SCHEMA/REACTIVE concept entities are NOT deleted by path: concepts
    /// are keyed by (kind, name) and may occur in many files. Their
    /// OCCURRENCE entities (per concept/path/owner/line) are deleted by
    /// path, the concept's `sources` provenance is recomputed from the
    /// surviving occurrences, and a concept with zero remaining
    /// occurrences is deleted entirely (with its edges) — so purging one
    /// file never deletes a schema another file still uses, and the
    /// derived occurrence count naturally reflects the survivors.
// trace:v1 id=impl.scc.store.purge-path work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    pub fn purge_path(&self, path: &str) -> Result<()> {
        let _sp = self.nest()?;
        // concepts this path's occurrences attach to — captured before any
        // deletion so their provenance can be recomputed afterwards
        let affected_concepts: Vec<String> = {
            let mut stmt = self.conn.prepare(
                "SELECT DISTINCT r.object FROM relationships r
                 JOIN entities e ON e.id = r.subject
                 WHERE r.predicate = ?1 AND e.kind = ?2 AND instr(e.sources, ?3) > 0",
            )?;
            let rows = stmt.query_map(
                params![
                    scc_core::predicates::OCCURS,
                    scc_core::kinds::OCCURRENCE,
                    json_string_literal(path)
                ],
                |r| r.get::<_, String>(0),
            )?;
            let mut v = Vec::new();
            for r in rows {
                v.push(r?);
            }
            v.sort();
            v.dedup();
            v
        };
        // this path's occurrence entities (for edge + FTS cleanup)
        let occ_ids: Vec<String> = {
            let mut stmt = self.conn.prepare(
                "SELECT id FROM entities WHERE kind = ?1 AND instr(sources, ?2) > 0",
            )?;
            let rows = stmt.query_map(
                params![scc_core::kinds::OCCURRENCE, json_string_literal(path)],
                |r| r.get::<_, String>(0),
            )?;
            let mut v = Vec::new();
            for r in rows {
                v.push(r?);
            }
            v
        };
        // symbol entities: repo://{repo}/symbol/{path}/{name}
        let ev_ids: Vec<String> = {
            let mut stmt = self.conn.prepare("SELECT id FROM evidence WHERE path = ?1")?;
            let rows = stmt.query_map(params![path], |r| r.get::<_, String>(0))?;
            let mut v = Vec::new();
            for r in rows {
                v.push(r?);
            }
            v
        };
        // collect the file's symbol names before deleting them
        let sym_names: Vec<String> = {
            let mut stmt = self.conn.prepare("SELECT name FROM symbols WHERE file = ?1")?;
            let rows = stmt.query_map(params![path], |r| r.get::<_, String>(0))?;
            let mut v = Vec::new();
            for r in rows {
                v.push(r?);
            }
            v
        };
        self.conn.execute("DELETE FROM symbols WHERE file = ?1", params![path])?;
        self.conn.execute("DELETE FROM symbols_fts WHERE file = ?1", params![path])?;
        self.conn.execute("DELETE FROM imports WHERE file = ?1", params![path])?;
        self.conn.execute("DELETE FROM evidence WHERE path = ?1", params![path])?;
        // relationships pointing at this file's symbol entities (calls from
        // unchanged files into removed symbols must not dangle)
        let mut orphaned_evidence: Vec<String> = Vec::new();
        for name in sym_names {
            let sid = scc_core::symbol_id(&self.repo_id, path, &name);
            let mut stmt = self.conn.prepare(
                "SELECT id, evidence FROM relationships WHERE subject = ?1 OR object = ?1",
            )?;
            let rows = stmt.query_map(params![sid], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            let mut to_delete: Vec<(String, String)> = Vec::new();
            for r in rows {
                to_delete.push(r?);
            }
            drop(stmt);
            for (rid, ev_json) in to_delete {
                if let Ok(ev_ids) = serde_json::from_str::<Vec<String>>(&ev_json) {
                    orphaned_evidence.extend(ev_ids);
                }
                self.conn.execute("DELETE FROM relationships WHERE id = ?1", params![rid])?;
            }
        }
        // NOTE: evidence referenced only by deleted relationships is swept
        // later by `sweep_orphan_evidence` after the derived layer rebuilds
        // (component/flow edges may still reference it until then).
        let _ = orphaned_evidence;
        // symbol entities: repo://{repo}/symbol/{encoded-path}/{name}.
        // Match the exact percent-encoded prefix with case-sensitive instr.
        let symbol_prefix = scc_core::symbol_id(&self.repo_id, path, "");
        let symbol_entity_ids: Vec<String> = {
            let mut stmt = self
                .conn
                .prepare("SELECT id FROM entities WHERE instr(id, ?1) = 1")?;
            let rows = stmt.query_map(params![symbol_prefix], |r| r.get::<_, String>(0))?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        };
        for id in &symbol_entity_ids {
            self.purge_entity_row(id)?;
        }
        // non-concept entities whose sources include the path (stores,
        // routes, contracts, ...). A multi-source entity keeps the surviving
        // sources and is deleted only when this was its last source.
        // SCHEMA/REACTIVE concepts are keyed by (kind, name) across files and
        // handled below from their live occurrences; OCCURRENCE rows are
        // handled from `occ_ids`.
        let removed_evidence: HashSet<&str> = ev_ids.iter().map(String::as_str).collect();
        let source_members: Vec<(String, String, String, String, String, String)> = {
            let mut stmt = self.conn.prepare(
                "SELECT id, kind, name, attributes, sources, evidence FROM entities
                 WHERE instr(sources, ?1) > 0 AND kind NOT IN (?2, ?3, ?4)",
            )?;
            let rows = stmt.query_map(
                params![
                    json_string_literal(path),
                    scc_core::kinds::SCHEMA,
                    scc_core::kinds::REACTIVE,
                    scc_core::kinds::OCCURRENCE
                ],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                    ))
                },
            )?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        };
        for (id, kind, name, attrs_json, sources_json, evidence_json) in source_members {
            let mut remaining: Vec<String> =
                serde_json::from_str(&sources_json).unwrap_or_default();
            remaining.retain(|s| s != path);
            if remaining.is_empty() {
                self.purge_entity_row(&id)?;
            } else {
                let mut attrs: serde_json::Map<String, serde_json::Value> =
                    serde_json::from_str(&attrs_json).unwrap_or_default();
                let mut name = name;
                let mut updated_attrs: Option<String> = None;
                if let Some(v) = attrs.get_mut("labels_by_path") {
                    if let Ok(mut by_path) = serde_json::from_value::<
                        std::collections::BTreeMap<String, Vec<String>>,
                    >(v.clone())
                    {
                        by_path.remove(path);
                        let mut labels: Vec<String> =
                            by_path.values().flatten().cloned().collect();
                        labels.sort();
                        labels.dedup();
                        if kind == scc_core::kinds::DATA_STORE {
                            if let Some(first) = labels.first() {
                                name = first.clone();
                            }
                        }
                        *v = serde_json::to_value(&by_path)
                            .unwrap_or_else(|_| serde_json::json!({}));
                        attrs.insert(
                            "labels".to_string(),
                            serde_json::to_value(&labels)
                                .unwrap_or_else(|_| serde_json::json!([])),
                        );
                        updated_attrs = Some(serde_json::to_string(&attrs)?);
                    }
                }
                match strip_evidence_ids(&evidence_json, &removed_evidence) {
                    Some(evidence) => {
                        self.conn.execute(
                            "UPDATE entities SET sources = ?1, evidence = ?2 WHERE id = ?3",
                            params![
                                serde_json::to_string(&remaining)?,
                                serde_json::to_string(&evidence)?,
                                id
                            ],
                        )?;
                    }
                    None => {
                        self.conn.execute(
                            "UPDATE entities SET sources = ?1 WHERE id = ?2",
                            params![serde_json::to_string(&remaining)?, id],
                        )?;
                    }
                }
                if let Some(attrs_json) = updated_attrs {
                    self.conn.execute(
                        "UPDATE entities SET name = ?1, attributes = ?2 WHERE id = ?3",
                        params![name, attrs_json.clone(), id],
                    )?;
                    self.conn.execute(
                        "DELETE FROM entities_fts WHERE id = ?1",
                        params![id],
                    )?;
                    self.conn.execute(
                        "INSERT INTO entities_fts (id, kind, name, attributes) VALUES (?1, ?2, ?3, ?4)",
                        params![id, kind, name, attrs_json],
                    )?;
                }
            }
        }
        self.conn.execute(
            "DELETE FROM relationships WHERE source_path = ?1",
            params![path],
        )?;
        // relationships referencing removed evidence ids
        for ev in &ev_ids {
            self.conn.execute(
                "DELETE FROM relationships WHERE instr(evidence, ?1) > 0",
                params![json_string_literal(ev)],
            )?;
        }
        self.conn.execute(
            "DELETE FROM tests WHERE file = ?1",
            params![path],
        )?;
        // occurrence entities: delete their edges, embeddings, FTS rows, and
        // canonical rows
        for oid in &occ_ids {
            self.purge_entity_row(oid)?;
        }
        // recompute concept provenance: a concept survives as long as any
        // occurrence remains — its sources become the surviving occurrence
        // paths (deduped, sorted). With zero occurrences the concept and
        // its edges are gone.
        for concept in &affected_concepts {
            let remaining: Vec<String> = {
                let mut stmt = self.conn.prepare(
                    "SELECT DISTINCT json_extract(e.attributes, '$.path') FROM entities e
                     JOIN relationships r ON r.subject = e.id
                     WHERE r.predicate = ?1 AND r.object = ?2 AND e.kind = ?3
                       AND json_extract(e.attributes, '$.path') IS NOT NULL
                     ORDER BY 1",
                )?;
                let rows = stmt.query_map(
                    params![
                        scc_core::predicates::OCCURS,
                        concept,
                        scc_core::kinds::OCCURRENCE
                    ],
                    |r| r.get::<_, String>(0),
                )?;
                let mut v = Vec::new();
                for r in rows {
                    v.push(r?);
                }
                v
            };
            if remaining.is_empty() {
                self.purge_entity_row(concept)?;
            } else {
                let evidence_json: Option<String> = self
                    .conn
                    .query_row(
                        "SELECT evidence FROM entities WHERE id = ?1",
                        params![concept],
                        |r| r.get(0),
                    )
                    .optional()?;
                match evidence_json
                    .as_deref()
                    .and_then(|js| strip_evidence_ids(js, &removed_evidence))
                {
                    Some(evidence) => {
                        self.conn.execute(
                            "UPDATE entities SET sources = ?1, evidence = ?2 WHERE id = ?3",
                            params![
                                serde_json::to_string(&remaining)?,
                                serde_json::to_string(&evidence)?,
                                concept
                            ],
                        )?;
                    }
                    None => {
                        self.conn.execute(
                            "UPDATE entities SET sources = ?1 WHERE id = ?2",
                            params![serde_json::to_string(&remaining)?, concept],
                        )?;
                    }
                }
            }
        }
        _sp.commit()?;
        Ok(())
    }

    /// Delete entity FTS rows whose entity row is gone. Older indexers left
    /// these behind when purging paths, leaving remote values searchable.
// trace:v1 id=impl.scc.store.purge-orphan-entity-fts work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    pub fn purge_orphan_entity_fts(&self) -> Result<()> {
        self.conn.execute(
            "DELETE FROM entities_fts WHERE id NOT IN (SELECT id FROM entities)",
            [],
        )?;
        Ok(())
    }

    /// Files that import this path or CALL one of its symbols. Used to
    /// re-extract hash-unchanged dependents so incremental ≡ cold after
    /// type-narrowed CALLS are written on the caller.
    // trace:exempt reason=internal-detail
    pub fn paths_depending_on(&self, path: &str) -> Result<Vec<String>> {
        let file_id = scc_core::entity_id(&self.repo_id, scc_core::kinds::FILE, path);
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT source_path FROM relationships
             WHERE source_path != ?1 AND source_path != ''
               AND predicate IN (?4, ?5)
               AND (
                 object = ?2
                 OR object IN (
                   SELECT id FROM entities
                   WHERE kind = ?3 AND json_extract(attributes, '$.file') = ?1
                 )
               )
             ORDER BY source_path",
        )?;
        let rows = stmt.query_map(
            params![
                path,
                file_id,
                scc_core::kinds::SYMBOL,
                scc_core::predicates::IMPORTS,
                scc_core::predicates::CALLS
            ],
            |r| r.get::<_, String>(0),
        )?;
        let mut out = Vec::new();
        for r in rows {
            let p = r?;
            if !p.is_empty() {
                out.push(p);
            }
        }
        Ok(out)
    }

    /// Remove all indexed facts (used by full reindex).
    // trace:exempt reason=internal-detail
    pub fn purge_all(&self) -> Result<()> {
        let _sp = self.nest()?;
        for table in [
            "symbols",
            "symbols_fts",
            "imports",
            "entities",
            "entities_fts",
            "relationships",
            "evidence",
            "components",
            "flows",
            "flow_graphs",
            "invariants",
            "tests",
            "context_cache",
            "drift_findings",
            "embeddings",
            "runtime_edges",
            "trace_signatures",
        ] {
            self.conn.execute(&format!("DELETE FROM {table}"), [])?;
        }
        self.conn.execute("DELETE FROM files", [])?;
        self.conn.execute("DELETE FROM snapshots", [])?;
        _sp.commit()?;
        Ok(())
    }

    // ------------------------------------------------------------------
    // symbols
    // ------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    // trace:exempt reason=internal-detail
    pub fn insert_symbol(
        &self,
        file: &str,
        name: &str,
        kind: &str,
        signature: Option<&str>,
        start_line: u32,
        end_line: u32,
        exported: bool,
        docstring: Option<&str>,
    ) -> Result<i64> {
        // A declaration is keyed by file/name/kind/line-range. Lookup and
        // write happen inside one IMMEDIATE transaction so concurrent adapter
        // imports cannot both insert a duplicate.
        self.batch_write(|| -> Result<i64> {
            let candidates: Vec<(i64, Option<String>, bool, Option<String>)> = {
                let mut stmt = self.conn.prepare(
                    "SELECT id, signature, exported, docstring FROM symbols
                     WHERE file = ?1 AND name = ?2 AND symbol_kind = ?3
                       AND start_line = ?4 AND end_line = ?5 ORDER BY id",
                )?;
                let rows = stmt.query_map(
                    params![
                        file,
                        name,
                        kind,
                        start_line as i64,
                        end_line as i64
                    ],
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, Option<String>>(1)?,
                            r.get::<_, i64>(2)? != 0,
                            r.get::<_, Option<String>>(3)?,
                        ))
                    },
                )?;
                let mut out = Vec::new();
                for row in rows {
                    out.push(row?);
                }
                out
            };
            let nonempty = |s: &Option<String>| {
                s.as_deref().map(|v| !v.trim().is_empty()).unwrap_or(false)
            };
            let incoming_sig: Option<String> = signature
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string);
            let incoming_doc: Option<String> = docstring
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string);
            // Prefer the same signature; a missing incoming signature merges
            // into an existing declaration without erasing its metadata.
            // A different non-empty signature at the same (often 0,0) range
            // is a distinct overload and gets its own row.
            let target = if let Some(sig) = incoming_sig.as_deref() {
                candidates
                    .iter()
                    .find(|(_, s, _, _)| {
                        s.as_deref().map(str::trim) == Some(sig.trim())
                    })
                    .or_else(|| candidates.iter().find(|(_, s, _, _)| !nonempty(s)))
                    .map(|(id, _, _, _)| *id)
            } else {
                candidates
                    .iter()
                    .find(|(_, s, _, _)| !nonempty(s))
                    .or_else(|| if candidates.len() == 1 { candidates.first() } else { None })
                    .or_else(|| candidates.first())
                    .map(|(id, _, _, _)| *id)
            };
            if let Some(id) = target {
                let (_, old_sig, old_exported, old_doc) = candidates
                    .iter()
                    .find(|(cid, _, _, _)| *cid == id)
                    .expect("target came from candidates");
                let merged_sig = incoming_sig
                    .clone()
                    .or_else(|| old_sig.clone().filter(|s| !s.trim().is_empty()));
                let merged_doc = incoming_doc
                    .clone()
                    .or_else(|| old_doc.clone().filter(|s| !s.trim().is_empty()));
                let merged_exported = *old_exported || exported;
                self.conn.execute(
                    "UPDATE symbols SET signature = ?1, exported = ?2, docstring = ?3 WHERE id = ?4",
                    params![merged_sig, merged_exported as i64, merged_doc, id],
                )?;
                // FTS rows are keyed by the symbol id (explicit rowid), so
                // update exactly this declaration's index row.
                let removed = self.conn.execute(
                    "DELETE FROM symbols_fts WHERE rowid = ?1",
                    params![id],
                )?;
                if removed == 0 {
                    // Legacy rows used an unrelated auto rowid: match every
                    // field of the declaration being replaced.
                    let legacy = self
                        .conn
                        .query_row(
                            "SELECT rowid FROM symbols_fts
                             WHERE file = ?1 AND name = ?2 AND signature = ?3
                               AND symbol_kind = ?4 LIMIT 1",
                            params![
                                file,
                                name,
                                old_sig.as_deref().unwrap_or(""),
                                kind
                            ],
                            |r| r.get::<_, i64>(0),
                        )
                        .optional()?;
                    if let Some(rid) = legacy {
                        self.conn.execute(
                            "DELETE FROM symbols_fts WHERE rowid = ?1",
                            params![rid],
                        )?;
                    }
                }
                self.conn.execute(
                    "INSERT OR REPLACE INTO symbols_fts (rowid, name, signature, symbol_kind, file)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        id,
                        name,
                        merged_sig.as_deref().unwrap_or(""),
                        kind,
                        file
                    ],
                )?;
                return Ok(id);
            }
            self.conn.execute(
                "INSERT INTO symbols (file, name, symbol_kind, signature, start_line, end_line, exported, docstring)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    file,
                    name,
                    kind,
                    signature,
                    start_line as i64,
                    end_line as i64,
                    exported as i64,
                    docstring
                ],
            )?;
            let id = self.conn.last_insert_rowid();
            self.conn.execute(
                "INSERT OR REPLACE INTO symbols_fts (rowid, name, signature, symbol_kind, file)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![id, name, signature.unwrap_or(""), kind, file],
            )?;
            Ok(id)
        })
    }

    // trace:exempt reason=internal-detail
    pub fn symbols_in_file(&self, file: &str) -> Result<Vec<(i64, String, String, Option<String>, u32, u32, bool, Option<String>)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, name, symbol_kind, signature, start_line, end_line, exported, docstring FROM symbols WHERE file = ?1 ORDER BY start_line")?;
        let rows = stmt.query_map(params![file], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, i64>(4)? as u32,
                r.get::<_, i64>(5)? as u32,
                r.get::<_, i64>(6)? != 0,
                r.get::<_, Option<String>>(7)?,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Symbol rows with this name. `signature` is nullable in SQLite and is
    /// mapped to the empty string to keep the stable `(file, kind, signature)`
    /// tuple contract.
    // trace:exempt reason=internal-detail
    pub fn symbols_named(&self, name: &str) -> Result<Vec<(String, String, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT file, symbol_kind, COALESCE(signature, '') FROM symbols WHERE name = ?1",
        )?;
        let rows = stmt.query_map(params![name], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    // ------------------------------------------------------------------
    // imports
    // ------------------------------------------------------------------

    // trace:exempt reason=internal-detail
    pub fn insert_imports(&self, file: &str, imports: &[(String, Vec<(String, String)>, u32, String)]) -> Result<()> {
        let _sp = self.nest()?;
        self.conn.execute("DELETE FROM imports WHERE file = ?1", params![file])?;
        for (module, names, line, typ) in imports {
            self.conn.execute(
                "INSERT INTO imports (file, module, names, line, type) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![file, module, serde_json::to_string(names)?, *line as i64, typ],
            )?;
        }
        _sp.commit()?;
        Ok(())
    }

    // trace:exempt reason=internal-detail
    pub fn imports_in_file(&self, file: &str) -> Result<Vec<(String, Vec<(String, String)>, u32, String)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT module, names, line, type FROM imports WHERE file = ?1 ORDER BY line")?;
        let rows = stmt.query_map(params![file], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)? as u32,
                r.get::<_, String>(3)?,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            let (module, names, line, typ) = r?;
            out.push((
                module,
                serde_json::from_str(&names).unwrap_or_default(),
                line,
                typ,
            ));
        }
        Ok(out)
    }

    // trace:exempt reason=internal-detail
    pub fn all_imports(&self) -> Result<Vec<(String, String, Vec<(String, String)>, u32, String)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT file, module, names, line, type FROM imports ORDER BY file, line")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)? as u32,
                r.get::<_, String>(4)?,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            let (file, module, names, line, typ) = r?;
            out.push((
                file,
                module,
                serde_json::from_str(&names).unwrap_or_default(),
                line,
                typ,
            ));
        }
        Ok(out)
    }

    // ------------------------------------------------------------------
    // entities
    // ------------------------------------------------------------------

    // trace:exempt reason=internal-detail
    pub fn insert_entity(&self, entity: &Entity, sources: &[String]) -> Result<()> {
        let _sp = self.nest()?;
        let origin = match &entity.origin {
            Some(v) => serde_json::to_string(v)?,
            None => String::new(),
        };
        self.conn.execute(
            "INSERT OR REPLACE INTO entities (id, kind, name, attributes, evidence, sources, origin)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                entity.id,
                entity.kind,
                entity.name,
                serde_json::to_string(&entity.attributes)?,
                serde_json::to_string(&entity.evidence)?,
                serde_json::to_string(sources)?,
                origin,
            ],
        )?;
        // FTS5 has no unique constraint on `id`: INSERT OR REPLACE would
        // append a duplicate row on every re-index. Replace explicitly in
        // the same savepoint as the canonical row.
        self.conn
            .execute("DELETE FROM entities_fts WHERE id = ?1", params![entity.id])?;
        self.conn.execute(
            "INSERT INTO entities_fts (id, kind, name, attributes) VALUES (?1, ?2, ?3, ?4)",
            params![
                entity.id,
                entity.kind,
                entity.name,
                serde_json::to_string(&entity.attributes)?
            ],
        )?;
        _sp.commit()?;
        Ok(())
    }

    // trace:exempt reason=internal-detail
    pub fn get_entity(&self, id: &str) -> Result<Option<Entity>> {
        let row = self
            .conn
            .query_row(
                "SELECT id, kind, name, attributes, evidence, origin FROM entities WHERE id = ?1",
                params![id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                    ))
                },
            )
            .optional()?;
        Ok(row.map(|(id, kind, name, attributes, evidence, origin)| Entity {
            id,
            kind,
            name,
            attributes: serde_json::from_str(&attributes).unwrap_or_default(),
            evidence: serde_json::from_str(&evidence).unwrap_or_default(),
            origin: parse_origin(&origin),
        }))
    }

    /// The `sources` provenance list of an entity — the repository-relative
    /// file paths that produced it. Stored separately from [`Entity`]
    /// (which carries no sources field), so this is the only reader.
    // trace:v1 id=impl.scc.store.entity_sources work=WORK-SCC-001 satisfies=REQ-SCC-IR
    pub fn entity_sources(&self, id: &str) -> Result<Vec<String>> {
        let row = self
            .conn
            .query_row(
                "SELECT sources FROM entities WHERE id = ?1",
                params![id],
                |r| r.get::<_, String>(0),
            )
            .optional()?;
        Ok(row
            .map(|s| serde_json::from_str(&s).unwrap_or_default())
            .unwrap_or_default())
    }

    /// Live OCCURRENCE entities attached to a concept (OCCURS edges),
    /// sorted by id. Concept counts and `sources` provenance are always
    /// derived from these — never from a stored, write-time-mutated counter.
    // trace:v1 id=impl.scc.store.concept_occurrences work=WORK-SCC-001 satisfies=REQ-SCC-IR
    pub fn concept_occurrences(&self, concept_id: &str) -> Result<Vec<Entity>> {
        let mut stmt = self.conn.prepare(
            "SELECT e.id, e.kind, e.name, e.attributes, e.evidence, e.origin FROM entities e
             JOIN relationships r ON r.subject = e.id
             WHERE r.predicate = ?1 AND r.object = ?2 AND e.kind = ?3
             ORDER BY e.id",
        )?;
        let rows = stmt.query_map(
            params![
                scc_core::predicates::OCCURS,
                concept_id,
                scc_core::kinds::OCCURRENCE
            ],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                ))
            },
        )?;
        let mut out = Vec::new();
        for r in rows {
            let (id, kind, name, attributes, evidence, origin) = r?;
            out.push(Entity {
                id,
                kind,
                name,
                attributes: serde_json::from_str(&attributes).unwrap_or_default(),
                evidence: serde_json::from_str(&evidence).unwrap_or_default(),
                origin: parse_origin(&origin),
            });
        }
        Ok(out)
    }

    // trace:exempt reason=internal-detail
    pub fn entities_by_kind(&self, kind: &str) -> Result<Vec<Entity>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, kind, name, attributes, evidence, origin FROM entities WHERE kind = ?1 ORDER BY name")?;
        let rows = stmt.query_map(params![kind], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            let (id, kind, name, attributes, evidence, origin) = r?;
            out.push(Entity {
                id,
                kind,
                name,
                attributes: serde_json::from_str(&attributes).unwrap_or_default(),
                evidence: serde_json::from_str(&evidence).unwrap_or_default(),
                origin: parse_origin(&origin),
            });
        }
        Ok(out)
    }

    // trace:exempt reason=internal-detail
    pub fn all_entities(&self) -> Result<Vec<Entity>> {
        self.all_entities_impl()
    }

    // trace:exempt reason=internal-detail
    fn all_entities_impl(&self) -> Result<Vec<Entity>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, kind, name, attributes, evidence, origin FROM entities ORDER BY kind, name")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            let (id, kind, name, attributes, evidence, origin) = r?;
            out.push(Entity {
                id,
                kind,
                name,
                attributes: serde_json::from_str(&attributes).unwrap_or_default(),
                evidence: serde_json::from_str(&evidence).unwrap_or_default(),
                origin: parse_origin(&origin),
            });
        }
        Ok(out)
    }

    // trace:exempt reason=internal-detail
    pub fn delete_entity(&self, id: &str) -> Result<()> {
        self.conn.execute("DELETE FROM entities WHERE id = ?1", params![id])?;
        self.conn
            .execute("DELETE FROM entities_fts WHERE id = ?1", params![id])?;
        self.conn
            .execute("DELETE FROM embeddings WHERE entity_id = ?1", params![id])?;
        Ok(())
    }

    /// Delete one entity together with its edges, FTS row, and embedding.
    /// Used by [`Store::purge_path`] for entities the purge fully removes.
    // trace:exempt reason=internal-detail
    fn purge_entity_row(&self, id: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM relationships WHERE subject = ?1 OR object = ?1",
            params![id],
        )?;
        self.conn
            .execute("DELETE FROM entities WHERE id = ?1", params![id])?;
        self.conn
            .execute("DELETE FROM entities_fts WHERE id = ?1", params![id])?;
        self.conn
            .execute("DELETE FROM embeddings WHERE entity_id = ?1", params![id])?;
        Ok(())
    }

    // trace:exempt reason=internal-detail
    pub fn delete_entities(&self, ids: &[String]) -> Result<()> {
        for id in ids {
            self.delete_entity(id)?;
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // relationships
    // ------------------------------------------------------------------

    // trace:exempt reason=internal-detail
    pub fn insert_relationship(&self, rel: &Relationship, source_path: &str) -> Result<()> {
        let origin = match &rel.origin {
            Some(v) => serde_json::to_string(v)?,
            None => String::new(),
        };
        self.conn.execute(
            "INSERT OR REPLACE INTO relationships (id, subject, predicate, object, provenance, confidence, evidence, verified_at, source_path, origin)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                rel.id,
                rel.subject,
                rel.predicate,
                rel.object,
                rel.provenance.as_str(),
                rel.confidence,
                serde_json::to_string(&rel.evidence)?,
                rel.verified_at,
                source_path,
                origin,
            ],
        )?;
        Ok(())
    }

    // trace:exempt reason=internal-detail
    pub fn relationships_for(&self, subject: &str) -> Result<Vec<Relationship>> {
        self.query_relationships("SELECT * FROM relationships WHERE subject = ?1 ORDER BY id", params![subject])
    }

    // trace:exempt reason=internal-detail
    pub fn relationships_to(&self, object: &str) -> Result<Vec<Relationship>> {
        self.query_relationships("SELECT * FROM relationships WHERE object = ?1 ORDER BY id", params![object])
    }

    // trace:exempt reason=internal-detail
    pub fn relationships_between(&self, subject: &str, predicate: &str, object: &str) -> Result<Vec<Relationship>> {
        self.query_relationships(
            "SELECT * FROM relationships WHERE subject = ?1 AND predicate = ?2 AND object = ?3",
            params![subject, predicate, object],
        )
    }

    // trace:exempt reason=internal-detail
    pub fn all_relationships(&self) -> Result<Vec<Relationship>> {
        self.query_relationships("SELECT * FROM relationships ORDER BY id", [])
    }

    /// Relationship ids with the given source path and predicate.
    // trace:exempt reason=internal-detail
    pub fn relationship_ids_with_source(&self, path: &str, predicate: &str) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT id FROM relationships WHERE source_path = ?1 AND predicate = ?2",
        )?;
        let rows = stmt.query_map(params![path, predicate], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    // trace:exempt reason=internal-detail
    pub fn count_relationships(&self) -> Result<u64> {
        Ok(self
            .conn
            .query_row("SELECT COUNT(*) FROM relationships", [], |r| r.get(0))?)
    }

    // trace:exempt reason=internal-detail
    pub fn delete_relationship(&self, id: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM relationships WHERE id = ?1", params![id])?;
        Ok(())
    }

    // trace:exempt reason=internal-detail
    fn query_relationships(
        &self,
        sql: &str,
        // trace:exempt reason=internal-detail
        p: impl rusqlite::Params,
    ) -> Result<Vec<Relationship>> {
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(p, |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, f64>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, String>(7)?,
                r.get::<_, String>(9)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, subject, predicate, object, provenance, confidence, evidence, verified_at, origin) =
                row?;
            out.push(Relationship {
                id,
                subject,
                predicate,
                object,
                provenance: parse_provenance(&provenance),
                confidence,
                evidence: serde_json::from_str(&evidence).unwrap_or_default(),
                verified_at,
                origin: parse_origin(&origin),
            });
        }
        Ok(out)
    }

    // ------------------------------------------------------------------
    // evidence
    // ------------------------------------------------------------------

    // trace:exempt reason=internal-detail
    pub fn insert_evidence(&self, ev: &Evidence) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO evidence (id, type, path, symbol, start_line, start_column, end_line, revision, content_hash, extractor, extractor_version)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                ev.id,
                evidence_type_str(&ev.r#type),
                ev.path,
                ev.symbol,
                ev.start_line.map(|l| l as i64),
                ev.start_column.map(|c| c as i64),
                ev.end_line.map(|l| l as i64),
                ev.revision,
                ev.content_hash,
                ev.extractor,
                ev.extractor_version,
            ],
        )?;
        Ok(())
    }

    // trace:exempt reason=internal-detail
    pub fn get_evidence(&self, id: &str) -> Result<Option<Evidence>> {
        let row = self
            .conn
            .query_row(
                "SELECT id, type, path, symbol, start_line, start_column, end_line, revision, content_hash, extractor, extractor_version FROM evidence WHERE id = ?1",
                params![id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, Option<i64>>(4)?,
                        r.get::<_, Option<i64>>(5)?,
                        r.get::<_, Option<i64>>(6)?,
                        r.get::<_, Option<String>>(7)?,
                        r.get::<_, Option<String>>(8)?,
                        r.get::<_, Option<String>>(9)?,
                        r.get::<_, Option<String>>(10)?,
                    ))
                },
            )
            .optional()?;
        Ok(row.map(|(id, typ, path, symbol, sl, sc, el, rev, hash, ext, extv)| Evidence {
            id,
            r#type: parse_evidence_type(&typ),
            path,
            symbol,
            start_line: sl.map(|v| v as u32),
            start_column: sc.map(|v| v as u32),
            end_line: el.map(|v| v as u32),
            revision: rev,
            content_hash: hash,
            extractor: ext,
            extractor_version: extv,
        }))
    }

    // trace:exempt reason=internal-detail
    pub fn all_evidence(&self) -> Result<Vec<Evidence>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, type, path, symbol, start_line, start_column, end_line, revision, content_hash, extractor, extractor_version FROM evidence ORDER BY id")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<i64>>(4)?,
                r.get::<_, Option<i64>>(5)?,
                r.get::<_, Option<i64>>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, Option<String>>(8)?,
                r.get::<_, Option<String>>(9)?,
                r.get::<_, Option<String>>(10)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, typ, path, symbol, sl, sc, el, rev, hash, ext, extv) = row?;
            out.push(Evidence {
                id,
                r#type: parse_evidence_type(&typ),
                path,
                symbol,
                start_line: sl.map(|v| v as u32),
                start_column: sc.map(|v| v as u32),
                end_line: el.map(|v| v as u32),
                revision: rev,
                content_hash: hash,
                extractor: ext,
                extractor_version: extv,
            });
        }
        Ok(out)
    }

    // trace:exempt reason=internal-detail
    pub fn evidence_for_path(&self, path: &str) -> Result<Vec<Evidence>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, type, path, symbol, start_line, start_column, end_line, revision, content_hash, extractor, extractor_version FROM evidence WHERE path = ?1 ORDER BY id")?;
        let rows = stmt.query_map(params![path], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<i64>>(4)?,
                r.get::<_, Option<i64>>(5)?,
                r.get::<_, Option<i64>>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, Option<String>>(8)?,
                r.get::<_, Option<String>>(9)?,
                r.get::<_, Option<String>>(10)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, typ, path, symbol, sl, sc, el, rev, hash, ext, extv) = row?;
            out.push(Evidence {
                id,
                r#type: parse_evidence_type(&typ),
                path,
                symbol,
                start_line: sl.map(|v| v as u32),
                start_column: sc.map(|v| v as u32),
                end_line: el.map(|v| v as u32),
                revision: rev,
                content_hash: hash,
                extractor: ext,
                extractor_version: extv,
            });
        }
        Ok(out)
    }

    // ------------------------------------------------------------------
    // components / flows / invariants / tests
    // ------------------------------------------------------------------

    // trace:exempt reason=internal-detail
    pub fn replace_components(&self, components: &[Entity]) -> Result<()> {
        let _sp = self.nest()?;
        self.conn.execute("DELETE FROM components", [])?;
        // INSERT OR REPLACE only covers ids still present. A clustering
        // topology change (merged `root+services` splitting back into
        // `root` + `services`) must drop the vanished derived entities or
        // System IR export keeps stale component nodes.
        let keep: HashSet<&str> = components.iter().map(|c| c.id.as_str()).collect();
        let stale: Vec<String> = {
            let mut stmt = self.conn.prepare("SELECT id FROM entities WHERE kind = ?1")?;
            let rows = stmt.query_map(params![scc_core::kinds::COMPONENT], |r| {
                r.get::<_, String>(0)
            })?;
            let mut v = Vec::new();
            for r in rows {
                let id = r?;
                if !keep.contains(id.as_str()) {
                    v.push(id);
                }
            }
            v
        };
        for id in &stale {
            self.conn.execute("DELETE FROM entities WHERE id = ?1", params![id])?;
            self.conn.execute("DELETE FROM entities_fts WHERE id = ?1", params![id])?;
            self.conn
                .execute("DELETE FROM embeddings WHERE entity_id = ?1", params![id])?;
        }
        for c in components {
            self.conn.execute(
                "INSERT INTO components (id, name, kind, responsibility, implementation, evidence, attributes)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    c.id,
                    c.name,
                    c.kind,
                    serde_json::to_string(&c.attributes.get("responsibility").cloned().unwrap_or(serde_json::json!([])))?,
                    serde_json::to_string(&c.attributes.get("implementation").cloned().unwrap_or(serde_json::json!([])))?,
                    serde_json::to_string(&c.evidence)?,
                    serde_json::to_string(&c.attributes)?,
                ],
            )?;
            self.conn.execute(
                "INSERT OR REPLACE INTO entities (id, kind, name, attributes, evidence, sources) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![c.id, c.kind, c.name, serde_json::to_string(&c.attributes)?, serde_json::to_string(&c.evidence)?, "[]"],
            )?;
            self.conn
                .execute("DELETE FROM entities_fts WHERE id = ?1", params![c.id])?;
            self.conn.execute(
                "INSERT INTO entities_fts (id, kind, name, attributes) VALUES (?1, ?2, ?3, ?4)",
                params![c.id, c.kind, c.name, serde_json::to_string(&c.attributes)?],
            )?;
        }
        _sp.commit()?;
        Ok(())
    }

    // trace:exempt reason=internal-detail
    pub fn components(&self) -> Result<Vec<Entity>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, name, kind, responsibility, implementation, evidence, attributes FROM components ORDER BY name")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, name, kind, resp, implm, ev, attrs) = row?;
            let mut attributes: std::collections::BTreeMap<String, serde_json::Value> =
                serde_json::from_str(&attrs).unwrap_or_default();
            if let Ok(r) = serde_json::from_str::<Vec<serde_json::Value>>(&resp) {
                attributes.insert("responsibility".into(), serde_json::Value::Array(r));
            }
            if let Ok(r) = serde_json::from_str::<Vec<serde_json::Value>>(&implm) {
                attributes.insert("implementation".into(), serde_json::Value::Array(r));
            }
            out.push(Entity {
                id,
                kind,
                name,
                attributes,
                evidence: serde_json::from_str(&ev).unwrap_or_default(),
                origin: None,
            });
        }
        Ok(out)
    }

    // ------------------------------------------------------------------
    // canonical flow graphs (Wave 3)
    // ------------------------------------------------------------------

    // trace:exempt reason=internal-detail
    pub fn replace_flow_graphs(&self, graphs: &[scc_core::FlowGraph]) -> Result<()> {
        let _sp = self.nest()?;
        self.conn.execute("DELETE FROM flow_graphs", [])?;
        for g in graphs {
            let kind = scc_core::flow_kind_str(&g.kind);
            let trigger = g.trigger.clone().unwrap_or_default();
            self.conn.execute(
                "INSERT OR REPLACE INTO flow_graphs (id, kind, name, trigger, graph) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![g.id, kind, g.name, trigger, serde_json::to_string(g)?],
            )?;
        }
        _sp.commit()?;
        Ok(())
    }

    // trace:exempt reason=internal-detail
    pub fn flow_graphs(&self) -> Result<Vec<scc_core::FlowGraph>> {
        let mut stmt = self
            .conn
            .prepare("SELECT graph FROM flow_graphs ORDER BY id")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            let json = r?;
            if let Ok(g) = serde_json::from_str(&json) {
                out.push(g);
            }
        }
        Ok(out)
    }

    // trace:exempt reason=internal-detail
    pub fn replace_flows(&self, flows: &[Flow]) -> Result<()> {
        let _sp = self.nest()?;
        self.conn.execute("DELETE FROM flows", [])?;
        for f in flows {
            self.conn.execute(
                "INSERT INTO flows (id, kind, name, trigger, steps, attributes) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    f.id,
                    flow_kind_str(&f.kind),
                    f.name,
                    f.trigger,
                    serde_json::to_string(&f.steps)?,
                    serde_json::to_string(&f.attributes)?
                ],
            )?;
        }
        _sp.commit()?;
        Ok(())
    }

    // trace:exempt reason=internal-detail
    pub fn flows(&self) -> Result<Vec<Flow>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, kind, name, trigger, steps, attributes FROM flows ORDER BY kind, name")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, kind, name, trigger, steps, attrs) = row?;
            out.push(Flow {
                id,
                kind: parse_flow_kind(&kind),
                name,
                trigger,
                steps: serde_json::from_str(&steps).unwrap_or_default(),
                attributes: serde_json::from_str(&attrs).unwrap_or_default(),
            });
        }
        Ok(out)
    }

    // trace:exempt reason=internal-detail
    pub fn flow(&self, id: &str) -> Result<Option<Flow>> {
        let row = self
            .conn
            .query_row(
                "SELECT id, kind, name, trigger, steps, attributes FROM flows WHERE id = ?1",
                params![id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                    ))
                },
            )
            .optional()?;
        Ok(row.map(|(id, kind, name, trigger, steps, attrs)| Flow {
            id,
            kind: parse_flow_kind(&kind),
            name,
            trigger,
            steps: serde_json::from_str(&steps).unwrap_or_default(),
            attributes: serde_json::from_str(&attrs).unwrap_or_default(),
        }))
    }

    // trace:exempt reason=internal-detail
    pub fn replace_invariants(&self, invariants: &[Invariant]) -> Result<()> {
        let _sp = self.nest()?;
        self.conn.execute("DELETE FROM invariants", [])?;
        for inv in invariants {
            self.conn.execute(
                "INSERT INTO invariants (id, statement, severity, scope, enforced_by, provenance, evidence)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    inv.id,
                    inv.statement,
                    severity_str(&inv.severity),
                    serde_json::to_string(&inv.scope)?,
                    serde_json::to_string(&inv.enforced_by)?,
                    inv.provenance.map(|p| p.as_str().to_string()).unwrap_or_else(|| "DECLARED".into()),
                    serde_json::to_string(&inv.evidence)?,
                ],
            )?;
        }
        _sp.commit()?;
        Ok(())
    }

    // trace:exempt reason=internal-detail
    pub fn invariants(&self) -> Result<Vec<Invariant>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, statement, severity, scope, enforced_by, provenance, evidence FROM invariants ORDER BY id")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, statement, severity, scope, enforced_by, provenance, ev) = row?;
            out.push(Invariant {
                id,
                statement,
                severity: parse_severity(&severity),
                scope: serde_json::from_str(&scope).unwrap_or_default(),
                enforced_by: serde_json::from_str(&enforced_by).unwrap_or_default(),
                provenance: Some(parse_provenance(&provenance)),
                evidence: serde_json::from_str(&ev).unwrap_or_default(),
            });
        }
        Ok(out)
    }

    // trace:exempt reason=internal-detail
    pub fn insert_test(&self, id: &str, name: &str, file: &str, kind: &str, symbol: Option<&str>) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO tests (id, name, file, kind, symbol) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, name, file, kind, symbol],
        )?;
        Ok(())
    }

    // trace:exempt reason=internal-detail
    pub fn tests(&self) -> Result<Vec<(String, String, String, String, Option<String>)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, name, file, kind, symbol FROM tests ORDER BY file, name")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Delete evidence records no longer referenced by any entity,
    /// relationship, component, invariant, flow step, or flow-graph node/
    /// edge. Run after the derived layer (components/flows) rebuilds,
    /// because derived edges may briefly hold references during
    /// recompilation.
    // trace:exempt reason=internal-detail
    /// Delete relationships whose subject or object is a dangling id
    /// (mockingbird receipt: an import edge resolved to a file whose own
    /// write was skipped leaves a `file/...` endpoint with no entity, and
    /// `scc check-invariants` fails the whole run on it).
    ///
    /// The predicate is EXACTLY the complement of the invariant checker's
    /// `known`: an endpoint is known when the entity exists or the id lives
    /// in a namespace that is legitimate without one (external_api,
    /// component, flow, invariant, route). Keeping the two in the same
    /// shape means a swept graph can never report dangling and a reported
    /// dangling can never be swept.
    // trace:v1 id=impl.scc-store-sweep-dangling-edges work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    pub fn sweep_dangling_edges(&self) -> Result<u64> {
        let mut live: HashSet<String> = HashSet::new();
        {
            let mut stmt = self.conn.prepare("SELECT id FROM entities")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            for r in rows {
                live.insert(r?);
            }
        }
        let known = |id: &str| -> bool {
            live.contains(id)
                || id.contains("/external_api/")
                || id.contains("/component/")
                || id.contains("/flow/")
                || id.contains("/invariant/")
                || id.contains("/route/")
        };
        let mut doomed: Vec<String> = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT id, subject, object FROM relationships")?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?;
            for r in rows {
                let (id, subject, object) = r?;
                if !known(&subject) || !known(&object) {
                    doomed.push(id);
                }
            }
        }
        if doomed.is_empty() {
            return Ok(0);
        }
        let sp = self.nest()?;
        for id in &doomed {
            self.conn
                .execute("DELETE FROM relationships WHERE id = ?1", [id])?;
        }
        sp.commit()?;
        Ok(doomed.len() as u64)
    }

    pub fn sweep_orphan_evidence(&self) -> Result<u64> {
        // Set-based pass: collect every referenced evidence id ONCE (exact
        // id membership in the JSON arrays, no per-row LIKE scans), then
        // delete evidence rows whose id is not referenced anywhere.
        let mut referenced: HashSet<String> = HashSet::new();

        // Columns holding JSON arrays of evidence ids.
        for (table, column) in [
            ("entities", "evidence"),
            ("relationships", "evidence"),
            ("components", "evidence"),
            ("invariants", "evidence"),
        ] {
            let sql = format!("SELECT {column} FROM {table}");
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            for r in rows {
                if let Ok(ids) = serde_json::from_str::<Vec<String>>(&r?) {
                    referenced.extend(ids);
                }
            }
            drop(stmt);
        }

        // flows.steps: array of FlowStep objects, each with an evidence list.
        {
            let mut stmt = self.conn.prepare("SELECT steps FROM flows")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            for r in rows {
                if let Ok(steps) = serde_json::from_str::<Vec<scc_core::FlowStep>>(&r?) {
                    for step in steps {
                        referenced.extend(step.evidence);
                    }
                }
            }
            drop(stmt);
        }

        // flow_graphs.graph: nodes[].evidence and edges[].evidence arrays.
        {
            let mut stmt = self.conn.prepare("SELECT graph FROM flow_graphs")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            for r in rows {
                if let Ok(g) = serde_json::from_str::<scc_core::FlowGraph>(&r?) {
                    for node in &g.nodes {
                        referenced.extend(node.evidence.iter().cloned());
                    }
                    for edge in &g.edges {
                        referenced.extend(edge.evidence.iter().cloned());
                    }
                }
            }
            drop(stmt);
        }

        let mut stmt = self.conn.prepare("SELECT id FROM evidence")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut orphans: Vec<String> = Vec::new();
        for r in rows {
            let id = r?;
            if !referenced.contains(&id) {
                orphans.push(id);
            }
        }
        drop(stmt);

        let count = orphans.len() as u64;
        // Chunked deletes avoid one giant IN list.
        for chunk in orphans.chunks(500) {
            let placeholders = vec!["?"; chunk.len()].join(",");
            let sql = format!("DELETE FROM evidence WHERE id IN ({placeholders})");
            self.conn
                .execute(&sql, rusqlite::params_from_iter(chunk.iter()))?;
        }
        Ok(count)
    }

    // ------------------------------------------------------------------
    // context cache
    // ------------------------------------------------------------------

    /// Canonical epoch string for cache keys: composite of every model
    /// generation plus the latest snapshot revision. A previously fresh
    /// pack can never be served after any source of system truth changed.
    // trace:exempt reason=internal-detail
    pub fn cache_epoch(&self) -> Result<String> {
        let revision = self
            .latest_snapshot()?
            .map(|s| s.revision)
            .unwrap_or_else(|| "not-indexed".to_string());
        Ok(self.model_epoch()?.composite(&revision))
    }

    // trace:exempt reason=internal-detail
    pub fn cache_get(&self, key: &str, epoch: &str) -> Result<Option<String>> {
        let row = self
            .conn
            .query_row(
                "SELECT pack FROM context_cache WHERE key = ?1 AND epoch = ?2",
                params![key, epoch],
                |r| r.get(0),
            )
            .optional()?;
        Ok(row)
    }

    // trace:exempt reason=internal-detail
    pub fn cache_put(&self, key: &str, pack: &str, epoch: &str) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO context_cache (key, pack, epoch, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![key, pack, epoch, scc_core::now_rfc3339()],
        )?;
        Ok(())
    }

    // trace:exempt reason=internal-detail
    pub fn cache_clear(&self) -> Result<()> {
        self.conn.execute("DELETE FROM context_cache", [])?;
        Ok(())
    }

    // ------------------------------------------------------------------
    // intent claims / drift findings
    // ------------------------------------------------------------------

    // trace:exempt reason=internal-detail
    pub fn replace_intent_claims(&self, claims: &[(String, serde_json::Value)]) -> Result<()> {
        let _sp = self.nest()?;
        self.conn.execute("DELETE FROM intent_claims", [])?;
        for (source, claim) in claims {
            self.conn.execute(
                "INSERT INTO intent_claims (source, claim, created_at) VALUES (?1, ?2, ?3)",
                params![source, serde_json::to_string(claim)?, scc_core::now_rfc3339()],
            )?;
        }
        _sp.commit()?;
        // declared intent changed — invalidate epoch-keyed packs
        self.bump_epoch(ModelEpochKind::Intent)?;
        Ok(())
    }

    // trace:exempt reason=internal-detail
    pub fn intent_claims(&self) -> Result<Vec<(String, serde_json::Value)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT source, claim FROM intent_claims ORDER BY id")?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        for r in rows {
            let (source, claim) = r?;
            if let Ok(v) = serde_json::from_str(&claim) {
                out.push((source, v));
            }
        }
        Ok(out)
    }

    // ------------------------------------------------------------------
    // runtime edges
    // ------------------------------------------------------------------

    // trace:exempt reason=internal-detail
    pub fn runtime_edge_rows(&self) -> Result<Vec<RuntimeEdgeRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT source, target, count, latency_ms, errors, last_observed
             FROM runtime_edges ORDER BY source, target",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(RuntimeEdgeRow {
                source: r.get(0)?,
                target: r.get(1)?,
                count: r.get::<_, i64>(2)? as u64,
                latency_ms: r.get(3)?,
                errors: r.get::<_, i64>(4)? as u64,
                last_observed: r.get(5)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    // ------------------------------------------------------------------
    // trace signatures (Wave 6)
    // ------------------------------------------------------------------

    /// Record one occurrence of an observed trace-path signature. `count`
    /// increments by one (one trace occurrence), `latency_ms` is merged as a
    /// count-weighted running average, `errors` is additive. Does NOT bump
    /// any model-epoch generation: ingestion callers bump the Runtime
    /// generation once per payload.
    // trace:exempt reason=internal-detail
    pub fn upsert_trace_signature(&self, signature: &str, latency_ms: f64, errors: u64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO trace_signatures (signature, count, latency_ms, errors, last_observed)
             VALUES (?1, 1, ?2, ?3, ?4)
             ON CONFLICT(signature) DO UPDATE SET
               count = trace_signatures.count + 1,
               latency_ms = (trace_signatures.latency_ms * trace_signatures.count + excluded.latency_ms)
                            / (trace_signatures.count + 1),
               errors = trace_signatures.errors + excluded.errors,
               last_observed = excluded.last_observed",
            params![signature, latency_ms, errors as i64, scc_core::now_rfc3339()],
        )?;
        Ok(())
    }

    /// All observed trace signatures, ordered by (count DESC, signature).
    // trace:exempt reason=internal-detail
    pub fn trace_signatures(&self) -> Result<Vec<(String, u64, f64, u64, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT signature, count, latency_ms, errors, last_observed
             FROM trace_signatures ORDER BY count DESC, signature",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)? as u64,
                r.get::<_, f64>(2)?,
                r.get::<_, i64>(3)? as u64,
                r.get::<_, String>(4)?,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    // ------------------------------------------------------------------
    // embeddings
    // ------------------------------------------------------------------

    // trace:exempt reason=internal-detail
    pub fn put_embedding(&self, entity_id: &str, vector: &[f32], model: &str) -> Result<()> {
        let bytes: Vec<u8> = vector
            .iter()
            .flat_map(|f| f.to_le_bytes())
            .collect();
        self.conn.execute(
            "INSERT OR REPLACE INTO embeddings (entity_id, vector, model, updated_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![entity_id, bytes, model, scc_core::now_rfc3339()],
        )?;
        Ok(())
    }

    // trace:exempt reason=internal-detail
    pub fn get_embedding(&self, entity_id: &str) -> Result<Option<(Vec<f32>, String)>> {
        let row = self
            .conn
            .query_row(
                "SELECT vector, model FROM embeddings WHERE entity_id = ?1",
                params![entity_id],
                |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?;
        Ok(row.map(|(bytes, model)| {
            let v = bytes
                .as_chunks::<4>().0.iter()
                .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect();
            (v, model)
        }))
    }

    // trace:exempt reason=internal-detail
    pub fn embedding_count(&self) -> Result<u64> {
        Ok(self
            .conn
            .query_row("SELECT COUNT(*) FROM embeddings", [], |r| r.get(0))?)
    }

    // trace:exempt reason=internal-detail
    pub fn add_drift_finding(&self, kind: &str, severity: &str, message: &str) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO drift_findings (kind, severity, message, created_at, resolved) VALUES (?1, ?2, ?3, ?4, 0)",
            params![kind, severity, message, scc_core::now_rfc3339()],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    // trace:exempt reason=internal-detail
    pub fn drift_findings(&self, unresolved_only: bool) -> Result<Vec<(i64, String, String, String, String)>> {
        let sql = if unresolved_only {
            "SELECT id, kind, severity, message, created_at FROM drift_findings WHERE resolved = 0 ORDER BY id"
        } else {
            "SELECT id, kind, severity, message, created_at FROM drift_findings ORDER BY id"
        };
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    // trace:exempt reason=internal-detail
    pub fn clear_drift_findings(&self) -> Result<()> {
        self.conn.execute("DELETE FROM drift_findings", [])?;
        Ok(())
    }

    // ------------------------------------------------------------------
    // search (FTS5)
    // ------------------------------------------------------------------

    /// Lexical search over entities (components, routes, data, stores...).
    // trace:exempt reason=internal-detail
    pub fn search_entities(&self, query: &str, limit: usize) -> Result<Vec<Entity>> {
        let Some(q) = fts_query(query) else { return Ok(Vec::new()) };
        let mut stmt = self.conn.prepare(
            "SELECT e.id, e.kind, e.name, e.attributes, e.evidence, e.origin
             FROM entities_fts f JOIN entities e ON e.id = f.id
             WHERE entities_fts MATCH ?1 ORDER BY bm25(entities_fts) LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![q, limit as i64], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            let (id, kind, name, attributes, evidence, origin) = r?;
            out.push(Entity {
                id,
                kind,
                name,
                attributes: serde_json::from_str(&attributes).unwrap_or_default(),
                evidence: serde_json::from_str(&evidence).unwrap_or_default(),
                origin: parse_origin(&origin),
            });
        }
        Ok(out)
    }

    /// Lexical search over symbols.
    // trace:exempt reason=internal-detail
    pub fn search_symbols(&self, query: &str, limit: usize) -> Result<Vec<(String, String, String, String, u32)>> {
        let Some(q) = fts_query(query) else { return Ok(Vec::new()) };
        let mut stmt = self.conn.prepare(
            "SELECT f.name, f.signature, f.symbol_kind, f.file,
                    COALESCE((SELECT s.start_line FROM symbols s
                              WHERE s.file = f.file AND s.name = f.name LIMIT 1), 0)
             FROM symbols_fts f
             WHERE symbols_fts MATCH ?1 ORDER BY bm25(symbols_fts) LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![q, limit as i64], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)? as u32,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Substring fallback over entity names AND attributes (docstrings,
    /// signatures, responsibilities) — case-insensitive. Used when FTS prefix
    /// matching misses morphological variants or multi-term AND queries drop
    /// otherwise-strong matches.
    // trace:exempt reason=internal-detail
    pub fn search_entities_like(&self, term: &str, limit: usize) -> Result<Vec<Entity>> {
        let pat = format!("%{}%", term.to_ascii_lowercase());
        let mut stmt = self.conn.prepare(
            "SELECT id, kind, name, attributes, evidence, origin FROM entities
             WHERE lower(name) LIKE ?1 OR lower(attributes) LIKE ?1
             ORDER BY CASE WHEN lower(name) LIKE ?1 THEN 0 ELSE 1 END, length(name)
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![pat, limit as i64], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            let (id, kind, name, attributes, evidence, origin) = r?;
            out.push(Entity {
                id,
                kind,
                name,
                attributes: serde_json::from_str(&attributes).unwrap_or_default(),
                evidence: serde_json::from_str(&evidence).unwrap_or_default(),
                origin: parse_origin(&origin),
            });
        }
        Ok(out)
    }

    /// Kind-scoped substring start-set for traversal (§16): entities of
    /// `kind` whose name matches `term` (empty term = all of the kind,
    /// capped by `limit`). LIKE keeps this dependency-free (no FTS).
    // trace:v1 id=impl.scc-store-entities-like-kind work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    pub fn search_entities_like_kind(&self, kind: &str, term: &str, limit: usize) -> Result<Vec<Entity>> {
        let pat = format!("%{}%", term.to_ascii_lowercase());
        let mut stmt = self.conn.prepare(
            "SELECT id, kind, name, attributes, evidence, origin FROM entities
             WHERE kind = ?1 AND lower(name) LIKE ?2
             ORDER BY length(name) LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![kind, pat, limit as i64], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            let (id, kind, name, attributes, evidence, origin) = r?;
            out.push(Entity {
                id,
                kind,
                name,
                attributes: serde_json::from_str(&attributes).unwrap_or_default(),
                evidence: serde_json::from_str(&evidence).unwrap_or_default(),
                origin: parse_origin(&origin),
            });
        }
        Ok(out)
    }

    /// Substring fallback over symbols (name, signature, docstring).
    // trace:exempt reason=internal-detail
    pub fn search_symbols_like(&self, term: &str, limit: usize) -> Result<Vec<(String, String, String, String, u32)>> {
        let pat = format!("%{}%", term.to_ascii_lowercase());
        let mut stmt = self.conn.prepare(
            "SELECT name, signature, symbol_kind, file, start_line FROM symbols
             WHERE lower(name) LIKE ?1 OR lower(signature) LIKE ?1 OR lower(docstring) LIKE ?1
             ORDER BY CASE WHEN lower(name) LIKE ?1 THEN 0 ELSE 1 END, length(name)
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![pat, limit as i64], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)? as u32,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    // ------------------------------------------------------------------
    // stats
    // ------------------------------------------------------------------

    // trace:exempt reason=internal-detail
    pub fn stats(&self) -> Result<HashMap<String, u64>> {
        let mut m = HashMap::new();
        for (name, sql) in [
            ("files", "SELECT COUNT(*) FROM files"),
            ("symbols", "SELECT COUNT(*) FROM symbols"),
            ("entities", "SELECT COUNT(*) FROM entities"),
            ("relationships", "SELECT COUNT(*) FROM relationships"),
            ("evidence", "SELECT COUNT(*) FROM evidence"),
            ("components", "SELECT COUNT(*) FROM components"),
            ("flows", "SELECT COUNT(*) FROM flows"),
            ("invariants", "SELECT COUNT(*) FROM invariants"),
            ("tests", "SELECT COUNT(*) FROM tests"),
        ] {
            let n: i64 = self.conn.query_row(sql, [], |r| r.get(0))?;
            m.insert(name.to_string(), n as u64);
        }
        Ok(m)
    }
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

// trace:exempt reason=internal-detail
fn apply_migrations(conn: &Connection) -> Result<()> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    let current = SCHEMA_VERSION as i64;
    if version > current {
        return Err(StoreError::Sqlite(rusqlite::Error::InvalidParameterName(
            format!(
                "database schema v{version} is newer than supported v{SCHEMA_VERSION}"
            )
            .into_boxed_str()
            .to_string(),
        )));
    }
    // Apply every migration after the current version, in order, in one
    // transaction so a crash or failure never leaves a half-migrated schema.
    if version < current {
        let tx = conn.unchecked_transaction()?;
        for (i, m) in MIGRATIONS.iter().enumerate() {
            let target = (i + 1) as i64;
            if version < target {
                tx.execute_batch(m)?;
                if target == 12 {
                    ensure_origin_columns(&tx)?;
                }
                if target == 13 {
                    ensure_evidence_columns(&tx)?;
                }
            }
        }
        tx.pragma_update(None, "user_version", current)?;
        tx.commit()?;
    }
    Ok(())
}

// trace:exempt reason=internal-detail
fn sqlite_quote_ident(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

// trace:exempt reason=internal-detail
fn ensure_evidence_columns(conn: &Connection) -> Result<()> {
    let has_start_column = {
        let mut stmt = conn.prepare("PRAGMA table_info(evidence)")?;
        let mut rows = stmt.query([])?;
        let mut found = false;
        while let Some(row) = rows.next()? {
            let name: String = row.get(1)?;
            if name == "start_column" {
                found = true;
                break;
            }
        }
        found
    };
    if !has_start_column {
        conn.execute_batch(
            "ALTER TABLE evidence ADD COLUMN start_column INTEGER",
        )?;
    }
    Ok(())
}

// trace:exempt reason=internal-detail
fn ensure_origin_columns(conn: &Connection) -> Result<()> {
    for table in ["entities", "relationships"] {
        let has_origin = {
            let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
            let mut rows = stmt.query([])?;
            let mut found = false;
            while let Some(row) = rows.next()? {
                let name: String = row.get(1)?;
                if name == "origin" {
                    found = true;
                    break;
                }
            }
            found
        };
        if !has_origin {
            conn.execute_batch(&format!(
                "ALTER TABLE {table} ADD COLUMN origin TEXT NOT NULL DEFAULT ''"
            ))?;
        }
    }
    Ok(())
}

// trace:exempt reason=internal-detail
pub fn parse_origin(s: &str) -> Option<serde_json::Value> {
    if s.is_empty() {
        None
    } else {
        serde_json::from_str(s).ok()
    }
}

// trace:exempt reason=internal-detail
pub fn parse_provenance(s: &str) -> Provenance {
    match s {
        "EXTRACTED" => Provenance::Extracted,
        "RESOLVED" => Provenance::Resolved,
        "OBSERVED" => Provenance::Observed,
        "DECLARED" => Provenance::Declared,
        "INFERRED" => Provenance::Inferred,
        "STALE" => Provenance::Stale,
        _ => Provenance::Inferred,
    }
}

// trace:exempt reason=internal-detail
pub fn evidence_type_str(t: &scc_core::EvidenceType) -> &'static str {
    match t {
        scc_core::EvidenceType::Source => "source",
        scc_core::EvidenceType::Config => "config",
        scc_core::EvidenceType::Runtime => "runtime",
        scc_core::EvidenceType::Test => "test",
        scc_core::EvidenceType::Intent => "intent",
        scc_core::EvidenceType::History => "history",
    }
}

// trace:exempt reason=internal-detail
pub fn parse_evidence_type(s: &str) -> scc_core::EvidenceType {
    match s {
        "source" => scc_core::EvidenceType::Source,
        "config" => scc_core::EvidenceType::Config,
        "runtime" => scc_core::EvidenceType::Runtime,
        "test" => scc_core::EvidenceType::Test,
        "intent" => scc_core::EvidenceType::Intent,
        "history" => scc_core::EvidenceType::History,
        _ => scc_core::EvidenceType::Source,
    }
}

// trace:exempt reason=internal-detail
pub fn flow_kind_str(k: &scc_core::FlowKind) -> &'static str {
    match k {
        scc_core::FlowKind::Architecture => "architecture",
        scc_core::FlowKind::Workflow => "workflow",
        scc_core::FlowKind::Sequence => "sequence",
        scc_core::FlowKind::Dataflow => "dataflow",
        scc_core::FlowKind::Lifecycle => "lifecycle",
    }
}

// trace:exempt reason=internal-detail
pub fn parse_flow_kind(s: &str) -> scc_core::FlowKind {
    match s {
        "architecture" => scc_core::FlowKind::Architecture,
        "workflow" => scc_core::FlowKind::Workflow,
        "sequence" => scc_core::FlowKind::Sequence,
        "dataflow" => scc_core::FlowKind::Dataflow,
        "lifecycle" => scc_core::FlowKind::Lifecycle,
        _ => scc_core::FlowKind::Sequence,
    }
}

// trace:exempt reason=internal-detail
pub fn severity_str(s: &Severity) -> &'static str {
    match s {
        Severity::Info => "info",
        Severity::Low => "low",
        Severity::Medium => "medium",
        Severity::High => "high",
        Severity::Critical => "critical",
    }
}

// trace:exempt reason=internal-detail
pub fn parse_severity(s: &str) -> Severity {
    match s {
        "info" => Severity::Info,
        "low" => Severity::Low,
        "medium" => Severity::Medium,
        "high" => Severity::High,
        "critical" => Severity::Critical,
        _ => Severity::Medium,
    }
}

/// Build a safe FTS5 MATCH expression from free-form text: quoted terms with
/// prefix matching on the last term. `None` when the text has no terms, so
/// callers never reach MATCH with an empty/punctuation expression.
// trace:exempt reason=internal-detail
fn fts_query(text: &str) -> Option<String> {
    let tokens: Vec<String> = text
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-' && c != '.')
        .filter(|t| !t.is_empty())
        .map(|t| {
            let t = t.trim_matches('"');
            format!("\"{t}\"*")
        })
        .collect();
    if tokens.is_empty() {
        return None;
    }
    Some(tokens.join(" "))
}

/// JSON-encode a string exactly as it appears as an element of a
/// `serde_json::to_string` array (quoted, with JSON escapes). Test membership
/// with case-sensitive `instr()` so path case, `%`, `_`, quotes, and
/// backslashes all match literally.
// trace:exempt reason=internal-detail
fn json_string_literal(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| format!("\"{value}\""))
}

/// Drop removed evidence ids from a JSON array string; `None` when the
/// stored value is not a JSON string array.
// trace:exempt reason=internal-detail
fn strip_evidence_ids(evidence_json: &str, removed: &HashSet<&str>) -> Option<Vec<String>> {
    serde_json::from_str::<Vec<String>>(evidence_json)
        .ok()
        .map(|ids| {
            ids.into_iter()
                .filter(|id| !removed.contains(id.as_str()))
                .collect()
        })
}

#[cfg(test)]
// trace:exempt reason=internal-detail
mod tests {
    use super::*;
    use tempfile::TempDir;

    // trace:exempt reason=internal-detail
    pub(crate) fn tmp_store() -> (Store, TempDir) {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let store = Store::open(&dir.path().join("scc.db"), &root).unwrap();
        (store, dir)
    }

    #[test]
    // trace:v1 id=test.scc.store.recovering-open-quarantines-malformed verifies=REQ-SI-503JSBGP exercises=impl.scc.store.open-recovering
    fn recovering_open_quarantines_malformed_db() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let db = dir.path().join("scc.db");
        // garbage with a valid SQLite header prefix still fails lazily:
        // write a valid header followed by garbage pages.
        let mut bytes = b"SQLite format 3\0".to_vec();
        bytes.resize(4096, 0xFF);
        std::fs::write(&db, &bytes).unwrap();
        let (store, quarantined) = Store::open_recovering(&db, &root).unwrap();
        let q = quarantined.expect("corrupt db must be quarantined");
        assert!(q.is_file(), "quarantine evidence preserved");
        // fresh store is fully usable
        let v: i64 = store
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert!(v >= 0);
        // non-corrupt opens never quarantine
        let (_, q2) = Store::open_recovering(&db, &root).unwrap();
        assert!(q2.is_none(), "healthy db must not quarantine");
    }

    #[test]
    // trace:v1 id=test.scc.store.persistent-identity-survives-move verifies=REQ-SI-503JSBGP exercises=impl.scc.store.stable-identity
    fn persistent_identity_survives_checkout_move() {
        let dir = TempDir::new().unwrap();
        let root_a = dir.path().join("aaa");
        std::fs::create_dir_all(&root_a).unwrap();
        let db = dir.path().join("scc.db");
        let s1 = Store::open(&db, &root_a).unwrap();
        assert_eq!(s1.repo_id, "aaa");
        // move the checkout: same database, new directory name
        let root_b = dir.path().join("bbb");
        std::fs::create_dir_all(&root_b).unwrap();
        let s2 = Store::open(&db, &root_b).unwrap();
        assert_eq!(s2.repo_id, "aaa", "move must not fork identity");
        assert_eq!(
            s2.meta_get("repo_id_source").unwrap().as_deref(),
            Some("persistent")
        );
        // provenance path follows the checkout
        let row: String = s2.conn.query_row(
            "SELECT root FROM repositories WHERE id = 'aaa'",
            [],
            |r| r.get(0),
        ).unwrap();
        assert!(row.ends_with("bbb"), "{row}");
    }

    #[test]
    // trace:v1 id=test.scc.store.explicit-and-remote-adopt verifies=REQ-SI-503JSBGP exercises=impl.scc.store.adopt-stable-identity
    fn explicit_and_remote_identity_adopt_on_fresh_db() {
        let (mut s, _d) = tmp_store();
        assert_eq!(s.repo_id, "repo");
        assert!(s.adopt_stable_identity(Some("MyRepo"), None).unwrap());
        assert_eq!(s.repo_id, "myrepo");
        assert!(!s.adopt_stable_identity(Some("MyRepo"), None).unwrap());
        let (mut t, _e) = tmp_store();
        assert!(t.adopt_stable_identity(None, Some("git@github.com:acme/billing.git")).unwrap());
        assert_eq!(t.repo_id, "github.com/acme/billing");
        // explicit operator id is never overwritten by a later remote
        assert_eq!(t.meta_get("repo_id_source").unwrap().as_deref(), Some("remote"));
        // entities freeze identity: adoption refuses once ids are load-bearing
        t.insert_entity(&Entity::new("x", "symbol", "f"), &["a.py".into()]).unwrap();
        assert!(!t.adopt_stable_identity(Some("other"), None).unwrap());
        assert_eq!(t.repo_id, "github.com/acme/billing");
    }

    #[test]
    // trace:v1 id=test.scc.store.migrate-legacy-repo-id work=WORK-SI-MMMJA4G6 verifies=REQ-SI-503JSBGP exercises=impl.scc.store.migrate-legacy-repo-id
    fn security_migrate_legacy_repo_id_rewrites_store() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let db = dir.path().join("scc.db");
        let old = "ss-github.com/org/repo";
        let url = "https://u:p@ss@github.com/org/repo.git";
        {
            let s = Store::open(&db, &root).unwrap();
            s.conn
                .execute(
                    "UPDATE repositories SET id = ?1 WHERE id = ?2",
                    rusqlite::params![old, s.repo_id],
                )
                .unwrap();
            s.meta_set("remote_url", url).unwrap();
            let old_file = format!("repo://{old}/file/app.py");
            let mut e = Entity::new(
                old_file.clone(),
                scc_core::kinds::FILE,
                "app.py",
            );
            e.attr("link", format!("repo://{old}/symbol/app.py/f"));
            s.insert_entity(&e, &["app.py".into()]).unwrap();
            s.insert_relationship(
                &Relationship::new(
                    "rel:legacy",
                    old_file,
                    scc_core::predicates::CONTAINS,
                    format!("repo://{old}/symbol/app.py/f"),
                    Provenance::Extracted,
                ),
                "app.py",
            )
            .unwrap();
            s.meta_set(
                "workspace:app",
                &format!("{{\"member\":\"repo://{old}/package/app\"}}"),
            )
            .unwrap();
        }
        let s = Store::open(&db, &root).unwrap();
        let new = "github.com/org/repo";
        assert_eq!(s.repo_id, new);
        let new_file = format!("repo://{new}/file/app.py");
        assert!(s.get_entity(&new_file).unwrap().is_some());
        assert!(s.get_entity(&format!("repo://{old}/file/app.py")).unwrap().is_none());
        let (subj, obj): (String, String) = s
            .conn
            .query_row(
                "SELECT subject, object FROM relationships WHERE id = 'rel:legacy'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(subj, new_file);
        assert_eq!(obj, format!("repo://{new}/symbol/app.py/f"));
        let workspace = s.meta_get("workspace:app").unwrap().unwrap();
        assert!(workspace.contains(&format!("repo://{new}/package/app")));
        assert!(!workspace.contains(old));
        let remote = s.meta_get("remote_url").unwrap().unwrap();
        assert_eq!(remote, "https://github.com/org/repo.git");
        assert!(!remote.contains("p@ss"));
        assert!(s
            .search_entities("app", 10)
            .unwrap()
            .iter()
            .any(|e| e.id == new_file));
        let repo_row: String = s
            .conn
            .query_row("SELECT id FROM repositories", [], |r| r.get(0))
            .unwrap();
        assert_eq!(repo_row, new);
        let old_rows: i64 = s
            .conn
            .query_row(
                "SELECT
                   (SELECT COUNT(*) FROM entities
                    WHERE id LIKE ?1 OR attributes LIKE ?1 OR sources LIKE ?1)
                 + (SELECT COUNT(*) FROM relationships
                    WHERE subject LIKE ?1 OR object LIKE ?1)
                 + (SELECT COUNT(*) FROM repositories WHERE id LIKE ?1)
                 + (SELECT COUNT(*) FROM meta WHERE value LIKE ?1)",
                rusqlite::params![format!("%{old}%")],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(old_rows, 0, "legacy repo id remains in store");
    }


    #[test]
    // trace:exempt reason=internal-detail
    fn migrations_apply_and_reopen() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let db = dir.path().join("scc.db");
        {
            let s = Store::open(&db, &root).unwrap();
            s.insert_entity(&Entity::new(scc_core::component_id("t", "a"), "component", "A"), &["x.py".into()]).unwrap();
        }
        // reopen
        let s = Store::open(&db, &root).unwrap();
        assert!(s.get_entity(&scc_core::component_id("t", "a")).unwrap().is_some());
    }

    #[test]
    // trace:v1 id=test.scc.store.refuse-corrupt verifies=REQ-implement-phase-12-of-scc-x-ripwire-lessons-java-unprefixed-field-as,REQ-implement-fix-pr-review-comments-without-collapsing-scc-type-script-no exercises=impl.scc.store.refuse-corrupt
    fn truncated_or_garbage_db_refuses_to_open() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let db = dir.path().join("scc.db");

        std::fs::write(&db, b"not a sqlite database at all").unwrap();
        let err = match Store::open(&db, &root) {
            Err(e) => e,
            Ok(_) => panic!("garbage db must not open"),
        };
        assert!(
            matches!(err, StoreError::Corrupt(_)),
            "garbage must be Corrupt, got {err}"
        );
        assert!(
            err.to_string().contains("corrupt") || err.to_string().contains("not a SQLite"),
            "{err}"
        );

        {
            let s = Store::open(&dir.path().join("fresh.db"), &root).unwrap();
            s.meta_set("k", "v").unwrap();
        }
        let good = std::fs::read(dir.path().join("fresh.db")).unwrap();
        assert!(good.len() > 32, "expected a real sqlite file");
        std::fs::write(&db, &good[..32]).unwrap();
        let err = match Store::open(&db, &root) {
            Err(e) => e,
            Ok(_) => panic!("truncated sqlite must not open"),
        };
        assert!(
            matches!(err, StoreError::Corrupt(_)),
            "truncated sqlite must be Corrupt, got {err}"
        );

        let empty = dir.path().join("empty.db");
        std::fs::write(&empty, b"").unwrap();
        Store::open(&empty, &root).expect("empty file is a fresh index");
    }

    #[test]
    // trace:exempt reason=internal-detail
    fn model_epoch_bumps_and_composites() {
        let (s, _d) = tmp_store();
        assert_eq!(s.model_epoch().unwrap(), ModelEpoch::zero());
        let e0 = s.cache_epoch().unwrap();

        // snapshot completion bumps the source generation
        let id = s.begin_snapshot("abc", None).unwrap();
        s.finish_snapshot(id, 3).unwrap();
        let e1 = s.model_epoch().unwrap();
        assert_eq!(e1.source, 1);
        assert_ne!(s.cache_epoch().unwrap(), e0);

        // semantic promotion is an independent generation
        s.bump_epoch(ModelEpochKind::Semantic).unwrap();
        let e2 = s.model_epoch().unwrap();
        assert_eq!(e2.semantic, 1);
        assert_eq!(e2.source, 1);

        // composite differs per generation combination and includes the
        // snapshot revision
        let c1 = e1.composite("abc");
        let c2 = e2.composite("abc");
        assert_ne!(c1, c2);
        assert_ne!(c1, e1.composite("def"));
        // same state -> same composite (deterministic)
        assert_eq!(c1, e1.composite("abc"));
    }

    #[test]
    // trace:exempt reason=internal-detail
    fn cache_is_keyed_on_epoch() {
        let (s, _d) = tmp_store();
        let e0 = s.cache_epoch().unwrap();
        s.cache_put("task:1", "pack-A", &e0).unwrap();
        assert_eq!(s.cache_get("task:1", &e0).unwrap().as_deref(), Some("pack-A"));

        // any truth change invalidates the old epoch key
        s.bump_epoch(ModelEpochKind::Runtime).unwrap();
        let e1 = s.cache_epoch().unwrap();
        assert_ne!(e0, e1);
        assert_eq!(s.cache_get("task:1", &e1).unwrap(), None);
        // old packs remain addressable only by their own epoch
        assert_eq!(s.cache_get("task:1", &e0).unwrap().as_deref(), Some("pack-A"));
    }

    #[test]
    // trace:exempt reason=internal-detail
    fn intent_replacement_bumps_intent_epoch() {
        let (s, _d) = tmp_store();
        let before = s.model_epoch().unwrap().intent;
        s.replace_intent_claims(&[("component".into(), serde_json::json!({"name": "a"}))])
            .unwrap();
        let after = s.model_epoch().unwrap();
        assert_eq!(after.intent, before + 1);
    }

    #[test]
    // trace:exempt reason=internal-detail
    fn trace_signature_upsert_roundtrip_and_epoch_neutral() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let db = dir.path().join("scc.db");
        {
            let s = Store::open(&db, &root).unwrap();
            assert!(s.trace_signatures().unwrap().is_empty());

            // upserts must not bump any model-epoch generation (the
            // ingestion layer bumps the Runtime generation once per payload)
            let epoch_before = s.model_epoch().unwrap();
            s.upsert_trace_signature("root -> api -> db", 4.5, 1).unwrap();
            s.upsert_trace_signature("root -> api -> db", 5.5, 0).unwrap();
            s.upsert_trace_signature("root -> web -> api", 2.0, 0).unwrap();
            assert_eq!(s.model_epoch().unwrap(), epoch_before);

            let sigs = s.trace_signatures().unwrap();
            assert_eq!(sigs.len(), 2);
            // count increments, latency is a count-weighted running average
            // ((4.5 + 5.5) / 2), errors are additive
            assert_eq!(sigs[0].0, "root -> api -> db");
            assert_eq!(sigs[0].1, 2);
            assert!((sigs[0].2 - 5.0).abs() < 1e-9);
            assert_eq!(sigs[0].3, 1);
            assert!(!sigs[0].4.is_empty());
            // ordering: (count DESC, signature)
            assert_eq!(sigs[1].0, "root -> web -> api");
            assert_eq!(sigs[1].1, 1);
        }
        // schema v6 + rows survive reopen
        let s = Store::open(&db, &root).unwrap();
        let sigs = s.trace_signatures().unwrap();
        assert_eq!(sigs.len(), 2);
        assert_eq!(sigs[0].0, "root -> api -> db");
        assert_eq!(sigs[0].1, 2);
    }

    #[test]
    // trace:exempt reason=internal-detail
    fn entity_roundtrip_and_fts() {
        let (s, _d) = tmp_store();
        let mut e = Entity::new(scc_core::component_id("r", "transcript"), "component", "transcript-normalizer");
        e.attr("responsibility", serde_json::json!(["normalize transcripts"]));
        s.insert_entity(&e, &["src/normalize.py".into()]).unwrap();
        let tid = scc_core::component_id("r", "transcript");
        let got = s.get_entity(&tid).unwrap().unwrap();
        assert_eq!(got.name, "transcript-normalizer");
        let hits = s.search_entities("normalize", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, tid);
    }

    #[test]
    // trace:exempt reason=internal-detail
    fn relationship_roundtrip() {
        let (s, _d) = tmp_store();
        let rel = Relationship::new(
            "rel:1",
            "repo://r/component/a",
            "calls",
            "repo://r/component/b",
            Provenance::Resolved,
        )
        .with_evidence(vec!["evidence:1".into()]);
        s.insert_relationship(&rel, "src/a.py").unwrap();
        let got = s.relationships_for("repo://r/component/a").unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].predicate, "calls");
        assert_eq!(got[0].provenance, Provenance::Resolved);
    }

    #[test]
    // trace:exempt reason=internal-detail
    fn sweep_orphan_evidence_removes_only_unreferenced() {
        let (s, _d) = tmp_store();
        // three evidence rows: two referenced (entity, relationship), one not
        s.insert_evidence(&Evidence::source("evidence:ent", "src/a.py")).unwrap();
        s.insert_evidence(&Evidence::source("evidence:rel", "src/b.py")).unwrap();
        s.insert_evidence(&Evidence::source("evidence:orphan", "src/c.py")).unwrap();
        let keep = scc_core::component_id("r", "keep");
        let mut e = Entity::new(keep.clone(), "component", "keep");
        e.evidence = vec!["evidence:ent".into()];
        s.insert_entity(&e, &["src/a.py".into()]).unwrap();
        let other = scc_core::component_id("r", "other");
        let rel = Relationship::new(
            "rel:1",
            keep.clone(),
            "calls",
            other,
            Provenance::Resolved,
        )
        .with_evidence(vec!["evidence:rel".into()]);
        s.insert_relationship(&rel, "src/b.py").unwrap();

        // sweep: the unreferenced row goes, the referenced rows stay
        assert_eq!(s.sweep_orphan_evidence().unwrap(), 1);
        assert!(s.get_evidence("evidence:ent").unwrap().is_some());
        assert!(s.get_evidence("evidence:rel").unwrap().is_some());
        assert!(s.get_evidence("evidence:orphan").unwrap().is_none());

        // drop the entity's reference, sweep again: now it becomes an orphan
        let e2 = Entity::new(keep, "component", "keep");
        s.insert_entity(&e2, &["src/a.py".into()]).unwrap();
        assert_eq!(s.sweep_orphan_evidence().unwrap(), 1);
        assert!(s.get_evidence("evidence:ent").unwrap().is_none());
        assert!(s.get_evidence("evidence:rel").unwrap().is_some());
    }

    #[test]
    // trace:v1 id=test.scc-store-sweep-dangling-edges verifies=REQ-SI-503JSBGP exercises=impl.scc-store-sweep-dangling-edges
    fn sweep_dangling_edges_removes_only_endpointless_edges() {
        // mockingbird receipt: an import resolved to a file whose write was
        // skipped leaves a `file/...` object with no entity, failing
        // check-invariants forever. The sweep drops exactly those edges and
        // keeps edges into namespaces that are legitimate without entities.
        let (s, _d) = tmp_store();
        // Realistic fixture: the indexer writes the file entity with the
        // symbol (absent here, the sweep would also (correctly) drop the
        // file→symbol CONTAINS edge and prove nothing about imports).
        let file_id = scc_core::entity_id("r", scc_core::kinds::FILE, "a.py");
        s.insert_entity(
            &Entity::new(file_id.clone(), scc_core::kinds::FILE, "a.py"),
            &["a.py".into()],
        )
        .unwrap();
        s.insert_symbol("a.py", "caller", "function", None, 1, 3, true, None)
            .unwrap();
        let caller = scc_core::symbol_id("r", "a.py", "caller");
        // insert_symbol writes the table + FTS only; the entity is the
        // indexer's job. Create it so only the import target is dangling.
        s.insert_entity(
            &Entity::new(caller.clone(), scc_core::kinds::SYMBOL, "caller"),
            &["a.py".into()],
        )
        .unwrap();
        let phantom = scc_core::entity_id("r", scc_core::kinds::FILE, "mockingbird/acquisition/ingest_dsp.py");
        let external = "repo://r/external_api/argparse";
        let dangling = Relationship::new(
            "rel:dangling",
            caller.clone(),
            scc_core::predicates::IMPORTS,
            phantom,
            Provenance::Extracted,
        );
        s.insert_relationship(&dangling, "a.py").unwrap();
        let kept = Relationship::new(
            "rel:external",
            caller,
            scc_core::predicates::IMPORTS,
            external,
            Provenance::Extracted,
        );
        s.insert_relationship(&kept, "a.py").unwrap();
        assert_eq!(s.sweep_dangling_edges().unwrap(), 1);
        let ids: Vec<String> = s
            .all_relationships()
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert!(
            !ids.contains(&"rel:dangling".to_string()),
            "endpointless edge must be swept"
        );
        assert!(
            ids.contains(&"rel:external".to_string()),
            "external_api edges have no entity by design and must survive"
        );
    }

    #[test]
    // trace:v1 id=test.scc-store-replace-components-colliding-names verifies=REQ-SI-503JSBGP exercises=impl.crates-scc-core-src-lib.component-id
    fn replace_components_accepts_sanitize_colliding_names() {
        // #19 end-to-end: the two raw names that collapsed to one legacy id
        // must coexist in the components table under injective ids.
        let (s, _d) = tmp_store();
        let mk = |raw: &str| {
            let id = scc_core::component_id("r", raw);
            scc_core::Entity::new(id, scc_core::kinds::COMPONENT, raw)
        };
        let comps = vec![mk("foo_bar"), mk("foo-bar")];
        s.replace_components(&comps).unwrap();
        let stored = s.components().unwrap();
        assert_eq!(stored.len(), 2, "both components survive: {stored:?}");
        let names: Vec<&str> = stored.iter().map(|c| c.name.as_str()).collect();
        assert!(names.contains(&"foo_bar") && names.contains(&"foo-bar"));
    }

    #[test]
    // trace:exempt reason=internal-detail
    fn sweep_orphan_evidence_keeps_flow_and_component_references() {
        let (s, _d) = tmp_store();
        // derived-layer references (flow step + component) must protect
        // evidence even though entities/relationships no longer mention it
        s.insert_evidence(&Evidence::source("evidence:flow", "src/a.py")).unwrap();
        s.insert_evidence(&Evidence::source("evidence:comp", "src/b.py")).unwrap();
        s.insert_evidence(&Evidence::source("evidence:gone", "src/c.py")).unwrap();

        // component referencing evidence:comp
        let keep = scc_core::component_id("r", "keep");
        let mut comp = Entity::new(keep.clone(), "component", "keep");
        comp.evidence = vec!["evidence:comp".into()];
        s.replace_components(&[comp]).unwrap();

        // flow step referencing evidence:flow
        let flow = scc_core::Flow {
            id: "flow:1".into(),
            kind: scc_core::FlowKind::Workflow,
            name: "wf".into(),
            trigger: None,
            steps: vec![scc_core::FlowStep {
                id: "step:1".into(),
                order: 0,
                actor: keep,
                operation: "run".to_string(),
                condition: None,
                r#async: None,
                timeout_ms: None,
                retry_policy: None,
                failure_outcome: None,
                provenance: None,
                evidence: vec!["evidence:flow".into()],
            }],
            attributes: Default::default(),
        };
        s.replace_flows(&[flow]).unwrap();

        assert_eq!(s.sweep_orphan_evidence().unwrap(), 1);
        assert!(s.get_evidence("evidence:flow").unwrap().is_some());
        assert!(s.get_evidence("evidence:comp").unwrap().is_some());
        assert!(s.get_evidence("evidence:gone").unwrap().is_none());
    }

    #[test]
    // trace:exempt reason=internal-detail
    fn purge_path_cascades() {
        let (s, _d) = tmp_store();
        s.insert_symbol("a.py", "foo", "function", None, 1, 5, true, None).unwrap();
        s.insert_evidence(&Evidence::source("evidence:1", "a.py")).unwrap();
        let rel = Relationship::new("rel:1", "repo://r/symbol/a.py/foo", "calls", "repo://r/symbol/b.py/bar", Provenance::Extracted)
            .with_evidence(vec!["evidence:1".into()]);
        s.insert_relationship(&rel, "a.py").unwrap();
        s.purge_path("a.py").unwrap();
        assert_eq!(s.symbols_in_file("a.py").unwrap().len(), 0);
        assert_eq!(s.all_relationships().unwrap().len(), 0);
        assert!(s.get_evidence("evidence:1").unwrap().is_none());
    }

    #[test]
    // trace:v1 id=test.scc.store.security-purge-path-removes-entities-fts work=WORK-SI-MMMJA4G6 verifies=REQ-SI-503JSBGP exercises=impl.scc.store.purge-path
    fn security_purge_path_removes_entities_fts() {
        let (s, _d) = tmp_store();
        let repo = s.repo_id.clone();
        let file = scc_core::entity_id(&repo, scc_core::kinds::FILE, "a.py");
        let cfg = scc_core::entity_id(&repo, scc_core::kinds::CONFIGURATION, "configurable");
        s.insert_entity(
            &Entity::new(file.clone(), scc_core::kinds::FILE, "a.py"),
            &["a.py".into()],
        )
        .unwrap();
        s.insert_entity(
            &Entity::new(cfg.clone(), scc_core::kinds::CONFIGURATION, "configurable"),
            &["a.py".into()],
        )
        .unwrap();
        assert_eq!(s.search_entities("configurable", 10).unwrap().len(), 1);
        s.purge_path("a.py").unwrap();
        assert_eq!(s.search_entities("configurable", 10).unwrap().len(), 0);
        let remaining: i64 = s
            .conn
            .query_row(
                "SELECT COUNT(*) FROM entities_fts WHERE id IN (?1, ?2)",
                rusqlite::params![file, cfg],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 0, "purge_path must delete entities_fts rows");
    }

    #[test]
    // trace:v1 id=test.scc.store.paths-depending verifies=REQ-implement-fix-pr-review-comments-without-collapsing-scc-type-script-no
    fn paths_depending_on_finds_importers_and_callers() {
        let (s, _d) = tmp_store();
        let repo = s.repo_id.clone();
        let file_b = scc_core::entity_id(&repo, scc_core::kinds::FILE, "b.py");
        let file_a = scc_core::entity_id(&repo, scc_core::kinds::FILE, "a.py");
        s.insert_entity(
            &Entity::new(file_b.clone(), scc_core::kinds::FILE, "b.py"),
            &["b.py".into()],
        )
        .unwrap();
        s.insert_entity(
            &Entity::new(file_a.clone(), scc_core::kinds::FILE, "a.py"),
            &["a.py".into()],
        )
        .unwrap();
        let mut meth = Entity::new(
            scc_core::symbol_id(&repo, "b.py", "Order.process"),
            scc_core::kinds::SYMBOL,
            "Order.process",
        );
        meth.attr("file", serde_json::json!("b.py"));
        s.insert_entity(&meth, &["b.py".into()]).unwrap();
        s.insert_relationship(
            &Relationship::new(
                "rel:imp",
                file_a.clone(),
                scc_core::predicates::IMPORTS,
                file_b,
                Provenance::Extracted,
            ),
            "a.py",
        )
        .unwrap();
        s.insert_relationship(
            &Relationship::new(
                "rel:call",
                scc_core::symbol_id(&repo, "a.py", "handle"),
                scc_core::predicates::CALLS,
                scc_core::symbol_id(&repo, "b.py", "Order.process"),
                Provenance::Extracted,
            ),
            "a.py",
        )
        .unwrap();
        let deps = s.paths_depending_on("b.py").unwrap();
        assert_eq!(deps, vec!["a.py".to_string()]);
        assert!(s.paths_depending_on("a.py").unwrap().is_empty());
        s.insert_relationship(
            &Relationship::new(
                "rel:tested",
                scc_core::symbol_id(&repo, "c.py", "test_it"),
                scc_core::predicates::TESTED_BY,
                scc_core::symbol_id(&repo, "b.py", "Order.process"),
                Provenance::Extracted,
            ),
            "c.py",
        )
        .unwrap();
        let deps = s.paths_depending_on("b.py").unwrap();
        assert_eq!(
            deps,
            vec!["a.py".to_string()],
            "TESTED_BY must not cascade: {deps:?}"
        );
    }

    #[test]
    // trace:exempt reason=internal-detail
    fn replace_components_drops_vanished_component_entities() {
        let (s, _d) = tmp_store();
        let merged = Entity::new(
            scc_core::component_id("r", "root+services"),
            scc_core::kinds::COMPONENT,
            "root+services",
        );
        let root = Entity::new(
            scc_core::component_id("r", "root"),
            scc_core::kinds::COMPONENT,
            "root",
        );
        s.replace_components(&[merged, root.clone()]).unwrap();
        assert_eq!(s.entities_by_kind(scc_core::kinds::COMPONENT).unwrap().len(), 2);
        s.replace_components(&[root]).unwrap();
        let left = s.entities_by_kind(scc_core::kinds::COMPONENT).unwrap();
        assert_eq!(left.len(), 1, "{left:?}");
        assert_eq!(left[0].name, "root");
        let gone = scc_core::component_id("r", "root+services");
        assert!(s.get_entity(&gone).unwrap().is_none());
    }

// trace:exempt reason=internal-detail

    /// Wave 13: shared concepts survive a single-file purge. The concept's
    /// `sources` provenance is recomputed from the surviving occurrences
    /// (never a stored counter), and the concept is deleted only when its
    /// last occurrence is purged.
    #[test]
// trace:exempt reason=internal-detail
    fn purge_path_recomputes_shared_concept_provenance() {
        let (s, _d) = tmp_store();
        let repo = &s.repo_id;
        let expr = "z.object({ name: z.string() })";
        let concept = scc_core::entity_id(repo, scc_core::kinds::SCHEMA, expr);
        // one concept, two occurrences (A.ts / B.ts)
        s.insert_entity(
            &Entity::new(concept.clone(), scc_core::kinds::SCHEMA, expr),
            &["a.ts".into(), "b.ts".into()],
        )
        .unwrap();
        for (path, owner) in [("a.ts", "makeA"), ("b.ts", "makeB")] {
            let occ = scc_core::occurrence_id(repo, expr, path, owner, 3);
            s.insert_entity(
                Entity::new(occ.clone(), scc_core::kinds::OCCURRENCE, format!("{expr}@{path}@{owner}@3"))
                    .attr("concept", serde_json::json!(concept))
                    .attr("path", serde_json::json!(path))
                    .attr("owner", serde_json::json!(owner))
                    .attr("line", serde_json::json!(3)),
                &[path.to_string()],
            )
            .unwrap();
            s.insert_relationship(
                &Relationship::new(
                    format!("rel:occ:{path}"),
                    occ.clone(),
                    scc_core::predicates::OCCURS,
                    concept.clone(),
                    Provenance::Extracted,
                ),
                path,
            )
            .unwrap();
        }
        // purge A: concept survives, count 1, provenance recomputed to B
        s.purge_path("a.ts").unwrap();
        let concept_ent = s
            .get_entity(&concept)
            .unwrap()
            .expect("concept survives a single-file purge");
        assert_eq!(concept_ent.kind, scc_core::kinds::SCHEMA);
        assert_eq!(s.entity_sources(&concept).unwrap(), vec!["b.ts"]);
        let occs = s.concept_occurrences(&concept).unwrap();
        assert_eq!(occs.len(), 1, "derived count drops to 1: {occs:?}");
        assert_eq!(
            occs[0].attributes.get("path").and_then(|v| v.as_str()),
            Some("b.ts")
        );
        // purge B: last occurrence gone -> concept deleted with its edges
        s.purge_path("b.ts").unwrap();
        assert!(s.get_entity(&concept).unwrap().is_none(), "concept gone");
        assert!(s.all_relationships().unwrap().is_empty(), "no dangling edges");
        // unrelated entities with the path in sources still purge
        let db = scc_core::entity_id("r", "store", "db");
        s.insert_entity(
            &Entity::new(db.clone(), "store", "db"),
            &["a.ts".into()],
        )
        .unwrap();
        s.purge_path("a.ts").unwrap();
        assert!(s.get_entity(&db).unwrap().is_none());
    }

    #[test]
    // trace:exempt reason=internal-detail
    fn cache_revision_scoped() {
        let (s, _d) = tmp_store();
        s.cache_put("k", "pack-v1", "rev1").unwrap();
        assert_eq!(s.cache_get("k", "rev1").unwrap(), Some("pack-v1".into()));
        assert_eq!(s.cache_get("k", "rev2").unwrap(), None);
    }

    #[test]
    // trace:exempt reason=internal-detail
    fn fts_escapes_punctuation() {
        let (s, _d) = tmp_store();
        let rid = scc_core::entity_id("r", "route", "GET /api/v1/items");
        let mut e = Entity::new(rid, "route", "GET /api/v1/items");
        e.attr("path", serde_json::json!("/api/v1/items"));
        s.insert_entity(&e, &["app.py".into()]).unwrap();
        let hits = s.search_entities("GET /api/v1/items", 10).unwrap();
        assert_eq!(hits.len(), 1);
    }

    /// #62: `purge_path` must match the purged path literally. `_` and `%`
    /// are SQLite LIKE wildcards — an unescaped `sources LIKE '%"a_b.py"%'`
    /// also matches `"axb.py"` and deletes a sibling file's facts.
    #[test]
    // trace:exempt reason=internal-detail
    fn purge_path_does_not_wildcard_sibling_paths() {
        for (path, sibling) in [("src/a_b.py", "src/axb.py"), ("src/100%.py", "src/1000.py")] {
            let (s, _d) = tmp_store();
            let repo = s.repo_id.clone();
            let mut ids = Vec::new();
            for p in [path, sibling] {
                let sid = scc_core::symbol_id(&repo, p, "foo");
                let mut e = Entity::new(sid.clone(), scc_core::kinds::SYMBOL, "foo");
                e.attr("file", serde_json::json!(p));
                s.insert_entity(&e, &[p.to_string()]).unwrap();
                s.insert_symbol(p, "foo", "function", None, 1, 2, true, None).unwrap();
                ids.push(sid);
            }
            s.purge_path(path).unwrap();
            assert!(s.get_entity(&ids[0]).unwrap().is_none(), "purged path's entity is gone");
            assert!(
                s.get_entity(&ids[1]).unwrap().is_some(),
                "{path:?} must not match sibling {sibling:?}"
            );
            let purged_symbols: i64 = s
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM symbols WHERE file = ?1",
                    params![path],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(purged_symbols, 0, "purged file has no canonical symbol rows");
            let sibling_symbols: i64 = s
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM symbols WHERE file = ?1",
                    params![sibling],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(sibling_symbols, 1, "sibling symbol row survives");
            let hits = s.search_symbols("foo", 10).unwrap();
            assert_eq!(hits.len(), 1, "only the sibling symbol stays searchable: {hits:?}");
            assert_eq!(hits[0].3, sibling);
        }
    }

    /// #62: deleted entities and symbols must also leave the FTS indexes;
    /// otherwise `symbols_fts` keeps serving symbols whose rows are gone.
    #[test]
    // trace:exempt reason=internal-detail
    fn purge_path_clears_deleted_entities_from_fts() {
        let (s, _d) = tmp_store();
        let route = scc_core::entity_id(&s.repo_id, scc_core::kinds::ROUTE, "GET /api/x");
        let mut re = Entity::new(route.clone(), scc_core::kinds::ROUTE, "GET /api/x");
        re.attr("path", serde_json::json!("/api/x"));
        s.insert_entity(&re, &["app.py".into()]).unwrap();
        s.insert_symbol("app.py", "handler", "function", None, 1, 2, true, None).unwrap();
        s.purge_path("app.py").unwrap();
        assert!(s.get_entity(&route).unwrap().is_none(), "route entity row removed");
        let entity: i64 = s
            .conn
            .query_row("SELECT COUNT(*) FROM entities WHERE id = ?1", params![route], |r| r.get(0))
            .unwrap();
        assert_eq!(entity, 0, "deleted entity row removed");
        let symbols: i64 = s
            .conn
            .query_row("SELECT COUNT(*) FROM symbols WHERE file = 'app.py'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(symbols, 0, "deleted symbol rows removed");
        let entity_fts: i64 = s
            .conn
            .query_row("SELECT COUNT(*) FROM entities_fts WHERE id = ?1", params![route], |r| r.get(0))
            .unwrap();
        assert_eq!(entity_fts, 0, "deleted entity leaves no FTS row");
        let symbol_fts: i64 = s
            .conn
            .query_row("SELECT COUNT(*) FROM symbols_fts WHERE file = 'app.py'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(symbol_fts, 0, "deleted symbols leave no symbols_fts rows");
    }

    /// #62: `INSERT OR REPLACE` cannot dedupe an FTS5 table — the id column
    /// is not a unique key — so every re-index appended another row.
    #[test]
    // trace:exempt reason=internal-detail
    fn reindexing_entity_keeps_one_fts_row() {
        let (s, _d) = tmp_store();
        let id = scc_core::entity_id(&s.repo_id, scc_core::kinds::DATA_STORE, "db");
        let e = Entity::new(id.clone(), scc_core::kinds::DATA_STORE, "db");
        for _ in 0..3 {
            s.insert_entity(&e, &["a.py".into()]).unwrap();
        }
        let n: i64 = s
            .conn
            .query_row("SELECT COUNT(*) FROM entities_fts WHERE id = ?1", params![id], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1, "FTS5 stores one row per entity id across re-indexes");
        assert_eq!(s.search_entities("db", 10).unwrap().len(), 1);
    }

    /// #62: full-reindex cleanup must clear every table it populates, not
    /// just the canonical rows.
    #[test]
    // trace:exempt reason=internal-detail
    fn purge_all_clears_fts_and_remaining_index_tables() {
        let (s, _d) = tmp_store();
        s.insert_symbol("a.py", "foo", "function", None, 1, 2, true, None).unwrap();
        s.insert_entity(
            &Entity::new(scc_core::entity_id(&s.repo_id, scc_core::kinds::DATA_STORE, "db"), scc_core::kinds::DATA_STORE, "db"),
            &["a.py".into()],
        )
        .unwrap();
        s.insert_imports("a.py", &[("b".to_string(), vec![], 1, "module".to_string())]).unwrap();
        s.put_embedding("e1", &[1.0f32, 0.0], "m").unwrap();
        s.upsert_trace_signature("root->leaf", 1.0, 0).unwrap();
        s.conn
            .execute("INSERT INTO flow_graphs (id, kind, name, trigger, graph) VALUES ('f','sequence','f','', '{}')", [])
            .unwrap();
        s.conn
            .execute("INSERT INTO runtime_edges (source, target, count, last_observed) VALUES ('a','b',1,'now')", [])
            .unwrap();
        s.purge_all().unwrap();
        for table in [
            "symbols", "imports", "entities", "relationships", "evidence", "flow_graphs",
            "embeddings", "runtime_edges", "trace_signatures", "symbols_fts", "entities_fts",
        ] {
            let n: i64 = s
                .conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(n, 0, "{table} must be cleared by purge_all");
        }
    }

    /// #62: a failed `BEGIN IMMEDIATE` must not leave `batch_depth` wedged
    /// above zero, or every later batch silently runs without a transaction.
    #[test]
    // trace:exempt reason=internal-detail
    fn failed_batch_begin_resets_depth() {
        use std::sync::atomic::Ordering;
        let (s, _d) = tmp_store();
        s.conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        assert!(s.batch_begin().is_err(), "BEGIN inside a transaction fails");
        assert_eq!(s.batch_depth.load(Ordering::SeqCst), 0, "failed begin must not count");
        s.conn.execute_batch("ROLLBACK").unwrap();
        s.batch_begin().unwrap();
        s.batch_end().unwrap();
    }

    /// #62: history writes are called from the index transaction; a nested
    /// transaction must join the batch instead of failing with
    /// "cannot start a transaction within a transaction".
    #[test]
    // trace:exempt reason=internal-detail
    fn record_revision_nests_inside_batch() {
        let (s, _d) = tmp_store();
        s.batch_begin().unwrap();
        let r = s.record_current_revision().unwrap();
        s.batch_end().unwrap();
        assert_eq!(r.rev, 1);
        assert_eq!(s.revisions().unwrap().len(), 1);
    }

    #[test]
    // trace:exempt reason=internal-detail
    fn prune_revisions_nests_inside_batch() {
        let (s, _d) = tmp_store();
        for i in 0..3 {
            s.upsert_file("a.py", &format!("h{i}"), "python", "source", 10).unwrap();
            s.record_current_revision().unwrap();
        }
        s.batch_begin().unwrap();
        assert_eq!(s.prune_revisions(2).unwrap(), 1);
        s.batch_end().unwrap();
        assert_eq!(s.revisions().unwrap().len(), 2);
    }

    #[test]
    // trace:exempt reason=internal-detail
    fn sweep_dangling_edges_nests_inside_batch() {
        let (s, _d) = tmp_store();
        s.insert_relationship(
            &Relationship::new("rel:dangling", "missing:a", "calls", "missing:b", Provenance::Extracted),
            "a.py",
        )
        .unwrap();
        s.batch_begin().unwrap();
        assert_eq!(s.sweep_dangling_edges().unwrap(), 1);
        s.batch_end().unwrap();
        assert!(s.all_relationships().unwrap().is_empty());
    }

    /// #62: migrations must be all-or-nothing; a failure partway through
    /// previously left a half-migrated schema behind.
    #[test]
    // trace:exempt reason=internal-detail
    fn failed_migration_rolls_back_partial_schema() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        // Migration 1 creates the schema; pre-create `runtime_edges` so
        // migration 2's first ADD COLUMN succeeds and the second fails.
        conn.execute_batch(
            "CREATE TABLE runtime_edges (
               source TEXT NOT NULL,
               target TEXT NOT NULL,
               count INTEGER NOT NULL DEFAULT 1,
               last_observed TEXT NOT NULL,
               errors INTEGER NOT NULL DEFAULT 0
             );",
        )
        .unwrap();
        let err = apply_migrations(&conn).expect_err("migration 2 must fail");
        let msg = err.to_string();
        assert!(
            msg.contains("duplicate column name") && msg.contains("errors"),
            "expected migration 2 duplicate-column failure, got: {msg}"
        );
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(version, 0, "user_version only advances with committed DDL");
        let meta: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'meta'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(meta, 0, "earlier migrations roll back too");
        let latency: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('runtime_edges') WHERE name = 'latency_ms'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(latency, 0, "partial ADD COLUMN rolls back");
    }

    /// #62: `incremental_vacuum` is a no-op unless the database was created
    /// with `auto_vacuum = INCREMENTAL`; pruning then never returns pages.
    #[test]
    // trace:exempt reason=internal-detail
    fn reclaim_freelist_reclaims_pages() {
        let (s, _d) = tmp_store();
        for i in 0..400 {
            let mut e = Entity::new(format!("repo://t/symbol/f{i}.py/f"), scc_core::kinds::SYMBOL, "f");
            e.attr("blob", serde_json::json!("x".repeat(4096)));
            s.insert_entity(&e, &[format!("f{i}.py")]).unwrap();
        }
        s.conn.execute("DELETE FROM entities", []).unwrap();
        s.conn.execute("DELETE FROM entities_fts", []).unwrap();
        let mode: i64 = s.conn.query_row("PRAGMA auto_vacuum", [], |r| r.get(0)).unwrap();
        assert_eq!(mode, 2, "fresh stores enable incremental auto-vacuum");
        let pages: i64 = s.conn.query_row("SELECT page_count FROM pragma_page_count", [], |r| r.get(0)).unwrap();
        let free: i64 = s.conn.query_row("SELECT freelist_count FROM pragma_freelist_count", [], |r| r.get(0)).unwrap();
        assert!(pages > 0 && free * 4 >= pages, "fixture must leave a large freelist: {free}/{pages}");
        let freed = s.reclaim_freelist().unwrap();
        let after: i64 = s.conn.query_row("SELECT freelist_count FROM pragma_freelist_count", [], |r| r.get(0)).unwrap();
        assert!(after < free, "freelist must shrink: {free} -> {after}");
        assert_eq!(freed as i64, free - after, "reported freed pages match the freelist drop");
    }

    /// #62: punctuation-only searches carry no FTS terms and must return no
    /// matches rather than reaching MATCH with a punctuation expression.
    #[test]
    // trace:exempt reason=internal-detail
    fn punctuation_only_search_is_empty() {
        let (s, _d) = tmp_store();
        s.insert_symbol("a.py", "foo", "function", None, 1, 2, true, None).unwrap();
        assert!(s.search_entities("???", 10).unwrap().is_empty());
        assert!(s.search_symbols("???", 10).unwrap().is_empty());
    }

    /// #62: `symbols.signature` is nullable; the lookup must not read NULL
    /// as a required String.
    #[test]
    // trace:exempt reason=internal-detail
    fn symbols_named_accepts_null_signature() {
        let (s, _d) = tmp_store();
        s.insert_symbol("a.py", "foo", "function", None, 1, 2, true, None).unwrap();
        let rows = s.symbols_named("foo").unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].2.is_empty(), "NULL signature maps to the empty string");
    }

    /// #62: the revision content hash must not depend on insertion order for
    /// rows that share `(kind, name)`; the id tiebreaker makes it stable.
    #[test]
    // trace:exempt reason=internal-detail
    fn graph_content_hash_is_insertion_order_independent() {
        let (a, _da) = tmp_store();
        let (b, _db) = tmp_store();
        let ids: Vec<String> = (0..24).map(|i| format!("repo://t/symbol/x.py/f{i}")).collect();
        for id in &ids {
            a.insert_entity(&Entity::new(id.clone(), scc_core::kinds::SYMBOL, "same"), &["x.py".into()]).unwrap();
        }
        for id in ids.iter().rev() {
            b.insert_entity(&Entity::new(id.clone(), scc_core::kinds::SYMBOL, "same"), &["x.py".into()]).unwrap();
        }
        assert_eq!(a.graph_content_hash().unwrap(), b.graph_content_hash().unwrap());
    }

    /// #62: a shared entity keeps the other file's provenance; only a
    /// one-source entity is removed.
    #[test]
    // trace:exempt reason=internal-detail
    fn purge_path_removes_one_source_from_shared_entity() {
        let (s, _d) = tmp_store();
        let db = scc_core::entity_id(&s.repo_id, scc_core::kinds::DATA_STORE, "db");
        s.insert_entity(
            &Entity::new(db.clone(), scc_core::kinds::DATA_STORE, "db"),
            &["a.py".into(), "b.py".into()],
        )
        .unwrap();
        s.purge_path("a.py").unwrap();
        assert_eq!(s.entity_sources(&db).unwrap(), vec!["b.py".to_string()]);
        s.purge_path("b.py").unwrap();
        assert!(s.get_entity(&db).unwrap().is_none(), "last source gone deletes the entity");
    }

    /// #62 review: purge matching must be case-sensitive and literal for
    /// JSON-escaped paths (quotes/backslashes), not SQLite LIKE.
    #[test]
    // trace:exempt reason=internal-detail
    fn purge_path_matches_case_and_escaped_paths_exactly() {
        for (path, sibling) in [
            ("Src/A.py", "src/a.py"),
            ("dir/q\"uote\\back.py", "dir/q\"uote\\backx.py"),
        ] {
            let (s, _d) = tmp_store();
            let repo = s.repo_id.clone();
            let mut ids = Vec::new();
            for p in [path, sibling] {
                let sid = scc_core::symbol_id(&repo, p, "foo");
                let mut e = Entity::new(sid.clone(), scc_core::kinds::SYMBOL, "foo");
                e.attr("file", serde_json::json!(p));
                s.insert_entity(&e, &[p.to_string()]).unwrap();
                s.insert_symbol(p, "foo", "function", None, 1, 2, true, None).unwrap();
                ids.push(sid);
            }
            let store = scc_core::entity_id(&repo, scc_core::kinds::DATA_STORE, "db");
            s.insert_entity(
                &Entity::new(store.clone(), scc_core::kinds::DATA_STORE, "db"),
                &[path.to_string(), sibling.to_string()],
            )
            .unwrap();
            s.purge_path(path).unwrap();
            assert!(s.get_entity(&ids[0]).unwrap().is_none(), "purged symbol entity removed");
            assert!(s.get_entity(&ids[1]).unwrap().is_some(), "case/escape sibling kept");
            assert_eq!(s.entity_sources(&store).unwrap(), vec![sibling.to_string()]);
            let purged: i64 = s
                .conn
                .query_row("SELECT COUNT(*) FROM symbols WHERE file = ?1", params![path], |r| r.get(0))
                .unwrap();
            assert_eq!(purged, 0, "purged file symbols removed");
            let kept: i64 = s
                .conn
                .query_row("SELECT COUNT(*) FROM symbols WHERE file = ?1", params![sibling], |r| r.get(0))
                .unwrap();
            assert_eq!(kept, 1, "sibling file symbols kept");
        }
    }

    /// #62 review: purging removes embeddings for deleted entities and drops
    /// evidence ids belonging to the purged file from surviving entities.
    #[test]
    // trace:exempt reason=internal-detail
    fn purge_path_drops_embeddings_and_stale_evidence() {
        let (s, _d) = tmp_store();
        let repo = s.repo_id.clone();
        s.insert_evidence(&Evidence::source("evidence:aid", "a.py")).unwrap();
        s.insert_evidence(&Evidence::source("evidence:bid", "b.py")).unwrap();
        let shared = scc_core::entity_id(&repo, scc_core::kinds::DATA_STORE, "db");
        let mut db = Entity::new(shared.clone(), scc_core::kinds::DATA_STORE, "db");
        db.evidence = vec!["evidence:aid".into(), "evidence:bid".into()];
        s.insert_entity(&db, &["a.py".into(), "b.py".into()]).unwrap();
        s.put_embedding(&shared, &[1.0, 2.0], "m").unwrap();
        let route = scc_core::entity_id(&repo, scc_core::kinds::ROUTE, "GET /a");
        s.insert_entity(
            &Entity::new(route.clone(), scc_core::kinds::ROUTE, "GET /a"),
            &["a.py".into()],
        )
        .unwrap();
        s.put_embedding(&route, &[3.0], "m").unwrap();
        let sym = scc_core::symbol_id(&repo, "a.py", "f");
        s.insert_entity(
            &Entity::new(sym.clone(), scc_core::kinds::SYMBOL, "f"),
            &["a.py".into()],
        )
        .unwrap();
        s.insert_symbol("a.py", "f", "function", None, 1, 2, true, None).unwrap();
        s.put_embedding(&sym, &[4.0], "m").unwrap();
        s.purge_path("a.py").unwrap();
        assert!(s.get_entity(&route).unwrap().is_none());
        assert!(s.get_embedding(&route).unwrap().is_none(), "route embedding deleted");
        assert!(s.get_embedding(&sym).unwrap().is_none(), "symbol embedding deleted");
        assert!(s.get_embedding(&shared).unwrap().is_some(), "surviving entity keeps embedding");
        let surviving = s.get_entity(&shared).unwrap().unwrap();
        assert_eq!(surviving.evidence, vec!["evidence:bid".to_string()]);
        assert_eq!(s.entity_sources(&shared).unwrap(), vec!["b.py".to_string()]);
    }

    /// #62 review: migration v11 rebuilds both FTS tables from canonical rows,
    /// removing duplicates accumulated by earlier releases.
    #[test]
    // trace:exempt reason=internal-detail
    fn migration_rebuilds_fts_without_duplicates() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let db = dir.path().join("scc.db");
        let entity_id;
        {
            let s = Store::open(&db, &root).unwrap();
            s.insert_symbol("a.py", "foo", "function", None, 1, 2, true, None).unwrap();
            entity_id = scc_core::entity_id(&s.repo_id, scc_core::kinds::DATA_STORE, "db");
            s.insert_entity(
                &Entity::new(entity_id.clone(), scc_core::kinds::DATA_STORE, "db"),
                &["a.py".into()],
            )
            .unwrap();
            for _ in 0..2 {
                s.conn
                    .execute(
                        "INSERT INTO entities_fts (id, kind, name, attributes) VALUES (?1, ?2, ?3, '{}')",
                        params![entity_id, scc_core::kinds::DATA_STORE, "db"],
                    )
                    .unwrap();
                s.conn
                    .execute(
                        "INSERT INTO symbols_fts (name, signature, symbol_kind, file) VALUES ('foo', '', 'function', 'a.py')",
                        [],
                    )
                    .unwrap();
            }
            s.conn.execute_batch("PRAGMA user_version = 10").unwrap();
        }
        let s = Store::open(&db, &root).unwrap();
        let version: i64 = s.conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(version as u32, SCHEMA_VERSION);
        let entity_fts: i64 = s
            .conn
            .query_row(
                "SELECT COUNT(*) FROM entities_fts WHERE id = ?1",
                params![entity_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(entity_fts, 1, "entities_fts deduped to canonical rows");
        let symbol_fts: i64 = s
            .conn
            .query_row("SELECT COUNT(*) FROM symbols_fts WHERE file = 'a.py'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(symbol_fts, 1, "symbols_fts deduped to canonical rows");
        assert_eq!(s.search_entities("db", 10).unwrap().len(), 1);
    }

    /// #62 review: bounded reclaim never runs a full VACUUM on a legacy
    /// (auto_vacuum = NONE) database; explicit conversion opts in.
    #[test]
    // trace:exempt reason=internal-detail
    fn legacy_db_reclaims_only_after_explicit_conversion() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let db = dir.path().join("scc.db");
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute_batch(MIGRATION_1).unwrap();
            conn.pragma_update(None, "user_version", 1i64).unwrap();
        }
        let s = Store::open(&db, &root).unwrap();
        let mode: i64 = s.conn.query_row("PRAGMA auto_vacuum", [], |r| r.get(0)).unwrap();
        assert_eq!(mode, 0, "legacy database keeps auto_vacuum = NONE");
        for i in 0..200 {
            let mut e = Entity::new(
                format!("repo://t/symbol/f{i}.py/f"),
                scc_core::kinds::SYMBOL,
                "f",
            );
            e.attr("blob", serde_json::json!("x".repeat(4096)));
            s.insert_entity(&e, &[format!("f{i}.py")]).unwrap();
        }
        s.conn.execute("DELETE FROM entities", []).unwrap();
        s.conn.execute("DELETE FROM entities_fts", []).unwrap();
        let free_before: i64 = s
            .conn
            .query_row("SELECT freelist_count FROM pragma_freelist_count", [], |r| r.get(0))
            .unwrap();
        assert!(free_before > 0);
        assert_eq!(s.reclaim_freelist().unwrap(), 0, "no full VACUUM on legacy prune path");
        let mode_after_reclaim: i64 = s.conn.query_row("PRAGMA auto_vacuum", [], |r| r.get(0)).unwrap();
        assert_eq!(mode_after_reclaim, 0, "bounded reclaim leaves legacy database untouched");
        assert!(s.convert_to_incremental_vacuum().unwrap(), "explicit conversion rewrites once");
        let mode_after: i64 = s.conn.query_row("PRAGMA auto_vacuum", [], |r| r.get(0)).unwrap();
        assert_eq!(mode_after, 2);
        assert!(!s.convert_to_incremental_vacuum().unwrap(), "conversion is idempotent");
    }
}

#[cfg(test)]
// trace:exempt reason=internal-detail
mod like_tests {
    use super::*;
    use crate::tests::tmp_store;

    #[test]
    // trace:exempt reason=internal-detail
    fn entities_like_matches_attributes() {
        let (s, _d) = tmp_store();
        let mut e = Entity::new("repo://r/symbol/a.py/f", "symbol", "transcribe");
        e.attr("docstring", serde_json::json!("External ASR client with retry and fallback."));
        s.insert_entity(&e, &["a.py".into()]).unwrap();
        let hits = s.search_entities_like("retry", 6).unwrap();
        assert_eq!(hits.len(), 1, "must match docstring attributes");
        let hits2 = s.search_symbols_like("retry", 6).unwrap();
        assert_eq!(hits2.len(), 0);
    }

    #[test]
    // trace:exempt reason=internal-detail
    fn symbols_like_matches_docstring() {
        let (s, _d) = tmp_store();
        s.insert_symbol("a.py", "transcribe", "function", None, 1, 2, true,
                        Some("External ASR client with retry and fallback.")).unwrap();
        let hits = s.search_symbols_like("retry", 6).unwrap();
        assert_eq!(hits.len(), 1, "must match symbol docstrings");
        assert_eq!(hits[0].0, "transcribe");
    }
}
