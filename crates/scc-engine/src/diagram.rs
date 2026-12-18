//! Architecture diagram model + deterministic Mermaid/SVG rendering.
//!
//! Pure Store -> model -> text. Lives in the engine so every transport
//! (CLI, RPC, HTTP, SDKs, FFI) renders the same diagram from the same code;
//! the CLI only parses args and prints. Map/snap/viewer HTML pages stay
//! CLI-local (terminal/HTTP-viewer UX, not model behavior).
//!
//! Default output is the component graph: L1 nodes plus capped, call-count
//! weighted architectural edges. Per-symbol flow subgraphs are opt-in
//! (`include_flows`) because they dominate the picture on real repos.

use scc_core::{kinds, predicates};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// L1 architecture nodes plus capped edges, sorted for byte-determinism.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
// trace:v1 id=impl.crates-scc-cli-src-viewer.diagram-model work=WORK-SCC-VIEWER satisfies=SPEC-SCC-VIEWER
pub struct DiagramModel {
    pub nodes: Vec<DiagramNode>,
    pub edges: Vec<DiagramEdge>,
    /// Flow name plus participant labels in step order. Empty unless flows
    /// were requested (`scc diagram --flows` / `export.diagram {"flows":true}`).
    pub flows: Vec<(String, Vec<String>)>,
}

/// One architecture-layer entity in the diagram.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
// trace:v1 id=impl.crates-scc-cli-src-viewer.diagram-node work=WORK-SCC-VIEWER satisfies=SPEC-SCC-VIEWER
pub struct DiagramNode {
    pub id: String,
    pub label: String,
    pub kind: String,
}

/// One architectural relationship between diagram nodes. `weight` is the
/// `depends_on` call count when the store has one (component claims carry
/// it), otherwise 1 per stored relationship.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
// trace:v1 id=impl.crates-scc-cli-src-viewer.diagram-edge work=WORK-SCC-VIEWER satisfies=SPEC-SCC-VIEWER
pub struct DiagramEdge {
    pub from: String,
    pub to: String,
    pub label: String,
    #[serde(default = "unit_weight")]
    pub weight: u32,
}

// trace:exempt reason=internal-detail
fn unit_weight() -> u32 {
    1
}

// Readability caps (spec: naive grid degrades past ~100 L1 nodes).
pub const MAX_DIAGRAM_NODES: usize = 100;
// Max edges kept per source node (same limit group as above).
pub const MAX_EDGES_PER_NODE: usize = 6;

/// Architectural predicates that mean "this component talks to that one".
/// CONTAINS is hierarchy (service -> member component), not a dependency, so
/// it stays out of the diagram: a single container would otherwise consume
/// its whole per-source edge cap and dominate the picture.
// trace:exempt reason=internal-detail
const ARCHITECTURAL: &[&str] = &[
    predicates::DEPENDS_ON,
    predicates::CALLS,
    predicates::HANDLES,
    predicates::ROUTES_TO,
    predicates::PUBLISHES,
    predicates::CONSUMES,
    predicates::READS,
    predicates::WRITES,
    predicates::CROSSES_BOUNDARY,
];

/// Build the diagram model from the live store. Same L1 filter as
/// `export_ccg`; edges are collapsed per (from, to, predicate) and weighted
/// by the component `depends_on` call count, then capped per source after
/// sorting strongest-first so output is deterministic. Flows are only
/// collected when `include_flows` is set.
// trace:v1 id=impl.crates-scc-cli-src-viewer.build-diagram-model work=WORK-SCC-VIEWER satisfies=SPEC-SCC-VIEWER
pub fn build_diagram_model(
    store: &scc_store::Store,
    include_flows: bool,
) -> crate::Result<DiagramModel> {
    let entities = store.all_entities()?;
    let mut nodes: Vec<DiagramNode> = entities
        .iter()
        .filter(|e| {
            matches!(
                e.kind.as_str(),
                kinds::COMPONENT
                    | kinds::SERVICE
                    | kinds::DATA_STORE
                    | kinds::DEPLOYMENT_UNIT
                    | kinds::EXTERNAL_API
            )
        })
        .map(|e| DiagramNode {
            id: e.id.clone(),
            label: e.name.clone(),
            kind: e.kind.clone(),
        })
        .collect();
    nodes.sort_by(|a, b| a.label.cmp(&b.label).then(a.id.cmp(&b.id)));
    nodes.truncate(MAX_DIAGRAM_NODES);
    let known: BTreeSet<&str> = nodes.iter().map(|n| n.id.as_str()).collect();
    let id_by_name: BTreeMap<&str, &str> = nodes
        .iter()
        .map(|n| (n.label.as_str(), n.id.as_str()))
        .collect();

    // Collapse to one edge per (from, to, predicate). Component-level
    // `depends_on` attributes carry the cross-component call count (the
    // mirrored DEPENDS_ON relationship does not), so read the weight there
    // and let stored relationships contribute their own unit weight.
    let mut merged: BTreeMap<(String, String, String), u32> = BTreeMap::new();
    for e in &entities {
        if !known.contains(e.id.as_str()) {
            continue;
        }
        let Some(deps) = e.attributes.get("depends_on").and_then(|v| v.as_array()) else {
            continue;
        };
        for d in deps {
            let Some(target) = d.get("target").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(&to) = id_by_name.get(target) else {
                continue;
            };
            if to == e.id {
                continue;
            }
            let n = d.get("call_count").and_then(|v| v.as_u64()).unwrap_or(1);
            let w = u32::try_from(n).unwrap_or(u32::MAX).max(1);
            let key = (
                e.id.clone(),
                to.to_string(),
                predicates::DEPENDS_ON.to_string(),
            );
            let slot = merged.entry(key).or_insert(0);
            *slot = (*slot).max(w);
        }
    }
    for r in store.all_relationships()? {
        if !ARCHITECTURAL.contains(&r.predicate.as_str())
            || !known.contains(r.subject.as_str())
            || !known.contains(r.object.as_str())
        {
            continue;
        }
        let key = (r.subject, r.object, r.predicate);
        let slot = merged.entry(key).or_insert(0);
        *slot = (*slot).max(1);
    }

    let mut edges: Vec<DiagramEdge> = merged
        .into_iter()
        .map(|((from, to, label), weight)| DiagramEdge {
            from,
            to,
            label,
            weight,
        })
        .collect();
    // Strongest edges per source win the cap; sorting is total, so the
    // survivors are deterministic.
    edges.sort_by(|a, b| {
        a.from
            .cmp(&b.from)
            .then_with(|| b.weight.cmp(&a.weight))
            .then_with(|| a.to.cmp(&b.to))
            .then_with(|| a.label.cmp(&b.label))
    });
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut out = Vec::new();
    for e in edges {
        let n = seen.entry(e.from.clone()).or_insert(0);
        if *n < MAX_EDGES_PER_NODE {
            *n += 1;
            out.push(e);
        }
    }

    let mut flows: Vec<(String, Vec<String>)> = if include_flows {
        store
            .flows()?
            .into_iter()
            .map(|f| {
                let mut steps = f.steps;
                steps.sort_by_key(|s| s.order);
                let parts: Vec<String> = steps
                    .into_iter()
                    .map(|s| format!("{}:{}", s.actor, s.operation))
                    .collect();
                (f.name, parts)
            })
            .collect()
    } else {
        Vec::new()
    };
    flows.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(DiagramModel {
        nodes,
        edges: out,
        flows,
    })
}

/// Sanitize an entity id into a Mermaid-safe node id.
// trace:v1 id=impl.crates-scc-cli-src-viewer.mermaid-id work=WORK-SCC-VIEWER satisfies=SPEC-SCC-VIEWER
fn mermaid_id(id: &str) -> String {
    let mut out = String::with_capacity(id.len());
    for c in id.chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            out.push(c);
        } else {
            out.push('_');
        }
    }
    if out.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        out.insert(0, 'n');
    }
    out
}

/// Mermaid flowchart: gitdiagram-shaped output, SCC-derived content. Edge
/// labels carry the call count when it exceeds one.
// trace:v1 id=impl.crates-scc-cli-src-viewer.render-mermaid work=WORK-SCC-VIEWER satisfies=SPEC-SCC-VIEWER
pub fn render_mermaid(model: &DiagramModel) -> String {
    let mut s = String::from("flowchart LR\n");
    for n in &model.nodes {
        let label = n.label.replace('"', "");
        s.push_str(&format!(
            "    {}[\"{} ({})\"]\n",
            mermaid_id(&n.id),
            label,
            n.kind
        ));
    }
    for e in &model.edges {
        let label = if e.weight > 1 {
            format!("{} x{}", e.label, e.weight)
        } else {
            e.label.clone()
        };
        s.push_str(&format!(
            "    {} -->|{}| {}\n",
            mermaid_id(&e.from),
            label,
            mermaid_id(&e.to)
        ));
    }
    for (i, (name, parts)) in model.flows.iter().enumerate() {
        let fname = name.replace('"', "");
        s.push_str(&format!("    subgraph flow{i}[\"flow: {fname}\"]\n"));
        s.push_str("        direction TB\n");
        for (j, p) in parts.iter().enumerate() {
            let p = p.replace('"', "");
            s.push_str(&format!("        f{i}s{j}[\"{p}\"]\n"));
        }
        s.push_str("    end\n");
    }
    s
}

/// Assign each node a layer: longest path from the graph's sources, with
/// distinct edges only. Nodes caught in a cycle keep layer 0 so rendering
/// terminates (a back edge is drawn rather than dropped).
// trace:exempt reason=internal-detail
fn node_layers(model: &DiagramModel) -> Vec<usize> {
    let idx: BTreeMap<&str, usize> = model
        .nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.id.as_str(), i))
        .collect();
    let mut succ: Vec<Vec<usize>> = vec![Vec::new(); model.nodes.len()];
    let mut indeg = vec![0usize; model.nodes.len()];
    let mut pairs: BTreeSet<(usize, usize)> = BTreeSet::new();
    for e in &model.edges {
        if let (Some(&a), Some(&b)) = (idx.get(e.from.as_str()), idx.get(e.to.as_str())) {
            if a != b && pairs.insert((a, b)) {
                succ[a].push(b);
                indeg[b] += 1;
            }
        }
    }
    let mut layer = vec![0usize; model.nodes.len()];
    let mut ready: VecDeque<usize> = (0..model.nodes.len()).filter(|&i| indeg[i] == 0).collect();
    while let Some(i) = ready.pop_front() {
        for &j in &succ[i] {
            layer[j] = layer[j].max(layer[i] + 1);
            indeg[j] -= 1;
            if indeg[j] == 0 {
                ready.push_back(j);
            }
        }
    }
    layer
}

/// Column/row placement for the SVG: one column block per dependency layer,
/// wrapped at `MAX_ROWS` so isolated nodes stay in a compact grid instead of
/// one tall strip. Deterministic (node order is already sorted).
// trace:exempt reason=internal-detail
fn svg_layout(model: &DiagramModel) -> (Vec<(usize, usize)>, usize, usize) {
    const MAX_ROWS: usize = 8;
    let layers = node_layers(model);
    let mut by_layer: Vec<Vec<usize>> = Vec::new();
    for (i, &l) in layers.iter().enumerate() {
        if by_layer.len() <= l {
            by_layer.resize(l + 1, Vec::new());
        }
        by_layer[l].push(i);
    }
    let mut pos = vec![(0usize, 0usize); model.nodes.len()];
    let mut col_base = 0usize;
    let mut rows = 1usize;
    for group in &by_layer {
        let block_cols = group.len().div_ceil(MAX_ROWS).max(1);
        for (k, &i) in group.iter().enumerate() {
            pos[i] = (col_base + k / MAX_ROWS, k % MAX_ROWS);
            rows = rows.max(k % MAX_ROWS + 1);
        }
        col_base += block_cols;
    }
    (pos, col_base.max(1), rows)
}

/// Dependency-free SVG: layered left-to-right layout, boxes with arrowed
/// edges and call-count labels where the weight is meaningful, no JS.
// trace:v1 id=impl.crates-scc-cli-src-viewer.render-svg work=WORK-SCC-VIEWER satisfies=SPEC-SCC-VIEWER
pub fn render_svg(model: &DiagramModel) -> String {
    const BOX_W: usize = 260;
    const BOX_H: usize = 60;
    const GAP_X: usize = 70;
    const GAP_Y: usize = 44;
    const PAD: usize = 40;
    let (pos, cols, rows) = svg_layout(model);
    let w = PAD * 2 + cols * BOX_W + (cols - 1) * GAP_X;
    let graph_h = rows * BOX_H + (rows - 1) * GAP_Y;
    let flow_h = if model.flows.is_empty() {
        0
    } else {
        model.flows.len() * 56 + 20
    };
    let h = PAD * 2 + graph_h + flow_h;
    let xy = |i: usize| {
        (
            PAD + pos[i].0 * (BOX_W + GAP_X),
            PAD + pos[i].1 * (BOX_H + GAP_Y),
        )
    };
    let idx: BTreeMap<&str, usize> = model
        .nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.id.as_str(), i))
        .collect();
    let mut s = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{w}\" height=\"{h}\" font-family=\"sans-serif\">\n"
    );
    s.push_str("  <defs><marker id=\"scc-arrow\" viewBox=\"0 0 10 10\" refX=\"9\" refY=\"5\" markerWidth=\"7\" markerHeight=\"7\" orient=\"auto\"><path d=\"M0,0 L10,5 L0,10 z\" fill=\"#8b949e\"/></marker></defs>\n");
    for e in &model.edges {
        if let (Some(&a), Some(&b)) = (idx.get(e.from.as_str()), idx.get(e.to.as_str())) {
            let (x1, y1) = xy(a);
            let (x2, y2) = xy(b);
            let label = if e.weight > 1 {
                format!("{} x{}", e.label, e.weight)
            } else {
                e.label.clone()
            };
            s.push_str(&format!(
                "  <line x1=\"{}\" y1=\"{}\" x2=\"{}\" y2=\"{}\" stroke=\"#8b949e\" stroke-width=\"1.5\" marker-end=\"url(#scc-arrow)\"><title>{}</title></line>\n",
                x1 + BOX_W,
                y1 + BOX_H / 2,
                x2,
                y2 + BOX_H / 2,
                esc(&label)
            ));
            if e.weight > 1 {
                s.push_str(&format!(
                    "  <text x=\"{}\" y=\"{}\" fill=\"#8b949e\" font-size=\"10\" text-anchor=\"middle\">{}</text>\n",
                    (x1 + BOX_W + x2) / 2,
                    (y1 + y2) / 2 + BOX_H / 2 - 6,
                    esc(&label)
                ));
            }
        }
    }
    for (i, n) in model.nodes.iter().enumerate() {
        let (x, y) = xy(i);
        s.push_str(&format!(
            "  <rect x=\"{x}\" y=\"{y}\" width=\"{BOX_W}\" height=\"{BOX_H}\" rx=\"8\" fill=\"#131a24\" stroke=\"#2a3442\"/>\n"
        ));
        s.push_str(&format!(
            "  <text x=\"{}\" y=\"{}\" fill=\"#f0f3f6\" font-size=\"15\">{}</text>\n",
            x + 12,
            y + 25,
            esc(&truncate_label(&n.label, 30))
        ));
        s.push_str(&format!(
            "  <text x=\"{}\" y=\"{}\" fill=\"#8b949e\" font-size=\"12\">{}</text>\n",
            x + 12,
            y + 45,
            esc(&n.kind)
        ));
    }
    let mut fy = PAD + graph_h + 28;
    for (name, parts) in &model.flows {
        s.push_str(&format!(
            "  <text x=\"{PAD}\" y=\"{fy}\" fill=\"#DEA584\" font-size=\"14\">flow: {}</text>\n",
            esc(&truncate_label(name, 60))
        ));
        fy += 20;
        let chain = parts
            .iter()
            .take(8)
            .map(|p| truncate_label(p, 30))
            .collect::<Vec<_>>()
            .join(" -> ");
        let more = if parts.len() > 8 {
            format!(" (+{} more)", parts.len() - 8)
        } else {
            String::new()
        };
        s.push_str(&format!(
            "  <text x=\"{PAD}\" y=\"{fy}\" fill=\"#8b949e\" font-size=\"12\">{}{}</text>\n",
            esc(&chain),
            esc(&more)
        ));
        fy += 36;
    }
    s.push_str("</svg>\n");
    s
}

// trace:v1 id=impl.crates-scc-cli-src-viewer.html-esc work=WORK-SCC-VIEWER satisfies=SPEC-SCC-VIEWER
fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

// trace:v1 id=impl.crates-scc-cli-src-viewer.truncate-label work=WORK-SCC-VIEWER satisfies=SPEC-SCC-VIEWER
pub fn truncate_label(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let cut = s.floor_char_boundary(max.saturating_sub(3));
    format!("{}...", &s[..cut])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    // trace:exempt reason=unit-test
    fn mermaid_ids_are_safe_and_deterministic() {
        assert_eq!(mermaid_id("repo://a/b c"), "repo___a_b_c");
        assert_eq!(mermaid_id("repo://a/b c"), mermaid_id("repo://a/b c"));
        assert!(
            render_mermaid(&DiagramModel {
                nodes: vec![],
                edges: vec![],
                flows: vec![]
            })
            .starts_with("flowchart LR")
        );
    }

    #[test]
    // trace:exempt reason=unit-test
    fn mermaid_labels_edges_with_call_count() {
        let model = DiagramModel {
            nodes: vec![
                DiagramNode {
                    id: "a".into(),
                    label: "web".into(),
                    kind: "component".into(),
                },
                DiagramNode {
                    id: "b".into(),
                    label: "api".into(),
                    kind: "component".into(),
                },
            ],
            edges: vec![DiagramEdge {
                from: "a".into(),
                to: "b".into(),
                label: "depends_on".into(),
                weight: 12,
            }],
            flows: vec![],
        };
        let m = render_mermaid(&model);
        assert!(m.contains("-->|depends_on x12|"), "{m}");
        assert!(!m.contains("subgraph"), "{m}");
    }

    #[test]
    // trace:exempt reason=unit-test
    fn svg_lays_layers_left_to_right_with_arrows() {
        let model = DiagramModel {
            nodes: vec![
                DiagramNode {
                    id: "a".into(),
                    label: "web".into(),
                    kind: "component".into(),
                },
                DiagramNode {
                    id: "b".into(),
                    label: "api".into(),
                    kind: "component".into(),
                },
            ],
            edges: vec![DiagramEdge {
                from: "a".into(),
                to: "b".into(),
                label: "depends_on".into(),
                weight: 3,
            }],
            flows: vec![],
        };
        let svg = render_svg(&model);
        assert!(svg.contains("marker-end=\"url(#scc-arrow)\""), "{svg}");
        // Source at column 0, target at column 1: x grows by box+gap.
        let xs: Vec<usize> = svg
            .match_indices("<rect x=\"")
            .map(|(i, _)| {
                svg[i + 9..].split('"').next().unwrap().parse().unwrap()
            })
            .collect();
        assert_eq!(xs.len(), 2, "{svg}");
        assert!(xs[1] > xs[0], "{svg}");
        assert!(svg.contains("depends_on x3"), "{svg}");
    }
}