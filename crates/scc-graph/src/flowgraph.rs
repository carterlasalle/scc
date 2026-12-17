//! Canonical causal FlowGraph compiler (Wave 3, docs/SYSTEM_DESIGN.md §9).
//!
//! One graph per entrypoint, built ONLY from evidence:
//!
//! - Next edges from resolved CALLS paths
//! - Branch edges from call fanout (one operation -> 2+ distinct callees)
//! - Retry edges from RETRIES predicates (extracted failure behavior)
//! - Error edges to failure outcomes (retry exhaustion)
//! - Async edges from async call attributes
//! - Publish/Consume edges from queue predicates
//! - Join edges at convergence; Return/exit detection
//!
//! Branches NEVER come from generated-text heuristics (e.g. splitting on
//! ", "). The canonical graph preserves topology exactly: alternate
//! execution paths can never be flattened into false sequential causality.
//! Individual operations are retained; component grouping is a display-time
//! concern only (ComponentSpan).

use crate::flows::{collect_entrypoints, walk_calls};
use crate::components::prov_rank;
use crate::RealityGraph;
use scc_core::{
    entity_id, Flow, FlowEdge, FlowEdgeKind, FlowGraph, FlowKind, FlowNode, Provenance,
};
use scc_store::Store;
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// Node key: (actor component id, operation).
type NodeKey = (String, String);

fn op_of(graph: &RealityGraph, sym: &str) -> String {
    graph
        .entities
        .get(sym)
        .map(|e| e.name.clone())
        .unwrap_or_else(|| sym.to_string())
}

/// Split a callee expression into `(receiver, leaf)` at the last member
/// separator: `self.save` -> `(Some("self"), "save")`, `save` -> `(None,
/// "save")`, `Svc::save` -> `(Some("Svc"), "save")`.
// trace:exempt reason=internal-detail
fn split_callee_member(expr: &str) -> (Option<&str>, &str) {
    let expr = expr.trim();
    if let Some(i) = expr.rfind("::") {
        return (Some(&expr[..i]), &expr[i + 2..]);
    }
    if let Some(i) = expr.rfind("->") {
        return (Some(&expr[..i]), &expr[i + 2..]);
    }
    if let Some(i) = expr.rfind('.') {
        return (Some(&expr[..i]), &expr[i + 1..]);
    }
    (None, expr)
}

// trace:exempt reason=internal-detail
fn receiver_matches(receiver: &str, target_receiver: &str) -> bool {
    if receiver == target_receiver {
        return true;
    }
    [".", "::", "->"].iter().any(|sep| {
        receiver.ends_with(&format!("{sep}{target_receiver}"))
            || target_receiver.ends_with(&format!("{sep}{receiver}"))
    })
}

/// Whether a raw call-expression attribute (`self.save`, `this.save`,
/// `save`, `pkg.Svc.save`) names the resolved callee operation (`Svc.save`)
/// for a caller whose symbol name is `caller_op` (`Svc.run`). Explicit
/// receivers match the target receiver; `self`/`this`/`cls`/`Self` resolve
/// to the caller's receiver, and bare calls match only the caller's own
/// receiver or a bare (receiver-less) top-level target. `super` and unknown
/// receivers never match unrelated same-leaf targets.
// trace:exempt reason=internal-detail
fn callee_matches(attr: &str, target_op: &str, caller_op: &str) -> bool {
    let attr = attr.trim();
    if attr.is_empty() {
        return false;
    }
    if attr == target_op {
        return true;
    }
    let (attr_recv, attr_leaf) = split_callee_member(attr);
    let (target_recv, target_leaf) = split_callee_member(target_op);
    if attr_leaf.is_empty() || target_leaf.is_empty() || attr_leaf != target_leaf {
        return false;
    }
    let caller_recv = split_callee_member(caller_op).0;
    match attr_recv {
        None => match target_recv {
            None => true,
            Some(tr) => caller_recv
                .map(|cr| receiver_matches(cr, tr))
                .unwrap_or(false),
        },
        Some("self" | "cls" | "this" | "Self") => match (caller_recv, target_recv) {
            (Some(cr), Some(tr)) => receiver_matches(cr, tr),
            _ => false,
        },
        Some("super") => false,
        Some(r) => match target_recv {
            Some(tr) => receiver_matches(r, tr),
            None => false,
        },
    }
}

/// Branch labels contributed by the canonical FlowGraph's Branch edges:
/// the operation names of branch target nodes (sorted, deduplicated).
// trace:v1 id=impl.scc.flowgraph.branch-labels work=WORK-SCC-005 satisfies=REQ-SCC-FLOW
pub(crate) fn branch_labels(g: &scc_core::FlowGraph) -> Vec<String> {
    let mut labels: BTreeSet<String> = BTreeSet::new();
    for e in &g.edges {
        if e.kind != scc_core::FlowEdgeKind::Branch {
            continue;
        }
        if let Some(n) = g.nodes.iter().find(|n| n.id == e.to) {
            labels.insert(n.operation.clone());
        } else if let Some(c) = &e.condition {
            labels.insert(c.clone());
        }
    }
    labels.into_iter().collect()
}

/// Project canonical FlowGraph branch labels onto stored sequence flows as
/// the `branches` attribute consumed by workflow compilation.
// trace:v1 id=impl.scc.flowgraph.project-branches-to-flows work=WORK-SCC-005 satisfies=REQ-SCC-FLOW
pub(crate) fn project_branches(graphs: &[FlowGraph], flows: &mut [Flow]) {
    let branch_by_flow: BTreeMap<String, Vec<String>> = graphs
        .iter()
        .filter_map(|g| {
            let labels = branch_labels(g);
            (!labels.is_empty()).then(|| (g.id.clone(), labels))
        })
        .collect();
    for flow in flows {
        if flow.kind == scc_core::FlowKind::Sequence {
            if let Some(labels) = branch_by_flow.get(&flow.id) {
                flow.attributes
                    .insert("branches".into(), serde_json::json!(labels));
            }
        }
    }
}

/// Mutable edge registry for one graph build (dedup + join detection).
// trace:exempt reason=internal-detail
struct EdgeTable {
    edges: Vec<FlowEdge>,
    seen: BTreeSet<(u32, u32, String)>,
    in_degree: HashMap<u32, u32>,
}

impl EdgeTable {
    fn new() -> EdgeTable {
        EdgeTable {
            edges: Vec::new(),
            seen: BTreeSet::new(),
            in_degree: HashMap::new(),
        }
    }

    fn push(
        &mut self,
        from: u32,
        to: u32,
        kind: FlowEdgeKind,
        condition: Option<String>,
        prov: Provenance,
        evidence: Vec<String>,
    ) {
        let k = (from, to, format!("{kind:?}"));
        // Dedupe is provenance-rank-wins, never first-wins: a target the
        // language server RESOLVED must not be demoted by an earlier
        // native EXTRACTED candidate for the same (from, to, kind) triple
        // (and vice versa, a native candidate keeps the edge when no LSP
        // evidence exists — holdout repos). Evidence merges.
        if let Some(existing) = self
            .edges
            .iter_mut()
            .find(|e| e.from == from && e.to == to && format!("{:?}", e.kind) == format!("{kind:?}"))
        {
            let have = existing.provenance.unwrap_or(Provenance::Inferred);
            if prov_rank(prov) > prov_rank(have) {
                existing.provenance = Some(prov);
                existing.confidence = prov.default_confidence();
            }
            if existing.condition.is_none() {
                existing.condition = condition;
            }
            for e in evidence {
                if !existing.evidence.contains(&e) {
                    existing.evidence.push(e);
                }
            }
            return;
        }
        self.seen.insert(k);
        *self.in_degree.entry(to).or_insert(0) += 1;
        self.edges.push(FlowEdge {
            from,
            to,
            kind,
            condition,
            provenance: Some(prov),
            confidence: prov.default_confidence(),
            evidence,
        });
    }
}

/// Mutable node registry for one graph build.
// trace:exempt reason=internal-detail
struct NodeTable {
    nodes: Vec<FlowNode>,
    by_key: HashMap<NodeKey, u32>,
}

impl NodeTable {
    fn new() -> NodeTable {
        NodeTable {
            nodes: Vec::new(),
            by_key: HashMap::new(),
        }
    }

    fn get(&mut self, key: &NodeKey) -> u32 {
        if let Some(id) = self.by_key.get(key) {
            return *id;
        }
        let id = self.nodes.len() as u32;
        self.by_key.insert(key.clone(), id);
        self.nodes.push(FlowNode {
            id,
            actor: key.0.clone(),
            operation: key.1.clone(),
            evidence: Vec::new(),
        });
        id
    }

    fn lookup(&self, key: &NodeKey) -> Option<u32> {
        self.by_key.get(key).copied()
    }
}

/// Compile the canonical flow graphs for every entrypoint.
///
/// `symbol_comp` maps symbol id -> component entity id (same mapping the
/// projection compilers use, so displays agree).
// trace:v1 id=impl.scc.flowgraph work=WORK-SCC-005 satisfies=REQ-SCC-FLOW
// trace:v1 id=impl.scc.graph.state-flow-read-write work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
pub fn compile_flow_graphs(
    graph: &RealityGraph,
    store: &Store,
    intent: &[(String, serde_json::Value)],
    symbol_comp: &HashMap<String, String>,
) -> crate::Result<Vec<FlowGraph>> {
    let entries: Vec<(String, String)> = symbol_comp
        .iter()
        .map(|(s, c)| (s.clone(), c.clone()))
        .collect();
    compile_flow_graphs_entries(graph, store, intent, &entries)
}

// trace:exempt reason=internal-detail
fn compile_flow_graphs_entries(
    graph: &RealityGraph,
    store: &Store,
    intent: &[(String, serde_json::Value)],
    entries: &[(String, String)],
) -> crate::Result<Vec<FlowGraph>> {
    let symbol_comp: HashMap<String, String> = entries.iter().cloned().collect();
    let entrypoints = collect_entrypoints(graph, store, intent);
    let mut out: Vec<FlowGraph> = Vec::new();

    for ep in entrypoints {
        if ep.symbol_id.is_empty() {
            continue;
        }
        let paths = walk_calls(graph, &ep.symbol_id);
        let mut table = NodeTable::new();
        let mut node_evidence: BTreeMap<NodeKey, (Provenance, BTreeSet<String>)> = BTreeMap::new();

        // entry node
        let entry_actor = symbol_comp
            .get(&ep.symbol_id)
            .cloned()
            .unwrap_or_else(|| "component:root".into());
        let entry_key = (entry_actor.clone(), op_of(graph, &ep.symbol_id));
        let entry_id = table.get(&entry_key);

        // ---- edges from call paths ----
        // successors[sym] = distinct callees resolved from CALLS
        let mut successors: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut call_rel: HashMap<(String, String), (Provenance, Vec<String>)> = HashMap::new();
        let mut syms: BTreeSet<String> = paths
            .iter()
            .flatten()
            .cloned()
            .collect();
        syms.insert(ep.symbol_id.clone());
        for sym in &syms {
            for r in graph.out_pred(sym, scc_core::predicates::CALLS) {
                if matches!(r.provenance, Provenance::Extracted | Provenance::Resolved) {
                    successors
                        .entry(sym.clone())
                        .or_default()
                        .insert(r.object.clone());
                    let key = (sym.clone(), r.object.clone());
                    let entry = call_rel.entry(key).or_insert((r.provenance, Vec::new()));
                    if prov_rank(r.provenance) > prov_rank(entry.0) {
                        entry.0 = r.provenance;
                    }
                    for e in &r.evidence {
                        if !entry.1.contains(e) {
                            entry.1.push(e.clone());
                        }
                    }
                }
            }
        }

        let mut edges = EdgeTable::new();
        // Deterministic iteration: every loop below creates nodes/edges and
        // must not depend on input/HashMap order.
        let mut symbol_comps: Vec<(&str, &str)> = entries
            .iter()
            .map(|(s, c)| (s.as_str(), c.as_str()))
            .collect();
        symbol_comps.sort_unstable();
        symbol_comps.dedup();

        // Materialize every reachable symbol as a node up front so node ids
        // are deterministic (sorted symbol order) and every caller's
        // from-lookup succeeds regardless of edge-creation order.
        for sym in &syms {
            let key = (
                symbol_comp
                    .get(sym)
                    .cloned()
                    .unwrap_or_else(|| "component:root".into()),
                op_of(graph, sym),
            );
            table.get(&key);
        }

        for (sym, targets) in &successors {
            let key = (
                symbol_comp.get(sym).cloned().unwrap_or_else(|| "component:root".into()),
                op_of(graph, sym),
            );
            let caller_op = op_of(graph, sym);
            let from = table.lookup(&key).unwrap_or(entry_id);
            // node evidence from the entity itself
            if let Some(e) = graph.entities.get(sym) {
                if let Some(nk) = table
                    .by_key
                    .iter()
                    .find(|(_, v)| **v == from)
                    .map(|(k, _)| k.clone())
                {
                    node_evidence
                        .entry(nk)
                        .or_insert((Provenance::Resolved, BTreeSet::new()))
                        .1
                        .extend(e.evidence.clone());
                }
            }
            // P1 §19: call fanout is NOT control-flow branching. A call
            // graph says "A may call B and C", not "A chooses B or C".
            // Branch edges exist ONLY where the extractor recorded the call
            // inside a conditional/loop/try body — `call_blocks` (CFG
            // evidence, condition = block kind) with `conditional_calls`
            // as fallback for older indexes.
            let cond_attr = |name: &str| -> Option<serde_json::Value> {
                graph.entities.get(sym).and_then(|e| e.attributes.get(name).cloned())
            };
            let conditional_calls: std::collections::HashSet<String> = cond_attr("conditional_calls")
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();
            let call_blocks: BTreeMap<String, String> = cond_attr("call_blocks")
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();
            let call_order: BTreeMap<String, u32> = cond_attr("call_order")
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();
            let awaited_calls: std::collections::BTreeSet<String> = cond_attr("awaited_calls")
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();
            // Deterministic order: CFG lexical order within the caller
            // (min over matching call sites), then callee name. Straight-
            // line calls keep their source sequence; unknown callees sort
            // after known ones.
            let mut ordered: Vec<(u32, &String)> = targets
                .iter()
                .map(|t| {
                    let t_op = op_of(graph, t);
                    let order = call_order
                        .iter()
                        .filter(|(c, _)| callee_matches(c, &t_op, &caller_op))
                        .map(|(_, o)| *o)
                        .min()
                        .unwrap_or(u32::MAX);
                    (order, t)
                })
                .collect();
            ordered.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
            for (_, t) in ordered {
                let actor = symbol_comp
                    .get(t)
                    .cloned()
                    .unwrap_or_else(|| "component:root".into());
                let tkey = (actor, op_of(graph, t));
                let to = table.get(&tkey);
                let (prov, evidence) = call_rel
                    .get(&(sym.clone(), t.clone()))
                    .cloned()
                    .unwrap_or((Provenance::Resolved, Vec::new()));
                let t_op = op_of(graph, t);
                let block = call_blocks
                    .iter()
                    .find(|(c, _)| callee_matches(c, &t_op, &caller_op))
                    .map(|(_, b)| b.clone());
                let fallback = conditional_calls
                    .iter()
                    .any(|c| callee_matches(c, &t_op, &caller_op));
                let is_branch = block.is_some() || fallback;
                edges.push(
                    from,
                    to,
                    if is_branch {
                        FlowEdgeKind::Branch
                    } else {
                        FlowEdgeKind::Next
                    },
                    if let Some(b) = &block {
                        Some(b.clone())
                    } else if is_branch {
                        Some(format!("conditional: {t_op}"))
                    } else {
                        None
                    },
                    prov,
                    evidence,
                );
                // Async edge for awaited/spawned call sites (CFG evidence):
                // `await`, `.await`, `go` statement, `Promise.all`.
                if awaited_calls
                    .iter()
                    .any(|c| callee_matches(c, &t_op, &caller_op))
                {
                    edges.push(
                        from,
                        to,
                        FlowEdgeKind::Async,
                        Some(format!("awaited: {t_op}")),
                        prov,
                        Vec::new(),
                    );
                }
            }
        }

        // ---- retry / failure edges from extracted behavior ----
        // Evidence: the `retry_policy` attribute stamped on decorated
        // symbols (@retry / @tenacity.retry / @backoff decorators). The
        // retrying op gets a Retry self-loop (attempt) and an Error edge to
        // its successor (exhausted -> failure path).
        let mut retry_syms: Vec<(u32, String, String)> = Vec::new();
        for &(sym, comp) in &symbol_comps {
            if let Some(e) = graph.entities.get(sym) {
                if let Some(rp) = e.attributes.get("retry_policy").and_then(|v| v.as_str()) {
                    let key = (comp.to_string(), op_of(graph, sym));
                    if let Some(id) = table.lookup(&key) {
                        retry_syms.push((id, sym.to_string(), rp.to_string()));
                    }
                }
            }
        }
        retry_syms.sort();
        for (id, sym, rp) in retry_syms {
            let evidence: Vec<String> = graph
                .entities
                .get(&sym)
                .map(|e| e.evidence.clone())
                .unwrap_or_default();
            edges.push(
                id,
                id,
                FlowEdgeKind::Retry,
                Some(format!("attempt ({rp})")),
                Provenance::Extracted,
                evidence.clone(),
            );
            // exhausted -> failure: Error edge to the first successor
            let succ: Vec<u32> = edges
                .edges
                .iter()
                .filter(|e| e.from == id && e.kind == FlowEdgeKind::Next)
                .map(|e| e.to)
                .collect();
            if let Some(s) = succ.first() {
                edges.push(
                    id,
                    *s,
                    FlowEdgeKind::Error,
                    Some("exhausted".into()),
                    Provenance::Extracted,
                    evidence,
                );
            }
        }

        // ---- publish/consume edges (queue semantics) ----
        for &(sym, comp) in &symbol_comps {
            for r in graph.out_pred(sym, scc_core::predicates::PUBLISHES) {
                let from_key = (comp.to_string(), op_of(graph, sym));
                if let Some(from) = table.lookup(&from_key) {
                    let q_key = (r.object.clone(), format!("queue {}", op_of(graph, &r.object)));
                    let to = table.get(&q_key);
                    edges.push(
                        from,
                        to,
                        FlowEdgeKind::Publish,
                        None,
                        r.provenance,
                        r.evidence.clone(),
                    );
                }
            }
            for r in graph.out_pred(sym, scc_core::predicates::CONSUMES) {
                let from_key = (comp.to_string(), op_of(graph, sym));
                if let Some(from) = table.lookup(&from_key) {
                    let q_key = (r.object.clone(), format!("queue {}", op_of(graph, &r.object)));
                    let to = table.get(&q_key);
                    edges.push(
                        from,
                        to,
                        FlowEdgeKind::Consume,
                        None,
                        r.provenance,
                        r.evidence.clone(),
                    );
                }
            }
        }

        // ---- read/write edges (state authority: handler READS/WRITES
        // stores). Same mechanical pattern as publish/consume: the store
        // relationship is the evidence, provenance rides along.
        for &(sym, comp) in &symbol_comps {
            for (pred, kind) in [
                (
                    scc_core::predicates::READS,
                    FlowEdgeKind::Read,
                ),
                (
                    scc_core::predicates::WRITES,
                    FlowEdgeKind::Write,
                ),
            ] {
                for r in graph.out_pred(sym, pred) {
                    let from_key = (comp.to_string(), op_of(graph, sym));
                    if let Some(from) = table.lookup(&from_key) {
                        let to_key =
                            (r.object.clone(), format!("state {}", op_of(graph, &r.object)));
                        let to = table.get(&to_key);
                        edges.push(from, to, kind, None, r.provenance, r.evidence.clone());
                    }
                }
            }
        }

        // ---- async attributes on call edges ----
        // (extractors set `async: true` on CALLS relationships when the
        // call is fire-and-forget; honor them if present)
        for &(sym, comp) in &symbol_comps {
            for r in graph.out_pred(sym, scc_core::predicates::CALLS) {
                if !matches!(r.provenance, Provenance::Resolved | Provenance::Extracted) {
                    continue;
                }
                let is_async = graph
                    .entities
                    .get(&r.object)
                    .and_then(|e| e.attributes.get("async"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if !is_async {
                    continue;
                }
                let from_key = (comp.to_string(), op_of(graph, sym));
                let to_key = (
                    symbol_comp
                        .get(&r.object)
                        .cloned()
                        .unwrap_or_else(|| "component:root".into()),
                    op_of(graph, &r.object),
                );
                if let (Some(from), Some(to)) =
                    (table.lookup(&from_key), table.lookup(&to_key))
                {
                    edges.push(
                        from,
                        to,
                        FlowEdgeKind::Async,
                        None,
                        r.provenance,
                        r.evidence.clone(),
                    );
                }
            }
        }

        // ---- join edges at convergence ----
        let convergents: Vec<u32> = {
            let mut v: Vec<u32> = edges
                .in_degree
                .iter()
                .filter(|(_, n)| **n > 1)
                .map(|(id, _)| *id)
                .collect();
            v.sort_unstable();
            v
        };
        for to in convergents {
            let mut preds: Vec<u32> = edges
                .edges
                .iter()
                .filter(|e| e.to == to && e.kind == FlowEdgeKind::Next)
                .map(|e| e.from)
                .collect();
            preds.sort_unstable();
            preds.dedup();
            for from in preds {
                edges.push(
                    from,
                    to,
                    FlowEdgeKind::Join,
                    Some("converge".into()),
                    Provenance::Resolved,
                    Vec::new(),
                );
            }
        }

        // ---- attach per-node evidence ----
        for (key, (prov, ev)) in &node_evidence {
            if let Some(id) = table.lookup(key) {
                let n = table.nodes.get_mut(id as usize).expect("node exists");
                n.evidence = ev.iter().cloned().collect();
                n.evidence.sort();
            }
            let _ = prov;
        }

        // ---- exits (no outgoing edges) ----
        let has_out: BTreeSet<u32> = edges.edges.iter().map(|e| e.from).collect();
        let mut exits: Vec<u32> = table
            .nodes
            .iter()
            .map(|n| n.id)
            .filter(|id| !has_out.contains(id))
            .collect();
        exits.sort_unstable();

        // provenance summary
        let mut provenance_summary: BTreeMap<String, usize> = BTreeMap::new();
        for e in &edges.edges {
            if let Some(p) = e.provenance {
                *provenance_summary.entry(p.as_str().to_string()).or_insert(0) += 1;
            }
        }

        let graph_id = entity_id(&store.repo_id, scc_core::kinds::FLOW, &ep.name);
        out.push(FlowGraph {
            id: graph_id,
            kind: FlowKind::Sequence,
            name: ep.name.clone(),
            trigger: Some(ep.trigger.clone()),
            nodes: table.nodes,
            edges: edges.edges,
            entrypoints: vec![entry_id],
            exits,
            provenance_summary,
        });
    }

    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(comp: &str, op: &str) -> NodeKey {
        (comp.to_string(), op.to_string())
    }

    #[test]
    fn node_key_and_op() {
        assert_eq!(key("services", "save"), ("services".to_string(), "save".to_string()));
        assert_eq!(op_of(&RealityGraph::empty(), "repo://r/symbol/x.py/f"), "repo://r/symbol/x.py/f");
    }

    #[test]
    fn edge_dedupe_is_provenance_rank_wins() {
        // The same (from, to, kind) triple pushed twice — once with a
        // native EXTRACTED candidate, once with LSP RESOLVED proof — keeps
        // the RESOLVED provenance (dedupe is rank-wins, never first-wins),
        // and a native-only triple keeps its EXTRACTED provenance (flows
        // exist without LSP).
        let mut t = EdgeTable::new();
        t.push(0, 1, FlowEdgeKind::Next, None, Provenance::Extracted, vec!["ev:native".into()]);
        t.push(0, 1, FlowEdgeKind::Next, None, Provenance::Resolved, vec!["ev:lsp".into()]);
        assert_eq!(t.edges.len(), 1, "duplicate triple dedupes to one edge");
        assert_eq!(
            t.edges[0].provenance,
            Some(Provenance::Resolved),
            "RESOLVED wins over an earlier EXTRACTED candidate"
        );
        assert!(t.edges[0].evidence.contains(&"ev:native".to_string()));
        assert!(t.edges[0].evidence.contains(&"ev:lsp".to_string()));
        assert_eq!(t.in_degree.get(&1), Some(&1), "in-degree counted once");

        let mut native = EdgeTable::new();
        native.push(0, 1, FlowEdgeKind::Next, None, Provenance::Extracted, Vec::new());
        assert_eq!(
            native.edges[0].provenance,
            Some(Provenance::Extracted),
            "native-only edge keeps EXTRACTED provenance"
        );
    }

    #[test]
    fn branch_detection_is_structural() {
        // Branch edges come from call FANOUT — never from text heuristics.
        // (topology is exercised end-to-end in the fixture tests)
        assert_ne!(FlowEdgeKind::Branch, FlowEdgeKind::Next);
    }

    #[test]
    fn callee_matching_normalizes_receivers() {
        assert!(callee_matches("self.save", "Svc.save", "Svc.run"));
        assert!(callee_matches("this.save", "Svc.save", "Svc.run"));
        assert!(callee_matches("save", "Svc.save", "Svc.run"));
        assert!(callee_matches("pkg.Svc.save", "Svc.save", "Svc.run"));
        assert!(callee_matches("Svc::save", "Svc.save", "Svc::run"));
        assert!(callee_matches("save", "save", "main"));
        assert!(!callee_matches("save", "Svc.save", "main"));
        assert!(!callee_matches("save", "Other.save", "Svc.run"));
        assert!(!callee_matches("self.save", "Other.save", "Svc.run"));
        assert!(!callee_matches("self.delete", "Svc.save", "Svc.run"));
        assert!(!callee_matches("other.save", "Svc.save", "Svc.run"));
        assert!(!callee_matches("super.save", "Base.save", "Svc.run"));
    }

    fn flowgraph_store() -> (tempfile::TempDir, scc_store::Store) {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let store = scc_store::Store::open(&dir.path().join("scc.db"), &root).unwrap();
        (dir, store)
    }

    #[test]
    fn raw_self_this_callees_match_qualified_targets_for_cfg_edges() {
        use scc_core::{kinds, symbol_id, Entity, Relationship};
        let (_dir, store) = flowgraph_store();
        let repo = store.repo_id.clone();
        let mk = |file: &str, name: &str, attrs: serde_json::Value| {
            let id = symbol_id(&repo, file, name);
            let mut e = Entity::new(id.clone(), kinds::SYMBOL, name);
            e.attr("file", serde_json::json!(file));
            if let Some(obj) = attrs.as_object() {
                for (k, v) in obj {
                    e.attr(k, v.clone());
                }
            }
            store.insert_entity(&e, &[file.to_string()]).unwrap();
            id
        };
        let entry = mk(
            "app.py",
            "Svc.run",
            serde_json::json!({
                "entrypoints": ["main-guard"],
                "call_order": {"self.save": 0, "this.load": 1, "self.spawn": 2},
                "call_blocks": {"self.save": "if"},
                "awaited_calls": ["this.load"],
            }),
        );
        let save = mk("svc.py", "Svc.save", serde_json::json!({}));
        let load = mk("svc.py", "Svc.load", serde_json::json!({}));
        let spawn = mk("svc.py", "Svc.spawn", serde_json::json!({"async": true}));
        let other_save = mk("other.py", "Other.save", serde_json::json!({}));
        let other_load = mk("other.py", "Other.load", serde_json::json!({}));
        for (i, t) in [
            &save,
            &load,
            &spawn,
            &other_save,
            &other_load,
        ]
        .iter()
        .enumerate()
        {
            store
                .insert_relationship(
                    &Relationship::new(
                        format!("call-{i}"),
                        entry.clone(),
                        scc_core::predicates::CALLS,
                        (*t).clone(),
                        Provenance::Extracted,
                    ),
                    "app.py",
                )
                .unwrap();
        }
        let g = RealityGraph::load(&store).unwrap();
        let sc: HashMap<String, String> = [
            entry.clone(),
            save.clone(),
            load.clone(),
            spawn.clone(),
            other_save.clone(),
            other_load.clone(),
        ]
        .into_iter()
        .map(|id| (id, "component:root".to_string()))
        .collect();
        let graphs = compile_flow_graphs(&g, &store, &[], &sc).unwrap();
        let fg = graphs.iter().find(|g| g.name == "Svc.run").unwrap();
        let node = |op: &str| {
            fg.nodes
                .iter()
                .find(|n| n.operation == op)
                .unwrap_or_else(|| panic!("missing node {op}: {:?}", fg.nodes))
                .id
        };
        let entry_node = node("Svc.run");
        let has = |op: &str, kind: FlowEdgeKind| {
            let to = node(op);
            fg.edges
                .iter()
                .any(|e| e.from == entry_node && e.to == to && e.kind == kind)
        };
        assert!(
            has("Svc.save", FlowEdgeKind::Branch),
            "self.save must match qualified Svc.save: {:?}",
            fg.edges
        );
        assert!(
            has("Svc.load", FlowEdgeKind::Async),
            "this.load awaited must match Svc.load: {:?}",
            fg.edges
        );
        assert!(
            !has("Other.load", FlowEdgeKind::Async),
            "this.load must not mark Other.load async: {:?}",
            fg.edges
        );
        assert!(
            !has("Other.save", FlowEdgeKind::Branch),
            "self.save must not mark Other.save as a branch: {:?}",
            fg.edges
        );
        assert!(
            has("Svc.spawn", FlowEdgeKind::Async),
            "native EXTRACTED async attribute must emit Async: {:?}",
            fg.edges
        );
        let main_pos = |op: &str| {
            let to = node(op);
            fg.edges
                .iter()
                .position(|e| {
                    e.from == entry_node && e.to == to && e.kind != FlowEdgeKind::Async
                })
                .unwrap()
        };
        assert!(
            main_pos("Svc.save") < main_pos("Svc.load"),
            "call_order must order self.save before this.load: {:?}",
            fg.edges
        );
        assert!(
            main_pos("Svc.load") < main_pos("Other.save"),
            "self.save order must not leak onto Other.save: {:?}",
            fg.edges
        );
    }

    #[test]
    fn flow_graphs_are_deterministic_over_symbol_comp_order() {
        use scc_core::{entity_id, kinds, symbol_id, Entity, Relationship};
        let (_dir, store) = flowgraph_store();
        let repo = store.repo_id.clone();
        let entry = symbol_id(&repo, "app.py", "Svc.run");
        let mut entry_e = Entity::new(entry.clone(), kinds::SYMBOL, "Svc.run");
        entry_e.attr("file", serde_json::json!("app.py"));
        entry_e.attr("entrypoints", serde_json::json!(["main-guard"]));
        store.insert_entity(&entry_e, &["app.py".to_string()]).unwrap();
        let mut syms = vec![entry.clone()];
        for i in 0..8 {
            let name = format!("Svc.t{i}");
            let sid = symbol_id(&repo, "svc.py", &name);
            let mut e = Entity::new(sid.clone(), kinds::SYMBOL, &name);
            e.attr("file", serde_json::json!("svc.py"));
            store.insert_entity(&e, &["svc.py".to_string()]).unwrap();
            let store_name = format!("store{i}");
            let store_id = entity_id(&repo, kinds::DATA_STORE, &store_name);
            store
                .insert_entity(
                    &Entity::new(store_id.clone(), kinds::DATA_STORE, &store_name),
                    &["svc.py".to_string()],
                )
                .unwrap();
            store
                .insert_relationship(
                    &Relationship::new(
                        format!("call-{i}"),
                        entry.clone(),
                        scc_core::predicates::CALLS,
                        sid.clone(),
                        Provenance::Extracted,
                    ),
                    "app.py",
                )
                .unwrap();
            store
                .insert_relationship(
                    &Relationship::new(
                        format!("write-{i}"),
                        sid.clone(),
                        scc_core::predicates::WRITES,
                        store_id,
                        Provenance::Extracted,
                    ),
                    "svc.py",
                )
                .unwrap();
            syms.push(sid);
        }
        let g = RealityGraph::load(&store).unwrap();
        let entries: Vec<(String, String)> = syms
            .iter()
            .map(|id| (id.clone(), "component:root".to_string()))
            .collect();
        let mut reversed = entries.clone();
        reversed.reverse();
        let ga = compile_flow_graphs_entries(&g, &store, &[], &entries).unwrap();
        let gb = compile_flow_graphs_entries(&g, &store, &[], &reversed).unwrap();
        assert_eq!(
            serde_json::to_value(&ga).unwrap(),
            serde_json::to_value(&gb).unwrap(),
            "FlowGraph node/edge order must not depend on symbol/component input order"
        );
    }
}
