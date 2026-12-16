//! Impact analysis (docs/API_AND_INTEGRATIONS.md §2 `impact_context`).
//!
//! Given files/symbols/diff, determine: affected components, flows,
//! upstream/downstream consumers, contracts (routes), data, invariants,
//! tests, and a risk assessment.

use crate::components::component_for_path;
use crate::{trust::TrustedGraphView, Result};
use scc_core::kinds;
use scc_core::Severity;
use scc_store::Store;
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};

#[derive(Debug, Clone, Default, serde::Serialize)]
// trace:exempt reason=internal-detail
pub struct Impact {
    pub files: Vec<String>,
    pub components: Vec<String>, // component ids
    pub flows: Vec<String>,      // flow ids
    pub upstream: Vec<String>,   // component ids that depend on affected
    pub downstream: Vec<String>, // component ids affected depends on
    pub contracts: Vec<String>,  // route ids
    pub data: Vec<String>,       // store/data entity ids
    pub invariants: Vec<String>, // invariant ids
    pub tests: Vec<String>,      // test entity ids
    pub risk: String,            // low | medium | high
    #[serde(default)]
    pub notes: Vec<String>,
    /// Per-file importer closure: (importing file, depth, provenance).
    /// The primary impact signal — components/flows interpret it, and the
    /// pack renders it first so a glued component never hides file truth.
    #[serde(default)]
    pub importers: Vec<Importer>,
    /// Historical co-change partners not in the current file set.
    /// Never merged into `components` / `flows` / `contracts` / `data`.
    #[serde(default)]
    pub forgotten_partners: Vec<ForgottenPartner>,
}

/// A file that historically changes with an affected file but is not in
/// the current impact file set. Reason is always `cochange` here.
/// A file importing (transitively) an impact target, with BFS depth and
/// the provenance of the edge that discovered it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
// trace:exempt reason=internal-detail
pub struct Importer {
    pub file: String,
    pub depth: u32,
    pub provenance: scc_core::Provenance,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
// trace:exempt reason=internal-detail
pub struct ForgottenPartner {
    pub file: String,
    pub partner: String,
    pub commits: u32,
    pub reason: String,
}

/// Co-change partners of `changed` that are not themselves in `changed`.
/// Deterministic: sorted by commits desc, then file, then partner.
// trace:v1 id=impl.scc.impact.forgotten-partners work=WORK-ripwire-lessons-phase6 satisfies=REQ-forgotten-impact-partners
pub fn forgotten_cochange_partners(
    pairs: &[crate::cochange::CochangePair],
    changed: &[String],
) -> Vec<ForgottenPartner> {
    let changed_set: std::collections::BTreeSet<&str> =
        changed.iter().map(|s| s.as_str()).collect();
    let mut out: Vec<ForgottenPartner> = Vec::new();
    for pair in pairs {
        let (file, partner) = if changed_set.contains(pair.a.as_str())
            && !changed_set.contains(pair.b.as_str())
        {
            (pair.a.clone(), pair.b.clone())
        } else if changed_set.contains(pair.b.as_str()) && !changed_set.contains(pair.a.as_str()) {
            (pair.b.clone(), pair.a.clone())
        } else {
            continue;
        };
        out.push(ForgottenPartner {
            file,
            partner,
            commits: pair.commits,
            reason: "cochange".into(),
        });
    }
    out.sort_by(|a, b| {
        b.commits
            .cmp(&a.commits)
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.partner.cmp(&b.partner))
    });
    out
}

/// Second wave — same-package / re-export callers: a file whose symbol
/// calls a symbol defined in an affected file is itself affected, even with
/// no import edge (Go same-package calls, unresolved receivers, facade
/// re-exports). Depth-graded like the import wave: seed depth + 1,
/// transitively.
#[allow(clippy::too_many_arguments)]
// trace:v1 id=impl.scc.impact.caller-wave work=WORK-SI-MMMJA4G6 satisfies=REQ-SCC-IR
fn caller_wave(
    view: &TrustedGraphView,
    graph: &crate::RealityGraph,
    importer_depth: &mut BTreeMap<String, u32>,
    importer_prov: &mut BTreeMap<String, scc_core::Provenance>,
    max_depth: u32,
) {
    let mut queue: VecDeque<(String, u32)> = importer_depth.iter().map(|(f, d)| (f.clone(), *d)).collect();
        // callee symbol id -> defining file (sweep once, not per edge).
        let mut sym_file: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
        for e in graph.entities_of_kind(kinds::SYMBOL) {
            if let Some(f) = e.attributes.get("file").and_then(|v| v.as_str()) {
                sym_file.insert(e.id.as_str(), f);
            }
        }
        while let Some((path, depth)) = queue.pop_front() {
            if depth >= max_depth {
                continue;
            }
            let target_file_id = scc_core::entity_id(&graph.repo_id, kinds::FILE, &path);
            // symbols defined in this file: CONTAINS edges file -> symbol.
            let mut owned: Vec<&str> = Vec::new();
            for r in view.out_pred(&target_file_id, scc_core::predicates::CONTAINS) {
                owned.push(r.object.as_str());
            }
            // reverse call edges into those symbols.
            let mut callers: Vec<(&str, scc_core::Provenance)> = Vec::new();
            for sym in &owned {
                for r in view.in_pred(sym, scc_core::predicates::CALLS) {
                    callers.push((r.subject.as_str(), r.provenance));
                }
            }
            callers.sort_by(|a, b| a.0.cmp(b.0));
            callers.dedup_by(|a, b| a.0 == b.0);
            for (caller_id, prov) in callers {
                let Some(caller_file) = sym_file.get(caller_id).copied() else { continue };
                if caller_file == path {
                    continue;
                }
                match importer_depth.get(caller_file) {
                    Some(&d) if d <= depth + 1 => {}
                    _ => {
                        importer_depth.insert(caller_file.to_string(), depth + 1);
                        importer_prov.entry(caller_file.to_string()).or_insert(prov);
                        queue.push_back((caller_file.to_string(), depth + 1));
                    }
                }
            }
        }
    }

// trace:v1 id=impl.scc.impact work=WORK-SCC-013 satisfies=REQ-forgotten-impact-partners,REQ-SCC-IR
// trace:v1 id=impl.scc.impact.importers work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
// trace:v1 id=impl.scc.impact.flowexact work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
// trace:v1 id=impl.impact-import-fallback work=WORK-SI-Z1KJWXDQ satisfies=REQ-SI-503JSBGP
pub fn compute_impact(
    view: &TrustedGraphView,
    store: &Store,
    files: &[String],
    symbols: &[String],
) -> Result<Impact> {
    let graph = &view.graph;
    let mut imp = Impact::default();

    // Ghost inputs must never produce a confident report: partition the
    // requested files into indexed vs unknown. Unknown targets are reported
    // in notes (partial) or refuse the whole query (all unknown).
    let (resolved_files, unresolved_files): (Vec<&String>, Vec<&String>) =
        files.iter().partition(|f| {
            view.entity(&scc_core::entity_id(&graph.repo_id, kinds::FILE, f)).is_some()
        });
    // symbols may be given as plain names — resolve against the index
    // (one full symbol sweep, not one per requested symbol).
    let mut resolved_sym_ids: HashSet<String> = HashSet::new();
    let mut unresolved_symbols: Vec<String> = Vec::new();
    let all_symbols = graph.entities_of_kind(kinds::SYMBOL);
    for s in symbols {
        let mut found = false;
        for e in &all_symbols {
            if e.name == *s {
                resolved_sym_ids.insert(e.id.clone());
                found = true;
            }
        }
        if !found && view.entity(s).is_some() {
            resolved_sym_ids.insert(s.clone());
            found = true;
        }
        if !found {
            unresolved_symbols.push(s.clone());
        }
    }

    // Cochange history is a legitimate signal on paths without file entities
    // (an unindexed repo still has git history): only refuse when there is
    // genuinely nothing to analyze — no resolved graph targets AND no
    // cochange pair touching a requested file. Otherwise proceed with a note.
    let pairs = crate::cochange::cached_cochange_pairs(store).unwrap_or_default();
    let has_cochange = files.iter().any(|f| {
        pairs.iter().any(|p| p.a == **f || p.b == **f)
    });
    if (!files.is_empty() || !symbols.is_empty())
        && resolved_files.is_empty()
        && resolved_sym_ids.is_empty()
        && !has_cochange
    {
        let mut unknown: Vec<String> = unresolved_files
            .iter()
            .map(|s| (*s).clone())
            .chain(unresolved_symbols.iter().cloned())
            .collect();
        unknown.sort();
        unknown.dedup();
        return Err(crate::GraphError::Impact(format!(
            "unknown target(s) {} — not in the index; refusing to fabricate",
            unknown.join(", ")
        )));
    }
    for f in &unresolved_files {
        imp.notes.push(format!("unknown target '{f}': not in index, excluded from analysis"));
    }
    for s in &unresolved_symbols {
        imp.notes.push(format!(
            "unknown symbol '{s}': not in index, excluded from analysis"
        ));
    }

    // Seed the importer/caller waves from both requested files and the files
    // defining requested symbols, so symbol-only impact queries get the same
    // transitive closure a file query gets.
    let mut seed_files: BTreeSet<String> = resolved_files
        .iter()
        .map(|f| (*f).clone())
        .collect();
    for sid in &resolved_sym_ids {
        if let Some(f) = view
            .entity(sid)
            .and_then(|e| e.attributes.get("file"))
            .and_then(|v| v.as_str())
        {
            seed_files.insert(f.to_string());
        }
    }

    // Per-file importer closure (the PRIMARY impact signal): BFS over
    // `imports` edges reversed (importer -> imported), seeded from the
    // resolved files. Components/flows below are interpretations of this
    // closure, not the closure itself — so a glued mega-component can make
    // them soupy without corrupting the file answer. Bounded: visited-set
    // dedup makes each file expand once; depth caps the fan-out. Provenance
    // travels with the edge; the shallowest depth wins on re-visit.
    let mut importer_depth: BTreeMap<String, u32> = BTreeMap::new();
    let mut importer_prov: BTreeMap<String, scc_core::Provenance> = BTreeMap::new();
    // trace:exempt reason=const-data
    const IMPORTER_MAX_DEPTH: u32 = 8;
    {
        let mut queue: VecDeque<(String, u32)> = VecDeque::new();
        for f in &seed_files {
            importer_depth.insert(f.clone(), 0);
            queue.push_back((f.clone(), 0));
        }
        while let Some((path, depth)) = queue.pop_front() {
            if depth >= IMPORTER_MAX_DEPTH {
                continue;
            }
            let target_id = scc_core::entity_id(&graph.repo_id, kinds::FILE, &path);
            for r in view.in_pred(&target_id, scc_core::predicates::IMPORTS) {
                let importer = match view.entity(&r.subject) {
                    Some(e) if e.kind == kinds::FILE => e.name.clone(),
                    _ => continue,
                };
                if files.iter().any(|f| f == &importer) {
                    continue;
                }
                match importer_depth.get(&importer) {
                    Some(&d) if d <= depth + 1 => {}
                    _ => {
                        importer_depth.insert(importer.clone(), depth + 1);
                        importer_prov.insert(importer.clone(), r.provenance);
                        queue.push_back((importer, depth + 1));
                    }
                }
            }
        }
    }

    caller_wave(view, graph, &mut importer_depth, &mut importer_prov, IMPORTER_MAX_DEPTH);

    // Issue #15 supplement: consult the indexed `imports` rows directly
    // (the same table the tests-to-run signal uses) for any wanted file
    // the edge waves missed. Edge BFS misses when the changed file is
    // imported through a form the resolver marks External/Unresolved
    // (`from src import util` -> external_api `src`), but the imports
    // row still names the importing file. Runs as a supplement, not an
    // all-or-nothing fallback: files the waves already found keep their
    // wave depth (contains_key guard); only genuinely missed files are
    // added, and only indexed files — never fabricated, never external.
    {
        // trace:inherit impl.scc.impact reason=import-row-supplement-inside-compute-impact
        let wanted: std::collections::BTreeSet<String> = seed_files.clone();
        if !wanted.is_empty() {
            if let Ok(rows) = store.all_imports() {
                for (file, module, names, _line, _typ) in &rows {
                    if files.iter().any(|f| f == file) {
                        continue;
                    }
                    if importer_depth.contains_key(file) {
                        continue;
                    }
                    if view.entity(&scc_core::entity_id(&graph.repo_id, kinds::FILE, file)).is_none() {
                        continue;
                    }
                    let target = module.replace('.', "/");
                    let hit = wanted.iter().any(|w| {
                        let stem = w.rsplit_once('.').map(|(s, _)| s).unwrap_or(w);
                        // member-exact: `from src import util` names stem
                        // `src/util` exactly — precise, no fuzzy over-match.
                        let member_exact = names.iter().any(|(local, imported)| {
                            format!("{target}/{imported}") == stem
                                || format!("{target}/{local}") == stem
                        });
                        // package import (`import src` / `from pkg import sub`)
                        // matches only the package entry file, never sibling
                        // modules that merely share the directory prefix.
                        let package_entry = w
                            .strip_prefix(&format!("{target}/"))
                            .map(|rel| {
                                !rel.contains('/')
                                    && (rel.starts_with("__init__.")
                                        || matches!(
                                            rel,
                                            "index.ts"
                                                | "index.tsx"
                                                | "index.js"
                                                | "index.jsx"
                                                | "index.mts"
                                                | "index.cts"
                                        ))
                            })
                            .unwrap_or(false);
                        member_exact
                            || package_entry
                            || *w == target
                            || target == *stem
                            || w.ends_with(&format!("/{target}"))
                    });
                    if hit {
                        importer_depth.insert(file.clone(), 1);
                        importer_prov.insert(file.clone(), scc_core::Provenance::Extracted);
                    }
                }
            }
        }
    }

    for (file, depth) in &importer_depth {
        if *depth == 0 {
            continue;
        }
        imp.importers.push(Importer {
            file: file.clone(),
            depth: *depth,
            provenance: importer_prov.get(file).copied().unwrap_or(scc_core::Provenance::Extracted),
        });
    }
    imp.importers.sort_by(|a, b| {
        a.depth.cmp(&b.depth).then_with(|| a.file.cmp(&b.file))
    });

    // Every resolved target and the full transitive importer/caller closure
    // is affected: components, flows, contracts, invariants, tests, and the
    // risk verdict must all interpret the same affected file set.
    let mut affected_files: BTreeSet<String> = seed_files;
    for im in &imp.importers {
        affected_files.insert(im.file.clone());
    }

    // File-scoped symbols over the full affected closure (requested files
    // plus transitive importers/callers), not only the requested files.
    let mut affected_symbol_ids: HashSet<String> = resolved_sym_ids.clone();
    for e in &all_symbols {
        if let Some(f) = e.attributes.get("file").and_then(|v| v.as_str()) {
            if affected_files.contains(f) {
                affected_symbol_ids.insert(e.id.clone());
            }
        }
    }

    // affected components: components containing affected files or symbols
    let mut affected_comps: BTreeSet<String> = BTreeSet::new();
    let comps = store.components()?;
    let candidates = component_candidates(&comps);
    let affected_comp_names: HashSet<String> = affected_files
        .iter()
        .map(|f| component_for_path(f, &candidates))
        .collect();
    let affected_sym_names: HashSet<&str> = all_symbols
        .iter()
        .filter(|e| affected_symbol_ids.contains(&e.id))
        .map(|e| e.name.as_str())
        .collect();
    for c in &comps {
        if affected_comp_names.contains(&c.name) {
            affected_comps.insert(c.id.clone());
        }
        let symbols_list: Vec<String> = c
            .attributes
            .get("implementation")
            .and_then(|i| i.get("symbols"))
            .and_then(|p| p.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        if symbols_list
            .iter()
            .any(|s| affected_sym_names.contains(s.as_str()))
        {
            affected_comps.insert(c.id.clone());
        }
    }
    // also via contains relationships
    let affected_file_ids: HashSet<String> = affected_files
        .iter()
        .map(|f| scc_core::entity_id(&graph.repo_id, kinds::FILE, f))
        .collect();
    for c in &comps {
        for r in view.out_pred(&c.id, scc_core::predicates::CONTAINS) {
            if affected_file_ids.contains(&r.object) {
                affected_comps.insert(c.id.clone());
            }
        }
    }

    imp.components = affected_comps.iter().cloned().collect();

    // flows containing affected components or their symbols
    let mut affected_syms: HashSet<String> = affected_symbol_ids;
    for cid in &affected_comps {
        for r in view.out_pred(cid, scc_core::predicates::CONTAINS) {
            // file ids, expand to symbols
            for sr in view.out_pred(&r.object, scc_core::predicates::CONTAINS) {
                affected_syms.insert(sr.object.clone());
            }
        }
    }

    // Flow matching by exact step identity — never substring. Steps carry
    // (actor, operation) over component/symbol ids; the old code ran a
    // steps×(components+symbols+files) `contains` matrix, which is both
    // quadratic AND wrong (component "api" matches every actor containing
    // those letters; django never finished). Exact id membership is linear
    // in total steps and terminates by construction — no time budget needed.
    let mut seen_flows: HashSet<&str> = HashSet::new();
    let all_flows = view.flows();
    // affected files' ids + affected symbol ids/names: exact step vocabulary.
    let mut step_vocab: HashSet<&str> = HashSet::new();
    for id in &affected_file_ids {
        step_vocab.insert(id.as_str());
    }
    for sid in &affected_syms {
        step_vocab.insert(sid.as_str());
        if let Some(e) = view.entity(sid) {
            step_vocab.insert(e.name.as_str());
        }
    }
    for cid in &affected_comps {
        step_vocab.insert(cid.as_str());
        if let Some(c) = view.entity(cid) {
            step_vocab.insert(c.name.as_str());
        }
    }
    for f in &affected_files {
        step_vocab.insert(f.as_str());
    }
    // requested file names too (steps sometimes name the path, not the id).
    for f in files {
        step_vocab.insert(f.as_str());
    }
    for flow in &all_flows {
        let steps_mention = flow.steps.iter().any(|s| {
            step_vocab.contains(s.actor.as_str()) || step_vocab.contains(s.operation.as_str())
        });
        if steps_mention && seen_flows.insert(flow.id.as_str()) {
            imp.flows.push(flow.id.clone());
        }
    }
    // entrypoint attribute on flows
    for flow in &all_flows {
        if let Some(ep) = flow.attributes.get("entrypoint").and_then(|v| v.as_str()) {
            if affected_syms.contains(ep) && seen_flows.insert(flow.id.as_str()) {
                imp.flows.push(flow.id.clone());
            }
        }
    }

    // upstream (depend on affected) / downstream (affected depends on)
    for cid in &affected_comps {
        for r in view.out_pred(cid, scc_core::predicates::DEPENDS_ON) {
            imp.downstream.push(r.object.clone());
        }
        for r in view.in_pred(cid, scc_core::predicates::DEPENDS_ON) {
            imp.upstream.push(r.subject.clone());
        }
    }
    imp.upstream.sort();
    imp.upstream.dedup();
    imp.downstream.sort();
    imp.downstream.dedup();

    // contracts: routes handled by affected symbols
    for sid in &affected_syms {
        for r in view.out_pred(sid, scc_core::predicates::HANDLES) {
            imp.contracts.push(r.object.clone());
        }
    }

    // data: stores owned by affected components + accessed by affected symbols
    for cid in &affected_comps {
        for r in view.out_pred(cid, scc_core::predicates::OWNS) {
            imp.data.push(r.object.clone());
        }
    }
    for sid in &affected_syms {
        for pred in ["reads", "writes", "queries"] {
            for r in view.out_pred(sid, pred) {
                imp.data.push(r.object.clone());
            }
        }
    }
    imp.data.sort();
    imp.data.dedup();

    // invariants whose scope intersects affected entities
    for inv in &view.invariants() {
        let scoped = inv
            .scope
            .iter()
            .any(|s| affected_comps.contains(s) || imp.data.contains(s));
        if scoped {
            imp.invariants.push(inv.id.clone());
        }
    }

    // tests covering affected symbols
    for sid in &affected_syms {
        for r in view.out_pred(sid, scc_core::predicates::TESTED_BY) {
            imp.tests.push(r.object.clone());
        }
    }
    imp.tests.sort();
    imp.tests.dedup();

    imp.files = files.to_vec();

    // risk: high if critical invariants affected or contracts changed;
    // medium if flows affected; else low
    let critical_invariants = imp
        .invariants
        .iter()
        .filter(|iid| {
            graph
                .invariants
                .iter()
                .find(|i| i.id == **iid)
                .map(|i| i.severity == Severity::Critical)
                .unwrap_or(false)
        })
        .count();
    if critical_invariants > 0 || !imp.contracts.is_empty() {
        imp.risk = "high".into();
        if critical_invariants > 0 {
            imp.notes.push(format!(
                "{critical_invariants} critical invariant(s) in scope of the change"
            ));
        }
        if !imp.contracts.is_empty() {
            imp.notes.push(format!(
                "{} API contract(s) (routes) affected — consumers may break",
                imp.contracts.len()
            ));
        }
    } else if !imp.flows.is_empty() || !imp.tests.is_empty() {
        imp.risk = "medium".into();
    } else {
        imp.risk = "low".into();
    }
    if !imp.tests.is_empty() {
        imp.notes.push(format!(
            "{} test(s) exercise the affected code",
            imp.tests.len()
        ));
    }

    let pairs = crate::cochange::cached_cochange_pairs(store).unwrap_or_default();
    imp.forgotten_partners = forgotten_cochange_partners(&pairs, &imp.files);
    if !imp.forgotten_partners.is_empty() {
        imp.notes.push(format!(
            "{} forgotten co-change partner(s) — historical, not EXTRACTED impact",
            imp.forgotten_partners.len()
        ));
    }

    Ok(imp)
}

// trace:exempt reason=internal-detail
fn component_candidates(comps: &[scc_core::Entity]) -> Vec<crate::components::ComponentCandidate> {
    comps
        .iter()
        .map(|c| {
            let mut dirs: Vec<String> = c
                .attributes
                .get("implementation")
                .and_then(|i| i.get("paths"))
                .and_then(|p| p.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            if dirs.is_empty() {
                dirs.push(c.name.clone());
            }
            crate::components::ComponentCandidate {
                name: c.name.clone(),
                dirs,
                boundary_kind: c
                    .attributes
                    .get("boundary_kind")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| crate::components::BOUNDARY_CODE_REGION.to_string()),
                intent: c
                    .attributes
                    .get("intent")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
            }
        })
        .collect()
}

/// Files/symbols in the current diff (git diff --name-only).
// trace:exempt reason=internal-detail
pub fn diff_files(store: &Store, base: Option<&str>) -> Result<Vec<String>> {
    let root = &store.root;
    if let Some(b) = base {
        let verify = std::process::Command::new("git")
            .args(["rev-parse", "--verify", "--quiet", &format!("{b}^{{commit}}")])
            .current_dir(root)
            .output()
            .map_err(|e| crate::GraphError::Impact(format!("cannot run git rev-parse: {e}")))?;
        if !verify.status.success() {
            let detail = String::from_utf8_lossy(&verify.stderr).trim().to_string();
            return Err(crate::GraphError::Impact(if detail.is_empty() {
                format!("unknown revision '{b}'")
            } else {
                format!("git diff failed for base '{b}': {detail}")
            }));
        }
    }
    let mut cmd = std::process::Command::new("git");
    cmd.args(["diff", "--name-only", "--diff-filter=ACDMRT"]);
    if let Some(b) = base {
        cmd.arg(format!("{b}...HEAD"));
    } else {
        cmd.arg("HEAD");
    }
    cmd.arg("--");
    let base_label = base.unwrap_or("HEAD");
    let out = cmd
        .current_dir(root)
        .output()
        .map_err(|e| crate::GraphError::Impact(format!("cannot run git diff: {e}")))?;
    if !out.status.success() {
        let detail = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(crate::GraphError::Impact(if detail.is_empty() {
            format!("git diff failed for base '{base_label}'")
        } else {
            format!("git diff failed for base '{base_label}': {detail}")
        }));
    }
    let mut files = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let line = line.trim();
        if !line.is_empty() {
            files.push(line.to_string());
        }
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    // trace:exempt reason=unit-test
    fn fixture_two_file_call() -> (tempfile::TempDir, Store) {
        use scc_core::{Entity, Relationship};
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let store = Store::open(&dir.path().join("scc.db"), &root).unwrap();
        let repo = store.repository().id.clone();
        // a.go defines Svc.Do; b.go calls it with no import edge
        // (same-package shape).
        for (path, sym) in [("a.go", "Svc.Do"), ("b.go", "main")] {
            let fid = scc_core::entity_id(&repo, kinds::FILE, path);
            store.insert_entity(&Entity::new(fid.clone(), kinds::FILE, path.to_string()), &[path.to_string()]).unwrap();
            let sid = scc_core::entity_id(&repo, kinds::SYMBOL, &format!("{path}/{sym}"));
            let mut se = Entity::new(sid.clone(), kinds::SYMBOL, sym.to_string());
            se.attr("file", serde_json::json!(path));
            store.insert_entity(&se, &[path.to_string()]).unwrap();
            store.insert_relationship(&Relationship::new(
                format!("contains-{path}"), fid, scc_core::predicates::CONTAINS, sid, scc_core::Provenance::Extracted,
            ), path).unwrap();
        }
        let a_sym = scc_core::entity_id(&repo, kinds::SYMBOL, "a.go/Svc.Do");
        let b_sym = scc_core::entity_id(&repo, kinds::SYMBOL, "b.go/main");
        store.insert_relationship(&Relationship::new(
            "calls-b-a".to_string(), b_sym, scc_core::predicates::CALLS, a_sym, scc_core::Provenance::Extracted,
        ), "b.go").unwrap();
        (dir, store)
    }

    #[test]
    // trace:v1 id=test.impact-import-fallback-recall work=WORK-SI-Z1KJWXDQ satisfies=REQ-SI-503JSBGP exercises=impl.impact-import-fallback
    fn import_row_fallback_names_package_member_importer() {
        use scc_core::Entity;
        // `from src import util` resolves External (no file edge), but the
        // imports row still names the importing file — the fallback must
        // surface it at file level instead of answering 0%.
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(root.join("src")).unwrap();
        let store = Store::open(&dir.path().join("scc.db"), &root).unwrap();
        let repo = store.repository().id.clone();
        for path in ["src/util.py", "src/viapkg.py"] {
            let fid = scc_core::entity_id(&repo, kinds::FILE, path);
            store.insert_entity(&Entity::new(fid, kinds::FILE, path.to_string()), &[path.to_string()]).unwrap();
        }
        store.insert_imports("src/viapkg.py", &[("src".into(), vec![("util".into(), "util".into())], 1, "member".into())]).unwrap();
        let g = crate::RealityGraph::load(&store).unwrap();
        let v = TrustedGraphView::new(&g, &store, &[], crate::TrustPolicy::default());
        let imp = compute_impact(&v, &store, &["src/util.py".to_string()], &[]).unwrap();
        assert!(imp.importers.iter().any(|i| i.file == "src/viapkg.py"), "{imp:?}");
    }

    #[test]
    // trace:v1 id=test.scc.impact.caller-wave verifies=REQ-SCC-IR exercises=impl.scc.impact.caller-wave
    fn caller_wave_pulls_same_package_callers() {
        let (_dir, store) = fixture_two_file_call();
        let g = crate::RealityGraph::load(&store).unwrap();
        let v = TrustedGraphView::new(&g, &store, &[], crate::TrustPolicy::default());
        let imp = compute_impact(&v, &store, &["a.go".to_string()], &[]).unwrap();
        assert!(imp.importers.iter().any(|i| i.file == "b.go"), "{imp:?}");
    }

    #[test]
    // trace:v1 id=test.scc.impact.import-row-no-sibling-match verifies=REQ-SI-503JSBGP exercises=impl.impact-import-fallback
    fn import_row_supplement_does_not_match_sibling_files() {
        use scc_core::Entity;
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(root.join("src/pkg")).unwrap();
        let store = Store::open(&dir.path().join("scc.db"), &root).unwrap();
        let repo = store.repository().id.clone();
        for path in ["src/util.py", "src/otherpkg.py", "src/pkg/__init__.py"] {
            let fid = scc_core::entity_id(&repo, kinds::FILE, path);
            store
                .insert_entity(&Entity::new(fid, kinds::FILE, path.to_string()), &[path.to_string()])
                .unwrap();
        }
        // `import src` in a sibling file must not claim it imports src/util.py.
        store
            .insert_imports(
                "src/otherpkg.py",
                &[("src".into(), vec![("src".into(), "src".into())], 1, "module".into())],
            )
            .unwrap();
        let g = crate::RealityGraph::load(&store).unwrap();
        let v = TrustedGraphView::new(&g, &store, &[], crate::TrustPolicy::default());
        let imp = compute_impact(&v, &store, &["src/util.py".to_string()], &[]).unwrap();
        assert!(
            !imp.importers.iter().any(|i| i.file == "src/otherpkg.py"),
            "module import must not match every sibling under the package: {imp:?}"
        );

        // A package import still matches the package's __init__.py entry.
        store
            .insert_imports(
                "src/otherpkg.py",
                &[("src.pkg".into(), vec![("src".into(), "src".into())], 2, "module".into())],
            )
            .unwrap();
        let g = crate::RealityGraph::load(&store).unwrap();
        let v = TrustedGraphView::new(&g, &store, &[], crate::TrustPolicy::default());
        let imp = compute_impact(&v, &store, &["src/pkg/__init__.py".to_string()], &[]).unwrap();
        assert!(
            imp.importers.iter().any(|i| i.file == "src/otherpkg.py"),
            "package entry should match: {imp:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.impact.transitive-closure-affects verifies=REQ-SCC-IR exercises=impl.scc.impact.importers
    fn transitive_importers_feed_components_flows_contracts_tests_and_risk() {
        use scc_core::{component_id, Entity, Flow, FlowKind, FlowStep, Provenance, Relationship};
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let store = Store::open(&dir.path().join("scc.db"), &root).unwrap();
        let repo = store.repository().id.clone();

        for (path, sym) in [
            ("lib.py", "core"),
            ("mid.py", "mid"),
            ("route.py", "handler"),
        ] {
            let fid = scc_core::entity_id(&repo, kinds::FILE, path);
            store
                .insert_entity(&Entity::new(fid, kinds::FILE, path.to_string()), &[path.to_string()])
                .unwrap();
            let sid = scc_core::symbol_id(&repo, path, sym);
            let mut se = Entity::new(sid, kinds::SYMBOL, sym);
            se.attr("file", serde_json::json!(path));
            store.insert_entity(&se, &[path.to_string()]).unwrap();
        }
        let file_id = |p: &str| scc_core::entity_id(&repo, kinds::FILE, p);
        store
            .insert_relationship(
                &Relationship::new(
                    "imp-mid",
                    file_id("mid.py"),
                    scc_core::predicates::IMPORTS,
                    file_id("lib.py"),
                    Provenance::Extracted,
                ),
                "mid.py",
            )
            .unwrap();
        store
            .insert_relationship(
                &Relationship::new(
                    "imp-route",
                    file_id("route.py"),
                    scc_core::predicates::IMPORTS,
                    file_id("mid.py"),
                    Provenance::Extracted,
                ),
                "route.py",
            )
            .unwrap();

        let comp = |name: &str, path: &str, sym: &str| {
            let mut c = Entity::new(component_id(&repo, name), kinds::COMPONENT, name);
            c.attr(
                "implementation",
                serde_json::json!({ "paths": [path], "symbols": [sym] }),
            );
            c
        };
        let core = comp("core", "lib.py", "core");
        let shared = comp("shared", "mid.py", "mid");
        let api = comp("api", "route.py", "handler");
        store
            .replace_components(&[core.clone(), shared.clone(), api.clone()])
            .unwrap();

        let handler = scc_core::symbol_id(&repo, "route.py", "handler");
        let route = scc_core::entity_id(&repo, kinds::ROUTE, "GET /x");
        store
            .insert_entity(
                &Entity::new(route.clone(), kinds::ROUTE, "GET /x"),
                &["route.py".to_string()],
            )
            .unwrap();
        store
            .insert_relationship(
                &Relationship::new(
                    "handles-x",
                    handler.clone(),
                    scc_core::predicates::HANDLES,
                    route.clone(),
                    Provenance::Extracted,
                ),
                "route.py",
            )
            .unwrap();
        let test = scc_core::entity_id(&repo, kinds::TEST, "route.py/test_handler");
        store
            .insert_entity(
                &Entity::new(test.clone(), kinds::TEST, "test_handler"),
                &["route.py".to_string()],
            )
            .unwrap();
        store
            .insert_relationship(
                &Relationship::new(
                    "tested-x",
                    handler.clone(),
                    scc_core::predicates::TESTED_BY,
                    test.clone(),
                    Provenance::Extracted,
                ),
                "route.py",
            )
            .unwrap();
        let flow_id = scc_core::entity_id(&repo, kinds::FLOW, "get-/x");
        store
            .replace_flows(&[Flow {
                id: flow_id.clone(),
                kind: FlowKind::Sequence,
                name: "get-/x".into(),
                trigger: Some("GET /x".into()),
                steps: vec![FlowStep {
                    id: "step:1".into(),
                    order: 1,
                    actor: api.id.clone(),
                    operation: "handler".into(),
                    condition: None,
                    r#async: None,
                    timeout_ms: None,
                    retry_policy: None,
                    failure_outcome: None,
                    provenance: Some(Provenance::Extracted),
                    evidence: Vec::new(),
                }],
                attributes: Default::default(),
            }])
            .unwrap();

        let g = crate::RealityGraph::load(&store).unwrap();
        let v = TrustedGraphView::new(&g, &store, &[], crate::TrustPolicy::default());
        let imp = compute_impact(&v, &store, &["lib.py".to_string()], &[]).unwrap();

        assert!(imp.importers.iter().any(|i| i.file == "mid.py" && i.depth == 1), "{imp:?}");
        assert!(imp.importers.iter().any(|i| i.file == "route.py" && i.depth == 2), "{imp:?}");
        for id in [&core.id, &shared.id, &api.id] {
            assert!(imp.components.contains(id), "missing component {id}: {imp:?}");
        }
        assert!(imp.flows.contains(&flow_id), "flow not affected: {imp:?}");
        assert!(imp.contracts.contains(&route), "contract not affected: {imp:?}");
        assert!(imp.tests.contains(&test), "test not affected: {imp:?}");
        assert_eq!(imp.risk, "high", "{imp:?}");
    }

    #[test]
    // trace:v1 id=test.scc.impact.unknown-symbol-refused verifies=REQ-SI-503JSBGP exercises=impl.scc.impact
    fn unknown_symbol_fails_closed_and_partial_symbol_is_noted() {
        let (_dir, store) = fixture_two_file_call();
        let g = crate::RealityGraph::load(&store).unwrap();
        let v = TrustedGraphView::new(&g, &store, &[], crate::TrustPolicy::default());
        let err = compute_impact(&v, &store, &[], &["ghost_symbol".into()])
            .expect_err("unknown symbol-only query must not fabricate a low-risk report");
        assert!(err.to_string().contains("refusing to fabricate"), "{err}");
        assert!(err.to_string().contains("ghost_symbol"), "{err}");

        let imp = compute_impact(
            &v,
            &store,
            &["a.go".to_string()],
            &["ghost_symbol".into()],
        )
        .unwrap();
        assert!(
            imp.notes
                .iter()
                .any(|n| n.contains("unknown symbol 'ghost_symbol'")),
            "partial unknown symbol should be disclosed: {imp:?}"
        );
    }

    #[test]
    // trace:exempt reason=internal-detail
    fn empty_impact() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let store = Store::open(&dir.path().join("scc.db"), &root).unwrap();
        let g = crate::RealityGraph::load(&store).unwrap();
        let v = TrustedGraphView::new(&g, &store, &[], crate::TrustPolicy::default());
        let imp = compute_impact(&v, &store, &[], &[]).unwrap();
        assert!(imp.components.is_empty());
        assert_eq!(imp.risk, "low");
        assert!(imp.forgotten_partners.is_empty());
    }

    #[test]
    // trace:v1 id=test.scc.impact.ghost-target-refused verifies=REQ-SI-503JSBGP exercises=impl.scc.impact
    fn ghost_target_refused() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let store = Store::open(&dir.path().join("scc.db"), &root).unwrap();
        let g = crate::RealityGraph::load(&store).unwrap();
        let v = TrustedGraphView::new(&g, &store, &[], crate::TrustPolicy::default());
        let err = compute_impact(&v, &store, &["src/handle.rs".into()], &[])
            .expect_err("nonexistent path must not produce a report");
        assert!(err.to_string().contains("refusing to fabricate"), "{err}");
        assert!(err.to_string().contains("src/handle.rs"), "{err}");
    }

    #[test]
    // trace:v1 id=test.scc.impact.forgotten-partners verifies=REQ-forgotten-impact-partners exercises=impl.scc.impact.forgotten-partners
    fn forgotten_partners_are_not_semantic_impact() {
        let pairs = vec![
            crate::cochange::CochangePair {
                a: "src/a.py".into(),
                b: "src/b.py".into(),
                commits: 3,
            },
            crate::cochange::CochangePair {
                a: "src/a.py".into(),
                b: "src/c.py".into(),
                commits: 2,
            },
        ];
        let found = forgotten_cochange_partners(&pairs, &["src/a.py".into()]);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].partner, "src/b.py");
        assert_eq!(found[0].commits, 3);
        assert_eq!(found[0].reason, "cochange");
        assert_eq!(found[1].partner, "src/c.py");
        let none = forgotten_cochange_partners(
            &pairs,
            &["src/a.py".into(), "src/b.py".into(), "src/c.py".into()],
        );
        assert!(
            none.is_empty(),
            "partners already in the change set are not forgotten"
        );
    }

    #[test]
    // trace:exempt reason=unit-test
    fn diff_files_unknown_ref_fails_instead_of_empty() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&root)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "SCC Test"]);
        git(&["config", "commit.gpgsign", "false"]);
        std::fs::write(root.join("a.py"), "a = 1\n").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "one"]);
        let store = Store::open(&dir.path().join("scc.db"), &root).unwrap();
        let err = diff_files(&store, Some("nope"))
            .expect_err("unknown ref must not report an empty diff");
        assert!(err.to_string().contains("unknown revision 'nope'"), "{err}");
        let files = diff_files(&store, Some("HEAD")).unwrap();
        assert!(files.is_empty(), "{files:?}");
    }

    #[test]
    // trace:exempt reason=unit-test
    fn diff_files_includes_deleted_files() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&root)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "SCC Test"]);
        git(&["config", "commit.gpgsign", "false"]);
        std::fs::write(root.join("gone.py"), "a = 1\n").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "one"]);
        std::fs::remove_file(root.join("gone.py")).unwrap();
        let store = Store::open(&dir.path().join("scc.db"), &root).unwrap();
        let files = diff_files(&store, None).unwrap();
        assert!(files.iter().any(|f| f == "gone.py"), "deleted file dropped: {files:?}");
    }
}
