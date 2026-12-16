//! Regression coverage for indexer data loss (#61): relationship-id
//! collisions, infra edge drops, intent claim wipes, incremental refresh
//! parity, injective-ID closure matching, adapter imports, and runtime spans.

use scc_indexer::{Config, Indexer};
use scc_store::Store;
use std::path::Path;
use tempfile::TempDir;

fn indexer_for(root: &Path) -> (Indexer, TempDir) {
    let tmp = TempDir::new().unwrap();
    let store = Store::open(&tmp.path().join("scc.db"), root).unwrap();
    (Indexer::new(store, Config::default()), tmp)
}

fn write(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(p, content).unwrap();
}

#[test]
// trace:v1 id=test.scc.indexer-data-loss.relationships verifies=REQ-SI-503JSBGP
fn config_infra_workspace_relationships_get_unique_ids() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    write(
        root,
        "compose.yaml",
        "services:\n  web:\n    image: nginx\n    depends_on: [db, cache]\n  db:\n    image: postgres\n  cache:\n    image: redis\n",
    );
    write(
        root,
        "k8s/deploy.yaml",
        "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: web\n  namespace: prod\nspec:\n  replicas: 2\n  template:\n    spec:\n      containers:\n        - name: web\n          image: nginx\n---\napiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: worker\n  namespace: prod\nspec:\n  replicas: 1\n",
    );
    write(
        root,
        ".github/workflows/deploy.yml",
        "name: deploy\non: push\njobs:\n  build:\n    runs-on: ubuntu-latest\n  test:\n    runs-on: ubuntu-latest\n",
    );

    let (idx, _db) = indexer_for(root);
    idx.index().unwrap();
    let store = &idx.store;
    let repo = &store.repo_id;
    let rels = store.all_relationships().unwrap();

    assert!(!rels.iter().any(|r| r.id == "rel:0"), "placeholder id leaked: {rels:?}");
    let unique: std::collections::HashSet<&str> = rels.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(unique.len(), rels.len(), "relationship ids must be unique");

    let has = |s: &str, p: &str, o: &str| {
        rels.iter().any(|r| r.subject == s && r.predicate == p && r.object == o)
    };
    let web = scc_core::entity_id(repo, scc_core::kinds::DEPLOYMENT_UNIT, "web");
    let db = scc_core::entity_id(repo, scc_core::kinds::DEPLOYMENT_UNIT, "db");
    let cache = scc_core::entity_id(repo, scc_core::kinds::DEPLOYMENT_UNIT, "cache");
    assert!(has(&web, scc_core::predicates::DEPENDS_ON, &db), "{rels:?}");
    assert!(has(&web, scc_core::predicates::DEPENDS_ON, &cache), "{rels:?}");

    // Full index must keep infra.relationships (DEPLOYED_IN + workflow CONTAINS).
    let prod = scc_core::entity_id(repo, scc_core::kinds::DEPLOYMENT_UNIT, "prod");
    let worker = scc_core::entity_id(repo, scc_core::kinds::DEPLOYMENT_UNIT, "worker");
    assert!(has(&web, scc_core::predicates::DEPLOYED_IN, &prod), "{rels:?}");
    assert!(has(&worker, scc_core::predicates::DEPLOYED_IN, &prod), "{rels:?}");
    let wf = scc_core::entity_id(repo, scc_core::kinds::WORKFLOW, "deploy");
    let build = scc_core::entity_id(repo, scc_core::kinds::WORKFLOW, "deploy-build");
    let test = scc_core::entity_id(repo, scc_core::kinds::WORKFLOW, "deploy-test");
    assert!(has(&wf, scc_core::predicates::CONTAINS, &build), "{rels:?}");
    assert!(has(&wf, scc_core::predicates::CONTAINS, &test), "{rels:?}");
}

#[test]
// trace:v1 id=test.scc.indexer-data-loss.intent-preserved verifies=REQ-SI-503JSBGP
fn incremental_indexing_preserves_and_refreshes_intent_claims() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    write(root, "src/a.py", "def a():\n    return 1\n");
    write(root, "src/b.py", "def b():\n    return 2\n");
    write(
        root,
        ".scc/intent.yaml",
        "components:\n  core:\n    paths: [src]\n",
    );
    let (idx, _db) = indexer_for(root);
    idx.index().unwrap();
    let store = &idx.store;
    let claims = store.intent_claims().unwrap();
    assert!(!claims.is_empty(), "cold index must load intent claims");
    assert!(claims.iter().any(|(_, c)| c.to_string().contains("core")));
    let original_claims = claims;

    // Full re-index with an unrelated change must preserve the exact claims.
    std::fs::write(root.join("src/a.py"), "def a():\n    return 3\n").unwrap();
    idx.index().unwrap();
    assert_eq!(
        store.intent_claims().unwrap(),
        original_claims,
        "full index changed unchanged intent claims"
    );

    // Path refresh of an unrelated file must also preserve the exact claims.
    std::fs::write(root.join("src/b.py"), "def b():\n    return 4\n").unwrap();
    idx.refresh_paths(&["src/b.py".into()]).unwrap();
    assert_eq!(
        store.intent_claims().unwrap(),
        original_claims,
        "refresh changed unchanged intent claims"
    );

    // A malformed transient edit must not erase the last valid claims.
    write(root, ".scc/intent.yaml", "components: [unclosed\n");
    idx.refresh_paths(&[".scc/intent.yaml".into()]).unwrap();
    assert_eq!(
        store.intent_claims().unwrap(),
        original_claims,
        "malformed intent edit wiped valid claims"
    );
    idx.index().unwrap();
    assert_eq!(
        store.intent_claims().unwrap(),
        original_claims,
        "full index wiped claims on malformed intent"
    );

    // Refreshing a valid updated .scc/intent.yaml must replace claims.
    write(
        root,
        ".scc/intent.yaml",
        "components:\n  core:\n    paths: [src]\n  extra:\n    paths: [tools]\n",
    );
    idx.refresh_paths(&[".scc/intent.yaml".into()]).unwrap();
    let updated_claims = store.intent_claims().unwrap();
    assert!(
        updated_claims.iter().any(|(_, c)| c.to_string().contains("extra")),
        "refresh ignored .scc/intent.yaml: {updated_claims:?}"
    );

    // A valid empty document clears claims; deletion clears them too.
    write(root, ".scc/intent.yaml", "{}\n");
    idx.refresh_paths(&[".scc/intent.yaml".into()]).unwrap();
    assert!(store.intent_claims().unwrap().is_empty());
    write(root, ".scc/intent.yaml", "components:\n  again:\n    paths: [src]\n");
    idx.refresh_paths(&[".scc/intent.yaml".into()]).unwrap();
    assert!(!store.intent_claims().unwrap().is_empty());
    std::fs::remove_file(root.join(".scc/intent.yaml")).unwrap();
    idx.refresh_paths(&[".scc/intent.yaml".into()]).unwrap();
    assert!(store.intent_claims().unwrap().is_empty());
    write(root, ".scc/intent.yaml", "components:\n  again:\n    paths: [src]\n");
    idx.index().unwrap();
    assert!(!store.intent_claims().unwrap().is_empty());
    std::fs::remove_file(root.join(".scc/intent.yaml")).unwrap();
    idx.index().unwrap();
    assert!(store.intent_claims().unwrap().is_empty());
}

#[test]
// trace:v1 id=test.scc.indexer-data-loss.removed-count verifies=REQ-SI-503JSBGP
fn full_index_counts_removed_files_once() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    write(root, "a.py", "def a():\n    pass\n");
    write(root, "b.py", "def b():\n    pass\n");
    let (idx, _db) = indexer_for(root);
    idx.index().unwrap();
    std::fs::remove_file(root.join("a.py")).unwrap();
    let report = idx.index().unwrap();
    assert_eq!(report.removed, 1, "removed count double-counted: {report:?}");
}

#[test]
// trace:v1 id=test.scc.indexer-data-loss.refresh-parity verifies=REQ-SI-503JSBGP
fn refresh_matches_cold_for_entrypoints_and_workspaces() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    write(root, "package.json", "{\"name\":\"root\"}");
    write(root, "packages/a/package.json", "{\"name\":\"a\",\"dependencies\":{\"b\":\"*\"}}");
    write(root, "packages/b/package.json", "{\"name\":\"b\"}");
    let (idx, _db) = indexer_for(root);
    idx.index().unwrap();
    let store = &idx.store;
    let repo = &store.repo_id;

    write(
        root,
        "package.json",
        "{\"name\":\"root\",\"bin\":{\"cli\":\"cli.js\"},\"workspaces\":[\"packages/*\"]}",
    );
    idx.refresh_paths(&["package.json".into()]).unwrap();

    let ep_id = scc_core::entity_id(repo, scc_core::kinds::SYMBOL, "package.json/cli");
    let ep = store
        .get_entity(&ep_id)
        .unwrap()
        .unwrap_or_else(|| panic!("incremental refresh dropped package.json entrypoint"));
    assert_eq!(ep.attributes["entrypoints"], serde_json::json!(["entrypoint"]));

    let pkg_a = scc_core::entity_id(repo, scc_core::kinds::PACKAGE, "a");
    let pkg_b = scc_core::entity_id(repo, scc_core::kinds::PACKAGE, "b");
    assert!(store.get_entity(&pkg_a).unwrap().is_some(), "workspace member a missing");
    assert!(store.get_entity(&pkg_b).unwrap().is_some(), "workspace member b missing");
    let rels = store.all_relationships().unwrap();
    let repo_ent = format!("repo://{repo}");
    assert!(rels.iter().any(|r| r.subject == repo_ent
        && r.predicate == scc_core::predicates::CONTAINS
        && r.object == pkg_a));
    assert!(rels.iter().any(|r| r.subject == repo_ent
        && r.predicate == scc_core::predicates::CONTAINS
        && r.object == pkg_b));
    assert!(rels.iter().any(|r| r.subject == pkg_a
        && r.predicate == scc_core::predicates::DEPENDS_ON
        && r.object == pkg_b));
    let ids: std::collections::HashSet<&str> = rels.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids.len(), rels.len(), "workspace/infra edges collided on id");
}

#[test]
// trace:v1 id=test.scc.indexer-data-loss.class-bases verifies=REQ-SI-503JSBGP
fn refresh_keeps_class_bases_for_changed_hierarchy() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    write(root, "base.py", "class Base:\n    def open(self):\n        return 1\n");
    write(root, "sub.py", "from base import Base\n\nclass Sub(Base):\n    pass\n");
    write(
        root,
        "app.py",
        "from sub import Sub\n\ndef handle():\n    x = Sub()\n    return x.open()\n",
    );
    let (idx, _db) = indexer_for(root);
    idx.index().unwrap();
    let base_open = scc_core::symbol_id(&idx.store.repo_id, "base.py", "Base.open");
    let handle = scc_core::symbol_id(&idx.store.repo_id, "app.py", "handle");
    let calls = || -> Vec<String> {
        idx.store
            .all_relationships()
            .unwrap()
            .into_iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS && r.subject == handle)
            .map(|r| r.object)
            .collect()
    };
    assert!(calls().contains(&base_open), "cold CHA call missing: {:?}", calls());

    std::fs::write(root.join("sub.py"), "from base import Base\n\nclass Sub(Base):\n    # edited\n    pass\n").unwrap();
    idx.refresh_paths(&["sub.py".into()]).unwrap();
    assert!(
        calls().contains(&base_open),
        "incremental refresh lost class bases: {:?}",
        calls()
    );
}

#[test]
// trace:v1 id=test.scc.indexer-data-loss.closure verifies=REQ-SI-503JSBGP
fn affected_closure_and_refresh_owners_match_injective_file_ids() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    write(root, "src/a.py", "def a():\n    return 1\n");
    let (idx, _db) = indexer_for(root);
    idx.index().unwrap();
    scc_graph::recompile(&idx.store).unwrap();
    let graph = scc_graph::RealityGraph::load(&idx.store).unwrap();
    let file_id = scc_core::entity_id(
        &idx.store.repo_id,
        scc_core::kinds::FILE,
        "src/a.py",
    );
    let mut expected_owners: Vec<String> = graph
        .components
        .iter()
        .filter(|c| {
            graph
                .out_pred(&c.id, scc_core::predicates::CONTAINS)
                .iter()
                .any(|r| r.object == file_id)
        })
        .map(|c| c.id.clone())
        .collect();
    expected_owners.sort();
    assert!(
        !expected_owners.is_empty(),
        "fixture graph has no component owning src/a.py"
    );
    let closure = scc_graph::affected_closure(&graph, &["src/a.py".into()]);
    assert!(
        !closure.complete,
        "known file must bound closure: components={:?}",
        closure.components
    );
    assert_eq!(
        closure.components, expected_owners,
        "closure must map to the exact owning component"
    );

    std::fs::write(root.join("src/a.py"), "def a():\n    return 2\n").unwrap();
    let report = idx.refresh_paths(&["src/a.py".into()]).unwrap();
    assert_eq!(
        report.affected_components, expected_owners,
        "refresh owner snapshot missed injective file id: {report:?}"
    );
}

#[test]
// trace:v1 id=test.scc.indexer-data-loss.cbm verifies=REQ-SI-503JSBGP
fn cbm_edges_point_at_imported_symbols() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let store = Store::open(&dir.path().join("scc.db"), &root).unwrap();
    let db = dir.path().join("graph.db");
    let conn = scc_store::rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE symbols(id INTEGER PRIMARY KEY, name TEXT, kind TEXT, file TEXT);
         INSERT INTO symbols(name, kind, file) VALUES
           ('helper','function','a.py'), ('main','function','b.py'),
           ('shared','function','a.py'), ('shared','function','b.py');
         CREATE TABLE relationships(id INTEGER PRIMARY KEY, source TEXT, predicate TEXT, target TEXT);
         INSERT INTO relationships(source, predicate, target) VALUES
           ('main','calls','helper'), ('main','calls','shared');",
    )
    .unwrap();
    drop(conn);
    let legacy = scc_core::Relationship::new(
        "rel:legacy-cbm",
        scc_core::entity_id(&store.repo_id, "symbol", "main"),
        scc_core::predicates::CALLS,
        scc_core::entity_id(&store.repo_id, "symbol", "helper"),
        scc_core::Provenance::Resolved,
    );
    store.insert_relationship(&legacy, "cbm:graph.db").unwrap();
    let report = scc_indexer::adapters::cbm::import_cbm(&store, &db).unwrap();
    assert_eq!(report.relationships, 1, "ambiguous names must not fan out: {report:?}");
    assert!(report.errors >= 1, "ambiguous edge must be reported: {report:?}");
    let rels = store.all_relationships().unwrap();
    assert_eq!(rels.len(), 1, "legacy CBM edge survived re-import: {rels:?}");
    assert_ne!(rels[0].id, "rel:legacy-cbm");
    for r in &rels {
        assert!(store.get_entity(&r.subject).unwrap().is_some(), "dangling subject: {r:?}");
        assert!(store.get_entity(&r.object).unwrap().is_some(), "dangling object: {r:?}");
    }
    let main = scc_core::symbol_id(&store.repo_id, "b.py", "main");
    let helper = scc_core::symbol_id(&store.repo_id, "a.py", "helper");
    assert_eq!(rels[0].subject, main);
    assert_eq!(rels[0].object, helper);
}

#[test]
// trace:v1 id=test.scc.indexer-data-loss.json-arrays verifies=REQ-SI-503JSBGP
fn pretty_json_arrays_keep_every_element() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let store = Store::open(&dir.path().join("scc.db"), &root).unwrap();
    let beads = dir.path().join("beads.json");
    std::fs::write(
        &beads,
        "[\n  {\"id\":\"b1\",\"title\":\"one\",\"status\":\"open\"},\n  {\"id\":\"b2\",\"title\":\"two\",\"status\":\"open\"},\n  {\"id\":\"b3\",\"title\":\"three\",\"status\":\"open\"}\n]\n",
    )
    .unwrap();
    let rep = scc_indexer::adapters::beads::import_beads(&store, &beads).unwrap();
    assert_eq!(rep.tasks, 3, "beads lost pretty-array elements: {rep:?}");
    let mut bead_ids: Vec<String> = store
        .entities_by_kind("task")
        .unwrap()
        .into_iter()
        .filter_map(|e| e.attributes.get("bead_id").and_then(|v| v.as_str()).map(str::to_string))
        .collect();
    bead_ids.sort();
    assert_eq!(bead_ids, vec!["b1", "b2", "b3"], "beads records collapsed");

    let hindsight = dir.path().join("lessons.json");
    std::fs::write(
        &hindsight,
        "[\n  {\"id\":\"l1\",\"text\":\"one\"},\n  {\"id\":\"l2\",\"text\":\"two\"},\n  {\"id\":\"l3\",\"text\":\"three\"}\n]\n",
    )
    .unwrap();
    let rep = scc_indexer::adapters::hindsight::import_hindsight(&store, &hindsight).unwrap();
    assert_eq!(rep.lessons, 3, "hindsight lost pretty-array elements: {rep:?}");
    let mut contents: Vec<String> = store
        .entities_by_kind("lesson")
        .unwrap()
        .into_iter()
        .filter_map(|e| e.attributes.get("content").and_then(|v| v.as_str()).map(str::to_string))
        .collect();
    contents.sort();
    assert_eq!(contents, vec!["one", "three", "two"], "hindsight records collapsed");
}

#[test]
// trace:v1 id=test.scc.indexer-data-loss.adapter-epoch-symbols verifies=REQ-SI-503JSBGP
fn adapters_bump_evidence_and_do_not_duplicate_symbol_rows() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let store = Store::open(&dir.path().join("scc.db"), &root).unwrap();
    let p = dir.path().join("gitnexus.json");
    std::fs::write(
        &p,
        r#"{"producer":"gitnexus","version":"0.1","symbols":[
          {"id":"s1","name":"helper","file":"a.py","kind":"function"},
          {"id":"s2","name":"other","file":"a.py","kind":"function"}
        ],"edges":[{"subject":"s1","predicate":"calls","object":"s2","provenance":"RESOLVED"}]}"#,
    )
    .unwrap();
    let before = store.model_epoch().unwrap().evidence;
    scc_indexer::adapters::gitnexus::import_gitnexus(&store, &p).unwrap();
    assert_eq!(
        store.model_epoch().unwrap().evidence,
        before + 1,
        "adapter must bump Evidence epoch"
    );
    assert_eq!(store.symbols_in_file("a.py").unwrap().len(), 2);
    scc_indexer::adapters::gitnexus::import_gitnexus(&store, &p).unwrap();
    assert_eq!(
        store.symbols_in_file("a.py").unwrap().len(),
        2,
        "re-import duplicated symbols rows"
    );
}

#[test]
// trace:v1 id=test.scc.indexer-data-loss.runtime-spans verifies=REQ-SI-503JSBGP
fn otlp_spans_without_span_id_do_not_overwrite_each_other() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let store = Store::open(&dir.path().join("scc.db"), &root).unwrap();
    let body = serde_json::json!({
        "resourceSpans": [
            {
                "resource": {"attributes": [{"key": "service.name", "value": {"stringValue": "api"}}]},
                "scopeSpans": [{"spans": [{"traceId": "t1", "name": "root"}]}]
            },
            {
                "resource": {"attributes": [{"key": "service.name", "value": {"stringValue": "db"}}]},
                "scopeSpans": [{"spans": [{"traceId": "t1", "name": "query"}]}]
            }
        ]
    })
    .to_string();
    let stats = scc_indexer::runtime::ingest_otlp_json(&store, &body).unwrap();
    assert_eq!(stats.spans, 2, "missing span ids overwrote spans: {stats:?}");
    let edges = scc_indexer::runtime::runtime_edges(&store).unwrap();
    assert_eq!(edges.len(), 2, "both root spans must produce edges: {edges:?}");
}

#[test]
// trace:v1 id=test.scc.indexer-data-loss.symbol-metadata verifies=REQ-SI-503JSBGP
fn symbol_rows_merge_metadata_and_keep_overloads_and_kinds() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let store = Store::open(&dir.path().join("scc.db"), &root).unwrap();
    store
        .insert_symbol(
            "a.py",
            "f",
            "function",
            Some("f(x: int)"),
            0,
            0,
            true,
            Some("docs for f"),
        )
        .unwrap();
    // A less complete second import must merge, not erase signature/docs.
    store
        .insert_symbol("a.py", "f", "function", None, 0, 0, true, None)
        .unwrap();
    let rows = store.symbols_in_file("a.py").unwrap();
    assert_eq!(rows.len(), 1, "same declaration duplicated: {rows:?}");
    assert_eq!(rows[0].3.as_deref(), Some("f(x: int)"));
    assert_eq!(rows[0].7.as_deref(), Some("docs for f"));

    // A distinct signature at the same zero range is an overload.
    store
        .insert_symbol("a.py", "f", "function", Some("f(y: str)"), 0, 0, true, None)
        .unwrap();
    // Same signature with a different kind is a distinct declaration.
    store
        .insert_symbol("a.py", "f", "method", Some("f(x: int)"), 0, 0, true, None)
        .unwrap();
    let rows = store.symbols_in_file("a.py").unwrap();
    assert_eq!(rows.len(), 3, "overload or kind was overwritten: {rows:?}");
    let sigs: Vec<(String, Option<String>)> = rows
        .iter()
        .map(|r| (r.2.clone(), r.3.clone()))
        .collect();
    assert!(sigs.contains(&("function".into(), Some("f(x: int)".into()))), "{sigs:?}");
    assert!(sigs.contains(&("function".into(), Some("f(y: str)".into()))), "{sigs:?}");
    assert!(sigs.contains(&("method".into(), Some("f(x: int)".into()))), "{sigs:?}");
}

#[test]
// trace:v1 id=test.scc.indexer-data-loss.workspace-reconcile verifies=REQ-SI-503JSBGP
fn workspace_emission_reconciles_stale_members_edges_and_retries() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    write(
        root,
        "package.json",
        "{\"name\":\"root\",\"workspaces\":[\"packages/*\"]}",
    );
    write(
        root,
        "packages/a/package.json",
        "{\"name\":\"a\",\"dependencies\":{\"b\":\"*\"}}",
    );
    write(root, "packages/b/package.json", "{\"name\":\"b\"}");
    let (idx, _db) = indexer_for(root);
    idx.index().unwrap();
    let store = &idx.store;
    let repo = &store.repo_id;
    let pkg = |n: &str| scc_core::entity_id(repo, scc_core::kinds::PACKAGE, n);
    let rels = || store.all_relationships().unwrap();
    assert!(rels().iter().any(|r| r.subject == pkg("a")
        && r.predicate == scc_core::predicates::DEPENDS_ON
        && r.object == pkg("b")));

    // Dependency change on a member while the root manifest is untouched.
    write(root, "packages/a/package.json", "{\"name\":\"a\"}");
    idx.refresh_paths(&["packages/a/package.json".into()]).unwrap();
    assert!(
        !rels().iter().any(|r| r.subject == pkg("a")
            && r.predicate == scc_core::predicates::DEPENDS_ON
            && r.object == pkg("b")),
        "stale workspace dependency edge survived refresh"
    );
    assert!(store.get_entity(&pkg("a")).unwrap().is_some());
    assert!(store.get_entity(&pkg("b")).unwrap().is_some());

    // Member rename: obsolete member entity and edge must disappear.
    write(root, "packages/b/package.json", "{\"name\":\"c\"}");
    idx.refresh_paths(&["packages/b/package.json".into()]).unwrap();
    assert!(store.get_entity(&pkg("b")).unwrap().is_none(), "renamed member b kept");
    assert!(store.get_entity(&pkg("c")).unwrap().is_some(), "renamed member c missing");
    assert!(
        !rels().iter().any(|r| r.object == pkg("b")),
        "stale edge to renamed member survived"
    );

    // Failed-emission retry marker: root edit discovered on an empty-path
    // refresh must still clear workspace members when the workspace is gone.
    write(root, "package.json", "{\"name\":\"root\"}");
    store.meta_set("workspace_dirty", "1").unwrap();
    let report = idx.refresh_paths(&[]).unwrap();
    assert!(report.mutated, "dirty workspace retry reported no-op: {report:?}");
    assert!(store.get_entity(&pkg("a")).unwrap().is_none());
    assert!(store.get_entity(&pkg("c")).unwrap().is_none());
    assert!(store.meta_keys_with_prefix("workspace:").unwrap().is_empty());
    assert!(store.meta_get("workspace_dirty").unwrap().is_none());
}

#[test]
// trace:v1 id=test.scc.indexer-data-loss.shared-edge-source verifies=REQ-SI-503JSBGP
fn shared_config_edges_survive_purging_one_source() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let compose = "services:\n  web:\n    image: nginx\n    depends_on: [db]\n  db:\n    image: postgres\n";
    write(root, "compose.a.yaml", compose);
    write(root, "compose.b.yaml", compose);
    let (idx, _db) = indexer_for(root);
    idx.index().unwrap();
    let store = &idx.store;
    let repo = &store.repo_id;
    let web = scc_core::entity_id(repo, scc_core::kinds::DEPLOYMENT_UNIT, "web");
    let db = scc_core::entity_id(repo, scc_core::kinds::DEPLOYMENT_UNIT, "db");
    let edge_count = || {
        store
            .all_relationships()
            .unwrap()
            .into_iter()
            .filter(|r| {
                r.subject == web
                    && r.predicate == scc_core::predicates::DEPENDS_ON
                    && r.object == db
            })
            .count()
    };
    assert_eq!(edge_count(), 2, "both compose sources must emit their edge");
    std::fs::remove_file(root.join("compose.a.yaml")).unwrap();
    idx.refresh_paths(&["compose.a.yaml".into()]).unwrap();
    assert_eq!(
        edge_count(),
        1,
        "purging one emitting file removed the other file's edge"
    );
}

#[test]
// trace:v1 id=test.scc.indexer-data-loss.adapter-file-epoch verifies=REQ-SI-503JSBGP
fn adapters_with_only_file_or_architecture_evidence_bump_epoch() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let store = Store::open(&dir.path().join("scc.db"), &root).unwrap();
    let scip = dir.path().join("index.scip.json");
    std::fs::write(
        &scip,
        r#"{"documents":[{"relative_path":"a.py","language":"python"}]}"#,
    )
    .unwrap();
    let before = store.model_epoch().unwrap().evidence;
    scc_indexer::adapters::import_scip(&store, &scip).unwrap();
    assert_eq!(
        store.model_epoch().unwrap().evidence,
        before + 1,
        "file-only SCIP import skipped Evidence epoch bump"
    );

    let ccg = dir.path().join("graph.ccg.json");
    std::fs::write(
        &ccg,
        r#"{"layers":{"L1":{"architecture":[{"name":"api","kind":"component"}]}}}"#,
    )
    .unwrap();
    let before = store.model_epoch().unwrap().evidence;
    scc_indexer::adapters::import_ccg(&store, &ccg).unwrap();
    assert_eq!(
        store.model_epoch().unwrap().evidence,
        before + 1,
        "architecture-only CCG import skipped Evidence epoch bump"
    );
}
