//! Indexer: repository scanning, extraction, resolution, and incremental
//! invalidation (docs/SYSTEM_DESIGN.md §4).
//!
//! Pipeline:
//! 1. scan repo (gitignore-aware) + hash files
//! 2. diff against stored snapshot (content hashes)
//! 3. extract changed files (language or config extractor)
//! 4. build symbol index (stored + fresh) and resolve calls
//! 5. write facts + evidence into the store
//! 6. record snapshot; caller rebuilds the derived layer (scc-graph)

// trace:exempt reason=module-facade  # pub mod re-exports only; behavior traced per module
pub mod adapters;
mod callsite;
pub mod bridges;
pub mod cfamily;
pub mod config;
pub mod configrefs;
pub mod configs;
pub mod conflicts;
pub mod embed;
pub mod facts;
pub mod failures;
pub mod git;
pub mod go;
pub mod infra;
pub mod java;
pub mod lsp;
pub mod lsp_ts;
pub mod mentions;
pub mod model;
pub mod python;
pub mod recv;
pub mod redact;
pub mod resolve;
pub mod resolver;
pub mod runtime;
pub mod rust;
pub mod scan;
pub mod typescript;
pub mod write;

pub use config::Config;
use model::{ExtractedFile, LanguageExtractor, SourceFile};
use resolve::{ResolvedImport, SymbolIndex};
use scan::{Language, ScannedFile};
use scc_core::kinds;
use scc_store::Store;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::Instant;

#[cfg(test)]
pub(crate) mod test_support {
    use std::ffi::OsString;
    use std::sync::{Mutex, MutexGuard};

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// Serialize tests that mutate process-global environment variables.
    pub(crate) fn env_lock() -> MutexGuard<'static, ()> {
        ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Set an env var for one test and restore it on drop.
    pub(crate) struct EnvVarGuard {
        key: &'static str,
        prev: Option<OsString>,
    }

    impl EnvVarGuard {
        pub(crate) fn set(key: &'static str, value: &str) -> Self {
            let prev = std::env::var_os(key);
            std::env::set_var(key, value);
            Self { key, prev }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            match self.prev.take() {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum IndexError {
    #[error("store: {0}")]
    Store(#[from] scc_store::StoreError),
    #[error("scan: {0}")]
    Scan(#[from] scan::ScanError),
    #[error("configrefs: {0}")]
    ConfigRefs(String),
    #[error("failures: {0}")]
    Failures(String),
    #[error("plugins: {0}")]
    Plugins(String),
    #[error("no source files matched; nothing to index")]
    Empty,
}

/// One indexed file that extracted no facts: path plus why (unreadable
/// UTF-8, vanished mid-index, ...). Surfaced by `scc index`/`status`/`scan`
/// so a nonzero `failed` count is always actionable.
// trace:v1 id=impl.scc.index.failed-files work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-NX53P4B7
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FailedFile {
    pub path: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct IndexReport {
    pub revision: String,
    pub scanned: usize,
    pub indexed: usize,
    pub changed: usize,
    pub added: usize,
    pub removed: usize,
    pub failed: usize,
    /// Every file counted in `failed`, with the reason extraction skipped
    /// it (same order as the extract loop met them: scan order). Empty
    /// when `failed == 0`. Persisted to `index_failures` store meta so
    /// `scc status` can name them without a live re-read.
    #[serde(default)]
    pub failed_files: Vec<FailedFile>,
    /// True when the store was mutated (files indexed, purged, or
    /// deleted). False on a true no-op: the engine skips the derived
    /// recompile + revision snapshot (C1a fast path). A deletion sets
    /// this even when zero files were indexed.
    #[serde(default)]
    pub mutated: bool,
    /// Source files whose facts changed (changed + added + deleted +
    /// dependent cascade). Seeds the C1b affected closure; empty on no-op.
    #[serde(default)]
    pub affected_files: Vec<String>,
    /// Component ids owning the affected files, captured pre-purge (the
    /// refresh purge deletes the changed files' edges before the engine
    /// derives the closure, so ownership must be snapshotted while the
    /// previous generation's edges still exist). Empty when unknowable.
    #[serde(default)]
    pub affected_components: Vec<String>,
    pub duration_ms: u64,
    pub analysis_quality: scc_core::AnalysisQuality,
    /// Per-category scan skip counts (ignored/unsupported/oversized/…).
    pub scan_stats: scan::ScanStats,
}

// trace:exempt reason=internal-detail
pub struct Indexer {
    pub store: Store,
    pub config: Config,
    pub go: Box<dyn LanguageExtractor>,
    pub python: Box<dyn LanguageExtractor>,
    pub typescript: Box<dyn LanguageExtractor>,
    pub java: Box<dyn LanguageExtractor>,
    pub rust: Box<dyn LanguageExtractor>,
    pub c: Box<dyn LanguageExtractor>,
    pub cpp: Box<dyn LanguageExtractor>,
    active_plugins: Vec<scc_plugin_host::LoadedPlugin>,
}

/// One indexed file's extract payload carried through a phase: scan record,
/// extraction output, canonical text, and config/failure hits. Single-read
/// invariant (§18): every pass below consumes THIS text, never re-reads.
// trace:exempt reason=internal-detail
type ExtractedEntry = (
    ScannedFile,
    ExtractedFile,
    String,
    Vec<configrefs::ConfigRefHit>,
    Vec<failures::FailureHit>,
);

// trace:exempt reason=internal-detail
/// Hash of the semantic-relevant configuration (language backends,
/// resolver switches): part of revision identity, so enabling a backend
/// without touching files still advances graph history. Computed by index
/// callers, which record the revision after recompile.
/// Append whitelisted plugin rows onto a builtin extraction via a JSON
/// round-trip (plugin rows use the exact shapes ExtractedFile serializes
/// to). Undecodable merged payloads keep the builtin rows.
fn merge_extracted_rows(ef: &mut ExtractedFile, out: &serde_json::Value) {
    let mut ef_json = serde_json::to_value(&*ef).unwrap_or(serde_json::json!({}));
    if let Some(obj) = ef_json.as_object_mut() {
        for key in [
            "symbols", "imports", "calls", "routes", "tests", "store_refs", "retries",
            "entrypoints", "facts",
        ] {
            let mut merged: Vec<serde_json::Value> =
                obj.get(key).and_then(|v| v.as_array()).cloned().unwrap_or_default();
            if let Some(arr) = out.get(key).and_then(|v| v.as_array()) {
                merged.extend(arr.clone());
            }
            obj.insert(key.into(), serde_json::Value::Array(merged));
        }
        if let (Some(b), Some(x)) = (obj.get("cli_flags"), out.get("cli_flags")) {
            if let (Some(b), Some(x)) = (b.as_object(), x.as_object()) {
                let mut flags = b.clone();
                for (k, v) in x {
                    flags.insert(k.clone(), v.clone());
                }
                obj.insert("cli_flags".into(), serde_json::Value::Object(flags));
            }
        }
        if let (Some(b), Some(x)) = (obj.get("store_keys"), out.get("store_keys")) {
            if let (Some(b), Some(x)) = (b.as_object(), x.as_object()) {
                let mut keys = b.clone();
                for (k, v) in x {
                    keys.insert(k.clone(), v.clone());
                }
                obj.insert("store_keys".into(), serde_json::Value::Object(keys));
            }
        }
        if let Ok(back) = serde_json::from_value::<ExtractedFile>(ef_json) {
            *ef = back;
        }
    }
}

/// Merge plugin extractor rows into a builtin extraction.
///
/// Each plugin declaring the `extractor` extension (or the legacy
/// `extraction.extract` operation) is spawned once per file with
/// `{"path", "language", "content"}` and answers `{"symbols": [...],
/// ...}` using the same JSON shapes `ExtractedFile` serializes to. Only
/// whitelisted vec fields merge; `cli_flags` unions per symbol. Unknown
/// fields are ignored, never stored. A failing plugin degrades to
/// builtin-only (no file failure).
// trace:v1 id=impl.scc-indexer-extractor.plugin-merge work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
fn merge_plugin_extraction(
    extractors: &[scc_plugin_host::LoadedPlugin],
    f: &ScannedFile,
    content: &str,
    ef: &mut ExtractedFile,
) -> Result<(), String> {
    let refs = scc_plugin_host::ordered_extension_refs(extractors)?;
    let mut ordered: Vec<usize> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for (pi, ei) in refs {
        if extractors[pi].manifest.extensions[ei].extension_type != "extractor" {
            continue;
        }
        if seen.insert(pi) {
            ordered.push(pi);
        }
    }
    for (pi, p) in extractors.iter().enumerate() {
        if seen.contains(&pi) {
            continue;
        }
        if p.manifest
            .operations
            .iter()
            .any(|o| o == "extraction.extract")
        {
            ordered.push(pi);
        }
    }
    for pi in ordered {
        let plug = &extractors[pi];
        let input = serde_json::json!({
            "path": f.path, "language": f.language.as_str(), "content": content,
        });
        let out = match scc_plugin_host::call(plug, "extraction.extract", input, None) {
            Ok(v) => v,
            Err(e) => {
                if plug.manifest.failure_policy == "required" {
                    return Err(format!(
                        "extractor plugin {} failed: {e}",
                        plug.manifest.id
                    ));
                }
                continue;
            }
        };
        merge_extracted_rows(ef, &out);
    }
    Ok(())
}

pub fn semantic_config_hash(config: &Config) -> String {
    let l = &config.languages;
    let v = serde_json::json!({
        "typescript": l.typescript,
        "python": l.python,
        "go": l.go,
        "rust": l.rust,
        "java": l.java,
        "c": l.c,
        "cpp": l.cpp,
        "auto_resolve": config.index.auto_resolve,
    });
    scc_core::fnv1a64_hex(v.to_string().as_bytes())
}
impl Indexer {

        // trace:v1 id=impl.scc.index.stable-identity work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    pub fn new(mut store: Store, config: Config) -> Self {
        // Stable identity (§XIV): explicit config id or git remote wins on
        // fresh databases; loaded databases keep their persistent id.
        let remote = git::resolve_git(&store.root).remote_url;
        let _ = store.migrate_legacy_repo_id(
            config.repository.id.as_deref(),
            remote.as_deref(),
        );
        let _ = store.adopt_stable_identity(
            config.repository.id.as_deref(),
            remote.as_deref(),
        );
        // Resolve active plugins once per index run through config.plugins.
        let (active, _) = scc_plugin_host::active_plugins(
            &store.root,
            &config.plugins.enabled,
            &config.plugins.config,
            &config.plugins.grants,
        );
        Indexer {
            store,
            config,
            active_plugins: active,
            go: Box::new(crate::go::GoExtractor::default()),
            python: Box::new(crate::python::PythonExtractor::default()),
            typescript: Box::new(crate::typescript::TypeScriptExtractor::default()),
            java: Box::new(crate::java::JavaExtractor::default()),
            rust: Box::new(crate::rust::RustExtractor::default()),
            c: Box::new(crate::cfamily::CFamilyExtractor::c()),
            cpp: Box::new(crate::cfamily::CFamilyExtractor::cpp()),
        }
    }

    /// Emit workspace members + dependency edges (audit item 4): for
    /// every root-level package.json with `workspaces`, glob-expand
    /// against the scanned inventory and emit member PACKAGE entities
    /// (named by package name) + DEPENDS_ON edges between members. Runs
    /// inside the index write phase (same batch/transaction as everything
    /// else). Member reads come from the working tree (source of truth);
    /// missing/unparseable members are skipped, never fabricated.
    // trace:v1 id=impl.scc.indexer.emit-workspace-members work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    fn emit_workspace_members(&self, scanned: &[crate::scan::ScannedFile]) -> Result<(), IndexError> {
        let files: Vec<String> = scanned.iter().map(|f| f.path.clone()).collect();
        self.emit_workspace_members_for_paths(&files)
    }

    /// Same as [`Self::emit_workspace_members`], keyed on the scanned path
    /// inventory (the incremental refresh already holds paths, not files).
    /// Reconciles against the previously persisted workspace graph so removed
    /// members, members renamed across an unchanged root manifest, edited
    /// dependencies, deleted manifests, and emptied workspaces leave no stale
    /// entities, edges, or metadata behind.
    fn emit_workspace_members_for_paths(&self, files: &[String]) -> Result<(), IndexError> {
        let repo_id = self.store.repo_id.clone();
        let repo_entity = format!("repo://{repo_id}");
        let file_set: HashSet<&str> = files.iter().map(String::as_str).collect();
        let mut manifests: std::collections::BTreeSet<String> = files
            .iter()
            .filter(|p| p.as_str() == "package.json" || p.ends_with("/package.json"))
            .cloned()
            .collect();
        let meta_prefix = "workspace:";
        for key in self.store.meta_keys_with_prefix(meta_prefix)? {
            if let Some(m) = key.strip_prefix(meta_prefix) {
                manifests.insert(m.to_string());
            }
        }
        let contains_rel_id = |manifest: &str, member: &str| -> String {
            write::rel_id(&[
                "workspace",
                manifest,
                &repo_entity,
                scc_core::predicates::CONTAINS,
                member,
            ])
        };
        let edge_rel_id = |manifest: &str, from: &str, to: &str| -> String {
            write::rel_id(&["workspace", manifest, from, "depends_on", to])
        };
        for manifest_path in manifests {
            let meta_key = format!("{meta_prefix}{manifest_path}");
            let previous: Option<configs::WorkspaceGraph> = self
                .store
                .meta_get(&meta_key)?
                .and_then(|raw| serde_json::from_str(&raw).ok());
            let current: Option<configs::WorkspaceGraph> = if file_set
                .contains(manifest_path.as_str())
            {
                match std::fs::read_to_string(self.store.root.join(&manifest_path)) {
                    Ok(content) if content.contains("\"workspaces\"") => {
                        let graph = crate::configs::workspace_members(
                            &manifest_path,
                            &content,
                            &repo_id,
                            files,
                            &|manifest: &str| {
                                std::fs::read_to_string(self.store.root.join(manifest)).ok()
                            },
                        );
                        if graph.members.is_empty() {
                            None
                        } else {
                            Some(graph)
                        }
                    }
                    _ => None,
                }
            } else {
                None
            };
            let new_member_ids: HashSet<String> = current
                .as_ref()
                .map(|g| g.members.iter().map(|m| m.id.clone()).collect())
                .unwrap_or_default();
            let mut new_rel_ids: HashSet<String> = HashSet::new();
            if let Some(g) = &current {
                for m in &g.members {
                    new_rel_ids.insert(contains_rel_id(&manifest_path, &m.id));
                }
                for e in &g.edges {
                    new_rel_ids.insert(edge_rel_id(&manifest_path, &e.from, &e.to));
                }
            }
            if let Some(old) = &previous {
                for m in &old.members {
                    if !new_member_ids.contains(&m.id) {
                        let owned_here = self
                            .store
                            .entity_sources(&m.id)
                            .map(|s| s.iter().any(|p| p == &manifest_path))
                            .unwrap_or(false);
                        if owned_here {
                            self.store.delete_entity(&m.id)?;
                        }
                    }
                    let stale_ids = [
                        contains_rel_id(&manifest_path, &m.id),
                        write::rel_id(&[
                            &repo_entity,
                            scc_core::predicates::CONTAINS,
                            &m.id,
                        ]),
                    ];
                    for rid in stale_ids {
                        if !new_rel_ids.contains(&rid) {
                            self.store.delete_relationship(&rid)?;
                        }
                    }
                }
                for e in &old.edges {
                    let stale_ids = [
                        edge_rel_id(&manifest_path, &e.from, &e.to),
                        write::rel_id(&[&e.from, "depends_on", &e.to]),
                    ];
                    for rid in stale_ids {
                        if !new_rel_ids.contains(&rid) {
                            self.store.delete_relationship(&rid)?;
                        }
                    }
                }
            }
            if let Some(graph) = current {
                // Persist the graph for doctor/startup workspace reporting.
                self.store.meta_set(
                    &meta_key,
                    &serde_json::to_string(&graph).unwrap_or_else(|_| "{}".into()),
                )?;
                for m in &graph.members {
                    let mut e = scc_core::Entity::new(
                        m.id.clone(),
                        scc_core::kinds::PACKAGE,
                        m.name.clone(),
                    );
                    e.attr("path", serde_json::json!(m.root));
                    e.attr("manifest", serde_json::json!(m.manifest));
                    e.attr("ecosystem", serde_json::json!(m.ecosystem));
                    self.store
                        .insert_entity(&e, std::slice::from_ref(&manifest_path))?;
                    let rel = scc_core::Relationship::new(
                        contains_rel_id(&manifest_path, &m.id),
                        repo_entity.clone(),
                        scc_core::predicates::CONTAINS,
                        m.id.clone(),
                        scc_core::Provenance::Extracted,
                    );
                    self.store
                        .insert_relationship(&rel, &manifest_path)?;
                }
                for edge in &graph.edges {
                    let rel = scc_core::Relationship::new(
                        edge_rel_id(&manifest_path, &edge.from, &edge.to),
                        edge.from.clone(),
                        "depends_on",
                        edge.to.clone(),
                        scc_core::Provenance::Extracted,
                    );
                    self.store
                        .insert_relationship(&rel, &manifest_path)?;
                }
            } else if self.store.meta_get(&meta_key)?.is_some() {
                self.store.meta_delete(&meta_key)?;
            }
        }
        Ok(())
    }

    /// Extract and write one config/infra/README/intent file, including
    /// infra relationships and package entrypoint entities. Shared by full
    /// and incremental paths so they cannot drift; returns the parsed
    /// intent document for `.scc/intent.yaml`.
    // trace:exempt reason=internal-detail
    fn write_config_file(
        &self,
        path: &str,
        content: &str,
        revision: &str,
    ) -> Result<(Option<configs::Intent>, bool), IndexError> {
        let mut out = configs::extract_config_file(path, content, &self.store.repo_id);
        let infra = crate::infra::extract_infra_file(path, content, &self.store.repo_id);
        out.entities.extend(infra.entities);
        out.relationships.extend(infra.relationships);
        let intent = out.intent;
        let intent_parse_ok = out.intent_parse_ok;
        if let Some(purpose) = out.readme_purpose {
            self.store.meta_set("purpose", &purpose)?;
        }
        let _writer = write::Writer::new(&self.store, &self.store.repo_id, revision);
        let source = path.to_string();
        for e in out.entities {
            self.store.insert_entity(&e, std::slice::from_ref(&source))?;
        }
        for (rel, src) in out.relationships {
            self.store.insert_relationship(&rel, &src)?;
        }
        for ep in out.entrypoints {
            let mut se = scc_core::Entity::new(
                scc_core::entity_id(
                    &self.store.repo_id,
                    kinds::SYMBOL,
                    &format!("{path}/{}", ep.symbol),
                ),
                kinds::SYMBOL,
                ep.symbol.clone(),
            );
            se.attr("entrypoints", serde_json::json!([ep.kind]));
            se.attr("file", serde_json::json!(path));
            self.store.insert_entity(&se, std::slice::from_ref(&source))?;
        }
        Ok((intent, intent_parse_ok))
    }

    pub fn config(&self) -> &Config {
        &self.config
    }
    pub fn index(&self) -> Result<IndexReport, IndexError> {
        // Binding-keyed store identities changed the extracted entity shape;
        // force one re-extraction of unchanged code files on upgraded DBs so
        // old label-keyed stores do not survive beside the new identities.
        const STORE_BINDING_IDENTITY_VERSION: &str = "2";
        let force_store_reextract = self
            .store
            .meta_get("store_binding_identity_version")?
            .as_deref()
            != Some(STORE_BINDING_IDENTITY_VERSION);
        // Upgrade pre-fix caller->configuration rows (including unchanged
        // files skipped by the incremental writer) before scanning.
        configrefs::migrate_legacy_configured_by(&self.store)
            .map_err(IndexError::ConfigRefs)?;
        let (scanned, scan_stats) = scan::scan_repo_with_stats(&self.store.root, &self.config.index)?;
        self.store.meta_set(
            "scan_stats",
            &serde_json::to_string(&scan_stats).unwrap_or_else(|_| "{}".into()),
        )?;
        let existing: HashMap<String, String> = self
            .store
            .all_files()?
            .into_iter()
            .map(|(p, h, _l, _k, _s)| (p, h))
            .collect();
        // Scanner semantics changed: reprocess every file once so stale
        // configuration-reference entities and FTS rows (including values
        // leaked by older scanners) are purged even when hashes match.
        let configrefs_stale = self
            .store
            .meta_get("configrefs_version")?
            .as_deref()
            != Some(configrefs::SCANNER_VERSION);
        if configrefs_stale {
            self.store.purge_orphan_entity_fts()?;
        }

        let mut changed: Vec<ScannedFile> = Vec::new();
        let mut added: Vec<ScannedFile> = Vec::new();
        let mut removed: Vec<String> = Vec::new();
        for f in &scanned {
            match existing.get(&f.path) {
                Some(h) if *h == f.hash && !configrefs_stale => {}
                Some(_) => changed.push(f.clone()),
                None => added.push(f.clone()),
            }
        }
        for p in existing.keys() {
            if !scanned.iter().any(|f| &f.path == p) {
                removed.push(p.clone());
            }
        }
        if force_store_reextract {
            for f in &scanned {
                if extracts_code_id(f.language.as_str())
                    && existing.contains_key(&f.path)
                    && !changed.iter().any(|c| c.path == f.path)
                {
                    changed.push(f.clone());
                }
            }
        }

        let started = Instant::now();
        let mut report = IndexReport {
            revision: String::new(),
            scanned: scanned.len(),
            changed: changed.len() + added.len(),
            added: added.len(),
            removed: removed.len(),
            scan_stats: scan_stats.clone(),
            ..Default::default()
        };

        let git_info = git::resolve_git(&self.store.root);
        let remote_public = git_info
            .remote_url
            .as_deref()
            .map(scc_core::identity::strip_remote_credentials)
            .unwrap_or_default();
        self.store.meta_set("remote_url", &remote_public)?;
        self.store.meta_set("revision", &git_info.revision)?;

        if existing.is_empty() && removed.is_empty() && changed.is_empty() && added.is_empty() {
            // cold index path below handles empty scans
        }

        let snapshot_id = self
            .store
            .begin_snapshot(&git_info.revision, git_info.branch.as_deref())?;

        // repository entity (subject of package/workspace contains edges)
        let repo_entity = scc_core::Entity::new(
            format!("repo://{}", self.store.repo_id),
            scc_core::kinds::SYSTEM,
            self.store.repo_name.clone(),
        );
        self.store.insert_entity(&repo_entity, &[])?;

        // Hash-unchanged importers/callers still hold type-narrowed CALLS
        // into changed files. Collect them before purge so incremental ≡ cold.
        let scanned_by_path: HashMap<String, ScannedFile> = scanned
            .iter()
            .map(|f| (f.path.clone(), f.clone()))
            .collect();
        let mut seeds: Vec<String> = Vec::new();
        seeds.extend(changed.iter().map(|f| f.path.clone()));
        seeds.extend(added.iter().map(|f| f.path.clone()));
        seeds.extend(removed.iter().cloned());
        let cascade = self.with_dependents(&seeds)?;

        // ---- removal ----
        for p in &removed {
            self.store.purge_path(p)?;
            self.store.delete_file(p)?;
        }

        // changed + added keep scan order (shared-entity last-write is
        // order-sensitive). Hash-unchanged importers/callers append after.
        // Stored-bad rows (inventoried as unreadable, facts never
        // extracted) re-enter the extract loop every index: without this
        // seed a file that becomes valid UTF-8 again would never be
        // re-extracted (hash-unchanged means neither `changed` nor
        // `added`). Reading it now also heals a stale failed entry when
        // the bytes decode again — the loop simply succeeds.
        let removed_set: HashSet<&str> = removed.iter().map(|s| s.as_str()).collect();
        let failed_known: std::collections::HashSet<String> =
            load_index_failures(&self.store).into_iter().map(|f| f.path).collect();
        let mut to_process: Vec<ScannedFile> = changed;
        to_process.append(&mut added);
        let mut seen: HashSet<String> = to_process.iter().map(|f| f.path.clone()).collect();
        for p in &cascade {
            if seen.contains(p) || removed_set.contains(p.as_str()) {
                continue;
            }
            if let Some(f) = scanned_by_path.get(p) {
                seen.insert(p.clone());
                to_process.push(f.clone());
            }
        }
        for f in &scanned {
            if failed_known.contains(&f.path)
                && !removed_set.contains(f.path.as_str())
                && seen.insert(f.path.clone())
            {
                to_process.push(f.clone());
            }
        }

        // Build symbol index: stored symbols for untouched files + fresh
        // extraction for changed ones.
        let mut index = SymbolIndex::new(&self.store.repo_id);
        let touched: HashSet<&str> = to_process.iter().map(|f| f.path.as_str()).collect();
        for (path, _h, lang, _kind, _size) in self.store.all_files()? {
            if touched.contains(path.as_str()) {
                continue;
            }
            if extracts_code_id(&lang) {
                let syms = self.load_symbols(&path)?;
                index.add_file(&path, &syms);
                index.set_class_bases(&path, &self.load_class_bases(&path, &syms)?);
            }
        }

        // Single-read invariant (§18): each file is read ONCE per phase, in
        // the extract loop below. `content` travels with the extraction so
        // the write and config passes never re-read (and never hash a
        // second, possibly newer, byte representation).
        let mut extracted: BTreeMap<String, ExtractedEntry> = BTreeMap::new();
        for f in &to_process {
            let path = &f.path;
            let full = self.store.root.join(path);
            let content = match std::fs::read(&full) {
                Ok(bytes) => match String::from_utf8(bytes) {
                    Ok(text) => text,
                    Err(_) => {
                        report.failed += 1;
                        report.failed_files.push(FailedFile {
                            path: path.clone(),
                            reason: "unreadable as UTF-8".into(),
                        });
                        self.store.upsert_file(
                            path,
                            &f.hash,
                            f.language.as_str(),
                            f.kind.as_str(),
                            f.size,
                        )?;
                        continue;
                    }
                },
                Err(_) => {
                    // Vanished mid-index (or a transient read error):
                    // record the inventory row with the scan hash so
                    // freshness scan-diff stays closed (scan set ==
                    // inventory set). No facts are extracted; the skip is
                    // counted and named, never silent.
                    report.failed += 1;
                    report.failed_files.push(FailedFile {
                        path: path.clone(),
                        reason: "vanished mid-index (read error)".into(),
                    });
                    self.store.upsert_file(
                        path,
                        &f.hash,
                        f.language.as_str(),
                        f.kind.as_str(),
                        f.size,
                    )?;
                    continue;
                }
            };
            let mut ef = self.extract(f, &content);
            merge_plugin_extraction(&self.active_plugins, f, &content, &mut ef)
                .map_err(IndexError::Plugins)?;
            let cfg_hits = configrefs::scan_config_refs(&content, f.language.as_str());
            let fail_hits = failures::scan_failures(&content, f.language.as_str());
            index.add_file(path, &ef.symbols);
            index.set_type_binds(path, &ef.type_binds);
            index.set_fn_binds(path, &ef.fn_binds);
            index.set_class_bases(path, &ef.class_bases);
            extracted.insert(path.clone(), (f.clone(), ef, content, cfg_hits, fail_hits));
        }

        // ---- resolution + writing ----
        // Purge each changed file's previous facts BEFORE re-extracting:
        // without this, a re-extracted file whose import targets changed
        // keeps stale edges to removed entities (docs/DATA_STRATEGY.md §6
        // invalidation cascade). Mirrors index_paths().
        for path in extracted.keys() {
            self.store.purge_path(path)?;
        }
        // Quality map: loaded once, patched per file, saved once below.
        // One commit for the whole write phase: the outer batch makes the
        // per-file batch_write calls below savepoint-nested (one fsync
        // total), with per-file rollback intact via nest(). FULL fsync
        // durability is preserved — batching removes commits, not fsyncs.
        let mut quality_map = load_quality_files(&self.store);
        self.store.batch_begin()?;
        let phase: Result<(), IndexError> = (|| {
        for (path, (f, ef, content, cfg_hits, fail_hits)) in &extracted {
            let file = SourceFile::new(path.clone(), String::new()); // content re-read below
            let _ = file;
            let lang = f.language;
            let mut resolved_imports: Vec<ResolvedImport> = Vec::new();
            let mut resolved_calls = Vec::new();
            if extracts_code(lang) {
                resolved_imports = index.resolved_imports(path, &ef.imports);
                resolved_calls = resolve::resolve_calls(
                    path,
                    &ef.calls,
                    &ef.symbols,
                    &resolved_imports,
                    &index,
                    &self.store.repo_id,
                );
            }
            let writer = write::Writer::new(&self.store, &self.store.repo_id, &git_info.revision);
            // Single-read invariant (§18): `content` is the extract loop's
            // canonical text; the hash above is the scan-time blake3 over
            // raw bytes. Never re-read here.
            self.store.batch_write(|| {
                writer.write_source(path, &f.hash, ef, &resolved_imports, &resolved_calls, &index)?;
                record_file_quality(&mut quality_map, path, f.language, &resolved_calls);
                self.store
                    .upsert_file(path, &f.hash, f.language.as_str(), f.kind.as_str(), f.size)?;
                configrefs::apply_config_refs(
                    &self.store,
                    path,
                    f.language.as_str(),
                    content,
                    cfg_hits.clone(),
                )
                .map_err(IndexError::ConfigRefs)?;
                failures::apply_failures(&self.store, path, f.language.as_str(), fail_hits.clone())
                    .map_err(IndexError::Failures)?;
                Ok::<(), IndexError>(())
            })?;
            report.indexed += 1;
        }
        Ok(())
        })();
        match phase {
            Ok(()) => self.store.batch_end()?,
            Err(e) => { self.store.batch_abort(); return Err(e); }
        }
        save_quality_files(&self.store, &quality_map)?;
        // tested_by edges derived from changed files must be relinked
        let changed_list: Vec<String> = to_process.iter().map(|f| f.path.clone()).collect();
        self.relink_tests_for(&changed_list, &git_info.revision)?;

        // ---- config extraction (env, compose, package.json, intent, readme) ----
        let mut intent: Option<configs::Intent> = None;
        let mut intent_parsed_ok = false;
        for (path, (f, _ef, content, _cfg, _fail)) in &extracted {
            let lang = f.language;
            if matches!(
                lang,
                Language::Env
                    | Language::Json
                    | Language::Yaml
                    | Language::Dockerfile
                    | Language::Terraform
            ) || lang.is_config_extract()
                || path == ".scc/intent.yaml"
                || is_readme(path)
            {
                let (parsed, parsed_ok) =
                    self.write_config_file(path, content, &git_info.revision)?;
                if path == ".scc/intent.yaml" {
                    intent = parsed;
                    intent_parsed_ok = parsed_ok;
                }
            }
        }

        // ---- workspace members (audit item 4): glob-expand JS workspace
        // patterns against the scanned inventory, then emit member PACKAGE
        // entities + DEPENDS_ON edges. One repo, one store; packages are
        // semantic children (repo CONTAINS package).
        self.emit_workspace_members(&scanned)?;

        // intent claims: replace only when intent.yaml parsed successfully
        // or was removed; an unrelated index or a malformed edit must not
        // wipe persisted claims.
        let intent_removed = removed.iter().any(|p| p == ".scc/intent.yaml");
        if intent_parsed_ok || intent_removed {
            let claims = if intent_parsed_ok {
                match &intent {
                    Some(i) => configs::intent_claims(i, &self.store.repo_id),
                    None => Vec::new(),
                }
            } else {
                Vec::new()
            };
            self.store.replace_intent_claims(&claims)?;
        }

        // No-change gate (profiler receipt 2026-09-21: mentions + bridges
        // re-derive identical rows on every index — a full md x entity match
        // plus deletes+reinserts of byte-identical DECLARED_AS edges).
        // Mentions are f(md contents, entity names); bridges f(contracts,
        // symbols); BM25 stats f(entity corpus) — all inputs hash-identical
        // when nothing was processed and nothing removed, so the stored rows
        // already equal the recompute. The gate needs BOTH: a removal purges
        // facts other md files' mentions may reference.
        let recompute_derived = !(removed.is_empty() && to_process.is_empty());
        if recompute_derived {
            apply_doc_mentions(&self.store)?;
            bridges::link_rpc_bridges(&self.store)?;
        }

        if configrefs_stale {
            self.store
                .meta_set("configrefs_version", configrefs::SCANNER_VERSION)?;
        }
        self.store.finish_snapshot(snapshot_id, report.indexed)?;
        self.store
            .meta_set("store_binding_identity_version", STORE_BINDING_IDENTITY_VERSION)?;
        self.store.cache_clear()?;
        // Revision recording happens in the caller AFTER recompile: the
        // revision must include derived facts (components, boundaries,
        // flows), which only exist post-recompile. Recording here would
        // leave history systematically one recompile behind.
        report.analysis_quality = persist_analysis_quality(&self.store)?;
        if recompute_derived {
            persist_bm25_corpus(
                &self.store,
                self.config.context.include_low_confidence_inference,
            )?;
        }
        report.mutated = report.changed > 0 || report.removed > 0;
        report.duration_ms = started.elapsed().as_millis() as u64;
        debug_assert_eq!(report.failed, report.failed_files.len());
        persist_index_failures(&self.store, &report.failed_files)?;
        reconcile_scan_stats(&self.store, &mut report.scan_stats, report.failed)?;
        Ok(report)
    }

    fn extract(&self, f: &ScannedFile, content: &str) -> ExtractedFile {
        let file = SourceFile::new(f.path.clone(), content.to_string());
        match f.language {
            Language::Python if self.config.language_enabled(Language::Python) => {
                self.python.extract(&file)
            }
            Language::Go if self.config.language_enabled(Language::Go) => self.go.extract(&file),
            Language::TypeScript | Language::JavaScript
                if self.config.language_enabled(Language::TypeScript) =>
            {
                self.typescript.extract(&file)
            }
            Language::Java if self.config.language_enabled(Language::Java) => {
                self.java.extract(&file)
            }
            Language::Rust if self.config.language_enabled(Language::Rust) => {
                self.rust.extract(&file)
            }
            Language::C if self.config.language_enabled(Language::C) => self.c.extract(&file),
            Language::Cpp if self.config.language_enabled(Language::Cpp) => self.cpp.extract(&file),
            _ => ExtractedFile::default(),
        }
    }



    // trace:exempt reason=internal-detail
    fn load_symbols(&self, path: &str) -> Result<Vec<model::Symbol>, scc_store::StoreError> {
        let rows = self.store.symbols_in_file(path)?;
        Ok(rows
            .into_iter()
            .map(
                |(_id, name, kind, sig, sl, el, exported, docstring)| model::Symbol {
                    name,
                    kind: match kind.as_str() {
                        "function" => model::SymbolKind::Function,
                        "method" => model::SymbolKind::Method,
                        "class" => model::SymbolKind::Class,
                        "interface" => model::SymbolKind::Interface,
                        "type" => model::SymbolKind::Type,
                        "const" => model::SymbolKind::Const,
                        "enum" => model::SymbolKind::Enum,
                        _ => model::SymbolKind::Module,
                    },
                    signature: sig,
                    decl_header: None,
                    start_line: sl,
                    end_line: el,
                    exported,
                    docstring,
                    parent: None,
                },
            )
            .collect())
    }

    fn load_class_bases(
        &self,
        path: &str,
        symbols: &[model::Symbol],
    ) -> Result<Vec<(String, Vec<String>)>, scc_store::StoreError> {
        let mut out: Vec<(String, Vec<String>)> = Vec::new();
        for s in symbols {
            if !matches!(
                s.kind,
                model::SymbolKind::Class | model::SymbolKind::Interface | model::SymbolKind::Type
            ) {
                continue;
            }
            let id = scc_core::symbol_id(&self.store.repo_id, path, &s.name);
            let Some(e) = self.store.get_entity(&id)? else {
                continue;
            };
            let Some(arr) = e.attributes.get("class_bases").and_then(|v| v.as_array()) else {
                continue;
            };
            let mut bases: Vec<String> = arr
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
            bases.sort();
            bases.dedup();
            if !bases.is_empty() {
                out.push((s.name.clone(), bases));
            }
        }
        Ok(out)
    }

    /// Refresh specific paths (watch events / post-edit). Unknown paths are
    /// ignored. Returns the number of files re-indexed.
    pub fn refresh_paths(&self, paths: &[String]) -> Result<IndexReport, IndexError> {
        if self.store.meta_get("configrefs_version")?.as_deref()
            != Some(configrefs::SCANNER_VERSION)
        {
            return self.index();
        }
        // Migrate legacy configured_by rows even when the refresh is a no-op:
        // unchanged files never reach apply_config_refs.
        configrefs::migrate_legacy_configured_by(&self.store)
            .map_err(IndexError::ConfigRefs)?;
        let (scanned_vec, scan_stats) =
            scan::scan_repo_with_stats(&self.store.root, &self.config.index)?;
        self.store.meta_set(
            "scan_stats",
            &serde_json::to_string(&scan_stats).unwrap_or_else(|_| "{}".into()),
        )?;
        let scanned: HashMap<String, ScannedFile> = scanned_vec
            .into_iter()
            .map(|f| (f.path.clone(), f))
            .collect();
        let git_info = git::resolve_git(&self.store.root);
        self.store.meta_set("revision", &git_info.revision)?;
        let snapshot_id = self
            .store
            .begin_snapshot(&git_info.revision, git_info.branch.as_deref())?;

        // repository entity (subject of package/workspace contains edges)
        let repo_entity = scc_core::Entity::new(
            format!("repo://{}", self.store.repo_id),
            scc_core::kinds::SYSTEM,
            self.store.repo_name.clone(),
        );
        self.store.insert_entity(&repo_entity, &[])?;
        let started = Instant::now();

        let mut changed_paths: Vec<String> = Vec::new();
        let mut deleted_paths: Vec<String> = Vec::new();
        for p in paths {
            let p = p.trim_start_matches("./");
            let p = p.trim_start_matches('/');
            if p.is_empty()
                || p == ".scc"
                || (p.starts_with(".scc/") && p != ".scc/intent.yaml")
            {
                continue;
            }
            match scanned.get(p) {
                Some(f) => {
                    // verify hash actually changed
                    let old = self.store.file(p)?;
                    if old.map(|(h, _, _, _)| h == f.hash).unwrap_or(false) {
                        continue;
                    }
                    changed_paths.push(f.path.clone());
                }
                None => {
                    // deleted or ignored: collect before purge so importers
                    // of the removed file can be re-resolved.
                    if self.store.file(p)?.is_some() {
                        deleted_paths.push(p.to_string());
                    }
                }
            }
        }
        // C1b pre-purge ownership snapshot: map every file that is about
        // to be purged (changed + deleted) to its current owning
        // component(s) while the previous generation's CONTAINS edges still
        // exist. Post-purge the edges are gone and ownership is unknowable.
        let mut owners: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        {
            let mut comp_files: std::collections::HashMap<String, Vec<String>> =
                std::collections::HashMap::new();
            if let Ok(rels) = self.store.all_relationships() {
                for r in &rels {
                    if r.predicate == scc_core::predicates::CONTAINS {
                        comp_files.entry(r.subject.clone()).or_default().push(r.object.clone());
                    }
                }
            }
            // component ids are the subjects that are components: match by
            // checking the subject looks like a component id.
            let mut probe: Vec<String> = changed_paths.to_vec();
            probe.extend(deleted_paths.iter().cloned());
            for f in &probe {
                let file_id = scc_core::entity_id(&self.store.repo_id, kinds::FILE, f);
                for (subj, objs) in &comp_files {
                    if !subj.contains("/component/") {
                        continue;
                    }
                    if objs.iter().any(|o| o == f || o == &file_id) {
                        owners.insert(subj.clone());
                    }
                }
            }
        }
        let deleted_cascade = self.with_dependents(&deleted_paths)?;
        let workspace_dirty = self.store.meta_get("workspace_dirty")?.is_some();
        let has_source_work = !changed_paths.is_empty() || !deleted_paths.is_empty();
        if has_source_work {
            // Persist the retry marker before mutating file hashes: if
            // workspace reconciliation fails, the next no-op refresh still
            // re-runs it instead of accepting an incomplete workspace graph.
            self.store.meta_set("workspace_dirty", "1")?;
        }
        let mut quality_map = load_quality_files(&self.store);
        for p in &deleted_paths {
            self.store.purge_path(p)?;
            self.store.delete_file(p)?;
            drop_file_quality(&mut quality_map, p);
        }
        if deleted_paths.iter().any(|p| p == ".scc/intent.yaml") {
            self.store.replace_intent_claims(&[])?;
        }
        save_quality_files(&self.store, &quality_map)?;
        for d in deleted_cascade {
            if scanned.contains_key(&d) && !changed_paths.contains(&d) {
                changed_paths.push(d);
            }
        }
        if changed_paths.is_empty() && deleted_paths.is_empty() {
            let mut ws_mutated = false;
            if workspace_dirty {
                // Retry of a prior refresh whose workspace emission failed.
                let mut all_paths: Vec<String> = scanned.keys().cloned().collect();
                all_paths.sort();
                self.emit_workspace_members_for_paths(&all_paths)?;
                self.store.meta_delete("workspace_dirty")?;
                ws_mutated = true;
            }
            self.store.finish_snapshot(snapshot_id, 0)?;
            // No-op watch tick: carry the snapshot forward so `failed`
            // stays stable between real refreshes, pruning entries that
            // vanished from the scan (deleted/ignored/unsupported) so a
            // deleted bad.py stops being reported after a re-index.
            let carried: Vec<FailedFile> = load_index_failures(&self.store)
                .into_iter()
                .filter(|f| scanned.contains_key(&f.path))
                .collect();
            persist_index_failures(&self.store, &carried)?;
            let mut report = IndexReport {
                revision: git_info.revision,
                mutated: ws_mutated,
                scan_stats,
                ..Default::default()
            };
            if ws_mutated {
                report.affected_files = scanned
                    .keys()
                    .filter(|p| p.as_str() == "package.json" || p.ends_with("/package.json"))
                    .cloned()
                    .collect();
            }
            report.failed = carried.len();
            report.failed_files = carried;
            reconcile_scan_stats(&self.store, &mut report.scan_stats, report.failed)?;
            return Ok(report);
        }

        let mut report = self.index_paths(&changed_paths, &scanned, &git_info.revision)?;
        let mut all_paths: Vec<String> = scanned.keys().cloned().collect();
        all_paths.sort();
        self.emit_workspace_members_for_paths(&all_paths)?;
        self.store.meta_delete("workspace_dirty")?;
        self.store.finish_snapshot(snapshot_id, report.indexed)?;
        self.store.cache_clear()?;
        // Revision recording happens in the caller AFTER recompile: the
        // revision must include derived facts (components, boundaries,
        // flows), which only exist post-recompile. Recording here would
        // leave history systematically one recompile behind.
        report.revision = git_info.revision;
        report.mutated = true;
        // C1b closure seed: every source file whose facts may have changed
        // (changed + deleted + dependent cascade). Sorted for determinism.
        let mut affected: std::collections::BTreeSet<String> = changed_paths.iter().cloned().collect();
        for d in &deleted_paths {
            affected.insert(d.clone());
        }
        report.affected_files = affected.into_iter().collect();
        report.affected_components = owners.into_iter().collect();
        report.duration_ms = started.elapsed().as_millis() as u64;
        report.scan_stats = scan_stats;
        // A merged-in older failure still extracts nothing: keep it out of
        // the scan `indexed` bucket exactly like the cold path does, so
        // `scan_stats` agrees with `index_failures` after a refresh.
        reconcile_scan_stats(&self.store, &mut report.scan_stats, report.failed)?;
        Ok(report)
    }

    fn index_paths(
        &self,
        changed_paths: &[String],
        scanned: &HashMap<String, ScannedFile>,
        revision: &str,
    ) -> Result<IndexReport, IndexError> {
        let mut report = IndexReport::default();
        let mut paths: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for p in changed_paths {
            if scanned.contains_key(p) && seen.insert(p.clone()) {
                paths.push(p.clone());
            }
        }
        for d in self.with_dependents(changed_paths)? {
            if scanned.contains_key(&d) && seen.insert(d.clone()) {
                paths.push(d);
            }
        }
        let mut index = SymbolIndex::new(&self.store.repo_id);
        let touched: HashSet<&str> = paths.iter().map(|s| s.as_str()).collect();
        for (path, _h, lang, _kind, _size) in self.store.all_files()? {
            if touched.contains(path.as_str()) {
                continue;
            }
            if extracts_code_id(&lang) {
                let syms = self.load_symbols(&path)?;
                index.add_file(&path, &syms);
                index.set_class_bases(&path, &self.load_class_bases(&path, &syms)?);
            }
        }

        let mut extracted: BTreeMap<String, ExtractedEntry> = BTreeMap::new();
        for p in &paths {
            let Some(f) = scanned.get(p) else { continue };
            let full = self.store.root.join(p);
            let content = match std::fs::read(&full) {
                Ok(bytes) => match String::from_utf8(bytes) {
                    Ok(text) => text,
                    Err(_) => {
                        report.failed += 1;
                        report.failed_files.push(FailedFile {
                            path: p.clone(),
                            reason: "unreadable as UTF-8".into(),
                        });
                        self.store.upsert_file(
                            p,
                            &f.hash,
                            f.language.as_str(),
                            f.kind.as_str(),
                            f.size,
                        )?;
                        continue;
                    }
                },
                Err(_) => {
                    report.failed += 1;
                    report.failed_files.push(FailedFile {
                        path: p.clone(),
                        reason: "vanished mid-index (read error)".into(),
                    });
                    self.store.upsert_file(
                        p,
                        &f.hash,
                        f.language.as_str(),
                        f.kind.as_str(),
                        f.size,
                    )?;
                    continue;
                }
            };
            self.store.purge_path(p)?;
            let mut ef = self.extract(f, &content);
            merge_plugin_extraction(&self.active_plugins, f, &content, &mut ef)
                .map_err(IndexError::Plugins)?;
            let cfg_hits = configrefs::scan_config_refs(&content, f.language.as_str());
            let fail_hits = failures::scan_failures(&content, f.language.as_str());
            index.add_file(p, &ef.symbols);
            index.set_type_binds(p, &ef.type_binds);
            index.set_fn_binds(p, &ef.fn_binds);
            index.set_class_bases(p, &ef.class_bases);
            extracted.insert(p.clone(), (f.clone(), ef, content, cfg_hits, fail_hits));
        }

        // Quality map: loaded once, patched per file, saved once below —
        // never deserialize/re-serialize the metadata blob per file.
        // One commit for the whole write phase (same as index() above).
        let mut quality_map = load_quality_files(&self.store);
        self.store.batch_begin()?;
        let phase: Result<(), IndexError> = (|| {
        for (path, (f, ef, content, cfg_hits, fail_hits)) in &extracted {
            let mut resolved_imports: Vec<ResolvedImport> = Vec::new();
            let mut resolved_calls = Vec::new();
            if extracts_code(f.language) {
                resolved_imports = index.resolved_imports(path, &ef.imports);
                resolved_calls = resolve::resolve_calls(
                    path,
                    &ef.calls,
                    &ef.symbols,
                    &resolved_imports,
                    &index,
                    &self.store.repo_id,
                );
            }
            let writer = write::Writer::new(&self.store, &self.store.repo_id, revision);
            // Single-read invariant (§18): `content` is the extract loop's
            // canonical text; hash is the scan-time blake3 over raw bytes.
            self.store.batch_write(|| {
                writer.write_source(path, &f.hash, ef, &resolved_imports, &resolved_calls, &index)?;
                record_file_quality(&mut quality_map, path, f.language, &resolved_calls);
                self.store
                    .upsert_file(path, &f.hash, f.language.as_str(), f.kind.as_str(), f.size)?;
                configrefs::apply_config_refs(
                    &self.store,
                    path,
                    f.language.as_str(),
                    content,
                    cfg_hits.clone(),
                )
                .map_err(IndexError::ConfigRefs)?;
                failures::apply_failures(&self.store, path, f.language.as_str(), fail_hits.clone())
                    .map_err(IndexError::Failures)?;
                Ok::<(), IndexError>(())
            })?;
            report.indexed += 1;
        }
        Ok(())
        })();
        match phase {
            Ok(()) => self.store.batch_end()?,
            Err(e) => { self.store.batch_abort(); return Err(e); }
        }
        save_quality_files(&self.store, &quality_map)?;

        // config extraction for changed config files
        let mut intent: Option<configs::Intent> = None;
        let mut intent_parsed_ok = false;
        for (path, (f, _ef, content, _cfg, _fail)) in &extracted {
            if f.language.is_config_extract() || path == ".scc/intent.yaml" || is_readme(path) {
                let (parsed, parsed_ok) = self.write_config_file(path, content, revision)?;
                if path == ".scc/intent.yaml" {
                    intent = parsed;
                    intent_parsed_ok = parsed_ok;
                }
            }
        }
        if intent_parsed_ok {
            let claims = match &intent {
                Some(i) => configs::intent_claims(i, &self.store.repo_id),
                None => Vec::new(),
            };
            self.store.replace_intent_claims(&claims)?;
        }
        // tested_by edges derived from changed files must be relinked
        self.relink_tests_for(&paths, revision)?;
        apply_doc_mentions(&self.store)?;
        bridges::link_rpc_bridges(&self.store)?;
        report.analysis_quality = persist_analysis_quality(&self.store)?;
        persist_bm25_corpus(
            &self.store,
            self.config.context.include_low_confidence_inference,
        )?;
        // Refresh sees only its changed paths: merge into the persisted
        // snapshot (drop healed + vanished entries, keep older ones) so a
        // watch-triggered refresh never wipes failures it didn't re-read.
        // `failed` is the snapshot size, matching `failed_files.len()`.
        let healed: std::collections::BTreeSet<String> = extracted.keys().cloned().collect();
        let merged = merge_index_failures(&self.store, scanned, &healed, &report.failed_files)?;
        report.failed = merged.len();
        report.failed_files = merged;
        debug_assert_eq!(report.failed, report.failed_files.len());
        Ok(report)
    }

    /// True when the index exists (has a complete snapshot).
    pub fn is_indexed(&self) -> Result<bool, scc_store::StoreError> {
        Ok(self.store.snapshot_status()?.is_some())
    }

    /// `seeds` plus files that IMPORT or CALL into them. Must run before
    /// `purge_path` so incoming edges still exist. Type-narrowed CALLS live
    /// on the caller; refreshing only the callee would leave them stale.
    // trace:v1 id=impl.scc.index.invalidation-cascade work=WORK-phase-7-of-scc-x-ripwire-lessons-1-one-hop-type-narrowing-from-unique satisfies=REQ-implement-phase-7-of-scc-x-ripwire-lessons-1-one-hop-type-narrowing
    fn with_dependents(&self, seeds: &[String]) -> Result<Vec<String>, IndexError> {
        let mut out: BTreeSet<String> = seeds.iter().cloned().collect();
        for p in seeds {
            for d in self.store.paths_depending_on(p)? {
                out.insert(d);
            }
        }
        Ok(out.into_iter().collect())
    }

    /// Re-link `tested_by` edges for every test file whose imports reach one
    /// of `changed_paths`: those edges were derived from the imported file's
    /// symbols and must be invalidated when it changes (docs/TEST_PLAN.md §7).
    fn relink_tests_for(&self, changed_paths: &[String], revision: &str) -> Result<(), IndexError> {
        if changed_paths.is_empty() {
            return Ok(());
        }
        let changed: HashSet<&str> = changed_paths.iter().map(|s| s.as_str()).collect();
        let mut index = SymbolIndex::new(&self.store.repo_id);
        for (path, _h, lang, _kind, _size) in self.store.all_files()? {
            if extracts_code_id(&lang) {
                let syms = self.load_symbols(&path)?;
                index.add_file(&path, &syms);
                index.set_class_bases(&path, &self.load_class_bases(&path, &syms)?);
            }
        }
        let test_files: Vec<String> = self
            .store
            .all_files()?
            .into_iter()
            .filter(|(_, _, _, kind, _)| kind == "test")
            .map(|(p, _, _, _, _)| p)
            .collect();
        let writer = write::Writer::new(&self.store, &self.store.repo_id, revision);
        for tf in test_files {
            let imports = self.store.imports_in_file(&tf)?;
            if imports.is_empty() {
                continue;
            }
            let resolved: Vec<ResolvedImport> = {
                let imps: Vec<model::Import> = imports
                    .iter()
                    .map(|(module, names, line, _typ)| model::Import {
                        module: module.clone(),
                        names: names.clone(),
                        line: *line,
                        r#type: model::ImportType::Module,
                    })
                    .collect();
                index.resolved_imports(&tf, &imps)
            };
            let touches_changed = resolved.iter().any(|ri| match &ri.target {
                resolve::ImportTarget::Internal { file, .. } => changed.contains(file.as_str()),
                _ => false,
            });
            if !touches_changed {
                continue;
            }
            // drop the stale edges, then relink
            let stale = self
                .store
                .relationship_ids_with_source(&tf, scc_core::predicates::TESTED_BY)?;
            for id in stale {
                self.store.delete_relationship(&id)?;
            }
            let tests = self
                .store
                .tests()?
                .into_iter()
                .filter(|(_, _, file, _, _)| file == &tf)
                .map(|(_, name, _, kind, symbol)| model::Test {
                    name,
                    symbol,
                    kind: if kind == "integration" {
                        model::TestKind::Integration
                    } else {
                        model::TestKind::Unit
                    },
                    line: 0,
                })
                .collect::<Vec<_>>();
            let ef = model::ExtractedFile {
                tests,
                ..Default::default()
            };
            writer.link_tests(&tf, &ef, &resolved)?;
        }
        Ok(())
    }
}

fn is_readme(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.eq_ignore_ascii_case("readme.md") || name.eq_ignore_ascii_case("readme")
}

fn extracts_code(lang: Language) -> bool {
    extracts_code_id(lang.as_str())
}

fn extracts_code_id(lang: &str) -> bool {
    scc_core::language_by_id(lang)
        .map(|c| c.extractor)
        .unwrap_or(false)
}

/// Per-file gauges live in store meta, not FILE entity attributes, so
/// System IR export stays incremental≡cold. The map is patched for
/// changed paths and folded into `analysis_quality`.
const META_QUALITY: &str = "analysis_quality";
const META_QUALITY_FILES: &str = "analysis_quality_files";

fn load_quality_files(store: &Store) -> BTreeMap<String, scc_core::AnalysisQuality> {
    store
        .meta_get(META_QUALITY_FILES)
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_quality_files(
    store: &Store,
    map: &BTreeMap<String, scc_core::AnalysisQuality>,
) -> Result<(), IndexError> {
    let json = serde_json::to_string(map).unwrap_or_else(|_| "{}".to_string());
    store.meta_set(META_QUALITY_FILES, &json)?;
    Ok(())
}

/// Record one file's gauges into the in-memory map. Callers load the map
/// once per phase and save once at completion — never deserialize /
/// re-serialize the metadata blob per file (O(n²) on large repos).
fn record_file_quality(
    map: &mut BTreeMap<String, scc_core::AnalysisQuality>,
    path: &str,
    lang: Language,
    calls: &[resolve::ResolvedCall],
) {
    let mut q = resolve::quality_from_calls(calls);
    match scc_core::language_by_id(lang.as_str()).map(|c| c.tier) {
        Some(scc_core::LanguageTier::IndexSearch) | None => {
            q.files.unsupported = 1;
        }
        Some(_) => {
            q.files.parsed = 1;
        }
    }
    map.insert(path.to_string(), q);
}

// trace:v1 id=impl.crates-scc-indexer-src-lib.drop-file-quality work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
fn drop_file_quality(map: &mut BTreeMap<String, scc_core::AnalysisQuality>, path: &str) {
    map.remove(path);
}

/// Store-meta key carrying the failed-file list for `scc status` (paths +
/// reasons, index-time snapshot). Cleared on every index, even when empty.
const META_INDEX_FAILURES: &str = "index_failures";

// trace:v1 id=impl.scc.index.persist-failures work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-NX53P4B7
fn persist_index_failures(store: &Store, failed: &[FailedFile]) -> Result<(), IndexError> {
    let json = serde_json::to_string(failed).unwrap_or_else(|_| "[]".to_string());
    store.meta_set(META_INDEX_FAILURES, &json)?;
    Ok(())
}

/// Read back the persisted failed-file list (index-time snapshot; the
/// working tree may have changed since).
pub fn load_index_failures(store: &Store) -> Vec<FailedFile> {
    store
        .meta_get(META_INDEX_FAILURES)
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Failed files extracted no facts, but the scan counted them as `indexed`
/// (scan reads bytes; extraction needs UTF-8 text). Move them into their
/// own `failed` bucket so `discovered == indexed + failed + ignored +
/// unsupported + oversized + unreadable` holds on the printed line.
fn reconcile_scan_stats(
    store: &Store,
    stats: &mut scan::ScanStats,
    failed: usize,
) -> Result<(), IndexError> {
    let failed = failed as u64;
    let moved = failed.min(stats.indexed);
    stats.indexed -= moved;
    // The store itself is the reader of last resort: this keeps the
    // meta row and the report's struct in agreement whichever outlives
    // which process crash window.
    store.meta_set(
        "scan_stats",
        &serde_json::to_string(&*stats).unwrap_or_else(|_| "{}".into()),
    )?;
    Ok(())
}

/// Merge this refresh's failures into the persisted snapshot: drop entries
/// that healed (successfully re-extracted now) or vanished from the scan
/// (deleted/ignored/unsupported), keep older untouched entries (this
/// refresh never re-read them). Deterministic order: kept entries in prior
/// order, new failures appended in this refresh's order.
fn merge_index_failures(
    store: &Store,
    scanned: &std::collections::HashMap<String, ScannedFile>,
    healed: &std::collections::BTreeSet<String>,
    fresh: &[FailedFile],
) -> Result<Vec<FailedFile>, IndexError> {
    let fresh_paths: std::collections::BTreeSet<&str> =
        fresh.iter().map(|f| f.path.as_str()).collect();
    let mut merged: Vec<FailedFile> = load_index_failures(store)
        .into_iter()
        .filter(|f| {
            !healed.contains(&f.path) && !fresh_paths.contains(f.path.as_str()) && scanned.contains_key(&f.path)
        })
        .collect();
    merged.extend(fresh.iter().cloned());
    persist_index_failures(store, &merged)?;
    Ok(merged)
}

fn apply_doc_mentions(store: &Store) -> Result<(), IndexError> {
    let stats = mentions::write_mentions(store)?;
    let json = serde_json::to_string(&stats).unwrap_or_else(|_| "{}".to_string());
    store.meta_set("doc_mentions", &json)?;
    Ok(())
}

/// Fold per-file gauges into one repo-wide snapshot.
// trace:v1 id=impl.scc.index.persist-analysis-quality work=WORK-ripwire-lessons-phase1 satisfies=REQ-resolution-honesty-gauges,REQ-implement-fix-pr-review-comments-without-collapsing-scc-type-script-no
fn persist_analysis_quality(store: &Store) -> Result<scc_core::AnalysisQuality, IndexError> {
    let map = load_quality_files(store);
    let mut q = scc_core::AnalysisQuality::default();
    for part in map.values() {
        q.merge(part);
    }
    if let Ok(Some(raw)) = store.meta_get("doc_mentions") {
        if let Ok(stats) = serde_json::from_str::<mentions::MentionStats>(&raw) {
            q.matched_doc_mentions = stats.matched;
            q.unmatched_doc_mentions = stats.unmatched;
        }
    }
    let json = serde_json::to_string(&q).unwrap_or_else(|_| "{}".to_string());
    store.meta_set(META_QUALITY, &json)?;
    Ok(q)
}

const BM25_META: &str = "bm25_corpus";

/// Persist corpus-wide BM25 stats in store meta (never FILE attributes).
// trace:v1 id=impl.scc.index.persist-bm25 work=WORK-ripwire-lessons-phase2 satisfies=REQ-bm25-persist
fn persist_bm25_corpus(
    store: &Store,
    include_low_confidence_inference: bool,
) -> Result<(), IndexError> {
    const KINDS: &[&str] = &[
        kinds::SYMBOL,
        kinds::COMPONENT,
        kinds::ROUTE,
        kinds::CONTRACT,
        kinds::STATE,
        kinds::FILE,
        kinds::FLOW,
        kinds::SCHEMA,
    ];
    let entities = store.all_entities()?;
    let docs: Vec<scc_core::LexDoc> = entities
        .iter()
        .filter(|e| KINDS.contains(&e.kind.as_str()))
        .map(|e| {
            let mut path = e
                .attributes
                .get("file")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if path.is_empty() {
                path = e
                    .attributes
                    .get("path")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
            }
            if path.is_empty() && e.kind == kinds::FILE {
                path = e.name.as_str();
            }
            let doc = e
                .attributes
                .get("docstring")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let mut body = e
                .attributes
                .get("signature")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let floor = if include_low_confidence_inference {
                0.0
            } else {
                0.85
            };
            let responsibility =
                scc_core::responsibility_text_with_inferred_floor(e, floor);
            if !responsibility.is_empty() {
                if !body.is_empty() {
                    body.push(' ');
                }
                body.push_str(&responsibility);
            }
            scc_core::LexDoc::from_parts(&e.id, &e.name, path, doc, &body)
        })
        .collect();
    let stats = scc_core::Bm25CorpusStats::from_docs(&docs);
    let json = serde_json::to_string(&stats).unwrap_or_else(|_| "{}".to_string());
    store.meta_set(BM25_META, &json)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn indexer_for(dir: &Path) -> (Indexer, tempfile::TempDir) {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = Store::open(&tmp.path().join("scc.db"), dir).unwrap();
        let idx = Indexer::new(store, Config::default());
        (idx, tmp)
    }

    #[test]
    fn cold_index_produces_facts() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/calc.py"),
            "def add(a, b):\n    return a + b\n\ndef main():\n    return add(1, 2)\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        let report = idx.index().unwrap();
        assert_eq!(report.indexed, 1);
        let stats = idx.store.stats().unwrap();
        assert_eq!(stats["symbols"], 2);
        let rels = idx.store.all_relationships().unwrap();
        // §26: native resolution is evidence-grade (EXTRACTED candidate),
        // never RESOLVED — semantic engines (LSP/SCIP) provide RESOLVED
        assert!(
            rels.iter()
                .any(|r| r.predicate == scc_core::predicates::CALLS
                    && matches!(
                        r.provenance,
                        scc_core::Provenance::Extracted | scc_core::Provenance::Resolved
                    )),
            "expected an evidence-grade call edge"
        );
        assert!(
            report.analysis_quality.calls.resolved >= 1,
            "honesty gauges must count the resolved add() call: {:?}",
            report.analysis_quality
        );
        assert_eq!(
            report.analysis_quality.calls.external, 0,
            "bare local calls are not external"
        );
        let stored = idx
            .store
            .meta_get("analysis_quality")
            .unwrap()
            .expect("persisted");
        let parsed: scc_core::AnalysisQuality = serde_json::from_str(&stored).unwrap();
        assert_eq!(
            parsed.calls.resolved,
            report.analysis_quality.calls.resolved
        );
        assert_eq!(parsed.files.parsed, report.analysis_quality.files.parsed);
    }

    #[test]
    // trace:v1 id=test.scc.index.analysis-quality verifies=REQ-resolution-honesty-gauges,REQ-implement-fix-pr-review-comments-without-collapsing-scc-type-script-no exercises=impl.scc.index.persist-analysis-quality
    fn analysis_quality_persists_and_does_not_label_local_calls_external() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/calc.py"),
            "def add(a, b):\n    return a + b\n\ndef main():\n    return add(1, 2)\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        let report = idx.index().unwrap();
        assert!(report.analysis_quality.calls.resolved >= 1);
        assert_eq!(report.analysis_quality.calls.external, 0);
        assert!(report.analysis_quality.files.parsed >= 1);
        let stored = idx.store.meta_get("analysis_quality").unwrap().unwrap();
        assert!(stored.contains("resolved"), "{stored}");
        assert!(
            idx.store
                .meta_get("analysis_quality_files")
                .unwrap()
                .is_some(),
            "per-file gauges live in store meta"
        );
        for e in idx.store.all_entities().unwrap() {
            if e.kind == scc_core::kinds::FILE {
                assert!(
                    !e.attributes.contains_key("analysis_quality"),
                    "gauges must not live on FILE entities (breaks incremental≡cold): {}",
                    e.id
                );
            }
        }
        std::fs::write(root.join("src/util.rb"), "def add(a, b); a + b; end\n")
            .unwrap();
        let report = idx.index().unwrap();
        assert!(
            report.analysis_quality.files.unsupported >= 1,
            "IndexSearch Ruby must not count as parsed: {:?}",
            report.analysis_quality
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.bm25-responsibility verifies=REQ-bm25-persist exercises=impl.scc.index.persist-bm25
    fn bm25_corpus_uses_structured_component_responsibility() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let store = Store::open(&dir.path().join("scc.db"), &root).unwrap();
        let mut e = scc_core::Entity::new(
            scc_core::component_id(store.repo_id.as_str(), "orders"),
            scc_core::kinds::COMPONENT,
            "orders",
        );
        e.attr("signature", serde_json::json!("def render_dashboard():"));
        e.attr(
            "responsibility",
            serde_json::json!([
                {"text": "persist invoices", "provenance": "DECLARED", "confidence": 1.0},
                {"text": "secretwidget", "provenance": "INFERRED", "confidence": 0.5}
            ]),
        );
        store.insert_entity(&e, &["src/orders.py".into()]).unwrap();
        persist_bm25_corpus(&store, false).unwrap();
        let stored = store.meta_get("bm25_corpus").unwrap().expect("bm25 meta");
        assert!(stored.contains("dashboard"), "signature dropped: {stored}");
        assert!(stored.contains("invoices"), "responsibility dropped: {stored}");
        assert!(!stored.contains("secretwidget"), "rejected claim leaked: {stored}");
        persist_bm25_corpus(&store, true).unwrap();
        let permissive = store.meta_get("bm25_corpus").unwrap().expect("bm25 meta");
        assert!(permissive.contains("secretwidget"), "{permissive}");
    }

    #[test]
    // trace:v1 id=test.scc.index.bm25-persist verifies=REQ-bm25-persist exercises=impl.scc.index.persist-bm25
    fn bm25_corpus_stats_persist_in_meta_not_file_entities() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/calc.py"),
            "def add(a, b):\n    return a + b\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let stored = idx
            .store
            .meta_get("bm25_corpus")
            .unwrap()
            .expect("bm25_corpus meta");
        let stats: scc_core::Bm25CorpusStats = serde_json::from_str(&stored).unwrap();
        assert!(stats.n >= 1, "expected indexed entities in BM25 corpus");
        assert!(
            stats.df.contains_key("add") || stats.df.keys().any(|k| k.contains("add")),
            "df should include extracted identifier tokens: {:?}",
            stats.df.keys().take(12).collect::<Vec<_>>()
        );
        for e in idx.store.all_entities().unwrap() {
            if e.kind == scc_core::kinds::FILE {
                assert!(
                    !e.attributes.contains_key("bm25_corpus"),
                    "BM25 stats must not live on FILE entities"
                );
            }
        }
    }

    #[test]
    fn unchanged_files_get_canonical_config_edges_after_legacy_migration() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/app.py"),
            "import os\n\ndef main():\n    return os.getenv(\"API_KEY\")\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();

        let configured = |store: &Store| -> Vec<scc_core::Relationship> {
            store
                .all_relationships()
                .unwrap()
                .into_iter()
                .filter(|r| r.predicate == scc_core::predicates::CONFIGURED_BY)
                .collect()
        };
        let canonical = configured(&idx.store);
        assert_eq!(canonical.len(), 1);
        let canonical_rel = canonical[0].clone();
        assert_eq!(
            idx.store
                .get_entity(&canonical_rel.subject)
                .unwrap()
                .unwrap()
                .kind,
            scc_core::kinds::CONFIGURATION
        );

        let write_legacy = || {
            idx.store
                .delete_relationship(&canonical_rel.id)
                .unwrap();
            let legacy = scc_core::Relationship::new(
                "rel:legacy-configured-by",
                canonical_rel.object.clone(),
                scc_core::predicates::CONFIGURED_BY,
                canonical_rel.subject.clone(),
                scc_core::Provenance::Extracted,
            )
            .with_evidence(canonical_rel.evidence.clone());
            idx.store.insert_relationship(&legacy, "src/app.py").unwrap();
        };

        // No-op watch refresh: file is unchanged, so only the migration can
        // repair the legacy row.
        write_legacy();
        assert!(configured(&idx.store).iter().all(|r| r.id != canonical_rel.id));
        idx.refresh_paths(&[]).unwrap();
        let after_refresh = configured(&idx.store);
        assert_eq!(after_refresh.len(), 1, "legacy row must be replaced");
        assert_eq!(after_refresh[0].id, canonical_rel.id);
        assert_eq!(after_refresh[0].subject, canonical_rel.subject);
        assert_eq!(after_refresh[0].object, canonical_rel.object);

        // Full index with zero content changes must also migrate.
        write_legacy();
        idx.index().unwrap();
        let after_index = configured(&idx.store);
        assert_eq!(after_index.len(), 1);
        assert_eq!(after_index[0].id, canonical_rel.id);
        assert_eq!(after_index[0].subject, canonical_rel.subject);
    }

    #[test]
    fn incremental_matches_cold() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/calc.py"),
            "def add(a, b):\n    return a + b\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/main.py"),
            "from calc import add\n\ndef main():\n    return add(1, 2)\n",
        )
        .unwrap();

        // cold
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let cold_facts: Vec<String> = idx
            .store
            .all_relationships()
            .unwrap()
            .iter()
            .map(|r| {
                format!(
                    "{} {} {} {}",
                    r.subject,
                    r.predicate,
                    r.object,
                    r.provenance.as_str()
                )
            })
            .collect();

        // incremental edit sequence
        let (idx2, _t2) = indexer_for(root);
        idx2.index().unwrap();
        // edit main.py
        std::fs::write(
            root.join("src/main.py"),
            "from calc import add\n\ndef main():\n    return add(3, 4)\n",
        )
        .unwrap();
        idx2.refresh_paths(&["src/main.py".into()]).unwrap();
        let incr_facts: Vec<String> = idx2
            .store
            .all_relationships()
            .unwrap()
            .iter()
            .map(|r| {
                format!(
                    "{} {} {} {}",
                    r.subject,
                    r.predicate,
                    r.object,
                    r.provenance.as_str()
                )
            })
            .collect();
        assert_eq!(cold_facts, incr_facts, "incremental must equal cold");

        // fresh cold index of final state must also match
        let (idx3, _t3) = indexer_for(root);
        idx3.index().unwrap();
        let final_facts: Vec<String> = idx3
            .store
            .all_relationships()
            .unwrap()
            .iter()
            .map(|r| {
                format!(
                    "{} {} {} {}",
                    r.subject,
                    r.predicate,
                    r.object,
                    r.provenance.as_str()
                )
            })
            .collect();
        assert_eq!(incr_facts, final_facts, "full vs incremental equivalence");
    }

    #[test]
    fn removed_files_purged() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.py"), "def a():\n    pass\n").unwrap();
        std::fs::write(root.join("src/b.py"), "def b():\n    pass\n").unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        std::fs::remove_file(root.join("src/b.py")).unwrap();
        idx.refresh_paths(&["src/b.py".into()]).unwrap();
        let stats = idx.store.stats().unwrap();
        assert_eq!(stats["symbols"], 1);
        assert_eq!(stats["files"], 1);
    }

    #[test]
    fn full_index_purges_changed_files_import_edges() {
        // regression: `scc index` (full path) after an import-target rename
        // must not leave stale edges to the removed target (SCC-031 invariant)
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/a.py"),
            "from b import helper\n\ndef main():\n    return helper()\n",
        )
        .unwrap();
        std::fs::write(root.join("src/b.py"), "def helper():\n    return 1\n").unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();

        // rename b.py -> renamed.py and update the importer; full re-index
        std::fs::rename(root.join("src/b.py"), root.join("src/renamed.py")).unwrap();
        std::fs::write(
            root.join("src/a.py"),
            "from renamed import helper\n\ndef main():\n    return helper()\n",
        )
        .unwrap();
        idx.index().unwrap();

        // no dangling relationships (targets must resolve or be known namespaces)
        let graph = scc_graph::RealityGraph::load(&idx.store).unwrap();
        let mut dangling = 0usize;
        for r in graph.all_rels() {
            let known = |id: &str| {
                graph.entities.contains_key(id)
                    || id.contains("/external_api/")
                    || id.contains("/component/")
                    || id.contains("/flow/")
                    || id.contains("/invariant/")
                    || id.contains("/file/")
            };
            if !known(&r.subject) || !known(&r.object) {
                dangling += 1;
            }
        }
        assert_eq!(dangling, 0, "full re-index must not leave dangling edges");
        // the import now resolves to the renamed file
        let rels = idx.store.all_relationships().unwrap();
        assert!(
            rels.iter().any(|r| {
                r.predicate == scc_core::predicates::IMPORTS && r.object.contains("renamed.py")
            }),
            "import must point at the renamed file"
        );
    }

    #[test]
    fn env_config_extraction_redacts() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join(".env"),
            "DATABASE_URL=postgres://user:secret@host/db\nPORT=8080\n",
        )
        .unwrap();
        std::fs::write(root.join("app.py"), "def main():\n    pass\n").unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let entities = idx.store.entities_by_kind(kinds::SECRET_REFERENCE).unwrap();
        assert_eq!(entities.len(), 1);
        assert_eq!(entities[0].name, "DATABASE_URL");
        let configs = idx.store.entities_by_kind(kinds::CONFIGURATION).unwrap();
        assert!(configs.iter().any(|e| e.name == "PORT"));
        // no value leaks into the store
        let all = idx.store.all_entities().unwrap();
        for e in all {
            let s = serde_json::to_string(&e).unwrap();
            assert!(
                !s.contains("postgres://") && !s.contains("user:secret"),
                "secret value leaked in {s}"
            );
        }
    }

    #[test]
    // trace:v1 id=test.scc.index.type-narrow verifies=REQ-implement-phase-7-of-scc-x-ripwire-lessons-1-one-hop-type-narrowing exercises=impl.scc.resolve.type-narrow
    fn index_pins_named_var_call_to_constructor_type() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("w.py"),
            "class Order:\n    def process(self):\n        return 1\n\nclass Invoice:\n    def process(self):\n        return 2\n\ndef handle():\n    x = Order()\n    return x.process()\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let order = scc_core::symbol_id(&idx.store.repo_id, "w.py", "Order.process");
        let invoice = scc_core::symbol_id(&idx.store.repo_id, "w.py", "Invoice.process");
        let handle = scc_core::symbol_id(&idx.store.repo_id, "w.py", "handle");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == handle)
            .collect();
        assert!(
            calls.iter().any(|r| r.object == order),
            "handle must CALL Order.process: {calls:?}"
        );
        assert!(
            !calls.iter().any(|r| r.object == invoice),
            "must not spray Invoice.process: {calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.python.ident-copy verifies=REQ-implement-phase-17-of-scc-x-ripwire-lessons-python-extract-time-ident exercises=impl.scc.extract.python.ident-copy
    fn index_pins_python_ident_copy_calls() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("w.py"),
            "class Order:\n    def process(self):\n        return 1\n\nclass Invoice:\n    def process(self):\n        return 2\n\ndef handle(x: Order):\n    y = x\n    return y.process()\n\ndef mixed():\n    z = Order()\n    w = z\n    w = Invoice()\n    return w.process()\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let order = scc_core::symbol_id(&idx.store.repo_id, "w.py", "Order.process");
        let invoice = scc_core::symbol_id(&idx.store.repo_id, "w.py", "Invoice.process");
        let handle = scc_core::symbol_id(&idx.store.repo_id, "w.py", "handle");
        let mixed = scc_core::symbol_id(&idx.store.repo_id, "w.py", "mixed");
        let rels = idx.store.all_relationships().unwrap();
        let handle_calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == handle)
            .collect();
        assert!(
            handle_calls.iter().any(|r| r.object == order),
            "handle must CALL Order.process: {handle_calls:?}"
        );
        assert!(
            !handle_calls.iter().any(|r| r.object == invoice),
            "must not spray Invoice.process: {handle_calls:?}"
        );
        let mixed_calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == mixed)
            .collect();
        assert!(
            !mixed_calls.iter().any(|r| r.object == order),
            "conflicting copy/ctor must not pin Order.process: {mixed_calls:?}"
        );
        assert!(
            !mixed_calls.iter().any(|r| r.object == invoice),
            "must not spray Invoice.process from mixed: {mixed_calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.field-type-narrow verifies=REQ-implement-phase-8-of-scc-x-ripwire-lessons-one-hop-field-type-narrowi exercises=impl.scc.resolve.field-type-narrow
    fn index_pins_self_field_call_to_field_type() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("w.py"),
            "class Order:\n    def process(self):\n        return 1\n\nclass Invoice:\n    def process(self):\n        return 2\n\nclass Svc:\n    def __init__(self):\n        self.owned = Order()\n    def run(self):\n        return self.owned.process()\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let order = scc_core::symbol_id(&idx.store.repo_id, "w.py", "Order.process");
        let invoice = scc_core::symbol_id(&idx.store.repo_id, "w.py", "Invoice.process");
        let run = scc_core::symbol_id(&idx.store.repo_id, "w.py", "Svc.run");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == run)
            .collect();
        assert!(
            calls.iter().any(|r| r.object == order),
            "Svc.run must CALL Order.process: {calls:?}"
        );
        assert!(
            !calls.iter().any(|r| r.object == invoice),
            "must not spray Invoice.process: {calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.java.field-type-narrow verifies=REQ-implement-phase-9-of-scc-x-ripwire-lessons-java-one-hop-field-type-na exercises=impl.scc.extract.java.field-type
    fn index_pins_this_field_call_to_field_type() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("W.java"),
            r#"
class Order { void process() { } }
class Invoice { void process() { } }
class Svc {
    Svc() { this.owned = new Order(); }
    void run() { this.owned.process(); }
}
"#,
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let order = scc_core::symbol_id(&idx.store.repo_id, "W.java", "Order.process");
        let invoice = scc_core::symbol_id(&idx.store.repo_id, "W.java", "Invoice.process");
        let run = scc_core::symbol_id(&idx.store.repo_id, "W.java", "Svc.run");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == run)
            .collect();
        assert!(
            calls.iter().any(|r| r.object == order),
            "Svc.run must CALL Order.process: {calls:?}"
        );
        assert!(
            !calls.iter().any(|r| r.object == invoice),
            "must not spray Invoice.process: {calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.go.receiver-field-type-narrow verifies=REQ-implement-phase-10-of-scc-x-ripwire-lessons-go-one-hop-receiver-field exercises=impl.scc.resolve.receiver-field-type-narrow
    fn index_pins_go_receiver_field_call_to_field_type() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("w.go"),
            r#"
package app
type Order struct{}
func (o *Order) Process() {}
type Invoice struct{}
func (i *Invoice) Process() {}
type Svc struct { owned *Order }
func (s *Svc) Run() { s.owned.Process() }
"#,
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let order = scc_core::symbol_id(&idx.store.repo_id, "w.go", "Order.Process");
        let invoice = scc_core::symbol_id(&idx.store.repo_id, "w.go", "Invoice.Process");
        let run = scc_core::symbol_id(&idx.store.repo_id, "w.go", "Svc.Run");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == run)
            .collect();
        assert!(
            calls.iter().any(|r| r.object == order),
            "Svc.Run must CALL Order.Process: {calls:?}"
        );
        assert!(
            !calls.iter().any(|r| r.object == invoice),
            "must not spray Invoice.Process: {calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.rust.field-type-narrow verifies=REQ-implement-phase-11-of-scc-x-ripwire-lessons-rust-one-hop-self-field-t exercises=impl.scc.extract.rust.field-type
    fn index_pins_rust_self_field_call_to_field_type() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("w.rs"),
            r#"
struct Order;
impl Order { fn process(&self) {} }
struct Invoice;
impl Invoice { fn process(&self) {} }
struct Svc { owned: Order }
impl Svc { fn run(&self) { self.owned.process(); } }
"#,
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let order = scc_core::symbol_id(&idx.store.repo_id, "w.rs", "Order.process");
        let invoice = scc_core::symbol_id(&idx.store.repo_id, "w.rs", "Invoice.process");
        let run = scc_core::symbol_id(&idx.store.repo_id, "w.rs", "Svc.run");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == run)
            .collect();
        assert!(
            calls.iter().any(|r| r.object == order),
            "Svc.run must CALL Order.process: {calls:?}"
        );
        assert!(
            !calls.iter().any(|r| r.object == invoice),
            "must not spray Invoice.process: {calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.rust.field-assign-tombstone verifies=REQ-implement-phase-14-of-scc-x-ripwire-lessons-rust-extract-time-self-fi exercises=impl.scc.extract.rust.field-assign
    fn index_does_not_pin_rust_field_after_conflicting_assignment() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("w.rs"),
            r#"
struct Order {}
impl Order { fn process(&self) {} }
struct Invoice {}
impl Invoice { fn process(&self) {} }
struct Svc { owned: Order }
impl Svc {
    fn run(&mut self) {
        self.owned = Invoice {};
        self.owned.process();
    }
}
"#,
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let order = scc_core::symbol_id(&idx.store.repo_id, "w.rs", "Order.process");
        let invoice = scc_core::symbol_id(&idx.store.repo_id, "w.rs", "Invoice.process");
        let run = scc_core::symbol_id(&idx.store.repo_id, "w.rs", "Svc.run");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == run)
            .collect();
        assert!(
            !calls.iter().any(|r| r.object == order),
            "conflicting assignment must not pin Order.process: {calls:?}"
        );
        assert!(
            !calls.iter().any(|r| r.object == invoice),
            "must not spray Invoice.process either: {calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.rust.field-assign-same verifies=REQ-implement-phase-14-of-scc-x-ripwire-lessons-rust-extract-time-self-fi exercises=impl.scc.extract.rust.field-assign
    fn index_pins_rust_field_after_same_type_assignment() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("w.rs"),
            r#"
struct Order {}
impl Order { fn process(&self) {} }
struct Invoice {}
impl Invoice { fn process(&self) {} }
struct Svc { owned: Order }
impl Svc {
    fn run(&mut self) {
        self.owned = Order {};
        self.owned.process();
    }
}
"#,
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let order = scc_core::symbol_id(&idx.store.repo_id, "w.rs", "Order.process");
        let invoice = scc_core::symbol_id(&idx.store.repo_id, "w.rs", "Invoice.process");
        let run = scc_core::symbol_id(&idx.store.repo_id, "w.rs", "Svc.run");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == run)
            .collect();
        assert!(
            calls.iter().any(|r| r.object == order),
            "same-type assignment must still pin Order.process: {calls:?}"
        );
        assert!(
            !calls.iter().any(|r| r.object == invoice),
            "must not spray Invoice.process: {calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.java.unprefixed-field-type verifies=REQ-implement-phase-12-of-scc-x-ripwire-lessons-java-unprefixed-field-as exercises=impl.scc.resolve.unprefixed-field-type
    fn index_pins_java_unprefixed_field_call_to_field_type() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("W.java"),
            r#"
class Order { void process() { } }
class Invoice { void process() { } }
class Svc {
    private Order owned;
    void run() { owned.process(); }
}
"#,
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let order = scc_core::symbol_id(&idx.store.repo_id, "W.java", "Order.process");
        let invoice = scc_core::symbol_id(&idx.store.repo_id, "W.java", "Invoice.process");
        let run = scc_core::symbol_id(&idx.store.repo_id, "W.java", "Svc.run");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == run)
            .collect();
        assert!(
            calls.iter().any(|r| r.object == order),
            "Svc.run must CALL Order.process via unprefixed field: {calls:?}"
        );
        assert!(
            !calls.iter().any(|r| r.object == invoice),
            "must not spray Invoice.process: {calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.go.field-assign-tombstone verifies=REQ-implement-phase-13-of-scc-x-ripwire-lessons-1-go-extract-time-recei exercises=impl.scc.extract.go.field-assign
    fn index_does_not_pin_go_field_after_conflicting_assignment() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("w.go"),
            r#"
package app
type Order struct{}
func (o *Order) Process() {}
type Invoice struct{}
func (i *Invoice) Process() {}
type Svc struct { owned *Order }
func (s *Svc) Run() {
	s.owned = &Invoice{}
	s.owned.Process()
}
"#,
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let order = scc_core::symbol_id(&idx.store.repo_id, "w.go", "Order.Process");
        let invoice = scc_core::symbol_id(&idx.store.repo_id, "w.go", "Invoice.Process");
        let run = scc_core::symbol_id(&idx.store.repo_id, "w.go", "Svc.Run");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == run)
            .collect();
        assert!(
            !calls.iter().any(|r| r.object == order),
            "conflicting assignment must not pin Order.Process: {calls:?}"
        );
        assert!(
            !calls.iter().any(|r| r.object == invoice),
            "must not spray Invoice.Process either: {calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.go.field-assign-same verifies=REQ-implement-phase-13-of-scc-x-ripwire-lessons-1-go-extract-time-recei exercises=impl.scc.extract.go.field-assign
    fn index_pins_go_field_after_same_type_assignment() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("w.go"),
            r#"
package app
type Order struct{}
func (o *Order) Process() {}
type Invoice struct{}
func (i *Invoice) Process() {}
type Svc struct { owned *Order }
func (s *Svc) Run() {
	s.owned = &Order{}
	s.owned.Process()
}
"#,
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let order = scc_core::symbol_id(&idx.store.repo_id, "w.go", "Order.Process");
        let invoice = scc_core::symbol_id(&idx.store.repo_id, "w.go", "Invoice.Process");
        let run = scc_core::symbol_id(&idx.store.repo_id, "w.go", "Svc.Run");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == run)
            .collect();
        assert!(
            calls.iter().any(|r| r.object == order),
            "same-type assignment must still pin Order.Process: {calls:?}"
        );
        assert!(
            !calls.iter().any(|r| r.object == invoice),
            "must not spray Invoice.Process: {calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.go.local-type verifies=REQ-implement-phase-15-of-scc-x-ripwire-lessons-go-and-rust-extract-time exercises=impl.scc.extract.go.local-type
    fn index_pins_go_local_and_param_calls() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("w.go"),
            r#"
package app
type Order struct{}
func (o *Order) Process() {}
type Invoice struct{}
func (i *Invoice) Process() {}
func handle(x *Order) {
	y := &Order{}
	y.Process()
	x.Process()
}
func mixed() {
	z := &Order{}
	z = &Invoice{}
	z.Process()
}
"#,
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let order = scc_core::symbol_id(&idx.store.repo_id, "w.go", "Order.Process");
        let invoice = scc_core::symbol_id(&idx.store.repo_id, "w.go", "Invoice.Process");
        let handle = scc_core::symbol_id(&idx.store.repo_id, "w.go", "handle");
        let mixed = scc_core::symbol_id(&idx.store.repo_id, "w.go", "mixed");
        let rels = idx.store.all_relationships().unwrap();
        let handle_calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == handle)
            .collect();
        assert!(
            handle_calls.iter().any(|r| r.object == order),
            "handle must CALL Order.Process: {handle_calls:?}"
        );
        assert!(
            !handle_calls.iter().any(|r| r.object == invoice),
            "must not spray Invoice.Process: {handle_calls:?}"
        );
        let mixed_calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == mixed)
            .collect();
        assert!(
            !mixed_calls.iter().any(|r| r.object == order),
            "conflicting local assignment must not pin Order.Process: {mixed_calls:?}"
        );
        assert!(
            !mixed_calls.iter().any(|r| r.object == invoice),
            "must not spray Invoice.Process from mixed: {mixed_calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.rust.local-type verifies=REQ-implement-phase-15-of-scc-x-ripwire-lessons-go-and-rust-extract-time exercises=impl.scc.extract.rust.local-type
    fn index_pins_rust_local_and_param_calls() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("w.rs"),
            r#"
struct Order {}
impl Order { fn process(&self) {} }
struct Invoice {}
impl Invoice { fn process(&self) {} }
fn handle(x: Order) {
    let y = Order {};
    y.process();
    x.process();
}
fn mixed() {
    let mut z = Order {};
    z = Invoice {};
    z.process();
}
"#,
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let order = scc_core::symbol_id(&idx.store.repo_id, "w.rs", "Order.process");
        let invoice = scc_core::symbol_id(&idx.store.repo_id, "w.rs", "Invoice.process");
        let handle = scc_core::symbol_id(&idx.store.repo_id, "w.rs", "handle");
        let mixed = scc_core::symbol_id(&idx.store.repo_id, "w.rs", "mixed");
        let rels = idx.store.all_relationships().unwrap();
        let handle_calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == handle)
            .collect();
        assert!(
            handle_calls.iter().any(|r| r.object == order),
            "handle must CALL Order.process: {handle_calls:?}"
        );
        assert!(
            !handle_calls.iter().any(|r| r.object == invoice),
            "must not spray Invoice.process: {handle_calls:?}"
        );
        let mixed_calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == mixed)
            .collect();
        assert!(
            !mixed_calls.iter().any(|r| r.object == order),
            "conflicting local assignment must not pin Order.process: {mixed_calls:?}"
        );
        assert!(
            !mixed_calls.iter().any(|r| r.object == invoice),
            "must not spray Invoice.process from mixed: {mixed_calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.go.type-assert verifies=REQ-implement-phase-16-of-scc-x-ripwire-lessons-extract-time-type-asserti exercises=impl.scc.extract.go.type-assert
    fn index_pins_go_type_assert_and_conversion() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("w.go"),
            r#"
package app
type Order struct{}
func (o *Order) Process() {}
type Invoice struct{}
func (i *Invoice) Process() {}
func handle(v any) {
	x := v.(*Order)
	x.Process()
	y := Order(v)
	y.Process()
}
func mixed(v any) {
	z := v.(*Order)
	z = v.(*Invoice)
	z.Process()
}
"#,
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let order = scc_core::symbol_id(&idx.store.repo_id, "w.go", "Order.Process");
        let invoice = scc_core::symbol_id(&idx.store.repo_id, "w.go", "Invoice.Process");
        let handle = scc_core::symbol_id(&idx.store.repo_id, "w.go", "handle");
        let mixed = scc_core::symbol_id(&idx.store.repo_id, "w.go", "mixed");
        let rels = idx.store.all_relationships().unwrap();
        let handle_calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == handle)
            .collect();
        assert!(
            handle_calls.iter().any(|r| r.object == order),
            "handle must CALL Order.Process: {handle_calls:?}"
        );
        assert!(
            !handle_calls.iter().any(|r| r.object == invoice),
            "must not spray Invoice.Process: {handle_calls:?}"
        );
        let mixed_calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == mixed)
            .collect();
        assert!(
            !mixed_calls.iter().any(|r| r.object == order),
            "conflicting assertion must not pin Order.Process: {mixed_calls:?}"
        );
        assert!(
            !mixed_calls.iter().any(|r| r.object == invoice),
            "must not spray Invoice.Process from mixed: {mixed_calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.java.type-cast verifies=REQ-implement-phase-19-of-scc-x-ripwire-lessons-java-extract-time-cast-as exercises=impl.scc.extract.java.type-cast
    fn index_pins_java_cast_local_and_assignment() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("W.java"),
            r#"
class Order { void process() { } }
class Invoice { void process() { } }
class Svc {
    void handle(Object v) {
        var x = (Order) v;
        x.process();
        z = (Order) v;
        z.process();
        x.y.process();
    }
    void mixed(Object v) {
        var y = (Order) v;
        y = (Invoice) v;
        y.process();
    }
    void factory(Object v) {
        var f = MakeOrder();
        f.process();
    }
}
"#,
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let order = scc_core::symbol_id(&idx.store.repo_id, "W.java", "Order.process");
        let invoice = scc_core::symbol_id(&idx.store.repo_id, "W.java", "Invoice.process");
        let handle = scc_core::symbol_id(&idx.store.repo_id, "W.java", "Svc.handle");
        let mixed = scc_core::symbol_id(&idx.store.repo_id, "W.java", "Svc.mixed");
        let factory = scc_core::symbol_id(&idx.store.repo_id, "W.java", "Svc.factory");
        let rels = idx.store.all_relationships().unwrap();
        let handle_calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == handle)
            .collect();
        assert!(
            handle_calls.iter().any(|r| r.object == order),
            "handle must CALL Order.process: {handle_calls:?}"
        );
        assert!(
            !handle_calls.iter().any(|r| r.object == invoice),
            "must not spray Invoice.process: {handle_calls:?}"
        );
        let mixed_calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == mixed)
            .collect();
        assert!(
            !mixed_calls.iter().any(|r| r.object == order),
            "conflicting cast must not pin Order.process: {mixed_calls:?}"
        );
        assert!(
            !mixed_calls.iter().any(|r| r.object == invoice),
            "must not spray Invoice.process from mixed: {mixed_calls:?}"
        );
        let factory_calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == factory)
            .collect();
        assert!(
            !factory_calls.iter().any(|r| r.object == order),
            "opaque factory must not mint a bind: {factory_calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.class-name-pin verifies=REQ-implement-phase-21-of-scc-x-ripwire-lessons-absorb-rule-2c-class-name exercises=impl.scc.resolve.class-name
    fn index_pins_class_name_receiver_to_unique_class_method() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("w.py"),
            "class Order:\n    def process(self):\n        return 1\n\nclass Invoice:\n    def process(self):\n        return 2\n\ndef handle():\n    return Order.process()\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let order = scc_core::symbol_id(&idx.store.repo_id, "w.py", "Order.process");
        let invoice = scc_core::symbol_id(&idx.store.repo_id, "w.py", "Invoice.process");
        let handle = scc_core::symbol_id(&idx.store.repo_id, "w.py", "handle");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == handle)
            .collect();
        assert!(
            calls.iter().any(|r| r.object == order),
            "handle must CALL Order.process: {calls:?}"
        );
        assert!(
            !calls.iter().any(|r| r.object == invoice),
            "must not spray Invoice.process: {calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.class-name-typed-shadow verifies=REQ-implement-phase-21-of-scc-x-ripwire-lessons-absorb-rule-2c-class-name exercises=impl.scc.resolve.class-name
    fn index_class_name_receiver_typed_param_beats_class() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("w.py"),
            "class Order:\n    def process(self):\n        return 1\n\nclass Invoice:\n    def process(self):\n        return 2\n\ndef handle(Order: Invoice):\n    return Order.process()\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let order = scc_core::symbol_id(&idx.store.repo_id, "w.py", "Order.process");
        let invoice = scc_core::symbol_id(&idx.store.repo_id, "w.py", "Invoice.process");
        let handle = scc_core::symbol_id(&idx.store.repo_id, "w.py", "handle");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == handle)
            .collect();
        assert!(
            calls.iter().any(|r| r.object == invoice),
            "typed param Order: Invoice must CALL Invoice.process: {calls:?}"
        );
        assert!(
            !calls.iter().any(|r| r.object == order),
            "must not pin class Order.process through a typed param: {calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.class-name-untyped-veto verifies=REQ-implement-phase-21-of-scc-x-ripwire-lessons-absorb-rule-2c-class-name exercises=impl.scc.extract.python.param-shadow
    fn index_class_name_receiver_untyped_param_vetoes_class() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("w.py"),
            "class Order:\n    def process(self):\n        return 1\n\ndef handle(Order):\n    return Order.process()\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let order = scc_core::symbol_id(&idx.store.repo_id, "w.py", "Order.process");
        let handle = scc_core::symbol_id(&idx.store.repo_id, "w.py", "handle");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == handle)
            .collect();
        assert!(
            !calls.iter().any(|r| r.object == order),
            "untyped param must veto class Order.process: {calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.class-name-split verifies=REQ-implement-phase-21-of-scc-x-ripwire-lessons-absorb-rule-2c-class-name exercises=impl.scc.resolve.class-name
    fn index_class_name_receiver_two_defining_classes_unresolved() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("a.py"),
            "class Order:\n    def process(self):\n        return 1\n",
        )
        .unwrap();
        std::fs::write(
            root.join("b.py"),
            "class Order:\n    def process(self):\n        return 2\n",
        )
        .unwrap();
        std::fs::write(
            root.join("w.py"),
            "def handle():\n    return Order.process()\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let a = scc_core::symbol_id(&idx.store.repo_id, "a.py", "Order.process");
        let b = scc_core::symbol_id(&idx.store.repo_id, "b.py", "Order.process");
        let handle = scc_core::symbol_id(&idx.store.repo_id, "w.py", "handle");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == handle)
            .collect();
        assert!(
            !calls.iter().any(|r| r.object == a || r.object == b),
            "two defining classes must not spray: {calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.class-name-cross-file verifies=REQ-implement-phase-21-of-scc-x-ripwire-lessons-absorb-rule-2c-class-name exercises=impl.scc.resolve.class-name
    fn index_class_name_receiver_cross_file_unique_class() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("order.py"),
            "class Order:\n    def process(self):\n        return 1\n",
        )
        .unwrap();
        std::fs::write(
            root.join("w.py"),
            "def handle():\n    return Order.process()\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let order = scc_core::symbol_id(&idx.store.repo_id, "order.py", "Order.process");
        let handle = scc_core::symbol_id(&idx.store.repo_id, "w.py", "handle");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == handle)
            .collect();
        assert!(
            calls.iter().any(|r| r.object == order),
            "unique class in another file must pin Order.process: {calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.cha-base-pin verifies=REQ-implement-phase-22-of-scc-x-ripwire-lessons-absorb-rule-2c-cha-meth exercises=impl.scc.resolve.cha-bases
    fn index_pins_class_name_receiver_through_unique_base() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("iers.py"),
            "class IERS:\n    def open(self):\n        return 1\n",
        )
        .unwrap();
        std::fs::write(root.join("iers_b.py"), "class IERS_B(IERS):\n    pass\n").unwrap();
        std::fs::write(
            root.join("w.py"),
            "def handle():\n    return IERS_B.open()\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let base = scc_core::symbol_id(&idx.store.repo_id, "iers.py", "IERS.open");
        let handle = scc_core::symbol_id(&idx.store.repo_id, "w.py", "handle");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == handle)
            .collect();
        assert!(
            calls.iter().any(|r| r.object == base),
            "IERS_B.open must CALL IERS.open: {calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.cha-base-split verifies=REQ-implement-phase-22-of-scc-x-ripwire-lessons-absorb-rule-2c-cha-meth exercises=impl.scc.resolve.cha-bases
    fn index_class_name_receiver_two_bases_unresolved() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("a.py"),
            "class A:\n    def m(self):\n        return 1\n",
        )
        .unwrap();
        std::fs::write(
            root.join("b.py"),
            "class B:\n    def m(self):\n        return 2\n",
        )
        .unwrap();
        std::fs::write(root.join("c.py"), "class C(A, B):\n    pass\n").unwrap();
        std::fs::write(root.join("w.py"), "def handle():\n    return C.m()\n").unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let a = scc_core::symbol_id(&idx.store.repo_id, "a.py", "A.m");
        let b = scc_core::symbol_id(&idx.store.repo_id, "b.py", "B.m");
        let handle = scc_core::symbol_id(&idx.store.repo_id, "w.py", "handle");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == handle)
            .collect();
        assert!(
            !calls.iter().any(|r| r.object == a || r.object == b),
            "two hitting bases must not spray: {calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.cha-base-incremental verifies=REQ-implement-phase-22-of-scc-x-ripwire-lessons-absorb-rule-2c-cha-meth exercises=impl.scc.write.class-bases
    fn index_cha_base_walk_survives_incremental_caller_edit() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("iers.py"),
            "class IERS:\n    def open(self):\n        return 1\n",
        )
        .unwrap();
        std::fs::write(root.join("iers_b.py"), "class IERS_B(IERS):\n    pass\n").unwrap();
        std::fs::write(
            root.join("w.py"),
            "def handle():\n    return IERS_B.open()\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        std::fs::write(
            root.join("w.py"),
            "def handle():\n    return IERS_B.open()\n# touch\n",
        )
        .unwrap();
        idx.index().unwrap();
        let base = scc_core::symbol_id(&idx.store.repo_id, "iers.py", "IERS.open");
        let handle = scc_core::symbol_id(&idx.store.repo_id, "w.py", "handle");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == handle)
            .collect();
        assert!(
            calls.iter().any(|r| r.object == base),
            "incremental caller edit must still CALL IERS.open via persisted heritage: {calls:?}"
        );
        let (cold, _t2) = indexer_for(root);
        cold.index().unwrap();
        let cold_base = scc_core::symbol_id(&cold.store.repo_id, "iers.py", "IERS.open");
        let cold_handle = scc_core::symbol_id(&cold.store.repo_id, "w.py", "handle");
        let cold_hit = cold.store.all_relationships().unwrap().iter().any(|r| {
            r.predicate == scc_core::predicates::CALLS
                && r.subject == cold_handle
                && r.object == cold_base
        });
        assert!(cold_hit, "cold index must also CALL IERS.open");
    }

    #[test]
    // trace:v1 id=test.scc.index.self-cha verifies=REQ-implement-phase-23-of-scc-x-ripwire-lessons-absorb-rule-1-self-this-s exercises=impl.scc.resolve.rule1
    fn index_self_open_on_derived_pins_unique_base() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("iers.py"),
            "class IERS:\n    def open(self):\n        return 1\n",
        )
        .unwrap();
        std::fs::write(
            root.join("iers_b.py"),
            "class IERS_B(IERS):\n    def run(self):\n        return self.open()\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let base = scc_core::symbol_id(&idx.store.repo_id, "iers.py", "IERS.open");
        let run = scc_core::symbol_id(&idx.store.repo_id, "iers_b.py", "IERS_B.run");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == run)
            .collect();
        assert!(
            calls.iter().any(|r| r.object == base),
            "IERS_B.run self.open must CALL IERS.open: {calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.super-cha verifies=REQ-implement-phase-23-of-scc-x-ripwire-lessons-absorb-rule-1-self-this-s exercises=impl.scc.recv.super-call
    fn index_super_open_skips_own_class() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("iers.py"),
            "class IERS:\n    def open(self):\n        return 1\n",
        )
        .unwrap();
        std::fs::write(
            root.join("iers_b.py"),
            "class IERS_B(IERS):\n    def open(self):\n        return 2\n    def run(self):\n        return super().open()\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let base = scc_core::symbol_id(&idx.store.repo_id, "iers.py", "IERS.open");
        let own = scc_core::symbol_id(&idx.store.repo_id, "iers_b.py", "IERS_B.open");
        let run = scc_core::symbol_id(&idx.store.repo_id, "iers_b.py", "IERS_B.run");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == run)
            .collect();
        assert!(
            calls.iter().any(|r| r.object == base),
            "super().open must CALL IERS.open: {calls:?}"
        );
        assert!(
            !calls.iter().any(|r| r.object == own),
            "super().open must not pin own IERS_B.open: {calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.self-cha-split verifies=REQ-implement-phase-23-of-scc-x-ripwire-lessons-absorb-rule-1-self-this-s exercises=impl.scc.resolve.rule1
    fn index_self_two_bases_unresolved() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("a.py"),
            "class A:\n    def m(self):\n        return 1\n",
        )
        .unwrap();
        std::fs::write(
            root.join("b.py"),
            "class B:\n    def m(self):\n        return 2\n",
        )
        .unwrap();
        std::fs::write(
            root.join("c.py"),
            "class C(A, B):\n    def run(self):\n        return self.m()\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let a = scc_core::symbol_id(&idx.store.repo_id, "a.py", "A.m");
        let b = scc_core::symbol_id(&idx.store.repo_id, "b.py", "B.m");
        let run = scc_core::symbol_id(&idx.store.repo_id, "c.py", "C.run");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == run)
            .collect();
        assert!(
            !calls.iter().any(|r| r.object == a || r.object == b),
            "two hitting bases must not spray self.m: {calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.self-cha-java verifies=REQ-implement-phase-23-of-scc-x-ripwire-lessons-absorb-rule-1-self-this-s exercises=impl.scc.resolve.rule1
    fn index_java_this_and_super_cha() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("Iers.java"),
            "class IERS {\n    void open() {}\n}\nclass IERS_B extends IERS {\n    void open() {}\n    void run() { this.open(); super.open(); }\n}\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let own = scc_core::symbol_id(&idx.store.repo_id, "Iers.java", "IERS_B.open");
        let base = scc_core::symbol_id(&idx.store.repo_id, "Iers.java", "IERS.open");
        let run = scc_core::symbol_id(&idx.store.repo_id, "Iers.java", "IERS_B.run");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == run)
            .collect();
        assert!(
            calls.iter().any(|r| r.object == own),
            "this.open must CALL IERS_B.open: {calls:?}"
        );
        assert!(
            calls.iter().any(|r| r.object == base),
            "super.open must CALL IERS.open: {calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.self-cha-ts verifies=REQ-implement-phase-23-of-scc-x-ripwire-lessons-absorb-rule-1-self-this-s exercises=impl.scc.resolve.rule1
    fn index_ts_this_and_super_cha() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("iers.ts"),
            "class IERS { open() {} }\nclass IERS_B extends IERS {\n  open() {}\n  run() { this.open(); super.open(); }\n}\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let own = scc_core::symbol_id(&idx.store.repo_id, "iers.ts", "IERS_B.open");
        let base = scc_core::symbol_id(&idx.store.repo_id, "iers.ts", "IERS.open");
        let run = scc_core::symbol_id(&idx.store.repo_id, "iers.ts", "IERS_B.run");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == run)
            .collect();
        assert!(
            calls.iter().any(|r| r.object == own),
            "this.open must CALL IERS_B.open: {calls:?}"
        );
        assert!(
            calls.iter().any(|r| r.object == base),
            "super.open must CALL IERS.open: {calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.self-cha-incremental verifies=REQ-implement-phase-23-of-scc-x-ripwire-lessons-absorb-rule-1-self-this-s exercises=impl.scc.write.class-bases
    fn index_self_cha_survives_incremental_base_edit() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("iers.py"),
            "class IERS:\n    def open(self):\n        return 1\n",
        )
        .unwrap();
        std::fs::write(
            root.join("iers_b.py"),
            "class IERS_B(IERS):\n    def run(self):\n        return self.open()\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        std::fs::write(
            root.join("iers.py"),
            "class IERS:\n    def open(self):\n        return 1\n# touch\n",
        )
        .unwrap();
        idx.index().unwrap();
        let base = scc_core::symbol_id(&idx.store.repo_id, "iers.py", "IERS.open");
        let run = scc_core::symbol_id(&idx.store.repo_id, "iers_b.py", "IERS_B.run");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == run)
            .collect();
        assert!(
            calls.iter().any(|r| r.object == base),
            "incremental base edit must still CALL IERS.open via persisted heritage: {calls:?}"
        );
        let (cold, _t2) = indexer_for(root);
        cold.index().unwrap();
        let cold_base = scc_core::symbol_id(&cold.store.repo_id, "iers.py", "IERS.open");
        let cold_run = scc_core::symbol_id(&cold.store.repo_id, "iers_b.py", "IERS_B.run");
        let cold_hit = cold.store.all_relationships().unwrap().iter().any(|r| {
            r.predicate == scc_core::predicates::CALLS
                && r.subject == cold_run
                && r.object == cold_base
        });
        assert!(cold_hit, "cold index must also CALL IERS.open");
    }

    #[test]
    // trace:v1 id=test.scc.index.rust-trait-cha verifies=REQ-implement-phase-24-of-scc-x-ripwire-lessons-absorb-rust-impl-trait-fo exercises=impl.scc.extract.rust.trait-impl
    fn index_rust_trait_default_pins_typed_receiver() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("open.rs"),
            "pub trait Open {\n    fn open(&self) {}\n}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("w.rs"),
            "struct IERS_B;\nimpl Open for IERS_B {}\nfn handle(x: IERS_B) {\n    x.open();\n}\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let base = scc_core::symbol_id(&idx.store.repo_id, "open.rs", "Open.open");
        let handle = scc_core::symbol_id(&idx.store.repo_id, "w.rs", "handle");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == handle)
            .collect();
        assert!(
            calls.iter().any(|r| r.object == base),
            "x.open on IERS_B must CALL Open.open via trait CHA: {calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.rust-trait-inherent verifies=REQ-implement-phase-24-of-scc-x-ripwire-lessons-absorb-rust-impl-trait-fo exercises=impl.scc.extract.rust.class-bases
    fn index_rust_inherent_impl_wins_over_trait() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("open.rs"),
            "pub trait Open {\n    fn open(&self) {}\n}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("w.rs"),
            "struct IERS_B;\nimpl Open for IERS_B {}\nimpl IERS_B {\n    fn open(&self) {}\n}\nfn handle(x: IERS_B) {\n    x.open();\n}\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let own = scc_core::symbol_id(&idx.store.repo_id, "w.rs", "IERS_B.open");
        let tr = scc_core::symbol_id(&idx.store.repo_id, "open.rs", "Open.open");
        let handle = scc_core::symbol_id(&idx.store.repo_id, "w.rs", "handle");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == handle)
            .collect();
        assert!(
            calls.iter().any(|r| r.object == own),
            "inherent IERS_B.open must win: {calls:?}"
        );
        assert!(
            !calls.iter().any(|r| r.object == tr),
            "must not spray to Open.open: {calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.rust-trait-split verifies=REQ-implement-phase-24-of-scc-x-ripwire-lessons-absorb-rust-impl-trait-fo exercises=impl.scc.resolve.cha-bases
    fn index_rust_two_traits_unresolved() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(root.join("a.rs"), "pub trait A {\n    fn m(&self) {}\n}\n").unwrap();
        std::fs::write(root.join("b.rs"), "pub trait B {\n    fn m(&self) {}\n}\n").unwrap();
        std::fs::write(
            root.join("c.rs"),
            "struct C;\nimpl A for C {}\nimpl B for C {}\nfn handle(x: C) {\n    x.m();\n}\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let a = scc_core::symbol_id(&idx.store.repo_id, "a.rs", "A.m");
        let b = scc_core::symbol_id(&idx.store.repo_id, "b.rs", "B.m");
        let handle = scc_core::symbol_id(&idx.store.repo_id, "c.rs", "handle");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == handle)
            .collect();
        assert!(
            !calls.iter().any(|r| r.object == a || r.object == b),
            "two hitting traits must not spray: {calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.rust-trait-incremental verifies=REQ-implement-phase-24-of-scc-x-ripwire-lessons-absorb-rust-impl-trait-fo exercises=impl.scc.write.class-bases
    fn index_rust_trait_cha_survives_incremental_caller_edit() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("open.rs"),
            "pub trait Open {\n    fn open(&self) {}\n}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("iers_b.rs"),
            "struct IERS_B;\nimpl Open for IERS_B {}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("w.rs"),
            "fn handle(x: IERS_B) {\n    x.open();\n}\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        std::fs::write(
            root.join("w.rs"),
            "fn handle(x: IERS_B) {\n    x.open();\n    // touch\n}\n",
        )
        .unwrap();
        idx.index().unwrap();
        let base = scc_core::symbol_id(&idx.store.repo_id, "open.rs", "Open.open");
        let handle = scc_core::symbol_id(&idx.store.repo_id, "w.rs", "handle");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == handle)
            .collect();
        assert!(
            calls.iter().any(|r| r.object == base),
            "incremental caller edit must still CALL Open.open via persisted heritage: {calls:?}"
        );
        let (cold, _t2) = indexer_for(root);
        cold.index().unwrap();
        let cold_base = scc_core::symbol_id(&cold.store.repo_id, "open.rs", "Open.open");
        let cold_handle = scc_core::symbol_id(&cold.store.repo_id, "w.rs", "handle");
        let cold_hit = cold.store.all_relationships().unwrap().iter().any(|r| {
            r.predicate == scc_core::predicates::CALLS
                && r.subject == cold_handle
                && r.object == cold_base
        });
        assert!(cold_hit, "cold index must also CALL Open.open");
    }

    #[test]
    // trace:v1 id=test.scc.index.fn-alias verifies=REQ-implement-phase-25-of-scc-x-ripwire-lessons-absorb-extract-time-funct exercises=impl.scc.resolve.fn-alias
    fn index_pins_python_fn_alias_and_not_same_named_global() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("w.py"),
            "def helper():\n    return 1\ndef f():\n    return 2\ndef run():\n    f = helper\n    return f()\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let helper = scc_core::symbol_id(&idx.store.repo_id, "w.py", "helper");
        let global_f = scc_core::symbol_id(&idx.store.repo_id, "w.py", "f");
        let run = scc_core::symbol_id(&idx.store.repo_id, "w.py", "run");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == run)
            .collect();
        assert!(
            calls.iter().any(|r| r.object == helper),
            "run must CALL helper via alias: {calls:?}"
        );
        assert!(
            !calls.iter().any(|r| r.object == global_f),
            "must not spray to global f: {calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.fn-alias-langs verifies=REQ-implement-phase-25-of-scc-x-ripwire-lessons-absorb-extract-time-funct exercises=impl.scc.resolve.fn-alias
    fn index_pins_ts_go_rust_fn_alias_calls() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("w.ts"),
            "function helper() { return 1; }\nfunction f() { return 2; }\nfunction run() {\n  const f = helper;\n  return f();\n}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("w.go"),
            "package app\nfunc helper() {}\nfunc f() {}\nfunc run() {\n\tf := helper\n\tf()\n}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("w.rs"),
            "fn helper() {}\nfn f() {}\nfn run() {\n    let f = helper;\n    f();\n}\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let rels = idx.store.all_relationships().unwrap();
        for (path, caller) in [("w.ts", "run"), ("w.go", "run"), ("w.rs", "run")] {
            let helper = scc_core::symbol_id(&idx.store.repo_id, path, "helper");
            let global_f = scc_core::symbol_id(&idx.store.repo_id, path, "f");
            let run = scc_core::symbol_id(&idx.store.repo_id, path, caller);
            let calls: Vec<_> = rels
                .iter()
                .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == run)
                .collect();
            assert!(
                calls.iter().any(|r| r.object == helper),
                "{path} run must CALL helper via alias: {calls:?}"
            );
            assert!(
                !calls.iter().any(|r| r.object == global_f),
                "{path} must not spray to global f: {calls:?}"
            );
        }
    }

    #[test]
    // trace:v1 id=test.scc.index.fn-alias-incremental verifies=REQ-implement-phase-25-of-scc-x-ripwire-lessons-absorb-extract-time-funct exercises=impl.scc.extract.python.fn-alias
    fn index_fn_alias_survives_incremental_caller_edit() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(root.join("helpers.py"), "def helper():\n    return 1\n").unwrap();
        std::fs::write(
            root.join("w.py"),
            "from helpers import helper\ndef run():\n    f = helper\n    return f()\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        std::fs::write(
            root.join("w.py"),
            "from helpers import helper\ndef run():\n    f = helper\n    return f()  # touch\n",
        )
        .unwrap();
        idx.index().unwrap();
        let helper = scc_core::symbol_id(&idx.store.repo_id, "helpers.py", "helper");
        let run = scc_core::symbol_id(&idx.store.repo_id, "w.py", "run");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == run)
            .collect();
        assert!(
            calls.iter().any(|r| r.object == helper),
            "incremental caller edit must still CALL imported helper: {calls:?}"
        );
        let (cold, _t2) = indexer_for(root);
        cold.index().unwrap();
        let cold_helper = scc_core::symbol_id(&cold.store.repo_id, "helpers.py", "helper");
        let cold_run = scc_core::symbol_id(&cold.store.repo_id, "w.py", "run");
        let cold_hit = cold.store.all_relationships().unwrap().iter().any(|r| {
            r.predicate == scc_core::predicates::CALLS
                && r.subject == cold_run
                && r.object == cold_helper
        });
        assert!(cold_hit, "cold index must also CALL imported helper");
    }

    #[test]
    // trace:v1 id=test.scc.index.fn-alias-const verifies=REQ-implement-phase-25-of-scc-x-ripwire-lessons-absorb-extract-time-funct,REQ-implement-fix-pr-review-comments-without-collapsing-scc-type-script-no exercises=impl.scc.resolve.fn-alias
    fn index_pins_ts_function_valued_const_alias() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("w.ts"),
            "const helper = () => 1;\nconst LIMIT = 10;\nfunction f() { return 2; }\nfunction run() {\n  const g = helper;\n  return g();\n}\nfunction bad() {\n  const h = LIMIT;\n  return h();\n}\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let helper = scc_core::symbol_id(&idx.store.repo_id, "w.ts", "helper");
        let global_f = scc_core::symbol_id(&idx.store.repo_id, "w.ts", "f");
        let run = scc_core::symbol_id(&idx.store.repo_id, "w.ts", "run");
        let bad = scc_core::symbol_id(&idx.store.repo_id, "w.ts", "bad");
        let rels = idx.store.all_relationships().unwrap();
        let run_calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == run)
            .collect();
        assert!(
            run_calls.iter().any(|r| r.object == helper),
            "run must CALL function-valued const helper: {run_calls:?}"
        );
        assert!(
            !run_calls.iter().any(|r| r.object == global_f),
            "must not spray to global f: {run_calls:?}"
        );
        let bad_calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == bad)
            .collect();
        assert!(
            !bad_calls.iter().any(|r| r.object == helper),
            "LIMIT alias must not pin helper: {bad_calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.rule3-include-file verifies=REQ-implement-phase-26-of-scc-x-ripwire-lessons-absorb-rule-3-import-incl exercises=impl.scc.resolve.rule3-include-file
    fn index_rule3_python_wildcard_pins_unique_imported_helper() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("a.py"),
            "def helper():\n    return 1\ndef foo():\n    return 0\n",
        )
        .unwrap();
        std::fs::write(root.join("b.py"), "def helper():\n    return 2\n").unwrap();
        std::fs::write(
            root.join("w.py"),
            "from a import *\ndef run():\n    return helper()\n",
        )
        .unwrap();
        std::fs::write(
            root.join("both.py"),
            "from a import *\nfrom b import *\ndef run():\n    return helper()\n",
        )
        .unwrap();
        std::fs::write(root.join("neither.py"), "def run():\n    return helper()\n").unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let a_helper = scc_core::symbol_id(&idx.store.repo_id, "a.py", "helper");
        let b_helper = scc_core::symbol_id(&idx.store.repo_id, "b.py", "helper");
        let run = scc_core::symbol_id(&idx.store.repo_id, "w.py", "run");
        let both = scc_core::symbol_id(&idx.store.repo_id, "both.py", "run");
        let neither = scc_core::symbol_id(&idx.store.repo_id, "neither.py", "run");
        let rels = idx.store.all_relationships().unwrap();
        let run_calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == run)
            .collect();
        assert!(
            run_calls.iter().any(|r| r.object == a_helper),
            "wildcard import of a must CALL a.helper: {run_calls:?}"
        );
        assert!(
            !run_calls.iter().any(|r| r.object == b_helper),
            "must not spray to b.helper: {run_calls:?}"
        );
        let both_calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == both)
            .collect();
        assert!(
            !both_calls.iter().any(|r| r.object == a_helper)
                && !both_calls.iter().any(|r| r.object == b_helper),
            "both imported defining files must stay unresolved: {both_calls:?}"
        );
        let neither_calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == neither)
            .collect();
        assert!(
            !neither_calls.iter().any(|r| r.object == a_helper)
                && !neither_calls.iter().any(|r| r.object == b_helper),
            "no import must not spray: {neither_calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.rule3-langs verifies=REQ-implement-phase-26-of-scc-x-ripwire-lessons-absorb-rule-3-import-incl exercises=impl.scc.resolve.rule3-include-file
    fn index_rule3_ts_imported_file_pins_without_named_helper() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("a.ts"),
            "export function helper() { return 1; }\nexport function foo() { return 0; }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("b.ts"),
            "export function helper() { return 2; }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("w.ts"),
            "import { foo } from \"./a\";\nexport function run() { return helper(); }\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let a_helper = scc_core::symbol_id(&idx.store.repo_id, "a.ts", "helper");
        let b_helper = scc_core::symbol_id(&idx.store.repo_id, "b.ts", "helper");
        let run = scc_core::symbol_id(&idx.store.repo_id, "w.ts", "run");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == run)
            .collect();
        assert!(
            calls.iter().any(|r| r.object == a_helper),
            "importing ./a must CALL a.helper even when helper is not named: {calls:?}"
        );
        assert!(
            !calls.iter().any(|r| r.object == b_helper),
            "must not spray to b.helper: {calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.rule3-incremental verifies=REQ-implement-phase-26-of-scc-x-ripwire-lessons-absorb-rule-3-import-incl exercises=impl.scc.resolve.rule3-include-file
    fn index_rule3_survives_incremental_caller_edit() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("pkg")).unwrap();
        std::fs::create_dir_all(root.join("other")).unwrap();
        std::fs::write(
            root.join("pkg/a.py"),
            "def helper():\n    return 1\ndef foo():\n    return 0\n",
        )
        .unwrap();
        std::fs::write(root.join("other/a.py"), "def helper():\n    return 2\n").unwrap();
        std::fs::write(
            root.join("w.py"),
            "from pkg.a import foo\ndef run():\n    return helper()\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        std::fs::write(
            root.join("w.py"),
            "from pkg.a import foo\ndef run():\n    return helper()  # touch\n",
        )
        .unwrap();
        idx.index().unwrap();
        let pkg = scc_core::symbol_id(&idx.store.repo_id, "pkg/a.py", "helper");
        let other = scc_core::symbol_id(&idx.store.repo_id, "other/a.py", "helper");
        let run = scc_core::symbol_id(&idx.store.repo_id, "w.py", "run");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == run)
            .collect();
        assert!(
            calls.iter().any(|r| r.object == pkg),
            "path-precise pkg.a must pin after incremental edit: {calls:?}"
        );
        assert!(
            !calls.iter().any(|r| r.object == other),
            "must not basename-guess other/a.py: {calls:?}"
        );
        let (cold, _t2) = indexer_for(root);
        cold.index().unwrap();
        let cold_pkg = scc_core::symbol_id(&cold.store.repo_id, "pkg/a.py", "helper");
        let cold_run = scc_core::symbol_id(&cold.store.repo_id, "w.py", "run");
        let cold_hit = cold.store.all_relationships().unwrap().iter().any(|r| {
            r.predicate == scc_core::predicates::CALLS
                && r.subject == cold_run
                && r.object == cold_pkg
        });
        assert!(cold_hit, "cold index must also CALL pkg/a.py helper");
    }

    #[test]
    // trace:v1 id=test.scc.index.rust-import verifies=REQ-implement-phase-27-of-scc-x-ripwire-lessons-absorb-rust-step-a-path-p exercises=impl.scc.resolve.rust-import
    fn index_rust_crate_use_pins_named_helper_not_decoy() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src/geo")).unwrap();
        std::fs::create_dir_all(root.join("src/other")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "mod geo;\nmod util;\n").unwrap();
        std::fs::write(
            root.join("src/geo/mod.rs"),
            "pub fn helper() -> i32 { 1 }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/other/mod.rs"),
            "pub fn helper() -> i32 { 9 }\n",
        )
        .unwrap();
        std::fs::write(root.join("src/util.rs"), "pub fn utilfn() -> i32 { 2 }\n").unwrap();
        std::fs::write(
            root.join("src/consumer.rs"),
            "use crate::geo::helper;\nuse crate::util::utilfn;\nfn run() {\n    helper();\n    utilfn();\n}\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let geo = scc_core::symbol_id(&idx.store.repo_id, "src/geo/mod.rs", "helper");
        let decoy = scc_core::symbol_id(&idx.store.repo_id, "src/other/mod.rs", "helper");
        let util = scc_core::symbol_id(&idx.store.repo_id, "src/util.rs", "utilfn");
        let run = scc_core::symbol_id(&idx.store.repo_id, "src/consumer.rs", "run");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == run)
            .collect();
        assert!(
            calls.iter().any(|r| r.object == geo),
            "crate::geo::helper must CALL geo/mod.rs helper: {calls:?}"
        );
        assert!(
            !calls.iter().any(|r| r.object == decoy),
            "must not basename-guess other/mod.rs: {calls:?}"
        );
        assert!(
            calls.iter().any(|r| r.object == util),
            "crate::util::utilfn must CALL util.rs: {calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.rust-import-degrade verifies=REQ-implement-phase-27-of-scc-x-ripwire-lessons-absorb-rust-step-a-path-p exercises=impl.scc.resolve.rust-import
    fn index_rust_crate_use_degrades_when_rs_and_mod_rs_both_exist() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src/amb")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "mod amb;\n").unwrap();
        std::fs::write(root.join("src/amb.rs"), "pub fn dupfn() -> i32 { 1 }\n").unwrap();
        std::fs::write(root.join("src/amb/mod.rs"), "pub fn dupfn() -> i32 { 2 }\n").unwrap();
        std::fs::write(
            root.join("src/caller.rs"),
            "use crate::amb::dupfn;\nfn run() { dupfn(); }\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let a = scc_core::symbol_id(&idx.store.repo_id, "src/amb.rs", "dupfn");
        let b = scc_core::symbol_id(&idx.store.repo_id, "src/amb/mod.rs", "dupfn");
        let run = scc_core::symbol_id(&idx.store.repo_id, "src/caller.rs", "run");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == run)
            .collect();
        assert!(
            !calls.iter().any(|r| r.object == a) && !calls.iter().any(|r| r.object == b),
            "amb.rs + amb/mod.rs must not guess a CALL: {calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.python-import verifies=REQ-implement-phase-28-of-scc-x-ripwire-lessons-absorb-python-and-type-scr exercises=impl.scc.resolve.python-import
    fn index_python_import_pins_named_not_decoy() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("pkg")).unwrap();
        std::fs::create_dir_all(root.join("other")).unwrap();
        std::fs::create_dir_all(root.join("rel")).unwrap();
        std::fs::create_dir_all(root.join("pkg/sub")).unwrap();
        std::fs::write(root.join("a.py"), "def widget():\n    return 1\n").unwrap();
        std::fs::write(root.join("other/a.py"), "def widget():\n    return 9\n").unwrap();
        std::fs::write(root.join("pkg/mod.py"), "def gadget():\n    return 2\n").unwrap();
        std::fs::write(root.join("other/mod.py"), "def gadget():\n    return 8\n").unwrap();
        std::fs::write(root.join("pkg/__init__.py"), "def pkginit():\n    return 3\n").unwrap();
        std::fs::write(root.join("rel/sibling.py"), "def sib():\n    return 4\n").unwrap();
        std::fs::write(root.join("pkg/models.py"), "def sib():\n    return 5\n").unwrap();
        std::fs::write(root.join("pkg/sub/models.py"), "def sib():\n    return 6\n").unwrap();
        std::fs::write(
            root.join("caller.py"),
            "import a\nfrom pkg.mod import gadget\nimport pkg\ndef use_a():\n    return widget()\ndef use_pkgmod():\n    return gadget()\ndef use_pkginit():\n    return pkginit()\n",
        )
        .unwrap();
        std::fs::write(
            root.join("rel/relcaller.py"),
            "from .sibling import sib\ndef use_rel():\n    return sib()\n",
        )
        .unwrap();
        std::fs::write(
            root.join("pkg/sub/w.py"),
            "from ..models import sib\ndef use_parent():\n    return sib()\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let rid = idx.store.repo_id.clone();
        let rels = idx.store.all_relationships().unwrap();
        let calls_of = |file: &str, func: &str| {
            let sub = scc_core::symbol_id(&rid, file, func);
            rels.iter()
                .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == sub)
                .cloned()
                .collect::<Vec<_>>()
        };
        let a_widget = scc_core::symbol_id(&rid, "a.py", "widget");
        let decoy_a = scc_core::symbol_id(&rid, "other/a.py", "widget");
        let use_a = calls_of("caller.py", "use_a");
        assert!(
            use_a.iter().any(|r| r.object == a_widget),
            "import a must CALL a.py widget: {use_a:?}"
        );
        assert!(
            !use_a.iter().any(|r| r.object == decoy_a),
            "must not basename-guess other/a.py: {use_a:?}"
        );
        let gadget = scc_core::symbol_id(&rid, "pkg/mod.py", "gadget");
        let decoy_g = scc_core::symbol_id(&rid, "other/mod.py", "gadget");
        let use_pkgmod = calls_of("caller.py", "use_pkgmod");
        assert!(
            use_pkgmod.iter().any(|r| r.object == gadget),
            "from pkg.mod import gadget must CALL pkg/mod.py: {use_pkgmod:?}"
        );
        assert!(
            !use_pkgmod.iter().any(|r| r.object == decoy_g),
            "must not basename-guess other/mod.py: {use_pkgmod:?}"
        );
        let pkginit = scc_core::symbol_id(&rid, "pkg/__init__.py", "pkginit");
        let use_pkginit = calls_of("caller.py", "use_pkginit");
        assert!(
            use_pkginit.iter().any(|r| r.object == pkginit),
            "import pkg must CALL pkg/__init__.py pkginit: {use_pkginit:?}"
        );
        let sib = scc_core::symbol_id(&rid, "rel/sibling.py", "sib");
        let use_rel = calls_of("rel/relcaller.py", "use_rel");
        assert!(
            use_rel.iter().any(|r| r.object == sib),
            "from .sibling must CALL rel/sibling.py: {use_rel:?}"
        );
        let parent = scc_core::symbol_id(&rid, "pkg/models.py", "sib");
        let child = scc_core::symbol_id(&rid, "pkg/sub/models.py", "sib");
        let use_parent = calls_of("pkg/sub/w.py", "use_parent");
        assert!(
            use_parent.iter().any(|r| r.object == parent),
            "from ..models must CALL pkg/models.py: {use_parent:?}"
        );
        assert!(
            !use_parent.iter().any(|r| r.object == child),
            "from ..models must not stay in pkg/sub/models.py: {use_parent:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.python-import-degrade verifies=REQ-implement-phase-28-of-scc-x-ripwire-lessons-absorb-python-and-type-scr exercises=impl.scc.resolve.python-import
    fn index_python_import_degrades_when_py_and_init_both_exist() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("pkg")).unwrap();
        std::fs::write(root.join("pkg.py"), "def pkginit():\n    return 1\n").unwrap();
        std::fs::write(root.join("pkg/__init__.py"), "def pkginit():\n    return 2\n").unwrap();
        std::fs::write(
            root.join("caller.py"),
            "import pkg\ndef run():\n    return pkginit()\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let a = scc_core::symbol_id(&idx.store.repo_id, "pkg.py", "pkginit");
        let b = scc_core::symbol_id(&idx.store.repo_id, "pkg/__init__.py", "pkginit");
        let run = scc_core::symbol_id(&idx.store.repo_id, "caller.py", "run");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == run)
            .collect();
        assert!(
            !calls.iter().any(|r| r.object == a) && !calls.iter().any(|r| r.object == b),
            "pkg.py + pkg/__init__.py must not guess a CALL: {calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.ts-import verifies=REQ-implement-phase-28-of-scc-x-ripwire-lessons-absorb-python-and-type-scr exercises=impl.scc.resolve.ts-import
    fn index_ts_relative_pins_named_not_decoy() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::fs::create_dir_all(root.join("other")).unwrap();
        std::fs::create_dir_all(root.join("idx")).unwrap();
        std::fs::write(root.join("x.ts"), "export function helper() { return 1; }\n").unwrap();
        std::fs::write(
            root.join("other/x.ts"),
            "export function helper() { return 9; }\n",
        )
        .unwrap();
        std::fs::write(root.join("a/b.ts"), "export function widget() { return 2; }\n").unwrap();
        std::fs::write(
            root.join("other/b.ts"),
            "export function widget() { return 8; }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("idx/index.ts"),
            "export function idxfn() { return 3; }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("react.ts"),
            "export function createElement() { return 0; }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("caller.ts"),
            "import { helper } from \"./x\";\nimport { widget } from \"./a/b\";\nimport { idxfn } from \"./idx\";\nimport React from \"react\";\nexport function useHelper() { return helper(); }\nexport function useWidget() { return widget(); }\nexport function useIdx() { return idxfn(); }\nexport function useReact() { return createElement(); }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("other/caller2.ts"),
            "import { helper } from \"./x\";\nexport function useOther() { return helper(); }\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let rid = idx.store.repo_id.clone();
        let rels = idx.store.all_relationships().unwrap();
        let calls_of = |file: &str, func: &str| {
            let sub = scc_core::symbol_id(&rid, file, func);
            rels.iter()
                .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == sub)
                .cloned()
                .collect::<Vec<_>>()
        };
        let helper = scc_core::symbol_id(&rid, "x.ts", "helper");
        let decoy = scc_core::symbol_id(&rid, "other/x.ts", "helper");
        let use_helper = calls_of("caller.ts", "useHelper");
        assert!(
            use_helper.iter().any(|r| r.object == helper),
            "from './x' must CALL x.ts helper: {use_helper:?}"
        );
        assert!(
            !use_helper.iter().any(|r| r.object == decoy),
            "must not basename-guess other/x.ts: {use_helper:?}"
        );
        let widget = scc_core::symbol_id(&rid, "a/b.ts", "widget");
        let decoy_w = scc_core::symbol_id(&rid, "other/b.ts", "widget");
        let use_widget = calls_of("caller.ts", "useWidget");
        assert!(
            use_widget.iter().any(|r| r.object == widget),
            "from './a/b' must CALL a/b.ts: {use_widget:?}"
        );
        assert!(
            !use_widget.iter().any(|r| r.object == decoy_w),
            "must not basename-guess other/b.ts: {use_widget:?}"
        );
        let idxfn = scc_core::symbol_id(&rid, "idx/index.ts", "idxfn");
        let use_idx = calls_of("caller.ts", "useIdx");
        assert!(
            use_idx.iter().any(|r| r.object == idxfn),
            "from './idx' must CALL idx/index.ts: {use_idx:?}"
        );
        let other_h = scc_core::symbol_id(&rid, "other/x.ts", "helper");
        let use_other = calls_of("other/caller2.ts", "useOther");
        assert!(
            use_other.iter().any(|r| r.object == other_h),
            "other/ from './x' must CALL other/x.ts: {use_other:?}"
        );
        let react = scc_core::symbol_id(&rid, "react.ts", "createElement");
        let use_react = calls_of("caller.ts", "useReact");
        assert!(
            !use_react.iter().any(|r| r.object == react),
            "bare react must not CALL in-repo react.ts: {use_react:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.ts-import-degrade verifies=REQ-implement-phase-28-of-scc-x-ripwire-lessons-absorb-python-and-type-scr exercises=impl.scc.resolve.ts-import
    fn index_ts_relative_degrades_when_file_and_index_both_exist() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("x")).unwrap();
        std::fs::write(root.join("x.ts"), "export function helper() { return 1; }\n").unwrap();
        std::fs::write(
            root.join("x/index.ts"),
            "export function helper() { return 2; }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("caller.ts"),
            "import { helper } from \"./x\";\nexport function run() { return helper(); }\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let a = scc_core::symbol_id(&idx.store.repo_id, "x.ts", "helper");
        let b = scc_core::symbol_id(&idx.store.repo_id, "x/index.ts", "helper");
        let run = scc_core::symbol_id(&idx.store.repo_id, "caller.ts", "run");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == run)
            .collect();
        assert!(
            !calls.iter().any(|r| r.object == a) && !calls.iter().any(|r| r.object == b),
            "x.ts + x/index.ts must not guess a CALL: {calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.go-import verifies=REQ-implement-phase-29-of-scc-x-ripwire-lessons-absorb-remaining-language exercises=impl.scc.resolve.go-import
    fn index_go_import_pins_unique_package_not_decoy_or_py() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("other")).unwrap();
        std::fs::write(
            root.join("store.go"),
            "package store\n\nfunc Helper() int { return 1 }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("other/store.go"),
            "package store\n\nfunc Helper() int { return 9 }\n",
        )
        .unwrap();
        std::fs::write(root.join("fmt.py"), "def Println(*args):\n    return 0\n").unwrap();
        std::fs::write(
            root.join("main.go"),
            "package main\n\nimport (\n\t\"fmt\"\n\t\"store\"\n)\n\nfunc useStore() int { return store.Helper() }\nfunc useFmt() { fmt.Println(\"x\") }\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let rid = idx.store.repo_id.clone();
        let rels = idx.store.all_relationships().unwrap();
        let calls_of = |file: &str, func: &str| {
            let sub = scc_core::symbol_id(&rid, file, func);
            rels.iter()
                .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == sub)
                .cloned()
                .collect::<Vec<_>>()
        };
        let helper = scc_core::symbol_id(&rid, "store.go", "Helper");
        let decoy = scc_core::symbol_id(&rid, "other/store.go", "Helper");
        let use_store = calls_of("main.go", "useStore");
        assert!(
            use_store.iter().any(|r| r.object == helper),
            "import store must CALL store.go Helper: {use_store:?}"
        );
        assert!(
            !use_store.iter().any(|r| r.object == decoy),
            "must not basename-guess other/store.go: {use_store:?}"
        );
        let py_println = scc_core::symbol_id(&rid, "fmt.py", "Println");
        let use_fmt = calls_of("main.go", "useFmt");
        assert!(
            !use_fmt.iter().any(|r| r.object == py_println),
            "import fmt must not steal fmt.py: {use_fmt:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.go-import-expanded verifies=REQ-implement-phase-29-of-scc-x-ripwire-lessons-absorb-remaining-language exercises=impl.scc.resolve.go-import,impl.scc.resolve.import-expanded
    fn index_go_multi_file_package_expands_and_rule3_pins_unique_helper() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("pkg")).unwrap();
        std::fs::write(
            root.join("pkg/a.go"),
            "package pkg\n\nfunc helper() int { return 1 }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("pkg/b.go"),
            "package pkg\n\nfunc other() int { return 2 }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("pkg/a_test.go"),
            "package pkg\n\nfunc helper() int { return 3 }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("decoy.go"),
            "package decoy\n\nfunc helper() int { return 9 }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("main.go"),
            "package main\n\nimport \"pkg\"\n\nfunc run() int { return pkg.helper() }\nfunc bare() int { return helper() }\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let rid = idx.store.repo_id.clone();
        let rels = idx.store.all_relationships().unwrap();
        let calls_of = |file: &str, func: &str| {
            let sub = scc_core::symbol_id(&rid, file, func);
            rels.iter()
                .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == sub)
                .cloned()
                .collect::<Vec<_>>()
        };
        let helper = scc_core::symbol_id(&rid, "pkg/a.go", "helper");
        let decoy = scc_core::symbol_id(&rid, "decoy.go", "helper");
        let test_h = scc_core::symbol_id(&rid, "pkg/a_test.go", "helper");
        let run = calls_of("main.go", "run");
        assert!(
            run.iter().any(|r| r.object == helper),
            "pkg.helper must CALL pkg/a.go helper: {run:?}"
        );
        assert!(
            !run.iter().any(|r| r.object == decoy),
            "must not spray to decoy.go helper: {run:?}"
        );
        assert!(
            !run.iter().any(|r| r.object == test_h),
            "_test.go must not win the package member: {run:?}"
        );
        let bare = calls_of("main.go", "bare");
        assert!(
            bare.iter().any(|r| r.object == helper),
            "bare helper() must Rule-3 pin unique imported pkg/a.go: {bare:?}"
        );
        assert!(
            !bare.iter().any(|r| r.object == decoy)
                && !bare.iter().any(|r| r.object == test_h),
            "bare helper() must not guess decoy or _test.go: {bare:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.go-import-degrade verifies=REQ-implement-phase-29-of-scc-x-ripwire-lessons-absorb-remaining-language exercises=impl.scc.resolve.go-import
    fn index_go_import_degrades_when_file_and_dir_both_exist() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("pkg")).unwrap();
        std::fs::write(
            root.join("pkg.go"),
            "package pkg\n\nfunc Helper() int { return 1 }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("pkg/a.go"),
            "package pkg\n\nfunc Helper() int { return 2 }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("main.go"),
            "package main\n\nimport \"pkg\"\n\nfunc run() int { return pkg.Helper() }\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let a = scc_core::symbol_id(&idx.store.repo_id, "pkg.go", "Helper");
        let b = scc_core::symbol_id(&idx.store.repo_id, "pkg/a.go", "Helper");
        let run = scc_core::symbol_id(&idx.store.repo_id, "main.go", "run");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == run)
            .collect();
        assert!(
            !calls.iter().any(|r| r.object == a) && !calls.iter().any(|r| r.object == b),
            "pkg.go + pkg/ must not guess a CALL: {calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.java-import verifies=REQ-implement-phase-29-of-scc-x-ripwire-lessons-absorb-remaining-language exercises=impl.scc.resolve.java-import
    fn index_java_import_pins_path_precise_type_not_decoy() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("com/foo")).unwrap();
        std::fs::create_dir_all(root.join("other")).unwrap();
        std::fs::write(
            root.join("com/foo/Bar.java"),
            "package com.foo;\npublic class Bar {\n  public static int helper() { return 1; }\n}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("other/Bar.java"),
            "package other;\npublic class Bar {\n  public static int helper() { return 9; }\n}\n",
        )
        .unwrap();
        std::fs::write(root.join("Bar.py"), "def helper():\n    return 0\n").unwrap();
        std::fs::write(
            root.join("Main.java"),
            "import com.foo.Bar;\npublic class Main {\n  static int useBar() { return Bar.helper(); }\n  static int usePy() { return helper(); }\n}\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let rid = idx.store.repo_id.clone();
        let rels = idx.store.all_relationships().unwrap();
        let calls_of = |file: &str, func: &str| {
            let sub = scc_core::symbol_id(&rid, file, func);
            rels.iter()
                .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == sub)
                .cloned()
                .collect::<Vec<_>>()
        };
        let helper = scc_core::symbol_id(&rid, "com/foo/Bar.java", "Bar.helper");
        let decoy = scc_core::symbol_id(&rid, "other/Bar.java", "Bar.helper");
        let py = scc_core::symbol_id(&rid, "Bar.py", "helper");
        let use_bar = calls_of("Main.java", "Main.useBar");
        assert!(
            use_bar.iter().any(|r| r.object == helper),
            "import com.foo.Bar must CALL com/foo/Bar.java: {use_bar:?}"
        );
        assert!(
            !use_bar.iter().any(|r| r.object == decoy),
            "must not basename-guess other/Bar.java: {use_bar:?}"
        );
        let use_py = calls_of("Main.java", "Main.usePy");
        assert!(
            !use_py.iter().any(|r| r.object == py),
            "Java must not steal Bar.py: {use_py:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.java-import-star verifies=REQ-implement-phase-29-of-scc-x-ripwire-lessons-absorb-remaining-language exercises=impl.scc.resolve.java-import
    fn index_java_star_import_does_not_guess() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("com/foo")).unwrap();
        std::fs::create_dir_all(root.join("other")).unwrap();
        std::fs::write(
            root.join("com/foo/Bar.java"),
            "package com.foo;\npublic class Bar {\n  public static int helper() { return 1; }\n}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("other/Bar.java"),
            "package other;\npublic class Bar {\n  public static int helper() { return 9; }\n}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("StarMain.java"),
            "import com.foo.*;\npublic class StarMain {\n  static int useBar() { return Bar.helper(); }\n}\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let a = scc_core::symbol_id(&idx.store.repo_id, "com/foo/Bar.java", "Bar.helper");
        let b = scc_core::symbol_id(&idx.store.repo_id, "other/Bar.java", "Bar.helper");
        let run = scc_core::symbol_id(&idx.store.repo_id, "StarMain.java", "StarMain.useBar");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == run)
            .collect();
        assert!(
            !calls.iter().any(|r| r.object == a) && !calls.iter().any(|r| r.object == b),
            "star import must not guess a Bar.helper CALL: {calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.java-import-maven verifies=REQ-implement-phase-29-of-scc-x-ripwire-lessons-absorb-remaining-language exercises=impl.scc.resolve.java-import
    fn index_java_maven_source_root_unique_pin() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src/main/java/com/example")).unwrap();
        std::fs::write(
            root.join("src/main/java/com/example/Service.java"),
            "package com.example;\npublic class Service {\n  public static int save() { return 1; }\n}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("App.java"),
            "import com.example.Service;\npublic class App {\n  static int run() { return Service.save(); }\n}\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let save = scc_core::symbol_id(
            &idx.store.repo_id,
            "src/main/java/com/example/Service.java",
            "Service.save",
        );
        let run = scc_core::symbol_id(&idx.store.repo_id, "App.java", "App.run");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == run)
            .collect();
        assert!(
            calls.iter().any(|r| r.object == save),
            "unique src/main/java Service must pin: {calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.c-include verifies=REQ-implement-phase-30-of-scc-x-ripwire-lessons-absorb-c-and-c-extracto exercises=impl.scc.resolve.c-include,impl.scc.extract.cfamily
    fn index_c_quote_include_rule3_pins_unique_header_not_decoy() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("other")).unwrap();
        std::fs::write(
            root.join("src/foo.h"),
            "int helper(void) { return 1; }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("other/foo.h"),
            "int helper(void) { return 9; }\n",
        )
        .unwrap();
        std::fs::write(root.join("fmt.py"), "def helper():\n    return 0\n").unwrap();
        std::fs::write(
            root.join("src/main.c"),
            "#include \"foo.h\"\nint main(void) { return helper(); }\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        let report = idx.index().unwrap();
        assert!(
            report.analysis_quality.files.parsed >= 1,
            "C must count as parsed, not unsupported: {:?}",
            report.analysis_quality
        );
        let rid = idx.store.repo_id.clone();
        let rels = idx.store.all_relationships().unwrap();
        let main = scc_core::symbol_id(&rid, "src/main.c", "main");
        let helper = scc_core::symbol_id(&rid, "src/foo.h", "helper");
        let decoy = scc_core::symbol_id(&rid, "other/foo.h", "helper");
        let py = scc_core::symbol_id(&rid, "fmt.py", "helper");
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == main)
            .collect();
        assert!(
            calls.iter().any(|r| r.object == helper),
            "quote include must Rule-3 pin unique src/foo.h helper: {calls:?}"
        );
        assert!(
            !calls.iter().any(|r| r.object == decoy),
            "must not basename-guess other/foo.h: {calls:?}"
        );
        assert!(
            !calls.iter().any(|r| r.object == py),
            "C must not steal fmt.py: {calls:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.c-angle-include verifies=REQ-implement-phase-30-of-scc-x-ripwire-lessons-absorb-c-and-c-extracto exercises=impl.scc.resolve.c-include
    fn index_c_angle_include_does_not_pin_in_repo_header() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/stdio.h"),
            "int helper(void) { return 1; }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/main.c"),
            "#include <stdio.h>\nint main(void) { return helper(); }\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let helper = scc_core::symbol_id(&idx.store.repo_id, "src/stdio.h", "helper");
        let main = scc_core::symbol_id(&idx.store.repo_id, "src/main.c", "main");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == main)
            .collect();
        assert!(
            !calls.iter().any(|r| r.object == helper),
            "angle include must not pin in-repo stdio.h: {calls:?}"
        );
    }

    #[test]
    fn security_configrefs_upgrade_purges_stale_entities_and_fts() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("app.py"),
            "import os\n\nx = os.getenv(\"REAL_KEY\")\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let repo = idx.store.repo_id.clone();
        let leaked = scc_core::Entity::new(
            scc_core::entity_id(&repo, scc_core::kinds::CONFIGURATION, "sk-live-secret"),
            scc_core::kinds::CONFIGURATION,
            "sk-live-secret",
        );
        idx.store.insert_entity(&leaked, &["app.py".into()]).unwrap();
        let orphan = scc_core::Entity::new(
            "repo://gone/configuration/sk-orphan-secret~000000",
            scc_core::kinds::CONFIGURATION,
            "sk-orphan-secret",
        );
        idx.store.insert_entity(&orphan, &["app.py".into()]).unwrap();
        idx.store
            .conn
            .execute(
                "DELETE FROM entities WHERE id = ?1",
                scc_store::rusqlite::params![&orphan.id],
            )
            .unwrap();
        idx.store.meta_set("configrefs_version", "1").unwrap();

        idx.index().unwrap();

        assert!(idx.store.get_entity(&leaked.id).unwrap().is_none());
        for (label, id) in [("leaked", &leaked.id), ("orphan", &orphan.id)] {
            let fts: i64 = idx
                .store
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM entities_fts WHERE id = ?1",
                    scc_store::rusqlite::params![id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(fts, 0, "stale {label} FTS row survived upgrade");
        }
        let real = scc_core::entity_id(&repo, scc_core::kinds::CONFIGURATION, "REAL_KEY");
        assert!(idx.store.get_entity(&real).unwrap().is_some());
        assert!(idx
            .store
            .search_entities("sk-live-secret", 10)
            .unwrap()
            .is_empty());
        assert_eq!(
            idx.store.meta_get("configrefs_version").unwrap().as_deref(),
            Some(configrefs::SCANNER_VERSION)
        );
    }

    #[test]
    // trace:v1 id=test.scc.index.cpp-method verifies=REQ-implement-phase-30-of-scc-x-ripwire-lessons-absorb-c-and-c-extracto exercises=impl.scc.extract.cfamily
    fn index_cpp_class_method_this_call_pins() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/foo.cpp"),
            "class Foo {\n public:\n  void bar() {}\n  void run() { this->bar(); }\n};\n",
        )
        .unwrap();
        let (idx, _t) = indexer_for(root);
        idx.index().unwrap();
        let bar = scc_core::symbol_id(&idx.store.repo_id, "src/foo.cpp", "Foo.bar");
        let run = scc_core::symbol_id(&idx.store.repo_id, "src/foo.cpp", "Foo.run");
        let rels = idx.store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == run)
            .collect();
        assert!(
            calls.iter().any(|r| r.object == bar),
            "this->bar() must CALL Foo.bar: {calls:?}"
        );
    }
}
