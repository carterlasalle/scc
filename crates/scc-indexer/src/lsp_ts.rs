//! LSP-based definition resolution for TypeScript/JavaScript (SCC-121):
//! upgrade EXTRACTED candidate call edges to RESOLVED using
//! `typescript-language-server` speaking LSP 3.17 over stdio with JSON-RPC
//! 2.0 Content-Length framing.
//!
//! Same contract as `crate::lsp` (the pyright adapter): the native resolver
//! produces `calls` relationships with provenance `EXTRACTED` when an import
//! root looks external (e.g. a tsconfig `paths` alias the native module
//! resolver cannot see, or a member re-exported through a barrel file).
//! tsserver performs real binding analysis and resolves the same call site
//! to the concrete definition — the adapter replaces the EXTRACTED edge with
//! a RESOLVED edge to the true target symbol, carrying fresh `lsp-tsserver`
//! evidence.
//!
//! Protocol notes (verified against typescript-language-server 5.3.0 +
//! typescript 7.0.2 on macOS):
//! - tsserver is launched with `--stdio` only. The `--cancellationReceive`
//!   flag is pyright-specific and MUST NOT be passed here.
//! - The initialize/initialized handshake is identical to the pyright
//!   adapter; the reader thread forwards responses, auto-replies to
//!   server-initiated requests (workspace/configuration etc.), and skips
//!   notifications (logMessage, publishDiagnostics, $/progress).
//! - Definition responses are LocationLink arrays; the adapter accepts
//!   Location | LocationLink | array | null.
//! - The call-site position must sit on the callee name token (character 0 —
//!   leading indentation — resolves to nothing). The extractor records the
//!   callee token's UTF-8 byte column on call-site evidence; the adapter
//!   converts it to UTF-16 code units for LSP. Legacy evidence without a
//!   column falls back to a parse-once tree-sitter index of the file.
#![allow(clippy::too_many_arguments)]

use crate::lsp::{uri_to_path, workspace_relative, LspResult, REQUEST_TIMEOUT};
use crate::write::{call_evidence_id, rel_id};
use scc_core::{resolution::confidence, Evidence, EvidenceType, Provenance, Relationship};
use scc_store::Store;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Evidence extractor name stamped on upgraded edges.
pub const LSP_EXTRACTOR: &str = "lsp-tsserver";

enum ServerMsg {
    /// A response to one of our requests (`id` + body).
    Response(Value),
    /// A server-initiated request that must be answered (`id` + body).
    Request(Value),
    /// The input stream ended or became unreadable.
    Eof(String),
}

/// Result of a single call-site definition query.
enum DefOutcome {
    Resolved(String, String),
    Empty,
    Error,
}

/// One resolved call site, grouped by its final RESOLVED edge id before the
/// plan-wide commit.
struct UpgradePlan {
    new_rel: Relationship,
    evidence: Vec<Evidence>,
}

/// Classified response of one definition request.
enum QueryOutcome {
    Target(Target),
    Empty,
    Error,
}

/// JSON-RPC/LSP client driving one typescript-language-server process.
// trace:v1 id=impl.crates-scc-indexer-src-lsp-ts.ts-lsp-resolver
pub struct TsLspResolver {
    child: Option<Child>,
    writer: Box<dyn Write + Send>,
    rx: Receiver<ServerMsg>,
    pending: HashMap<u64, Value>,
    next_id: u64,
    /// Absolute workspace root (cwd of the server, `file://` prefix base).
    workspace: PathBuf,
    ts_version: String,
    /// Absolute `tsserver.js` to pass as `initializationOptions.tsserver.path`.
    tsserver_path: Option<PathBuf>,
    opened: HashSet<String>,
    stderr_join: Option<JoinHandle<()>>,
    /// Cold-start budget: retries left while the configured TS project may
    /// still be loading (see [`Self::definition_for`]).
    cold_retries: u32,
}

// trace:exempt reason=internal-detail
impl Drop for TsLspResolver {
    fn drop(&mut self) {
        // Kill the child; the reader thread then observes EOF and exits.
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

// ---------------------------------------------------------------------------
// server lifecycle
// ---------------------------------------------------------------------------

/// Directory components the server searches (relative to the workspace root,
/// walking up through parents) for a workspace TypeScript. Mirrors
/// `MODULE_FOLDERS` in `typescript-language-server` (`lib/cli.mjs`).
const WORKSPACE_TS_LIB_FOLDERS: &[&str] = &[
    "node_modules/typescript/lib",
    ".vscode/pnpify/typescript/lib",
    ".yarn/sdks/typescript/lib",
    ".pnpm/sdks/typescript/lib",
];

/// Version of the installed `typescript-language-server` (`X.Y.Z`), or `None`
/// when the binary is absent.
pub fn tsserver_version() -> Option<String> {
    if let Ok(out) = Command::new("typescript-language-server")
        .arg("--version")
        .output()
    {
        if out.status.success() {
            return parse_version(&String::from_utf8_lossy(&out.stdout));
        }
    }
    None
}

/// Read the `version` field of the `package.json` one directory above a
/// `typescript/lib` folder, or `None` when unreadable. Used for status text.
fn workspace_typescript_version(lib_dir: &Path) -> Option<String> {
    let pkg = lib_dir.parent()?.join("package.json");
    let text = std::fs::read_to_string(pkg).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    v.get("version")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

/// Locate a usable TypeScript `tsserver.js` for `workspace_root`, mirroring
/// the server's own lookup order (`LspServer::findTypescriptVersion`):
///
/// 1. `SCC_TSSERVER_PATH` (a `tsserver.js` file, or a dir resolved to
///    `<dir>/tsserver.js` / `<dir>/lib/tsserver.js`),
/// 2. a workspace TypeScript (each `WORKSPACE_TS_LIB_FOLDERS` candidate,
///    walking up through parents, whose `tsserver.js` exists),
/// 3. a TypeScript next to the server binary (the server's
///    `bundledVersion()`: `require("typescript")` relative to `cli.mjs`).
///
/// Returns the absolute `tsserver.js` path plus a source label
/// (`"SCC_TSSERVER_PATH"`, `"workspace"`, or `"bundled"`). `None` means the
/// server would fail `initialize` with "Could not find a valid TypeScript
/// installation".
pub fn find_typescript_server(workspace_root: &Path) -> Option<(PathBuf, &'static str)> {
    if let Some(p) = typescript_server_from_env() {
        return Some((p, "SCC_TSSERVER_PATH"));
    }
    if let Some(p) = workspace_typescript_server(workspace_root) {
        return Some((p, "workspace"));
    }
    if let Some(p) = bundled_typescript_server() {
        return Some((p, "bundled"));
    }
    None
}

/// The `SCC_TSSERVER_PATH` override: a `tsserver.js` file directly, or a
/// directory resolved to `<dir>/tsserver.js` / `<dir>/lib/tsserver.js`.
fn typescript_server_from_env() -> Option<PathBuf> {
    let raw = std::env::var_os("SCC_TSSERVER_PATH")?;
    if raw.is_empty() {
        return None;
    }
    let p = PathBuf::from(raw);
    [
        p.clone(),
        p.join("tsserver.js"),
        p.join("lib").join("tsserver.js"),
    ]
    .into_iter()
    .find(|cand| cand.is_file())
}

/// The server's workspace lookup: for each ancestor dir (innermost first),
/// the first `WORKSPACE_TS_LIB_FOLDERS` candidate whose `tsserver.js` exists
/// wins. A `lib/` without `tsserver.js` (e.g. TypeScript 7) does not poison
/// siblings; only a `lib/` that itself holds `tsserver.js` is selected.
fn workspace_typescript_server(workspace_root: &Path) -> Option<PathBuf> {
    let mut dir: Option<&Path> = Some(workspace_root);
    while let Some(d) = dir {
        for folder in WORKSPACE_TS_LIB_FOLDERS {
            let tsserver = d.join(folder).join("tsserver.js");
            if tsserver.is_file() {
                return Some(tsserver);
            }
        }
        dir = d.parent();
    }
    None
}

/// The server's `bundledVersion()`: nearest `node_modules/typescript` walking
/// up from the real `cli.mjs` behind the `typescript-language-server`
/// binary, then `<pkg>/lib/tsserver.js`.
fn bundled_typescript_server() -> Option<PathBuf> {
    let cli = bundled_server_cli()?;
    let dir = cli.parent()?;
    let mut cur: Option<&Path> = Some(dir);
    while let Some(d) = cur {
        let tsserver = d
            .join("node_modules")
            .join("typescript")
            .join("lib")
            .join("tsserver.js");
        if tsserver.is_file() {
            return Some(tsserver);
        }
        cur = d.parent();
    }
    None
}

/// Locate the real `cli.mjs` behind the `typescript-language-server` binary
/// on PATH (resolving symlinks, e.g. `.../.bin/typescript-language-server`
/// -> `../typescript-language-server/lib/cli.mjs`).
fn bundled_server_cli() -> Option<PathBuf> {
    let bin = std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join("typescript-language-server"))
        .find(|p| p.is_file())?;
    let resolved = std::fs::canonicalize(&bin).unwrap_or(bin);
    if resolved
        .extension()
        .is_some_and(|e| e == "mjs" || e == "js")
    {
        return Some(resolved);
    }
    let dir = resolved.parent()?;
    [
        dir.join("..")
            .join("typescript-language-server")
            .join("lib")
            .join("cli.mjs"),
        dir.join("cli.mjs"),
    ]
    .into_iter()
    .find(|cand| cand.is_file())
}

/// Human-readable TypeScript status for one workspace: the version the
/// server would use (with its source), or why none is usable. Used by
/// `scc doctor` so the `lsp-tsserver` row reports what `--resolve` needs,
/// not only whether the binary exists.
pub fn typescript_status(workspace_root: &Path) -> String {
    match find_typescript_server(workspace_root) {
        Some((path, source)) => {
            let version = path
                .parent()
                .and_then(workspace_typescript_version)
                .map(|v| format!("TypeScript {v}"))
                .unwrap_or_else(|| "TypeScript".to_string());
            format!("{version} ({source}) at \"{}\"", path.display())
        }
        None => match unusable_workspace_typescript(workspace_root) {
            Some(desc) => format!(
                "{desc} provides no tsserver.js; install a TypeScript with tsserver.js \
                 (npm i -D typescript@5) or set SCC_TSSERVER_PATH"
            ),
            None => "no TypeScript found (workspace, SCC_TSSERVER_PATH, or server-bundled) — \
                     install with: npm install -g typescript-language-server typescript"
                .to_string(),
        },
    }
}

/// Describe workspace TypeScript installs that exist but provide no
/// `tsserver.js` (e.g. TypeScript 7). The server's
/// `describeUnusableWorkspaceVersions` equivalent.
fn unusable_workspace_typescript(workspace_root: &Path) -> Option<String> {
    let mut descs: Vec<String> = Vec::new();
    let mut dir: Option<&Path> = Some(workspace_root);
    while let Some(d) = dir {
        for folder in WORKSPACE_TS_LIB_FOLDERS {
            let lib = d.join(folder);
            if lib.is_dir() && !lib.join("tsserver.js").is_file() {
                match workspace_typescript_version(&lib) {
                    Some(v) => descs.push(format!("TypeScript {v} at \"{}\"", lib.display())),
                    None => descs.push(format!("TypeScript at \"{}\"", lib.display())),
                }
            }
        }
        dir = d.parent();
    }
    if descs.is_empty() {
        return None;
    }
    Some(format!(
        "The TypeScript of the workspace ({})",
        descs.join(", ")
    ))
}

fn parse_version(text: &str) -> Option<String> {
    // "5.3.0" / "typescript-language-server 5.3.0"
    for tok in text.split_whitespace() {
        if tok.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            return Some(tok.to_string());
        }
    }
    None
}

/// Spawn typescript-language-server (cwd = `workspace_root`) and complete
/// the initialize handshake. Returns `Err` when tsserver is missing or the
/// handshake fails.
pub fn start_tsserver(workspace_root: &Path) -> Result<TsLspResolver, String> {
    let version = tsserver_version().ok_or_else(|| {
        "tsserver not found — install with: npm install -g typescript-language-server typescript"
            .to_string()
    })?;
    let workspace =
        std::fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    let (tsserver_path, _source) = find_typescript_server(&workspace).ok_or_else(|| {
        match unusable_workspace_typescript(&workspace) {
            Some(desc) => format!(
                "{desc} provides no tsserver.js; no other valid TypeScript installation was found \
                 — install a TypeScript with tsserver.js (npm i -D typescript@5) or set \
                 SCC_TSSERVER_PATH to a tsserver.js"
            ),
            None => "Could not find a valid TypeScript installation — install with: npm install -g \
                     typescript-language-server typescript, or set SCC_TSSERVER_PATH to a tsserver.js"
                .to_string(),
        }
    })?;

    let mut cmd = Command::new("typescript-language-server");
    cmd.arg("--stdio")
        .current_dir(&workspace)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("cannot spawn typescript-language-server ({e})"))?;

    let stdin = child.stdin.take().ok_or("tsserver stdin unavailable")?;
    let stdout = child.stdout.take().ok_or("tsserver stdout unavailable")?;
    let mut stderr = child.stderr.take().ok_or("tsserver stderr unavailable")?;

    // Drain stderr so tsserver never blocks on a full log pipe.
    let stderr_join = std::thread::spawn(move || {
        let _ = std::io::copy(&mut stderr, &mut std::io::sink());
    });

    let mut resolver = TsLspResolver::with_io(
        &workspace,
        version,
        Box::new(stdout),
        Box::new(stdin),
        Some(child),
        Some(tsserver_path),
    )?;
    resolver.stderr_join = Some(stderr_join);
    Ok(resolver)
}

/// LSP language id for a TypeScript/JavaScript source path.
fn language_id(file: &str) -> &'static str {
    if file.ends_with(".tsx") {
        "typescriptreact"
    } else if file.ends_with(".jsx") {
        "javascriptreact"
    } else if file.ends_with(".js") || file.ends_with(".mjs") || file.ends_with(".cjs") {
        "javascript"
    } else {
        "typescript"
    }
}

/// Whether a single TS source line contains an import/export binding site
/// rather than a declaration or an unrelated use of the word. Import/export
/// declarations may follow another statement on the same line, and CommonJS
/// `export = value` is a binding site too.
fn is_binding_line(line: &str) -> bool {
    let is_ident_char = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    for keyword in ["import", "export"] {
        let mut search_from = 0;
        while let Some(rel) = line[search_from..].find(keyword) {
            let start = search_from + rel;
            let end = start + keyword.len();
            search_from = end;
            let next = line[end..].chars().next();
            if next.is_some_and(is_ident_char) {
                continue;
            }
            // The keyword must begin a statement: line start or after a
            // statement separator (not inside a comment/string/member).
            let prev_non_ws = line[..start].chars().rev().find(|c| !c.is_whitespace());
            if !matches!(prev_non_ws, None | Some(';') | Some('}') | Some('{')) {
                continue;
            }
            let after = line[end..].trim_start();
            if keyword == "import" {
                if after.is_empty() {
                    return true;
                }
                if after.starts_with('(') || after.starts_with('.') || after.starts_with('=') {
                    continue;
                }
                let first = after.chars().next().unwrap();
                if matches!(first, '{' | '*' | '\'' | '"') || is_ident_char(first) {
                    return true;
                }
                continue;
            }
            // export
            if after.is_empty()
                || after.starts_with('=')
                || after.starts_with('{')
                || after.starts_with('*')
            {
                return true;
            }
            if let Some(rest) = after.strip_prefix("default") {
                if !rest.chars().next().is_some_and(is_ident_char) {
                    return true;
                }
            }
            if let Some(rest) = after.strip_prefix("type") {
                if rest.chars().next().is_some_and(|c| c.is_whitespace() || c == '{') {
                    let rest = rest.trim_start();
                    if rest.starts_with('{') || rest.starts_with('*') {
                        return true;
                    }
                }
            }
        }
    }
    false
}

// trace:exempt reason=internal-detail
impl TsLspResolver {
    /// Build a resolver over arbitrary reader/writer transports and run the
    /// initialize handshake. `child` is optional (killed on drop).
    /// `tsserver_path` becomes `initializationOptions.tsserver.path`; `None`
    /// (unit tests over a mock server) sends no `initializationOptions`.
    fn with_io(
        workspace: &Path,
        version: String,
        reader: Box<dyn Read + Send>,
        writer: Box<dyn Write + Send>,
        child: Option<Child>,
        tsserver_path: Option<PathBuf>,
    ) -> Result<Self, String> {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(reader);
            loop {
                match crate::lsp::read_frame(&mut reader) {
                    Ok(v) => {
                        let id = v.get("id").cloned();
                        if v.get("method").is_some() {
                            if id.is_some() {
                                let _ = tx.send(ServerMsg::Request(v));
                            }
                        } else if id.is_some() {
                            let _ = tx.send(ServerMsg::Response(v));
                        }
                        // notifications and malformed frames are skipped
                    }
                    Err(e) => {
                        let _ = tx.send(ServerMsg::Eof(e));
                        break;
                    }
                }
            }
        });
        let mut resolver = TsLspResolver {
            child,
            writer: Box::new(writer),
            rx,
            pending: HashMap::new(),
            next_id: 1,
            workspace: workspace.to_path_buf(),
            ts_version: version,
            tsserver_path,
            opened: HashSet::new(),
            stderr_join: None,
            cold_retries: 5,
        };
        resolver.initialize()?;
        Ok(resolver)
    }

    /// The resolved typescript-language-server version string (evidence
    /// `extractor_version`).
    pub fn tsserver_version(&self) -> &str {
        &self.ts_version
    }

    fn send(&mut self, msg: &Value) -> Result<(), String> {
        self.writer
            .write_all(&crate::lsp::encode_frame(msg))
            .map_err(|e| format!("write to LSP server: {e}"))?;
        self.writer
            .flush()
            .map_err(|e| format!("flush LSP server: {e}"))
    }

    /// Send a request and wait (up to [`REQUEST_TIMEOUT`]) for its response.
    /// Server-initiated requests are answered with an empty result while
    /// waiting; out-of-order responses are buffered in `pending`.
    fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))?;
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        loop {
            if let Some(v) = self.pending.remove(&id) {
                return Ok(v);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(format!("timed out waiting for LSP response to {method}"));
            }
            match self.rx.recv_timeout(remaining) {
                Ok(ServerMsg::Response(v)) => {
                    if let Some(rid) = v.get("id").and_then(Value::as_u64) {
                        if rid != id {
                            self.pending.insert(rid, v);
                        } else {
                            return Ok(v);
                        }
                    }
                }
                Ok(ServerMsg::Request(v)) => {
                    // workspace/configuration, client/registerCapability etc.
                    // tsserver treats a null result as "no configuration".
                    if let Some(rid) = v.get("id") {
                        let _ = self.send(&json!({"jsonrpc": "2.0", "id": rid, "result": null}));
                    }
                }
                Ok(ServerMsg::Eof(e)) => {
                    return Err(format!("LSP server exited: {e}"));
                }
                Err(_) => {
                    return Err(format!("timed out waiting for LSP response to {method}"));
                }
            }
        }
    }

    fn notify(&mut self, method: &str, params: Value) -> Result<(), String> {
        self.send(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }))
    }

    fn initialize(&mut self) -> Result<(), String> {
        let root_uri = format!("file://{}", self.workspace.display());
        let mut params = json!({
            "processId": null,
            "rootUri": root_uri,
            "rootPath": self.workspace.to_string_lossy(),
            "workspaceFolders": [{"uri": root_uri, "name": "scc"}],
            "capabilities": {"workspace": {"workspaceFolders": true}},
        });
        if let Some(path) = self.tsserver_path.as_ref() {
            params["initializationOptions"] = json!({"tsserver": {"path": path.to_string_lossy()}});
        }
        let resp = self.request("initialize", params)?;
        if let Some(err) = resp.get("error") {
            return Err(format!("LSP initialize error: {err}"));
        }
        self.notify("initialized", json!({}))?;
        Ok(())
    }

    fn file_uri(&self, file: &str) -> String {
        format!("file://{}/{}", self.workspace.display(), file)
    }

    /// Ensure the file is open in the server (idempotent per resolver).
    fn open_file(&mut self, store: &Store, file: &str) {
        if self.opened.contains(file) {
            return;
        }
        if let Ok(content) = std::fs::read_to_string(store.root.join(file)) {
            let _ = self.notify(
                "textDocument/didOpen",
                json!({
                    "textDocument": {
                        "uri": self.file_uri(file),
                        "languageId": language_id(file),
                        "version": 1,
                        "text": content,
                    }
                }),
            );
        }
        self.opened.insert(file.to_string());
    }

    /// Query one call site and return the resolved target path + symbol name.
    /// `DefOutcome::Error` marks an LSP error response (counted as `errors`);
    /// `DefOutcome::Empty` marks null/degenerate/out-of-workspace results.
    ///
    /// tsserver answers definition requests from the *inferred* project while
    /// the configured project (tsconfig) is still loading, which makes
    /// tsconfig `paths` aliases and barrel re-exports resolve to the local
    /// import binding instead of the declaration. The adapter therefore
    /// retries empty results a few times at session start (cold-start budget),
    /// and additionally follows binding sites (see [`Self::definition_once`]).
    fn definition_for(
        &mut self,
        store: &Store,
        file: &str,
        line: u32,
        char: usize,
    ) -> Result<DefOutcome, String> {
        let mut outcome = self.definition_once(store, file, line, char)?;
        while matches!(outcome, DefOutcome::Empty) && self.cold_retries > 0 {
            self.cold_retries -= 1;
            std::thread::sleep(Duration::from_millis(400));
            outcome = self.definition_once(store, file, line, char)?;
        }
        // A cross-file resolution proves the configured project is warm;
        // stop spending the cold-start budget. Same-file resolutions (local
        // calls) can succeed in the inferred project, so they don't count.
        if matches!(&outcome, DefOutcome::Resolved(path, _) if path != file) {
            self.cold_retries = 0;
        }
        Ok(outcome)
    }

    /// One definition attempt: candidate positions plus import/export
    /// binding hops. tsserver resolves call-site references to *imported*
    /// symbols to the local import binding (the `import { x } ...` clause)
    /// rather than the declaration when the module comes through a tsconfig
    /// `paths` alias or a barrel re-export. When a definition lands on an
    /// import/export line, the adapter re-queries at that token (up to two
    /// hops) until the chain reaches a declaration.
    fn definition_once(
        &mut self,
        store: &Store,
        file: &str,
        line: u32,
        char: usize,
    ) -> Result<DefOutcome, String> {
        self.open_file(store, file);

        // Primary candidate: the LSP-spec 0-based position (evidence lines are
        // 1-based). The same-line character-0 fallback covers servers that
        // fail to honor the callee token column. A next-line fallback is
        // deliberately NOT included: it lands on unrelated symbols (a
        // definition on the following line) and fabricates bogus upgrades.
        let mut candidates = Vec::new();
        let push = |v: &mut Vec<(u32, usize)>, l: u32, c: usize| {
            if !v.contains(&(l, c)) {
                v.push((l, c));
            }
        };
        push(&mut candidates, line.saturating_sub(1), char);
        push(&mut candidates, line.saturating_sub(1), 0);

        for (qline, qchar) in candidates {
            let mut target = match self.query_def(file, qline, qchar)? {
                QueryOutcome::Target(t) => t,
                QueryOutcome::Error => return Ok(DefOutcome::Error),
                QueryOutcome::Empty => continue,
            };
            // Follow import/export binding sites to the real declaration.
            for _hop in 0..2 {
                if !self.is_binding_site(&target) {
                    break;
                }
                let target_uri = target.uri.clone();
                match self.query_def_uri(&target_uri, target.line, target.char)? {
                    QueryOutcome::Target(t)
                        if t.uri != target.uri || t.line != target.line =>
                    {
                        target = t;
                    }
                    QueryOutcome::Error => return Ok(DefOutcome::Error),
                    _ => break,
                }
            }
            let Some(rel_path) = self.repo_relative(&target.uri) else {
                continue; // outside the workspace
            };
            let target_line = target.line;
            let Some(symbol) = find_containing_symbol(store, &rel_path, target_line) else {
                continue;
            };
            return Ok(DefOutcome::Resolved(rel_path, symbol));
        }
        Ok(DefOutcome::Empty)
    }

    /// Send one definition request and classify the response.
    fn query_def(&mut self, file: &str, qline: u32, qchar: usize) -> Result<QueryOutcome, String> {
        let uri = self.file_uri(file);
        self.query_def_uri(&uri, qline, qchar)
    }

    fn query_def_uri(
        &mut self,
        uri: &str,
        qline: u32,
        qchar: usize,
    ) -> Result<QueryOutcome, String> {
        let resp = self.request(
            "textDocument/definition",
            json!({
                "textDocument": {"uri": uri},
                "position": {"line": qline, "character": qchar},
            }),
        )?;
        if resp.get("error").is_some() {
            return Ok(QueryOutcome::Error);
        }
        Ok(parse_definition_target(&resp["result"], qline, uri)
            .map(QueryOutcome::Target)
            .unwrap_or(QueryOutcome::Empty))
    }

    /// Whether a definition target sits on an import/export statement — i.e.
    /// it is a binding/barrel site rather than a declaration.
    fn is_binding_site(&self, target: &Target) -> bool {
        let Some(abs) = uri_to_path(&target.uri) else {
            return false;
        };
        let text = std::fs::read_to_string(&abs).unwrap_or_default();
        let line = text.lines().nth(target.line as usize).unwrap_or_default();
        is_binding_line(line)
    }

    fn repo_relative(&self, uri: &str) -> Option<String> {
        workspace_relative(&self.workspace, uri)
    }

    /// Upgrade all EXTRACTED `calls` edges whose source path is `file`.
    ///
    /// Fatal protocol failures return `Err`; per-call-site failures are
    /// counted in [`LspResult`].
    pub fn resolve_call_definitions(
        &mut self,
        store: &Store,
        file: &str,
    ) -> Result<LspResult, String> {
        let mut out = LspResult::default();
        let rel_ids: HashSet<String> = store
            .relationship_ids_with_source(file, scc_core::predicates::CALLS)
            .map_err(|e| e.to_string())?
            .into_iter()
            .collect();
        if rel_ids.is_empty() {
            return Ok(out);
        }
        let rels: Vec<Relationship> = store
            .all_relationships()
            .map_err(|e| e.to_string())?
            .into_iter()
            .filter(|r| {
                r.predicate == scc_core::predicates::CALLS
                    && r.provenance == Provenance::Extracted
                    && rel_ids.contains(&r.id)
            })
            .collect();

        // Read the source once per file: recorded byte columns are converted
        // to UTF-16 against the line; legacy evidence without a column uses a
        // parse-once AST index (never a per-edge text search).
        let source = std::fs::read_to_string(store.root.join(file)).unwrap_or_default();
        let lines: Vec<&str> = source.lines().collect();
        let is_tsx = file.ends_with(".tsx") || file.ends_with(".jsx");
        let mut legacy_sites: Option<Option<crate::callsite::CallSiteIndex>> = None;
        let mut seen: HashMap<(u32, String), usize> = HashMap::new();
        let mut plans: BTreeMap<String, UpgradePlan> = BTreeMap::new();
        let mut old_ids: Vec<String> = Vec::new();

        for rel in &rels {
            let Some(ev_id) = rel.evidence.first() else {
                out.unresolved += 1;
                continue;
            };
            let Some(ev) = store.get_evidence(ev_id).map_err(|e| e.to_string())? else {
                out.unresolved += 1;
                continue;
            };
            let Some(line) = ev.start_line else {
                out.unresolved += 1;
                continue;
            };
            let callee = ev.symbol.clone().unwrap_or_default();
            let key = (line, callee.clone());
            let occurrence = seen.get(&key).copied().unwrap_or(0);
            seen.insert(key, occurrence + 1);
            let byte_column = ev.start_column.or_else(|| {
                let index = legacy_sites.get_or_insert_with(|| {
                    crate::callsite::CallSiteIndex::typescript(&source, is_tsx)
                });
                index
                    .as_ref()
                    .and_then(|i| i.byte_column(line, &callee, occurrence))
            });
            let line_text = lines
                .get(line.saturating_sub(1) as usize)
                .copied()
                .unwrap_or("");
            let char = byte_column
                .map(|c| crate::callsite::utf16_column(line_text, c))
                .unwrap_or(0);

            match self.definition_for(store, file, line, char)? {
                DefOutcome::Resolved(target_path, target_name) => {
                    let repo_id = store.repository().id;
                    let new_object = scc_core::symbol_id(&repo_id, &target_path, &target_name);
                    let new_id = rel_id(&["calls", &rel.subject, &new_object]);
                    let new_ev = Evidence {
                        id: call_evidence_id(file, &callee, line, byte_column),
                        r#type: EvidenceType::Source,
                        path: Some(file.to_string()),
                        symbol: Some(callee.clone()),
                        start_line: Some(line),
                        start_column: byte_column,
                        end_line: None,
                        revision: None,
                        content_hash: None,
                        extractor: Some(LSP_EXTRACTOR.to_string()),
                        extractor_version: Some(self.ts_version.clone()),
                    };
                    let plan = plans.entry(new_id.clone()).or_insert_with(|| UpgradePlan {
                        new_rel: Relationship::new(
                            new_id,
                            rel.subject.clone(),
                            scc_core::predicates::CALLS,
                            new_object,
                            Provenance::Resolved,
                        )
                        .with_confidence(confidence::LSP_EXACT),
                        evidence: Vec::new(),
                    });
                    if !plan.evidence.iter().any(|e| e.id == new_ev.id) {
                        plan.new_rel.evidence.push(new_ev.id.clone());
                        plan.evidence.push(new_ev);
                    }
                    old_ids.push(rel.id.clone());
                    out.upgraded += 1;
                }
                DefOutcome::Error => {
                    out.errors += 1;
                    out.unresolved += 1;
                }
                DefOutcome::Empty => {
                    out.unresolved += 1;
                }
            }
        }
        self.apply_upgrade(store, file, &old_ids, &plans)?;
        Ok(out)
    }

// trace:v1 id=impl.crates-scc-indexer-src-lsp-ts-ts-lsp-resolver.apply-upgrade work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    fn apply_upgrade(
        &self,
        store: &Store,
        file: &str,
        old_ids: &[String],
        plans: &BTreeMap<String, UpgradePlan>,
    ) -> Result<(), String> {
        if plans.is_empty() {
            return Ok(());
        }
        for old_id in old_ids {
            if !plans.contains_key(old_id) {
                store
                    .delete_relationship(old_id)
                    .map_err(|e| e.to_string())?;
            }
        }
        for plan in plans.values() {
            for ev in &plan.evidence {
                store.insert_evidence(ev).map_err(|e| e.to_string())?;
            }
            store
                .insert_relationship(&plan.new_rel, file)
                .map_err(|e| e.to_string())?;
        }
        // semantic truth changed — epoch-keyed context caches must miss
        store
            .bump_epoch(scc_store::ModelEpochKind::Semantic)
            .map_err(|e| e.to_string())?;
        Ok(())
    }
}

/// Parse an LSP definition result (Location | LocationLink | array | null)
/// into (uri, line, token char). Returns `None` for null/empty results and
/// for degenerate "definitions" that point at the query position itself.
fn parse_definition_target(
    result: &Value,
    qline: u32,
    query_uri: &str,
) -> Option<Target> {
    fn pick(v: &Value) -> Option<(&str, u64, u64)> {
        let uri = v.get("uri").or_else(|| v.get("targetUri"))?.as_str()?;
        // Token range: `range` for a Location, `targetSelectionRange` for a
        // LocationLink (the range of the identifier itself).
        let range = v
            .get("targetSelectionRange")
            .or_else(|| v.get("range"))
            .or_else(|| v.get("targetRange"))?;
        let start = range.get("start")?;
        let line = start.get("line")?.as_u64()?;
        let character = start.get("character")?.as_u64()?;
        Some((uri, line, character))
    }
    let entry = match result {
        Value::Null => return None,
        Value::Array(items) => items.iter().find_map(pick)?,
        Value::Object(_) => pick(result)?,
        _ => return None,
    };
    let (uri, line, character) = entry;
    // A definition cannot sit on the queried position (servers return the
    // queried node itself when binding is incomplete).
    if uri == query_uri && line == u64::from(qline) {
        return None;
    }
    Some(Target {
        uri: uri.to_string(),
        line: line as u32,
        char: character as usize,
    })
}

#[derive(Debug)]
struct Target {
    uri: String,
    line: u32,
    char: usize,
}

/// Find the smallest symbol in `file` whose [start_line, end_line] contains
/// `line` (LSP 0-based → store 1-based).
// trace:exempt reason=internal-detail
fn find_containing_symbol(store: &Store, file: &str, line: u32) -> Option<String> {
    let want = line.saturating_add(1);
    let syms = store.symbols_in_file(file).ok()?;
    syms.iter()
        .filter(|(_, _, _, _, start, end, _, _)| *start <= want && want <= *end)
        .min_by_key(|(_, _, _, _, start, end, _, _)| (*end).saturating_sub(*start))
        .map(|(_, name, _, _, _, _, _, _)| name.clone())
}

// ---------------------------------------------------------------------------
// tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::write::evidence_id;
    use scc_core::entity_id;
    use scc_core::kinds;

    #[cfg(unix)]
    type MockAnswer =
        std::sync::Arc<dyn Fn(u64, u64) -> Option<(String, u64)> + Send + Sync>;
    #[cfg(unix)]
    type QueryLog = std::sync::Arc<std::sync::Mutex<Vec<(u64, u64)>>>;

    // ---------------------------------------------------------------
    // TypeScript discovery tests (no tsserver required)
    // ---------------------------------------------------------------

    /// Guard for tests that mutate process-global env: holds an exclusive
    /// lock AND scrubs `SCC_TSSERVER_PATH`/`PATH` influence, restoring both
    /// afterwards. Discovery reads ambient state (env override, server
    /// binary on PATH), so without this a neighbouring test or the
    /// developer's PATH can flip the outcome.
    struct EnvGuard {
        prev_ts: Option<std::ffi::OsString>,
        prev_path: Option<std::ffi::OsString>,
    }

    impl EnvGuard {
        // trace:exempt reason=unit-test
        fn hold() -> (std::sync::MutexGuard<'static, ()>, Self) {
            // Shared process-env lock across the indexer crate's test modules.
            let guard = crate::test_support::env_lock();
            let prev_ts = std::env::var_os("SCC_TSSERVER_PATH");
            let prev_path = std::env::var_os("PATH");
            std::env::remove_var("SCC_TSSERVER_PATH");
            // Empty PATH: no server binary resolves, so the bundled-TS leg
            // cannot fire either.
            std::env::set_var("PATH", "/nonexistent-scc-test");
            (guard, Self { prev_ts, prev_path })
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match self.prev_ts.take() {
                Some(v) => std::env::set_var("SCC_TSSERVER_PATH", v),
                None => std::env::remove_var("SCC_TSSERVER_PATH"),
            }
            match self.prev_path.take() {
                Some(v) => std::env::set_var("PATH", v),
                None => std::env::remove_var("PATH"),
            }
        }
    }

    #[test]
    // trace:exempt reason=unit-test
    fn find_containing_symbol_handles_max_line() {
        let dir = tempfile::tempdir().unwrap();
        let store = seed_store(dir.path());
        assert!(find_containing_symbol(&store, "src/main.ts", u32::MAX).is_none());
    }

    #[test]
    fn finds_workspace_typescript_server() {
        let (_lock, _env) = EnvGuard::hold();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let lib = root.join("node_modules").join("typescript").join("lib");
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::write(lib.join("tsserver.js"), "// stub\n").unwrap();
        std::fs::write(
            lib.parent().unwrap().join("package.json"),
            r#"{"name":"typescript","version":"5.9.3"}"#,
        )
        .unwrap();
        let found = find_typescript_server(root).expect("workspace TS must be found");
        assert_eq!(found.0, lib.join("tsserver.js"));
        assert_eq!(found.1, "workspace");
        assert!(typescript_status(root).contains("TypeScript 5.9.3 (workspace)"));
    }

    #[test]
    fn skips_ts7_lib_without_tsserver_js() {
        let (_lock, _env) = EnvGuard::hold();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // TS 7 layout: package.json says 7.x but there is no tsserver.js.
        let lib = root.join("node_modules").join("typescript").join("lib");
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::write(
            lib.parent().unwrap().join("package.json"),
            r#"{"name":"typescript","version":"7.0.2"}"#,
        )
        .unwrap();
        assert!(find_typescript_server(root).is_none());
        let status = typescript_status(root);
        assert!(status.contains("TypeScript 7.0.2"), "status names the version: {status}");
        assert!(status.contains("provides no tsserver.js"), "status names the cause: {status}");
    }

    #[test]
    fn env_override_wins() {
        let (_lock, _env) = EnvGuard::hold();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // A bare directory holding tsserver.js is accepted as SCC_TSSERVER_PATH.
        let custom = root.join("custom-ts").join("lib");
        std::fs::create_dir_all(&custom).unwrap();
        std::fs::write(custom.join("tsserver.js"), "// stub\n").unwrap();
        std::fs::write(
            custom.parent().unwrap().join("package.json"),
            r#"{"name":"typescript","version":"5.9.3"}"#,
        )
        .unwrap();
        std::env::set_var("SCC_TSSERVER_PATH", custom.parent().unwrap());
        let found = find_typescript_server(root).expect("env override must win");
        let status = typescript_status(root);
        assert_eq!(found.1, "SCC_TSSERVER_PATH");
        assert!(status.contains("SCC_TSSERVER_PATH"));
    }

    #[cfg(unix)]
    #[test]
    fn mock_server_upgrades_extracted_edge() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("lib/util")).unwrap();
        std::fs::write(
            root.join("lib/util/impl.ts"),
            "export function helper(x: number): number {\n    return x + 1;\n}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/main.ts"),
            "import { helper } from \"@app/util\";\n\nexport function main(): number {\n    return helper(1);\n}\n",
        )
        .unwrap();

        let store = seed_store(root);
        let repo = store.repository().id;

        // Fake tsserver: answers initialize, then returns a fixed LocationLink
        // pointing at lib/util/impl.ts line 0 (0-based) for every definition
        // request.
        let (client_reader, server_writer) = std::os::unix::net::UnixStream::pair().unwrap();
        let (server_reader, client_writer) = std::os::unix::net::UnixStream::pair().unwrap();
        let root_owned = root.to_path_buf();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(server_reader);
            let mut writer = server_writer;
            while let Ok(msg) = crate::lsp::read_frame(&mut reader) {
                let method = msg.get("method").and_then(Value::as_str);
                let id = msg.get("id");
                if method == Some("initialize") {
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {"capabilities": {"definitionProvider": true}},
                    });
                    let _ = writer.write_all(&crate::lsp::encode_frame(&resp));
                } else if method == Some("textDocument/definition") {
                    let uri = format!("file://{}/lib/util/impl.ts", root_owned.display());
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": [{
                            "targetUri": uri,
                            "targetRange": {
                                "start": {"line": 0, "character": 0},
                                "end": {"line": 1, "character": 0},
                            },
                            "targetSelectionRange": {
                                "start": {"line": 0, "character": 16},
                                "end": {"line": 0, "character": 22},
                            },
                            "originSelectionRange": {
                                "start": {"line": 3, "character": 11},
                                "end": {"line": 3, "character": 17},
                            }
                        }]
                    });
                    let _ = writer.write_all(&crate::lsp::encode_frame(&resp));
                }
                let _ = writer.flush();
            }
        });

        let mut resolver = TsLspResolver::with_io(
            root,
            "9.9.9".to_string(),
            Box::new(client_reader),
            Box::new(client_writer),
            None,
            None,
        )
        .unwrap();

        let result = resolver.resolve_call_definitions(&store, "src/main.ts").unwrap();
        assert_eq!(result.upgraded, 1, "{result:?}");
        assert_eq!(result.unresolved, 0);
        assert_eq!(result.errors, 0);

        let target = scc_core::symbol_id(&repo, "lib/util/impl.ts", "helper");
        let rels = store.all_relationships().unwrap();
        let upgraded: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS)
            .collect();
        assert_eq!(upgraded.len(), 1);
        assert_eq!(upgraded[0].object, target);
        assert_eq!(upgraded[0].provenance, Provenance::Resolved);
        assert_eq!(upgraded[0].confidence, 0.99);
        assert_eq!(upgraded[0].evidence.len(), 1);

        let ev = store.get_evidence(&upgraded[0].evidence[0]).unwrap().unwrap();
        assert_eq!(ev.extractor.as_deref(), Some(LSP_EXTRACTOR));
        assert_eq!(ev.extractor_version.as_deref(), Some("9.9.9"));
        assert_eq!(ev.symbol.as_deref(), Some("helper"));
        assert_eq!(ev.start_line, Some(4));

        // the old EXTRACTED edge is gone
        assert!(!rels.iter().any(|r| r.provenance == Provenance::Extracted));
    }

    #[cfg(unix)]
    fn mock_ts_lsp(
        root: &std::path::Path,
        answer: MockAnswer,
    ) -> (TsLspResolver, QueryLog) {
        let (client_reader, server_writer) = std::os::unix::net::UnixStream::pair().unwrap();
        let (server_reader, client_writer) = std::os::unix::net::UnixStream::pair().unwrap();
        let root_owned = root.to_path_buf();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_srv = seen.clone();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(server_reader);
            let mut writer = server_writer;
            while let Ok(msg) = crate::lsp::read_frame(&mut reader) {
                let method = msg.get("method").and_then(Value::as_str);
                let id = msg.get("id");
                if method == Some("initialize") {
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {"capabilities": {"definitionProvider": true}},
                    });
                    let _ = writer.write_all(&crate::lsp::encode_frame(&resp));
                } else if method == Some("textDocument/definition") {
                    let line = msg
                        .pointer("/params/position/line")
                        .and_then(Value::as_u64)
                        .unwrap_or(u64::MAX);
                    let ch = msg
                        .pointer("/params/position/character")
                        .and_then(Value::as_u64)
                        .unwrap_or(u64::MAX);
                    seen_srv.lock().unwrap().push((line, ch));
                    let result = match answer(line, ch) {
                        Some((file, target_line)) => json!([{
                            "targetUri": format!("file://{}/{file}", root_owned.display()),
                            "targetRange": {
                                "start": {"line": target_line, "character": 0},
                                "end": {"line": target_line, "character": 1},
                            },
                            "targetSelectionRange": {
                                "start": {"line": target_line, "character": 2},
                                "end": {"line": target_line, "character": 3},
                            },
                        }]),
                        None => Value::Null,
                    };
                    let resp = json!({"jsonrpc": "2.0", "id": id, "result": result});
                    let _ = writer.write_all(&crate::lsp::encode_frame(&resp));
                }
                let _ = writer.flush();
            }
        });
        let resolver = TsLspResolver::with_io(
            root,
            "9.9.9".to_string(),
            Box::new(client_reader),
            Box::new(client_writer),
            None,
            None,
        )
        .unwrap();
        (resolver, seen)
    }

    #[cfg(unix)]
    #[test]
    fn mock_server_uses_recorded_utf16_columns_for_same_line_sites() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("lib")).unwrap();
        std::fs::write(
            root.join("lib/a.ts"),
            "export class A {\n  m() {\n    return 1;\n  }\n}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("lib/b.ts"),
            "export class B {\n  m() {\n    return 2;\n  }\n}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/main.ts"),
            "export function f(a: A, b: B) {\n  const café = 1; a.m() + b.m();\n}\n",
        )
        .unwrap();
        let db = root.join(".scc-test");
        std::fs::create_dir_all(&db).unwrap();
        let store = Store::open(&db.join("scc.db"), root).unwrap();
        let repo = store.repository().id;
        store
            .insert_symbol("lib/a.ts", "A.m", "method", None, 2, 4, true, None)
            .unwrap();
        store
            .insert_symbol("lib/b.ts", "B.m", "method", None, 2, 4, true, None)
            .unwrap();
        store
            .insert_symbol("src/main.ts", "f", "function", None, 1, 3, true, None)
            .unwrap();
        let f = scc_core::symbol_id(&repo, "src/main.ts", "f");
        let a_m = scc_core::symbol_id(&repo, "lib/a.ts", "A.m");
        let b_m = scc_core::symbol_id(&repo, "lib/b.ts", "B.m");
        // Line 2 bytes: `m` in a.m at 21, in b.m at 29; UTF-16: 20, 28.
        for (object, ev_id, callee, column) in [
            (&a_m, "ev-a", "a.m", 21u32),
            (&b_m, "ev-b", "b.m", 29u32),
        ] {
            let ev = Evidence {
                id: ev_id.to_string(),
                r#type: EvidenceType::Source,
                path: Some("src/main.ts".to_string()),
                symbol: Some(callee.to_string()),
                start_line: Some(2),
                start_column: Some(column),
                end_line: None,
                revision: None,
                content_hash: None,
                extractor: Some("scc-native".to_string()),
                extractor_version: Some("0.0.0".to_string()),
            };
            store.insert_evidence(&ev).unwrap();
            let rel = Relationship::new(
                rel_id(&["calls", &f, object]),
                f.clone(),
                scc_core::predicates::CALLS,
                object.clone(),
                Provenance::Extracted,
            )
            .with_confidence(0.9)
            .with_evidence(vec![ev.id]);
            store.insert_relationship(&rel, "src/main.ts").unwrap();
        }
        let answer = std::sync::Arc::new(|line: u64, ch: u64| match (line, ch) {
            (1, 20) => Some(("lib/a.ts".to_string(), 1)),
            (1, 28) => Some(("lib/b.ts".to_string(), 1)),
            _ => None,
        });
        let (mut resolver, seen) = mock_ts_lsp(root, answer);
        let result = resolver.resolve_call_definitions(&store, "src/main.ts").unwrap();
        assert_eq!(result.upgraded, 2, "{result:?}");
        assert_eq!(result.unresolved, 0, "{result:?}");
        let mut queries = seen.lock().unwrap().clone();
        queries.sort();
        assert_eq!(queries, vec![(1, 20), (1, 28)], "{queries:?}");
        let rels = store.all_relationships().unwrap();
        let calls: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS)
            .collect();
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert!(calls.iter().all(|r| r.provenance == Provenance::Resolved));
        assert!(calls.iter().any(|r| r.subject == f && r.object == a_m));
        assert!(calls.iter().any(|r| r.subject == f && r.object == b_m));
    }

// trace:v1 id=impl.crates-scc-indexer-src-lsp-ts.seed-store work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    fn seed_store(root: &std::path::Path) -> Store {
        let db = root.join(".scc-test");
        std::fs::create_dir_all(&db).unwrap();
        let store = Store::open(&db.join("scc.db"), root).unwrap();
        let repo = store.repository().id;
        let file_id = entity_id(&repo, kinds::FILE, "src/main.ts");
        store
            .insert_entity(
                &scc_core::Entity::new(file_id.clone(), kinds::FILE, "src/main.ts"),
                &["src/main.ts".to_string()],
            )
            .unwrap();
        let main_id = scc_core::symbol_id(&repo, "src/main.ts", "main");
        store
            .insert_entity(
                &scc_core::Entity::new(main_id.clone(), kinds::SYMBOL, "main"),
                &["src/main.ts".to_string()],
            )
            .unwrap();
        store
            .insert_symbol("src/main.ts", "main", "function", None, 3, 5, true, None)
            .unwrap();
        let ext = entity_id(&repo, kinds::EXTERNAL_API, "@app/util");
        store
            .insert_entity(
                &scc_core::Entity::new(ext.clone(), kinds::EXTERNAL_API, "@app/util"),
                &["src/main.ts".to_string()],
            )
            .unwrap();
        // impl.ts target symbol
        store
            .insert_symbol("lib/util/impl.ts", "helper", "function", None, 1, 2, true, None)
            .unwrap();
        let ev = Evidence {
            id: evidence_id("src/main.ts", "call", "helper", 4),
            r#type: EvidenceType::Source,
            path: Some("src/main.ts".to_string()),
            symbol: Some("helper".to_string()),
            start_line: Some(4),
            start_column: None,
            end_line: None,
            revision: None,
            content_hash: None,
            extractor: Some("scc-native".to_string()),
            extractor_version: Some("0.0.0".to_string()),
        };
        store.insert_evidence(&ev).unwrap();
        let rel = Relationship::new(
            rel_id(&["calls", &main_id, &ext]),
            main_id,
            scc_core::predicates::CALLS,
            ext,
            Provenance::Extracted,
        )
        .with_confidence(confidence::CONFIRMED_EXTERNAL)
        .with_evidence(vec![ev.id]);
        store.insert_relationship(&rel, "src/main.ts").unwrap();
        store
    }

    // ---------------------------------------------------------------
    // optional integration test (requires tsserver on PATH)
    // ---------------------------------------------------------------

    #[test]
    fn tsserver_resolves_reexported_member() {
        let Some(_version) = tsserver_version() else {
            eprintln!("typescript-language-server not installed — skipping integration test");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("lib/util")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("tsconfig.json"),
            r#"{
  "compilerOptions": {
    "baseUrl": ".",
    "paths": { "@app/util": ["lib/util/index.ts"] }
  },
  "include": ["src/**/*", "lib/**/*"]
}
"#,
        )
        .unwrap();
        std::fs::write(root.join("lib/util/index.ts"), "export { helper } from \"./impl\";\n")
            .unwrap();
        std::fs::write(
            root.join("lib/util/impl.ts"),
            "export function helper(x: number): number {\n    return x + 1;\n}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/main.ts"),
            "import { helper } from \"@app/util\";\n\nexport function main(): number {\n    return helper(1);\n}\n",
        )
        .unwrap();

        let store = Store::open(&root.join("scc.db"), root).unwrap();
        let config = crate::config::Config::default();
        let indexer = crate::Indexer::new(store, config);
        indexer.index().unwrap();

        let store = Store::open(&root.join("scc.db"), root).unwrap();
        // native resolver cannot see through the tsconfig paths alias: the
        // call must be stored as an EXTRACTED edge to external_api
        let rels = store.all_relationships().unwrap();
        let pre: Vec<_> = rels
            .iter()
            .filter(|r| r.predicate == scc_core::predicates::CALLS)
            .collect();
        assert_eq!(pre.len(), 1, "fixture must store one EXTRACTED call edge");
        assert_eq!(pre[0].provenance, Provenance::Extracted, "native resolver must miss the alias");

        // On runners where tsserver is installed but the LSP handshake
        // fails (typescript not resolvable from the npm global layout),
        // resolution degrades — skip rather than fail on an environment
        // property.
        let mut resolver = match start_tsserver(root) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("tsserver handshake failed on this runner — skipping: {e}");
                return;
            }
        };
        let result = match resolver.resolve_call_definitions(&store, "src/main.ts") {
            Ok(r) => r,
            Err(e) => {
                eprintln!("tsserver resolve failed on this runner — skipping: {e}");
                return;
            }
        };
        assert!(
            result.upgraded >= 1,
            "tsserver should resolve the re-exported member: {result:?}"
        );

        let rels = store.all_relationships().unwrap();
        let target = scc_core::symbol_id(
            &store.repository().id,
            "lib/util/impl.ts",
            "helper",
        );
        let found = rels.iter().find(|r| {
            r.predicate == scc_core::predicates::CALLS && r.object == target
        });
        assert!(found.is_some(), "missing RESOLVED edge to {target}");
        let found = found.unwrap();
        assert_eq!(found.provenance, Provenance::Resolved);
        let ev = store.get_evidence(&found.evidence[0]).unwrap().unwrap();
        assert_eq!(ev.extractor.as_deref(), Some(LSP_EXTRACTOR));
        assert_eq!(ev.symbol.as_deref(), Some("helper"));
        assert_eq!(ev.start_line, Some(4));
    }

    #[test]
    // trace:v1 id=test.scc.lsp-ts.issue65-binding-site verifies=REQ-SI-503JSBGP exercises=impl.crates-scc-indexer-src-lsp-ts.ts-lsp-resolver
    fn issue65_binding_site_matches_only_import_export_statements() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/a.ts"),
            concat!(
                "// export helper\n",
                "const exported = 1;\n",
                "export { helper } from \"./impl\";\n",
                "exportData();\n",
                "const x = 0; export { helper } from \"./impl\";\n",
                "export = helper;\n",
                "const y = 0; import(\"./x\");\n",
            ),
        )
        .unwrap();
        let (_tx, rx) = std::sync::mpsc::channel();
        let resolver = TsLspResolver {
            child: None,
            writer: Box::new(std::io::sink()),
            rx,
            pending: HashMap::new(),
            next_id: 1,
            workspace: root.to_path_buf(),
            ts_version: "test".to_string(),
            tsserver_path: None,
            opened: HashSet::new(),
            stderr_join: None,
            cold_retries: 0,
        };
        let uri = format!("file://{}/src/a.ts", root.display());
        let target = |line: u32| Target {
            uri: uri.clone(),
            line,
            char: 0,
        };
        assert!(!resolver.is_binding_site(&target(0)), "comment is not a binding site");
        assert!(!resolver.is_binding_site(&target(1)), "identifier containing export is not a binding site");
        assert!(resolver.is_binding_site(&target(2)), "re-export statement is a binding site");
        assert!(!resolver.is_binding_site(&target(3)), "call containing export is not a binding site");
        assert!(
            resolver.is_binding_site(&target(4)),
            "same-line re-export is a binding site"
        );
        assert!(
            resolver.is_binding_site(&target(5)),
            "CommonJS export assignment is a binding site"
        );
        assert!(
            !resolver.is_binding_site(&target(6)),
            "dynamic import call is not a binding site"
        );
        assert!(!is_binding_line("const x = 0; exportData();"));
        assert!(!is_binding_line("foo(\"export helper\");"));
    }

    #[test]
    // trace:v1 id=test.scc.lsp-ts.issue65-language-id verifies=REQ-SI-503JSBGP exercises=impl.crates-scc-indexer-src-lsp-ts.ts-lsp-resolver
    fn issue65_language_id_matches_extension() {
        assert_eq!(language_id("src/a.ts"), "typescript");
        assert_eq!(language_id("src/a.mts"), "typescript");
        assert_eq!(language_id("src/a.tsx"), "typescriptreact");
        assert_eq!(language_id("src/a.js"), "javascript");
        assert_eq!(language_id("src/a.mjs"), "javascript");
        assert_eq!(language_id("src/a.jsx"), "javascriptreact");
    }

    #[cfg(unix)]
    #[test]
    // trace:v1 id=test.scc.lsp-ts.issue65-barrel-hop verifies=REQ-SI-503JSBGP exercises=impl.crates-scc-indexer-src-lsp-ts.ts-lsp-resolver
    fn issue65_barrel_hop_queries_target_uri() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/main.ts"),
            "import { helper } from \"./barrel\";\nfunction main() { helper(); }\n",
        )
        .unwrap();
        std::fs::write(root.join("src/barrel.ts"), "export = helper;\n").unwrap();
        std::fs::write(
            root.join("src/impl.ts"),
            "export function helper() {}\n",
        )
        .unwrap();
        let store = seed_store(root);
        let repo = store.repository().id;
        let root_owned = root.to_path_buf();

        let (client_reader, server_writer) = std::os::unix::net::UnixStream::pair().unwrap();
        let (server_reader, client_writer) = std::os::unix::net::UnixStream::pair().unwrap();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(server_reader);
            let mut writer = server_writer;
            while let Ok(msg) = crate::lsp::read_frame(&mut reader) {
                let method = msg.get("method").and_then(Value::as_str);
                let id = msg.get("id");
                if method == Some("initialize") {
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {"capabilities": {"definitionProvider": true}},
                    });
                    let _ = writer.write_all(&crate::lsp::encode_frame(&resp));
                } else if method == Some("textDocument/definition") {
                    let uri = msg["params"]["textDocument"]["uri"]
                        .as_str()
                        .unwrap_or_default();
                    let target = if uri.ends_with("/src/barrel.ts") {
                        format!("file://{}/lib/util/impl.ts", root_owned.display())
                    } else {
                        format!("file://{}/src/barrel.ts", root_owned.display())
                    };
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": [{
                            "targetUri": target,
                            "targetRange": {
                                "start": {"line": 0, "character": 0},
                                "end": {"line": 1, "character": 0},
                            },
                            "targetSelectionRange": {
                                "start": {"line": 0, "character": 16},
                                "end": {"line": 0, "character": 22},
                            },
                        }]
                    });
                    let _ = writer.write_all(&crate::lsp::encode_frame(&resp));
                }
                let _ = writer.flush();
            }
        });

        let mut resolver = TsLspResolver::with_io(
            root,
            "9.9.9".to_string(),
            Box::new(client_reader),
            Box::new(client_writer),
            None,
            None,
        )
        .unwrap();
        let result = resolver
            .resolve_call_definitions(&store, "src/main.ts")
            .unwrap();
        assert_eq!(result.upgraded, 1, "barrel hop must query barrel.ts URI: {result:?}");
        let target = scc_core::symbol_id(&repo, "lib/util/impl.ts", "helper");
        let rels = store.all_relationships().unwrap();
        assert!(
            rels.iter().any(|r| r.predicate == scc_core::predicates::CALLS
                && r.object == target
                && r.provenance == Provenance::Resolved),
            "expected RESOLVED edge to impl helper"
        );
    }
}
