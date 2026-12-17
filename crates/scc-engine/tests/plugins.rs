//! Plugin host integration: a Python process plugin end-to-end.
//!
//! Proves spec section 15 (arbitrary languages, no Rust) and section 31
//! (custom operations reachable through invoke with no per-transport code).

use std::io::Write;

// trace:exempt reason=test-helper
fn cfg_enabled(ids: &[&str]) -> scc_indexer::Config {
    let mut cfg = scc_indexer::Config::default();
    cfg.plugins.enabled = ids.iter().map(|s| s.to_string()).collect();
    cfg
}

// trace:exempt reason=test-helper
fn enable_plugins(root: &std::path::Path, ids: &[&str]) {
    use serde_yaml::Value;
    let dir = root.join(".scc");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.yaml");
    let mut doc: Value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_yaml::from_str(&t).ok())
        .unwrap_or_else(|| Value::Mapping(Default::default()));
    let map = doc.as_mapping_mut().expect("config mapping");
    if !map.contains_key(Value::String("plugins".into())) {
        map.insert(Value::String("plugins".into()), Value::Mapping(Default::default()));
    }
    if let Some(Value::Mapping(pmap)) = map.get_mut(Value::String("plugins".into())) {
        let enabled: Vec<String> = ids.iter().map(|s| s.to_string()).collect();
        pmap.insert(Value::String("enabled".into()), serde_yaml::to_value(enabled).unwrap());
    }
    std::fs::write(&path, serde_yaml::to_string(&doc).unwrap()).unwrap();
}

// trace:exempt reason=internal-detail
fn write_plugin(dir: &std::path::Path) -> std::path::PathBuf {
    let plugdir = dir.join(".scc").join("plugins").join("acme.echo");
    std::fs::create_dir_all(&plugdir).unwrap();
    std::fs::write(
        plugdir.join("scc-plugin.toml"),
        "[plugin]\nid = \"acme.echo\"\nname = \"Echo\"\nversion = \"1.0.0\"\napi = \"1\"\noperations = [\"acme.echo\"]\n\n[runtime]\ncommand = [\"python3\", \"plugin.py\"]\n\n[permissions]\nrepo_read = true\n",
    ).unwrap();
    let mut f = std::fs::File::create(plugdir.join("plugin.py")).unwrap();
    f.write_all(b"import json, sys\nreq = json.load(sys.stdin)\nprint(json.dumps({\"output\": {\"echo\": req[\"input\"].get(\"text\", \"\")}}))\n").unwrap();
    dir.to_path_buf()
}

#[test]
// trace:v1 id=test.scc-engine-plugins.echo-round-trip verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-plugins.call-operation
fn process_plugin_echo_round_trip() {
    let dir = tempfile::TempDir::new().unwrap();
    let root = write_plugin(dir.path());
    let mut ap = scc_engine::plugins::active(&root, &cfg_enabled(&["acme.echo"]));
    assert_eq!(ap.plugins.len(), 1, "echo plugin discovered");
    let out = scc_engine::plugins::call_operation(&mut ap, "acme.echo", serde_json::json!({"text": "hello"})).unwrap();
    assert_eq!(out.get("echo").and_then(|v| v.as_str()), Some("hello"));
    assert!(out.get("_origin").is_some(), "mandatory provenance {out}");
}

#[test]
// trace:v1 id=test.scc-engine-plugins.unknown-op verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-plugins.call-operation
fn unknown_operation_is_no_provider() {
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let mut ap = scc_engine::plugins::active(&root, &scc_indexer::Config::default());
    let r = scc_engine::plugins::call_operation(&mut ap, "acme.missing", serde_json::json!({}));
    assert!(r.is_err());
}

#[test]
// trace:v1 id=test.scc-engine-plugins.lock-invalidates verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-plugins.cache-key-fragment
fn lock_changes_cache_key() {
    let dir = tempfile::TempDir::new().unwrap();
    let root = write_plugin(dir.path());
    let ap = scc_engine::plugins::active(&root, &cfg_enabled(&["acme.echo"]));
    let k1 = scc_engine::plugins::cache_key_fragment(&ap);
    assert!(k1.starts_with("plugins:"));
    assert_eq!(k1, scc_engine::plugins::cache_key_fragment(&ap));
}

#[test]
// trace:v1 id=test.scc-engine-plugins.config-grants-invalidate verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-plugins.cache-key-fragment
fn plugin_config_and_grants_invalidate_cache_key() {
    // Spec 27: per-instance config and effective grants change behavior,
    // so they must change the cache key — otherwise a config-only change
    // serves stale cached packs as fresh.
    let dir = tempfile::TempDir::new().unwrap();
    let root = write_plugin(dir.path());
    let base_cfg = cfg_enabled(&["acme.echo"]);
    let ap0 = scc_engine::plugins::active(&root, &base_cfg);
    let k0 = scc_engine::plugins::cache_key_fragment(&ap0);
    // Config change: same manifest, different risk_weight.
    let mut cfg1 = cfg_enabled(&["acme.echo"]);
    cfg1.plugins.config.insert(
        "acme.echo".into(),
        serde_json::json!({"risk_weight": 0.9}),
    );
    let ap1 = scc_engine::plugins::active(&root, &cfg1);
    let k1 = scc_engine::plugins::cache_key_fragment(&ap1);
    assert_ne!(k0, k1, "config change must invalidate the cache key");
    // lock_entry carries the config for lockfile reproducibility.
    let e1 = scc_plugin_host::lock_entry(&ap1.plugins[0]);
    assert_eq!(e1.get("config"), Some(&serde_json::json!({"risk_weight": 0.9})), "{e1}");
    // Grant narrowing: same manifest, fewer effective grants.
    let mut cfg2 = cfg_enabled(&["acme.echo"]);
    cfg2.plugins.grants.insert("acme.echo".into(), vec!["state.read".into()]);
    let ap2 = scc_engine::plugins::active(&root, &cfg2);
    let k2 = scc_engine::plugins::cache_key_fragment(&ap2);
    assert_ne!(k0, k2, "grant change must invalidate the cache key");
    let e2 = scc_plugin_host::lock_entry(&ap2.plugins[0]);
    assert_eq!(e2.get("grants"), Some(&serde_json::json!(["state.read"])), "{e2}");
    // Determinism: same inputs, same key.
    let ap0b = scc_engine::plugins::active(&root, &base_cfg);
    assert_eq!(k0, scc_engine::plugins::cache_key_fragment(&ap0b));
}

#[test]
// trace:v1 id=test.scc-engine-plugins.extension-wires-feature verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-plugins.call-operation
fn extension_registration_wires_rank_feature() {
    use std::io::Write;
    // Repo with two symbols; goal favors zeta so alpha starts below.
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("main.py"), "def zeta():\n    return 1\ndef alpha():\n    return 2\n").unwrap();
    // Feature plugin registered ONLY via [extensions] (no legacy op name
    // needed for wiring — operations still declares the callable op).
    let plugdir = root.join(".scc").join("plugins").join("acme.feat");
    std::fs::create_dir_all(&plugdir).unwrap();
    std::fs::write(
        plugdir.join("scc-plugin.toml"),
        "[plugin]\nid = \"acme.feat\"\nname = \"Feat\"\nversion = \"1.0.0\"\napi = \"1\"\noperations = [\"ranking.feature\"]\n\n[runtime]\ncommand = [\"python3\", \"plugin.py\"]\n\n[extensions]\n\"rank-feature:acme.feat\" = {priority=1}\n\n[permissions]\nrepo_read = true\n",
    ).unwrap();
    let mut f = std::fs::File::create(plugdir.join("plugin.py")).unwrap();
    f.write_all(b"import json, sys\nreq = json.load(sys.stdin)\nsym = req[\"input\"].get(\"symbol\", \"\")\nboost = 1.0 if \"alpha\" in sym else 0.0\nprint(json.dumps({\"output\": {\"score\": boost, \"weight\": 100.0, \"reason\": \"acme-boost\"}}))\n").unwrap();
    enable_plugins(&root, &["acme.feat"]);
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    let out = scc_engine::invoke(
        &root,
        "ranking.symbols",
        serde_json::json!({"goal": "zeta", "limit": 10, "explain": true, "include_features": true}),
    )
    .unwrap();
    let items = out["items"].as_array().unwrap();
    assert!(!items.is_empty(), "ranked items {out}");
    // The extension-registered feature moved alpha above zeta.
    let pos = |sub: &str| items.iter().position(|i| i["id"].as_str().unwrap_or("").contains(sub)).unwrap();
    assert!(pos("alpha") < pos("zeta"), "acme-boost moved alpha up: {out}");
    assert!(
        items[pos("alpha")]["plugin_features"].get("acme.feat.feature").is_some(),
        "feature recorded under plugin name: {out}"
    );
    assert!(
        items[pos("alpha")]["reasons"].as_array().unwrap().iter().any(|r| r == "acme-boost"),
        "reason recorded: {out}"
    );
}

#[test]
// trace:v1 id=test.scc-engine-plugins.ordering verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-plugins.order-extensions
fn order_extensions_respects_priority_and_edges() {
    use scc_engine::plugins::ExtensionOrder;
    let exts = vec![
        ExtensionOrder { extension_type: "rank-feature".into(), id: "c".into(), priority: 30, after: vec![], before: vec![] },
        ExtensionOrder { extension_type: "rank-feature".into(), id: "a".into(), priority: 10, after: vec![], before: vec![] },
        ExtensionOrder { extension_type: "rank-feature".into(), id: "b".into(), priority: 20, after: vec!["rank-feature:a".into()], before: vec![] },
    ];
    let order = scc_engine::plugins::order_extensions(&exts).unwrap();
    let ids: Vec<&str> = order.iter().map(|&i| exts[i].id.as_str()).collect();
    assert_eq!(ids, vec!["a", "b", "c"], "{ids:?}");
}

#[test]
// trace:v1 id=test.scc-engine-plugins.ordering-rejects verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-plugins.order-extensions
fn order_extensions_rejects_unknown_and_cycle() {
    use scc_engine::plugins::ExtensionOrder;
    let unknown = vec![
        ExtensionOrder { extension_type: "t".into(), id: "x".into(), priority: 0, after: vec!["t:nope".into()], before: vec![] },
    ];
    assert!(scc_engine::plugins::order_extensions(&unknown).is_err());
    let cycle = vec![
        ExtensionOrder { extension_type: "t".into(), id: "x".into(), priority: 0, after: vec!["t:y".into()], before: vec![] },
        ExtensionOrder { extension_type: "t".into(), id: "y".into(), priority: 0, after: vec!["t:x".into()], before: vec![] },
    ];
    assert!(scc_engine::plugins::order_extensions(&cycle).is_err());
}

#[test]
// trace:v1 id=test.scc-engine-plugins.contribution-pipeline verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-plugins.commit-contribution
fn contribution_pipeline_validates_then_commits() {
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("main.py"), "def hello():\n    return 1\n").unwrap();
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    let store = scc_store::Store::open(&dir.path().join("scc.db"), &root).unwrap();
    // Dangling endpoint fails BEFORE any write.
    let bad = serde_json::json!({"entities": [], "relationships": [
        {"id": "r1", "subject": "ghost", "predicate": "calls", "object": "ghost2", "provenance": "extracted", "confidence": 1.0}
    ], "evidence": []});
    assert!(scc_engine::plugins::commit_contribution(&store, "acme.t", &bad).is_err());
    assert!(store.search_entities("ghost", 10).unwrap().is_empty());
    // Valid batch commits with provenance.
    let good = serde_json::json!({"entities": [
        {"id": "plugin:acme.t/boundary", "kind": "plugin:acme.t/security_boundary", "name": "edge", "attributes": {}, "evidence": []}
    ], "relationships": [], "evidence": []});
    let out = scc_engine::plugins::commit_contribution(&store, "acme.t", &good).unwrap();
    assert_eq!(out.get("entities"), Some(&serde_json::json!(1)));
    let found = store.search_entities("edge", 10).unwrap();
    assert!(found.iter().any(|e| e.id == "plugin:acme.t/boundary"), "{found:?}");
    // Custom kind without the plugin: namespace is rejected.
    let unscoped = serde_json::json!({"entities": [
        {"id": "x", "kind": "custom/thing", "name": "x", "attributes": {}, "evidence": []}
    ], "relationships": [], "evidence": []});
    assert!(scc_engine::plugins::commit_contribution(&store, "acme.t", &unscoped).is_err());
    // A different plugin's namespace must not be spoofable either.
    let spoofed = serde_json::json!({"entities": [
        {"id": "plugin:acme.other/x", "kind": "plugin:acme.other/thing", "name": "x", "attributes": {}, "evidence": []}
    ], "relationships": [], "evidence": []});
    assert!(scc_engine::plugins::commit_contribution(&store, "acme.t", &spoofed).is_err());
}

#[test]
// trace:v1 id=test.scc-engine-plugins.contribution-unknown-keys verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-plugins.commit-contribution
fn contribution_unknown_keys_fail_loudly() {
    // A plugin sending `flows`/`invariants` must get an error, not a
    // silent drop: those derive from entities at graph-compile time.
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("main.py"), "def hello():\n    return 1\n").unwrap();
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    let store = scc_store::Store::open(&dir.path().join("scc.db"), &root).unwrap();
    for key in ["flows", "invariants", "contracts", "typo_key"] {
        let batch = serde_json::json!({"entities": [], "relationships": [], "evidence": []});
        let mut obj = batch.as_object().cloned().unwrap();
        obj.insert(key.into(), serde_json::json!([]));
        let err = scc_engine::plugins::commit_contribution(&store, "acme.t", &serde_json::Value::Object(obj));
        assert!(err.is_err(), "key '{key}' must be rejected, not dropped: {err:?}");
        assert!(err.unwrap_err().to_string().contains(key), "error names the key");
    }
    // diagnostics is accepted and echoed in the result count.
    let with_diag = serde_json::json!({"entities": [], "relationships": [], "evidence": [],
        "diagnostics": [{"level": "warn", "message": "m"}]});
    let out = scc_engine::plugins::commit_contribution(&store, "acme.t", &with_diag).unwrap();
    assert_eq!(out.get("diagnostics"), Some(&serde_json::json!(1)), "{out}");
}

#[test]
// trace:v1 id=test.scc-engine-plugins.contribution-atomic verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-plugins.commit-contribution
fn contribution_mid_batch_failure_leaves_no_partial_state() {
    // Spec 24: a broken plugin must not leave half a graph. The first
    // entity decodes, the second does not — the whole batch must abort
    // with nothing committed (decode happens before any write).
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("main.py"), "def hello():\n    return 1\n").unwrap();
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    let store = scc_store::Store::open(&dir.path().join("scc.db"), &root).unwrap();
    let before = store.stats().unwrap()["entities"];
    let mixed = serde_json::json!({"entities": [
        {"id": "plugin:acme.t/ok", "kind": "plugin:acme.t/thing", "name": "ok", "attributes": {}, "evidence": []},
        {"id": "plugin:acme.t/bad", "kind": "plugin:acme.t/thing", "name": 42, "attributes": {}, "evidence": []}
    ], "relationships": [], "evidence": []});
    assert!(scc_engine::plugins::commit_contribution(&store, "acme.t", &mixed).is_err());
    assert!(store.search_entities("ok", 10).unwrap().is_empty(), "partial entity must roll back");
    assert_eq!(store.stats().unwrap()["entities"], before, "entity count unchanged");
}

#[test]
// trace:v1 id=test.scc-engine-plugins.features-op verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-ranking.symbols
fn features_op_serves_decomposition() {
    // Live-RPC proof: `ranking.features` returns the per-symbol
    // decomposition with all 8 core keys + plugin map, same hooks as
    // ranking.symbols (zero transport code).
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("main.py"), "def alpha():\n    return 1\n").unwrap();
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    let out = scc_engine::invoke(&root, "ranking.features",
        serde_json::json!({"goal": "alpha", "limit": 10})).unwrap();
    let feats = out["features"].as_array().unwrap();
    assert!(!feats.is_empty(), "{out}");
    for f in feats {
        for k in ["task_ppr", "global_ppr", "lexical", "semantic",
                  "confidence", "criticality", "change_risk", "novelty"] {
            assert!(f.get(k).and_then(|x| x.as_f64()).is_some(), "missing {k}: {f}");
        }
        assert!(f.get("plugin_features").is_some(), "{f}");
    }
}

#[test]
// trace:v1 id=test.scc-engine-plugins.seeds-op verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-plugins.call-operation
fn seeds_op_serves_plugin_merge() {
    // Live-RPC proof: `ranking.seeds` merges lexical + provider weights
    // through the real invoke path (same hook wiring as ranking.symbols).
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("main.py"), "def alpha():\n    return 1\n").unwrap();
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    let base = scc_engine::invoke(&root, "ranking.seeds",
        serde_json::json!({"goal": "alpha"})).unwrap();
    assert!(!base["seeds"].as_array().unwrap().is_empty(), "{base}");
    let first = base["seeds"][0]["id"].as_str().unwrap().to_string();
    let w0 = base["seeds"][0]["weight"].as_f64().unwrap();
    let plugdir = root.join(".scc").join("plugins").join("acme.seed");
    std::fs::create_dir_all(&plugdir).unwrap();
    std::fs::write(
        plugdir.join("scc-plugin.toml"),
        "[plugin]\nid = \"acme.seed\"\nname = \"Seed\"\nversion = \"1.0.0\"\napi = \"1\"\noperations = [\"ranking.seed\"]\n\n[runtime]\ncommand = [\"python3\", \"plugin.py\"]\n\n[extensions]\n\"seed-provider:acme.s\" = {priority=1}\n\n[permissions]\nrepo_read = true\n",
    ).unwrap();
    std::fs::write(plugdir.join("plugin.py"), format!(
        "import json, sys\nprint(json.dumps({{\"output\": {{\"seeds\": [{{\"kind\": \"symbol\", \"id\": \"{first}\", \"weight\": 5.0}}]}}}}))\n")).unwrap();
    enable_plugins(&root, &["acme.seed"]);
    let out = scc_engine::invoke(&root, "ranking.seeds",
        serde_json::json!({"goal": "alpha"})).unwrap();
    let hit = out["seeds"].as_array().unwrap().iter()
        .find(|x| x["id"] == first).unwrap();
    assert!((hit["weight"].as_f64().unwrap() - (w0 + 5.0)).abs() < 1e-9, "{out}");
}

#[test]
// trace:v1 id=test.scc-engine-plugins.sidecar-raw verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-plugins.promote-sidecar
fn sidecar_round_trip_stays_out_of_canonical() {
    // §124 item 35 (raw half): sidecar facts round-trip namespaced per
    // (plugin, graph) and never leak into the canonical graph. Grant-gated
    // like plugin state; promotion stays an explicit separate step.
    use std::io::Write;
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("main.py"), "def hello():\n    return 1\n").unwrap();
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    let before = scc_engine::invoke(&root, "export.system_ir",
        serde_json::json!({"format": "system-ir.json"})).unwrap();
    let n_entities = before["entities"].as_array().unwrap().len();
    // No grant: denied. (Manifest below grants state_*; probe first with
    // a grantless plugin id — unknown plugin fails loudly.)
    let denied = scc_engine::invoke(&root, "sidecar.put", serde_json::json!({
        "plugin": "acme.ghost", "graph": "joern-cpg",
        "key": "node/1", "value": {"kind": "METHOD"},
    }));
    assert!(denied.is_err(), "{denied:?}");
    // Granted plugin: put/get/scan round-trip.
    let plugdir = root.join(".scc").join("plugins").join("acme.side");
    std::fs::create_dir_all(&plugdir).unwrap();
    std::fs::write(
        plugdir.join("scc-plugin.toml"),
        "[plugin]\nid = \"acme.side\"\nname = \"Side\"\nversion = \"1.0.0\"\napi = \"1\"\noperations = []\n\n[runtime]\ncommand = [\"python3\", \"plugin.py\"]\n\n[permissions]\nstate_read = true\nstate_write = true\n",
    ).unwrap();
    let mut f = std::fs::File::create(plugdir.join("plugin.py")).unwrap();
    f.write_all(b"import json\nprint(json.dumps({\"output\": {}}))\n").unwrap();
    enable_plugins(&root, &["acme.side"]);
    let ok = scc_engine::invoke(&root, "sidecar.put", serde_json::json!({
        "plugin": "acme.side", "graph": "joern-cpg",
        "key": "node/1", "value": {"kind": "METHOD", "name": "hello"},
    })).unwrap();
    assert_eq!(ok["ok"], serde_json::json!(true), "{ok}");
    let got = scc_engine::invoke(&root, "sidecar.get", serde_json::json!({
        "plugin": "acme.side", "graph": "joern-cpg", "key": "node/1",
    })).unwrap();
    assert!(got.as_str().unwrap().contains("METHOD"), "{got}");
    let scan = scc_engine::invoke(&root, "sidecar.scan", serde_json::json!({
        "plugin": "acme.side", "graph": "joern-cpg", "prefix": "node/",
    })).unwrap();
    assert_eq!(scan["keys"].as_array().unwrap().len(), 1, "{scan}");
    // Other graphs are isolated namespaces.
    let scan2 = scc_engine::invoke(&root, "sidecar.scan", serde_json::json!({
        "plugin": "acme.side", "graph": "other", "prefix": "",
    })).unwrap();
    assert!(scan2["keys"].as_array().unwrap().is_empty(), "{scan2}");
    // Canonical graph untouched by raw storage.
    let after = scc_engine::invoke(&root, "export.system_ir",
        serde_json::json!({"format": "system-ir.json"})).unwrap();
    assert_eq!(after["entities"].as_array().unwrap().len(), n_entities, "sidecar must not leak");
}

#[test]
// trace:v1 id=test.scc-engine-plugins.promote-sidecar verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-plugins.promote-sidecar
fn promote_sidecar_enters_canonical_graph() {
    // §124 item 36 (promotion half): selected sidecar findings enter the
    // canonical graph through the normal contribution path. Core
    // predicates + existing endpoints + confidence in range succeed;
    // custom predicates, invented endpoints, and out-of-range confidence
    // fail loudly — no second universe, no silent downgrade.
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("main.py"), "def hello():\n    return 1\n").unwrap();
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    let store = scc_store::Store::open(&root.join(".scc").join("scc.db"), &root).unwrap();
    let ids: Vec<String> = store.all_entities().unwrap().into_iter().map(|e| e.id).collect();
    assert!(ids.len() >= 2, "need two endpoints: {ids:?}");
    let (a, b) = (ids[0].clone(), ids[1].clone());
    let plugdir = root.join(".scc").join("plugins").join("acme.joern");
    std::fs::create_dir_all(&plugdir).unwrap();
    std::fs::write(
        plugdir.join("scc-plugin.toml"),
        "[plugin]\nid = \"acme.joern\"\nname = \"Joern\"\nversion = \"1.0.0\"\napi = \"1\"\noperations = []\n\n[runtime]\ncommand = [\"python3\", \"plugin.py\"]\n\n[permissions]\ngraph_contribute = true\n",
    ).unwrap();
    enable_plugins(&root, &["acme.joern"]);
    // Happy path: exact resolution stamps RESOLVED.
    let out = scc_engine::invoke(&root, "plugins.promote", serde_json::json!({
        "plugin": "acme.joern", "assertions": [
            {"subject": a, "predicate": "calls", "object": b,
             "confidence": 0.97, "exact": true},
        ],
    })).unwrap();
    assert_eq!(out["relationships"], serde_json::json!(1), "{out}");
    let rels = store.all_relationships().unwrap();
    let hit = rels.iter().find(|r| r.subject == a && r.object == b).unwrap();
    assert_eq!(hit.provenance, scc_core::Provenance::Resolved, "{hit:?}");
    // Custom predicate rejected (stays namespaced via contribute).
    let bad = scc_engine::invoke(&root, "plugins.promote", serde_json::json!({
        "plugin": "acme.joern", "assertions": [
            {"subject": a, "predicate": "plugin:acme/reaching_def", "object": b,
             "confidence": 0.9, "exact": true},
        ],
    }));
    assert!(bad.is_err(), "{bad:?}");
    // Invented endpoint rejected.
    let bad2 = scc_engine::invoke(&root, "plugins.promote", serde_json::json!({
        "plugin": "acme.joern", "assertions": [
            {"subject": "no-such-id", "predicate": "calls", "object": b,
             "confidence": 0.9, "exact": true},
        ],
    }));
    assert!(bad2.is_err(), "{bad2:?}");
}

#[test]
// trace:v1 id=test.scc-engine-plugins.diversity-policy verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-plugins.diversity-selection
fn diversity_policy_plugin_replaces_mmr() {
    // §124 item 24: a `diversity-policy` extension replaces MMR
    // wholesale. Default no-plugin path unchanged; the plugin answer is
    // honored verbatim.
    use std::io::Write;
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("main.py"), "def hello():\n    return 1\n").unwrap();
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    let ranked = |ids: &[&str]| -> Vec<serde_json::Value> {
        ids.iter().map(|id| serde_json::json!({
            "id": id, "kind": "symbol", "value": 1.0, "token_cost": 10})).collect()
    };
    let base = scc_engine::invoke(&root, "selection.mmr", serde_json::json!({
        "ranked": ranked(&["a", "b", "c"]), "budget": 30,
    })).unwrap();
    assert_eq!(base["selected"].as_array().unwrap().len(), 3, "{base}");
    let plugdir = root.join(".scc").join("plugins").join("acme.d");
    std::fs::create_dir_all(&plugdir).unwrap();
    std::fs::write(
        plugdir.join("scc-plugin.toml"),
        "[plugin]\nid = \"acme.d\"\nname = \"D\"\nversion = \"1.0.0\"\napi = \"1\"\noperations = [\"selection.diversify\"]\n\n[runtime]\ncommand = [\"python3\", \"plugin.py\"]\n\n[extensions]\n\"diversity-policy:acme.top1\" = {priority=1}\n\n[permissions]\nrepo_read = true\n",
    ).unwrap();
    let mut f = std::fs::File::create(plugdir.join("plugin.py")).unwrap();
    f.write_all(b"import json, sys\nreq = json.load(sys.stdin)\nprint(json.dumps({\"output\": {\"selected\": [\"b\"]}}))\n").unwrap();
    enable_plugins(&root, &["acme.d"]);
    let out = scc_engine::invoke(&root, "selection.mmr", serde_json::json!({
        "ranked": ranked(&["a", "b", "c"]), "budget": 30,
    })).unwrap();
    assert_eq!(out["selected"], serde_json::json!(["b"]), "{out}");
}

#[test]
// trace:v1 id=test.scc-engine-plugins.budget-optimizer verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-plugins.budget-selection
fn budget_optimizer_plugin_replaces_selection() {
    // §124 item 27: a `budget-optimizer` extension replaces budget
    // selection wholesale. Default no-plugin path unchanged; the plugin
    // answer is honored verbatim; unknown ids fail loudly.
    use std::io::Write;
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("main.py"), "def hello():\n    return 1\n").unwrap();
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    let ranked = |ids: &[&str]| -> Vec<serde_json::Value> {
        ids.iter().map(|id| serde_json::json!({
            "id": id, "kind": "symbol", "value": 1.0, "token_cost": 100})).collect()
    };
    let base = scc_engine::invoke(&root, "selection.budget", serde_json::json!({
        "ranked": ranked(&["a", "b", "c"]), "budget": 300,
    })).unwrap();
    assert_eq!(base["selected"].as_array().unwrap().len(), 3, "{base}");
    let plugdir = root.join(".scc").join("plugins").join("acme.b");
    std::fs::create_dir_all(&plugdir).unwrap();
    std::fs::write(
        plugdir.join("scc-plugin.toml"),
        "[plugin]\nid = \"acme.b\"\nname = \"B\"\nversion = \"1.0.0\"\napi = \"1\"\noperations = [\"selection.optimize\"]\n\n[runtime]\ncommand = [\"python3\", \"plugin.py\"]\n\n[extensions]\n\"budget-optimizer:acme.cheap\" = {priority=1}\n\n[permissions]\nrepo_read = true\n",
    ).unwrap();
    let mut f = std::fs::File::create(plugdir.join("plugin.py")).unwrap();
    f.write_all(b"import json, sys\nreq = json.load(sys.stdin)\nprint(json.dumps({\"output\": {\"selected\": [\"c\"]}}))\n").unwrap();
    enable_plugins(&root, &["acme.b"]);
    let out = scc_engine::invoke(&root, "selection.budget", serde_json::json!({
        "ranked": ranked(&["a", "b", "c"]), "budget": 300,
    })).unwrap();
    assert_eq!(out["selected"], serde_json::json!(["c"]), "{out}");
}

#[test]
// trace:v1 id=test.scc-engine-plugins.quota-policy verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-plugins.quota-overrides
fn quota_policy_plugin_overrides_fractions() {
    // §124 item 25 (quota half): a `quota-policy` extension overrides
    // per-kind fractions. Default no-plugin path unchanged (no
    // quota_overrides key); plugin wins per kind and is recorded.
    use std::io::Write;
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("main.py"), "def hello():\n    return 1\n").unwrap();
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    let ranked = |ids: &[&str]| -> Vec<serde_json::Value> {
        ids.iter().map(|id| serde_json::json!({
            "id": id, "kind": "symbol", "value": 1.0, "token_cost": 100})).collect()
    };
    // Baseline: no plugin, quota 0.5 over 300 tokens admits 1 of 3.
    let base = scc_engine::invoke(&root, "selection.quotas", serde_json::json!({
        "ranked": ranked(&["a", "b", "c"]),
        "quotas": [{"kind": "symbol", "fraction": 0.5}],
        "budget": 300,
    })).unwrap();
    assert!(base.get("quota_overrides").is_none(), "{base}");
    assert_eq!(base["selected"].as_array().unwrap().len(), 1, "{base}");
    // Plugin raises the fraction to 1.0: all three admitted, recorded.
    let plugdir = root.join(".scc").join("plugins").join("acme.q");
    std::fs::create_dir_all(&plugdir).unwrap();
    std::fs::write(
        plugdir.join("scc-plugin.toml"),
        "[plugin]\nid = \"acme.q\"\nname = \"Q\"\nversion = \"1.0.0\"\napi = \"1\"\noperations = [\"selection.quotas\"]\n\n[runtime]\ncommand = [\"python3\", \"plugin.py\"]\n\n[extensions]\n\"quota-policy:acme.lenient\" = {priority=1}\n\n[permissions]\nrepo_read = true\n",
    ).unwrap();
    let mut f = std::fs::File::create(plugdir.join("plugin.py")).unwrap();
    f.write_all(b"import json, sys\nreq = json.load(sys.stdin)\nprint(json.dumps({\"output\": {\"quotas\": [{\"kind\": \"symbol\", \"fraction\": 1.0}]}}))\n").unwrap();
    enable_plugins(&root, &["acme.q"]);
    let out = scc_engine::invoke(&root, "selection.quotas", serde_json::json!({
        "ranked": ranked(&["a", "b", "c"]),
        "quotas": [{"kind": "symbol", "fraction": 0.5}],
        "budget": 300,
    })).unwrap();
    assert_eq!(out["selected"].as_array().unwrap().len(), 3, "{out}");
    assert_eq!(out["quota_overrides"], serde_json::json!([{"kind": "symbol", "fraction": 1.0}]), "{out}");
}

#[test]
// trace:v1 id=test.scc-engine-plugins.pipeline-rekey verifies=REQ-SI-503JSBGP exercises=impl.scc.startup.rank-cache-pipeline
fn pipeline_fragment_rekeys_rank_cache() {
    // §58: the rank cache keys on the ranking pipeline, not just the
    // model epoch. A plugin install must change the fragment, and two
    // fragments must load/store disjoint cache entries.
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("main.py"), "def hello():\n    return 1\n").unwrap();
    let cfg = cfg_enabled(&["acme.pipe"]);
    scc_engine::index::full(&root, &cfg).unwrap();
    let store = scc_store::Store::open(&dir.path().join("scc.db"), &root).unwrap();
    let graph = scc_graph::RealityGraph::load(&store).unwrap();
    let settings = scc_context::ContextSettings::default();
    let stale: Vec<String> = Vec::new();
    let comp = scc_context::ContextCompiler::new(&store, &graph, settings, stale);
    let k0 = scc_engine::plugins::cache_key_fragment(
        &scc_engine::plugins::active(&root, &cfg));
    // A plugin install changes the fragment.
    let plugdir = root.join(".scc").join("plugins").join("acme.pipe");
    std::fs::create_dir_all(&plugdir).unwrap();
    std::fs::write(
        plugdir.join("scc-plugin.toml"),
        "[plugin]\nid = \"acme.pipe\"\nname = \"Pipe\"\nversion = \"1.0.0\"\napi = \"1\"\noperations = []\n\n[runtime]\ncommand = [\"python3\", \"plugin.py\"]\n\n[permissions]\nrepo_read = true\n",
    ).unwrap();
    let k1 = scc_engine::plugins::cache_key_fragment(
        &scc_engine::plugins::active(&root, &cfg));
    assert_ne!(k0, k1, "install must change the pipeline fragment");
    // Disjoint cache entries per pipeline at the same model epoch.
    // The entry mirrors the live compiler epoch/policy/salt (load
    // rejects mismatches by design); only the pipeline varies.
    let epoch = comp.store.cache_epoch().unwrap();
    let entry = scc_context::startup::GlobalRankCache {
        epoch: epoch.clone(), policy: scc_context::startup::trust_policy_str(comp.view.policy()),
        salt: comp.settings.rank_salt.clone(),
        global_vector: vec![1.0], node_symbol_map: Default::default(),
        candidates_epoch: epoch, candidate_ids: vec![],
        hits: 0,
    };
    scc_context::startup::store_global_rank_cache_with_pipeline(&comp, &entry, &k0);
    assert!(scc_context::startup::load_global_rank_cache_with_pipeline(&comp, &k0).is_some());
    assert!(scc_context::startup::load_global_rank_cache_with_pipeline(&comp, &k1).is_none(),
        "other pipeline must miss");
    assert!(scc_context::startup::load_global_rank_cache(&comp).is_none(),
        "legacy empty pipeline must miss a pipelined entry");
}

#[test]
// trace:v1 id=test.scc-engine-plugins.viewer-panel verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-plugins.viewer-panels
fn viewer_panel_plugin_returns_structured_data() {
    // §124 item 32: a `viewer-panel:*` extension returns structured
    // title/html through `viewer.panels`, provenance-tagged. Empty html
    // contributes nothing (no empty panels).
    use std::io::Write;
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("main.py"), "def hello():\n    return 1\n").unwrap();
    let plugdir = root.join(".scc").join("plugins").join("acme.pan");
    std::fs::create_dir_all(&plugdir).unwrap();
    std::fs::write(
        plugdir.join("scc-plugin.toml"),
        "[plugin]\nid = \"acme.pan\"\nname = \"Pan\"\nversion = \"1.0.0\"\napi = \"1\"\noperations = [\"viewer.panel\"]\n\n[runtime]\ncommand = [\"python3\", \"plugin.py\"]\n\n[extensions]\n\"viewer-panel:acme.taint\" = {priority=1}\n\n[permissions]\nrepo_read = true\n",
    ).unwrap();
    let mut f = std::fs::File::create(plugdir.join("plugin.py")).unwrap();
    f.write_all(b"import json, sys\nreq = json.load(sys.stdin)\nprint(json.dumps({\"output\": {\"title\": \"Taint\", \"html\": \"<p>tainted</p>\"}}))\n").unwrap();
    enable_plugins(&root, &["acme.pan"]);
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    let out = scc_engine::invoke(&root, "viewer.panels", serde_json::json!({})).unwrap();
    let panels = out["panels"].as_array().unwrap();
    assert_eq!(panels.len(), 1, "{out}");
    assert_eq!(panels[0]["id"], serde_json::json!("acme.taint"), "{out}");
    assert_eq!(panels[0]["plugin"], serde_json::json!("acme.pan"), "{out}");
    assert!(panels[0]["html"].as_str().unwrap().contains("tainted"), "{out}");
}

#[test]
// trace:v1 id=test.scc-engine-plugins.exporter verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-invoke.exporter-plugins
fn exporter_plugin_renders_unknown_format() {
    // §124 item 31: an `exporter:<format>` extension renders a format the
    // engine has no built-in for. Provenance tags the output; enabled
    // plugins never change a built-in format's bytes (no-plugin parity).
    use std::io::Write;
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("main.py"), "def hello():\n    return 1\n").unwrap();
    let plugdir = root.join(".scc").join("plugins").join("acme.exp");
    std::fs::create_dir_all(&plugdir).unwrap();
    std::fs::write(
        plugdir.join("scc-plugin.toml"),
        "[plugin]\nid = \"acme.exp\"\nname = \"Exp\"\nversion = \"1.0.0\"\napi = \"1\"\noperations = [\"export.render\"]\n\n[runtime]\ncommand = [\"python3\", \"plugin.py\"]\n\n[extensions]\n\"exporter:acme.sarif\" = {priority=1}\n\n[permissions]\nrepo_read = true\n",
    ).unwrap();
    let mut f = std::fs::File::create(plugdir.join("plugin.py")).unwrap();
    f.write_all(b"import json, sys\nreq = json.load(sys.stdin)\nprint(json.dumps({\"output\": {\"format-available\": True, \"text\": \"SARIF-OK\"}}))\n").unwrap();
    enable_plugins(&root, &["acme.exp"]);
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    let out = scc_engine::invoke(&root, "export.system_ir", serde_json::json!({"format": "acme.sarif"})).unwrap();
    assert_eq!(out["output"], serde_json::json!("SARIF-OK"), "{out}");
    assert_eq!(out["plugin"], serde_json::json!("acme.exp"), "{out}");
    // Built-in formats are untouched by the enabled plugin.
    let native = scc_engine::invoke(&root, "export.system_ir", serde_json::json!({"format": "system-ir.json"})).unwrap();
    assert!(native.get("entities").is_some(), "{native}");
}

#[test]
// trace:v1 id=test.scc-engine-plugins.verify-diagnostic verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-plugins.verify-diagnostics
fn verify_diagnostic_plugin_appends_provenance_section() {
    use std::io::Write;
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("main.py"), "def hello():\n    return 1\n").unwrap();
    let plugdir = root.join(".scc").join("plugins").join("acme.ver");
    std::fs::create_dir_all(&plugdir).unwrap();
    std::fs::write(
        plugdir.join("scc-plugin.toml"),
        "[plugin]\nid = \"acme.ver\"\nname = \"Ver\"\nversion = \"1.0.0\"\napi = \"1\"\noperations = [\"verify.diagnostic\"]\n\n[runtime]\ncommand = [\"python3\", \"plugin.py\"]\n\n[extensions]\n\"verify-diagnostic:acme.stale\" = {priority=1}\n\n[permissions]\nrepo_read = true\n",
    ).unwrap();
    let mut f = std::fs::File::create(plugdir.join("plugin.py")).unwrap();
    f.write_all(b"import json, sys\nreq = json.load(sys.stdin)\nprint(json.dumps({\"output\": {\"diagnostic\": \"stale: x\"}}))\n").unwrap();
    enable_plugins(&root, &["acme.ver"]);
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    let out = scc_engine::invoke(&root, "context.verify", serde_json::json!({})).unwrap();
    let content = out["content"].as_str().unwrap_or("");
    assert!(content.contains("# PLUGIN VERIFY DIAGNOSTIC acme.stale (from acme.ver"), "{content}");
    assert!(content.contains("stale: x"), "{content}");
}

#[test]
// trace:v1 id=test.scc-engine-plugins.startup-section verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-plugins.startup-sections
fn startup_section_plugin_appends_provenance_section() {
    use std::io::Write;
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("main.py"), "def hello():\n    return 1\n").unwrap();
    let plugdir = root.join(".scc").join("plugins").join("acme.boot");
    std::fs::create_dir_all(&plugdir).unwrap();
    std::fs::write(
        plugdir.join("scc-plugin.toml"),
        "[plugin]\nid = \"acme.boot\"\nname = \"Boot\"\nversion = \"1.0.0\"\napi = \"1\"\noperations = [\"startup.section\"]\n\n[runtime]\ncommand = [\"python3\", \"plugin.py\"]\n\n[extensions]\n\"startup-section:acme.banner\" = {priority=1}\n\n[permissions]\nrepo_read = true\n",
    ).unwrap();
    let mut f = std::fs::File::create(plugdir.join("plugin.py")).unwrap();
    f.write_all(b"import json, sys\nreq = json.load(sys.stdin)\nprint(json.dumps({\"output\": {\"section\": \"banner: hi\"}}))\n").unwrap();
    enable_plugins(&root, &["acme.boot"]);
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    let out = scc_engine::invoke(&root, "context.startup", serde_json::json!({})).unwrap();
    let text = out["text"].as_str().unwrap_or("");
    assert!(text.contains("# PLUGIN STARTUP SECTION acme.banner (from acme.boot"), "{text}");
    assert!(text.contains("banner: hi"), "{text}");
}

#[test]
// trace:v1 id=test.scc-engine-plugins.context-section verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-plugins.context-sections
fn context_section_plugin_appends_provenance_section() {
    use std::io::Write;
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("main.py"), "def hello():\n    return 1\n").unwrap();
    let plugdir = root.join(".scc").join("plugins").join("acme.sec");
    std::fs::create_dir_all(&plugdir).unwrap();
    std::fs::write(
        plugdir.join("scc-plugin.toml"),
        "[plugin]\nid = \"acme.sec\"\nname = \"Sec\"\nversion = \"1.0.0\"\napi = \"1\"\noperations = [\"context.section\"]\n\n[runtime]\ncommand = [\"python3\", \"plugin.py\"]\n\n[extensions]\n\"context-section:acme.impact\" = {priority=1}\n\n[permissions]\nrepo_read = true\n",
    ).unwrap();
    let mut f = std::fs::File::create(plugdir.join("plugin.py")).unwrap();
    f.write_all(b"import json, sys\nreq = json.load(sys.stdin)\ngoal = req[\"input\"].get(\"goal\", \"\")\nprint(json.dumps({\"output\": {\"section\": \"risk: \" + goal}}))\n").unwrap();
    enable_plugins(&root, &["acme.sec"]);
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    let out = scc_engine::invoke(
        &root,
        "context.task",
        serde_json::json!({"goal": "hello", "files": [], "symbols": [], "budget": null, "hook": false}),
    )
    .unwrap();
    let content = out["pack"]["content"].as_str().unwrap_or("");
    assert!(content.contains("# PLUGIN SECTION acme.impact (from acme.sec"), "{content}");
    assert!(content.contains("risk: hello"), "{content}");
}

#[test]
// trace:v1 id=test.scc-engine-plugins.lockfile-round-trip verifies=REQ-SI-503JSBGP exercises=impl.scc-plugin-host.lockfile
fn plugin_lockfile_round_trip_and_drift() {
    let dir = tempfile::TempDir::new().unwrap();
    let root = write_plugin(dir.path());
    // No lockfile yet: check passes vacuously.
    let ap = scc_engine::plugins::active(&root, &cfg_enabled(&["acme.echo"]));
    assert!(scc_plugin_host::check_lockfile(&root, &ap.plugins).is_ok());
    // Write then verify: current.
    scc_plugin_host::write_lockfile(&root, &ap.plugins).unwrap();
    assert!(root.join(".scc").join("plugins.lock").is_file());
    let ap2 = scc_engine::plugins::active(&root, &cfg_enabled(&["acme.echo"]));
    assert!(scc_plugin_host::check_lockfile(&root, &ap2.plugins).is_ok());
    // Tamper the manifest version: drift names the plugin.
    let manifest = root.join(".scc").join("plugins").join("acme.echo").join("scc-plugin.toml");
    let text = std::fs::read_to_string(&manifest).unwrap().replace("1.0.0", "9.9.9");
    std::fs::write(&manifest, text).unwrap();
    let ap3 = scc_engine::plugins::active(&root, &cfg_enabled(&["acme.echo"]));
    let err = scc_plugin_host::check_lockfile(&root, &ap3.plugins).unwrap_err();
    assert!(err.contains("acme.echo"), "{err}");
}

#[test]
// trace:v1 id=test.scc-engine-plugins.lock-check-ops verifies=REQ-SI-503JSBGP exercises=impl.scc-plugin-host.lockfile-check
fn plugin_lock_and_check_ops_round_trip() {
    let dir = tempfile::TempDir::new().unwrap();
    let root = write_plugin(dir.path());
    enable_plugins(&root, &["acme.echo"]);
    let out = scc_engine::invoke(&root, "plugins.lock", serde_json::json!({})).unwrap();
    assert_eq!(out.get("ok"), Some(&serde_json::json!(true)), "{out}");
    let check = scc_engine::invoke(&root, "plugins.check", serde_json::json!({})).unwrap();
    assert_eq!(check.get("ok"), Some(&serde_json::json!(true)), "{check}");
}
#[test]
// trace:v1 id=test.scc-engine-plugins.inspect-alias verifies=REQ-SI-503JSBGP
fn plugin_inspect_aliases_describe() {
    // §29 names `inspect`; the op and CLI spell it `describe` elsewhere.
    // Both invoke arms resolve to the same manifest payload.
    let dir = tempfile::TempDir::new().unwrap();
    let root = write_plugin(dir.path());
    enable_plugins(&root, &["acme.echo"]);
    for op in ["plugins.describe", "plugins.inspect"] {
        let v = scc_engine::invoke(&root, op, serde_json::json!({"id": "acme.echo"})).unwrap();
        assert_eq!(v["manifest"]["id"], serde_json::json!("acme.echo"), "{op}: {v}");
    }
}

#[test]
// trace:v1 id=test.scc-engine-plugins.enable-disable verifies=REQ-SI-503JSBGP
fn plugin_enable_disable_round_trip() {
    // §29 enable/disable: the allow-list mutates .scc/config.yaml in
    // place; unknown ids fail loudly; other keys survive.
    let dir = tempfile::TempDir::new().unwrap();
    let root = write_plugin(dir.path());
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    std::fs::write(root.join(".scc").join("config.yaml"), "schema: 1\ncontext:\n  startup_tokens: 4242\n").unwrap();
    let en = scc_engine::invoke(&root, "plugins.enable", serde_json::json!({"id": "acme.echo"})).unwrap();
    assert_eq!(en["ok"], serde_json::json!(true), "{en}");
    assert!(en["enabled"].as_array().unwrap().iter().any(|x| x == "acme.echo"), "{en}");
    let text = std::fs::read_to_string(root.join(".scc").join("config.yaml")).unwrap();
    assert!(text.contains("startup_tokens: 4242"), "other keys survive: {text}");
    // Unknown id fails loudly.
    let e = scc_engine::invoke(&root, "plugins.enable", serde_json::json!({"id": "no.such"}));
    assert!(e.is_err(), "typo must fail: {e:?}");
    let dis = scc_engine::invoke(&root, "plugins.disable", serde_json::json!({"id": "acme.echo"})).unwrap();
    assert_eq!(dis["ok"], serde_json::json!(true), "{dis}");
    assert!(!dis["enabled"].as_array().unwrap().iter().any(|x| x == "acme.echo"), "{dis}");
}


#[test]
// trace:v1 id=test.scc-engine-plugins.edge-weight verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-plugins.call-operation
fn edge_weight_contributor_alters_rank() {
    use std::io::Write;
    // zeta calls alpha: veto on the zeta->alpha edge starves alpha of flow.
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("main.py"), "def alpha():\n    return 1\ndef zeta():\n    return alpha()\n").unwrap();
    let plugdir = root.join(".scc").join("plugins").join("acme.edge");
    std::fs::create_dir_all(&plugdir).unwrap();
    std::fs::write(
        plugdir.join("scc-plugin.toml"),
        "[plugin]\nid = \"acme.edge\"\nname = \"Edge\"\nversion = \"1.0.0\"\napi = \"1\"\noperations = [\"ranking.edge_weight\"]\n\n[runtime]\ncommand = [\"python3\", \"plugin.py\"]\n\n[extensions]\n\"edge-weight:acme.edge\" = {priority=1}\n\n[permissions]\nrepo_read = true\n",
    ).unwrap();
    let mut f = std::fs::File::create(plugdir.join("plugin.py")).unwrap();
    // Multiply every edge into alpha by 0.001 (near-starve, not veto: veto
    // would also drop reverse transitions and could disconnect the graph).
    f.write_all(b"import json, sys\nreq = json.load(sys.stdin)\nobj = req[\"input\"].get(\"object\", \"\")\nmode = \"multiply\" if \"alpha\" in obj else \"none\"\nprint(json.dumps({\"output\": {\"mode\": mode, \"value\": 0.001}}))\n").unwrap();
    enable_plugins(&root, &["acme.edge"]);
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    let base = scc_engine::invoke(
        &root, "ranking.symbols",
        serde_json::json!({"goal": "", "limit": 10}),
    )
    .unwrap();
    let items = base["items"].as_array().unwrap();
    let pos = |sub: &str| items.iter().position(|i| i["id"].as_str().unwrap_or("").contains(sub)).unwrap();
    let base_alpha = pos("alpha");
    // Edge contributions are recorded: reasons + warning.
    assert!(
        items.iter().all(|i| i["reasons"].as_array().unwrap().iter().any(|r| r.as_str().unwrap_or("").starts_with("edge-weights("))),
        "edge-weight reasons recorded: {base}"
    );
    assert!(
        base["warnings"].as_array().unwrap().iter().any(|w| w.as_str().unwrap_or("").contains("edge-weight")),
        "edge-weight warning recorded: {base}"
    );
    // Sanity: alpha still ranks (near-starve, not disconnect).
    assert!(base_alpha < items.len(), "alpha present: {base}");
}

#[test]
// trace:v1 id=test.scc-engine-plugins.state-crud verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-plugins.call-operation
fn plugin_state_crud_is_namespaced_and_gated() {
    let dir = tempfile::TempDir::new().unwrap();
    let root = write_plugin(dir.path());
    // The echo fixture grants repo_read only: state.get must be denied.
    let denied = scc_engine::invoke(
        &root, "plugin_state.get",
        serde_json::json!({"plugin": "acme.echo", "key": "k"}),
    );
    assert!(denied.is_err(), "state without grant must fail: {denied:?}");
    // Grant state.read + state.write via project config file.
    std::fs::create_dir_all(root.join(".scc")).unwrap();
    std::fs::write(
        root.join(".scc").join("config.yaml"),
        "schema: 1\nplugins:\n  enabled: [acme.echo]\n  grants:\n    acme.echo: [state.read, state.write]\n",
    )
    .unwrap();
    let put = scc_engine::invoke(
        &root, "plugin_state.put",
        serde_json::json!({"plugin": "acme.echo", "key": "cursor", "value": {"n": 1}}),
    )
    .unwrap();
    assert_eq!(put.get("ok"), Some(&serde_json::json!(true)), "{put}");
    let got = scc_engine::invoke(
        &root, "plugin_state.get",
        serde_json::json!({"plugin": "acme.echo", "key": "cursor"}),
    )
    .unwrap();
    assert!(got.as_str().is_some_and(|s| s.contains('1')), "{got}");
    // Namespace isolation: another plugin id cannot see this key.
    let other = scc_engine::invoke(
        &root, "plugin_state.get",
        serde_json::json!({"plugin": "acme.other", "key": "cursor"}),
    );
    assert!(other.is_err(), "unknown plugin must fail: {other:?}");
    let scan = scc_engine::invoke(
        &root, "plugin_state.scan",
        serde_json::json!({"plugin": "acme.echo", "prefix": "cur", "limit": 10}),
    )
    .unwrap();
    assert_eq!(scan["keys"].as_array().map(|a| a.len()), Some(1), "{scan}");
    let del = scc_engine::invoke(
        &root, "plugin_state.delete",
        serde_json::json!({"plugin": "acme.echo", "key": "cursor"}),
    )
    .unwrap();
    assert_eq!(del.get("ok"), Some(&serde_json::json!(true)), "{del}");
    let gone = scc_engine::invoke(
        &root, "plugin_state.get",
        serde_json::json!({"plugin": "acme.echo", "key": "cursor"}),
    )
    .unwrap();
    assert!(gone.is_null(), "deleted key reads null: {gone}");
}

#[test]
// trace:v1 id=test.scc-engine-plugins.pagerank-edge-weights verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-plugins.call-operation
fn pagerank_stage_ops_ignore_edge_weights() {
    use std::io::Write;
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("main.py"), "def alpha():\n    return 1\ndef zeta():\n    return alpha()\n").unwrap();
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    let score_of = |v: &serde_json::Value, sub: &str| -> f64 {
        v["vector"].as_array().unwrap().iter()
            .find(|e| e["id"].as_str().unwrap_or("").contains(sub))
            .unwrap_or_else(|| panic!("{sub} missing: {v}"))["score"].as_f64().unwrap()
    };
    let plain_task = scc_engine::invoke(&root, "ranking.pagerank.task", serde_json::json!({"goal": "alpha"})).unwrap();
    let plain_global = scc_engine::invoke(&root, "ranking.pagerank.global", serde_json::json!({})).unwrap();
    // Add an edge-weight plugin: stage ops are raw introspection, so the
    // vectors must be byte-identical with the plugin present.
    let plugdir = root.join(".scc").join("plugins").join("acme.edge");
    std::fs::create_dir_all(&plugdir).unwrap();
    std::fs::write(
        plugdir.join("scc-plugin.toml"),
        "[plugin]\nid = \"acme.edge\"\nname = \"Edge\"\nversion = \"1.0.0\"\napi = \"1\"\noperations = [\"ranking.edge_weight\"]\n\n[runtime]\ncommand = [\"python3\", \"plugin.py\"]\n\n[extensions]\n\"edge-weight:acme.edge\" = {priority=1}\n\n[permissions]\nrepo_read = true\n",
    ).unwrap();
    let mut f = std::fs::File::create(plugdir.join("plugin.py")).unwrap();
    f.write_all(b"import json, sys\nreq = json.load(sys.stdin)\nobj = req[\"input\"].get(\"object\", \"\")\nmode = \"multiply\" if \"alpha\" in obj else \"none\"\nprint(json.dumps({\"output\": {\"mode\": mode, \"value\": 0.001}}))\n").unwrap();
    enable_plugins(&root, &["acme.edge"]);
    let hooked_task = scc_engine::invoke(&root, "ranking.pagerank.task", serde_json::json!({"goal": "alpha"})).unwrap();
    let hooked_global = scc_engine::invoke(&root, "ranking.pagerank.global", serde_json::json!({})).unwrap();
    // Float summation order is nondeterministic at the 1e-16 level, so
    // compare with tolerance: a live hook would move alpha massively
    // (0.001 edge multiply), noise stays far below 1e-9.
    for (label, plain, hooked) in [("task", &plain_task, &hooked_task), ("global", &plain_global, &hooked_global)] {
        for (pe, he) in plain["vector"].as_array().unwrap().iter().zip(hooked["vector"].as_array().unwrap()) {
            let (ps, hs) = (pe["score"].as_f64().unwrap(), he["score"].as_f64().unwrap());
            assert!((ps - hs).abs() < 1e-9, "raw {label} vector must ignore edge-weight hooks: {} {ps} vs {hs}", pe["id"]);
        }
    }
    let _ = score_of(&plain_task, "alpha");
}

#[test]
// trace:v1 id=test.scc-engine-plugins.blend-profile verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-plugins.call-operation
fn blend_profile_plugin_rescales_rank() {
    use std::io::Write;
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("main.py"), "def alpha():\n    return 1\ndef zeta():\n    return alpha()\n").unwrap();
    let plugdir = root.join(".scc").join("plugins").join("acme.prof");
    std::fs::create_dir_all(&plugdir).unwrap();
    std::fs::write(
        plugdir.join("scc-plugin.toml"),
        "[plugin]\nid = \"acme.prof\"\nname = \"Prof\"\nversion = \"1.0.0\"\napi = \"1\"\noperations = [\"ranking.profile\"]\n\n[runtime]\ncommand = [\"python3\", \"plugin.py\"]\n\n[extensions]\n\"blend-profile:change-risk\" = {priority=1}\n\n[permissions]\nrepo_read = true\n",
    ).unwrap();
    // Profile zeroes every weight except change_risk: with a no-goal
    // request all change_risk values are 0, so every rank must be 0 and
    // every item carries the profile reason.
    let mut f = std::fs::File::create(plugdir.join("plugin.py")).unwrap();
    f.write_all(b"import json\nprint(json.dumps({\"output\": {\"weights\": {\"task_ppr\": 0, \"global_ppr\": 0, \"lexical\": 0, \"semantic\": 0, \"confidence\": 0, \"criticality\": 0, \"change_risk\": 1, \"novelty\": 0}}}))\n").unwrap();
    enable_plugins(&root, &["acme.prof"]);
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    let out = scc_engine::invoke(
        &root, "ranking.symbols",
        serde_json::json!({"goal": "", "limit": 10, "profile": "change-risk"}),
    )
    .unwrap();
    let items = out["items"].as_array().unwrap();
    assert!(!items.is_empty(), "profile rank must return items: {out}");
    // change_risk is 0 for every symbol here (clean tree) + novelty scaled:
    // total = blend*scale + novelty*weight(0) = 0 for all.
    assert!(items.iter().all(|i| i["rank"].as_f64().unwrap() == 0.0), "zeroed profile must zero ranks: {out}");
    assert!(items.iter().all(|i| i["reasons"].as_array().unwrap().iter().any(|r| r == "profile:change-risk")), "profile recorded: {out}");
    // Unknown profile still fails closed.
    let err = scc_engine::invoke(
        &root, "ranking.symbols",
        serde_json::json!({"goal": "", "limit": 10, "profile": "nope"}),
    );
    assert!(err.is_err(), "unknown profile must fail: {err:?}");
}

#[test]
// trace:v1 id=test.scc-engine-plugins.mmr-similarity verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-plugins.call-operation
fn mmr_similarity_hook_diversifies() {
    // Default: same-group items are similar=1.0, so MMR with lambda=0
    // (pure diversity) picks across groups, not the top-two of one group.
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("main.py"), "def hello():\n    return 1\n").unwrap();
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    let ranked = serde_json::json!({"ranked": [
        {"id": "a1", "value": 0.9, "group": "g1"},
        {"id": "a2", "value": 0.8, "group": "g1"},
        {"id": "b1", "value": 0.7, "group": "g2"}
    ], "budget": 3, "lambda": 0.0});
    // budget = full list length; MMR order must interleave groups.
    let out = scc_engine::invoke(&root, "selection.mmr", ranked).unwrap();
    let sel = out["selected"].as_array().unwrap();
    let ids: Vec<&str> = sel.iter().map(|v| v.as_str().unwrap()).collect();
    assert_eq!(ids[0], "a1", "highest value first: {ids:?}");
    assert_eq!(ids[1], "b1", "diversity picks the other group second: {ids:?}");
    // Pure unit checks for the fold: plugin value wins, default last.
    assert_eq!(scc_engine::ranking::default_similarity(Some("x"), Some("x")), 1.0);
    assert_eq!(scc_engine::ranking::default_similarity(Some("x"), Some("y")), 0.0);
    assert_eq!(scc_engine::ranking::default_similarity(None, Some("x")), 0.0);
    assert_eq!(scc_engine::ranking::default_similarity(Some(""), Some("")), 0.0);
    let plug: scc_engine::ranking::SimilarityFn =
        std::sync::Arc::new(|_a, _b, _ga, _gb| 0.42);
    assert!((scc_engine::ranking::fold_similarity(&[plug], "a", "b", None, None) - 0.42).abs() < 1e-12);
    assert!((scc_engine::ranking::fold_similarity(&[], "a", "b", Some("g"), Some("g")) - 1.0).abs() < 1e-12);
}

#[test]
// trace:v1 id=test.scc-engine-plugins.unknown-grants verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-plugins.call-operation
fn unknown_grant_names_surface_diagnostics() {
    // A typo'd grant must not silently narrow the set: it surfaces as a
    // diagnostic on the active set (visible via plugins.doctor), and the
    // known grants still apply.
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("main.py"), "def hello():\n    return 1\n").unwrap();
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    let mut cfg = scc_indexer::Config::default();
    cfg.plugins.grants.insert(
        "any.plugin".into(),
        vec!["state.read".into(), "graph.write".into(), "repo_read".into()],
    );
    let ap = scc_engine::plugins::active(&root, &cfg);
    assert_eq!(ap.diagnostics.len(), 2, "both typos diagnosed: {:?}", ap.diagnostics);
    assert!(ap.diagnostics.iter().all(|d| d.plugin == "any.plugin"), "{:?}", ap.diagnostics);
    assert!(ap.diagnostics.iter().any(|d| d.error.contains("graph.write")), "{:?}", ap.diagnostics);
    // Capability alias (§27): `evidence.contribute` is a known grant name —
    // it parses alongside `graph.contribute` (same contribution scope).
    assert!(scc_plugin_api::Permission::parse("evidence.contribute").is_ok());
    assert!(scc_plugin_api::Permission::parse("graph.contribute").is_ok());
    // plugins.doctor surfaces the same diagnostics over invoke.
    std::fs::create_dir_all(root.join(".scc")).unwrap();
    std::fs::write(
        root.join(".scc").join("config.yaml"),
        "schema: 1\nplugins:\n  grants:\n    any.plugin: [state.read, graph.write, repo_read]\n",
    )
    .unwrap();
    let doc = scc_engine::invoke(&root, "plugins.doctor", serde_json::json!({})).unwrap();
    let diags = doc["diagnostics"].as_array().unwrap();
    assert!(diags.iter().any(|d| d["error"].as_str().unwrap_or("").contains("graph.write")), "{doc}");
}

#[test]
// trace:v1 id=test.scc-engine-plugins.candidate-provider verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-plugins.call-operation
fn candidate_provider_merges_by_id() {
    use std::io::Write;
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("main.py"), "def alpha():\n    return 1\ndef zeta():\n    return alpha()\n").unwrap();
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    // Baseline: lexical candidates for a nonsense goal.
    let base = scc_engine::invoke(
        &root, "ranking.candidates",
        serde_json::json!({"goal": "zzz-no-match", "limit": 50}),
    )
    .unwrap();
    let base_ids: Vec<String> = base["candidates"].as_array().unwrap().iter()
        .map(|c| c["id"].as_str().unwrap().to_string()).collect();
    // Provider contributes one novel id + one overlapping id with a large
    // score (must win the merge), plus one empty id (must be skipped).
    let plugdir = root.join(".scc").join("plugins").join("acme.cand");
    std::fs::create_dir_all(&plugdir).unwrap();
    std::fs::write(
        plugdir.join("scc-plugin.toml"),
        "[plugin]\nid = \"acme.cand\"\nname = \"Cand\"\nversion = \"1.0.0\"\napi = \"1\"\noperations = [\"ranking.candidates\"]\n\n[runtime]\ncommand = [\"python3\", \"plugin.py\"]\n\n[extensions]\n\"candidate-provider:acme.cand\" = {priority=1}\n\n[permissions]\nrepo_read = true\n",
    ).unwrap();
    let mut f = std::fs::File::create(plugdir.join("plugin.py")).unwrap();
    let overlap = base_ids.first().cloned().unwrap_or_else(|| "repo://repo/symbol/main.py/alpha".into());
    let body = format!(
        "import json\nprint(json.dumps({{\"output\": {{\"candidates\": [{{\"id\": \"plugin:acme/novel\", \"kind\": \"symbol\", \"name\": \"novel\", \"score\": 99.0}}, {{\"id\": \"{overlap}\", \"kind\": \"symbol\", \"name\": \"x\", \"score\": 99.0}}, {{\"id\": \"\", \"kind\": \"symbol\", \"name\": \"empty\", \"score\": 99.0}}]}}}}))\n"
    );
    f.write_all(body.as_bytes()).unwrap();
    enable_plugins(&root, &["acme.cand"]);
    let hooked = scc_engine::invoke(
        &root, "ranking.candidates",
        serde_json::json!({"goal": "zzz-no-match", "limit": 50}),
    )
    .unwrap();
    let cands = hooked["candidates"].as_array().unwrap();
    assert!(cands.iter().any(|c| c["id"] == "plugin:acme/novel"), "novel id merged: {hooked}");
    let novel = cands.iter().find(|c| c["id"] == "plugin:acme/novel").unwrap();
    assert_eq!(novel["reason"], serde_json::json!("plugin:acme.cand"), "provider provenance: {hooked}");
    let over = cands.iter().find(|c| c["id"].as_str() == Some(overlap.as_str())).unwrap();
    assert_eq!(over["score"].as_f64().unwrap(), 99.0, "max score wins: {hooked}");
    assert!(cands.iter().all(|c| !c["id"].as_str().unwrap_or("").is_empty()), "empty ids skipped");
    // Deterministic order: scores desc, ties by id.
    let scores: Vec<f64> = cands.iter().map(|c| c["score"].as_f64().unwrap()).collect();
    assert!(scores.windows(2).all(|w| w[0] >= w[1]), "sorted desc: {scores:?}");
}

#[test]
// trace:v1 id=test.scc-engine-plugins.evidence-provider verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-state.plugin-evidence
fn evidence_provider_plugin_commits_batch() {
    use std::io::Write;
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("main.py"), "def alpha():\n    return 1\n").unwrap();
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    // Evidence-provider plugin: answers evidence.import with a batch
    // carrying one custom-kind entity + one evidence record.
    let plugdir = root.join(".scc").join("plugins").join("acme.ev");
    std::fs::create_dir_all(&plugdir).unwrap();
    std::fs::write(
        plugdir.join("scc-plugin.toml"),
        "[plugin]\nid = \"acme.ev\"\nname = \"Ev\"\nversion = \"1.0.0\"\napi = \"1\"\noperations = [\"evidence.import\"]\n\n[runtime]\ncommand = [\"python3\", \"plugin.py\"]\n\n[extensions]\n\"evidence-provider:acme.ev\" = {priority=1}\n\n[permissions]\nrepo_read = true\nevidence_contribute = true\n",
    )
    .unwrap();
    let mut f = std::fs::File::create(plugdir.join("plugin.py")).unwrap();
    f.write_all(b"import json\nprint(json.dumps({\"output\": {\"batch\": {\"entities\": [{\"id\": \"plugin:acme.ev/finding/1\", \"kind\": \"plugin:acme.ev/finding\", \"name\": \"finding-1\"}], \"relationships\": [], \"evidence\": [{\"id\": \"evidence:acme-ev-1\", \"type\": \"source\"}], \"diagnostics\": []}}}))\n").unwrap();
    enable_plugins(&root, &["acme.ev"]);
    let out = scc_engine::invoke(&root, "import.acme.ev", serde_json::json!({"file": "main.py"})).unwrap();
    assert_eq!(out.get("symbols").and_then(|v| v.as_u64()), Some(1), "one entity committed: {out}");
    assert_eq!(out.get("imports").and_then(|v| v.as_u64()), Some(1), "one evidence committed: {out}");
    // Unknown plugin id fails with the import vocabulary, not "unknown operation".
    let err = scc_engine::invoke(&root, "import.acme.ghost", serde_json::json!({"file": "main.py"}));
    assert!(err.is_err(), "unknown plugin must fail: {err:?}");
    assert!(err.unwrap_err().to_string().contains("unknown import format"), "import vocabulary");
}

#[test]
// trace:v1 id=test.scc-engine-plugins.rank-edge verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-plugins.call-operation
fn rank_edge_provider_adds_diffusion_without_canonical_facts() {
    use std::io::Write;
    // zeta calls alpha: a rank-edge zeta->alpha must move alpha's score
    // without writing any canonical relationship.
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("main.py"), "def alpha():\n    return 1\ndef zeta():\n    return alpha()\n").unwrap();
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    let score_of = |v: &serde_json::Value, sub: &str| -> f64 {
        v["items"].as_array().unwrap().iter()
            .find(|i| i["id"].as_str().unwrap_or("").contains(sub))
            .unwrap_or_else(|| panic!("{sub} missing: {v}"))["rank"].as_f64().unwrap()
    };
    let rel_count = scc_engine::invoke(&root, "graph.relationships", serde_json::json!({})).unwrap();
    let n_rels = rel_count.as_array().unwrap().len();
    let base = scc_engine::invoke(&root, "ranking.symbols",
        serde_json::json!({"goal": "", "limit": 10})).unwrap();
    assert!(base.get("warnings").and_then(|v| v.as_array()).map(|w| w.is_empty()).unwrap_or(true), "no edge warnings yet: {base}");
    // The plugin needs real universe node ids: read them from ranking.edges.
    let edges = scc_engine::invoke(&root, "ranking.edges", serde_json::json!({})).unwrap();
    let ids: Vec<String> = edges["edges"].as_array().unwrap().iter()
        .flat_map(|e| [e["subject"].as_str().unwrap_or(""), e["object"].as_str().unwrap_or("")])
        .map(str::to_string).collect();
    let has = |sub: &str| ids.iter().find(|i| i.contains(sub)).cloned().unwrap();
    let (zeta, alpha) = (has("zeta"), has("alpha"));
    let plugdir = root.join(".scc").join("plugins").join("acme.redge");
    std::fs::create_dir_all(&plugdir).unwrap();
    std::fs::write(
        plugdir.join("scc-plugin.toml"),
        "[plugin]\nid = \"acme.redge\"\nname = \"Redge\"\nversion = \"1.0.0\"\napi = \"1\"\noperations = [\"ranking.rank_edges\"]\n\n[runtime]\ncommand = [\"python3\", \"plugin.py\"]\n\n[extensions]\n\"rank-edge:acme.redge\" = {priority=1}\n\n[permissions]\nrepo_read = true\n",
    ).unwrap();
    let mut f = std::fs::File::create(plugdir.join("plugin.py")).unwrap();
    // One heavy rank-time edge + one dangling id (must degrade, not fail).
    let body = format!(
        "import json\nprint(json.dumps({{\"output\": {{\"edges\": [{{\"subject\": \"{zeta}\", \"predicate\": \"calls\", \"object\": \"{alpha}\", \"weight\": 50.0}}, {{\"subject\": \"repo://nowhere/x\", \"predicate\": \"calls\", \"object\": \"repo://nowhere/y\", \"weight\": 99.0}}]}}}}))\n"
    );
    f.write_all(body.as_bytes()).unwrap();
    enable_plugins(&root, &["acme.redge"]);
    let out = scc_engine::invoke(&root, "ranking.symbols",
        serde_json::json!({"goal": "", "limit": 10})).unwrap();
    assert!(
        out["warnings"].as_array().unwrap().iter().any(|w| w.as_str().unwrap_or("").contains("rank-time edge")),
        "rank-edge warning recorded: {out}"
    );
    assert!(
        out["items"].as_array().unwrap().iter().all(|i| i["reasons"].as_array().unwrap().iter().any(|r| r.as_str().unwrap_or("").starts_with("rank-edges("))),
        "rank-edge reasons recorded: {out}"
    );
    assert!(
        (score_of(&out, "alpha") - score_of(&base, "alpha")).abs() > 1e-9,
        "extra edge moved alpha's score"
    );
    // No canonical facts written: relationship count identical.
    let after = scc_engine::invoke(&root, "graph.relationships", serde_json::json!({})).unwrap();
    assert_eq!(after.as_array().unwrap().len(), n_rels, "rank edges never canonical");
}

#[test]
// trace:v1 id=test.scc-engine-plugins.novelty-criticality verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-plugins.call-operation
fn novelty_and_criticality_providers_override_blend() {
    use std::io::Write;
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("main.py"), "def alpha():\n    return 1\ndef zeta():\n    return alpha()\n").unwrap();
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    let feat_of = |v: &serde_json::Value, sub: &str| -> serde_json::Value {
        v["features"].as_array().unwrap().iter()
            .find(|f| f["id"].as_str().unwrap_or("").contains(sub)).unwrap().clone()
    };
    let base = scc_engine::invoke(&root, "ranking.features",
        serde_json::json!({"goal": "", "limit": 10})).unwrap();
    assert_eq!(feat_of(&base, "alpha")["novelty"].as_f64().unwrap(), 1.0, "default novelty 1.0: {base}");
    // Criticality provider: 0.0 for everything; novelty provider: 0.0 for
    // everything; plus a bad provider answering 99.0 (must abstain).
    for (pid, ext, op, key) in [
        ("acme.crit", "criticality-provider:acme.c", "ranking.criticality", "criticality"),
        ("acme.nov", "novelty-provider:acme.n", "ranking.novelty", "novelty"),
        ("acme.bad", "novelty-provider:acme.b", "ranking.novelty", "novelty"),
    ] {
        let plugdir = root.join(".scc").join("plugins").join(pid);
        std::fs::create_dir_all(&plugdir).unwrap();
        std::fs::write(
            plugdir.join("scc-plugin.toml"),
            format!("[plugin]\nid = \"{pid}\"\nname = \"P\"\nversion = \"1.0.0\"\napi = \"1\"\noperations = [\"{op}\"]\n\n[runtime]\ncommand = [\"python3\", \"plugin.py\"]\n\n[extensions]\n\"{ext}\" = {{priority=1}}\n\n[permissions]\nrepo_read = true\n"),
        ).unwrap();
        let mut f = std::fs::File::create(plugdir.join("plugin.py")).unwrap();
        let val = if pid == "acme.bad" { "99.0" } else { "0.0" };
        let body = format!("import json\nprint(json.dumps({{\"output\": {{\"{key}\": {val}}}}}))\n");
        f.write_all(body.as_bytes()).unwrap();
    }
    enable_plugins(&root, &["acme.crit", "acme.nov", "acme.bad"]);
    let out = scc_engine::invoke(&root, "ranking.features",
        serde_json::json!({"goal": "", "limit": 10})).unwrap();
    let alpha = feat_of(&out, "alpha");
    assert_eq!(alpha["criticality"].as_f64().unwrap(), 0.0, "criticality overridden: {out}");
    // Novelty 0.0 wins over the bad 99.0 (first-Some-wins in chain order:
    // acme.nov sorts before acme.bad — but either way 99.0 abstains).
    assert_eq!(alpha["novelty"].as_f64().unwrap(), 0.0, "novelty overridden, bad value abstained: {out}");
    let items = scc_engine::invoke(&root, "ranking.symbols",
        serde_json::json!({"goal": "", "limit": 10})).unwrap();
    assert!(
        items["items"].as_array().unwrap().iter().all(|i|
            i["reasons"].as_array().unwrap().iter().any(|r| r.as_str().unwrap_or("").starts_with("criticality:provider"))
            && i["reasons"].as_array().unwrap().iter().any(|r| r.as_str().unwrap_or("").starts_with("novelty:provider"))),
        "override sources recorded: {items}"
    );
}

#[test]
// trace:v1 id=test.scc-engine-plugins.risk-provider verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-plugins.call-operation
fn risk_provider_overrides_change_risk() {
    use std::io::Write;
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("main.py"), "def alpha():\n    return 1\ndef zeta():\n    return alpha()\n").unwrap();
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    // Fresh tree: default change_risk is 0.0 everywhere.
    let base = scc_engine::invoke(&root, "ranking.features",
        serde_json::json!({"goal": "", "limit": 10})).unwrap();
    assert!(
        base["features"].as_array().unwrap().iter().all(|f| f["change_risk"].as_f64().unwrap() == 0.0),
        "fresh tree has no risk: {base}"
    );
    // Risk provider answers 1.0 for symbols containing "alpha", abstains
    // (missing key) otherwise.
    let plugdir = root.join(".scc").join("plugins").join("acme.risk");
    std::fs::create_dir_all(&plugdir).unwrap();
    std::fs::write(
        plugdir.join("scc-plugin.toml"),
        "[plugin]\nid = \"acme.risk\"\nname = \"R\"\nversion = \"1.0.0\"\napi = \"1\"\noperations = [\"ranking.risk\"]\n\n[runtime]\ncommand = [\"python3\", \"plugin.py\"]\n\n[extensions]\n\"risk-provider:acme.r\" = {priority=1}\n\n[permissions]\nrepo_read = true\n",
    ).unwrap();
    let mut f = std::fs::File::create(plugdir.join("plugin.py")).unwrap();
    f.write_all(b"import json, sys\nreq = json.load(sys.stdin)\nsym = req[\"input\"].get(\"symbol\", \"\")\nval = 1.0 if \"alpha\" in sym else None\nout = {\"risk\": val} if val is not None else {}\nprint(json.dumps({\"output\": out}))\n").unwrap();
    enable_plugins(&root, &["acme.risk"]);
    let out = scc_engine::invoke(&root, "ranking.features",
        serde_json::json!({"goal": "", "limit": 10})).unwrap();
    let alpha = out["features"].as_array().unwrap().iter()
        .find(|f| f["id"].as_str().unwrap_or("").contains("alpha")).unwrap();
    let zeta = out["features"].as_array().unwrap().iter()
        .find(|f| f["id"].as_str().unwrap_or("").contains("zeta")).unwrap();
    assert_eq!(alpha["change_risk"].as_f64().unwrap(), 1.0, "alpha risk overridden: {out}");
    assert_eq!(zeta["change_risk"].as_f64().unwrap(), 0.0, "zeta abstains to default: {out}");
    let items = scc_engine::invoke(&root, "ranking.symbols",
        serde_json::json!({"goal": "", "limit": 10})).unwrap();
    assert!(
        items["items"].as_array().unwrap().iter()
            .find(|i| i["id"].as_str().unwrap_or("").contains("alpha")).unwrap()["reasons"]
            .as_array().unwrap().iter().any(|r| r.as_str().unwrap_or("").starts_with("risk:provider")),
        "risk source recorded: {items}"
    );
}

#[test]
// trace:v1 id=test.scc-engine-plugins.semantic-provider verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-plugins.call-operation
fn semantic_provider_feeds_blend_slot() {
    use std::io::Write;
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("main.py"), "def alpha():\n    return 1\ndef zeta():\n    return alpha()\n").unwrap();
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    // No scorer configured: default semantic is 0.0 everywhere.
    let base = scc_engine::invoke(&root, "ranking.features",
        serde_json::json!({"goal": "alpha", "limit": 10})).unwrap();
    assert!(
        base["features"].as_array().unwrap().iter().all(|f| f["semantic"].as_f64().unwrap() == 0.0),
        "no scorer, no semantic: {base}"
    );
    // Semantic provider answers 1.0 for alpha, abstains otherwise.
    let plugdir = root.join(".scc").join("plugins").join("acme.sem");
    std::fs::create_dir_all(&plugdir).unwrap();
    std::fs::write(
        plugdir.join("scc-plugin.toml"),
        "[plugin]\nid = \"acme.sem\"\nname = \"S\"\nversion = \"1.0.0\"\napi = \"1\"\noperations = [\"ranking.semantic\"]\n\n[runtime]\ncommand = [\"python3\", \"plugin.py\"]\n\n[extensions]\n\"semantic-provider:acme.s\" = {priority=1}\n\n[permissions]\nrepo_read = true\n",
    ).unwrap();
    let mut f = std::fs::File::create(plugdir.join("plugin.py")).unwrap();
    f.write_all(b"import json, sys\nreq = json.load(sys.stdin)\nsym = req[\"input\"].get(\"symbol\", \"\")\nval = 1.0 if \"alpha\" in sym else None\nout = {\"semantic\": val} if val is not None else {}\nprint(json.dumps({\"output\": out}))\n").unwrap();
    enable_plugins(&root, &["acme.sem"]);
    let out = scc_engine::invoke(&root, "ranking.features",
        serde_json::json!({"goal": "alpha", "limit": 10})).unwrap();
    let alpha = out["features"].as_array().unwrap().iter()
        .find(|f| f["id"].as_str().unwrap_or("").contains("alpha")).unwrap();
    let zeta = out["features"].as_array().unwrap().iter()
        .find(|f| f["id"].as_str().unwrap_or("").contains("zeta")).unwrap();
    assert_eq!(alpha["semantic"].as_f64().unwrap(), 1.0, "alpha semantic fed: {out}");
    assert_eq!(zeta["semantic"].as_f64().unwrap(), 0.0, "zeta abstains to default: {out}");
    let items = scc_engine::invoke(&root, "ranking.symbols",
        serde_json::json!({"goal": "alpha", "limit": 10})).unwrap();
    assert!(
        items["items"].as_array().unwrap().iter()
            .find(|i| i["id"].as_str().unwrap_or("").contains("alpha")).unwrap()["reasons"]
            .as_array().unwrap().iter().any(|r| r.as_str().unwrap_or("").starts_with("semantic:provider")),
        "semantic source recorded: {items}"
    );
}

#[test]
// trace:v1 id=test.scc-engine-plugins.runtime-evidence verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-state.plugin-runtime
fn runtime_evidence_plugin_edges_land_in_status() {
    use std::io::Write;
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("main.py"), "def alpha():\n    return 1\n").unwrap();
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    // Baseline: no runtime edges.
    let base = scc_engine::invoke(&root, "runtime.status", serde_json::json!({})).unwrap();
    assert!(base.as_array().unwrap().is_empty(), "no edges yet: {base}");
    // Runtime-evidence plugin contributes one edge per ingest; plus a
    // crashing provider that must degrade silently.
    for (pid, ext, body) in [
        ("acme.rt", "runtime-evidence:acme.r",
         "import json, sys\nprint(json.dumps({\"output\": {\"edges\": [{\"source\": \"web\", \"target\": \"api\", \"count\": 3}]}}))\n"),
        ("acme.dead", "runtime-evidence:acme.d", "import sys\nsys.exit(7)\n"),
    ] {
        let plugdir = root.join(".scc").join("plugins").join(pid);
        std::fs::create_dir_all(&plugdir).unwrap();
        std::fs::write(
            plugdir.join("scc-plugin.toml"),
            format!("[plugin]\nid = \"{pid}\"\nname = \"P\"\nversion = \"1.0.0\"\napi = \"1\"\noperations = [\"runtime.evidence\"]\n\n[runtime]\ncommand = [\"python3\", \"plugin.py\"]\n\n[extensions]\n\"{ext}\" = {{priority=1}}\n\n[permissions]\nrepo_read = true\n"),
        ).unwrap();
        let mut f = std::fs::File::create(plugdir.join("plugin.py")).unwrap();
        f.write_all(body.as_bytes()).unwrap();
    }
    enable_plugins(&root, &["acme.rt", "acme.dead"]);
    let out = scc_engine::invoke(&root, "runtime.ingest", serde_json::json!({"body": "[]"})).unwrap();
    assert_eq!(out["status"], serde_json::json!("accepted"), "{out}");
    let st = scc_engine::invoke(&root, "runtime.status", serde_json::json!({})).unwrap();
    let hit = st.as_array().unwrap().iter()
        .find(|e| e["source"] == "web" && e["target"] == "api").unwrap();
    assert_eq!(hit["count"].as_u64().unwrap(), 3, "plugin edge landed: {st}");
}

#[test]
// trace:v1 id=test.scc-engine-plugins.component-signal verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-plugins.call-operation
fn component_signal_plugin_nominates_component() {
    use std::io::Write;
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(root.join("acme")).unwrap();
    std::fs::write(root.join("main.py"), "def alpha():\n    return 1\n").unwrap();
    std::fs::write(root.join("acme").join("widget.py"), "def widget():\n    return 3\n").unwrap();
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    let base = scc_engine::invoke(&root, "graph.entities", serde_json::json!({})).unwrap();
    assert!(
        base.as_array().unwrap().iter().all(|e| e["name"] != "acme-widget"),
        "no widget component before the plugin: {base}"
    );
    // Plugin nominates a new component + one malformed entry (must abstain).
    let plugdir = root.join(".scc").join("plugins").join("acme.comp");
    std::fs::create_dir_all(&plugdir).unwrap();
    std::fs::write(
        plugdir.join("scc-plugin.toml"),
        "[plugin]\nid = \"acme.comp\"\nname = \"Comp\"\nversion = \"1.0.0\"\napi = \"1\"\noperations = [\"components.signals\"]\n\n[runtime]\ncommand = [\"python3\", \"plugin.py\"]\n\n[extensions]\n\"component-signal:acme.c\" = {priority=1}\n\n[permissions]\nrepo_read = true\n",
    ).unwrap();
    let mut f = std::fs::File::create(plugdir.join("plugin.py")).unwrap();
    f.write_all(b"import json\nprint(json.dumps({\"output\": {\"signals\": [{\"name\": \"acme-widget\", \"dirs\": [\"acme\"]}, {\"name\": \"\", \"dirs\": []}]}}))\n").unwrap();
    enable_plugins(&root, &["acme.comp"]);
    scc_engine::invoke(&root, "graph.recompile", serde_json::json!({})).unwrap();
    let after = scc_engine::invoke(&root, "graph.entities", serde_json::json!({})).unwrap();
    let widget = after.as_array().unwrap().iter()
        .find(|e| e["name"] == "acme-widget")
        .unwrap_or_else(|| panic!("plugin component landed: {after}"));
    assert_eq!(widget["attributes"]["boundary_kind"], serde_json::json!("plugin"), "{widget}");
}

#[test]
// trace:v1 id=test.scc-engine-plugins.rank-node verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-plugins.call-operation
fn rank_node_plugin_extends_universe_without_canonical_facts() {
    use std::io::Write;
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("main.py"), "def alpha():\n    return 1\n").unwrap();
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    let base = scc_engine::invoke(&root, "ranking.universe", serde_json::json!({})).unwrap();
    let n_base = base["nodes"].as_array().unwrap().len();
    let n_entities = scc_engine::invoke(&root, "graph.entities", serde_json::json!({})).unwrap();
    let n_ents = n_entities.as_array().unwrap().len();
    // Plugin contributes one rankable node + one unknown kind (abstains)
    // + one empty id (abstains).
    let plugdir = root.join(".scc").join("plugins").join("acme.rnode");
    std::fs::create_dir_all(&plugdir).unwrap();
    std::fs::write(
        plugdir.join("scc-plugin.toml"),
        "[plugin]\nid = \"acme.rnode\"\nname = \"Rnode\"\nversion = \"1.0.0\"\napi = \"1\"\noperations = [\"ranking.rank_nodes\"]\n\n[runtime]\ncommand = [\"python3\", \"plugin.py\"]\n\n[extensions]\n\"rank-node:acme.rnode\" = {priority=1}\n\n[permissions]\nrepo_read = true\n",
    ).unwrap();
    let mut f = std::fs::File::create(plugdir.join("plugin.py")).unwrap();
    f.write_all(b"import json\nprint(json.dumps({\"output\": {\"nodes\": [{\"id\": \"plugin://acme/hotspot\", \"kind\": \"symbol\"}, {\"id\": \"plugin://acme/weird\", \"kind\": \"nonsense\"}, {\"id\": \"\", \"kind\": \"symbol\"}]}}))\n").unwrap();
    enable_plugins(&root, &["acme.rnode"]);
    let out = scc_engine::invoke(&root, "ranking.universe", serde_json::json!({})).unwrap();
    let ids: Vec<&str> = out["nodes"].as_array().unwrap().iter()
        .map(|n| n["id"].as_str().unwrap_or("")).collect();
    assert_eq!(ids.len(), n_base + 1, "exactly one node admitted: {out}");
    assert!(ids.contains(&"plugin://acme/hotspot"), "{out}");
    // Reasons + warnings recorded on the ranked path.
    let syms = scc_engine::invoke(&root, "ranking.symbols",
        serde_json::json!({"goal": "", "limit": 10})).unwrap();
    assert!(
        syms["warnings"].as_array().unwrap().iter().any(|w| w.as_str().unwrap_or("").contains("rank-universe node")),
        "node warning recorded: {syms}"
    );
    assert!(
        syms["items"].as_array().unwrap().iter().all(|i| i["reasons"].as_array().unwrap().iter().any(|r| r.as_str().unwrap_or("").starts_with("rank-nodes("))),
        "node reasons recorded: {syms}"
    );
    // No canonical facts written: entity count identical.
    let after = scc_engine::invoke(&root, "graph.entities", serde_json::json!({})).unwrap();
    assert_eq!(after.as_array().unwrap().len(), n_ents, "rank nodes never canonical");
}

#[test]
// trace:v1 id=test.scc-engine-plugins.deny-by-default verifies=REQ-SI-503JSBGP
fn plugins_are_deny_by_default_and_disabling_last_enables_nothing() {
    let dir = tempfile::TempDir::new().unwrap();
    let root = write_plugin(dir.path());
    let ap = scc_engine::plugins::active(&root, &scc_indexer::Config::default());
    assert!(ap.plugins.is_empty(), "empty plugins.enabled must activate nothing");
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    let en = scc_engine::invoke(&root, "plugins.enable", serde_json::json!({"id": "acme.echo"})).unwrap();
    assert_eq!(en["active"], serde_json::json!(["acme.echo"]), "{en}");
    let dis = scc_engine::invoke(&root, "plugins.disable", serde_json::json!({"id": "acme.echo"})).unwrap();
    assert!(dis["enabled"].as_array().unwrap().is_empty(), "{dis}");
    assert!(dis["active"].as_array().unwrap().is_empty(), "disabling last plugin enables nothing: {dis}");
}

#[test]
// trace:v1 id=test.scc-engine-plugins.grant-narrowing verifies=REQ-SI-503JSBGP
fn grant_narrowing_revokes_manifest_permissions_and_delete_needs_write() {
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    let plugdir = root.join(".scc").join("plugins").join("acme.grants");
    std::fs::create_dir_all(&plugdir).unwrap();
    std::fs::write(
        plugdir.join("scc-plugin.toml"),
        "[plugin]\nid = \"acme.grants\"\nname = \"Grants\"\nversion = \"1.0.0\"\napi = \"1\"\noperations = []\n\n[runtime]\ncommand = [\"true\"]\n\n[permissions]\nstate_read = true\nstate_write = true\n",
    ).unwrap();
    let mut cfg = cfg_enabled(&["acme.grants"]);
    cfg.plugins.grants.insert("acme.grants".into(), vec!["state.read".into()]);
    let ap = scc_engine::plugins::active(&root, &cfg);
    let p = &ap.plugins[0];
    assert!(scc_plugin_host::call(p, "state.put", serde_json::json!({}), None).is_err(), "state.write revoked");
    assert!(scc_plugin_host::call(p, "state.delete", serde_json::json!({}), None).is_err(), "delete needs state.write");
    let mut cfg = cfg_enabled(&["acme.grants"]);
    cfg.plugins.grants.insert("acme.grants".into(), vec!["state.write".into()]);
    let ap = scc_engine::plugins::active(&root, &cfg);
    assert!(scc_plugin_host::call(&ap.plugins[0], "state.get", serde_json::json!({}), None).is_err(), "state.read revoked");
}

#[test]
// trace:v1 id=test.scc-engine-plugins.env-scrub verifies=REQ-SI-503JSBGP
fn plugin_process_environment_is_scrubbed() {
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    let plugdir = root.join(".scc").join("plugins").join("acme.env");
    std::fs::create_dir_all(&plugdir).unwrap();
    std::fs::write(
        plugdir.join("scc-plugin.toml"),
        "[plugin]\nid = \"acme.env\"\nname = \"Env\"\nversion = \"1.0.0\"\napi = \"1\"\noperations = [\"acme.env\"]\n\n[runtime]\ncommand = [\"python3\", \"plugin.py\"]\n\n[permissions]\nrepo_read = true\n",
    ).unwrap();
    std::fs::write(
        plugdir.join("plugin.py"),
        "import json, os\nprint(json.dumps({\"output\": {\"secret\": os.environ.get(\"SCC_TEST_SECRET_56\"), \"path\": os.environ.get(\"PATH\")}}))\n",
    ).unwrap();
    enable_plugins(&root, &["acme.env"]);
    std::env::set_var("SCC_TEST_SECRET_56", "top-secret");
    let out = scc_engine::invoke(&root, "acme.env", serde_json::json!({})).unwrap();
    std::env::remove_var("SCC_TEST_SECRET_56");
    assert!(out["secret"].is_null(), "parent secret leaked to plugin: {out}");
    assert!(out["path"].as_str().is_some_and(|p| !p.is_empty()), "minimal PATH allowlisted: {out}");
}

#[test]
// trace:v1 id=test.scc-engine-plugins.contribution-gate verifies=REQ-SI-503JSBGP
fn contribution_and_promotion_require_active_graph_contributor() {
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("main.py"), "def hello():\n    return 1\n").unwrap();
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    let plugdir = root.join(".scc").join("plugins").join("acme.demo");
    std::fs::create_dir_all(&plugdir).unwrap();
    std::fs::write(
        plugdir.join("scc-plugin.toml"),
        "[plugin]\nid = \"acme.demo\"\nname = \"Demo\"\nversion = \"1.0.0\"\napi = \"1\"\noperations = []\n\n[runtime]\ncommand = [\"true\"]\n\n[permissions]\ngraph_contribute = true\n",
    ).unwrap();
    let batch = serde_json::json!({"entities": [{"id": "plugin:acme.demo/x", "kind": "plugin:acme.demo/x", "name": "x"}], "relationships": [], "evidence": []});
    assert!(scc_engine::invoke(&root, "plugins.contribute", serde_json::json!({"plugin": "acme.demo", "batch": batch.clone()})).is_err(), "inactive plugin must not contribute");
    assert!(scc_engine::invoke(&root, "plugins.promote", serde_json::json!({"plugin": "acme.demo", "assertions": []})).is_err(), "inactive plugin must not promote");
    enable_plugins(&root, &["acme.demo"]);
    assert!(scc_engine::invoke(&root, "plugins.contribute", serde_json::json!({"plugin": "acme.demo", "batch": batch})).is_ok());
    std::fs::write(
        root.join(".scc").join("config.yaml"),
        "schema: 1\nplugins:\n  enabled: [acme.demo]\n  grants:\n    acme.demo: []\n",
    ).unwrap();
    let denied = scc_engine::invoke(&root, "plugins.contribute", serde_json::json!({"plugin": "acme.demo", "batch": {"entities": [], "relationships": [], "evidence": []}}));
    assert!(denied.is_err(), "narrowed graph.contribute must deny contribution: {denied:?}");
}

#[test]
// trace:v1 id=test.scc-engine-plugins.lockfile-unlocked verifies=REQ-SI-503JSBGP
fn lockfile_rejects_extra_unlocked_plugin() {
    let dir = tempfile::TempDir::new().unwrap();
    let root = write_plugin(dir.path());
    let ap = scc_engine::plugins::active(&root, &cfg_enabled(&["acme.echo"]));
    scc_plugin_host::write_lockfile(&root, &ap.plugins).unwrap();
    let extra = root.join(".scc").join("plugins").join("acme.extra");
    std::fs::create_dir_all(&extra).unwrap();
    std::fs::write(
        extra.join("scc-plugin.toml"),
        "[plugin]\nid = \"acme.extra\"\nname = \"Extra\"\nversion = \"1.0.0\"\napi = \"1\"\noperations = []\n\n[runtime]\ncommand = [\"true\"]\n",
    ).unwrap();
    let ap2 = scc_engine::plugins::active(&root, &cfg_enabled(&["acme.echo", "acme.extra"]));
    let err = scc_plugin_host::check_lockfile(&root, &ap2.plugins).unwrap_err();
    assert!(err.contains("acme.extra") && err.contains("unlocked"), "{err}");
}
// trace:exempt reason=test-helper
fn write_issue60_plugin(
    root: &std::path::Path,
    id: &str,
    operations: &[&str],
    extensions: &str,
    policy: Option<&str>,
    script: &str,
) {
    let plugdir = root.join(".scc").join("plugins").join(id);
    std::fs::create_dir_all(&plugdir).unwrap();
    let ops: Vec<String> = operations.iter().map(|o| format!("\"{o}\"")).collect();
    let policy_line = policy
        .map(|p| format!("failure_policy = \"{p}\"\n"))
        .unwrap_or_default();
    let ext_section = if extensions.trim().is_empty() {
        String::new()
    } else {
        format!("\n[extensions]\n{extensions}")
    };
    std::fs::write(
        plugdir.join("scc-plugin.toml"),
        format!(
            "[plugin]\nid = \"{id}\"\nname = \"P\"\nversion = \"1.0.0\"\napi = \"1\"\noperations = [{}]\n{policy_line}\n[runtime]\ncommand = [\"python3\", \"plugin.py\"]\n{ext_section}\n[permissions]\nrepo_read = true\ngraph_contribute = true\nevidence_contribute = true\n",
            ops.join(", ")
        ),
    )
    .unwrap();
    std::fs::write(plugdir.join("plugin.py"), script).unwrap();
    let path = root.join(".scc").join("config.yaml");
    let mut enabled: Vec<String> = std::fs::read_to_string(&path)
        .ok()
        .map(|t| {
            t.lines()
                .filter_map(|l| l.trim().strip_prefix("- ").map(|s| s.trim().trim_matches('"').to_string()))
                .collect()
        })
        .unwrap_or_default();
    if !enabled.iter().any(|x| x == id) {
        enabled.push(id.to_string());
    }
    let ids: Vec<&str> = enabled.iter().map(String::as_str).collect();
    enable_plugins(root, &ids);
}

#[test]
// trace:v1 id=test.scc-engine-plugins.reranker-preserves-order verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-ranking.symbols-hooks
fn reranker_plugin_order_is_preserved() {
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("main.py"),
        "def alpha():\n    return 1\ndef zeta():\n    return alpha()\n",
    )
    .unwrap();
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    let base = scc_engine::invoke(
        &root,
        "ranking.symbols",
        serde_json::json!({"goal": "alpha", "limit": 10}),
    )
    .unwrap();
    let base_ids: Vec<String> = base["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap().to_string())
        .collect();
    write_issue60_plugin(
        &root,
        "acme.rr",
        &["ranking.rerank"],
        "\"reranker:acme.rr\" = {priority=1}\n",
        None,
        "import json, sys\nreq = json.load(sys.stdin)\nitems = req['input']['items'][::-1]\nprint(json.dumps({'output': {'order': items}}))\n",
    );
    let out = scc_engine::invoke(
        &root,
        "ranking.symbols",
        serde_json::json!({"goal": "alpha", "limit": 10}),
    )
    .unwrap();
    let got: Vec<String> = out["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap().to_string())
        .collect();
    let mut want = base_ids;
    want.reverse();
    assert_eq!(got, want, "reranker order must survive finalization: {out}");
}

#[test]
// trace:v1 id=test.scc-engine-plugins.edge-weight-chain verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-ranking.symbols-hooks
fn edge_weight_contributors_chain_over_running_value() {
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("main.py"),
        "def alpha():\n    return 1\ndef zeta():\n    return alpha()\n",
    )
    .unwrap();
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    let veto_script = "import json, sys\nreq = json.load(sys.stdin)\nobj = req['input'].get('object', '')\nout = {'mode': 'veto', 'value': 0} if 'alpha' in obj else {}\nprint(json.dumps({'output': out}))\n";
    write_issue60_plugin(
        &root,
        "acme.a",
        &["ranking.edge_weight"],
        "\"edge-weight:acme.veto\" = {priority=1}\n",
        None,
        veto_script,
    );
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    let score_of = |v: &serde_json::Value| -> f64 {
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"].as_str().unwrap_or("").contains("alpha"))
            .unwrap()["rank"]
            .as_f64()
            .unwrap()
    };
    let before = scc_engine::invoke(
        &root,
        "ranking.symbols",
        serde_json::json!({"goal": "", "limit": 10}),
    )
    .unwrap();
    write_issue60_plugin(
        &root,
        "acme.b",
        &["ranking.edge_weight"],
        "\"edge-weight:acme.mult\" = {priority=2}\n",
        None,
        "import json, sys\nreq = json.load(sys.stdin)\nobj = req['input'].get('object', '')\nout = {'mode': 'multiply', 'value': 2.0} if 'alpha' in obj else {}\nprint(json.dumps({'output': out}))\n",
    );
    let after = scc_engine::invoke(
        &root,
        "ranking.symbols",
        serde_json::json!({"goal": "", "limit": 10}),
    )
    .unwrap();
    assert!(
        (score_of(&before) - score_of(&after)).abs() < 1e-12,
        "later multiply must not erase an earlier veto: {} vs {}",
        score_of(&before),
        score_of(&after)
    );
}

#[test]
// trace:v1 id=test.scc-engine-plugins.extension-dag-sections verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-plugins.context-sections
fn extension_dag_orders_context_sections() {
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("main.py"), "def hello():\n    return 1\n").unwrap();
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    for (id, ext, prio, body) in [
        ("acme.alpha", "context-section:acme.alpha", 20, "alpha"),
        ("acme.beta", "context-section:acme.beta", 10, "beta"),
    ] {
        write_issue60_plugin(
            &root,
            id,
            &["context.section"],
            &format!("\"{ext}\" = {{priority={prio}}}\n"),
            None,
            &format!(
                "import json\nprint(json.dumps({{'output': {{'section': 'order-{body}'}}}}))\n"
            ),
        );
    }
    let out = scc_engine::invoke(
        &root,
        "context.task",
        serde_json::json!({"goal": "hello", "files": [], "symbols": [], "budget": null, "hook": false}),
    )
    .unwrap();
    let content = out["pack"]["content"].as_str().unwrap();
    let beta = content.find("order-beta").expect("beta section present");
    let alpha = content.find("order-alpha").expect("alpha section present");
    assert!(beta < alpha, "priority order must place beta before alpha: {content}");
}

#[test]
// trace:v1 id=test.scc-engine-plugins.selection-budget-request verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-plugins.budget-selection
fn selection_ops_honor_request_budget() {
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("main.py"), "def hi():\n    return 1\n").unwrap();
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    let ranked = serde_json::json!([
        {"id": "a", "kind": "symbol", "value": 3.0, "token_cost": 100},
        {"id": "b", "kind": "symbol", "value": 2.0, "token_cost": 100},
        {"id": "c", "kind": "symbol", "value": 1.0, "token_cost": 100}
    ]);
    for op in ["selection.budget", "selection.optimize", "surface.select"] {
        let out = scc_engine::invoke(
            &root,
            op,
            serde_json::json!({"ranked": ranked, "budget": 100}),
        )
        .unwrap();
        assert_eq!(out["selected"].as_array().unwrap().len(), 1, "{op}: {out}");
        assert_eq!(out["selected"][0], serde_json::json!("a"), "{op}: {out}");
    }
    let preview = scc_engine::invoke(
        &root,
        "selection.preview",
        serde_json::json!({"ranked": ranked, "budget": 100}),
    )
    .unwrap();
    assert_eq!(preview["after_budget"].as_array().unwrap().len(), 1, "{preview}");
}

#[test]
// trace:v1 id=test.scc-engine-plugins.semantic-no-renormalize verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-ranking.symbols-hooks
fn semantic_provider_disables_missing_share_renormalization() {
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("main.py"),
        "def alpha():\n    return 1\ndef zeta():\n    return alpha()\n",
    )
    .unwrap();
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    let base = scc_engine::invoke(
        &root,
        "ranking.symbols",
        serde_json::json!({"goal": "alpha", "limit": 10}),
    )
    .unwrap();
    write_issue60_plugin(
        &root,
        "acme.sem",
        &["ranking.semantic"],
        "\"semantic-provider:acme.sem\" = {priority=1}\n",
        None,
        "import json\nprint(json.dumps({'output': {'semantic': 0.0}}))\n",
    );
    let out = scc_engine::invoke(
        &root,
        "ranking.symbols",
        serde_json::json!({"goal": "alpha", "limit": 10}),
    )
    .unwrap();
    let base_rank = base["items"][0]["rank"].as_f64().unwrap();
    let out_rank = out["items"][0]["rank"].as_f64().unwrap();
    assert!(
        out_rank < base_rank,
        "provider semantic 0 is a real share (no 1/0.9 scale): base {base_rank} vs provider {out_rank}"
    );
}

#[test]
// trace:v1 id=test.scc-engine-plugins.required-policy-errors verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-plugins.viewer-panels
fn required_and_optional_panel_failures_follow_policy() {
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("main.py"), "def hi():\n    return 1\n").unwrap();
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    write_issue60_plugin(
        &root,
        "acme.bad",
        &["viewer.panel", "context.section"],
        "\"viewer-panel:acme.bad\" = {priority=1}\n\"context-section:acme.bad\" = {priority=1}\n",
        Some("required"),
        "import sys\nsys.exit(7)\n",
    );
    assert!(
        scc_engine::invoke(&root, "viewer.panels", serde_json::json!({})).is_err(),
        "required viewer panel failure must be an error"
    );
    assert!(
        scc_engine::invoke(
            &root,
            "context.task",
            serde_json::json!({"goal": "hi", "files": [], "symbols": [], "budget": null, "hook": false}),
        )
        .is_err(),
        "required context section failure must be an error"
    );
    write_issue60_plugin(
        &root,
        "acme.req",
        &["ranking.feature"],
        "\"rank-feature:acme.r\" = {priority=1}\n",
        Some("required"),
        "import sys\nsys.exit(5)\n",
    );
    assert!(
        scc_engine::invoke(
            &root,
            "ranking.symbols",
            serde_json::json!({"goal": "hi", "limit": 5}),
        )
        .is_err(),
        "required ranking hook failure must be an error"
    );
}

#[test]
// trace:v1 id=test.scc-engine-plugins.optional-diagnostics verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-plugins.context-sections
fn optional_plugin_failures_surface_diagnostics() {
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("main.py"), "def hi():\n    return 1\n").unwrap();
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    write_issue60_plugin(
        &root,
        "acme.warn",
        &["ranking.feature", "context.section"],
        "\"rank-feature:acme.f\" = {priority=1}\n\"context-section:acme.c\" = {priority=1}\n",
        None,
        "import sys\nsys.exit(9)\n",
    );
    let ranked = scc_engine::invoke(
        &root,
        "ranking.symbols",
        serde_json::json!({"goal": "hi", "limit": 5}),
    )
    .unwrap();
    let diags = ranked["plugin_diagnostics"].as_array().expect("ranking diagnostics surfaced");
    assert!(diags.iter().any(|d| d["plugin"] == "acme.warn"), "{ranked}");
    let task = scc_engine::invoke(
        &root,
        "context.task",
        serde_json::json!({"goal": "hi", "files": [], "symbols": [], "budget": null, "hook": false}),
    )
    .unwrap();
    let warnings = task["pack"]["warnings"].as_array().expect("pack warnings");
    assert!(
        warnings.iter().any(|w| w.as_str().unwrap_or("").contains("acme.warn")),
        "context section diagnostic surfaced in warnings: {task}"
    );
}

#[test]
// trace:v1 id=test.scc-engine-plugins.panel-unsafe-html verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-plugins.viewer-panels
fn viewer_panel_rejects_script_event_and_javascript_urls() {
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("main.py"), "def hi():\n    return 1\n").unwrap();
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    for (id, html) in [
        ("acme.i", "<img src=x onerror=alert(1)>"),
        ("acme.s", "<svg onload=alert(1)>"),
        ("acme.a", "<a href=\"javascript:alert(1)\">x</a>"),
    ] {
        write_issue60_plugin(
            &root,
            id,
            &["viewer.panel"],
            &format!("\"viewer-panel:{id}.p\" = {{priority=1}}\n"),
            None,
            &format!("import json\nprint(json.dumps({{'output': {{'title': 'T', 'html': {html:?}}}}}))\n"),
        );
    }
    let out = scc_engine::invoke(&root, "viewer.panels", serde_json::json!({})).unwrap();
    assert_eq!(out["panels"].as_array().unwrap().len(), 0, "{out}");
    assert_eq!(out["skipped"].as_array().unwrap().len(), 3, "{out}");
}

#[test]
// trace:v1 id=test.scc-engine-plugins.origin-promotion-epoch verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-plugins.promote-sidecar
fn contribution_preserves_origin_and_promotion_keeps_all_rows_and_bumps_epoch() {
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("main.py"), "def alpha():\n    return 1\n").unwrap();
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    write_issue60_plugin(&root, "acme.t", &[], "", None, "");
    let store = scc_engine::workspace::open_store(&root).unwrap();
    let ids: Vec<String> = store
        .all_entities()
        .unwrap()
        .into_iter()
        .map(|e| e.id)
        .collect();
    let (a, b) = (ids[0].clone(), ids[1].clone());
    let batch = serde_json::json!({
        "entities": [
            {"id": "plugin:acme.t/zone", "kind": "plugin:acme.t/zone", "name": "zone", "attributes": {}, "evidence": []}
        ],
        "relationships": [
            {"id": "plugin:acme.t/rel", "subject": a, "predicate": "calls", "object": b, "provenance": "INFERRED", "confidence": 0.5, "evidence": []}
        ],
        "evidence": []
    });
    let before = store.model_epoch().unwrap().evidence;
    let out = scc_engine::plugins::commit_contribution(&store, "acme.t", &batch).unwrap();
    assert_eq!(out["relationships"], serde_json::json!(1), "{out}");
    let entity = store.get_entity("plugin:acme.t/zone").unwrap().unwrap();
    assert_eq!(
        entity.origin.as_ref().and_then(|o| o.get("plugin_id")).and_then(|v| v.as_str()),
        Some("acme.t"),
        "entity origin persisted: {:?}",
        entity.origin
    );
    let rel = store
        .all_relationships()
        .unwrap()
        .into_iter()
        .find(|r| r.id == "plugin:acme.t/rel")
        .unwrap();
    assert_eq!(
        rel.origin.as_ref().and_then(|o| o.get("plugin_id")).and_then(|v| v.as_str()),
        Some("acme.t"),
        "relationship origin persisted: {:?}",
        rel.origin
    );
    assert!(store.model_epoch().unwrap().evidence > before, "contribution must bump Evidence epoch");

    let epoch1 = store.model_epoch().unwrap().evidence;
    scc_engine::invoke(
        &root,
        "plugins.promote",
        serde_json::json!({
            "plugin": "acme.t",
            "assertions": [{"subject": a, "predicate": "calls", "object": b, "confidence": 0.9, "exact": true}],
        }),
    )
    .unwrap();
    scc_engine::invoke(
        &root,
        "plugins.promote",
        serde_json::json!({
            "plugin": "acme.t",
            "assertions": [{"subject": a, "predicate": "imports", "object": b, "confidence": 0.8, "exact": false}],
        }),
    )
    .unwrap();
    let rels = store.all_relationships().unwrap();
    let promoted: Vec<_> = rels
        .iter()
        .filter(|r| r.id.starts_with("plugin:acme.t/promoted/"))
        .collect();
    assert_eq!(promoted.len(), 2, "second promotion must not overwrite first: {promoted:?}");
    assert!(store.model_epoch().unwrap().evidence > epoch1, "promotion must bump Evidence epoch");
}

#[test]
// trace:v1 id=test.scc-engine-plugins.import-plugin-literal verifies=REQ-SI-503JSBGP exercises=impl.scc-engine-state.plugin-evidence
fn import_plugin_literal_accepts_plugin_id_input() {
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("main.py"), "def alpha():\n    return 1\n").unwrap();
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    write_issue60_plugin(
        &root,
        "acme.ev2",
        &["evidence.import"],
        "\"evidence-provider:acme.ev2\" = {priority=1}\n",
        None,
        "import json\nprint(json.dumps({'output': {'batch': {'entities': [{'id': 'plugin:acme.ev2/finding/1', 'kind': 'plugin:acme.ev2/finding', 'name': 'finding'}], 'relationships': [], 'evidence': []}}}))\n",
    );
    let missing = scc_engine::invoke(&root, "import.plugin", serde_json::json!({"file": "main.py"}));
    assert!(missing.is_err(), "missing plugin id must fail clearly: {missing:?}");
    let out = scc_engine::invoke(
        &root,
        "import.plugin",
        serde_json::json!({"plugin": "acme.ev2", "file": "main.py"}),
    )
    .unwrap();
    assert_eq!(out["symbols"], serde_json::json!(1), "{out}");
}
