//! Reality Compiler: normalize extraction + resolution output into
//! evidence-backed store rows (docs/SYSTEM_DESIGN.md §4).
//!
//! All ids are content-derived and deterministic: re-indexing the same
//! content produces identical ids, which makes full-vs-incremental
//! equivalence tests exact (docs/TEST_PLAN.md §7).

use crate::model::{
    store_ref_fingerprint, ExtractedFile, ImportType, Route, StoreOp, StoreRef, SymbolKind, Test,
    TestKind,
};
use crate::resolve::{ResolvedCall, ResolvedImport, SymbolIndex};
use scc_core::kinds;
use scc_core::{entity_id, resolution::confidence, Evidence, Provenance, Relationship};
use scc_store::Store;
use std::collections::{BTreeMap, BTreeSet};

// trace:v1 id=impl.scc.write work=WORK-SCC-013 satisfies=REQ-SCC-IR
pub fn rel_id(parts: &[&str]) -> String {
    let mut h = blake3::Hasher::new();
    for p in parts {
        h.update(p.as_bytes());
        h.update(b"|");
    }
    format!("rel:{}", &h.finalize().to_hex()[..12])
}

pub fn evidence_id(path: &str, kind: &str, symbol: &str, line: u32) -> String {
    let mut h = blake3::Hasher::new();
    h.update(path.as_bytes());
    h.update(kind.as_bytes());
    h.update(symbol.as_bytes());
    h.update(line.to_string().as_bytes());
    format!("evidence:{}", &h.finalize().to_hex()[..12])
}

/// Evidence identity for one call site. When the extractor recorded the
/// callee token column, include it so two same-callee calls on one line keep
/// distinct evidence rows (issue #34). Without a column the legacy
/// `(path, kind, symbol, line)` identity is preserved for old stores.
// trace:exempt reason=internal-detail
pub fn call_evidence_id(path: &str, callee: &str, line: u32, column: Option<u32>) -> String {
    let Some(column) = column else {
        return evidence_id(path, "call", callee, line);
    };
    let mut h = blake3::Hasher::new();
    h.update(path.as_bytes());
    h.update(b"call");
    h.update(callee.as_bytes());
    h.update(line.to_string().as_bytes());
    h.update(b":");
    h.update(column.to_string().as_bytes());
    format!("evidence:{}", &h.finalize().to_hex()[..12])
}

/// CLASS entity heritage for Rule 2c CHA. Never stamped on FILE entities.
// trace:v1 id=impl.scc.write.class-bases work=WORK-phase-22-of-scc-x-ripwire-lessons-absorb-rule-2c-cha-method-on-type-or-ba satisfies=REQ-implement-phase-22-of-scc-x-ripwire-lessons-absorb-rule-2c-cha-meth implements=PLAN-phase-22-of-scc-x-ripwire-lessons-absorb-rule-2c-cha-method-on-type-or-ba
fn class_bases_for_symbol<'a>(
    kind: SymbolKind,
    name: &str,
    ef: &'a ExtractedFile,
) -> Option<&'a Vec<String>> {
    if !matches!(
        kind,
        SymbolKind::Class | SymbolKind::Interface | SymbolKind::Type
    ) {
        return None;
    }
    ef.class_bases
        .iter()
        .find(|(n, bases)| n == name && !bases.is_empty())
        .map(|(_, bases)| bases)
}

// trace:exempt reason=internal-detail
pub struct Writer<'a> {
    pub store: &'a Store,
    pub repo_id: &'a str,
    pub revision: &'a str,
}

/// Per-file write result for the indexer.
pub struct WrittenFile {
    pub symbol_ids: Vec<(String, String)>, // (name, entity id)
    pub resolved_calls: Vec<ResolvedCall>,
    pub routes: Vec<Route>,
    pub tests: Vec<Test>,
    pub store_refs: Vec<StoreRef>,
}

// trace:exempt reason=internal-detail
impl<'a> Writer<'a> {
    pub fn new(store: &'a Store, repo_id: &'a str, revision: &'a str) -> Self {
        Writer { store, repo_id, revision }
    }

    fn ev(&self, path: &str, kind: &str, symbol: &str, line: u32) -> Evidence {
        let mut e = Evidence::source(
            evidence_id(path, kind, symbol, line),
            path,
        );
        e.symbol = Some(symbol.to_string());
        e.start_line = Some(line);
        e.revision = Some(self.revision.to_string());
        e.extractor = Some("scc-native".to_string());
        e.extractor_version = Some(env!("CARGO_PKG_VERSION").to_string());
        let _ = kind;
        e
    }

// trace:exempt reason=internal-detail

    /// Write one source file's extraction into the store.
// trace:exempt reason=internal-detail
    pub fn write_source(
        &self,
        path: &str,
        hash: &str,
        ef: &ExtractedFile,
        resolved_imports: &[ResolvedImport],
        resolved_calls: &[ResolvedCall],
        _index: &SymbolIndex,
    ) -> Result<WrittenFile, scc_store::StoreError> {
        let file_id = entity_id(self.repo_id, kinds::FILE, path);
        // file entity
        let mut fe = scc_core::Entity::new(file_id.clone(), kinds::FILE, path.to_string());
        fe.attr("hash", serde_json::json!(hash));
        self.store.insert_entity(&fe, &[path.to_string()])?;

        // imports: store rows + file imports file / imports external_api edges
        type ImportRow = (String, Vec<(String, String)>, u32, String);
        let mut imports_sql: Vec<ImportRow> = Vec::new();
        for imp in &ef.imports {
            imports_sql.push((
                imp.module.clone(),
                imp.names.clone(),
                imp.line,
                match imp.r#type {
                    ImportType::Module => "module".to_string(),
                    ImportType::Member => "member".to_string(),
                },
            ));
        }
        for ri in resolved_imports {
            let (kind, key) = match &ri.target {
                crate::resolve::ImportTarget::Internal { file, .. } => {
                    (kinds::FILE, file.as_str())
                }
                crate::resolve::ImportTarget::External { name } => {
                    (kinds::EXTERNAL_API, name.as_str())
                }
                crate::resolve::ImportTarget::Unresolved { .. } => continue,
            };
            let target_id = entity_id(self.repo_id, kind, key);
            // §26: native module-graph resolution is a deterministic
            // candidate (EXTRACTED), never RESOLVED — only compiler/LSP/SCIP
            // proof promotes an edge to RESOLVED.
            let provenance = match &ri.target {
                crate::resolve::ImportTarget::Internal { .. } => Provenance::Extracted,
                crate::resolve::ImportTarget::External { .. } => Provenance::Extracted,
                crate::resolve::ImportTarget::Unresolved { .. } => continue,
            };
            let ev = self.ev(path, "import", &ri.module, ri.line);
            self.store.insert_evidence(&ev)?;
            let r = Relationship::new(
                rel_id(&["imports", &file_id, &target_id]),
                file_id.clone(),
                scc_core::predicates::IMPORTS,
                target_id,
                provenance,
            )
            .with_evidence(vec![ev.id.clone()]);
            self.store.insert_relationship(&r, path)?;
        }
        if !imports_sql.is_empty() {
            self.store.insert_imports(path, &imports_sql)?;
        }

        // symbol entities
        let mut written = WrittenFile {
            symbol_ids: Vec::new(),
            resolved_calls: resolved_calls.to_vec(),
            routes: ef.routes.clone(),
            tests: ef.tests.clone(),
            store_refs: ef.store_refs.clone(),
        };
        // Overload index (Item 5/6): per (file, symbol-name) count
        // same-name declarations in source order. Names declared more than
        // once in the file (overloads) get `overload_index: N` (0-based) on
        // every one of their entities; single-occurrence names carry no
        // attr (missing == 0). Index-0 keeps the canonical id so existing
        // `symbol_id` consumers (call resolution) stay valid; later
        // occurrences get a `#N` suffix so each overload survives the
        // store's INSERT OR REPLACE and surfaces as a separate entry.
        let mut name_totals: BTreeMap<&str, u32> = BTreeMap::new();
        for sym in &ef.symbols {
            *name_totals.entry(sym.name.as_str()).or_insert(0) += 1;
        }
        let mut name_seen: BTreeMap<&str, u32> = BTreeMap::new();
        for sym in &ef.symbols {
            let overload_index = name_seen.entry(sym.name.as_str()).or_insert(0);
            let idx = *overload_index;
            *overload_index += 1;
            let base_id = scc_core::symbol_id(self.repo_id, path, &sym.name);
            let id = if idx == 0 {
                base_id
            } else {
                format!("{base_id}#{idx}")
            };
            let mut se = scc_core::Entity::new(id.clone(), kinds::SYMBOL, sym.name.clone());
            se.attr("kind", serde_json::json!(core_symbol_kind(sym.kind)));
            se.attr("file", serde_json::json!(path));
            if let Some(sig) = &sym.signature {
                se.attr("signature", serde_json::json!(sig));
            }
            if let Some(header) = &sym.decl_header {
                se.attr("decl_header", serde_json::json!(header));
            }
            if name_totals.get(sym.name.as_str()).copied().unwrap_or(0) > 1 {
                se.attr("overload_index", serde_json::json!(idx));
            }
            se.attr("exported", serde_json::json!(sym.exported));
            se.attr("start_line", serde_json::json!(sym.start_line));
            se.attr("end_line", serde_json::json!(sym.end_line));
            if let Some(parent) = &sym.parent {
                se.attr("parent", serde_json::json!(parent));
            }
            if let Some(doc) = &sym.docstring {
                se.attr("docstring", serde_json::json!(truncate(doc, 240)));
            }
            if let Some(bases) = class_bases_for_symbol(sym.kind, &sym.name, ef) {
                se.attr("class_bases", serde_json::json!(bases));
            }
            let ev = self.ev(path, "symbol", &sym.name, sym.start_line);
            self.store.insert_evidence(&ev)?;
            se.evidence.push(ev.id.clone());
            // control-flow evidence (P1 §19): calls made inside conditional/
            // loop/try bodies are the only evidence that call fanout is a
            // branch. The FlowGraph compiler reads this attribute.
            let conditional: Vec<String> = ef
                .calls
                .iter()
                .filter(|c| c.conditional && c.caller.as_deref() == Some(sym.name.as_str()))
                .map(|c| c.callee.clone())
                .collect();
            if !conditional.is_empty() {
                let mut cond: Vec<String> = conditional;
                cond.sort();
                cond.dedup();
                se.attr("conditional_calls", serde_json::json!(cond));
            }
            // CFG evidence (Wave 3, causal FlowGraph): per-callee lexical
            // order, nearest control block kind, awaited calls, and calls
            // whose result is used. The FlowGraph compiler orders Next
            // edges by `call_order`, turns `call_blocks` entries into
            // Branch edges (condition = block kind), and emits Async edges
            // for `awaited_calls`. `conditional_calls` stays as the
            // fallback when `call_blocks` is absent.
            let own: Vec<&crate::model::Call> = ef
                .calls
                .iter()
                .filter(|c| c.caller.as_deref() == Some(sym.name.as_str()))
                .collect();
            if !own.is_empty() {
                let mut order: BTreeMap<String, u32> = BTreeMap::new();
                let mut blocks: BTreeMap<String, String> = BTreeMap::new();
                let mut awaited: BTreeSet<String> = BTreeSet::new();
                let mut returns: BTreeSet<String> = BTreeSet::new();
                for c in &own {
                    // first site wins for order/block (min lexical order).
                    order
                        .entry(c.callee.clone())
                        .and_modify(|o| *o = (*o).min(c.lexical_order))
                        .or_insert(c.lexical_order);
                    if let Some(b) = &c.control_block {
                        blocks.entry(c.callee.clone()).or_insert_with(|| b.clone());
                    }
                    if c.awaited {
                        awaited.insert(c.callee.clone());
                    }
                    if c.returns_value {
                        returns.insert(c.callee.clone());
                    }
                }
                if !order.is_empty() {
                    se.attr("call_order", serde_json::json!(order));
                }
                if !blocks.is_empty() {
                    se.attr("call_blocks", serde_json::json!(blocks));
                }
                if !awaited.is_empty() {
                    se.attr("awaited_calls", serde_json::json!(awaited));
                }
                if !returns.is_empty() {
                    se.attr("call_returns", serde_json::json!(returns));
                }
            }
            // cli_flags: `--flag` list owned by the symbol (sorted, deduped
            // by the extractor).
            if let Some(flags) = ef.cli_flags.get(&sym.name) {
                if !flags.is_empty() {
                    se.attr("cli_flags", serde_json::json!(flags));
                }
            }
            self.store.insert_entity(&se, &[path.to_string()])?;
            self.store.insert_symbol(
                path,
                &sym.name,
                core_symbol_kind(sym.kind),
                sym.signature.as_deref(),
                sym.start_line,
                sym.end_line,
                sym.exported,
                sym.docstring.as_deref(),
            )?;
            written.symbol_ids.push((sym.name.clone(), id.clone()));

            // file contains symbol
            let rel = Relationship::new(
                rel_id(&["contains", &file_id, &id]),
                file_id.clone(),
                scc_core::predicates::CONTAINS,
                id,
                Provenance::Extracted,
            )
            .with_evidence(vec![ev.id.clone()]);
            self.store.insert_relationship(&rel, path)?;
        }

        // retries: attribute on symbol entity
        for r in &ef.retries {
            if let Some((_, id)) = written.symbol_ids.iter().find(|(n, _)| n == &r.symbol) {
                if let Some(mut se) = self.store.get_entity(id)? {
                    se.attributes.insert(
                        "retry_policy".into(),
                        serde_json::json!(r.policy),
                    );
                    let ev = self.ev(path, "retry", &r.symbol, r.line);
                    self.store.insert_evidence(&ev)?;
                    se.evidence.push(ev.id.clone());
                    self.store.insert_entity(&se, &[path.to_string()])?;
                }
            }
        }

        // entrypoints: attribute on symbol entity
        for e in &ef.entrypoints {
            let name = e.symbol.clone();
            let id = if let Some((_, id)) = written.symbol_ids.iter().find(|(n, _)| n == &name) {
                id.clone()
            } else {
                // entrypoint without a symbol (e.g. package.json bin) — file-level
                file_id.clone()
            };
            if let Some(mut se) = self.store.get_entity(&id)? {
                let mut eps: Vec<String> = se
                    .attributes
                    .get("entrypoints")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                eps.push(e.kind.clone());
                se.attributes.insert("entrypoints".into(), serde_json::json!(eps));
                let ev = self.ev(path, "entrypoint", &name, e.line);
                self.store.insert_evidence(&ev)?;
                se.evidence.push(ev.id.clone());
                self.store.insert_entity(&se, &[path.to_string()])?;
            }
        }

        // semantic facts (Wave 9): public exports, annotations, fields,
        // registrations, configuration, callbacks → entities + typed
        // relationships with the owning symbol's evidence
        let sym_evidence = |name: &str| -> Vec<String> {
            written
                .symbol_ids
                .iter()
                .find(|(n, _)| n == name)
                .and_then(|(_, id)| self.store.get_entity(id).ok().flatten())
                .map(|e| e.evidence)
                .unwrap_or_default()
        };
        for fact in &ef.facts {
            match fact {
                crate::model::SemanticFact::PublicExport { symbol, kind } => {
                    if let Some((_, sym_id)) =
                        written.symbol_ids.iter().find(|(n, _)| n == symbol)
                    {
                        // Same-named classes in different files must not
                        // share one export entity (same rationale as fields
                        // below). Mirror `symbol_id`'s per-file keying
                        // exactly (case-preserving `encode_component`, not
                        // the lossy `sanitize_key` inside `entity_id`).
                        let export_id = format!(
                            "repo://{}/export/{}/{}",
                            scc_core::sanitize_key(self.repo_id),
                            scc_core::encode_component(path),
                            scc_core::encode_component(symbol),
                        );
                        let mut se = scc_core::Entity::new(
                            export_id.clone(),
                            scc_core::kinds::EXPORT,
                            symbol.clone(),
                        );
                        se.attr("kind", serde_json::json!(kind));
                        se.evidence = sym_evidence(symbol);
                        self.store.insert_entity(&se, &[path.to_string()])?;
                        let rel = Relationship::new(
                            rel_id(&["exports", sym_id, &export_id]),
                            sym_id.clone(),
                            scc_core::predicates::EXPORTS,
                            export_id,
                            Provenance::Extracted,
                        );
                        self.store.insert_relationship(&rel, path)?;
                    }
                }
                crate::model::SemanticFact::Annotation { name, target } => {
                    if let Some((_, target_id)) =
                        written.symbol_ids.iter().find(|(n, _)| n == target)
                    {
                        let ann_id =
                            entity_id(self.repo_id, scc_core::kinds::ANNOTATION, name);
                        let se = scc_core::Entity::new(
                            ann_id.clone(),
                            scc_core::kinds::ANNOTATION,
                            name.clone(),
                        );
                        self.store.insert_entity(&se, &[path.to_string()])?;
                        let rel = Relationship::new(
                            rel_id(&["annotates", &ann_id, target_id]),
                            ann_id,
                            scc_core::predicates::ANNOTATES,
                            target_id.clone(),
                            Provenance::Extracted,
                        );
                        self.store.insert_relationship(&rel, path)?;
                    }
                }
                crate::model::SemanticFact::Field {
                    owner,
                    name,
                    mutable,
                } => {
                    if let Some((_, owner_id)) =
                        written.symbol_ids.iter().find(|(n, _)| n == owner)
                    {
                        // Field identity is per owning symbol, and symbol ids
                        // already include the file (`symbol/<file>/<name>`).
                        // Keying the field id by file+owner keeps
                        // same-named classes in different files (`Config` in
                        // billing/ vs shipping/) as distinct entities instead
                        // of merging into one shared `field/config.timeout`.
                        // Mirror `symbol_id`'s per-file keying exactly
                        // (case-preserving `encode_component`, not the
                        // lossy `sanitize_key` inside `entity_id`).
                        let field_id = format!(
                            "repo://{}/field/{}/{}.{}",
                            scc_core::sanitize_key(self.repo_id),
                            scc_core::encode_component(path),
                            scc_core::encode_component(owner),
                            scc_core::encode_component(name),
                        );
                        let mut se = scc_core::Entity::new(
                            field_id.clone(),
                            scc_core::kinds::FIELD,
                            format!("{owner}.{name}"),
                        );
                        se.attr("mutable", serde_json::json!(mutable));
                        se.attr("owner", serde_json::json!(owner));
                        se.attr("file", serde_json::json!(path));
                        se.evidence = sym_evidence(owner);
                        self.store.insert_entity(&se, &[path.to_string()])?;
                        let rel = Relationship::new(
                            rel_id(&["contains", owner_id, &field_id]),
                            owner_id.clone(),
                            scc_core::predicates::CONTAINS,
                            field_id,
                            Provenance::Extracted,
                        );
                        self.store.insert_relationship(&rel, path)?;
                    }
                }
                crate::model::SemanticFact::Registration {
                    owner,
                    kind,
                    target,
                } => {
                    if let Some((_, owner_id)) =
                        written.symbol_ids.iter().find(|(n, _)| n == owner)
                    {
                        let target_id = match written
                            .symbol_ids
                            .iter()
                            .find(|(n, _)| n == target)
                            .map(|(_, id)| id.clone())
                        {
                            Some(id) => id,
                            None => {
                                // registered surfaces are contract entities
                                // themselves (route/middleware/event targets);
                                // insert them so no dangling object survives
                                let id = entity_id(
                                    self.repo_id,
                                    scc_core::kinds::CONTRACT,
                                    target,
                                );
                                let mut ce = scc_core::Entity::new(
                                    id.clone(),
                                    scc_core::kinds::CONTRACT,
                                    target.clone(),
                                );
                                ce.attr("kind", serde_json::json!(kind));
                                ce.attr("file", serde_json::json!(path));
                                ce.evidence = sym_evidence(owner);
                                self.store.insert_entity(&ce, &[path.to_string()])?;
                                id
                            }
                        };
                        let rel = Relationship::new(
                            rel_id(&["registers", owner_id, &target_id]),
                            owner_id.clone(),
                            scc_core::predicates::REGISTERS,
                            target_id,
                            Provenance::Extracted,
                        );
                        self.store.insert_relationship(&rel, path)?;
                    }
                }
                crate::model::SemanticFact::Configuration { owner, key } => {
                    if let Some((_, owner_id)) =
                        written.symbol_ids.iter().find(|(n, _)| n == owner)
                    {
                        let cfg_id = entity_id(
                            self.repo_id,
                            scc_core::kinds::CONFIGURATION,
                            key,
                        );
                        let se = scc_core::Entity::new(
                            cfg_id.clone(),
                            scc_core::kinds::CONFIGURATION,
                            key.clone(),
                        );
                        self.store.insert_entity(&se, &[path.to_string()])?;
                        let rel = Relationship::new(
                            rel_id(&["configured_by", &cfg_id, owner_id]),
                            cfg_id,
                            scc_core::predicates::CONFIGURED_BY,
                            owner_id.clone(),
                            Provenance::Extracted,
                        );
                        self.store.insert_relationship(&rel, path)?;
                    }
                }
                crate::model::SemanticFact::Callback { owner, callback } => {
                    // Both ends must be recorded symbols (mirrors the
                    // Configuration arm below): a callback naming a string
                    // literal (route path, lifecycle name) is not a symbol,
                    // and fabricating an entity id for it emits a dangling
                    // object. Skip rather than invent.
                    if let (Some((_, owner_id)), Some((_, cb_id))) = (
                        written.symbol_ids.iter().find(|(n, _)| n == owner),
                        written.symbol_ids.iter().find(|(n, _)| n == callback),
                    ) {
                        let rel = Relationship::new(
                            rel_id(&["handles_callback", owner_id, cb_id]),
                            owner_id.clone(),
                            scc_core::predicates::HANDLES_CALLBACK,
                            cb_id.clone(),
                            Provenance::Extracted,
                        );
                        self.store.insert_relationship(&rel, path)?;
                    }
                }
                crate::model::SemanticFact::SchemaDefinition {
                    owner,
                    name,
                    expr,
                } => {
                    if let Some((_, owner_id)) =
                        written.symbol_ids.iter().find(|(n, _)| n == owner)
                    {
                        let sch_id = entity_id(self.repo_id, scc_core::kinds::SCHEMA, name);
                        // Occurrence identity (Wave 13): one OCCURRENCE
                        // entity per (concept, path, owner, line). The same
                        // `z.object({...})` in A.ts and B.ts is ONE concept
                        // with TWO occurrences — provenance is preserved per
                        // file, and a purge of one file never deletes the
                        // other's occurrence. The extractor facts carry no
                        // line; the owning symbol's start line anchors the
                        // site deterministically.
                        let line = ef
                            .symbols
                            .iter()
                            .find(|s| s.name == *owner)
                            .map(|s| s.start_line)
                            .unwrap_or(0);
                        let occ_id =
                            scc_core::occurrence_id(self.repo_id, name, path, owner, line);
                        let mut oe = scc_core::Entity::new(
                            occ_id.clone(),
                            scc_core::kinds::OCCURRENCE,
                            format!("{name}@{path}@{owner}@{line}"),
                        );
                        oe.attr("concept", serde_json::json!(sch_id));
                        oe.attr("path", serde_json::json!(path));
                        oe.attr("owner", serde_json::json!(owner));
                        oe.attr("line", serde_json::json!(line));
                        if !expr.is_empty() {
                            oe.attr("expr", serde_json::json!(expr));
                        }
                        oe.evidence = sym_evidence(owner);
                        self.store.insert_entity(&oe, &[path.to_string()])?;
                        // attach the occurrence to the concept BEFORE
                        // deriving provenance, so the current occurrence
                        // is included in the union
                        let rel2 = Relationship::new(
                            rel_id(&["occurs", &occ_id, &sch_id]),
                            occ_id,
                            scc_core::predicates::OCCURS,
                            sch_id.clone(),
                            Provenance::Extracted,
                        );
                        self.store.insert_relationship(&rel2, path)?;
                        // concept entity: identity by (kind, name); `count`
                        // is DERIVED at compile time from the live
                        // occurrences (never stored/mutated here), and
                        // `sources` is the union of occurrence paths — the
                        // reviewer-flagged read-modify-write counter is gone.
                        let occs = self.store.concept_occurrences(&sch_id)?;
                        let sources: Vec<String> = {
                            let mut paths: Vec<String> = occs
                                .iter()
                                .filter_map(|o| {
                                    o.attributes.get("path").and_then(|v| v.as_str())
                                })
                                .map(|p| p.to_string())
                                .collect();
                            paths.sort();
                            paths.dedup();
                            paths
                        };
                        let mut se = scc_core::Entity::new(
                            sch_id.clone(),
                            scc_core::kinds::SCHEMA,
                            name.clone(),
                        );
                        // concept expr only when every occurrence agrees: a
                        // shared inline form repeats verbatim, while a named
                        // schema may legitimately vary per file.
                        let mut exprs: Vec<&str> = occs
                            .iter()
                            .filter_map(|o| o.attributes.get("expr").and_then(|v| v.as_str()))
                            .filter(|e| !e.is_empty())
                            .collect();
                        exprs.sort();
                        exprs.dedup();
                        if exprs.len() == 1 {
                            se.attr("expr", serde_json::json!(exprs[0]));
                        }
                        let mut ev: Vec<String> = occs
                            .iter()
                            .flat_map(|o| o.evidence.iter().cloned())
                            .collect();
                        ev.sort();
                        ev.dedup();
                        se.evidence = ev;
                        self.store.insert_entity(&se, &sources)?;
                        // owner DEFINES the concept (named surface)
                        let rel = Relationship::new(
                            rel_id(&["defines_schema", owner_id, &sch_id]),
                            owner_id.clone(),
                            scc_core::predicates::DEFINES,
                            sch_id,
                            Provenance::Extracted,
                        );
                        self.store.insert_relationship(&rel, path)?;
                    }
                }
                crate::model::SemanticFact::SchemaComposition { 
                    owner,
                    name,
                    parent, .. } => {
                    if let Some((_, owner_id)) =
                        written.symbol_ids.iter().find(|(n, _)| n == owner)
                    {
                        let sch_id = entity_id(self.repo_id, scc_core::kinds::SCHEMA, name);
                        let parent_id =
                            entity_id(self.repo_id, scc_core::kinds::SCHEMA, parent);
                        let rel = Relationship::new(
                            rel_id(&["composes_schema", owner_id, &parent_id]),
                            owner_id.clone(),
                            scc_core::predicates::COMPOSES,
                            parent_id.clone(),
                            Provenance::Extracted,
                        );
                        self.store.insert_relationship(&rel, path)?;
                        let rel2 = Relationship::new(
                            rel_id(&["composes_schema", &sch_id, &parent_id]),
                            sch_id.clone(),
                            scc_core::predicates::COMPOSES,
                            parent_id,
                            Provenance::Extracted,
                        );
                        self.store.insert_relationship(&rel2, path)?;
                    }
                }
                crate::model::SemanticFact::SchemaValidation {  owner, target, .. } => {
                    // Both ends must be recorded symbols (see the Callback
                    // arm): a validation target naming a field or literal
                    // rather than a symbol must not fabricate an entity.
                    if let (Some((_, owner_id)), Some((_, tgt_id))) = (
                        written.symbol_ids.iter().find(|(n, _)| n == owner),
                        written.symbol_ids.iter().find(|(n, _)| n == target),
                    ) {
                        let rel = Relationship::new(
                            rel_id(&["validates_schema", owner_id, tgt_id]),
                            owner_id.clone(),
                            scc_core::predicates::VALIDATES,
                            tgt_id.clone(),
                            Provenance::Extracted,
                        );
                        self.store.insert_relationship(&rel, path)?;
                    }
                }
                crate::model::SemanticFact::ReactiveState {
                    owner,
                    name,
                    access,
                    expr,
                } => {
                    if let Some((_, owner_id)) =
                        written.symbol_ids.iter().find(|(n, _)| n == owner)
                    {
                        let rs_id = entity_id(self.repo_id, scc_core::kinds::REACTIVE, name);
                        // Occurrence per (concept, path, owner, line) (Wave
                        // 13): auth.ts and editor.ts both declaring
                        // `const [state, setState]` are ONE concept with
                        // TWO occurrences — neither write overwrites the
                        // other's provenance. access/expr live on the
                        // occurrence (each file keeps its own variant).
                        let line = ef
                            .symbols
                            .iter()
                            .find(|s| s.name == *owner)
                            .map(|s| s.start_line)
                            .unwrap_or(0);
                        let occ_id =
                            scc_core::occurrence_id(self.repo_id, name, path, owner, line);
                        let mut oe = scc_core::Entity::new(
                            occ_id.clone(),
                            scc_core::kinds::OCCURRENCE,
                            format!("{name}@{path}@{owner}@{line}"),
                        );
                        oe.attr("concept", serde_json::json!(rs_id));
                        oe.attr("path", serde_json::json!(path));
                        oe.attr("owner", serde_json::json!(owner));
                        oe.attr("line", serde_json::json!(line));
                        oe.attr("access", serde_json::json!(access));
                        if !expr.is_empty() {
                            oe.attr("expr", serde_json::json!(expr));
                        }
                        oe.evidence = sym_evidence(owner);
                        self.store.insert_entity(&oe, &[path.to_string()])?;
                        // attach the occurrence to the concept BEFORE
                        // deriving provenance (the current occurrence must
                        // be part of the union)
                        let rel2 = Relationship::new(
                            rel_id(&["occurs", &occ_id, &rs_id]),
                            occ_id.clone(),
                            scc_core::predicates::OCCURS,
                            rs_id.clone(),
                            Provenance::Extracted,
                        );
                        self.store.insert_relationship(&rel2, path)?;
                        let occs = self.store.concept_occurrences(&rs_id)?;
                        let sources: Vec<String> = {
                            let mut paths: Vec<String> = occs
                                .iter()
                                .filter_map(|o| {
                                    o.attributes.get("path").and_then(|v| v.as_str())
                                })
                                .map(|p| p.to_string())
                                .collect();
                            paths.sort();
                            paths.dedup();
                            paths
                        };
                        let mut re = scc_core::Entity::new(
                            rs_id.clone(),
                            scc_core::kinds::REACTIVE,
                            name.clone(),
                        );
                        // concept expr only when every occurrence agrees
                        let mut exprs: Vec<&str> = occs
                            .iter()
                            .filter_map(|o| o.attributes.get("expr").and_then(|v| v.as_str()))
                            .filter(|e| !e.is_empty())
                            .collect();
                        exprs.sort();
                        exprs.dedup();
                        if exprs.len() == 1 {
                            re.attr("expr", serde_json::json!(exprs[0]));
                        }
                        let mut ev: Vec<String> = occs
                            .iter()
                            .flat_map(|o| o.evidence.iter().cloned())
                            .collect();
                        ev.sort();
                        ev.dedup();
                        re.evidence = ev;
                        self.store.insert_entity(&re, &sources)?;
                        // owner OWNS its occurrence (shared reactive state
                        // coheres per concept via its occurrence owners)
                        let rel = Relationship::new(
                            rel_id(&["owns_reactive", owner_id, &occ_id]),
                            owner_id.clone(),
                            scc_core::predicates::OWNS,
                            occ_id.clone(),
                            Provenance::Extracted,
                        );
                        self.store.insert_relationship(&rel, path)?;
                    }
                }
            }
        }

        // resolved calls
        let symbol_by_name: std::collections::HashMap<&str, &str> = written
            .symbol_ids
            .iter()
            .map(|(n, id)| (n.as_str(), id.as_str()))
            .collect();
        for rc in resolved_calls {
            let Some(callee_id) = &rc.callee_id else { continue };
            let _ = symbol_by_name; // caller ids come from resolve
            let mut ev = self.ev(path, "call", &rc.callee_name, rc.line);
            ev.id = call_evidence_id(path, &rc.callee_name, rc.line, rc.column);
            ev.start_column = rc.column;
            self.store.insert_evidence(&ev)?;
            let rel = Relationship::new(
                rel_id(&["calls", &rc.caller_id, callee_id]),
                rc.caller_id.clone(),
                scc_core::predicates::CALLS,
                callee_id.clone(),
                rc.provenance,
            )
            .with_confidence(rc.confidence)
            .with_evidence(vec![ev.id.clone()]);
            self.store.insert_relationship(&rel, path)?;
        }

        // routes
        for route in &ef.routes {
            let route_id = entity_id(self.repo_id, kinds::ROUTE, &format!("{} {}", route.method, route.path));
            let mut re = scc_core::Entity::new(route_id.clone(), kinds::ROUTE, format!("{} {}", route.method, route.path));
            re.attr("method", serde_json::json!(route.method));
            re.attr("path", serde_json::json!(route.path));
            re.attr("framework", serde_json::json!(route.framework));
            re.attr("file", serde_json::json!(path));
            if let Some(h) = &route.handler {
                let handler_id = scc_core::symbol_id(self.repo_id, path, h);
                re.attr("handler", serde_json::json!(handler_id));
            }
            let ev = self.ev(path, "route", &format!("{} {}", route.method, route.path), route.line);
            self.store.insert_evidence(&ev)?;
            re.evidence.push(ev.id.clone());
            self.store.insert_entity(&re, &[path.to_string()])?;
            // file contains route
            let rel = Relationship::new(
                rel_id(&["contains", &file_id, &route_id]),
                file_id.clone(),
                scc_core::predicates::CONTAINS,
                route_id.clone(),
                Provenance::Extracted,
            )
            .with_evidence(vec![ev.id.clone()]);
            self.store.insert_relationship(&rel, path)?;
            // handler handles route
            if let Some(h) = &route.handler {
                let handler_id = scc_core::symbol_id(self.repo_id, path, h);
                let rel = Relationship::new(
                    rel_id(&["handles", &handler_id, &route_id]),
                    handler_id,
                    scc_core::predicates::HANDLES,
                    route_id,
                    Provenance::Extracted,
                )
                .with_evidence(vec![ev.id.clone()]);
                self.store.insert_relationship(&rel, path)?;
            }
        }

        // tests
        for t in &ef.tests {
            let test_id = entity_id(
                self.repo_id,
                kinds::TEST,
                &format!("{}/{}", path, t.name),
            );
            let mut te = scc_core::Entity::new(test_id.clone(), kinds::TEST, t.name.clone());
            te.attr("file", serde_json::json!(path));
            te.attr("kind", serde_json::json!(match t.kind {
                TestKind::Unit => "unit",
                TestKind::Integration => "integration",
            }));
            if let Some(sym) = &t.symbol {
                te.attr("symbol", serde_json::json!(sym));
            }
            let ev = self.ev(path, "test", &t.name, t.line);
            self.store.insert_evidence(&ev)?;
            te.evidence.push(ev.id.clone());
            self.store.insert_entity(&te, &[path.to_string()])?;
            self.store.insert_test(
                &test_id,
                &t.name,
                path,
                match t.kind {
                    TestKind::Unit => "unit",
                    TestKind::Integration => "integration",
                },
                t.symbol.as_deref(),
            )?;
            // file contains test
            let rel = Relationship::new(
                rel_id(&["contains", &file_id, &test_id]),
                file_id.clone(),
                scc_core::predicates::CONTAINS,
                test_id.clone(),
                Provenance::Extracted,
            )
            .with_evidence(vec![ev.id.clone()]);
            self.store.insert_relationship(&rel, path)?;
        }

        // test → tested symbols (heuristic link to imported symbols)
        self.link_tests(path, ef, resolved_imports)?;

        // store refs
        self.write_store_refs(path, ef, &file_id)?;

        Ok(written)
    }

    /// Heuristically link tests to symbols they exercise: token-match test
    /// names against symbols in files the test file imports.
    pub fn link_tests(
        &self,
        path: &str,
        ef: &ExtractedFile,
        resolved_imports: &[ResolvedImport],
    ) -> Result<(), scc_store::StoreError> {
        let mut imported_files: Vec<String> = Vec::new();
        for ri in resolved_imports {
            if let crate::resolve::ImportTarget::Internal { file, .. } = &ri.target {
                if file != path {
                    imported_files.push(file.clone());
                }
            }
        }
        if imported_files.is_empty() {
            return Ok(());
        }
        let test_tokens: Vec<Vec<String>> = ef
            .tests
            .iter()
            .map(|t| {
                t.name
                    .split(|c: char| !c.is_alphanumeric())
                    .filter(|s| s.len() >= 3)
                    .map(|s| s.to_ascii_lowercase())
                    .collect()
            })
            .collect();
        let mut candidates: Vec<(String, String, String, f64)> = Vec::new();
        for ifile in &imported_files {
            for (_, name, kind, _sig, _, _, _, _) in self.store.symbols_in_file(ifile)? {
                if kind == "function" || kind == "class" || kind == "method" || kind == "const" {
                    let lower = name.to_ascii_lowercase();
                    for (i, tokens) in test_tokens.iter().enumerate() {
                        let exact = tokens.contains(&lower);
                        let prefix = tokens.iter().any(|t| common_prefix_len(t, &lower) >= 6);
                        if exact || prefix {
                            candidates.push((
                                ifile.clone(),
                                name.clone(),
                                ef.tests[i].name.clone(),
                                0.65,
                            ));
                            break;
                        }
                    }
                }
            }
        }
        for (ifile, sym_name, test_name, conf) in candidates {
            let sym_id = scc_core::symbol_id(self.repo_id, &ifile, &sym_name);
            let test_id = entity_id(self.repo_id, kinds::TEST, &format!("{}/{}", path, test_name));
            let rel = Relationship::new(
                rel_id(&["tested_by", &sym_id, &test_id]),
                sym_id.clone(),
                scc_core::predicates::TESTED_BY,
                test_id.clone(),
                Provenance::Extracted,
            )
            .with_confidence(conf);
            self.store.insert_relationship(&rel, path)?;
        }
        Ok(())
    }

// trace:v1 id=impl.crates-scc-indexer-src-write-writer.write-store-refs work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    /// Insert or merge a store/data/topic entity shared by one binding.
    /// Preserves sources, evidence, and per-file call-site labels whenever
    /// the same binding key is written from more than one path.
    fn upsert_store_entity(
        &self,
        mut entity: scc_core::Entity,
        path: &str,
        label: &str,
    ) -> Result<(), scc_store::StoreError> {
        let id = entity.id.clone();
        let mut sources = self.store.entity_sources(&id).unwrap_or_default();
        if !sources.iter().any(|s| s == path) {
            sources.push(path.to_string());
            sources.sort();
        }
        let existing = self.store.get_entity(&id)?;
        let mut attrs = existing
            .as_ref()
            .map(|e| e.attributes.clone())
            .unwrap_or_default();
        let mut evidence = existing
            .as_ref()
            .map(|e| e.evidence.clone())
            .unwrap_or_default();
        for ev in entity.evidence {
            if !evidence.contains(&ev) {
                evidence.push(ev);
            }
        }
        let mut labels_by_path: BTreeMap<String, Vec<String>> = attrs
            .get("labels_by_path")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        let entry = labels_by_path.entry(path.to_string()).or_default();
        if !entry.iter().any(|l| l == label) {
            entry.push(label.to_string());
            entry.sort();
        }
        let mut labels: Vec<String> = labels_by_path.values().flatten().cloned().collect();
        labels.sort();
        labels.dedup();
        for (k, v) in entity.attributes {
            if k != "labels_by_path" {
                attrs.entry(k).or_insert(v);
            }
        }
        attrs.insert(
            "labels_by_path".to_string(),
            serde_json::to_value(&labels_by_path).unwrap_or(serde_json::json!({})),
        );
        attrs.insert(
            "labels".to_string(),
            serde_json::to_value(&labels).unwrap_or(serde_json::json!([])),
        );
        if entity.kind == kinds::DATA_STORE {
            if let Some(first) = labels.first() {
                entity.name = first.clone();
            }
        }
        entity.attributes = attrs;
        entity.evidence = evidence;
        self.store.insert_entity(&entity, &sources)
    }

    fn write_store_refs(
        &self,
        path: &str,
        ef: &ExtractedFile,
        file_id: &str,
    ) -> Result<(), scc_store::StoreError> {
        for sr in &ef.store_refs {
            let binding_key = ef
                .store_keys
                .get(&store_ref_fingerprint(sr))
                .cloned()
                .unwrap_or_default();
            let binding_key = if binding_key.is_empty() {
                // Legacy/plugin extractors: at minimum isolate by
                // file + enclosing scope so unrelated services never share
                // a store entity by bare variable name.
                format!(
                    "{}::{}::{}",
                    path,
                    sr.caller.as_deref().unwrap_or("module"),
                    sr.store
                )
            } else {
                binding_key
            };
            let store_id = entity_id(self.repo_id, kinds::DATA_STORE, &binding_key);
            let mut se = scc_core::Entity::new(store_id.clone(), kinds::DATA_STORE, sr.store.clone());
            se.attr("binding", serde_json::json!(binding_key.clone()));
            if let Some(tech) = &sr.technology {
                se.attr("technology", serde_json::json!(tech));
            }
            let ev = self.ev(path, "store", &sr.store, sr.line);
            self.store.insert_evidence(&ev)?;
            se.evidence.push(ev.id.clone());
            self.upsert_store_entity(se, path, &sr.store)?;

            let caller_id = sr
                .caller
                .as_ref()
                .map(|c| scc_core::symbol_id(self.repo_id, path, c))
                .unwrap_or_else(|| file_id.to_string());

            let predicate = match sr.op {
                StoreOp::Read => scc_core::predicates::READS,
                StoreOp::Write => scc_core::predicates::WRITES,
                StoreOp::Query => scc_core::predicates::QUERIES,
                StoreOp::Publish => scc_core::predicates::PUBLISHES,
                StoreOp::Subscribe => scc_core::predicates::SUBSCRIBES,
                StoreOp::Migrate => scc_core::predicates::WRITES,
            };
            let rel = Relationship::new(
                rel_id(&["store", &caller_id, predicate, &store_id]),
                caller_id.clone(),
                predicate,
                store_id.clone(),
                Provenance::Extracted,
            )
            .with_confidence(confidence::STRONG_LINK)
            .with_evidence(vec![ev.id.clone()]);
            self.store.insert_relationship(&rel, path)?;

            // data entity when a target is known (table/model/topic)
            if let Some(target) = &sr.target {
                match sr.op {
                    StoreOp::Publish | StoreOp::Subscribe => {
                        let topic_id = entity_id(
                            self.repo_id,
                            kinds::TOPIC,
                            &format!("{}.{}", binding_key, target),
                        );
                        let mut te = scc_core::Entity::new(topic_id.clone(), kinds::TOPIC, target.clone());
                        te.attr("store", serde_json::json!(binding_key.clone()));
                        te.attr("store_label", serde_json::json!(sr.store));
                        self.upsert_store_entity(te, path, &sr.store)?;
                        let rel = Relationship::new(
                            rel_id(&["topic", &caller_id, predicate, &topic_id]),
                            caller_id.clone(),
                            predicate,
                            topic_id,
                            Provenance::Extracted,
                        )
                        .with_evidence(vec![ev.id.clone()]);
                        self.store.insert_relationship(&rel, path)?;
                    }
                    _ => {
                        let data_id = entity_id(
                            self.repo_id,
                            kinds::DATA_ENTITY,
                            &format!("{}.{}.{}", sr.store, target, binding_key),
                        );
                        let mut de = scc_core::Entity::new(data_id.clone(), kinds::DATA_ENTITY, target.clone());
                        de.attr("store", serde_json::json!(binding_key.clone()));
                        de.attr("store_label", serde_json::json!(sr.store));
                        self.upsert_store_entity(de, path, &sr.store)?;
                        // store contains data
                        let rel = Relationship::new(
                            rel_id(&["contains", &store_id, &data_id]),
                            store_id.clone(),
                            scc_core::predicates::CONTAINS,
                            data_id,
                            Provenance::Extracted,
                        )
                        .with_evidence(vec![ev.id.clone()]);
                        self.store.insert_relationship(&rel, path)?;
                    }
                }
            }
        }
        Ok(())
    }
}

/// Length of the shared leading prefix of two lowercase strings.
fn common_prefix_len(a: &str, b: &str) -> usize {
    a.chars()
        .zip(b.chars())
        .take_while(|(x, y)| x == y)
        .count()
}

fn core_symbol_kind(k: SymbolKind) -> &'static str {
    match k {
        SymbolKind::Function => "function",
        SymbolKind::Method => "method",
        SymbolKind::Class => "class",
        SymbolKind::Interface => "interface",
        SymbolKind::Type => "type",
        SymbolKind::Const => "const",
        SymbolKind::Enum => "enum",
        SymbolKind::Module => "module",
    }
}

pub fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let t: String = s.chars().take(max).collect();
        format!("{t}…")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{SemanticFact, Symbol};

    #[test]
    fn ids_are_deterministic() {
        assert_eq!(evidence_id("a.py", "call", "foo", 3), evidence_id("a.py", "call", "foo", 3));
        assert_ne!(evidence_id("a.py", "call", "foo", 3), evidence_id("a.py", "call", "foo", 4));
        assert_eq!(
            rel_id(&["calls", "x", "y"]),
            rel_id(&["calls", "x", "y"])
        );
    }

    #[test]
    fn truncate_works() {
        assert_eq!(truncate("short", 10), "short");
        assert!(truncate(&"x".repeat(300), 240).ends_with('…'));
    }

    #[test]
// trace:exempt reason=internal-detail
    fn semantic_facts_translate_to_entities_and_relationships() {
        // Wave 9: PublicExport + Field + Registration facts must produce
        // typed entities and relationships with the owning symbol's evidence.
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let store = scc_store::Store::open(&dir.path().join("scc.db"), &root).unwrap();

        let mut ef = ExtractedFile::default();
        ef.symbols.push(Symbol {
            name: "serve".into(),
            kind: SymbolKind::Function,
            signature: None,
            decl_header: None,
            start_line: 1,
            end_line: 2,
            exported: true,
            docstring: None,
            parent: None,
        });
        ef.facts = vec![
            SemanticFact::PublicExport {
                symbol: "serve".into(),
                kind: "function".into(),
            },
            SemanticFact::Field {
                owner: "serve".into(),
                name: "port".into(),
                mutable: true,
            },
            SemanticFact::Registration {
                owner: "serve".into(),
                kind: "route".into(),
                target: "GET /ping".into(),
            },
        ];

        let writer = Writer::new(&store, "r", "rev");
        writer
            .write_source("main.py", "h", &ef, &[], &[], &SymbolIndex::new("r"))
            .unwrap();

        let exps = store.entities_by_kind(scc_core::kinds::EXPORT).unwrap();
        assert_eq!(exps.len(), 1, "{exps:?}");
        assert_eq!(exps[0].name, "serve");
        assert_eq!(
            exps[0].attributes["kind"],
            serde_json::json!("function"),
            "export kind recorded"
        );

        let fields = store.entities_by_kind(scc_core::kinds::FIELD).unwrap();
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].name, "serve.port");

        let contracts = store.entities_by_kind(scc_core::kinds::CONTRACT).unwrap();
        assert_eq!(
            contracts.len(),
            1,
            "registration target inserts a contract entity: {contracts:?}"
        );
        let rels = store.all_relationships().unwrap();
        assert!(
            rels.iter()
                .any(|r| r.predicate == scc_core::predicates::EXPORTS),
            "EXPORTS relationship: {rels:?}"
        );
        assert!(
            rels.iter()
                .any(|r| r.predicate == scc_core::predicates::REGISTERS),
            "REGISTERS relationship: {rels:?}"
        );
        assert!(
            rels.iter()
                .any(|r| r.predicate == scc_core::predicates::CONTAINS
                    && r.object.contains("serve.port")),
            "field CONTAINS relationship"
        );
    }

    #[test]
    // trace:exempt reason=internal-detail
    fn same_named_owners_in_different_files_keep_distinct_fields() {
        // #27: `field/config.timeout` was keyed by class name only, so
        // `Config` in billing/ and shipping/ merged into one entity.
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let store = scc_store::Store::open(&dir.path().join("scc.db"), &root).unwrap();
        let writer = Writer::new(&store, "r", "rev");
        for path in ["billing/models.py", "shipping/models.py"] {
            let mut ef = ExtractedFile::default();
            ef.symbols.push(Symbol {
                name: "Config".into(),
                kind: SymbolKind::Class,
                signature: None,
                decl_header: None,
                start_line: 1,
                end_line: 3,
                exported: true,
                docstring: None,
                parent: None,
            });
            ef.facts = vec![
                SemanticFact::PublicExport {
                    symbol: "Config".into(),
                    kind: "class".into(),
                },
                SemanticFact::Field {
                    owner: "Config".into(),
                    name: "timeout".into(),
                    mutable: false,
                },
            ];
            writer
                .write_source(path, "h", &ef, &[], &[], &SymbolIndex::new("r"))
                .unwrap();
        }
        let fields = store.entities_by_kind(scc_core::kinds::FIELD).unwrap();
        assert_eq!(fields.len(), 2, "{fields:?}");
        let mut ids: Vec<&str> = fields.iter().map(|f| f.id.as_str()).collect();
        ids.sort();
        assert_ne!(ids[0], ids[1], "field ids must differ per file: {ids:?}");
        for (path, id) in ["billing/models.py", "shipping/models.py"].into_iter().zip(ids.iter()) {
            assert!(
                id.contains(&format!("field/{path}/Config.timeout")),
                "field id carries its file: {id}"
            );
        }
        let exps = store.entities_by_kind(scc_core::kinds::EXPORT).unwrap();
        assert_eq!(exps.len(), 2, "exports stay per file too: {exps:?}");
    }

    // trace:v1 id=test.scc.write.store-keys verifies=REQ-SI-503JSBGP exercises=impl.crates-scc-indexer-src-write-writer.write-store-refs
    #[test]
    fn store_refs_key_by_binding_and_scope_legacy_fallback() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let store = scc_store::Store::open(&dir.path().join("scc.db"), &root).unwrap();
        let writer = Writer::new(&store, "r", "rev");

        let mut ef = ExtractedFile::default();
        let sr = StoreRef {
            caller: Some("fetch".into()),
            store: "client".into(),
            technology: None,
            op: StoreOp::Read,
            target: None,
            line: 2,
        };
        ef.store_keys.insert(
            store_ref_fingerprint(&sr),
            "python:billing/service.py:fetch:httpx.Client".into(),
        );
        ef.store_refs.push(sr);
        writer
            .write_source("billing/service.py", "h1", &ef, &[], &[], &SymbolIndex::new("r"))
            .unwrap();

        let mut legacy = ExtractedFile::default();
        legacy.store_refs.push(StoreRef {
            caller: Some("fetch".into()),
            store: "client".into(),
            technology: None,
            op: StoreOp::Read,
            target: None,
            line: 2,
        });
        writer
            .write_source("shipping/service.py", "h2", &legacy, &[], &[], &SymbolIndex::new("r"))
            .unwrap();

        let stores = store.entities_by_kind(scc_core::kinds::DATA_STORE).unwrap();
        assert_eq!(stores.len(), 2, "unrelated services keep distinct stores: {stores:?}");
        let mut bindings: Vec<&str> = stores
            .iter()
            .map(|e| e.attributes["binding"].as_str().unwrap())
            .collect();
        bindings.sort();
        assert_eq!(
            bindings,
            vec![
                "python:billing/service.py:fetch:httpx.Client",
                "shipping/service.py::fetch::client",
            ]
        );
        assert!(stores.iter().all(|e| e.name == "client"), "label stays call-site name");
    }

    #[test]
    fn shared_store_binding_merges_provenance_labels_and_survives_purge() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let store = scc_store::Store::open(&dir.path().join("scc.db"), &root).unwrap();
        let writer = Writer::new(&store, "r", "rev");
        let shared = "python:sqlite3.connect:app.db";
        for (path, caller, label) in [
            ("a.py", "load_a", "handle"),
            ("b.py", "load_b", "client"),
        ] {
            let mut ef = ExtractedFile::default();
            let sr = StoreRef {
                caller: Some(caller.into()),
                store: label.into(),
                technology: Some("sql".into()),
                op: StoreOp::Read,
                target: None,
                line: 3,
            };
            ef.store_keys.insert(store_ref_fingerprint(&sr), shared.into());
            ef.store_refs.push(sr);
            writer
                .write_source(path, "h", &ef, &[], &[], &SymbolIndex::new("r"))
                .unwrap();
        }
        let stores = store.entities_by_kind(scc_core::kinds::DATA_STORE).unwrap();
        assert_eq!(stores.len(), 1, "same binding key shares one entity: {stores:?}");
        let id = stores[0].id.clone();
        assert_eq!(
            store.entity_sources(&id).unwrap(),
            vec!["a.py".to_string(), "b.py".to_string()]
        );
        assert_eq!(
            stores[0].attributes["labels"],
            serde_json::json!(["client", "handle"])
        );
        assert_eq!(stores[0].name, "client");
        store.purge_path("a.py").unwrap();
        let left = store.get_entity(&id).unwrap().expect("shared store survives one purge");
        assert_eq!(store.entity_sources(&id).unwrap(), vec!["b.py".to_string()]);
        assert_eq!(left.attributes["labels"], serde_json::json!(["client"]));
        store.purge_path("b.py").unwrap();
        assert!(store.get_entity(&id).unwrap().is_none(), "last source purge deletes");
    }

    #[test]
    fn same_named_topics_stay_distinct_per_store_binding() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let store = scc_store::Store::open(&dir.path().join("scc.db"), &root).unwrap();
        let writer = Writer::new(&store, "r", "rev");
        for (path, key) in [("a.py", "python:broker:a"), ("b.py", "python:broker:b")] {
            let mut ef = ExtractedFile::default();
            let sr = StoreRef {
                caller: Some("emit".into()),
                store: "producer".into(),
                technology: Some("kafka".into()),
                op: StoreOp::Publish,
                target: Some("events".into()),
                line: 2,
            };
            ef.store_keys.insert(store_ref_fingerprint(&sr), key.into());
            ef.store_refs.push(sr);
            writer
                .write_source(path, "h", &ef, &[], &[], &SymbolIndex::new("r"))
                .unwrap();
        }
        let topics = store.entities_by_kind(scc_core::kinds::TOPIC).unwrap();
        assert_eq!(topics.len(), 2, "same topic name on different stores stays distinct: {topics:?}");
        assert_ne!(topics[0].id, topics[1].id);
    }

    #[test]
    fn sanitize_colliding_fields_and_exports_coexist() {
        // #26: distinct raw names that collapse under `sanitize_key`
        // must coexist as separate FIELD/EXPORT entities (`INSERT OR
        // REPLACE` previously dropped one of each pair).
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let store = scc_store::Store::open(&dir.path().join("scc.db"), &root).unwrap();
        let mut ef = ExtractedFile::default();
        for sym in ["Order", "order"] {
            ef.symbols.push(Symbol {
                name: (*sym).into(),
                kind: SymbolKind::Class,
                signature: None,
                decl_header: None,
                start_line: 1,
                end_line: 3,
                exported: true,
                docstring: None,
                parent: None,
            });
        }
        ef.facts = vec![
            SemanticFact::Field { owner: "Order".into(), name: "foo_bar".into(), mutable: false },
            SemanticFact::Field { owner: "order".into(), name: "FOO_BAR".into(), mutable: false },
            SemanticFact::PublicExport { symbol: "Order".into(), kind: "class".into() },
            SemanticFact::PublicExport { symbol: "order".into(), kind: "class".into() },
        ];
        let writer = Writer::new(&store, "r", "rev");
        writer
            .write_source("a.py", "h", &ef, &[], &[], &SymbolIndex::new("r"))
            .unwrap();
        let fields = store.entities_by_kind(scc_core::kinds::FIELD).unwrap();
        assert_eq!(fields.len(), 2, "colliding field names coexist: {fields:?}");
        let exports = store.entities_by_kind(scc_core::kinds::EXPORT).unwrap();
        assert_eq!(exports.len(), 2, "colliding export names coexist: {exports:?}");
        // #26 consequence 1: `data_utils.py` vs `data-utils.py` must be
        // two FILE entities, not one merged id.
        for path in ["a/data_utils.py", "a/data-utils.py"] {
            writer
                .write_source(path, "h", &ExtractedFile::default(), &[], &[], &SymbolIndex::new("r"))
                .unwrap();
        }
        let files = store.entities_by_kind(scc_core::kinds::FILE).unwrap();
        assert_eq!(files.len(), 3, "colliding file paths coexist: {files:?}");
    }
// trace:exempt reason=internal-detail
    fn schema_ef(_path: &str, owner: &str, expr: &str) -> ExtractedFile {
        let mut ef = ExtractedFile::default();
        ef.symbols.push(Symbol {
            name: owner.into(),
            kind: SymbolKind::Function,
            signature: None,
            decl_header: None,
            start_line: 1,
            end_line: 3,
            exported: true,
            docstring: None,
            parent: None,
        });
        ef.facts = vec![SemanticFact::SchemaDefinition {
            owner: owner.into(),
            name: expr.into(),
            expr: expr.into(),
        }];
        ef
    }

// trace:exempt reason=internal-detail

    /// Wave 13 (a): the same inline schema expr in two files is ONE concept
    /// with TWO occurrences; the concept carries no stored count and its
    /// `sources` provenance is the union of occurrence paths.
    #[test]
// trace:exempt reason=internal-detail
    fn schema_occurrences_preserve_provenance_across_files() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let store = scc_store::Store::open(&dir.path().join("scc.db"), &root).unwrap();
        let writer = Writer::new(&store, "r", "rev");
        let expr = "z.object({ name: z.string() })";
        writer
            .write_source(
                "a.ts",
                "h1",
                &schema_ef("a.ts", "makeA", expr),
                &[],
                &[],
                &SymbolIndex::new("r"),
            )
            .unwrap();
        writer
            .write_source(
                "b.ts",
                "h2",
                &schema_ef("b.ts", "makeB", expr),
                &[],
                &[],
                &SymbolIndex::new("r"),
            )
            .unwrap();

        // one concept, two occurrences
        let schemas = store.entities_by_kind(scc_core::kinds::SCHEMA).unwrap();
        assert_eq!(schemas.len(), 1, "{schemas:?}");
        assert_eq!(
            schemas[0].attributes.get("count"),
            None,
            "count is derived at compile time, never stored"
        );
        assert_eq!(
            schemas[0].attributes.get("expr").and_then(|v| v.as_str()),
            Some(expr),
            "shared inline form repeats verbatim -> concept expr consistent"
        );
        assert_eq!(
            store.entity_sources(&schemas[0].id).unwrap(),
            vec!["a.ts", "b.ts"],
            "concept provenance = union of occurrence paths"
        );
        let occs = store.entities_by_kind(scc_core::kinds::OCCURRENCE).unwrap();
        assert_eq!(occs.len(), 2, "{occs:?}");
        // each occurrence carries its own site
        let paths: Vec<&str> = occs
            .iter()
            .filter_map(|o| o.attributes.get("path").and_then(|v| v.as_str()))
            .collect();
        assert_eq!(paths, vec!["a.ts", "b.ts"]);

        // derived count from live occurrences
        let graph = scc_graph::RealityGraph::load(&store).unwrap();
        assert_eq!(
            scc_graph::state::occurrence_count(&graph, &schemas[0].id),
            2
        );
    }

// trace:exempt reason=internal-detail

    /// Wave 13 (b): purging one file drops its occurrence; the concept
    /// survives with count 1 and the other path still in sources.
    #[test]
// trace:exempt reason=internal-detail
    fn schema_purge_one_file_keeps_concept_and_other_provenance() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let store = scc_store::Store::open(&dir.path().join("scc.db"), &root).unwrap();
        let writer = Writer::new(&store, "r", "rev");
        let expr = "z.object({ name: z.string() })";
        for (path, owner) in [("a.ts", "makeA"), ("b.ts", "makeB")] {
            writer
                .write_source(
                    path,
                    &format!("h{path}"),
                    &schema_ef(path, owner, expr),
                    &[],
                    &[],
                    &SymbolIndex::new("r"),
                )
                .unwrap();
        }
        let schemas = store.entities_by_kind(scc_core::kinds::SCHEMA).unwrap();
        let concept_id = schemas[0].id.clone();

        store.purge_path("a.ts").unwrap();

        let survivors = store.entities_by_kind(scc_core::kinds::SCHEMA).unwrap();
        assert_eq!(survivors.len(), 1, "concept survives: {survivors:?}");
        assert_eq!(
            store.entity_sources(&concept_id).unwrap(),
            vec!["b.ts"],
            "provenance recomputed to remaining occurrence"
        );
        let occs = store.entities_by_kind(scc_core::kinds::OCCURRENCE).unwrap();
        assert_eq!(occs.len(), 1, "{occs:?}");
        assert_eq!(
            occs[0].attributes.get("path").and_then(|v| v.as_str()),
            Some("b.ts")
        );
        let graph = scc_graph::RealityGraph::load(&store).unwrap();
        assert_eq!(scc_graph::state::occurrence_count(&graph, &concept_id), 1);

        // purge the last file: concept gone (c)
        store.purge_path("b.ts").unwrap();
        assert!(
            store.entities_by_kind(scc_core::kinds::SCHEMA).unwrap().is_empty(),
            "concept gone with its last occurrence"
        );
        assert!(store.entities_by_kind(scc_core::kinds::OCCURRENCE).unwrap().is_empty());
    }

// trace:exempt reason=internal-detail

    /// Wave 13 (d): auth.ts and editor.ts both declaring
    /// `const [state, setState]` produce TWO distinct occurrences and ONE
    /// concept — reactive identity no longer collapses globally.
    #[test]
// trace:exempt reason=internal-detail
    fn reactive_occurrences_do_not_collapse_across_files() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let store = scc_store::Store::open(&dir.path().join("scc.db"), &root).unwrap();
        let writer = Writer::new(&store, "r", "rev");

        let mut ef_a = ExtractedFile::default();
        ef_a.symbols.push(Symbol {
            name: "authStore".into(),
            kind: SymbolKind::Function,
            signature: None,
            decl_header: None,
            start_line: 5,
            end_line: 9,
            exported: true,
            docstring: None,
            parent: None,
        });
        ef_a.facts = vec![SemanticFact::ReactiveState {
            owner: "authStore".into(),
            name: "state".into(),
            access: "state".into(),
            expr: "useState(0)".into(),
        }];
        let mut ef_b = ExtractedFile::default();
        ef_b.symbols.push(Symbol {
            name: "editorStore".into(),
            kind: SymbolKind::Function,
            signature: None,
            decl_header: None,
            start_line: 2,
            end_line: 6,
            exported: true,
            docstring: None,
            parent: None,
        });
        ef_b.facts = vec![SemanticFact::ReactiveState {
            owner: "editorStore".into(),
            name: "state".into(),
            access: "state".into(),
            expr: "useState(\"\")".into(),
        }];
        writer
            .write_source("auth.ts", "h1", &ef_a, &[], &[], &SymbolIndex::new("r"))
            .unwrap();
        writer
            .write_source("editor.ts", "h2", &ef_b, &[], &[], &SymbolIndex::new("r"))
            .unwrap();

        let reactives = store.entities_by_kind(scc_core::kinds::REACTIVE).unwrap();
        assert_eq!(reactives.len(), 1, "one concept: {reactives:?}");
        assert_eq!(reactives[0].name, "state");
        assert_eq!(
            reactives[0].attributes.get("count"),
            None,
            "count never stored"
        );
        assert_eq!(
            store.entity_sources(&reactives[0].id).unwrap(),
            vec!["auth.ts", "editor.ts"]
        );

        let occs = store.entities_by_kind(scc_core::kinds::OCCURRENCE).unwrap();
        assert_eq!(occs.len(), 2, "two distinct occurrences: {occs:?}");
        let occ_ids: Vec<&str> = occs.iter().map(|o| o.id.as_str()).collect();
        assert_ne!(occ_ids[0], occ_ids[1], "occurrence ids never collapse");
        // each occurrence keeps its own variant
        let exprs: Vec<&str> = occs
            .iter()
            .filter_map(|o| o.attributes.get("expr").and_then(|v| v.as_str()))
            .collect();
        assert_eq!(exprs, vec!["useState(0)", "useState(\"\")"]);
        // the concept carries no expr when occurrences disagree
        assert_eq!(
            reactives[0].attributes.get("expr"),
            None,
            "no single expr may claim the shared concept"
        );

        let graph = scc_graph::RealityGraph::load(&store).unwrap();
        assert_eq!(scc_graph::state::occurrence_count(&graph, &reactives[0].id), 2);
    }

    // trace:v1 id=test.scc.write.overload-index verifies=REQ-SCC-IR exercises=impl.scc.write
    #[test]
// trace:exempt reason=internal-detail
    fn overload_symbols_get_distinct_ids_and_indexes() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let store = scc_store::Store::open(&dir.path().join("scc.db"), &root).unwrap();
        let writer = Writer::new(&store, "r", "rev");

        let mut ef = ExtractedFile::default();
        ef.symbols.push(Symbol {
            name: "Calc.foo".into(),
            kind: SymbolKind::Method,
            signature: Some("public int foo(int a)".into()),
            decl_header: Some("public int foo(int a)".into()),
            start_line: 4,
            end_line: 6,
            exported: false,
            docstring: None,
            parent: Some("Calc".into()),
        });
        ef.symbols.push(Symbol {
            name: "Calc.foo".into(),
            kind: SymbolKind::Method,
            signature: Some("public int foo(int a, int b)".into()),
            decl_header: Some("public int foo(int a, int b)".into()),
            start_line: 8,
            end_line: 10,
            exported: false,
            docstring: None,
            parent: Some("Calc".into()),
        });
        writer
            .write_source("Calc.java", "h1", &ef, &[], &[], &SymbolIndex::new("r"))
            .unwrap();

        let syms = store.entities_by_kind(scc_core::kinds::SYMBOL).unwrap();
        let foos: Vec<&scc_core::Entity> = syms
            .iter()
            .filter(|e| e.attributes.get("kind").and_then(|v| v.as_str()) == Some("method"))
            .collect();
        assert_eq!(foos.len(), 2, "both overloads survive: {foos:?}");
        // Index 0 keeps the canonical symbol id; index 1 is suffixed so the
        // store's INSERT OR REPLACE cannot collapse them.
        let base = scc_core::symbol_id("r", "Calc.java", "Calc.foo");
        let ids: Vec<&str> = foos.iter().map(|e| e.id.as_str()).collect();
        assert!(ids.contains(&base.as_str()), "index-0 id is canonical: {ids:?}");
        assert!(
            ids.contains(&format!("{base}#1").as_str()),
            "index-1 id carries a #1 suffix: {ids:?}"
        );
        assert_ne!(ids[0], ids[1], "overload ids are distinct");

        // Both carry overload_index (0-based, in source order) and their
        // exact decl_header.
        let idx0 = foos
            .iter()
            .find(|e| e.id == base)
            .expect("index-0 entity");
        assert_eq!(
            idx0.attributes.get("overload_index").and_then(|v| v.as_u64()),
            Some(0)
        );
        assert_eq!(
            idx0.attributes.get("decl_header").and_then(|v| v.as_str()),
            Some("public int foo(int a)")
        );
        let idx1 = foos
            .iter()
            .find(|e| e.id == format!("{base}#1"))
            .expect("index-1 entity");
        assert_eq!(
            idx1.attributes.get("overload_index").and_then(|v| v.as_u64()),
            Some(1)
        );
        assert_eq!(
            idx1.attributes.get("decl_header").and_then(|v| v.as_str()),
            Some("public int foo(int a, int b)")
        );

        // Single-occurrence names carry no overload_index attr.
        let mut single = ExtractedFile::default();
        single.symbols.push(Symbol {
            name: "ping".into(),
            kind: SymbolKind::Function,
            signature: None,
            decl_header: Some("fn ping()".into()),
            start_line: 1,
            end_line: 2,
            exported: true,
            docstring: None,
            parent: None,
        });
        writer
            .write_source("lib.rs", "h2", &single, &[], &[], &SymbolIndex::new("r"))
            .unwrap();
        let syms = store.entities_by_kind(scc_core::kinds::SYMBOL).unwrap();
        let ping = syms
            .iter()
            .find(|e| e.name == "ping")
            .expect("ping entity");
        assert_eq!(
            ping.attributes.get("overload_index"),
            None,
            "no overload_index for single-occurrence names"
        );
    }
}
