//! Semantic hierarchical clustering (generalization wave).
//!
//! Files belong to architecture because of BEHAVIOR, not directories. The
//! clustering graph is built over **regions** — the finest evidence-backed
//! file groups. Authoritative boundaries (declared / package / deployment /
//! cli dirs) are EVIDENCE AND CONSTRAINTS, not indivisible atoms: the
//! region hierarchy starts one level below them — sub-directories holding
//! files become regions, and a flat boundary dir's direct files split per
//! file (one region per module, so a flat library package like click can
//! split into core/parser/termui-style components). Code-region top dirs
//! split the same way (sub-dirs + one dir region for direct files), and
//! the synthetic `root` stays atomic. Weighted edges from graph evidence
//! drive a greedy agglomerative merge:
//!
//! | signal | weight |
//! |---|---|
//! | semantic calls | +2 |
//! | shared state authority | +4 |
//! | public surface cohesion (exports under one interface / extension point) | +4 |
//! | flow participation | +3 |
//! | event ownership (shared topic) | +3 |
//! | invocation-surface cohesion (same framework family) | +2 |
//! | type hierarchy (shared base) | +2 |
//! | co-change | +1 (capped at 5) |
//! | deployment containment | +5 (constraint, not decoration) |
//! | package containment (same package's subregions) | +5 (deployment-style cohesion, NOT a hard atom) |
//! | archetype prior (CLI/Framework/Service/Compiler) | +2 |
//!
//! The merge may SPLIT a top-level directory or a package into several
//! components (its sub-regions land in different clusters when intra-dir
//! cohesion is low) and may MERGE regions across directories when behavior
//! says so — the longest-prefix path assignment is replaced by the
//! clustering result. Path/package/deployment remain as constraints and
//! priors: package membership is a +5 cohesion signal between a package's
//! subregions (a pair still needs further evidence to reach
//! `MERGE_THRESHOLD`), and merging ACROSS deployment units requires weight
//! > [`SERVICE_THRESHOLD`].
//!
//! Layers: region → component (greedy merge ≥ `MERGE_THRESHOLD` with
//! cohesion-aware acceptance) → service (pass-2 sum-linkage ≥
//! `SERVICE_THRESHOLD`). The merge is not pure max-linkage: the strongest
//! pairwise edge selects the candidate, but the union is accepted only when
//! the average linkage across ALL cross pairs is at least
//! [`COHESION_FRACTION`] of the max edge (or the edge is absolute-strong,
//! ≥ [`SERVICE_THRESHOLD`]) — a lone strong edge can no longer drag two
//! clusters together (single-link chaining). Determinism is the contract:
//! every iteration is over sorted collections and ties break on the
//! smallest index pair.

use crate::{RealityGraph, Result};
use scc_core::{kinds, predicates, Archetype};
use scc_store::Store;
use serde_json::json;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet, VecDeque};

use crate::components::{
    boundary_rank, component_for_path, BOUNDARY_CODE_REGION, BOUNDARY_PACKAGE, BOUNDARY_ROOT,
    ComponentCandidate, LAYER_CODE_REGION, LAYER_COMPONENT, LAYER_SERVICE, MERGE_THRESHOLD,
    SERVICE_THRESHOLD,
};

// ---- signal weights (the clustering graph edge list) ----
/// Semantic calls between regions (+2).
pub const W_CALL: i32 = 2;
/// Shared state authority: same store written or same config read (+4).
pub const W_STATE: i32 = 4;
/// Public surface cohesion: exports consumed by the same facade/interface,
/// or symbols registered into the same extension point (+4).
pub const W_PUBLIC_SURFACE: i32 = 4;
/// LibrarySdk archetype: public API cohesion weight doubles (+8).
pub const W_PUBLIC_SURFACE_LIBRARY: i32 = 8;
/// Flow participation: regions whose symbols share a flow walk (+3).
pub const W_FLOW: i32 = 3;
/// Event ownership: regions sharing a topic via PUBLISHES/SUBSCRIBES/
/// CONSUMES (+3).
pub const W_EVENT: i32 = 3;
/// Invocation-surface cohesion: regions whose symbols expose invocation
/// surfaces of the same framework family (queue consumers, schedulers,
/// plugin registrations; framework_callback+lifecycle count as one
/// family) (+2, capped per pair).
pub const W_SURFACE_FAMILY: i32 = 2;
/// Type hierarchy: regions implementing/inheriting the same base (+2).
pub const W_TYPE_HIERARCHY: i32 = 2;
/// Deployment boundary containment: same deployment unit (+5).
pub const W_DEPLOYMENT: i32 = 5;
/// Package containment: subregions of the same package cohere (+5 — the
/// same value as the deployment signal; package membership is a
/// deployment-style cohesion prior, not a hard atom).
pub const W_PACKAGE: i32 = 5;
/// Co-change cap: a change-heavy region pair never dominates the graph.
pub const COCHANGE_CAP: i32 = 5;

/// Cohesion-aware merge acceptance (single-link chaining guard): a
/// candidate pair — the strongest pairwise edge — merges only when the
/// average linkage over ALL cross pairs is at least this fraction of the
/// max edge, unless the edge is absolute-strong (≥ [`SERVICE_THRESHOLD`]).
pub const COHESION_FRACTION: f64 = 0.4;

/// Post-merge size cap: a cluster WITHOUT declared intent (no authoritative
/// boundary evidence) covering more than this many files is split by
/// top-level directory. Mega-clusters glue unrelated subsystems into one
/// component (django's 39-dir soup, uutils' 7-dir chain) — their impact
/// answers name everything and therefore nothing. The cap is generic (file
/// count, not repo names) and intent always wins: declared architecture is
/// never re-split. Receipt: django's intent-less mega-component held 39
/// dirs; vitest's 10-dir chain; uutils' 7-dir chain — all unactionable.
// trace:exempt reason=const-data
pub const MAX_UNDECLARED_FILES: usize = 64;

/// One clustered component: the merge result over a set of atomic regions.
#[derive(Debug, Clone)]
pub struct ClusterComponent {
    pub name: String,
    /// Union of the member regions' path prefixes (sorted, deduped).
    pub dirs: Vec<String>,
    /// Highest-authority boundary kind among the members.
    pub boundary_kind: String,
    /// `LAYER_*` constant: `code_region` for a single bare dir region,
    /// `component` for anything with evidence (authoritative boundary or a
    /// multi-region merge).
    pub layer: String,
    /// File entity ids owned by the cluster (sorted).
    pub files: Vec<String>,
    /// Member region indices (sorted).
    pub member_regions: Vec<usize>,
}

/// The structural output of the clusterer: what `compile_components` turns
/// into component entities. All maps are name/order aligned and sorted.
// trace:exempt reason=internal-detail
pub struct ClusteringResult {
    /// Clusters sorted by name (the order component entities are built in).
    pub clusters: Vec<ClusterComponent>,
    /// The pruned atomic regions (authoritative boundaries + code-region
    /// dirs/subdirs), aligned with each cluster's `member_regions` indices.
    pub regions: Vec<ComponentCandidate>,
    /// symbol id -> component NAME (the cluster the symbol's region merged
    /// into).
    pub symbol_component: HashMap<String, String>,
    /// component name -> file entity ids.
    pub files_in_component: BTreeMap<String, Vec<String>>,
    /// component name -> deployment unit name (tightest build context).
    pub parent_per_comp: BTreeMap<String, String>,
    /// Cross-component weight sums (aligned with `clusters`) for the
    /// pass-2 service merge.
    pub component_weights: SymmetricWeights,
    /// Cross-component deployment-unit constraint (aligned with
    /// `clusters`): true when both sides sit in DIFFERENT deployment
    /// units (such pairs merge only at weight > SERVICE_THRESHOLD).
    pub cross_unit: CrossUnits,
}

/// Symmetric integer edge weights stored sparsely until a dense upper
/// triangle is cheaper. Keeps the clusterer O(edges) for sparse graphs and
/// caps dense storage at half a matrix instead of several full `n x n`
/// matrices.
#[derive(Debug, Clone)]
// trace:exempt reason=internal-detail
pub struct SymmetricWeights {
    n: usize,
    max_weight: i32,
    storage: WeightStorage,
}

#[derive(Debug, Clone)]
// trace:exempt reason=internal-detail
enum WeightStorage {
    Sparse(HashMap<(usize, usize), i32>),
    Dense(Vec<i32>),
}

// trace:exempt reason=internal-detail
impl SymmetricWeights {
    // trace:exempt reason=internal-detail
    pub fn new(n: usize) -> Self {
        SymmetricWeights {
            n,
            max_weight: 0,
            storage: WeightStorage::Sparse(HashMap::new()),
        }
    }

    // trace:exempt reason=internal-detail
    pub fn n(&self) -> usize {
        self.n
    }

    // trace:exempt reason=internal-detail
    pub fn get(&self, i: usize, j: usize) -> i32 {
        if i == j || i >= self.n || j >= self.n {
            return 0;
        }
        let (i, j) = if i < j { (i, j) } else { (j, i) };
        match &self.storage {
            WeightStorage::Sparse(map) => map.get(&(i, j)).copied().unwrap_or(0),
            WeightStorage::Dense(data) => data[self.tri_index(i, j)],
        }
    }

    // trace:exempt reason=internal-detail
    fn tri_index(&self, i: usize, j: usize) -> usize {
        debug_assert!(i < j && j < self.n);
        i * (2 * self.n - i - 1) / 2 + (j - i - 1)
    }

    // trace:exempt reason=internal-detail
    fn add(&mut self, i: usize, j: usize, delta: i32) {
        if i == j || i >= self.n || j >= self.n || delta == 0 {
            return;
        }
        let (i, j) = if i < j { (i, j) } else { (j, i) };
        let new_value = match &mut self.storage {
            WeightStorage::Sparse(map) => {
                let entry = map.entry((i, j)).or_insert(0);
                *entry += delta;
                *entry
            }
            WeightStorage::Dense(data) => {
                let idx = i * (2 * self.n - i - 1) / 2 + (j - i - 1);
                data[idx] += delta;
                data[idx]
            }
        };
        if new_value > self.max_weight {
            self.max_weight = new_value;
        }
    }

    // trace:exempt reason=internal-detail
    fn max_weight(&self) -> i32 {
        self.max_weight
    }

    /// Materialize the dense upper triangle when a group is about to touch
    /// enough pairs that the sparse map would cost more than the triangle.
    // trace:exempt reason=internal-detail
    fn ensure_pairs_capacity(&mut self, additional_pairs: usize) {
        let tri = self.n.saturating_mul(self.n.saturating_sub(1)) / 2;
        let dense_threshold = (tri / 16).max(1024);
        let should_convert = match &self.storage {
            WeightStorage::Sparse(map) => {
                map.len().saturating_add(additional_pairs) > dense_threshold
            }
            WeightStorage::Dense(_) => false,
        };
        if !should_convert {
            return;
        }
        let old = std::mem::replace(
            &mut self.storage,
            WeightStorage::Sparse(HashMap::new()),
        );
        let WeightStorage::Sparse(map) = old else {
            return;
        };
        let mut data = vec![0i32; tri];
        for (&(i, j), &v) in map.iter() {
            data[i * (2 * self.n - i - 1) / 2 + (j - i - 1)] = v;
        }
        self.storage = WeightStorage::Dense(data);
    }

    // trace:exempt reason=internal-detail
    fn for_each_nonzero(&self, f: &mut dyn FnMut(usize, usize, i32)) {
        match &self.storage {
            WeightStorage::Sparse(map) => {
                for (&(i, j), &v) in map.iter() {
                    if v != 0 {
                        f(i, j, v);
                    }
                }
            }
            WeightStorage::Dense(data) => {
                let mut idx = 0;
                for i in 0..self.n {
                    for j in (i + 1)..self.n {
                        let v = data[idx];
                        idx += 1;
                        if v != 0 {
                            f(i, j, v);
                        }
                    }
                }
            }
        }
    }

    // trace:exempt reason=internal-detail
    fn edge_count_upper_bound(&self) -> usize {
        match &self.storage {
            WeightStorage::Sparse(map) => map.len(),
            WeightStorage::Dense(data) => data.len(),
        }
    }
}

/// Per-component deployment-unit memberships with an exact on-demand
/// `is_cross` predicate. Avoids an `m x m` boolean matrix while preserving
/// the region-level cross-unit semantics (cross iff both sides have a
/// deployment unit and at least one member pair differs).
#[derive(Debug, Clone, Default)]
// trace:exempt reason=internal-detail
pub struct CrossUnits {
    units: Vec<Vec<usize>>,
}

// trace:exempt reason=internal-detail
impl CrossUnits {
    // trace:exempt reason=internal-detail
    fn new(units: Vec<Vec<usize>>) -> Self {
        CrossUnits { units }
    }

    // trace:exempt reason=internal-detail
    pub fn is_cross(&self, i: usize, j: usize) -> bool {
        if i == j {
            return false;
        }
        let (Some(a), Some(b)) = (self.units.get(i), self.units.get(j)) else {
            return false;
        };
        if a.is_empty() || b.is_empty() {
            return false;
        }
        a.len() != 1 || b.iter().any(|&u| u != a[0])
    }
}

/// Build the region hierarchy from the path candidates:
///
/// 1. authoritative boundaries (declared / package / deployment / cli) are
///    EVIDENCE, not indivisible atoms: the region hierarchy starts one
///    level below the boundary dir — each immediate sub-directory that
///    holds files becomes a region, and a boundary dir's direct files
///    split per file when there are several (one region per module, so a
///    flat library package can split into per-module components). A
///    boundary dir with a single direct file keeps the boundary-named
///    region (there is nothing to split). Every split region carries the
///    parent's evidence class. The synthetic `root` (and any boundary
///    candidate rooted at `root`) stays atomic — root-level files always
///    map to the root region.
/// 2. each code-region top-level dir becomes one region per immediate
///    sub-directory that holds files, plus one region for the dir's own
///    direct files;
/// 3. the synthetic `root` region always exists (root-level files).
///
/// Regions that end up with zero assigned files are pruned afterwards by
/// the caller (a code-region dir whose every file belongs to an
/// authoritative boundary is not a region). Deterministic: candidates are
/// processed in sorted name order, dirs in sorted order, and every file
/// list is sorted.
// trace:v1 id=impl.scc.clustering work=WORK-SCC-005 satisfies=REQ-SCC-IR
pub fn build_regions(
    graph: &RealityGraph,
    candidates: &[ComponentCandidate],
) -> Vec<ComponentCandidate> {
    let mut regions: Vec<ComponentCandidate> = Vec::new();
    let mut by_name: HashSet<String> = HashSet::new();
    let push = |regions: &mut Vec<ComponentCandidate>,
                by_name: &mut HashSet<String>,
                c: ComponentCandidate| {
        if by_name.insert(c.name.clone()) {
            regions.push(c);
        }
    };

    // test files (files referenced by TEST entities): verification code.
    // A test file never forms its own component — when its package dir
    // splits per-file, it rides along with a module region (the module it
    // verifies), and its calls/flows stay excluded from clustering.
    let mut test_files: HashSet<String> = HashSet::new();
    for t in graph.entities_of_kind(kinds::TEST) {
        if let Some(f) = t.attributes.get("file").and_then(|v| v.as_str()) {
            test_files.insert(f.to_string());
        }
    }

    // 1. authoritative boundaries, split one level below (sorted names).
    //    PACKAGE dirs are the architecture leaf — a flat package's direct
    //    modules ARE its sub-architecture, so they split per file (one
    //    region per module); declared/deployment/cli dirs are coarser
    //    containers: their direct files keep one dir-named region (the
    //    sub-directories still split).
    let mut auth: Vec<ComponentCandidate> = candidates
        .iter()
        .filter(|c| c.boundary_kind != BOUNDARY_CODE_REGION)
        .cloned()
        .collect();
    auth.sort_by(|a, b| a.name.cmp(&b.name));
    for c in &auth {
        if c.boundary_kind == BOUNDARY_ROOT || c.name == "root" {
            // the root fallback stays one region (root-level files)
            push(&mut regions, &mut by_name, c.clone());
            continue;
        }
        let is_package = c.boundary_kind == BOUNDARY_PACKAGE;
        let mut dirs = c.dirs.clone();
        dirs.sort();
        dirs.dedup();
        // dirs of this candidate holding exactly one direct file keep the
        // boundary-named region (a package shell with a single module)
        let mut dir_region_dirs: Vec<String> = Vec::new();
        for dir in &dirs {
            let dir = dir.trim_end_matches('/');
            if dir.is_empty() {
                continue;
            }
            let prefix = format!("{dir}/");
            let mut subs: BTreeSet<String> = BTreeSet::new();
            let mut direct: Vec<String> = Vec::new();
            for f in graph.entities_of_kind(kinds::FILE) {
                if f.name == *dir {
                    direct.push(f.name.clone());
                } else if let Some(rest) = f.name.strip_prefix(&prefix) {
                    if let Some(slash) = rest.find('/') {
                        subs.insert(format!("{dir}/{}", &rest[..slash]));
                    } else {
                        direct.push(f.name.clone());
                    }
                }
            }
            direct.sort();
            for sub in subs {
                push(&mut regions, &mut by_name, ComponentCandidate {
                    name: sub.clone(),
                    dirs: vec![sub.clone()],
                    boundary_kind: c.boundary_kind.clone(),
                    intent: c.intent.clone(),
                });
            }
            if is_package && direct.len() >= 2 {
                // flat package: the direct modules ARE the sub-architecture
                // — one region per non-test file; test files ride along
                // with the first module region (deterministic: sorted)
                let code: Vec<&String> = direct
                    .iter()
                    .filter(|f| !test_files.contains(*f))
                    .collect();
                if code.len() >= 2 {
                    for (k, f) in code.iter().enumerate() {
                        let mut dirs = vec![(*f).clone()];
                        if k == 0 {
                            for t in direct.iter().filter(|t| test_files.contains(*t)) {
                                dirs.push(t.clone());
                            }
                        }
                        push(&mut regions, &mut by_name, ComponentCandidate {
                            name: (**f).clone(),
                            dirs,
                            boundary_kind: c.boundary_kind.clone(),
                            intent: c.intent.clone(),
                        });
                    }
                } else {
                    dir_region_dirs.push(dir.to_string());
                }
            } else if !direct.is_empty() {
                // a boundary dir with a single direct file (any kind), or a
                // non-package boundary dir with several direct files, keeps
                // the boundary-named region for its direct files
                dir_region_dirs.push(dir.to_string());
            }
        }
        if !dir_region_dirs.is_empty() {
            push(&mut regions, &mut by_name, ComponentCandidate {
                name: c.name.clone(),
                dirs: dir_region_dirs,
                boundary_kind: c.boundary_kind.clone(),
                intent: c.intent.clone(),
            });
        }
    }

    // 2. code-region top-level dirs: direct files -> one dir region;
    //    sub-directories with files -> one region each
    let mut code: Vec<ComponentCandidate> = candidates
        .iter()
        .filter(|c| c.boundary_kind == BOUNDARY_CODE_REGION)
        .cloned()
        .collect();
    code.sort_by(|a, b| a.name.cmp(&b.name));
    for c in &code {
        if c.name == "root" || by_name.contains(&c.name) {
            continue;
        }
        let dir = &c.name;
        let prefix = format!("{dir}/");
        let mut direct = false;
        let mut subs: BTreeSet<String> = BTreeSet::new();
        for f in graph.entities_of_kind(kinds::FILE) {
            if f.name == *dir {
                direct = true;
            } else if let Some(rest) = f.name.strip_prefix(&prefix) {
                if let Some(slash) = rest.find('/') {
                    subs.insert(format!("{dir}/{}", &rest[..slash]));
                } else {
                    direct = true;
                }
            }
        }
        if direct && !by_name.contains(dir) {
            by_name.insert(dir.clone());
            regions.push(ComponentCandidate {
                name: dir.clone(),
                dirs: vec![dir.clone()],
                boundary_kind: BOUNDARY_CODE_REGION.to_string(), intent: None,
            });
        }
        for sub in subs {
            if by_name.contains(&sub) {
                continue;
            }
            by_name.insert(sub.clone());
            regions.push(ComponentCandidate {
                name: sub.clone(),
                dirs: vec![sub.clone()],
                boundary_kind: BOUNDARY_CODE_REGION.to_string(), intent: None,
            });
        }
    }

    // 3. root region always exists (root-level files; empty repos too)
    if !by_name.contains("root") {
        regions.push(ComponentCandidate {
            name: "root".to_string(),
            dirs: vec!["root".to_string()],
            boundary_kind: BOUNDARY_ROOT.to_string(), intent: None,
        });
    }
    regions
}

/// Cluster the atomic regions into components (and record the pass-2
/// service weights). See the module docs for the signal list.
// trace:v1 id=impl.scc.clustering.merge work=WORK-SCC-005 satisfies=REQ-SCC-IR
// trace:v1 id=impl.scc.clustering.sizecap work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
// trace:v1 id=impl.scc.clustering.prod-test-split work=WORK-SI-MMMJA4G6 satisfies=REQ-SCC-IR
pub fn cluster_components(
    graph: &RealityGraph,
    store: &Store,
    intent: &[(String, serde_json::Value)],
    candidates: &[ComponentCandidate],
    pairs: &[crate::cochange::CochangePair],
    du_ctxs: &[(String, String)],
) -> Result<ClusteringResult> {
    let mut regions = build_regions(graph, candidates);

    // ---- file -> region assignment (longest prefix over region dirs) ----
    let mut files_in_region: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for f in graph.entities_of_kind(kinds::FILE) {
        let region = component_for_path(&f.name, &regions);
        files_in_region
            .entry(region)
            .or_default()
            .push(f.id.clone());
    }
    for v in files_in_region.values_mut() {
        v.sort();
    }
    // prune code-region regions with zero assigned files (their files were
    // captured by an authoritative boundary — no region shell remains)
    regions.retain(|r| {
        r.boundary_kind != BOUNDARY_CODE_REGION
            || files_in_region
                .get(&r.name)
                .map(|v| !v.is_empty())
                .unwrap_or(false)
    });

    let n = regions.len();
    let idx: HashMap<&str, usize> = regions
        .iter()
        .enumerate()
        .map(|(i, r)| (r.name.as_str(), i))
        .collect();
    let mut w = SymmetricWeights::new(n);

    // ---- symbol -> region ----
    let mut symbol_region: HashMap<String, usize> = HashMap::new();
    for (region, files) in &files_in_region {
        for fid in files {
            for r in graph.out_pred(fid, scc_core::predicates::CONTAINS) {
                if let Some(&ri) = idx.get(region.as_str()) {
                    symbol_region.insert(r.object.clone(), ri);
                }
            }
        }
    }
    // file path -> region (co-change pairs reference paths, not ids)
    let mut path_region: BTreeMap<String, usize> = BTreeMap::new();
    for f in graph.entities_of_kind(kinds::FILE) {
        if let Some(&ri) = idx.get(component_for_path(&f.name, &regions).as_str()) {
            path_region.insert(f.name.clone(), ri);
        }
    }
    let mut syms: Vec<(&String, usize)> = symbol_region
        .iter()
        .map(|(s, r)| (s, *r))
        .collect();
    syms.sort();

    // ---- deployment unit per region (tightest build context) ----
    let mut parent_per_region: Vec<Option<String>> = vec![None; n];
    for (i, r) in regions.iter().enumerate() {
        for (du_name, ctx) in du_ctxs {
            let inside = r.dirs.iter().any(|d| {
                let d = d.trim_end_matches('/');
                d == ctx.as_str() || d.starts_with(&format!("{ctx}/"))
            });
            if inside {
                parent_per_region[i] = Some(du_name.clone());
                break;
            }
        }
    }

    // test files (files referenced by TEST entities): verification code.
    // Its coupling to the code under test — calls, flows — is expected and
    // must NOT drive architecture; a test suite never merges into the
    // component it verifies.
    let mut test_files: HashSet<String> = HashSet::new();
    for t in graph.entities_of_kind(kinds::TEST) {
        if let Some(f) = t.attributes.get("file").and_then(|v| v.as_str()) {
            test_files.insert(f.to_string());
        }
    }
    let is_test_symbol = |sym: &str| -> bool {
        graph
            .entities
            .get(sym)
            .and_then(|e| e.attributes.get("file"))
            .and_then(|v| v.as_str())
            .map(|f| test_files.contains(f))
            .unwrap_or(false)
    };

    let archetype = crate::archetype::detect_archetype(graph, store);

    // ---- signal (a): semantic calls (+2) ----
    for (sym, ra) in &syms {
        if is_test_symbol(sym) {
            continue;
        }
        for r in graph.out_pred(sym, scc_core::predicates::CALLS) {
            if let Some(&rb) = symbol_region.get(&r.object) {
                if ra != &rb {
                    w.add(*ra, rb, W_CALL);
                }
            }
        }
    }

    // ---- signal (b): shared state authority (+4) ----
    for group in crate::state::state_authority_groups(graph) {
        let set: BTreeSet<String> = group
            .iter()
            .filter_map(|s| symbol_region.get(s).map(|&r| regions[r].name.clone()))
            .collect();
        if set.len() >= 2 {
            add_pair_weight(&mut w, &idx, &set, W_STATE);
        }
    }

    // ---- signals (c) public surface cohesion (+4/+8) and (d) type
    // hierarchy (+2): shared IMPLEMENTS/INHERITS targets and shared
    // extension-point (REGISTERS) targets ----
    let mut public_targets: HashSet<String> = HashSet::new();
    for e in graph.entities_of_kind(kinds::EXPORT) {
        public_targets.insert(e.id.clone());
    }
    for r in graph.all_rels() {
        if r.predicate == predicates::EXPORTS {
            // both the export entity AND the exporting symbol are public
            // API — an IMPLEMENTS edge into an exported symbol is an
            // interface implementation
            public_targets.insert(r.object.clone());
            public_targets.insert(r.subject.clone());
        }
    }
    let mut hier_groups: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut reg_groups: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for &(sym, ra) in &syms {
        for pred in [predicates::IMPLEMENTS, predicates::INHERITS] {
            for r in graph.out_pred(sym, pred) {
                let group = hier_groups.entry(r.object.clone()).or_default();
                group.insert(regions[ra].name.clone());
                // the facade/interface's own home region coheres with its
                // implementors (exports consumed by the same interface)
                if let Some(&rt) = symbol_region.get(&r.object) {
                    group.insert(regions[rt].name.clone());
                }
            }
        }
        for r in graph.out_pred(sym, predicates::REGISTERS) {
            let group = reg_groups.entry(r.object.clone()).or_default();
            group.insert(regions[ra].name.clone());
            // the extension point's own home region coheres with its
            // registrants
            if let Some(&rt) = symbol_region.get(&r.object) {
                group.insert(regions[rt].name.clone());
            }
        }
    }
    let ps_w = if archetype == Archetype::LibrarySdk {
        W_PUBLIC_SURFACE_LIBRARY
    } else {
        W_PUBLIC_SURFACE
    };
    for (target, set) in &hier_groups {
        if set.len() < 2 {
            continue;
        }
        if public_targets.contains(target) {
            // public API cohesion: exports under one exported interface
            add_pair_weight(&mut w, &idx, set, ps_w);
        } else {
            // plain shared base class
            add_pair_weight(&mut w, &idx, set, W_TYPE_HIERARCHY);
        }
    }
    for set in reg_groups.values() {
        if set.len() >= 2 {
            // extension points: symbols registered into the same
            // plugin/extension/interface registry
            add_pair_weight(&mut w, &idx, set, ps_w);
        }
    }

    // ---- signal (e): flow participation (+3, capped per region pair) ----
    // "Regions whose symbols share a flow cohere": a categorical signal —
    // one shared flow chain (possibly seeded by several entrypoints, e.g.
    // a route and its exported handler) counts once, never stacked.
    // Verification-seeded flows are excluded (see `test_files` above).
    let mut flow_pairs: BTreeSet<(usize, usize)> = BTreeSet::new();
    for (entry, group) in crate::flows::flow_participant_groups(graph, store, intent) {
        if is_test_symbol(&entry) {
            continue;
        }
        let set: BTreeSet<String> = group
            .iter()
            .filter_map(|s| symbol_region.get(s).map(|&r| regions[r].name.clone()))
            .collect();
        if set.len() < 2 {
            continue;
        }
        let cs: Vec<&String> = set.iter().collect();
        for (k, a) in cs.iter().enumerate() {
            let Some(&ia) = idx.get(a.as_str()) else { continue };
            for b in cs.iter().skip(k + 1) {
                let Some(&ib) = idx.get(b.as_str()) else { continue };
                flow_pairs.insert(if ia < ib { (ia, ib) } else { (ib, ia) });
            }
        }
    }
    for (ia, ib) in flow_pairs {
        w.add(ia, ib, W_FLOW);
    }

    // ---- signal (f): event ownership (+3, same topic) ----
    let mut topic_groups: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for &(sym, ra) in &syms {
        for pred in [
            predicates::PUBLISHES,
            predicates::CONSUMES,
            predicates::SUBSCRIBES,
        ] {
            for r in graph.out_pred(sym, pred) {
                topic_groups
                    .entry(r.object.clone())
                    .or_default()
                    .insert(regions[ra].name.clone());
            }
        }
    }
    for set in topic_groups.values() {
        if set.len() >= 2 {
            add_pair_weight(&mut w, &idx, set, W_EVENT);
        }
    }

    // ---- signal (g): invocation-surface cohesion (+2, capped per pair) ----
    // Regions whose symbols own invocation surfaces of the SAME framework
    // family cohere: queue consumers with queue consumers, schedulers with
    // schedulers, plugin registrations with plugin registrations;
    // framework_callback and lifecycle symbols count as one family. The
    // family group is a set of region names, so a shared family adds +2
    // once per pair — never stacked per surface.
    let mut surface_families: BTreeMap<&'static str, BTreeSet<String>> = BTreeMap::new();
    for s in crate::flows::invocation_surfaces(graph) {
        if is_test_symbol(&s.symbol) {
            continue;
        }
        let family: &'static str = match s.kind {
            scc_core::InvocationSurfaceKind::Queue => "queue",
            scc_core::InvocationSurfaceKind::Schedule => "schedule",
            scc_core::InvocationSurfaceKind::Plugin => "plugin",
            scc_core::InvocationSurfaceKind::FrameworkCallback
            | scc_core::InvocationSurfaceKind::Lifecycle => "lifecycle",
            _ => continue,
        };
        let Some(&ra) = symbol_region.get(&s.symbol) else { continue };
        surface_families
            .entry(family)
            .or_default()
            .insert(regions[ra].name.clone());
    }
    for set in surface_families.values() {
        if set.len() >= 2 {
            add_pair_weight(&mut w, &idx, set, W_SURFACE_FAMILY);
        }
    }

    // ---- signal (h): co-change (+1 per spanning pair, capped) ----
    let mut cc: BTreeMap<(usize, usize), i32> = BTreeMap::new();
    for p in pairs {
        if let (Some(&ra), Some(&rb)) = (path_region.get(&p.a), path_region.get(&p.b)) {
            if ra != rb {
                let (x, y) = if ra < rb { (ra, rb) } else { (rb, ra) };
                *cc.entry((x, y)).or_insert(0) += 1;
            }
        }
    }
    for ((x, y), count) in cc {
        let weight = count.min(COCHANGE_CAP);
        w.add(x, y, weight);
    }

    // ---- signal (i): deployment boundary containment (+5) ----
    let mut du_groups: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (i, du) in parent_per_region.iter().enumerate() {
        if let Some(du) = du {
            du_groups
                .entry(du.clone())
                .or_default()
                .insert(regions[i].name.clone());
        }
    }
    for set in du_groups.values() {
        if set.len() >= 2 {
            add_pair_weight(&mut w, &idx, set, W_DEPLOYMENT);
        }
    }

    // ---- signal (i2): package containment (+5, same package) ----
    // Package membership is a deployment-style cohesion prior, NOT a hard
    // atom: subregions of the same package cohere (+5 per pair), but a
    // pair still needs further evidence to reach MERGE_THRESHOLD — so a
    // flat package with unrelated modules SPLITS into separate components,
    // while modules that call/flow together merge back into the package.
    let mut pkg_groups: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (i, r) in regions.iter().enumerate() {
        for cand in candidates {
            if cand.boundary_kind != BOUNDARY_PACKAGE {
                continue;
            }
            let inside = cand.dirs.iter().any(|cd| {
                let cd = cd.trim_end_matches('/');
                r.dirs.iter().any(|d| {
                    let d = d.trim_end_matches('/');
                    d == cd || d.starts_with(&format!("{cd}/"))
                })
            });
            if inside {
                pkg_groups
                    .entry(cand.name.clone())
                    .or_default()
                    .insert(regions[i].name.clone());
            }
        }
    }
    for set in pkg_groups.values() {
        if set.len() >= 2 {
            add_pair_weight(&mut w, &idx, set, W_PACKAGE);
        }
    }

    // ---- signal (j): archetype emphasis (+2, one region trait) ----
    if let Some(prior) = crate::archetype::cluster_prior(archetype) {
        let mut set: BTreeSet<String> = BTreeSet::new();
        for &(sym, ra) in &syms {
            let Some(e) = graph.entities.get(sym) else { continue };
            let name = regions[ra].name.clone();
            let has = match prior {
                crate::archetype::ClusterPrior::CliCommands => {
                    let cli_ep = e
                        .attributes
                        .get("entrypoints")
                        .and_then(|v| v.as_array())
                        .map(|eps| {
                            eps.iter().any(|k| {
                                matches!(k.as_str(), Some("cli-subcommand") | Some("cli"))
                            })
                        })
                        .unwrap_or(false);
                    let cli_flags = e
                        .attributes
                        .get("cli_flags")
                        .and_then(|v| v.as_array())
                        .map(|fl| !fl.is_empty())
                        .unwrap_or(false);
                    cli_ep || cli_flags
                }
                crate::archetype::ClusterPrior::FrameworkRegistrations => {
                    !graph.out_pred(sym, predicates::REGISTERS).is_empty()
                }
                crate::archetype::ClusterPrior::ServiceEntrypoints => {
                    !graph.out_pred(sym, predicates::HANDLES).is_empty()
                        || e.attributes
                            .get("entrypoints")
                            .and_then(|v| v.as_array())
                            .map(|eps| !eps.is_empty())
                            .unwrap_or(false)
                }
                crate::archetype::ClusterPrior::CompilerPhases => {
                    crate::archetype::is_phase_symbol(&e.name)
                }
            };
            if has {
                set.insert(name);
            }
        }
        if set.len() >= 2 {
            add_pair_weight(&mut w, &idx, &set, crate::archetype::PRIOR_WEIGHT);
        }
    }

    // ---- production/test hard split: a region holding production files
    // never merges with a region holding no production file (and vice
    // versa). Test suites import the code they verify — the strongest
    // signal two things are *different* (the code never imports the
    // test) — so without this the call/flow/co-change weight between a
    // suite and its subject glues them into one component and `impact`
    // answers everything. Unlike the cross-unit soft constraint this is
    // absolute: the pair's weight is zeroed, so neither pass-1 max-linkage
    // nor pass-2 sum-linkage can ever merge them. Mixed regions (a flat
    // package module riding along with its test files) keep merging
    // normally — only clean-cut cases split. Deterministic: region index
    // order, and `is_production_path` is a pure path-segment match. ----
    let mut is_prod_region: Vec<bool> = vec![true; n];
    for (rname, files) in &files_in_region {
        let Some(&ri) = idx.get(rname.as_str()) else { continue };
        let mut has_prod = false;
        for fid in files {
            let prod = graph
                .entities
                .get(fid)
                .map(|e| crate::components::is_production_path(&e.name))
                .unwrap_or(true);
            if prod {
                has_prod = true;
                break;
            }
        }
        is_prod_region[ri] = has_prod;
    }
    // ---- cross-unit constraint: pairs in DIFFERENT deployment units may
    // only merge at weight > SERVICE_THRESHOLD. Derived on demand from
    // compact unit ids instead of a dense n x n boolean matrix. ----
    let mut unit_names: BTreeMap<&str, usize> = BTreeMap::new();
    let mut unit_ids: Vec<Option<usize>> = vec![None; n];
    for (i, du) in parent_per_region.iter().enumerate() {
        if let Some(name) = du {
            let next = unit_names.len();
            let id = *unit_names.entry(name.as_str()).or_insert(next);
            unit_ids[i] = Some(id);
        }
    }
    let cross_unit = |i: usize, j: usize| -> bool {
        matches!((unit_ids[i], unit_ids[j]), (Some(a), Some(b)) if a != b)
    };

    // ---- pass 1: greedy merge at MERGE_THRESHOLD (max-linkage) ----
    // Production/test and cross-unit zeroing are applied through views so
    // no full n x n mask or weight matrix is materialized.
    let masked = MaskedWeights {
        inner: &w,
        is_prod: &is_prod_region,
    };
    let mut dsu = Dsu::new(n);
    agglomerate(
        &mut dsu,
        &masked,
        n,
        MERGE_THRESHOLD,
        cross_unit,
        Linkage::Max,
    );
    let mut clusters: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for i in 0..n {
        clusters.entry(dsu.find(i)).or_default().push(i);
    }
    // Cluster names must be unique: two DSU groups can share a natural
    // name (spring-boot indexed `module` twice). Without this,
    // `compile_components_with_signals` fails the cold index on the
    // component-id uniqueness assertion (#19). The split pass below reuses
    // the same helper.
    let mut comps: Vec<ClusterComponent> = clusters
        .values()
        .map(|members| build_cluster(&regions, members))
        .collect();
    assign_unique_cluster_names(&mut comps);
    comps.sort_by(|a, b| a.name.cmp(&b.name));

    // ---- file/symbol maps over the clusters ----
    let mut files_in_component: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for c in &comps {
        let mut files: Vec<String> = Vec::new();
        for &m in &c.member_regions {
            if let Some(fs) = files_in_region.get(&regions[m].name) {
                files.extend(fs.iter().cloned());
            }
        }
        files.sort();
        files.dedup();
        files_in_component.insert(c.name.clone(), files);
    }
    let mut symbol_component: HashMap<String, String> = HashMap::new();
    for (sym, &ri) in &symbol_region {
        let root = dsu.find(ri);
        if let Some(members) = clusters.get(&root) {
            let comp_name = &comps
                .iter()
                .find(|c| c.member_regions == *members)
                .map(|c| c.name.clone())
                .unwrap_or_default();
            symbol_component.insert(sym.clone(), comp_name.clone());
        }
    }

    // ---- post-merge size cap (generic, intent-preserving): clusters with
    // no declared intent, no service/deployment/package boundary, covering
    // more than MAX_UNDECLARED_FILES files are split by top-level directory.
    // Greedy merge only grows; without this, one high-weight chain glues a
    // monorepo into a component whose impact answers name everything and
    // therefore nothing (django 39-dir soup). Splits are named
    // `<cluster>/<topdir>`, deterministic. Service-boundary clusters (the
    // microservices-demo moat) never split: deployment/package evidence
    // always protects them.
    {
        let mut split_comps: Vec<ClusterComponent> = Vec::new();
        let mut split_files: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for c in &comps {
            let files = files_in_component.get(&c.name).cloned().unwrap_or_default();
            let protected = c.member_regions.iter().any(|&m| {
                regions[m].intent.is_some()
                    || regions[m].boundary_kind == crate::components::BOUNDARY_DECLARED
                    || regions[m].boundary_kind == crate::components::BOUNDARY_DEPLOYMENT
                    || regions[m].boundary_kind == crate::components::BOUNDARY_PACKAGE
            });
            if protected || files.len() <= MAX_UNDECLARED_FILES {
                // An earlier split piece may already own this natural name
                // (spring-boot `smoke-test` twice) — dedupe like pieces do.
                let mut kept = c.clone();
                kept.name = dedup_cluster_name(&split_files, &kept.name, &[]);
                split_files.insert(kept.name.clone(), files);
                split_comps.push(kept);
                continue;
            }
            // Recursive deepening: group member regions by path segment at
            // increasing depth until every piece fits the cap or no further
            // subdivision exists. One level is not enough — django/ alone
            // holds ~1700 files, so top-dir splitting just renames the soup.
            // Pieces keep their OWN natural cluster names (longest common
            // prefix of their members) — inheriting the parent's 39-dir
            // chain made every piece truncate identically in display.
            // FIFO queue keeps emission deterministic.
            let mut queue: VecDeque<(Vec<usize>, usize, Vec<String>)> =
                VecDeque::new();
            queue.push_back((c.member_regions.clone(), 0, Vec::new()));
            let mut emitted_any = false;
            while let Some((members, depth, trail)) = queue.pop_front() {
                let mut sfiles: Vec<String> = Vec::new();
                for &m in &members {
                    if let Some(fs) = files_in_region.get(&regions[m].name) {
                        sfiles.extend(fs.iter().cloned());
                    }
                }
                sfiles.sort();
                sfiles.dedup();
                if sfiles.len() <= MAX_UNDECLARED_FILES {
                    let mut sub = build_cluster(&regions, &members);
                    sub.name = dedup_cluster_name(&split_files, &sub.name, &trail);
                    split_files.insert(sub.name.clone(), sfiles);
                    split_comps.push(sub);
                    emitted_any = true;
                    continue;
                }
                let mut by_seg: BTreeMap<String, Vec<usize>> = BTreeMap::new();
                for &m in &members {
                    let seg = regions[m]
                        .name
                        .split('/')
                        .nth(depth)
                        .unwrap_or("root")
                        .to_string();
                    by_seg.entry(seg).or_default().push(m);
                }
                if by_seg.len() < 2 {
                    // Cannot subdivide further: keep as-is even over cap.
                    let mut sub = build_cluster(&regions, &members);
                    sub.name = dedup_cluster_name(&split_files, &sub.name, &trail);
                    split_files.insert(sub.name.clone(), sfiles);
                    split_comps.push(sub);
                    emitted_any = true;
                    continue;
                }
                for (seg, sub_members) in &by_seg {
                    let mut t = trail.clone();
                    t.push(seg.clone());
                    queue.push_back((sub_members.clone(), depth + 1, t));
                }
            }
            if !emitted_any {
                let mut kept = c.clone();
                kept.name = dedup_cluster_name(&split_files, &kept.name, &[]);
                split_files.insert(kept.name.clone(), files);
                split_comps.push(kept);
            }
            continue;
        }
        split_comps.sort_by(|a, b| a.name.cmp(&b.name));
        comps = split_comps;
        files_in_component = split_files;
        // Remap symbols through the split: a symbol's region belongs to
        // exactly one post-split piece (region membership is disjoint).
        let region_owner: std::collections::HashMap<usize, String> = comps
            .iter()
            .flat_map(|c| c.member_regions.iter().map(|&m| (m, c.name.clone())))
            .collect();
        // Region ownership is authoritative post-split: regions partition
        // disjointly across pieces, so every symbol follows its region's
        // owner unconditionally. (The old name-exists shortcut misrouted
        // symbols when a rename left the old name owned by another cluster.)
        for (sym, comp) in symbol_component.iter_mut() {
            if let Some(&ri) = symbol_region.get(sym) {
                if let Some(owner) = region_owner.get(&ri) {
                    *comp = owner.clone();
                }
            }
        }
    }

    // ---- parent per component (deployment unit of the cluster dirs) ----
    let mut parent_per_comp: BTreeMap<String, String> = BTreeMap::new();
    for c in &comps {
        for (du_name, ctx) in du_ctxs {
            let inside = c.dirs.iter().any(|d| {
                let d = d.trim_end_matches('/');
                d == ctx.as_str() || d.starts_with(&format!("{ctx}/"))
            });
            if inside {
                parent_per_comp.insert(c.name.clone(), du_name.clone());
                break;
            }
        }
    }

    // ---- pass-2 weights: sum-linkage over the component clusters ----
    let m = comps.len();
    let mut region_comp: Vec<Option<usize>> = vec![None; n];
    for (ci, c) in comps.iter().enumerate() {
        for &ri in &c.member_regions {
            if ri < n {
                region_comp[ri] = Some(ci);
            }
        }
    }
    let mut component_weights = SymmetricWeights::new(m);
    component_weights.ensure_pairs_capacity(w.edge_count_upper_bound());
    masked.for_each_edge(&mut |ra, rb, weight| {
        let Some(ci) = region_comp[ra] else { return };
        let Some(cj) = region_comp[rb] else { return };
        if ci != cj {
            component_weights.add(ci, cj, weight);
        }
    });
    let mut comp_units: Vec<Vec<usize>> = vec![Vec::new(); m];
    for (ci, c) in comps.iter().enumerate() {
        for &ri in &c.member_regions {
            if let Some(unit) = unit_ids.get(ri).copied().flatten() {
                comp_units[ci].push(unit);
            }
        }
        comp_units[ci].sort_unstable();
        comp_units[ci].dedup();
    }
    let cunit = CrossUnits::new(comp_units);

    Ok(ClusteringResult {
        clusters: comps,
        regions,
        symbol_component,
        files_in_component,
        parent_per_comp,
        component_weights,
        cross_unit: cunit,
    })
}

/// Build one cluster record from its member region indices: name (longest
/// common dir prefix, or sorted names joined with `+` when the regions
/// share no directory), highest-authority boundary kind, layer, and the
/// union of member dirs. Deterministic.
fn build_cluster(regions: &[ComponentCandidate], members: &[usize]) -> ClusterComponent {
    let name = cluster_name(regions, members);
    let mut dirs: BTreeSet<String> = BTreeSet::new();
    let mut boundary: Option<(u8, String)> = None;
    // deterministic boundary pick: members in sorted-name order, highest
    // authority wins, ties keep the first (lowest name)
    let mut sorted: Vec<usize> = members.to_vec();
    sorted.sort_by(|a, b| regions[*a].name.cmp(&regions[*b].name));
    for &m in &sorted {
        let r = &regions[m];
        for d in &r.dirs {
            dirs.insert(d.clone());
        }
        let rank = boundary_rank(&r.boundary_kind);
        match &boundary {
            Some((br, _)) if *br >= rank => {}
            _ => boundary = Some((rank, r.boundary_kind.clone())),
        }
    }
    let boundary_kind = boundary.map(|(_, k)| k).unwrap_or_else(|| BOUNDARY_CODE_REGION.to_string());
    let layer = if members.len() == 1
        && (boundary_kind == BOUNDARY_CODE_REGION || boundary_kind == BOUNDARY_ROOT)
    {
        LAYER_CODE_REGION.to_string()
    } else {
        LAYER_COMPONENT.to_string()
    };
    let mut member_regions = members.to_vec();
    member_regions.sort();
    ClusterComponent {
        name,
        dirs: dirs.into_iter().collect(),
        boundary_kind,
        layer,
        files: Vec::new(),
        member_regions,
    }
}

/// Disambiguate a post-split cluster name against already-emitted pieces:
/// natural name wins when free, else the subdivision trail, else a counter.
/// All inputs sorted/deterministic, so the result is stable run-to-run.
// trace:exempt reason=internal-detail
fn dedup_cluster_name(
    taken: &BTreeMap<String, Vec<String>>,
    base: &str,
    trail: &[String],
) -> String {
    if !taken.contains_key(base) {
        return base.to_string();
    }
    if !trail.is_empty() {
        let t = format!("{}/{}", base, trail.join("/"));
        if !taken.contains_key(&t) {
            return t;
        }
    }
    let mut n = 2;
    while taken.contains_key(&format!("{base}~{n}")) {
        n += 1;
    }
    format!("{base}~{n}")
}

/// Assign unique names across freshly built clusters, preserving order:
/// the natural name wins when free, else `dedup_cluster_name` appends a
/// counter (`module~2`). Deterministic: callers iterate a stable order.
// trace:exempt reason=internal-detail
fn assign_unique_cluster_names(comps: &mut [ClusterComponent]) {
    let mut taken: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for c in comps.iter_mut() {
        c.name = dedup_cluster_name(&taken, &c.name, &[]);
        taken.insert(c.name.clone(), Vec::new());
    }
}

/// Deterministic cluster name: the longest common directory prefix of the
/// member region names when they share one (and it is not another region's
/// name — that would collide), otherwise the sorted member names joined
/// with `+`.
// trace:exempt reason=internal-detail
fn cluster_name(regions: &[ComponentCandidate], members: &[usize]) -> String {
    // declared intent names architecture: when every member region
    // descends from the same declared component, the cluster keeps the
    // declared name (the clusterer decided membership; intent names it).
    let intents: BTreeSet<&str> = members
        .iter()
        .filter_map(|&i| regions[i].intent.as_deref())
        .collect();
    if intents.len() == 1 {
        return intents.into_iter().next().unwrap().to_string();
    }
    if members.len() == 1 {
        return regions[members[0]].name.clone();
    }
    let segs: Vec<Vec<&str>> = members
        .iter()
        .map(|&i| regions[i].name.split('/').collect())
        .collect();
    let mut common: Vec<&str> = Vec::new();
    'outer: for k in 0..segs[0].len() {
        let seg = segs[0][k];
        for other in segs.iter().skip(1) {
            if other.get(k) != Some(&seg) {
                break 'outer;
            }
        }
        common.push(seg);
    }
    if !common.is_empty() {
        let lcp = common.join("/");
        // the LCP must not be a *different* region's name (id collision)
        let taken_by_other = regions.iter().enumerate().any(|(i, r)| {
            !members.contains(&i) && r.name == lcp
        });
        if !taken_by_other {
            return lcp;
        }
    }
    let mut names: Vec<String> = members.iter().map(|&i| regions[i].name.clone()).collect();
    names.sort();
    names.join("+")
}

/// Add `weight` to every pair inside `set` (deterministic: sorted names).
// trace:exempt reason=internal-detail
fn add_pair_weight(w: &mut SymmetricWeights, idx: &HashMap<&str, usize>, set: &BTreeSet<String>, weight: i32) {
    let cs: Vec<&String> = set.iter().collect();
    let pairs = cs.len().saturating_mul(cs.len().saturating_sub(1)) / 2;
    w.ensure_pairs_capacity(pairs);
    for (k, a) in cs.iter().enumerate() {
        let Some(&ia) = idx.get(a.as_str()) else { continue };
        for b in cs.iter().skip(k + 1) {
            let Some(&ib) = idx.get(b.as_str()) else { continue };
            w.add(ia, ib, weight);
        }
    }
}

/// Disjoint-set union-find with path compression.
// trace:exempt reason=internal-helper
pub(crate) struct Dsu {
    parent: Vec<usize>,
}

impl Dsu {
    pub(crate) fn new(n: usize) -> Dsu {
        Dsu {
            parent: (0..n).collect(),
        }
    }
    pub(crate) fn find(&mut self, mut x: usize) -> usize {
        let mut root = x;
        while self.parent[root] != root {
            root = self.parent[root];
        }
        while self.parent[x] != root {
            let next = self.parent[x];
            self.parent[x] = root;
            x = next;
        }
        root
    }
    pub(crate) fn union(&mut self, a: usize, b: usize) {
        let (ra, rb) = (self.find(a), self.find(b));
        if ra != rb {
            self.parent[rb] = ra;
        }
    }
}

/// Which linkage the greedy merge maximizes over cluster pairs.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Linkage {
    /// Pass 1 (component): strongest pairwise edge, cohesion-guarded.
    Max,
    /// Pass 2 (service): accumulated cross-pair evidence.
    Sum,
}

/// The metric the greedy merge orders candidate pairs by.
fn linkage_key(linkage: Linkage, max: i32, sum: i64) -> i64 {
    match linkage {
        Linkage::Max => max as i64,
        Linkage::Sum => sum,
    }
}

/// Cohesion-aware acceptance for a candidate pair. `Sum` linkage accepts
/// every candidate (the caller's threshold is the only gate). `Max` linkage
/// additionally requires the average linkage over ALL cross pairs to reach
/// [`COHESION_FRACTION`] of the strongest edge, unless the edge is
/// absolute-strong (>= [`SERVICE_THRESHOLD`]) — a lone strong edge must not
/// drag two clusters together (single-link chaining).
fn accepted(linkage: Linkage, max: i32, sum: i64, count: i64) -> bool {
    match linkage {
        Linkage::Sum => true,
        Linkage::Max => {
            max >= SERVICE_THRESHOLD
                || (sum as f64 / count.max(1) as f64) >= COHESION_FRACTION * max as f64
        }
    }
}

/// One candidate merge in the deterministic priority queue. `rep_a`/`rep_b`
/// are the canonical region pair for the two clusters — the smallest member
/// of each, ascending — which is exactly the (i, j) the predecessor's
/// index-ordered double loop visited first, so weight ties break identically.
struct Candidate {
    weight: i64,
    a: usize,
    b: usize,
    rep_a: usize,
    rep_b: usize,
}

impl PartialEq for Candidate {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for Candidate {}
impl PartialOrd for Candidate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Candidate {
    fn cmp(&self, other: &Self) -> Ordering {
        // Larger linkage wins; equal linkage breaks on the smallest canonical
        // region pair, so the reversed comparison makes that pair pop first.
        self.weight
            .cmp(&other.weight)
            .then_with(|| other.rep_a.cmp(&self.rep_a))
            .then_with(|| other.rep_b.cmp(&self.rep_b))
    }
}

/// Read-only view over symmetric integer weights used by the clusterer.
// trace:exempt reason=internal-detail
trait WeightView {
    fn get(&self, i: usize, j: usize) -> i32;
    fn max_edge_weight(&self) -> i32;
    fn for_each_edge(&self, f: &mut dyn FnMut(usize, usize, i32));
}

// trace:exempt reason=internal-detail
impl WeightView for SymmetricWeights {
    // trace:exempt reason=internal-detail
    fn get(&self, i: usize, j: usize) -> i32 {
        SymmetricWeights::get(self, i, j)
    }

    // trace:exempt reason=internal-detail
    fn max_edge_weight(&self) -> i32 {
        self.max_weight()
    }

    // trace:exempt reason=internal-detail
    fn for_each_edge(&self, f: &mut dyn FnMut(usize, usize, i32)) {
        self.for_each_nonzero(f);
    }
}

/// Region weights with production/test cross pairs masked to zero (the hard
/// split) without materializing a copy or an n x n mask.
// trace:exempt reason=internal-detail
struct MaskedWeights<'a> {
    inner: &'a SymmetricWeights,
    is_prod: &'a [bool],
}

// trace:exempt reason=internal-detail
impl WeightView for MaskedWeights<'_> {
    // trace:exempt reason=internal-detail
    fn get(&self, i: usize, j: usize) -> i32 {
        if self.is_prod.get(i) != self.is_prod.get(j) {
            0
        } else {
            self.inner.get(i, j)
        }
    }

    // trace:exempt reason=internal-detail
    fn max_edge_weight(&self) -> i32 {
        self.inner.max_weight()
    }

    // trace:exempt reason=internal-detail
    fn for_each_edge(&self, f: &mut dyn FnMut(usize, usize, i32)) {
        self.inner.for_each_nonzero(&mut |i, j, weight| {
            if self.is_prod.get(i) == self.is_prod.get(j) {
                f(i, j, weight);
            }
        });
    }
}

/// Dense matrix adapter kept for the equivalence tests' randomized oracle.
#[cfg(test)]
// trace:exempt reason=internal-detail
struct DenseMatrixView<'a> {
    w: &'a [Vec<i32>],
}

#[cfg(test)]
// trace:exempt reason=internal-detail
impl WeightView for DenseMatrixView<'_> {
    // trace:exempt reason=internal-detail
    fn get(&self, i: usize, j: usize) -> i32 {
        self.w
            .get(i)
            .and_then(|row| row.get(j))
            .copied()
            .unwrap_or(0)
    }

    // trace:exempt reason=internal-detail
    fn max_edge_weight(&self) -> i32 {
        let mut max = 0;
        for i in 0..self.w.len() {
            for j in (i + 1)..self.w.len() {
                max = max.max(self.get(i, j));
            }
        }
        max
    }

    // trace:exempt reason=internal-detail
    fn for_each_edge(&self, f: &mut dyn FnMut(usize, usize, i32)) {
        for i in 0..self.w.len() {
            for j in (i + 1)..self.w.len() {
                let v = self.get(i, j);
                if v != 0 {
                    f(i, j, v);
                }
            }
        }
    }
}

/// Active cluster-pair aggregate. `max` drives Max-linkage ordering, `sum`
/// accumulates total cross-pair weight for both acceptance and Sum-linkage.
#[derive(Clone, Copy)]
// trace:exempt reason=internal-detail
struct Agg {
    max: i32,
    sum: i64,
}

// trace:exempt reason=internal-detail
fn cluster_cell_sum(
    members_a: &[usize],
    members_b: &[usize],
    cell: &dyn Fn(usize, usize) -> i32,
) -> i64 {
    let mut sum = 0i64;
    for &i in members_a {
        for &j in members_b {
            sum += cell(i, j) as i64;
        }
    }
    sum
}

/// Agglomerative merge over cluster-level aggregates.
///
/// Active cluster-pair aggregates live in sparse adjacency maps keyed by the
/// current DSU roots; zero edges and sub-threshold Max-linkage pairs are
/// never materialized. A merge folds the two children's active neighbours in
/// `O(degree(a) + degree(b))`, and viable candidates live in a deterministic
/// max-heap. This reproduces the predecessor's selection, acceptance and
/// tie-break exactly (see the equivalence tests) while keeping memory
/// O(active pairs + n) instead of five dense `n x n` matrices.
///
/// Stale heap entries are skipped on pop: an entry is live only while both
/// its clusters are still roots and its stored key still equals the current
/// aggregate. Merge monotonicity (a pair's max/sum never shrink) guarantees
/// the highest live key is the true best candidate.
// trace:exempt reason=internal-detail
fn agglomerate<W: WeightView, C: Fn(usize, usize) -> bool>(
    dsu: &mut Dsu,
    weights: &W,
    n: usize,
    threshold: i32,
    cross_unit: C,
    linkage: Linkage,
) {
    if n == 0 {
        return;
    }
    if weights.max_edge_weight() < threshold {
        return;
    }
    let cell = |i: usize, j: usize| -> i32 {
        let w = weights.get(i, j);
        if cross_unit(i, j) && w <= SERVICE_THRESHOLD {
            0
        } else {
            w
        }
    };
    let mut adj: Vec<HashMap<usize, Agg>> = vec![HashMap::new(); n];
    // Number of atomic nodes in each cluster; cross pair count is the
    // product of cluster sizes, so no count matrix is needed.
    let mut sizes: Vec<usize> = vec![1; n];
    // Member nodes per cluster root for lazy sum recovery when a merged
    // cluster gains an active neighbour whose other side was inactive.
    let mut members: Vec<Vec<usize>> = (0..n).map(|i| vec![i]).collect();
    // Smallest member of each cluster — the canonical-pair tie-break key.
    let mut min_member: Vec<usize> = (0..n).collect();
    let mut heap: BinaryHeap<Candidate> = BinaryHeap::new();

    weights.for_each_edge(&mut |i, j, w| {
        let cell_value = if cross_unit(i, j) && w <= SERVICE_THRESHOLD {
            0
        } else {
            w
        };
        if cell_value == 0 {
            return;
        }
        match linkage {
            Linkage::Max => {
                if cell_value < threshold {
                    return;
                }
                let agg = Agg {
                    max: cell_value,
                    sum: cell_value as i64,
                };
                adj[i].insert(j, agg);
                adj[j].insert(i, agg);
                let key = linkage_key(linkage, agg.max, agg.sum);
                heap.push(Candidate {
                    weight: key,
                    a: i,
                    b: j,
                    rep_a: i,
                    rep_b: j,
                });
            }
            Linkage::Sum => {
                let agg = Agg {
                    max: 0,
                    sum: cell_value as i64,
                };
                adj[i].insert(j, agg);
                adj[j].insert(i, agg);
                let key = linkage_key(linkage, agg.max, agg.sum);
                if key >= threshold as i64 {
                    heap.push(Candidate {
                        weight: key,
                        a: i,
                        b: j,
                        rep_a: i,
                        rep_b: j,
                    });
                }
            }
        }
    });

    while let Some(c) = heap.pop() {
        let (a, b) = (c.a, c.b);
        // Drop entries whose clusters are no longer distinct roots.
        if a == b || dsu.find(a) != a || dsu.find(b) != b {
            continue;
        }
        let Some(&agg) = adj[a].get(&b) else {
            continue;
        };
        // Drop entries whose aggregate moved on (a new entry was pushed).
        if linkage_key(linkage, agg.max, agg.sum) != c.weight {
            continue;
        }
        if c.weight < threshold as i64 {
            break;
        }
        let count = (sizes[a] as i64).saturating_mul(sizes[b] as i64);
        if !accepted(linkage, agg.max, agg.sum, count) {
            continue;
        }

        // Compute updated aggregates for the union's neighbours before
        // mutating members/sizes so missing-side sums use intact member lists.
        let mut neighbors: Vec<usize> = adj[a]
            .keys()
            .chain(adj[b].keys())
            .copied()
            .filter(|&o| o != a && o != b && dsu.find(o) == o)
            .collect();
        neighbors.sort_unstable();
        neighbors.dedup();
        let mut updates: Vec<(usize, Agg)> = Vec::with_capacity(neighbors.len());
        for &other in &neighbors {
            let new_agg = match linkage {
                Linkage::Max => {
                    let max_a = adj[a].get(&other).map_or(0, |g| g.max);
                    let max_b = adj[b].get(&other).map_or(0, |g| g.max);
                    let new_max = max_a.max(max_b);
                    if new_max < threshold {
                        continue;
                    }
                    let sum_a = match adj[a].get(&other) {
                        Some(g) => g.sum,
                        None => cluster_cell_sum(&members[a], &members[other], &cell),
                    };
                    let sum_b = match adj[b].get(&other) {
                        Some(g) => g.sum,
                        None => cluster_cell_sum(&members[b], &members[other], &cell),
                    };
                    Agg {
                        max: new_max,
                        sum: sum_a + sum_b,
                    }
                }
                Linkage::Sum => {
                    let sum_a = adj[a].get(&other).map_or(0, |g| g.sum);
                    let sum_b = adj[b].get(&other).map_or(0, |g| g.sum);
                    let new_sum = sum_a + sum_b;
                    if new_sum == 0 {
                        continue;
                    }
                    Agg {
                        max: 0,
                        sum: new_sum,
                    }
                }
            };
            updates.push((other, new_agg));
        }

        dsu.union(a, b); // both arguments are roots, so `a` becomes the root
        min_member[a] = min_member[a].min(min_member[b]);
        sizes[a] += sizes[b];
        let b_members = std::mem::take(&mut members[b]);
        members[a].extend(b_members);
        adj[a].clear();
        adj[b].clear();
        for &other in &neighbors {
            if let Some(map) = adj.get_mut(other) {
                map.remove(&a);
                map.remove(&b);
            }
        }
        for (other, new_agg) in updates {
            adj[a].insert(other, new_agg);
            adj[other].insert(a, new_agg);
            let key = linkage_key(linkage, new_agg.max, new_agg.sum);
            if key >= threshold as i64 {
                heap.push(Candidate {
                    weight: key,
                    a,
                    b: other,
                    rep_a: min_member[a].min(min_member[other]),
                    rep_b: min_member[a].max(min_member[other]),
                });
            }
        }
    }
}

/// Pass-1 greedy merge (component layer): max-linkage with cohesion-aware
/// acceptance. Candidate selection is the strongest pairwise edge; the union
/// is accepted only when the average linkage across ALL cross pairs is at
/// least [`COHESION_FRACTION`] of the max edge, OR the edge is
/// absolute-strong (>= [`SERVICE_THRESHOLD`]). Deterministic: on weight ties
/// the smallest canonical region pair wins.
#[cfg(test)]
// trace:exempt reason=unit-test
fn greedy_merge(dsu: &mut Dsu, w: &[Vec<i32>], n: usize, threshold: i32, cross_unit: &[Vec<bool>]) {
    let view = DenseMatrixView { w };
    agglomerate(dsu, &view, n, threshold, |i, j| {
        cross_unit
            .get(i)
            .and_then(|row| row.get(j))
            .copied()
            .unwrap_or(false)
    }, Linkage::Max);
}

/// Pass-2 (service) merge: sum-linkage. Pass 1's max-linkage already absorbed
/// every pair >= MERGE_THRESHOLD, so a component pair can only reach
/// SERVICE_THRESHOLD by *accumulated* cross evidence (e.g. four weak signals
/// of 3 each) — the "merged again at >= 12" step. The cross-unit constraint
/// still applies per region pair.
#[cfg(test)]
// trace:exempt reason=unit-test
fn greedy_merge_sum(
    dsu: &mut Dsu,
    w: &[Vec<i32>],
    n: usize,
    threshold: i32,
    cross_unit: &[Vec<bool>],
) {
    let view = DenseMatrixView { w };
    agglomerate(dsu, &view, n, threshold, |i, j| {
        cross_unit
            .get(i)
            .and_then(|row| row.get(j))
            .copied()
            .unwrap_or(false)
    }, Linkage::Sum);
}

/// Relationship-id prefix for hierarchy CONTAINS edges (kept distinct from
/// the component rel prefix so the two clears never cross).
const HIER_RELPREFIX: &str = "rel:hier:";

fn hier_rel(parts: &[&str]) -> String {
    let mut h = blake3::Hasher::new();
    for p in parts {
        h.update(p.as_bytes());
        h.update(b"|");
    }
    format!("{HIER_RELPREFIX}{}", &h.finalize().to_hex()[..12])
}

/// Short deterministic name for a SERVICE cluster with no single shared
/// deployment unit: longest common directory prefix of its member component
/// names, else the dominant top-level path segment (most members,
/// lexicographic tie-break), never a `+`-joined member path list. The id
/// input stays short and bounded; full membership lives in `attributes.members`.
// trace:exempt reason=internal-detail
fn service_fallback_name(members: &[usize], comps: &[scc_core::Entity]) -> String {
    let mut names: Vec<&str> = members.iter().map(|i| comps[*i].name.as_str()).collect();
    names.sort_unstable();
    let segs: Vec<Vec<&str>> = names.iter().map(|n| n.split('/').collect()).collect();
    let mut common: Vec<&str> = Vec::new();
    if let Some(first) = segs.first() {
        'outer: for (k, &seg) in first.iter().enumerate() {
            for other in segs.iter().skip(1) {
                if other.get(k) != Some(&seg) {
                    break 'outer;
                }
            }
            common.push(seg);
        }
    }
    if !common.is_empty() {
        return common.join("/");
    }
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for name in &names {
        if let Some(seg) = name.split('/').next() {
            *counts.entry(seg).or_insert(0) += 1;
        }
    }
    let mut best: Option<(&str, usize)> = None;
    for (seg, count) in counts {
        if best.is_none_or(|(bseg, bcount)| {
            count > bcount || (count == bcount && seg < bseg)
        }) {
            best = Some((seg, count));
        }
    }
    best.map(|(seg, _)| seg.to_string())
        .or_else(|| names.first().map(|n| (*n).to_string()))
        .unwrap_or_else(|| "service".to_string())
}

/// Pass-2 service compilation: components (pass-1 clusters) merge again by
/// sum-linkage at SERVICE_THRESHOLD into SERVICE containers. The flat
/// component list is untouched — services are extra entities of kind
/// SERVICE with CONTAINS edges to their member component ids. Idempotent:
/// stale SERVICE/SUBSYSTEM entities and hierarchy rels are cleared first.
// trace:v1 id=impl.scc.graph.compile-services work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
pub fn compile_services(
    store: &Store,
    comps: &[scc_core::Entity],
    component_weights: &SymmetricWeights,
    cross_unit: &CrossUnits,
    parent_per_comp: &BTreeMap<String, String>,
) -> Result<()> {
    clear_hierarchy(store)?;
    let n = comps.len();
    if n < 2 {
        return Ok(());
    }
    let mut dsu = Dsu::new(n);
    agglomerate(
        &mut dsu,
        component_weights,
        n,
        SERVICE_THRESHOLD,
        |i, j| cross_unit.is_cross(i, j),
        Linkage::Sum,
    );

    let mut unions: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for i in 0..n {
        unions.entry(dsu.find(i)).or_default().push(i);
    }
    let repo = &store.repo_id;
    let mut taken: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for members in unions.values() {
        if members.len() < 2 {
            continue;
        }
        // shared deployment unit -> the unit's name; else a short prefix name
        let dus: BTreeSet<&String> = members
            .iter()
            .filter_map(|i| parent_per_comp.get(comps[*i].name.as_str()))
            .collect();
        let base = if dus.len() == 1 {
            dus.into_iter().next().unwrap().clone()
        } else {
            service_fallback_name(members, comps)
        };
        let name = dedup_cluster_name(&taken, &base, &[]);
        taken.insert(name.clone(), Vec::new());
        let id = scc_core::entity_id(repo, kinds::SERVICE, &name);
        let mut e = scc_core::Entity::new(id.clone(), kinds::SERVICE, name.clone());
        e.attr("layer", json!(LAYER_SERVICE));
        let member_names: Vec<String> =
            members.iter().map(|i| comps[*i].name.clone()).collect();
        e.attr("members", json!(member_names));
        store.insert_entity(&e, &[])?;
        for m in members {
            // #19: same injective constructor as component entities —
            // a legacy entity_id here would point at an id no component has.
            let target = scc_core::component_id(repo, &comps[*m].name);
            let r = scc_core::Relationship::new(
                hier_rel(&["hier_contains", &id, &target]),
                id.clone(),
                scc_core::predicates::CONTAINS,
                target,
                scc_core::Provenance::Extracted,
            );
            store.insert_relationship(&r, "")?;
        }
    }
    Ok(())
}

/// Delete stale SUBSYSTEM/SERVICE entities and hierarchy CONTAINS edges so
/// a recompile never accumulates containers.
pub(crate) fn clear_hierarchy(store: &Store) -> Result<()> {
    for kind in [kinds::SUBSYSTEM, kinds::SERVICE] {
        let ids: Vec<String> = store
            .entities_by_kind(kind)?
            .into_iter()
            .map(|e| e.id)
            .collect();
        if !ids.is_empty() {
            store.delete_entities(&ids)?;
        }
    }
    let rows = store.all_relationships()?;
    let ids: Vec<String> = rows
        .into_iter()
        .filter(|r| r.id.starts_with(HIER_RELPREFIX))
        .map(|r| r.id)
        .collect();
    for id in ids {
        store.delete_relationship(&id)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use scc_core::{entity_id, kinds, predicates, symbol_id, Entity, Provenance, Relationship};
    use scc_store::Store;

    /// Insert a FILE entity plus CONTAINS edges to its symbols; returns the
    /// symbol ids. Mirrors the components.rs test helper.
    fn insert_file_with_symbols(
        store: &Store,
        path: &str,
        symbols: &[&str],
    ) -> Vec<String> {
        let repo = store.repo_id.clone();
        let file_id = entity_id(&repo, kinds::FILE, path);
        store
            .insert_entity(&Entity::new(file_id.clone(), kinds::FILE, path), &[path.into()])
            .unwrap();
        let mut sym_ids = Vec::new();
        for s in symbols {
            let sid = symbol_id(&repo, path, s);
            store
                .insert_entity(&Entity::new(sid.clone(), kinds::SYMBOL, *s), &[path.into()])
                .unwrap();
            store
                .insert_relationship(
                    &Relationship::new(
                        format!("rel:contains:{}:{s}", path.replace('/', "_")),
                        file_id.clone(),
                        predicates::CONTAINS,
                        sid.clone(),
                        Provenance::Extracted,
                    ),
                    path,
                )
                .unwrap();
            sym_ids.push(sid);
        }
        sym_ids
    }

    fn store_for() -> (Store, tempfile::TempDir) {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let store = Store::open(&tmp.path().join("scc.db"), &root).unwrap();
        (store, tmp)
    }

    fn compile(store: &Store) -> Vec<Entity> {
        let graph = RealityGraph::load(store).unwrap();
        crate::components::compile_components(&graph, store, &[], &[]).unwrap()
    }

    #[test]
    // trace:v1 id=test.scc.graph.same-name-clusters-dedupe verifies=REQ-SI-503JSBGP exercises=impl.scc.graph.compile-services
    fn same_name_clusters_in_different_trees_stay_distinct() {
        // #19 (spring-boot cold index): two DSU groups naturally named
        // `module` collapsed to one component id and panicked the
        // uniqueness assertion (`module` vs `module`). The build loop now
        // disambiguates: natural name wins, later duplicates take `~2`.
        let mk = |name: &str| ClusterComponent {
            name: name.to_string(),
            dirs: Vec::new(),
            boundary_kind: crate::components::BOUNDARY_CODE_REGION.to_string(),
            layer: LAYER_COMPONENT.to_string(),
            files: Vec::new(),
            member_regions: Vec::new(),
        };
        let mut comps = vec![mk("module"), mk("module"), mk("other")];
        assign_unique_cluster_names(&mut comps);
        let names: Vec<&str> = comps.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["module", "module~2", "other"]);
        // and the disambiguated names yield distinct injective ids
        let ids: Vec<String> = names
            .iter()
            .map(|n| scc_core::component_id("r", n))
            .collect();
        assert_ne!(ids[0], ids[1]);
    }

    #[test]
    // trace:exempt reason=unit-test
    fn flat_library_package_splits_into_unrelated_modules() {
        // Wave 13: a FLAT library package (workspace member whose direct
        // files are its modules — no subdirectories) is no longer an
        // indivisible atom. The region hierarchy starts one level below
        // the package dir: each direct module becomes its own region, and
        // package membership is only a +5 cohesion signal — below
        // MERGE_THRESHOLD — so modules with NO cross evidence stay split.
        let (store, _t) = store_for();
        let repo = store.repo_id.clone();
        let mut pkg = Entity::new(entity_id(&repo, kinds::PACKAGE, "src"), kinds::PACKAGE, "src");
        pkg.attr("path", serde_json::json!("src"));
        store
            .insert_entity(&pkg, &["src/core.py".into()])
            .unwrap();
        // three modules, NO cross calls / state / exports — the only
        // evidence between them is package containment (+5 < 6)
        let _ = insert_file_with_symbols(&store, "src/core.py", &["core_fn"]);
        let _ = insert_file_with_symbols(&store, "src/parser.py", &["parse_arg"]);
        let _ = insert_file_with_symbols(&store, "src/termui.py", &["render_line"]);

        let comps = compile(&store);
        let names: Vec<&str> = comps.iter().map(|c| c.name.as_str()).collect();
        for n in ["src/core.py", "src/parser.py", "src/termui.py"] {
            assert!(names.contains(&n), "module {n} split out: {names:?}");
        }
        assert!(
            !names.contains(&"src"),
            "no fused package blob: {names:?}"
        );
        // the split modules stay evidence-backed package components
        for n in ["src/core.py", "src/parser.py", "src/termui.py"] {
            let c = comps.iter().find(|c| c.name == n).unwrap();
            assert_eq!(
                c.attributes["boundary_kind"],
                serde_json::json!(crate::components::BOUNDARY_PACKAGE),
                "{n}"
            );
            assert_eq!(c.attributes["layer"], serde_json::json!(LAYER_COMPONENT), "{n}");
        }
    }

    #[test]
    // trace:exempt reason=unit-test
    fn single_link_chaining_is_blocked() {
        // Wave 13: four regions A-B-C-D with ONE strong edge (call+state
        // = 6) between consecutive regions only. Pure max-linkage would
        // collapse the whole chain into one component; the cohesion-aware
        // acceptance (avg >= 0.4 * max over ALL cross pairs) stops the
        // chain at the third link: {A,B,C} vs {D} has avg 6/3 = 2 < 2.4.
        let (store, _t) = store_for();
        let repo = store.repo_id.clone();
        let sa = insert_file_with_symbols(&store, "a/x.py", &["a_run"]);
        let sb = insert_file_with_symbols(&store, "b/x.py", &["b_run"]);
        let sc = insert_file_with_symbols(&store, "c/x.py", &["c_run"]);
        let sd = insert_file_with_symbols(&store, "d/x.py", &["d_run"]);
        // consecutive shared stores: a-b -> db1, b-c -> db2, c-d -> db3
        for (i, (syms, db)) in [
            ([sa[0].clone(), sb[0].clone()].to_vec(), "db1"),
            ([sb[0].clone(), sc[0].clone()].to_vec(), "db2"),
            ([sc[0].clone(), sd[0].clone()].to_vec(), "db3"),
        ]
        .into_iter()
        .enumerate()
        {
            let store_ent = entity_id(&repo, kinds::DATA_STORE, db);
            store
                .insert_entity(
                    &Entity::new(store_ent.clone(), kinds::DATA_STORE, db),
                    &["a/x.py".into()],
                )
                .unwrap();
            for (k, sym) in syms.iter().enumerate() {
                store
                    .insert_relationship(
                        &Relationship::new(
                            format!("rel:w:{i}:{k}"),
                            sym.clone(),
                            predicates::WRITES,
                            store_ent.clone(),
                            Provenance::Extracted,
                        ),
                        "a/x.py",
                    )
                    .unwrap();
            }
        }
        // one call per consecutive pair: each edge = 4 (state) + 2 (call)
        for (i, (from, to)) in [
            (sa[0].clone(), sb[0].clone()),
            (sb[0].clone(), sc[0].clone()),
            (sc[0].clone(), sd[0].clone()),
        ]
        .iter()
        .enumerate()
        {
            store
                .insert_relationship(
                    &Relationship::new(
                        format!("rel:call:{i}"),
                        from.clone(),
                        predicates::CALLS,
                        to.clone(),
                        Provenance::Extracted,
                    ),
                    "a/x.py",
                )
                .unwrap();
        }

        let comps = compile(&store);
        let names: Vec<&str> = comps.iter().map(|c| c.name.as_str()).collect();
        assert!(
            names.contains(&"a+b+c"),
            "the first three links cohere (avg 3 >= 2.4): {names:?}"
        );
        assert!(
            names.contains(&"d"),
            "the tail link must NOT chain on a single edge: {names:?}"
        );
        assert!(
            !names.contains(&"a+b+c+d"),
            "the chain must not collapse into one component: {names:?}"
        );
    }

    #[test]
    fn code_region_dir_splits_into_low_cohesion_modules() {
        // Two modules in the SAME top-level directory with no behavioral
        // evidence between them: the clusterer must SPLIT the dir into two
        // components (the longest-prefix assignment would have fused them
        // into one `src` blob).
        let (store, _t) = store_for();
        let repo = store.repo_id.clone();
        let _ = insert_file_with_symbols(&store, "src/checkout/cart.py", &["add_item"]);
        let _ = insert_file_with_symbols(&store, "src/pricing/tax.py", &["compute_tax"]);
        // no calls, no shared state, no shared exports — zero cross weight
        let _ = repo;

        let comps = compile(&store);
        let names: Vec<&str> = comps.iter().map(|c| c.name.as_str()).collect();
        assert!(
            names.contains(&"src/checkout"),
            "checkout module split out: {names:?}"
        );
        assert!(names.contains(&"src/pricing"), "pricing module split out: {names:?}");
        assert!(!names.contains(&"src"), "no fused src blob: {names:?}");
        assert!(names.contains(&"root"), "root shell stays: {names:?}");
        // both modules carry the code-region boundary (bare dirs)
        for n in ["src/checkout", "src/pricing"] {
            let c = comps.iter().find(|c| c.name == n).unwrap();
            assert_eq!(
                c.attributes["boundary_kind"],
                serde_json::json!(crate::components::BOUNDARY_CODE_REGION),
                "{n}"
            );
            assert_eq!(c.attributes["layer"], serde_json::json!(LAYER_CODE_REGION), "{n}");
        }
    }

    #[test]
    // trace:exempt reason=unit-test
    fn symmetric_weights_dense_fallback_matches_sparse() {
        let n = 80usize;
        let mut sw = SymmetricWeights::new(n);
        for i in 0..n {
            for j in (i + 1)..n {
                if (i + j) % 3 == 0 {
                    sw.add(i, j, (i + j) as i32);
                }
            }
        }
        sw.ensure_pairs_capacity(n * n);
        assert_eq!(sw.edge_count_upper_bound(), n * (n - 1) / 2);
        for i in 0..n {
            for j in (i + 1)..n {
                let expected = if (i + j) % 3 == 0 { (i + j) as i32 } else { 0 };
                assert_eq!(sw.get(i, j), expected, "{i},{j}");
                assert_eq!(sw.get(j, i), expected, "{j},{i}");
            }
        }
    }

    #[test]
    // trace:exempt reason=unit-test
    fn single_file_component_paths_do_not_panic() {
        let (store, _t) = store_for();
        let _ = insert_file_with_symbols(&store, "src/main.rs", &["main"]);
        let graph = RealityGraph::load(&store).unwrap();
        let declared = vec![ComponentCandidate::new(
            "app",
            vec!["src/main.rs".to_string()],
            crate::components::BOUNDARY_DECLARED,
        )];
        let regions = build_regions(&graph, &declared);
        assert!(regions.iter().any(|r| r.name == "app"), "{regions:?}");
        let code = vec![ComponentCandidate::new(
            "src/main.rs",
            vec!["src/main.rs".to_string()],
            crate::components::BOUNDARY_CODE_REGION,
        )];
        let regions = build_regions(&graph, &code);
        assert!(
            regions.iter().any(|r| r.name == "src/main.rs"),
            "{regions:?}"
        );
    }

    #[test]
    fn cross_dir_regions_merge_on_call_and_state_weight() {
        // Two modules in DIFFERENT directories with a call (+2) and shared
        // store writes (+4) = 6 >= MERGE_THRESHOLD: one component spanning
        // both dirs — behavior beats directory.
        let (store, _t) = store_for();
        let repo = store.repo_id.clone();
        let sa = insert_file_with_symbols(&store, "auth/session.py", &["create_session"]);
        let sb = insert_file_with_symbols(&store, "users/api.py", &["get_user"]);

        let db = entity_id(&repo, kinds::DATA_STORE, "db");
        store
            .insert_entity(&Entity::new(db.clone(), kinds::DATA_STORE, "db"), &["auth/session.py".into()])
            .unwrap();
        for (i, sym) in [sa[0].clone(), sb[0].clone()].iter().enumerate() {
            store
                .insert_relationship(
                    &Relationship::new(
                        format!("rel:w:{i}"),
                        sym.clone(),
                        predicates::WRITES,
                        db.clone(),
                        Provenance::Extracted,
                    ),
                    "auth/session.py",
                )
                .unwrap();
        }
        // create_session -> get_user (cross-dir semantic call)
        store
            .insert_relationship(
                &Relationship::new(
                    "rel:call",
                    sa[0].clone(),
                    predicates::CALLS,
                    sb[0].clone(),
                    Provenance::Extracted,
                ),
                "auth/session.py",
            )
            .unwrap();

        let comps = compile(&store);
        let names: Vec<&str> = comps.iter().map(|c| c.name.as_str()).collect();
        assert!(
            names.contains(&"auth+users"),
            "cross-dir merge into one component: {names:?}"
        );
        assert!(!names.contains(&"auth"), "no auth shell: {names:?}");
        assert!(!names.contains(&"users"), "no users shell: {names:?}");
        let merged = comps.iter().find(|c| c.name == "auth+users").unwrap();
        let paths = merged.attributes["implementation"]["paths"]
            .as_array()
            .unwrap();
        assert_eq!(
            paths,
            &vec![serde_json::json!("auth"), serde_json::json!("users")],
            "merged component keeps both dirs as priors"
        );
        assert_eq!(merged.attributes["layer"], serde_json::json!(LAYER_COMPONENT));
    }
    #[test]
    // trace:v1 id=test.scc.clustering.prod-test-split verifies=REQ-SCC-IR exercises=impl.scc.clustering.prod-test-split
    fn test_region_never_merges_into_production_region() {
        // #24: a test suite importing the code it verifies must not merge
        // into the production component — the call (+2) plus shared store
        // writes (+4) reach MERGE_THRESHOLD, but the one-way test->prod
        // coupling is the strongest signal two things are *different*.
        let (store, _t) = store_for();
        let repo = store.repo_id.clone();
        let sa = insert_file_with_symbols(&store, "src/app.py", &["create_app"]);
        let sb = insert_file_with_symbols(&store, "tests/test_app.py", &["test_app"]);
        let mut te = Entity::new(
            entity_id(&repo, kinds::TEST, "tests/test_app.py::test_app"),
            kinds::TEST,
            "test_app",
        );
        te.attr("file", serde_json::json!("tests/test_app.py"));
        store
            .insert_entity(&te, &["tests/test_app.py".into()])
            .unwrap();
        // shared store writes: app + test write the same store (+4)
        let db = entity_id(&repo, kinds::DATA_STORE, "db");
        store
            .insert_entity(&Entity::new(db.clone(), kinds::DATA_STORE, "db"), &["src/app.py".into()])
            .unwrap();
        for (i, sym) in [sa[0].clone(), sb[0].clone()].iter().enumerate() {
            store
                .insert_relationship(
                    &Relationship::new(
                        format!("rel:w:{i}"),
                        sym.clone(),
                        predicates::WRITES,
                        db.clone(),
                        Provenance::Extracted,
                    ),
                    "src/app.py",
                )
                .unwrap();
        }
        // test_app -> create_app (the suite imports its subject, +2)
        store
            .insert_relationship(
                &Relationship::new(
                    "rel:call",
                    sb[0].clone(),
                    predicates::CALLS,
                    sa[0].clone(),
                    Provenance::Extracted,
                ),
                "tests/test_app.py",
            )
            .unwrap();
        let comps = compile(&store);
        let names: Vec<&str> = comps.iter().map(|c| c.name.as_str()).collect();
        assert!(
            names.contains(&"src"),
            "production region stays its own component: {names:?}"
        );
        assert!(
            names.contains(&"tests"),
            "test region stays its own component: {names:?}"
        );
        assert!(
            !names.iter().any(|n| n.contains('+')),
            "no glued component despite weight 6: {names:?}"
        );
    }

    #[test]
    // trace:exempt reason=unit-test
    fn service_names_are_short_prefixes_not_joined_member_paths() {
        // #80: a service with no single shared deployment unit must not name
        // itself by joining member component paths with '+'.
        let (store, _t) = store_for();
        let repo = store.repo_id.clone();
        let names = [
            ".trace",
            "crates/scc-cli/Cargo.toml",
            "crates/scc-graph",
            "npm/cli",
            "root",
            "fixtures",
            "fixtures/ts-facts-service",
        ];
        let comps: Vec<Entity> = names
            .iter()
            .map(|name| {
                let e = Entity::new(scc_core::component_id(&repo, name), kinds::COMPONENT, *name);
                store.insert_entity(&e, &[]).unwrap();
                e
            })
            .collect();
        let mut w = SymmetricWeights::new(comps.len());
        for (a, b) in [
            (0, 1),
            (0, 2),
            (0, 3),
            (0, 4),
            (5, 6),
        ] {
            w.add(a, b, SERVICE_THRESHOLD);
        }
        let cross = CrossUnits::default();
        compile_services(&store, &comps, &w, &cross, &BTreeMap::new()).unwrap();

        let services = store.entities_by_kind(kinds::SERVICE).unwrap();
        let service_names: BTreeSet<&str> = services.iter().map(|e| e.name.as_str()).collect();
        assert!(
            service_names.contains("crates"),
            "dominant prefix: {service_names:?}"
        );
        assert!(
            service_names.contains("fixtures"),
            "common prefix: {service_names:?}"
        );
        assert!(
            services
                .iter()
                .all(|e| !e.name.contains('+') && e.name.len() <= 20),
            "short names only: {service_names:?}"
        );
        let crates = services.iter().find(|e| e.name == "crates").unwrap();
        assert_eq!(
            crates.attributes["members"].as_array().unwrap().len(),
            5,
            "full membership stays in attributes.members"
        );
    }

    #[test]
    // trace:exempt reason=unit-test
    fn service_name_collisions_get_a_deterministic_suffix() {
        // Two distinct service clusters deriving the same short prefix must
        // keep distinct ids instead of overwriting each other.
        let (store, _t) = store_for();
        let repo = store.repo_id.clone();
        let names = ["lib/a", "lib/b", "lib/c", "lib/d"];
        let comps: Vec<Entity> = names
            .iter()
            .map(|name| {
                let e = Entity::new(scc_core::component_id(&repo, name), kinds::COMPONENT, *name);
                store.insert_entity(&e, &[]).unwrap();
                e
            })
            .collect();
        let mut w = SymmetricWeights::new(comps.len());
        for (a, b) in [(0, 1), (2, 3)] {
            w.add(a, b, SERVICE_THRESHOLD);
        }
        let cross = CrossUnits::default();
        compile_services(&store, &comps, &w, &cross, &BTreeMap::new()).unwrap();
        let mut service_names: Vec<String> = store
            .entities_by_kind(kinds::SERVICE)
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        service_names.sort();
        assert_eq!(service_names, vec!["lib".to_string(), "lib~2".to_string()]);
    }

    #[test]
    fn library_architecture_comes_from_exports() {
        // A library whose modules share no calls: the public surface graph
        // (EXPORT entities + IMPLEMENTS hierarchy + LibrarySdk archetype
        // doubling) drives the merge. Three exported classes implementing
        // one exported interface across three modules -> one component.
        let (store, _t) = store_for();
        let repo = store.repo_id.clone();
        let si = insert_file_with_symbols(&store, "lib/contracts/base.py", &["iface"]);
        let sa = insert_file_with_symbols(&store, "lib/impl_a/a.py", &["ImplA"]);
        let sb = insert_file_with_symbols(&store, "lib/impl_b/b.py", &["ImplB"]);

        // exported interface + two exported implementations
        for (sym, name) in [
            (si[0].clone(), "iface"),
            (sa[0].clone(), "ImplA"),
            (sb[0].clone(), "ImplB"),
        ] {
            let exp = entity_id(&repo, kinds::EXPORT, name);
            store
                .insert_entity(&Entity::new(exp.clone(), kinds::EXPORT, name), &["lib/contracts/base.py".into()])
                .unwrap();
            store
                .insert_relationship(
                    &Relationship::new(
                        format!("rel:exp:{name}"),
                        sym.clone(),
                        predicates::EXPORTS,
                        exp,
                        Provenance::Extracted,
                    ),
                    "lib/contracts/base.py",
                )
                .unwrap();
        }
        // impls implement the exported interface (same facade target)
        for (i, sym) in [sa[0].clone(), sb[0].clone()].iter().enumerate() {
            store
                .insert_relationship(
                    &Relationship::new(
                        format!("rel:impl:{i}"),
                        sym.clone(),
                        predicates::IMPLEMENTS,
                        si[0].clone(),
                        Provenance::Extracted,
                    ),
                    "lib/impl_a/a.py",
                )
                .unwrap();
        }

        let comps = compile(&store);
        let names: Vec<&str> = comps.iter().map(|c| c.name.as_str()).collect();
        // 3 exports / 3 symbols = ratio 1.0 -> LibrarySdk -> public API
        // cohesion +8 per pair: all three modules merge into `lib`
        assert!(
            names.contains(&"lib"),
            "export-driven merge into one component: {names:?}"
        );
        assert!(!names.contains(&"lib/contracts"), "no contracts shell: {names:?}");
        assert!(!names.contains(&"lib/impl_a"), "no impl_a shell: {names:?}");
        assert!(!names.contains(&"lib/impl_b"), "no impl_b shell: {names:?}");
        assert!(names.contains(&"root"), "root shell stays: {names:?}");
        let lib = comps.iter().find(|c| c.name == "lib").unwrap();
        assert_eq!(lib.attributes["layer"], serde_json::json!(LAYER_COMPONENT));
    }

    /// Wave 11: two regions whose symbols are BOTH queue consumers (of
    /// DIFFERENT topics — no shared-topic event signal) cohere: cross-region
    /// call (2) + flow participation (3) + the invocation-surface cohesion
    /// signal (2) = 7 >= MERGE_THRESHOLD. The surface signal is decisive —
    /// without it the pair sits at 5 < 6 and stays split.
    #[test]
    // trace:exempt reason=unit-test
    fn queue_consumer_regions_cohere_on_surface_family() {
        let (store, _t) = store_for();
        let repo = store.repo_id.clone();
        let sa = insert_file_with_symbols(&store, "jobs-a/consumer.py", &["consume_a"]);
        let sb = insert_file_with_symbols(&store, "jobs-b/consumer.py", &["consume_b"]);
        for (i, (sym, topic)) in [
            (sa[0].clone(), "orders".to_string()),
            (sb[0].clone(), "shipments".to_string()),
        ]
        .iter()
        .enumerate()
        {
            let topic_id = entity_id(&repo, kinds::TOPIC, topic);
            store
                .insert_entity(
                    &Entity::new(topic_id.clone(), kinds::TOPIC, topic),
                    &["jobs-a/consumer.py".into()],
                )
                .unwrap();
            store
                .insert_relationship(
                    &Relationship::new(
                        format!("rel:sub:{i}"),
                        sym.clone(),
                        predicates::SUBSCRIBES,
                        topic_id,
                        Provenance::Extracted,
                    ),
                    "jobs-a/consumer.py",
                )
                .unwrap();
        }
        // one cross-region call: 2 (call) + 3 (flow — the queue surfaces
        // seed flows) = 5; the surface-family signal (+2) pushes to 7
        store
            .insert_relationship(
                &Relationship::new(
                    "rel:call",
                    sa[0].clone(),
                    predicates::CALLS,
                    sb[0].clone(),
                    Provenance::Extracted,
                ),
                "jobs-a/consumer.py",
            )
            .unwrap();

        let comps = compile(&store);
        let names: Vec<&str> = comps.iter().map(|c| c.name.as_str()).collect();
        assert!(
            names.contains(&"jobs-a+jobs-b"),
            "queue-consumer regions cohere into one component: {names:?}"
        );
        assert!(!names.contains(&"jobs-a"), "no jobs-a shell: {names:?}");
        assert!(!names.contains(&"jobs-b"), "no jobs-b shell: {names:?}");
    }

    #[test]
    fn deployment_unit_boundary_is_a_constraint() {
        // Two regions in DIFFERENT deployment units with call+state weight
        // 6 (>= MERGE_THRESHOLD but <= SERVICE_THRESHOLD): the constraint
        // blocks the merge — a split must respect deployment boundaries.
        let (store, _t) = store_for();
        let repo = store.repo_id.clone();
        let sa = insert_file_with_symbols(&store, "svc-a/worker.py", &["a_main"]);
        let sb = insert_file_with_symbols(&store, "svc-b/worker.py", &["b_main"]);

        for (name, ctx, file) in [
            ("du-a", "svc-a", "svc-a/worker.py"),
            ("du-b", "svc-b", "svc-b/worker.py"),
        ] {
            let mut du = Entity::new(entity_id(&repo, kinds::DEPLOYMENT_UNIT, name), kinds::DEPLOYMENT_UNIT, name);
            du.attr("build_context", serde_json::json!(ctx));
            store.insert_entity(&du, &[file.into()]).unwrap();
        }
        let db = entity_id(&repo, kinds::DATA_STORE, "db");
        store
            .insert_entity(&Entity::new(db.clone(), kinds::DATA_STORE, "db"), &["svc-a/worker.py".into()])
            .unwrap();
        for (i, sym) in [sa[0].clone(), sb[0].clone()].iter().enumerate() {
            store
                .insert_relationship(
                    &Relationship::new(
                        format!("rel:w:{i}"),
                        sym.clone(),
                        predicates::WRITES,
                        db.clone(),
                        Provenance::Extracted,
                    ),
                    "svc-a/worker.py",
                )
                .unwrap();
        }
        // one cross-unit call: 4 (state) + 2 (call) = 6 — blocked
        store
            .insert_relationship(
                &Relationship::new(
                    "rel:call",
                    sa[0].clone(),
                    predicates::CALLS,
                    sb[0].clone(),
                    Provenance::Extracted,
                ),
                "svc-a/worker.py",
            )
            .unwrap();

        let comps = compile(&store);
        let names: Vec<&str> = comps.iter().map(|c| c.name.as_str()).collect();
        assert!(
            names.contains(&"du-a") && names.contains(&"du-b"),
            "cross-unit weight 6 must NOT merge: {names:?}"
        );
        assert!(
            !names.iter().any(|n| n.contains('+')),
            "no cross-unit merge at 6: {names:?}"
        );
        // each unit member carries the unit as parent (deployment-unit
        // candidate names are the unit names)
        for n in ["du-a", "du-b"] {
            let c = comps.iter().find(|c| c.name == n).unwrap();
            assert_eq!(c.attributes["parent"].as_str().unwrap(), n, "{n}");
        }

        // ---- escalate to >12: four more cross-unit calls (2 each) make
        // the pair weight 4(state) + 10(five calls) = 14 > 12: the merge
        // is now ALLOWED and produces one cross-unit component ----
        for i in 0..4 {
            store
                .insert_relationship(
                    &Relationship::new(
                        format!("rel:call2:{i}"),
                        sa[0].clone(),
                        predicates::CALLS,
                        sb[0].clone(),
                        Provenance::Extracted,
                    ),
                    "svc-a/worker.py",
                )
                .unwrap();
        }
        let comps2 = compile(&store);
        let names2: Vec<&str> = comps2.iter().map(|c| c.name.as_str()).collect();
        assert!(
            names2.iter().any(|n| n.contains('+')),
            "cross-unit weight >12 merges: {names2:?}"
        );
    }

    #[test]
    fn archetype_prior_makes_cli_command_regions_cohere() {
        // CLI archetype: two command regions whose combined call+flow
        // weight (5) stays below the threshold — the CLI command prior
        // (+2) pushes them over 6, so command-region files cohere.
        let (store, _t) = store_for();
        let sa = insert_file_with_symbols(&store, "cmd/serve/serve.go", &["serve_root"]);
        let sb = insert_file_with_symbols(&store, "cmd/version/version.go", &["version_root"]);

        // cli-subcommand entrypoints + file attr on both (cli boundary +
        // Cli archetype + prior trait)
        for (sym, file) in [(sa[0].clone(), "cmd/serve/serve.go"), (sb[0].clone(), "cmd/version/version.go")] {
            let mut e = store.get_entity(&sym).unwrap().unwrap();
            e.attributes.insert("entrypoints".into(), serde_json::json!(["cli-subcommand"]));
            e.attributes.insert("file".into(), serde_json::json!(file));
            store.insert_entity(&e, &[file.into()]).unwrap();
        }
        // one cross-region call: 2 (call) + 3 (flow participation — the
        // cli entrypoints seed flows) = 5 < 6 without the prior
        store
            .insert_relationship(
                &Relationship::new(
                    "rel:call",
                    sa[0].clone(),
                    predicates::CALLS,
                    sb[0].clone(),
                    Provenance::Extracted,
                ),
                "cmd/serve/serve.go",
            )
            .unwrap();

        let comps = compile(&store);
        let names: Vec<&str> = comps.iter().map(|c| c.name.as_str()).collect();
        // LCP("cmd/serve", "cmd/version") = "cmd" — the merged commands
        // component
        assert!(
            names.contains(&"cmd"),
            "cli command regions cohere into one component: {names:?}"
        );
        assert!(!names.contains(&"cmd/serve"), "no serve shell: {names:?}");
        assert!(!names.contains(&"cmd/version"), "no version shell: {names:?}");
        let cmd = comps.iter().find(|c| c.name == "cmd").unwrap();
        assert_eq!(
            cmd.attributes["boundary_kind"],
            serde_json::json!(crate::components::BOUNDARY_CLI),
            "merged cli regions keep the cli boundary"
        );
    }










    #[test]
    fn clustering_is_deterministic() {
        // Same graph compiled twice -> identical component names, layers,
        // parents, boundary kinds, and clustering scores.
        let (store, _t) = store_for();
        let repo = store.repo_id.clone();
        let sa = insert_file_with_symbols(&store, "auth/session.py", &["create_session"]);
        let sb = insert_file_with_symbols(&store, "users/api.py", &["get_user"]);
        let _ = insert_file_with_symbols(&store, "billing/invoice.py", &["make_invoice"]);
        let db = entity_id(&repo, kinds::DATA_STORE, "db");
        store
            .insert_entity(&Entity::new(db.clone(), kinds::DATA_STORE, "db"), &["auth/session.py".into()])
            .unwrap();
        for (i, sym) in [sa[0].clone(), sb[0].clone()].iter().enumerate() {
            store
                .insert_relationship(
                    &Relationship::new(
                        format!("rel:w:{i}"),
                        sym.clone(),
                        predicates::WRITES,
                        db.clone(),
                        Provenance::Extracted,
                    ),
                    "auth/session.py",
                )
                .unwrap();
        }
        store
            .insert_relationship(
                &Relationship::new(
                    "rel:call",
                    sa[0].clone(),
                    predicates::CALLS,
                    sb[0].clone(),
                    Provenance::Extracted,
                ),
                "auth/session.py",
            )
            .unwrap();

        let c1 = compile(&store);
        let c2 = compile(&store);
        assert_eq!(c1.len(), c2.len());
        for (a, b) in c1.iter().zip(c2.iter()) {
            assert_eq!(a.name, b.name);
            assert_eq!(a.attributes.get("layer"), b.attributes.get("layer"), "{}", a.name);
            assert_eq!(a.attributes.get("parent"), b.attributes.get("parent"), "{}", a.name);
            assert_eq!(
                a.attributes.get("boundary_kind"),
                b.attributes.get("boundary_kind"),
                "{}",
                a.name
            );
            assert_eq!(
                a.attributes.get("clustering_score"),
                b.attributes.get("clustering_score"),
                "{}",
                a.name
            );
        }
        // the merged auth+users component appears in both runs
        assert!(c1.iter().any(|c| c.name == "auth+users"));
        assert!(c2.iter().any(|c| c.name == "auth+users"));
    }
}

/// Equivalence + scaling guards for the incremental merge (#21).
///
/// The incremental [`agglomerate`] must reproduce the predecessor's greedy
/// result exactly — same candidate, same acceptance, same tie-break — while
/// replacing its `O(n^5)` matrix rescans. The predecessor is kept here as a
/// reference oracle and compared on randomized matrices whose small weight
/// alphabet forces the tie-break onto trial.
#[cfg(test)]
mod merge_equivalence {
    use super::*;

    fn ref_cluster_weight(
        w: &[Vec<i32>],
        dsu: &mut Dsu,
        a: usize,
        b: usize,
        cross_unit: &[Vec<bool>],
    ) -> i32 {
        let (ra, rb) = (dsu.find(a), dsu.find(b));
        let mut m = 0;
        for (i, row) in w.iter().enumerate() {
            if dsu.find(i) != ra {
                continue;
            }
            for (j, cell) in row.iter().enumerate() {
                if dsu.find(j) != rb {
                    continue;
                }
                let cell = if cross_unit[i][j] && *cell <= SERVICE_THRESHOLD {
                    0
                } else {
                    *cell
                };
                m = m.max(cell);
            }
        }
        m
    }

    fn ref_cluster_avg(
        w: &[Vec<i32>],
        dsu: &mut Dsu,
        a: usize,
        b: usize,
        cross_unit: &[Vec<bool>],
    ) -> f64 {
        let (ra, rb) = (dsu.find(a), dsu.find(b));
        let mut sum = 0i64;
        let mut count = 0i64;
        for (i, row) in w.iter().enumerate() {
            if dsu.find(i) != ra {
                continue;
            }
            for (j, cell) in row.iter().enumerate() {
                if dsu.find(j) != rb {
                    continue;
                }
                let cell = if cross_unit[i][j] && *cell <= SERVICE_THRESHOLD {
                    0
                } else {
                    *cell
                };
                sum += cell as i64;
                count += 1;
            }
        }
        if count == 0 {
            return 0.0;
        }
        sum as f64 / count as f64
    }

    fn ref_greedy_merge(
        dsu: &mut Dsu,
        w: &[Vec<i32>],
        n: usize,
        threshold: i32,
        cross_unit: &[Vec<bool>],
    ) {
        loop {
            let mut best: Option<(i32, usize, usize)> = None;
            for i in 0..n {
                for j in (i + 1)..n {
                    if dsu.find(i) == dsu.find(j) {
                        continue;
                    }
                    let wi = ref_cluster_weight(w, dsu, i, j, cross_unit);
                    if wi < threshold {
                        continue;
                    }
                    let accepted = wi >= SERVICE_THRESHOLD
                        || ref_cluster_avg(w, dsu, i, j, cross_unit)
                            >= COHESION_FRACTION * wi as f64;
                    if !accepted {
                        continue;
                    }
                    match best {
                        Some((bw, bi, bj)) => {
                            if wi > bw || (wi == bw && (i < bi || (i == bi && j < bj))) {
                                best = Some((wi, i, j));
                            }
                        }
                        None => best = Some((wi, i, j)),
                    }
                }
            }
            match best {
                Some((_, i, j)) => dsu.union(i, j),
                _ => break,
            }
        }
    }

    fn ref_cluster_weight_sum(
        w: &[Vec<i32>],
        dsu: &mut Dsu,
        a: usize,
        b: usize,
        cross_unit: &[Vec<bool>],
    ) -> i32 {
        let (ra, rb) = (dsu.find(a), dsu.find(b));
        let mut sum = 0;
        for (i, row) in w.iter().enumerate() {
            if dsu.find(i) != ra {
                continue;
            }
            for (j, cell) in row.iter().enumerate() {
                if dsu.find(j) != rb {
                    continue;
                }
                if cross_unit[i][j] && *cell <= SERVICE_THRESHOLD {
                    continue;
                }
                sum += *cell;
            }
        }
        sum
    }

    fn ref_greedy_merge_sum(
        dsu: &mut Dsu,
        w: &[Vec<i32>],
        n: usize,
        threshold: i32,
        cross_unit: &[Vec<bool>],
    ) {
        loop {
            let mut best: Option<(i32, usize, usize)> = None;
            for i in 0..n {
                for j in (i + 1)..n {
                    if dsu.find(i) == dsu.find(j) {
                        continue;
                    }
                    let wi = ref_cluster_weight_sum(w, dsu, i, j, cross_unit);
                    match best {
                        Some((bw, bi, bj)) => {
                            if wi > bw || (wi == bw && (i < bi || (i == bi && j < bj))) {
                                best = Some((wi, i, j));
                            }
                        }
                        None => best = Some((wi, i, j)),
                    }
                }
            }
            match best {
                Some((wi, i, j)) if wi >= threshold => dsu.union(i, j),
                _ => break,
            }
        }
    }

    fn partition(dsu: &mut Dsu, n: usize) -> BTreeSet<Vec<usize>> {
        let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for i in 0..n {
            groups.entry(dsu.find(i)).or_default().push(i);
        }
        groups
            .into_values()
            .map(|mut v| {
                v.sort();
                v
            })
            .collect()
    }

    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 33
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
        /// Iterator of `count` draws in `[0, alphabet)` — lets matrix fills
        /// consume draws positionally instead of indexing with ranges.
        fn take(&mut self, count: usize, alphabet: u64) -> Vec<i32> {
            std::iter::from_fn(|| Some(self.below(alphabet) as i32))
                .take(count)
                .collect()
        }
    }

    /// Symmetric weight matrix from one flat draw stream: fill row-major,
    /// then fold in the transpose. All walks are iterator-based, so no
    /// range-index lint fires in test scaffolding.
    fn draw_symmetric(n: usize, rng: &mut Lcg, alphabet: u64) -> Vec<Vec<i32>> {
        let mut stream = rng.take(n * n, alphabet).into_iter();
        let mut w = vec![vec![0i32; n]; n];
        for row in w.iter_mut() {
            for cell in row.iter_mut() {
                *cell = stream.next().unwrap_or(0);
            }
        }
        // Fold in the transpose upper-triangle-first: collect the pairs,
        // then assign, so no indexing lint fires.
        let pairs: Vec<(usize, usize, i32, i32)> = w
            .iter()
            .enumerate()
            .flat_map(|(i, row)| {
                row.iter()
                    .enumerate()
                    .skip(i + 1)
                    .map(move |(j, &a)| (i, j, a))
            })
            .map(|(i, j, a)| {
                let b = w.get(j).and_then(|r| r.get(i)).copied().unwrap_or(0);
                (i, j, a, b)
            })
            .collect();
        for (i, j, a, b) in pairs {
            let v = (a + b) / 2;
            w[i][j] = v;
            w[j][i] = v;
        }
        w
    }

    /// Symmetric cross-unit mask from one flat flag stream: fill row-major
    /// from the draws, then OR-fold the transpose so the mask is symmetric.
    fn draw_cross(n: usize, rng: &mut Lcg) -> Vec<Vec<bool>> {
        let mut stream = rng.take(n * n, 4).into_iter();
        let mut cross = vec![vec![false; n]; n];
        for row in cross.iter_mut() {
            for cell in row.iter_mut() {
                *cell = stream.next().unwrap_or(1) == 0;
            }
        }
        let cols: Vec<Vec<bool>> = cross
            .iter()
            .enumerate()
            .map(|(i, row)| {
                row.iter()
                    .enumerate()
                    .map(|(j, &v)| v || cross.get(j).and_then(|r| r.get(i)).copied().unwrap_or(false))
                    .collect()
            })
            .collect();
        cols
    }

    #[test]
    fn incremental_merge_matches_recomputing_reference() {
        let mut rng = Lcg(0x5eed);
        for case in 0..400 {
            let n = 2 + (rng.below(12) as usize);
            // Small weight alphabet forces ties, putting the canonical-pair
            // tie-break on trial too.
            let w = draw_symmetric(n, &mut rng, 8);
            let cross = draw_cross(n, &mut rng);

            let mut d_ref = Dsu::new(n);
            ref_greedy_merge(&mut d_ref, &w, n, MERGE_THRESHOLD, &cross);
            let mut d_new = Dsu::new(n);
            greedy_merge(&mut d_new, &w, n, MERGE_THRESHOLD, &cross);
            assert_eq!(
                partition(&mut d_ref, n),
                partition(&mut d_new, n),
                "max-linkage divergence on case {case} (n={n})"
            );

            let mut s_ref = Dsu::new(n);
            ref_greedy_merge_sum(&mut s_ref, &w, n, SERVICE_THRESHOLD, &cross);
            let mut s_new = Dsu::new(n);
            greedy_merge_sum(&mut s_new, &w, n, SERVICE_THRESHOLD, &cross);
            assert_eq!(
                partition(&mut s_ref, n),
                partition(&mut s_new, n),
                "sum-linkage divergence on case {case} (n={n})"
            );
        }
    }

    #[test]
    fn merge_scales_to_thousands_of_regions() {
        // The predecessor rescanned the whole matrix per candidate pair
        // (O(n^5)) — this guard fails loudly if that shape returns. n=1200
        // dense regions with live merges: the incremental pass is O(n^2 log n).
        // Measured here (dev profile): incremental n=1200 ~1.4s; predecessor
        // n=64 ~0.47s and n=300 runs minutes (see the ignored
        // `predecessor_merge_timing_reference` below).
        let n = 1200usize;
        let mut rng = Lcg(7);
        let w = draw_symmetric(n, &mut rng, 10);
        let cross = vec![vec![false; n]; n];
        let mut dsu = Dsu::new(n);
        let start = std::time::Instant::now();
        greedy_merge(&mut dsu, &w, n, 4, &cross);
        let elapsed = start.elapsed();
        eprintln!("clustering merge n={n}: {elapsed:?}");
        assert!(
            elapsed < std::time::Duration::from_secs(60),
            "incremental merge took {elapsed:?}"
        );
    }

    /// Predecessor timing on a small matrix: the same `ref_greedy_merge` the
    /// equivalence test verifies against. n=64 keeps the suite fast while the
    /// O(n^5) shape stays measurable (n=300 already takes minutes).
    #[test]
    #[ignore]
    fn predecessor_merge_timing_reference() {
        let n = 64usize;
        let mut rng = Lcg(7);
        let w = draw_symmetric(n, &mut rng, 10);
        let cross = vec![vec![false; n]; n];
        let mut dsu = Dsu::new(n);
        let start = std::time::Instant::now();
        ref_greedy_merge(&mut dsu, &w, n, 4, &cross);
        let elapsed = start.elapsed();
        eprintln!("predecessor merge n={n}: {elapsed:?}");
    }
}
