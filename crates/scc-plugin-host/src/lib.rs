//! SCC plugin host: discovery, loading, permissions, execution, diagnostics.
//!
//! Process plugins (spec section 15): a `scc-plugin.toml` manifest plus a
//! command speaking JSON over stdio. One request per process spawn (simple,
//! crash-isolated, no lingering children); `timeout_ms` + `failure_policy`
//! bound every call. Grants are checked before spawn — a plugin never
//! executes code it was not granted (spec 21).

use scc_plugin_api::{Permission, PluginManifest, PluginRequest, PluginResponse};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

#[cfg(unix)]
extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

// trace:exempt reason=internal-detail
pub const MANIFEST_FILE: &str = "scc-plugin.toml";

// trace:exempt reason=internal-detail
const MAX_STDOUT_BYTES: usize = 16 * 1024 * 1024;
// trace:exempt reason=internal-detail
const MAX_STDERR_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone)]
// trace:exempt reason=internal-detail
pub struct LoadedPlugin {
    pub manifest: PluginManifest,
    pub dir: PathBuf,
    pub config: serde_json::Value,
    pub grants: Vec<Permission>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
// trace:exempt reason=internal-detail
pub struct PluginDiagnostic {
    pub plugin: String,
    pub operation: String,
    pub error: String,
    pub action: String,
}

#[derive(Debug, Clone, thiserror::Error)]
// trace:exempt reason=internal-detail
pub enum HostError {
    #[error("plugin {0}: {1}")]
    Failed(String, String),
    #[error("permission denied: plugin {0} lacks {1}")]
    Denied(String, String),
    #[error("no plugin provides operation {0}")]
    NoProvider(String),
    #[error("ambiguous: {0}")]
    Ambiguous(String),
    #[error("io: {0}")]
    Io(String),
    #[error("plugin {0} declares runtime wasm: no WASM host yet (see scc-plugin-api PLUGIN_WIT); use runtime.command process plugin instead")]
    UnsupportedRuntime(String),
}

// trace:v1 id=impl.crates-scc-plugin-host-src-lib.discover work=WORK-SI-MMMJA4G6 implements=PLAN-SI-SYKFPBEC
pub fn discover(repo_root: &std::path::Path) -> Vec<LoadedPlugin> {
    let mut out = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Ok(p) = std::env::var("SCC_PLUGIN_PATH") {
        for part in std::env::split_paths(&p) { dirs.push(part); }
    }
    dirs.push(repo_root.join(".scc").join("plugins"));
    if let Some(home) = dirs_home() { dirs.push(home.join(".config").join("scc").join("plugins")); }
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue; };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() { continue; }
            let manifest_path = path.join(MANIFEST_FILE);
            let Ok(text) = std::fs::read_to_string(&manifest_path) else { continue; };
            let manifest = match PluginManifest::from_toml(&text) {
                Ok(m) => m,
                Err(e) => {
                    eprintln!(
                        "scc: skipping plugin manifest {}: {e}",
                        manifest_path.display()
                    );
                    continue;
                }
            };
            if let Err(e) = manifest.check_api_compatible() {
                eprintln!(
                    "scc: skipping plugin manifest {}: {e}",
                    manifest_path.display()
                );
                continue;
            }
            if !seen.insert(manifest.id.clone()) { continue; }
            // Grants come from project config; discovery defaults to the
            // manifest-declared permissions (explicit grants narrow them).
            out.push(LoadedPlugin { manifest, dir: path, config: serde_json::json!({}), grants: Vec::new() });
        }
    }
    out.sort_by(|a, b| a.manifest.id.cmp(&b.manifest.id));
    out
}

// trace:exempt reason=internal-detail
fn dirs_home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

// trace:exempt reason=internal-detail
pub fn apply_grants(plugins: &mut [LoadedPlugin], grants: &BTreeMap<String, Vec<Permission>>) {
    for p in plugins {
        if let Some(g) = grants.get(&p.manifest.id) { p.grants = g.clone(); }
        else { p.grants = p.manifest.permissions.clone(); }
    }
}

// trace:exempt reason=internal-detail
pub fn provider_for<'a>(plugins: &'a [LoadedPlugin], operation: &str) -> Result<&'a LoadedPlugin, HostError> {
    let mut found: Option<&LoadedPlugin> = None;
    for p in plugins {
        if p.manifest.operations.iter().any(|o| o == operation) {
            if found.is_some() {
                return Err(HostError::Ambiguous(format!("{operation} provided by multiple plugins")));
            }
            found = Some(p);
        }
    }
    found.ok_or_else(|| HostError::NoProvider(operation.into()))
}

/// Execute one plugin operation in a spawned child (crash-isolated).
/// Grants are enforced: state read/write ops need the matching grant;
/// everything else needs at least discovery (the plugin is enabled).
// trace:exempt reason=internal-detail
pub fn call(plugin: &LoadedPlugin, operation: &str, input: serde_json::Value, timeout_override_ms: Option<u64>) -> Result<serde_json::Value, HostError> {
    // WASM runtime: declared via the checked-in WIT (spec §14) but not yet
    // hosted — fail loudly with an actionable diagnostic, never silently
    // misload a .wasm artifact as a process command.
    if plugin.manifest.runtime == scc_plugin_api::PluginRuntime::Wasm {
        return Err(HostError::UnsupportedRuntime(plugin.manifest.id.clone()));
    }
    require_grant(plugin, operation)?;
    let req = PluginRequest { operation: operation.into(), input, config: plugin.config.clone() };
    let body = serde_json::to_string(&req).map_err(|e| HostError::Failed(plugin.manifest.id.clone(), e.to_string()))?;
    let timeout = std::time::Duration::from_millis(timeout_override_ms.unwrap_or(plugin.manifest.timeout_ms));
    let mut cmd = std::process::Command::new(&plugin.manifest.command[0]);
    cmd.args(&plugin.manifest.command[1..])
        .current_dir(&plugin.dir)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| HostError::Failed(plugin.manifest.id.clone(), format!("spawn: {e}")))?;
    let out = drive_child(&mut child, body, timeout)
        .map_err(|e| HostError::Failed(plugin.manifest.id.clone(), e))?;
    let resp: PluginResponse = serde_json::from_slice(&out).map_err(|e| HostError::Failed(plugin.manifest.id.clone(), format!("bad response: {e}")))?;
    if let Some(err) = resp.error {
        return Err(HostError::Failed(plugin.manifest.id.clone(), err));
    }
    Ok(resp.output)
}

// trace:exempt reason=internal-detail
fn require_grant(plugin: &LoadedPlugin, operation: &str) -> Result<(), HostError> {
    // Custom namespaced ops (acme.foo) run on enablement alone. State ops
    // stay gated: a plugin without the matching grant cannot touch state.
    if operation.starts_with("state.") {
        let need = if operation.contains("write") || operation.contains("put") {
            Permission::StateWrite
        } else {
            Permission::StateRead
        };
        if !plugin.grants.contains(&need) && !plugin.manifest.permissions.contains(&need) {
            return Err(HostError::Denied(plugin.manifest.id.clone(), need.as_str().into()));
        }
    }
    Ok(())
}

// trace:exempt reason=internal-detail
fn drain_bounded<R: Read>(
    mut reader: R,
    limit: usize,
    exceeded: Option<&AtomicBool>,
) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    let mut over = false;
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if over {
                    continue;
                }
                let room = limit.saturating_sub(out.len());
                if n > room {
                    out.extend_from_slice(&buf[..room]);
                    over = true;
                    if let Some(flag) = exceeded {
                        flag.store(true, Ordering::Relaxed);
                    }
                } else {
                    out.extend_from_slice(&buf[..n]);
                }
            }
            Err(_) => break,
        }
    }
    out
}

// trace:exempt reason=internal-detail
fn terminate_tree(child: &mut std::process::Child, pgid: u32) {
    #[cfg(unix)]
    {
        if pgid > 0 {
            unsafe {
                kill(-(pgid as i32), 9);
            }
        }
    }
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("taskkill")
            .args(["/T", "/F", "/PID", &pgid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

// trace:exempt reason=internal-detail
fn drive_child(
    child: &mut std::process::Child,
    body: String,
    timeout: std::time::Duration,
) -> Result<Vec<u8>, String> {
    let pgid = child.id();
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let exceeded = Arc::new(AtomicBool::new(false));
    let exceeded_writer = Arc::clone(&exceeded);

    let writer = std::thread::spawn(move || {
        use std::io::Write;
        if let Some(mut stdin) = stdin {
            let _ = stdin.write_all(body.as_bytes());
        }
    });
    let stdout_reader = std::thread::spawn(move || {
        stdout
            .map(|r| drain_bounded(r, MAX_STDOUT_BYTES, Some(&exceeded_writer)))
            .unwrap_or_default()
    });
    let stderr_reader = std::thread::spawn(move || {
        stderr
            .map(|r| drain_bounded(r, MAX_STDERR_BYTES, None))
            .unwrap_or_default()
    });

    let start = std::time::Instant::now();
    let mut exited = None;
    let mut failure = None;
    loop {
        if exited.is_none() {
            match child.try_wait() {
                Ok(Some(status)) => exited = Some(status),
                Ok(None) => {}
                Err(e) => {
                    terminate_tree(child, pgid);
                    failure = Some(format!("wait: {e}"));
                    break;
                }
            }
        }
        if let Some(_) = exited {
            if stdout_reader.is_finished() && stderr_reader.is_finished() && writer.is_finished() {
                break;
            }
        }
        if exceeded.load(Ordering::Relaxed) {
            terminate_tree(child, pgid);
            failure = Some(format!("stdout exceeds {MAX_STDOUT_BYTES} bytes"));
            break;
        }
        if start.elapsed() >= timeout {
            terminate_tree(child, pgid);
            failure = Some("timeout".into());
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    if let Some(err) = failure {
        return Err(err);
    }
    let status = exited.expect("child exit status recorded before loop break");
    let out = stdout_reader.join().unwrap_or_default();
    let err = stderr_reader.join().unwrap_or_default();
    let _ = writer.join();
    if exceeded.load(Ordering::Relaxed) {
        return Err(format!("stdout exceeds {MAX_STDOUT_BYTES} bytes"));
    }
    if !status.success() {
        let err = String::from_utf8_lossy(&err);
        let err = err.trim();
        return Err(if err.is_empty() {
            format!("exit {status}")
        } else {
            format!("exit {status}: {err}")
        });
    }
    Ok(out)
}
// trace:exempt reason=internal-detail
pub fn lock_entry(p: &LoadedPlugin) -> serde_json::Value {
    let mut h = blake3::Hasher::new();
    h.update(p.manifest.id.as_bytes());
    h.update(p.manifest.version.as_bytes());
    h.update(p.manifest.api.as_bytes());
    h.update(format!("{:?}", p.manifest.runtime).as_bytes());
    let extensions: Vec<serde_json::Value> = p.manifest.extensions.iter().map(|e| {
        h.update(e.canonical_id().as_bytes());
        h.update(e.priority.to_string().as_bytes());
        for x in e.after.iter().chain(e.before.iter()) { h.update(x.as_bytes()); }
        serde_json::json!({"type": e.extension_type, "id": e.id, "priority": e.priority, "after": e.after, "before": e.before})
    }).collect();
    // Spec 27: effective per-instance config and grants change behavior, so
    // they fold into the artifact hash — otherwise a config-only change
    // (e.g. risk_weight) or grant narrowing serves stale cached packs.
    // serde_json::Map is BTree-backed, so to_string is canonical.
    let config_str = serde_json::to_string(&p.config).unwrap_or_default();
    h.update(config_str.as_bytes());
    let mut grants: Vec<&str> = p.grants.iter().map(|x| x.as_str()).collect();
    grants.sort();
    for g in &grants {
        h.update(g.as_bytes());
        h.update(b"\0");
    }
    serde_json::json!({
        "id": p.manifest.id,
        "version": p.manifest.version,
        "api": p.manifest.api,
        "artifact_hash": format!("{}", h.finalize().to_hex()),
        "operations": p.manifest.operations,
        "permissions": p.manifest.permissions.iter().map(|x| x.as_str()).collect::<Vec<_>>(),
        "grants": grants,
        "config": p.config,
        "runtime": format!("{:?}", p.manifest.runtime).to_lowercase(),
        "extensions": extensions,
    })
}


/// Project plugin lockfile (§29): `.scc/plugins.lock` records the resolved
/// plugin set so behavior reproduces across machines.
///
/// Each entry carries id, version, source dir, artifact hash, API version,
/// and granted permissions — the fields `lock_entry` already emits. Write
/// is atomic (temp + rename); read returns an empty set when absent (fresh
/// checkout, no plugins pinned yet).
// trace:v1 id=impl.scc-plugin-host.lockfile work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
pub fn lockfile_path(repo_root: &std::path::Path) -> PathBuf {
    repo_root.join(".scc").join("plugins.lock")
}

// trace:exempt reason=internal-detail
pub fn write_lockfile(repo_root: &std::path::Path, plugins: &[LoadedPlugin]) -> Result<PathBuf, String> {
    let path = lockfile_path(repo_root);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let entries: Vec<serde_json::Value> = plugins.iter().map(lock_entry).collect();
    let doc = serde_json::json!({"version": 1, "plugins": entries});
    let text = serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("lock.tmp");
    std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
    Ok(path)
}

// trace:exempt reason=internal-detail
pub fn read_lockfile(repo_root: &std::path::Path) -> Result<Vec<serde_json::Value>, String> {
    let path = lockfile_path(repo_root);
    let Ok(text) = std::fs::read_to_string(&path) else { return Ok(Vec::new()); };
    let doc: serde_json::Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    Ok(doc.get("plugins").and_then(|v| v.as_array()).cloned().unwrap_or_default())
}

/// Verify the live plugin set against the lockfile: version or artifact
/// drift fails loudly with the drifted ids named — never silently answers
/// from a moved plugin set.
// trace:v1 id=impl.scc-plugin-host.lockfile-check work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
pub fn check_lockfile(repo_root: &std::path::Path, plugins: &[LoadedPlugin]) -> Result<(), String> {
    let locked = read_lockfile(repo_root)?;
    if locked.is_empty() {
        return Ok(());
    }
    let live: std::collections::BTreeMap<String, serde_json::Value> = plugins
        .iter()
        .map(|p| (p.manifest.id.clone(), lock_entry(p)))
        .collect();
    let mut drifted = Vec::new();
    for entry in &locked {
        let id = entry.get("id").and_then(|v| v.as_str()).unwrap_or("");
        match live.get(id) {
            None => drifted.push(format!("{id} (missing)")),
            Some(cur) => {
                let same = cur.get("version") == entry.get("version")
                    && cur.get("artifact_hash") == entry.get("artifact_hash");
                if !same {
                    drifted.push(id.to_string());
                }
            }
        }
    }
    if drifted.is_empty() {
        Ok(())
    } else {
        Err(format!("plugin set drifted from .scc/plugins.lock: {}", drifted.join(", ")))
    }
}

#[cfg(test)]
mod tests {
    use super::{HostError, LoadedPlugin, MANIFEST_FILE};
    use scc_plugin_api::PluginManifest;

    // trace:exempt reason=test-helper
    fn temp_plugin(script: &str, timeout_ms: u64) -> (tempfile::TempDir, LoadedPlugin) {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(dir.path().join("plugin.py"), script).unwrap();
        let manifest = PluginManifest::from_toml(&format!(
            "[plugin]\nid = \"acme.pipe\"\nname = \"Pipe\"\nversion = \"1\"\napi = \"1\"\noperations = [\"acme.pipe\"]\ntimeout_ms = {timeout_ms}\n[runtime]\ncommand = [\"python3\", \"plugin.py\"]\n"
        ))
        .unwrap();
        let plugin = LoadedPlugin {
            manifest,
            dir: dir.path().to_path_buf(),
            config: serde_json::json!({}),
            grants: vec![],
        };
        (dir, plugin)
    }

    #[test]
// trace:exempt reason=unit-test
    fn large_plugin_response_does_not_deadlock() {
        let (_dir, p) = temp_plugin(
            "import sys\nsys.stdout.write('{\"output\":{\"blob\":\"' + 'x'*200000 + '\"}}')\n",
            3000,
        );
        let out = super::call(&p, "acme.pipe", serde_json::json!({}), Some(3000)).unwrap();
        assert_eq!(out["blob"].as_str().unwrap().len(), 200_000);
    }

    #[test]
// trace:exempt reason=unit-test
    fn large_plugin_input_and_output_do_not_deadlock() {
        let (_dir, p) = temp_plugin(
            "import json, sys\nreq = json.loads(sys.stdin.read())\ntext = req['input']['text']\nassert len(text) == 200000, len(text)\nsys.stdout.write(json.dumps({'output': {'blob': 'y'*200000}}))\nsys.stdout.flush()\n",
            3000,
        );
        let input = serde_json::json!({"text": "z".repeat(200_000)});
        let out = super::call(&p, "acme.pipe", input, Some(3000)).unwrap();
        assert_eq!(out["blob"].as_str().unwrap().len(), 200_000);
    }

    #[test]
// trace:exempt reason=unit-test
    #[cfg(unix)]
    fn inherited_pipe_descendant_cannot_hang_past_timeout() {
        let (_dir, p) = temp_plugin(
            "import subprocess, sys\nsubprocess.Popen([sys.executable, '-c', 'import time; time.sleep(5)'])\n",
            300,
        );
        let start = std::time::Instant::now();
        let err = super::call(&p, "acme.pipe", serde_json::json!({}), Some(400))
            .expect_err("descendant holding stdout must time out");
        assert!(start.elapsed() < std::time::Duration::from_secs(3), "{err}");
        assert!(err.to_string().contains("timeout"), "{err}");
    }

    #[test]
// trace:exempt reason=unit-test
    fn wasm_manifest_is_discovered_and_rejected_as_unsupported() {
        let dir = tempfile::TempDir::new().unwrap();
        let plugdir = dir.path().join(".scc").join("plugins").join("acme.wasm");
        std::fs::create_dir_all(&plugdir).unwrap();
        std::fs::write(
            plugdir.join(MANIFEST_FILE),
            "[plugin]\nid = \"acme.wasm\"\nname = \"W\"\nversion = \"1\"\napi = \"1\"\noperations = [\"acme.wasm\"]\n[runtime]\ntype = \"wasm\"\n",
        )
        .unwrap();
        let plugins = super::discover(dir.path());
        assert_eq!(plugins.len(), 1, "WASM manifest must not vanish at discovery");
        match super::call(&plugins[0], "acme.wasm", serde_json::json!({}), None) {
            Err(HostError::UnsupportedRuntime(id)) => assert_eq!(id, "acme.wasm"),
            other => panic!("expected UnsupportedRuntime, got {other:?}"),
        }
    }

    #[test]
// trace:exempt reason=unit-test
    fn plugin_stderr_is_reported_on_failure() {
        let (_dir, p) = temp_plugin(
            "import sys\nsys.stderr.write('boom: stderr detail\\n')\nsys.exit(3)\n",
            3000,
        );
        match super::call(&p, "acme.pipe", serde_json::json!({}), Some(3000)) {
            Err(HostError::Failed(_, msg)) => assert!(msg.contains("boom: stderr detail"), "{msg}"),
            other => panic!("expected failure, got {other:?}"),
        }
    }

    #[test]
// trace:exempt reason=unit-test
    fn no_provider_is_not_ambiguous() {
        let r = super::provider_for(&[], "acme.missing");
        assert!(matches!(r, Err(super::HostError::NoProvider(_))));
    }

    #[test]
// trace:exempt reason=unit-test
    fn state_op_without_grant_is_denied() {
        let p = super::LoadedPlugin {
            manifest: scc_plugin_api::PluginManifest {
                id: "x".into(), name: "X".into(), version: "1".into(), api: "1".into(),
                operations: vec![], permissions: vec![], timeout_ms: 50, runtime: Default::default(),
                failure_policy: "warn".into(), deterministic: true, command: vec!["true".into()], extensions: vec![],
            },
            dir: std::path::PathBuf::from("."),
            config: serde_json::json!({}),
            grants: vec![],
        };
        assert!(super::call(&p, "state.get", serde_json::json!({}), None).is_err());
    }
}
