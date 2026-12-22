//! SCC plugin host: discovery, loading, permissions, execution, diagnostics.
//!
//! Process plugins (spec section 15): a `scc-plugin.toml` manifest plus a
//! command speaking JSON over stdio. One request per process spawn (simple,
//! crash-isolated, no lingering children); `timeout_ms` + `failure_policy`
//! bound every call. Grants are checked before spawn — a plugin never
//! executes code it was not granted (spec 21).

use scc_plugin_api::{Permission, PluginManifest, PluginRequest, PluginResponse};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};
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
pub fn discover(repo_root: &Path) -> Vec<LoadedPlugin> {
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
            // Default grants come from the manifest; apply_grants narrows
            // them from project config before any plugin can run.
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

/// Resolve the runnable plugin set from discovery + project config.
///
/// Repo-local plugins are deny-by-default: only ids explicitly listed in
/// `plugins.enabled` are active (an empty list enables nothing). Effective
/// grants come from project config when present, otherwise the manifest's
/// declared permissions; unknown grant names surface as diagnostics.
// trace:v1 id=impl.scc-plugin-host.active-plugins work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
pub fn active_plugins(
    repo_root: &Path,
    enabled: &[String],
    configs: &BTreeMap<String, serde_json::Value>,
    grants: &BTreeMap<String, Vec<String>>,
) -> (Vec<LoadedPlugin>, Vec<PluginDiagnostic>) {
    let mut diagnostics = Vec::new();
    let mut plugins = discover(repo_root);
    plugins.retain(|p| enabled.iter().any(|id| id == &p.manifest.id));
    for p in &mut plugins {
        if let Some(c) = configs.get(&p.manifest.id) {
            p.config = c.clone();
        }
    }
    let mut parsed_grants: BTreeMap<String, Vec<Permission>> = BTreeMap::new();
    for (k, v) in grants {
        let mut perms = Vec::new();
        for s in v {
            match Permission::parse(s) {
                Ok(p) => perms.push(p),
                Err(e) => diagnostics.push(PluginDiagnostic {
                    plugin: k.clone(),
                    operation: "grants".into(),
                    error: e,
                    action: "skipped".into(),
                }),
            }
        }
        parsed_grants.insert(k.clone(), perms);
    }
    apply_grants(&mut plugins, &parsed_grants);
    (plugins, diagnostics)
}

// trace:exempt reason=internal-detail
pub fn apply_grants(plugins: &mut [LoadedPlugin], grants: &BTreeMap<String, Vec<Permission>>) {
    for p in plugins {
        if let Some(g) = grants.get(&p.manifest.id) { p.grants = g.clone(); }
        else { p.grants = p.manifest.permissions.clone(); }
    }
}

/// Deterministic extension order (§19): priority ascending, plugin id
/// ascending, then before/after DAG edges. Unknown references and cycles
/// are startup errors — never silent misordering.
// trace:exempt reason=internal-detail
#[derive(Debug, Clone)]
pub struct ExtensionOrder {
    pub extension_type: String,
    pub id: String,
    pub priority: i32,
    pub after: Vec<String>,
    pub before: Vec<String>,
}

// trace:exempt reason=internal-detail
impl ExtensionOrder {
    // trace:exempt reason=internal-detail
    pub fn key(&self) -> String { format!("{}:{}", self.extension_type, self.id) }
}

// trace:exempt reason=internal-detail
pub fn order_extensions(extensions: &[ExtensionOrder]) -> Result<Vec<usize>, String> {
    let n = extensions.len();
    // Node key: canonical `type:id`.
    let key_of = |i: usize| -> String { extensions[i].key() };
    let mut index: BTreeMap<String, usize> = BTreeMap::new();
    for i in 0..n {
        let k = key_of(i);
        if index.insert(k.clone(), i).is_some() {
            return Err(format!("duplicate extension registration '{k}'"));
        }
    }
    // Edges: after(X) means X -> self; before(Y) means self -> Y.
    let mut preds: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); n];
    let mut succs: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); n];
    for i in 0..n {
        for a in &extensions[i].after {
            let j = *index.get(a).ok_or_else(|| {
                format!("extension '{}' orders after unknown '{}'", key_of(i), a)
            })?;
            if j != i {
                preds[i].insert(j);
                succs[j].insert(i);
            }
        }
        for b in &extensions[i].before {
            let j = *index.get(b).ok_or_else(|| {
                format!("extension '{}' orders before unknown '{}'", key_of(i), b)
            })?;
            if j != i {
                succs[i].insert(j);
                preds[j].insert(i);
            }
        }
    }
    // Kahn with (priority, plugin-id, index) tie-break — deterministic.
    let mut ready: Vec<usize> = (0..n).filter(|&i| preds[i].is_empty()).collect();
    let sort_key = |i: &usize| (extensions[*i].priority, extensions[*i].id.clone(), *i);
    ready.sort_by_key(sort_key);
    let mut out = Vec::with_capacity(n);
    while let Some(i) = ready.first().cloned() {
        ready.remove(0);
        out.push(i);
        let mut newly: Vec<usize> = Vec::new();
        for &j in &succs[i] {
            preds[j].remove(&i);
            if preds[j].is_empty() {
                newly.push(j);
            }
        }
        ready.extend(newly);
        ready.sort_by_key(sort_key);
    }
    if out.len() != n {
        let stuck: Vec<String> = (0..n).filter(|i| !out.contains(i)).map(key_of).collect();
        return Err(format!("extension ordering cycle: {}", stuck.join(", ")));
    }
    Ok(out)
}

/// Flattened manifest extensions in deterministic DAG execution order as
/// `(plugin_index, extension_index)` pairs into the supplied plugin slice.
// trace:exempt reason=internal-detail
pub fn ordered_extension_refs(plugins: &[LoadedPlugin]) -> Result<Vec<(usize, usize)>, String> {
    let mut orders = Vec::new();
    let mut refs = Vec::new();
    for (pi, p) in plugins.iter().enumerate() {
        for (ei, e) in p.manifest.extensions.iter().enumerate() {
            orders.push(ExtensionOrder {
                extension_type: e.extension_type.clone(),
                id: e.id.clone(),
                priority: e.priority,
                after: e.after.clone(),
                before: e.before.clone(),
            });
            refs.push((pi, ei));
        }
    }
    let order = order_extensions(&orders)?;
    Ok(order.into_iter().map(|i| refs[i]).collect())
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

// trace:exempt reason=internal-detail
fn capability_matches(granted: &Permission, need: &Permission) -> bool {
    granted == need
        || matches!(
            (granted, need),
            (Permission::GraphContribute, Permission::EvidenceContribute)
                | (Permission::EvidenceContribute, Permission::GraphContribute)
        )
}

// trace:exempt reason=internal-detail
pub fn has_permission(plugin: &LoadedPlugin, need: &Permission) -> bool {
    plugin.grants.iter().any(|g| capability_matches(g, need))
}

// trace:v1 id=impl.scc-plugin-host.require-permission work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
pub fn require_permission(plugin: &LoadedPlugin, need: Permission) -> Result<(), HostError> {
    if has_permission(plugin, &need) {
        Ok(())
    } else {
        Err(HostError::Denied(plugin.manifest.id.clone(), need.as_str().into()))
    }
}

/// Execute one plugin operation in a spawned child (crash-isolated).
/// Effective grants are enforced per operation before spawn; the child
/// receives a scrubbed environment allowlist rather than the parent's.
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
        .env_clear();
    for key in ENV_ALLOWLIST {
        if let Some(v) = std::env::var_os(key) {
            cmd.env(key, v);
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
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
const ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "HOME",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TMPDIR",
    "TMP",
    "TEMP",
    "USER",
    "LOGNAME",
    "TZ",
    // Windows process/bootstrap essentials.
    "SystemRoot",
    "ComSpec",
    "PATHEXT",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
];

// trace:v1 id=impl.scc-plugin-host.require-grant work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
fn require_grant(plugin: &LoadedPlugin, operation: &str) -> Result<(), HostError> {
    // State ops are gated on effective grants only: project grants narrow
    // manifest defaults, so a removed permission must deny even when the
    // manifest requested it. `delete` mutates state and needs StateWrite.
    if operation.starts_with("state.") {
        let write = operation.ends_with(".put")
            || operation.ends_with(".write")
            || operation.ends_with(".delete");
        let need = if write { Permission::StateWrite } else { Permission::StateRead };
        return require_permission(plugin, need);
    }
    // Custom namespaced ops (acme.foo) run on enablement alone; built-in
    // content/contribution paths enforce their capability grants.
    match operation {
        "plugins.contribute" | "plugins.promote" => {
            require_permission(plugin, Permission::GraphContribute)
        }
        "evidence.import" => require_permission(plugin, Permission::EvidenceContribute),
        "extraction.extract" | "resolution.resolve" => {
            require_permission(plugin, Permission::RepoRead)
        }
        "graph.query" | "graph.read" => require_permission(plugin, Permission::GraphRead),
        _ => Ok(()),
    }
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
        if exited.is_some() && stdout_reader.is_finished() && stderr_reader.is_finished() && writer.is_finished() {
            break;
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
fn hash_plugin_tree(dir: &Path, h: &mut blake3::Hasher) {
    fn walk(root: &Path, cur: &Path, out: &mut Vec<(String, PathBuf, bool)>) {
        let Ok(entries) = std::fs::read_dir(cur) else { return; };
        let mut items: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        items.sort();
        for path in items {
            let Ok(meta) = std::fs::symlink_metadata(&path) else { continue; };
            if meta.file_type().is_symlink() {
                let rel = path.strip_prefix(root).unwrap_or(&path).to_string_lossy().replace('\\', "/");
                out.push((rel, path, true));
            } else if meta.is_dir() {
                walk(root, &path, out);
            } else if meta.is_file() {
                let rel = path.strip_prefix(root).unwrap_or(&path).to_string_lossy().replace('\\', "/");
                out.push((rel, path, false));
            }
        }
    }
    let mut files = Vec::new();
    walk(dir, dir, &mut files);
    files.sort_by(|a, b| a.0.cmp(&b.0));
    for (rel, path, is_symlink) in files {
        h.update(rel.as_bytes());
        h.update(b"\0");
        if is_symlink {
            let target = std::fs::read_link(&path).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
            h.update(b"symlink\0");
            h.update(target.as_bytes());
        } else {
            h.update(b"file\0");
            match std::fs::read(&path) {
                Ok(bytes) => {
                    h.update(&(bytes.len() as u64).to_le_bytes());
                    h.update(&bytes);
                }
                Err(_) => {
                    h.update(b"<unreadable>");
                }
            }
        }
        h.update(b"\0");
    }
}

// trace:exempt reason=internal-detail
pub fn lock_entry(p: &LoadedPlugin) -> serde_json::Value {
    let mut h = blake3::Hasher::new();
    h.update(p.manifest.id.as_bytes());
    h.update(b"\0");
    h.update(p.manifest.version.as_bytes());
    h.update(b"\0");
    h.update(p.manifest.api.as_bytes());
    h.update(b"\0");
    h.update(format!("{:?}", p.manifest.runtime).as_bytes());
    h.update(b"\0");
    for arg in &p.manifest.command {
        h.update(arg.as_bytes());
        h.update(b"\0");
    }
    for op in &p.manifest.operations {
        h.update(op.as_bytes());
        h.update(b"\0");
    }
    let mut perms: Vec<&str> = p.manifest.permissions.iter().map(|x| x.as_str()).collect();
    perms.sort();
    for perm in &perms {
        h.update(perm.as_bytes());
        h.update(b"\0");
    }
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
    h.update(b"\0");
    let mut grants: Vec<&str> = p.grants.iter().map(|x| x.as_str()).collect();
    grants.sort();
    for g in &grants {
        h.update(g.as_bytes());
        h.update(b"\0");
    }
    // Plugin artifact bytes: a swapped script/binary must change the hash.
    hash_plugin_tree(&p.dir, &mut h);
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
pub fn lockfile_path(repo_root: &Path) -> PathBuf {
    repo_root.join(".scc").join("plugins.lock")
}

// trace:exempt reason=internal-detail
pub fn write_lockfile(repo_root: &Path, plugins: &[LoadedPlugin]) -> Result<PathBuf, String> {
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
pub fn read_lockfile(repo_root: &Path) -> Result<Vec<serde_json::Value>, String> {
    let path = lockfile_path(repo_root);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("read {}: {e}", path.display())),
    };
    let doc: serde_json::Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    Ok(doc.get("plugins").and_then(|v| v.as_array()).cloned().unwrap_or_default())
}

/// Verify the live plugin set against the lockfile: version or artifact
/// drift fails loudly with the drifted ids named — never silently answers
/// from a moved plugin set. An existing lockfile must pin every live
/// plugin; unlocked additions drift too.
// trace:v1 id=impl.scc-plugin-host.lockfile-check work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
pub fn check_lockfile(repo_root: &Path, plugins: &[LoadedPlugin]) -> Result<(), String> {
    let path = lockfile_path(repo_root);
    if !path.exists() {
        return Ok(());
    }
    let locked = read_lockfile(repo_root)?;
    let live: std::collections::BTreeMap<String, serde_json::Value> = plugins
        .iter()
        .map(|p| (p.manifest.id.clone(), lock_entry(p)))
        .collect();
    let locked_ids: std::collections::BTreeSet<String> = locked
        .iter()
        .filter_map(|e| e.get("id").and_then(|v| v.as_str()).map(str::to_string))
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
    for id in live.keys() {
        if !locked_ids.contains(id) {
            drifted.push(format!("{id} (unlocked)"));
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

    // trace:exempt reason=internal-detail
    fn plugin_with(perms: Vec<scc_plugin_api::Permission>, grants: Vec<scc_plugin_api::Permission>) -> super::LoadedPlugin {
        super::LoadedPlugin {
            manifest: scc_plugin_api::PluginManifest {
                id: "x".into(), name: "X".into(), version: "1".into(), api: "1".into(),
                operations: vec!["acme.echo".into()], permissions: perms, timeout_ms: 50,
                runtime: Default::default(), failure_policy: "warn".into(),
                deterministic: true, command: vec!["true".into()], extensions: vec![],
            },
            dir: std::path::PathBuf::from("."),
            config: serde_json::json!({}),
            grants,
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

    #[test]
// trace:exempt reason=unit-test
    fn effective_grants_revoke_manifest_permissions() {
        use scc_plugin_api::Permission;
        let p = plugin_with(
            vec![Permission::StateRead, Permission::StateWrite],
            vec![Permission::StateRead],
        );
        assert!(super::call(&p, "state.put", serde_json::json!({}), None).is_err());
        assert!(super::call(&p, "state.delete", serde_json::json!({}), None).is_err());
        // operation permissions accept only effective grants, never manifest fallback
        let p = plugin_with(vec![Permission::GraphContribute], vec![]);
        assert!(super::call(&p, "plugins.contribute", serde_json::json!({}), None).is_err());
        assert!(super::call(&p, "evidence.import", serde_json::json!({}), None).is_err());
        assert!(super::call(&p, "resolution.resolve", serde_json::json!({}), None).is_err());
    }

    #[test]
// trace:exempt reason=unit-test
    fn delete_requires_state_write_and_alias_covers_contribution() {
        use scc_plugin_api::Permission;
        let read_only = plugin_with(vec![], vec![Permission::StateRead]);
        assert!(super::call(&read_only, "state.delete", serde_json::json!({}), None).is_err());
        let evidence_only = plugin_with(vec![], vec![Permission::EvidenceContribute]);
        assert!(super::require_permission(&evidence_only, Permission::GraphContribute).is_ok());
        let graph_only = plugin_with(vec![], vec![Permission::GraphContribute]);
        assert!(super::require_permission(&graph_only, Permission::EvidenceContribute).is_ok());
    }

    #[test]
// trace:exempt reason=unit-test
    fn artifact_hash_covers_command_operations_and_files() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let plugdir = root.join(".scc").join("plugins").join("acme.echo");
        std::fs::create_dir_all(&plugdir).unwrap();
        let manifest = "[plugin]\nid = \"acme.echo\"\nname = \"Echo\"\nversion = \"1.0.0\"\napi = \"1\"\noperations = [\"acme.echo\"]\n\n[runtime]\ncommand = [\"python3\", \"plugin.py\"]\n";
        std::fs::write(plugdir.join("scc-plugin.toml"), manifest).unwrap();
        std::fs::write(plugdir.join("plugin.py"), "print(1)\n").unwrap();
        let gp = |id: &str| super::active_plugins(
            root,
            &[id.to_string()],
            &std::collections::BTreeMap::new(),
            &std::collections::BTreeMap::new(),
        ).0.remove(0);
        let h1 = super::lock_entry(&gp("acme.echo"))["artifact_hash"].clone();
        std::fs::write(plugdir.join("plugin.py"), "print(2)\n").unwrap();
        let h2 = super::lock_entry(&gp("acme.echo"))["artifact_hash"].clone();
        assert_ne!(h1, h2, "plugin file bytes must change artifact_hash");
        let m2 = manifest.replace("[\"python3\", \"plugin.py\"]", "[\"python3\", \"-u\", \"plugin.py\"]");
        std::fs::write(plugdir.join("scc-plugin.toml"), m2).unwrap();
        let h3 = super::lock_entry(&gp("acme.echo"))["artifact_hash"].clone();
        assert_ne!(h2, h3, "command must change artifact_hash");
        let m3 = manifest.replace("[\"acme.echo\"]", "[\"acme.echo\", \"acme.extra\"]");
        std::fs::write(plugdir.join("scc-plugin.toml"), m3).unwrap();
        let h4 = super::lock_entry(&gp("acme.echo"))["artifact_hash"].clone();
        assert_ne!(h1, h4, "operations must change artifact_hash");
    }

    #[test]
// trace:exempt reason=unit-test
    fn lockfile_rejects_unlocked_plugins_and_io_errors() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let plugdir = root.join(".scc").join("plugins").join("acme.echo");
        std::fs::create_dir_all(&plugdir).unwrap();
        std::fs::write(
            plugdir.join("scc-plugin.toml"),
            "[plugin]\nid = \"acme.echo\"\nname = \"Echo\"\nversion = \"1.0.0\"\napi = \"1\"\noperations = [\"acme.echo\"]\n\n[runtime]\ncommand = [\"true\"]\n",
        ).unwrap();
        let p = super::active_plugins(
            root,
            &["acme.echo".to_string()],
            &std::collections::BTreeMap::new(),
            &std::collections::BTreeMap::new(),
        ).0.remove(0);
        // An existing empty lockfile must not approve live plugins.
        std::fs::write(root.join(".scc").join("plugins.lock"), "{\"version\":1,\"plugins\":[]}").unwrap();
        let err = super::check_lockfile(root, std::slice::from_ref(&p)).unwrap_err();
        assert!(err.contains("acme.echo") && err.contains("unlocked"), "{err}");
        super::write_lockfile(root, &[p]).unwrap();
        assert!(super::check_lockfile(root, &[]).is_err(), "missing locked plugin drifts");
        // I/O error is propagated, not treated as an absent lockfile.
        std::fs::remove_file(root.join(".scc").join("plugins.lock")).unwrap();
        std::fs::create_dir(root.join(".scc").join("plugins.lock")).unwrap();
        assert!(super::read_lockfile(root).is_err());
    }
}
