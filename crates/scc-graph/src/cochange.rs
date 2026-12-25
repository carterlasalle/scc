//! Git co-change signal (SCC-046): files that are frequently changed in the
//! same commit are a structural coupling signal. `cochange_pairs` extracts
//! the signal from `git log --name-only`; `enrich_components` annotates store
//! components with a `cochange` attribute.
//!
//! Design notes:
//! - Determinism is the contract: pairs are canonicalized to lexicographic
//!   order and the result is sorted by (commits desc, a, b).
//! - `.scc/` state files and lockfiles never participate in pairing.
//! - Co-change is an enrichment signal only: `enrich_components` adds the
//!   `cochange` attribute without ever changing component assignment.
//!   Merging components based on co-change is a future tuning step.

use scc_store::Store;
use serde_json::json;
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::process::Command;

/// Default minimum shared commits for a pair to count as co-change signal
/// (one shared commit is weak; two or more indicate repeated coupling).
/// Used by the compilation pipeline for both clustering and enrichment.
pub const COCHANGE_MIN_COMMITS: u32 = 2;

/// Cap on files per commit: commits touching more than this many files are
/// skipped entirely — formatting, vendor, and mass-rename commits are
/// pairing noise, and pairing them is O(k²) (a 4,600-file commit would
/// generate ~10.6M inserts).
pub const COCHANGE_MAX_FILES: usize = 500;

/// Meta key prefix for the HEAD-keyed pair cache. The full key is
/// `cochange:<git HEAD>` (or `cochange:nogit` when git is unavailable).
/// Cache use is a pure cache of a deterministic computation — it never
/// bumps a model epoch.
pub const COCHANGE_CACHE_PREFIX: &str = "cochange:";

/// One co-changed file pair.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CochangePair {
    /// Lexicographically smaller file (repo-relative).
    pub a: String,
    /// Lexicographically larger file (repo-relative).
    pub b: String,
    /// Number of commits that touched both files.
    pub commits: u32,
}

/// Cap on history scanned for co-change pairs: newest commits only, so a
/// long history cannot make indexing unbounded.
pub const COCHANGE_MAX_COMMITS: usize = 5000;

/// Machine-readable result of a co-change history scan, including the
/// completeness signal when history beyond `COCHANGE_MAX_COMMITS` is omitted.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CochangeHistory {
    pub pairs: Vec<CochangePair>,
    /// True when commits older than `max_commits` were omitted.
    pub truncated: bool,
    /// Number of newest commits included in this scan (`<= max_commits`).
    pub scanned_commits: usize,
    /// History cap for this scan.
    #[serde(default = "default_max_commits")]
    pub max_commits: usize,
}

fn default_max_commits() -> usize {
    COCHANGE_MAX_COMMITS
}

impl Default for CochangeHistory {
    fn default() -> Self {
        Self {
            pairs: Vec::new(),
            truncated: false,
            scanned_commits: 0,
            max_commits: COCHANGE_MAX_COMMITS,
        }
    }
}

/// Extract co-change pairs from the git history of `root`, returning the
/// completeness metadata alongside the pairs. Pairs with fewer than
/// `min_commits` shared commits are filtered out. Not a git repository (or
/// git unavailable) yields `Ok(empty)`. Deterministic: sorted by commits
/// descending, then `a`, then `b`.
// trace:v1 id=impl.scc-graph.cochange-history work=WORK-SCC-004 satisfies=REQ-SCC-IR
pub fn cochange_history(root: &Path, min_commits: u32) -> Result<CochangeHistory, String> {
    if !root.is_dir() {
        return Ok(CochangeHistory::default());
    }
    let Some(head) = head_commit(root) else {
        return Ok(CochangeHistory::default());
    };
    cochange_history_at(root, &head, min_commits, COCHANGE_MAX_COMMITS)
}

/// Extract co-change pairs from the git history of `root` via
/// `git log --max-count=N -z --name-only --pretty=format:%H`. Pairs with
/// fewer than `min_commits` shared commits are filtered out. Not a git
/// repository (or git unavailable) yields `Ok(empty)`. Deterministic: sorted
/// by commits descending, then `a`, then `b`.
// trace:v1 id=impl.scc-graph.cochange-pairs work=WORK-SCC-004 satisfies=REQ-SCC-IR
pub fn cochange_pairs(root: &Path, min_commits: u32) -> Result<Vec<CochangePair>, String> {
    cochange_history(root, min_commits).map(|history| history.pairs)
}

fn head_commit(root: &Path) -> Option<String> {
    if !root.is_dir() {
        return None;
    }
    let out = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(root)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let head = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if head.is_empty() {
        None
    } else {
        Some(head)
    }
}

fn cochange_history_at(
    root: &Path,
    head: &str,
    min_commits: u32,
    max_commits: usize,
) -> Result<CochangeHistory, String> {
    if !root.is_dir() {
        return Ok(CochangeHistory {
            max_commits,
            ..Default::default()
        });
    }
    let fetch_count = (max_commits + 1).to_string();
    let out = Command::new("git")
        .args([
            "log",
            "-z",
            "--name-only",
            "--pretty=format:%x1eCOMMIT%x1e%H",
            "--max-count",
            fetch_count.as_str(),
            head,
        ])
        .current_dir(root)
        .output()
        .map_err(|e| format!("git log failed: {e}"))?;
    if !out.status.success() {
        // not a git repository (or git unavailable) — no signal
        return Ok(CochangeHistory {
            max_commits,
            ..Default::default()
        });
    }

    let mut history = CochangeHistory {
        max_commits,
        ..Default::default()
    };
    let mut files: HashSet<String> = HashSet::new();
    let mut counts: BTreeMap<(String, String), u32> = BTreeMap::new();
    let mut in_commit = false;
    for token in out.stdout.split(|&b| b == 0) {
        if token.is_empty() {
            continue;
        }
        if let Some(header) = parse_commit_marker(token) {
            if in_commit {
                record_commit(&files, &mut counts);
                files.clear();
                in_commit = false;
            }
            if history.scanned_commits >= max_commits {
                history.truncated = true;
                break;
            }
            history.scanned_commits += 1;
            in_commit = true;
            // The first path follows the hash on a newline; later paths are
            // separate NUL tokens.
            let first = &token[header..];
            let first = first.strip_prefix(b"\n").unwrap_or(first);
            if !first.is_empty() {
                add_path_token(&mut files, first);
            }
            continue;
        }
        if in_commit {
            add_path_token(&mut files, token);
        }
    }
    if in_commit {
        record_commit(&files, &mut counts);
    }

    let mut pairs: Vec<CochangePair> = counts
        .into_iter()
        .filter(|((_, _), n)| *n >= min_commits)
        .map(|((a, b), n)| CochangePair { a, b, commits: n })
        .collect();
    pairs.sort_by(|x, y| {
        y.commits
            .cmp(&x.commits)
            .then_with(|| x.a.cmp(&y.a))
            .then_with(|| x.b.cmp(&y.b))
    });
    history.pairs = pairs;
    Ok(history)
}

fn add_path_token(files: &mut HashSet<String>, token: &[u8]) {
    let path = String::from_utf8_lossy(token);
    if !path.is_empty() && !is_skip_path(&path) {
        files.insert(path.into_owned());
    }
}

/// The repo's current git HEAD, or `"nogit"` when git is unavailable, the
/// dir is missing, or the repo has no HEAD (fresh `git init`). The HEAD is
/// the natural cache key: pairs change exactly when history changes, and
/// HEAD moves invalidate the cache automatically.
pub fn cache_key(root: &Path) -> String {
    head_commit(root).unwrap_or_else(|| "nogit".to_string())
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum CachedCochange {
    History(CochangeHistory),
    Pairs(Vec<CochangePair>),
}

fn decode_cached_history(raw: &str) -> Option<CochangeHistory> {
    match serde_json::from_str::<CachedCochange>(raw).ok()? {
        CachedCochange::History(history) => Some(history),
        CachedCochange::Pairs(pairs) => Some(CochangeHistory {
            pairs,
            ..Default::default()
        }),
    }
}

/// Pairs cached in the store under `key` (full meta key, e.g.
/// `cochange:<HEAD>`). `None` on miss or corrupt JSON — a corrupt cache is
/// recomputed, never fatal.
pub fn cached_pairs(store: &Store, key: &str) -> Option<Vec<CochangePair>> {
    let raw = store.meta_get(key).ok().flatten()?;
    decode_cached_history(&raw).map(|history| history.pairs)
}

/// Complete co-change history for the store's repo, served from the
/// HEAD-keyed store cache when present. On a cache miss, computes fresh
/// (with the per-commit caps and completeness metadata applied) and
/// persists the result under `cochange:<HEAD>` — the second
/// `scc index`/`scc atlas` run at the same HEAD skips the git pass entirely.
/// HEAD is resolved once and used for both the cache key and the history
/// scan, so a concurrent HEAD move cannot store one commit's history under
/// another commit's key. Pruning old cache keys is best-effort and never
/// hides computed results. Non-fatal like `cochange_pairs`: no git repo or
/// git failure yields empty history.
pub fn cached_cochange_history(store: &Store) -> Result<CochangeHistory, String> {
    let head = head_commit(&store.root);
    let key = format!(
        "{COCHANGE_CACHE_PREFIX}{}",
        head.as_deref().unwrap_or("nogit")
    );
    if let Some(raw) = store.meta_get(&key).ok().flatten() {
        if let Some(history) = decode_cached_history(&raw) {
            let _ = store.meta_prune_prefix(COCHANGE_CACHE_PREFIX, &key);
            return Ok(history);
        }
    }
    let history = match head {
        Some(head) => cochange_history_at(
            &store.root,
            &head,
            COCHANGE_MIN_COMMITS,
            COCHANGE_MAX_COMMITS,
        )?,
        None => CochangeHistory::default(),
    };
    if let Ok(raw) = serde_json::to_string(&history) {
        let _ = store.meta_set(&key, &raw);
    }
    let _ = store.meta_prune_prefix(COCHANGE_CACHE_PREFIX, &key);
    Ok(history)
}

/// Co-change pairs for the store's repo, served from the HEAD-keyed store
/// cache when present. On a cache miss, computes fresh (with the per-commit
/// caps applied) and persists the result under `cochange:<HEAD>` — the
/// second `scc index`/`scc atlas` run at the same HEAD skips the git pass
/// entirely. Non-fatal like `cochange_pairs`: no git repo or git failure
/// yields empty pairs.
pub fn cached_cochange_pairs(store: &Store) -> Result<Vec<CochangePair>, String> {
    cached_cochange_history(store).map(|history| history.pairs)
}

/// Annotate each store component whose implementation paths contain BOTH
/// sides of a co-change pair with a `cochange` attribute:
/// `{pairs: ["a <-> b ×N", ...], top: N}` (top 5 pairs by commit count).
/// The synthetic `root` component matches top-level files (no `/`),
/// mirroring `components::component_for_path`.
///
/// Co-change is an enrichment signal only: component assignment (the
/// `implementation` attribute) is never modified; merging components based
/// on co-change is a future tuning step. Returns the number of components
/// annotated.
pub fn enrich_components(store: &Store, pairs: &[CochangePair]) -> Result<usize, String> {
    enrich_components_with_metadata(store, pairs, None)
}

/// Enrich components and include the co-change history completeness signal
/// in each annotated component's `cochange` attribute.
pub fn enrich_components_with_history(
    store: &Store,
    history: &CochangeHistory,
) -> Result<usize, String> {
    enrich_components_with_metadata(store, &history.pairs, Some(history))
}

fn enrich_components_with_metadata(
    store: &Store,
    pairs: &[CochangePair],
    history: Option<&CochangeHistory>,
) -> Result<usize, String> {
    let mut comps = store.components().map_err(|e| e.to_string())?;
    let mut changed = 0usize;
    for comp in &mut comps {
        let paths: Vec<&str> = comp
            .attributes
            .get("implementation")
            .and_then(|v| v.get("paths"))
            .and_then(|v| v.as_array())
            .and_then(|arr| arr.iter().map(|p| p.as_str()).collect::<Option<Vec<&str>>>())
            .unwrap_or_default();
        let mut matched: Vec<&CochangePair> = pairs
            .iter()
            .filter(|p| file_in_paths(&p.a, &paths) && file_in_paths(&p.b, &paths))
            .collect();
        if matched.is_empty() {
            continue;
        }
        matched.sort_by(|x, y| {
            y.commits
                .cmp(&x.commits)
                .then_with(|| x.a.cmp(&y.a))
                .then_with(|| x.b.cmp(&y.b))
        });
        let top = matched[0].commits;
        let rendered: Vec<serde_json::Value> = matched
            .iter()
            .take(5)
            .map(|p| json!(format!("{} <-> {} ×{}", p.a, p.b, p.commits)))
            .collect();
        let mut attr = json!({"pairs": rendered, "top": top});
        if let Some(history) = history {
            attr["truncated"] = json!(history.truncated);
            attr["scanned_commits"] = json!(history.scanned_commits);
            attr["max_commits"] = json!(history.max_commits);
        }
        comp.attributes.insert("cochange".to_string(), attr);
        changed += 1;
    }
    if changed > 0 {
        store.replace_components(&comps).map_err(|e| e.to_string())?;
    }
    Ok(changed)
}

/// Count every unordered pair of distinct files changed together in one
/// commit. Pairs are canonicalized to lexicographic order so (a, b) and
/// (b, a) collapse into a single counter.
///
/// Pathological commits are skipped: fewer than 2 files form no pair, and
/// commits touching more than `COCHANGE_MAX_FILES` files (formatting,
/// vendor, mass-rename noise) are dropped entirely — pairing them is O(k²)
/// and the signal is garbage.
fn record_commit(files: &HashSet<String>, counts: &mut BTreeMap<(String, String), u32>) {
    if files.len() < 2 || files.len() > COCHANGE_MAX_FILES {
        return;
    }
    let mut list: Vec<&String> = files.iter().collect();
    list.sort();
    for (i, a) in list.iter().enumerate() {
        for b in list.iter().skip(i + 1) {
            *counts.entry(((*a).clone(), (*b).clone())).or_insert(0) += 1;
        }
    }
}

const COMMIT_MARKER: &[u8] = b"\x1eCOMMIT\x1e";

/// If `token` starts with the explicit commit-record marker followed by a
/// valid SHA-1/SHA-256 and end/newline, return the byte offset where the
/// path section begins (after the marker and hash). Path tokens — including
/// 40/64-hex filenames — never start with the marker, so they cannot be
/// mistaken for commit headers.
fn parse_commit_marker(token: &[u8]) -> Option<usize> {
    let after_marker = token.strip_prefix(COMMIT_MARKER)?;
    for len in [64usize, 40] {
        if after_marker.len() >= len
            && after_marker[..len].iter().all(|b| b.is_ascii_hexdigit())
            && (after_marker.len() == len || after_marker[len] == b'\n')
        {
            return Some(COMMIT_MARKER.len() + len);
        }
    }
    None
}

/// `.scc/` state files and lockfiles never participate in co-change pairing.
fn is_skip_path(path: &str) -> bool {
    if path.starts_with(".scc/") || path == ".scc" {
        return true;
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    let low = name.to_ascii_lowercase();
    low == "go.sum"
        || low == "npm-shrinkwrap.json"
        || low.ends_with(".lock")
        || low.contains("-lock.")
        || low.contains("_lock.")
}

/// True when `file` lives under one of the component's path prefixes. The
/// synthetic `root` component matches top-level files (no `/`), mirroring
/// `components::component_for_path`. Shared with the component compiler
/// (Wave 5 clustering) so pair-containment uses one rule everywhere.
pub(crate) fn file_in_paths(file: &str, paths: &[&str]) -> bool {
    for p in paths {
        let p = p.trim_end_matches('/');
        if p.is_empty() {
            continue;
        }
        if p == "root" {
            if !file.contains('/') {
                return true;
            }
            continue;
        }
        if file == p || file.starts_with(&format!("{p}/")) {
            return true;
        }
    }
    false
}

/// Co-change weight between two region path sets: +1 per pair spanning the
/// two sets (one side in `a_paths`, the other in `b_paths`), capped at 5 so
/// a change-heavy region pair never dominates the clustering graph.
/// Deterministic: pairs are iterated in their sorted order.
pub fn cochange_weight(pairs: &[CochangePair], a_paths: &[&str], b_paths: &[&str]) -> i32 {
    let mut weight = 0;
    for p in pairs {
        let a_in = file_in_paths(&p.a, a_paths);
        let b_in = file_in_paths(&p.b, b_paths);
        if (a_in && b_in) || (file_in_paths(&p.a, b_paths) && file_in_paths(&p.b, a_paths)) {
            weight += 1;
            if weight >= 5 {
                break;
            }
        }
    }
    weight
}

#[cfg(test)]
mod tests {
    use super::*;
    use scc_core::kinds;
    use std::process::Command;

    fn store_for() -> (Store, tempfile::TempDir) {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let store = Store::open(&tmp.path().join("scc.db"), &root).unwrap();
        (store, tmp)
    }

    // trace:exempt reason=test-helper  # hermetic git fixture factory (test-only)
    fn git_init(dir: &Path) {
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "test@example.com"],
            vec!["config", "user.name", "SCC Test"],
            // A user's global commit.gpgsign=true must not leak into test
            // repos: gpg-agent exhaustion under parallel test load made
            // commits flaky ("Cannot allocate memory"). Repo-local config
            // keeps the test hermetic.
            vec!["config", "commit.gpgsign", "false"],
        ] {
            let out = Command::new("git").args(&args).current_dir(dir).output().unwrap();
            assert!(out.status.success(), "git {args:?} failed");
        }
    }

    fn commit_all(dir: &Path, msg: &str) {
        let out = Command::new("git")
            .args(["add", "-A"])
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(out.status.success());
        let out = Command::new("git")
            .args(["commit", "-q", "-m", msg])
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "commit failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn write(dir: &Path, name: &str, content: &str) {
        let p = dir.join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }

    #[test]
    fn git_repo_pairs() {
        let tmp = tempfile::TempDir::new().unwrap();
        git_init(tmp.path());
        write(tmp.path(), "src/a.py", "a = 1\n");
        write(tmp.path(), "src/b.py", "b = 2\n");
        commit_all(tmp.path(), "c1");
        write(tmp.path(), "src/a.py", "a = 2\n");
        write(tmp.path(), "src/b.py", "b = 3\n");
        commit_all(tmp.path(), "c2");
        // third commit touches only a.py — pair stays at 2 commits
        write(tmp.path(), "src/a.py", "a = 3\n");
        commit_all(tmp.path(), "c3");

        let pairs = cochange_pairs(tmp.path(), 2).unwrap();
        assert_eq!(pairs.len(), 1, "pairs: {pairs:?}");
        let p = &pairs[0];
        assert_eq!(p.a, "src/a.py");
        assert_eq!(p.b, "src/b.py");
        assert_eq!(p.commits, 2);

        // raising the threshold filters the pair out
        assert!(cochange_pairs(tmp.path(), 3).unwrap().is_empty());
        // min_commits = 1 includes it
        let pairs1 = cochange_pairs(tmp.path(), 1).unwrap();
        assert_eq!(pairs1.len(), 1);
        assert_eq!(pairs1[0].commits, 2);
    }

    #[test]
    fn skip_state_and_lockfiles() {
        let tmp = tempfile::TempDir::new().unwrap();
        git_init(tmp.path());
        write(tmp.path(), "src/x.py", "x = 1\n");
        write(tmp.path(), "Cargo.lock", "lock\n");
        write(tmp.path(), ".scc/config.yaml", "c\n");
        commit_all(tmp.path(), "c1");
        write(tmp.path(), "src/x.py", "x = 2\n");
        write(tmp.path(), "Cargo.lock", "lock2\n");
        write(tmp.path(), ".scc/config.yaml", "c2\n");
        commit_all(tmp.path(), "c2");
        // only x.py participates; no pair forms
        assert!(cochange_pairs(tmp.path(), 1).unwrap().is_empty());
    }

    #[test]
    fn no_git_dir_empty() {
        let tmp = tempfile::TempDir::new().unwrap();
        assert!(cochange_pairs(tmp.path(), 1).unwrap().is_empty());
        // nonexistent dir
        assert!(cochange_pairs(&tmp.path().join("nope"), 1).unwrap().is_empty());
    }

    #[test]
    fn deterministic_sort() {
        let tmp = tempfile::TempDir::new().unwrap();
        git_init(tmp.path());
        // a+b together in 3 commits; a+c together in 1; b+c together in 1
        for i in 0..3 {
            write(tmp.path(), "src/a.py", &format!("a = {i}\n"));
            write(tmp.path(), "src/b.py", &format!("b = {i}\n"));
            commit_all(tmp.path(), &format!("ab{i}"));
        }
        write(tmp.path(), "src/a.py", "a = 9\n");
        write(tmp.path(), "src/c.py", "c = 9\n");
        commit_all(tmp.path(), "ac");
        write(tmp.path(), "src/b.py", "b = 9\n");
        write(tmp.path(), "src/c.py", "c = 10\n");
        commit_all(tmp.path(), "bc");

        let pairs = cochange_pairs(tmp.path(), 1).unwrap();
        // a<->b first (3 commits), then a<->c and b<->c tied at 1 (a asc)
        assert_eq!(pairs.len(), 3);
        assert_eq!((pairs[0].a.as_str(), pairs[0].b.as_str(), pairs[0].commits), ("src/a.py", "src/b.py", 3));
        assert_eq!((pairs[1].a.as_str(), pairs[1].b.as_str()), ("src/a.py", "src/c.py"));
        assert_eq!((pairs[2].a.as_str(), pairs[2].b.as_str()), ("src/b.py", "src/c.py"));

        // deterministic across repeated calls
        assert_eq!(cochange_pairs(tmp.path(), 1).unwrap(), pairs);
    }

    #[test]
    fn enrich_adds_cochange_attribute() {
        let (store, _t) = store_for();
        let mut api = scc_core::Entity::new(
            scc_core::entity_id(&store.repo_id, kinds::COMPONENT, "api"),
            kinds::COMPONENT,
            "api",
        );
        api.attr("implementation", json!({"paths": ["src/api"], "symbols": []}));
        let mut root = scc_core::Entity::new(
            scc_core::entity_id(&store.repo_id, kinds::COMPONENT, "root"),
            kinds::COMPONENT,
            "root",
        );
        root.attr("implementation", json!({"paths": ["root"], "symbols": []}));
        store.replace_components(&[api, root]).unwrap();

        let pairs = vec![
            CochangePair { a: "src/api/routes.py".into(), b: "src/api/handlers.py".into(), commits: 3 },
            CochangePair { a: "src/api/routes.py".into(), b: "src/web/app.ts".into(), commits: 2 },
            CochangePair { a: "top.py".into(), b: "README.md".into(), commits: 4 },
        ];
        let n = enrich_components(&store, &pairs).unwrap();
        assert_eq!(n, 2, "api + root annotated");

        let comps = store.components().unwrap();
        let api = comps.iter().find(|c| c.name == "api").unwrap();
        let cc = api.attributes["cochange"].clone();
        assert_eq!(cc["top"], 3);
        let rendered: Vec<&str> = cc["pairs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(rendered, ["src/api/routes.py <-> src/api/handlers.py ×3"]);
        // implementation untouched: assignment is never changed
        assert_eq!(api.attributes["implementation"]["paths"][0], "src/api");
        assert_eq!(api.attributes["implementation"]["symbols"].as_array().unwrap().len(), 0);

        let rootc = comps.iter().find(|c| c.name == "root").unwrap();
        assert_eq!(rootc.attributes["cochange"]["top"], 4);
    }

    #[test]
    fn enrich_no_match_no_change() {
        let (store, _t) = store_for();
        let mut web = scc_core::Entity::new(
            scc_core::entity_id(&store.repo_id, kinds::COMPONENT, "web"),
            kinds::COMPONENT,
            "web",
        );
        web.attr("implementation", json!({"paths": ["src/web"], "symbols": []}));
        store.replace_components(&[web]).unwrap();

        let pairs = vec![CochangePair { a: "src/api/r.py".into(), b: "src/api/h.py".into(), commits: 5 }];
        let n = enrich_components(&store, &pairs).unwrap();
        assert_eq!(n, 0);
        let comps = store.components().unwrap();
        assert!(!comps[0].attributes.contains_key("cochange"));
    }

    #[test]
    fn cache_key_tracks_head() {
        let tmp = tempfile::TempDir::new().unwrap();
        // not a git repo → "nogit"
        assert_eq!(cache_key(tmp.path()), "nogit");
        // nonexistent dir → "nogit"
        assert_eq!(cache_key(&tmp.path().join("nope")), "nogit");

        git_init(tmp.path());
        // no commits yet → no HEAD → "nogit"
        assert_eq!(cache_key(tmp.path()), "nogit");

        write(tmp.path(), "a.py", "a\n");
        commit_all(tmp.path(), "c1");
        let head1 = cache_key(tmp.path());
        assert_eq!(head1.len(), 40, "SHA-1 HEAD");

        write(tmp.path(), "b.py", "b\n");
        commit_all(tmp.path(), "c2");
        let head2 = cache_key(tmp.path());
        assert_eq!(head2.len(), 40);
        assert_ne!(head1, head2, "cache key changes when HEAD moves");
    }

    #[test]
    fn cached_pairs_keyed_by_head() {
        let (store, _tmp) = store_for();
        let key1 = format!("{COCHANGE_CACHE_PREFIX}aaa");
        let key2 = format!("{COCHANGE_CACHE_PREFIX}bbb");
        let pairs1 = vec![
            CochangePair { a: "x.py".into(), b: "y.py".into(), commits: 3 },
            CochangePair { a: "x.py".into(), b: "z.py".into(), commits: 1 },
        ];
        let pairs2 = vec![CochangePair { a: "m.rs".into(), b: "n.rs".into(), commits: 7 }];
        store.meta_set(&key1, &serde_json::to_string(&pairs1).unwrap()).unwrap();
        store.meta_set(&key2, &serde_json::to_string(&pairs2).unwrap()).unwrap();

        // two keys (two HEADs) round-trip independently, order preserved
        assert_eq!(cached_pairs(&store, &key1).unwrap(), pairs1);
        assert_eq!(cached_pairs(&store, &key2).unwrap(), pairs2);
        // unknown key → None
        assert!(cached_pairs(&store, "cochange:zzz").is_none());
        // corrupt JSON → None (recomputed, never fatal)
        store.meta_set(&key1, "not json").unwrap();
        assert!(cached_pairs(&store, &key1).is_none());
    }

    #[test]
    // trace:v1 id=test.scc-graph.cochange.issue65-persist-meta verifies=REQ-SCC-IR exercises=impl.scc-graph.cochange-history
    fn cached_cochange_pairs_persists_meta_key() {
        let tmp = tempfile::TempDir::new().unwrap();
        git_init(tmp.path());
        write(tmp.path(), "src/a.py", "a = 1\n");
        write(tmp.path(), "src/b.py", "b = 2\n");
        commit_all(tmp.path(), "c1");
        write(tmp.path(), "src/a.py", "a = 2\n");
        write(tmp.path(), "src/b.py", "b = 3\n");
        commit_all(tmp.path(), "c2");

        let store = Store::open(&tmp.path().join("scc.db"), tmp.path()).unwrap();
        let key = format!("{COCHANGE_CACHE_PREFIX}{}", cache_key(tmp.path()));
        assert!(store.meta_get(&key).unwrap().is_none(), "no cache before");

        let pairs = cached_cochange_pairs(&store).unwrap();
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].commits, 2);

        // meta key present after the run → second run at the same HEAD
        // takes the cache path and never re-runs git
        let raw = store.meta_get(&key).unwrap().expect("cochange cache key present");
        let decoded: CochangeHistory = serde_json::from_str(&raw).unwrap();
        assert_eq!(decoded.pairs, pairs);
        assert!(!decoded.truncated);
        assert_eq!(decoded.scanned_commits, 2);
        assert_eq!(decoded.max_commits, COCHANGE_MAX_COMMITS);
        // second call is served from cache and is identical (deterministic)
        assert_eq!(cached_cochange_pairs(&store).unwrap(), pairs);
    }

    #[test]
    fn record_commit_skips_pathological_commits() {
        let mut counts: BTreeMap<(String, String), u32> = BTreeMap::new();

        // < 2 files → no pair
        let one: HashSet<String> = ["a.py".into()].into_iter().collect();
        record_commit(&one, &mut counts);
        assert!(counts.is_empty());

        // > COCHANGE_MAX_FILES → skipped entirely (the O(k²) noise case)
        let huge: HashSet<String> = (0..COCHANGE_MAX_FILES + 1)
            .map(|i| format!("f{i}.py"))
            .collect();
        record_commit(&huge, &mut counts);
        assert!(counts.is_empty(), "oversized commit contributes nothing");

        // exactly at the cap still pairs
        let at_cap: HashSet<String> = (0..COCHANGE_MAX_FILES)
            .map(|i| format!("g{i}.py"))
            .collect();
        record_commit(&at_cap, &mut counts);
        assert_eq!(counts.len(), COCHANGE_MAX_FILES * (COCHANGE_MAX_FILES - 1) / 2);

        // normal 2-file commit counts once
        let two: HashSet<String> = ["m.py".into(), "n.py".into()].into_iter().collect();
        record_commit(&two, &mut counts);
        assert_eq!(counts[&("m.py".into(), "n.py".into())], 1);
    }

    #[test]
    fn oversized_commit_excluded_from_pairs() {
        let tmp = tempfile::TempDir::new().unwrap();
        git_init(tmp.path());
        write(tmp.path(), "src/a.py", "a\n");
        write(tmp.path(), "src/b.py", "b\n");
        commit_all(tmp.path(), "c1");
        // mass-rename commit over the cap: 501 files, incl. the pair files
        for i in 0..COCHANGE_MAX_FILES + 1 {
            write(tmp.path(), &format!("vendor/f{i}.txt"), &format!("{i}\n"));
        }
        write(tmp.path(), "src/a.py", "a2\n");
        write(tmp.path(), "src/b.py", "b2\n");
        commit_all(tmp.path(), "mass rename");

        // the two-file commit c1 still pairs; the 503-file commit is dropped
        let pairs = cochange_pairs(tmp.path(), 1).unwrap();
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].commits, 1);
    }

    #[test]
    // trace:v1 id=test.scc-graph.cochange.issue65-empty-newline verifies=REQ-SCC-IR exercises=impl.scc-graph.cochange-history
    fn issue65_empty_commits_and_newline_paths() {
        let tmp = tempfile::TempDir::new().unwrap();
        git_init(tmp.path());
        write(tmp.path(), "src/a.py", "a = 1\n");
        write(tmp.path(), "weird\nname.py", "w = 1\n");
        commit_all(tmp.path(), "c1");
        write(tmp.path(), "src/a.py", "a = 2\n");
        write(tmp.path(), "weird\nname.py", "w = 2\n");
        commit_all(tmp.path(), "c2");
        let out = Command::new("git")
            .args(["commit", "-q", "--allow-empty", "-m", "empty"])
            .current_dir(tmp.path())
            .output()
            .unwrap();
        assert!(out.status.success(), "empty commit failed");

        let pairs = cochange_pairs(tmp.path(), 2).unwrap();
        assert_eq!(
            pairs,
            vec![CochangePair {
                a: "src/a.py".into(),
                b: "weird\nname.py".into(),
                commits: 2,
            }],
            "empty commit SHA must not become a filename and newline paths must survive"
        );
    }

    #[test]
    // trace:v1 id=test.scc-graph.cochange.issue65-cache-prune verifies=REQ-SCC-IR exercises=impl.scc-graph.cochange-history
    fn issue65_cache_prunes_old_head_keys() {
        let tmp = tempfile::TempDir::new().unwrap();
        git_init(tmp.path());
        write(tmp.path(), "src/a.py", "a = 1\n");
        write(tmp.path(), "src/b.py", "b = 1\n");
        commit_all(tmp.path(), "c1");
        let store = Store::open(&tmp.path().join("scc.db"), tmp.path()).unwrap();

        let _ = cached_cochange_pairs(&store).unwrap();
        let key1 = format!("{COCHANGE_CACHE_PREFIX}{}", cache_key(tmp.path()));
        assert!(store.meta_get(&key1).unwrap().is_some(), "first key cached");

        write(tmp.path(), "src/a.py", "a = 2\n");
        write(tmp.path(), "src/b.py", "b = 2\n");
        commit_all(tmp.path(), "c2");
        let _ = cached_cochange_pairs(&store).unwrap();
        let key2 = format!("{COCHANGE_CACHE_PREFIX}{}", cache_key(tmp.path()));
        assert_ne!(key1, key2);
        assert!(
            store.meta_get(&key1).unwrap().is_none(),
            "old HEAD cache row must be pruned"
        );
        assert!(store.meta_get(&key2).unwrap().is_some(), "new key cached");

        // Cached hits must also prune older HEAD rows.
        store.meta_set(&key1, "[]").unwrap();
        let _ = cached_cochange_pairs(&store).unwrap();
        assert!(
            store.meta_get(&key1).unwrap().is_none(),
            "cached path must prune old HEAD rows"
        );
    }

    #[test]
    // trace:v1 id=test.scc-graph.cochange.issue65-hash-files verifies=REQ-SCC-IR exercises=impl.scc-graph.cochange-history
    fn issue65_hash_named_files_do_not_split_commits() {
        let tmp = tempfile::TempDir::new().unwrap();
        git_init(tmp.path());
        let hash40 = "a".repeat(40);
        let hash64 = "b".repeat(64);
        write(tmp.path(), "src/a.py", "a = 1\n");
        write(tmp.path(), &hash40, "h = 1\n");
        write(tmp.path(), &hash64, "h = 2\n");
        commit_all(tmp.path(), "c1");
        write(tmp.path(), "src/a.py", "a = 2\n");
        write(tmp.path(), &hash40, "h = 3\n");
        write(tmp.path(), &hash64, "h = 4\n");
        commit_all(tmp.path(), "c2");

        let pairs = cochange_pairs(tmp.path(), 2).unwrap();
        assert_eq!(
            pairs,
            vec![
                CochangePair { a: hash40.clone(), b: hash64.clone(), commits: 2 },
                CochangePair { a: hash40.clone(), b: "src/a.py".into(), commits: 2 },
                CochangePair { a: hash64.clone(), b: "src/a.py".into(), commits: 2 },
            ],
            "40/64-hex filenames must stay paths, not commit headers"
        );
    }

    #[test]
    // trace:v1 id=test.scc-graph.cochange.issue65-enrich-signal verifies=REQ-SCC-IR exercises=impl.scc-graph.cochange-history
    fn issue65_history_truncation_propagates_to_components() {
        let (store, _t) = store_for();
        let mut api = scc_core::Entity::new(
            scc_core::entity_id(&store.repo_id, kinds::COMPONENT, "api"),
            kinds::COMPONENT,
            "api",
        );
        api.attr("implementation", json!({"paths": ["src/api"], "symbols": []}));
        store.replace_components(&[api]).unwrap();
        let history = CochangeHistory {
            pairs: vec![CochangePair {
                a: "src/api/a.py".into(),
                b: "src/api/b.py".into(),
                commits: 3,
            }],
            truncated: true,
            scanned_commits: 5000,
            max_commits: 5000,
        };
        assert_eq!(enrich_components_with_history(&store, &history).unwrap(), 1);
        let comps = store.components().unwrap();
        let cc = &comps[0].attributes["cochange"];
        assert_eq!(cc["truncated"], true);
        assert_eq!(cc["scanned_commits"], 5000);
        assert_eq!(cc["max_commits"], 5000);
    }

    #[test]
    // trace:v1 id=test.scc-graph.cochange.issue65-truncation verifies=REQ-SCC-IR exercises=impl.scc-graph.cochange-history
    fn issue65_truncation_signal_exposed() {
        let tmp = tempfile::TempDir::new().unwrap();
        git_init(tmp.path());
        write(tmp.path(), "src/a.py", "a = 1\n");
        write(tmp.path(), "src/b.py", "b = 1\n");
        commit_all(tmp.path(), "c1");
        write(tmp.path(), "src/a.py", "a = 2\n");
        write(tmp.path(), "src/b.py", "b = 2\n");
        commit_all(tmp.path(), "c2");
        write(tmp.path(), "src/a.py", "a = 3\n");
        write(tmp.path(), "src/b.py", "b = 3\n");
        commit_all(tmp.path(), "c3");

        let head = head_commit(tmp.path()).unwrap();
        let capped = cochange_history_at(tmp.path(), &head, 1, 2).unwrap();
        assert!(capped.truncated, "history older than max_commits must be marked truncated");
        assert_eq!(capped.scanned_commits, 2);
        assert_eq!(capped.max_commits, 2);
        assert_eq!(capped.pairs.len(), 1);
        assert_eq!(capped.pairs[0].commits, 2);

        let full = cochange_history(tmp.path(), 1).unwrap();
        assert!(!full.truncated);
        assert_eq!(full.scanned_commits, 3);
        assert_eq!(full.max_commits, COCHANGE_MAX_COMMITS);
        assert_eq!(full.pairs[0].commits, 3);
    }
}
