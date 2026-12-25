//! Local daemon (docs/DEPLOYMENT_AND_INFRA.md §2): loopback HTTP API per
//! docs/openapi.yaml + filesystem watcher with debounced incremental
//! re-indexing.
//!
//! Security: binds to 127.0.0.1 by default (config.security.listen),
//! validates Host/Origin/Sec-Fetch-Site, requires application/json on POST,
//! and rejects non-read generic operations. All endpoints are repository
//! read-only except `/v1/index` and `/v1/runtime/traces` (documented
//! mutation class).

use scc_store::Store;
use std::io::Read;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;


/// Fail closed on non-loopback binds: SCC serves index-mutating endpoints
/// with no authentication, so LAN exposure needs explicit opt-in
/// (`SCC_ALLOW_REMOTE_LISTEN=1`). Loopback and `localhost` always pass.
// trace:v1 id=impl.crates-scc-cli-src-httpd.require-remote-opt-in work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
fn require_remote_opt_in(addr: &str) -> crate::Result<()> {
    let loopback = match addr.parse::<std::net::SocketAddr>() {
        Ok(sa) => sa.ip().is_loopback(),
        Err(_) => {
            let host = addr.strip_prefix('[').and_then(|s| s.split(']').next());
            let host = host.unwrap_or_else(|| addr.split(':').next().unwrap_or(addr));
            host == "localhost" || host == "127.0.0.1" || host == "::1"
        }
    };
    if loopback {
        return Ok(());
    }
    if std::env::var("SCC_ALLOW_REMOTE_LISTEN").as_deref() == Ok("1") {
        eprintln!("warning: unauthenticated SCC daemon on non-loopback {addr} (explicit opt-in)");
        return Ok(());
    }
    Err(crate::CliError::Other(format!(
        "refusing non-loopback bind {addr}: the SCC daemon has no authentication;          bind config.security.listen to 127.0.0.1 or set SCC_ALLOW_REMOTE_LISTEN=1 to opt in explicitly"
    )))
}

// trace:v1 id=impl.crates-scc-cli-src-httpd.serve
pub fn serve(root: &Path) -> crate::Result<()> {
    let config = crate::load_config(root)?;
    let addr = config.security.listen.clone();

    // watcher thread
    let watch_root = root.to_path_buf();
    let _watcher_handle = if config.index.watch {
        Some(std::thread::spawn(move || {
            let _ = watch_loop_inner(&watch_root, true);
        }))
    } else {
        None
    };

    // Remote listening is unauthenticated by design (loopback-only
    // product): a non-loopback bind refuses unless the operator opts in
    // explicitly. There is no auth token yet — see docs/SECURITY.md.
    require_remote_opt_in(&addr)?;

    let server = tiny_http::Server::http(&addr)
        .map_err(|e| crate::CliError::Other(format!("cannot bind {addr}: {e}")))?;
    println!("scc daemon listening on http://{addr} (root {})", root.display());
    for request in server.incoming_requests() {
        let root = root.to_path_buf();
        let addr = addr.clone();
        let _ = handle_request(root, request, &addr);
    }
    Ok(())
}

// trace:v1 id=impl.crates-scc-cli-src-httpd.handle-request
fn handle_request(
    root: PathBuf,
    mut request: tiny_http::Request,
    addr: &str,
) -> crate::Result<()> {
    if let Err((status, msg)) = validate_request(&request, addr) {
        let payload = serde_json::to_string(&serde_json::json!({"error": msg}))?;
        let response = tiny_http::Response::from_string(payload)
            .with_status_code(status)
            .with_header(
                tiny_http::Header::from_bytes(
                    &b"Content-Type"[..],
                    &b"application/json"[..],
                )
                .unwrap(),
            );
        let _ = request.respond(response);
        return Ok(());
    }
    let url = request.url().to_string();
    let method = request.method().clone();
    let mut body = String::new();
    if method == tiny_http::Method::Post {
        let mut buf = Vec::new();
        request.as_reader().take(8 * 1024 * 1024).read_to_end(&mut buf)?;
        body = String::from_utf8_lossy(&buf).to_string();
    }

    let (status, ctype, payload) = match route(&root, &method.to_string(), &url, &body, addr) {
        Ok(resp) => resp,
        Err(e) => (
            500,
            "application/json".to_string(),
            serde_json::to_string(&serde_json::json!({"error": e.to_string()}))
                .unwrap_or_else(|_| "{\"error\":\"internal error\"}".to_string()),
        ),
    };
    let response = tiny_http::Response::from_string(payload)
        .with_status_code(status)
        .with_header(
            tiny_http::Header::from_bytes(&b"Content-Type"[..], ctype.as_bytes()).unwrap(),
        );
    let _ = request.respond(response);
    Ok(())
}

/// Reject DNS-rebinding Hosts, cross-site Origin/Sec-Fetch-Site requests,
/// and non-JSON POST bodies before route dispatch.
// trace:v1 id=impl.crates-scc-cli-src-httpd.validate-request work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
fn validate_request(request: &tiny_http::Request, addr: &str) -> Result<(), (u16, String)> {
    let host = header_value(request, "host")
        .ok_or_else(|| (400, "missing Host header".to_string()))?;
    if !host_allowed(host, addr) {
        return Err((403, format!("Host '{host}' is not allowed")));
    }
    if let Some(origin) = header_value(request, "origin") {
        if !origin_allowed(origin, addr) {
            return Err((
                403,
                format!("cross-origin request rejected (Origin: {origin})"),
            ));
        }
    }
    if let Some(site) = header_value(request, "sec-fetch-site") {
        let site = site.trim();
        if !site.eq_ignore_ascii_case("same-origin") && !site.eq_ignore_ascii_case("none") {
            return Err((
                403,
                format!("cross-site request rejected (Sec-Fetch-Site: {site})"),
            ));
        }
    }
    if request.method() == &tiny_http::Method::Post
        && !header_value(request, "content-type")
            .map(is_json_content_type)
            .unwrap_or(false)
    {
        return Err((
            415,
            "POST requests require Content-Type: application/json".to_string(),
        ));
    }
    Ok(())
}

// trace:exempt reason=internal-detail
fn header_value<'a>(request: &'a tiny_http::Request, name: &str) -> Option<&'a str> {
    request
        .headers()
        .iter()
        .find(|h| {
            h.field
                .as_str()
                .as_bytes()
                .eq_ignore_ascii_case(name.as_bytes())
        })
        .map(|h| {
            let value: &str = h.value.as_ref();
            value
        })
}

// trace:exempt reason=internal-detail
fn split_authority(authority: &str) -> Option<(String, Option<u16>)> {
    let authority = authority.trim();
    if authority.is_empty()
        || authority.contains('@')
        || authority.contains('/')
        || authority.contains('?')
        || authority.contains('#')
        || authority
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return None;
    }
    let (host, port_part) = if let Some(rest) = authority.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = &rest[..end];
        let after = &rest[end + 1..];
        let port = if after.is_empty() {
            None
        } else {
            Some(after.strip_prefix(':')?)
        };
        (host, port)
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) if !h.contains(':') => (h, Some(p)),
            Some(_) => return None,
            None => (authority, None),
        }
    };
    if host.is_empty() {
        return None;
    }
    let port = match port_part {
        None => None,
        Some(p) => Some(p.parse::<u16>().ok()?),
    };
    Some((host.to_ascii_lowercase(), port))
}

// trace:exempt reason=internal-detail
fn host_is_loopback(host: &str) -> bool {
    host == "localhost"
        || host
            .parse::<IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false)
}

// trace:exempt reason=internal-detail
fn host_matches(req_host: &str, bound_host: &str) -> bool {
    if req_host == bound_host {
        return true;
    }
    if host_is_loopback(bound_host) {
        return host_is_loopback(req_host);
    }
    if matches!(bound_host, "0.0.0.0" | "::") {
        return host_is_loopback(req_host);
    }
    false
}

// trace:exempt reason=internal-detail
fn host_allowed(host_header: &str, addr: &str) -> bool {
    let Some((req_host, req_port)) = split_authority(host_header) else {
        return false;
    };
    let Some((bound_host, bound_port)) = split_authority(addr) else {
        return false;
    };
    let req_port = req_port.unwrap_or(80);
    let bound_port = bound_port.unwrap_or(80);
    if req_port != bound_port {
        return false;
    }
    host_matches(&req_host, &bound_host)
}

// trace:exempt reason=internal-detail
fn origin_allowed(origin: &str, addr: &str) -> bool {
    let Some(rest) = origin.trim().strip_prefix("http://") else {
        return false;
    };
    if rest.is_empty() || rest.contains(['/', '?', '#']) {
        return false;
    }
    let Some((req_host, req_port)) = split_authority(rest) else {
        return false;
    };
    let Some((bound_host, bound_port)) = split_authority(addr) else {
        return false;
    };
    let req_port = req_port.unwrap_or(80);
    let bound_port = bound_port.unwrap_or(80);
    req_port == bound_port && host_matches(&req_host, &bound_host)
}

// trace:exempt reason=internal-detail
fn is_json_content_type(value: &str) -> bool {
    value
        .split(';')
        .next()
        .map(|v| v.trim().eq_ignore_ascii_case("application/json"))
        .unwrap_or(false)
}

// trace:v1 id=impl.scc.http work=WORK-SCC-001 satisfies=REQ-SCC-API
// trace:v1 id=impl.crates-scc-cli-src-httpd.route
// trace:v1 id=impl.crates-scc-cli-src-httpd.decode-component-id satisfies=REQ-SCC-API
fn route(
    root: &Path,
    method: &str,
    url: &str,
    body: &str,
    addr: &str,
) -> crate::Result<(u16, String, String)> {
    let path = url.split('?').next().unwrap_or(url);
    let json_err = |code: u16, msg: String| -> crate::Result<(u16, String, String)> {
        Ok((
            code,
            "application/json".to_string(),
            serde_json::to_string(&serde_json::json!({"error": msg}))?,
        ))
    };
    // Viewer HTML rides the same daemon; JSON stays on /v1/*.
    let html_ok = |body: String| -> crate::Result<(u16, String, String)> {
        Ok((200, "text/html; charset=utf-8".to_string(), body))
    };

    match (method, path) {
        ("GET", "/v1/system") => {
            let store = crate::open_store(root)?;
            if store.snapshot_status()?.is_none() {
                return json_err(409, "not indexed; POST /v1/index first".into());
            }
            let output = scc_engine::invoke(root, "context.overview", serde_json::json!({}))
                .map_err(|e| crate::CliError::Other(e.to_string()))?;
            Ok((200, "application/json".to_string(), serde_json::to_string(&output)?))
        }
        ("POST", "/v1/context/task") => {
            let req: serde_json::Value = match serde_json::from_str(body) {
                Ok(v) => v,
                Err(_) => return json_err(400, "invalid JSON body".to_string()),
            };
            let goal = req.get("goal").and_then(|g| g.as_str()).unwrap_or("");
            if goal.is_empty() {
                return json_err(400, "missing required field: goal".into());
            }
            let store = crate::open_store(root)?;
            if store.snapshot_status()?.is_none() {
                return json_err(409, "not indexed".into());
            }
            let files = json_arr(&req, "files");
            let symbols = json_arr(&req, "symbols");
            let budget = req.get("token_budget").and_then(|b| b.as_u64()).map(|b| b as usize);
            // Transport parity: THE one complete task artifact via the
            // operation registry — same derivation as CLI/MCP. The friendly
            // route is parsing + dispatch only; the engine owns the build.
            let output = scc_engine::invoke(root, "context.task", serde_json::json!({
                "goal": goal, "files": files, "symbols": symbols,
                "budget": budget, "hook": false,
            }))
            .map_err(|e| crate::CliError::Other(e.to_string()))?;
            Ok((200, "application/json".to_string(), serde_json::to_string(&output)?))
        }
        ("POST", "/v1/context/startup") => {
            let input: serde_json::Value = serde_json::from_str(body).unwrap_or(serde_json::json!({}));
            let budget = input.get("token_budget").and_then(|b| b.as_u64()).map(|b| b as usize);
            let store = crate::open_store(root)?;
            if store.snapshot_status()?.is_none() {
                return json_err(409, "not indexed; POST /v1/index first".into());
            }
            // Registry derivation: context.startup builds, allocates, and
            // records the ledger inside the engine — same as CLI/MCP.
            let output = scc_engine::invoke(root, "context.startup", serde_json::json!({"budget": budget}))
                .map_err(|e| crate::CliError::Other(e.to_string()))?;
            Ok((200, "application/json".to_string(), serde_json::to_string(&output)?))
        }
        ("GET", "/v1/atlas") => {
            let store = crate::open_store(root)?;
            if store.snapshot_status()?.is_none() {
                return json_err(409, "not indexed".into());
            }
            let output = scc_engine::invoke(root, "context.atlas", serde_json::json!({}))
                .map_err(|e| crate::CliError::Other(e.to_string()))?;
            Ok((200, "application/json".to_string(), serde_json::to_string(&output)?))
        }
        ("GET", p) if p.starts_with("/v1/components/") => {
            // Path ids arrive percent-encoded (`web%2Fsrc`); decode before
            // lookup so standard clients reach slash-containing components.
            let id = scc_core::decode_component(p.trim_start_matches("/v1/components/"));
            let store = crate::open_store(root)?;
            if store.snapshot_status()?.is_none() {
                return json_err(409, "not indexed".into());
            }
            let output = scc_engine::invoke(root, "context.component", serde_json::json!({"id": id}))
                .map_err(|e| crate::CliError::Other(e.to_string()))?;
            Ok((200, "application/json".to_string(), serde_json::to_string(&output)?))
        }
        ("GET", p) if p.starts_with("/v1/flows/") => {
            // Same decoding contract as the component route above: flow ids
            // may carry encoded separators too.
            let id = scc_core::decode_component(p.trim_start_matches("/v1/flows/"));
            let store = crate::open_store(root)?;
            if store.snapshot_status()?.is_none() {
                return json_err(409, "not indexed".into());
            }
            let output = scc_engine::invoke(root, "context.flow", serde_json::json!({"id": id}))
                .map_err(|e| crate::CliError::Other(e.to_string()))?;
            Ok((200, "application/json".to_string(), serde_json::to_string(&output)?))
        }
        ("POST", "/v1/impact") => {
            let req: serde_json::Value = match serde_json::from_str(body) {
                Ok(v) => v,
                Err(_) => return json_err(400, "invalid JSON body".to_string()),
            };
            let store = crate::open_store(root)?;
            if store.snapshot_status()?.is_none() {
                return json_err(409, "not indexed".into());
            }
            let output = scc_engine::invoke(root, "context.impact", serde_json::json!({
                "files": json_arr(&req, "files"), "symbols": json_arr(&req, "symbols"),
                "diff": req.get("diff").and_then(|d| d.as_str()),
            }))
            .map_err(|e| crate::CliError::Other(e.to_string()))?;
            Ok((200, "application/json".to_string(), serde_json::to_string(&output)?))
        }
        ("POST", "/v1/verify") => {
            let store = crate::open_store(root)?;
            if store.snapshot_status()?.is_none() {
                return json_err(409, "not indexed".into());
            }
            let output = scc_engine::invoke(root, "context.verify", serde_json::json!({}))
                .map_err(|e| crate::CliError::Other(e.to_string()))?;
            Ok((200, "application/json".to_string(), serde_json::to_string(&output)?))
        }
        ("POST", "/v1/index") => {
            scc_engine::invoke(root, "index.full", serde_json::json!({})).map_err(|e| crate::CliError::Other(e.to_string()))?;
            let store = crate::open_store(root)?;
            let status = store.snapshot_status()?;
            Ok((
                202,
                "application/json".to_string(),
                serde_json::to_string(&serde_json::json!({
                    "status": "ok",
                    "revision": status.map(|(s, _)| s.revision).unwrap_or_default(),
                }))?,
            ))
        }
        ("GET", "/v1/index/status") => {
            let store = crate::open_store(root)?;
            match store.snapshot_status()? {
                Some((snap, files)) => Ok((
                    200,
                    "application/json".to_string(),
                    serde_json::to_string(&serde_json::json!({
                        "indexed": true,
                        "revision": snap.revision,
                        "branch": snap.branch,
                        "indexed_at": snap.indexed_at,
                        "files": files,
                    }))?,
                )),
                None => Ok((
                    200,
                    "application/json".to_string(),
                    serde_json::to_string(&serde_json::json!({"indexed": false}))?,
                )),
            }
        }
        ("POST", "/v1/runtime/traces") => {
            let input: serde_json::Value = serde_json::from_str(body).unwrap_or(serde_json::json!({}));
            // Body shapes: OTLP/resourceSpans string OR {body} envelope.
            let payload = input.get("body").and_then(|b| b.as_str()).unwrap_or(body);
            scc_engine::invoke(root, "runtime.ingest", serde_json::json!({"body": payload})).map_err(|e| crate::CliError::Other(e.to_string()))?;
            Ok((202, "application/json".to_string(), serde_json::to_string(&serde_json::json!({"status": "accepted"}))?))
        }
        ("GET", "/v1/operations") => {
            let ids: Vec<serde_json::Value> = scc_engine::ops::OPERATIONS
                .iter()
                .map(|d| serde_json::json!({
                    "id": d.id,
                    "description": d.description,
                    "mutation": format!("{:?}", d.mutation),
                    "streaming": d.streaming,
                    "stability": format!("{:?}", d.stability),
                }))
                .collect();
            Ok((200, "application/json".to_string(), serde_json::to_string(&serde_json::json!({
                "api_version": scc_api::API_VERSION,
                "scc_version": env!("CARGO_PKG_VERSION"),
                "operations": ids,
            }))?))
        }
        ("GET", p) if p.starts_with("/v1/operations/") => {
            let id = p.trim_start_matches("/v1/operations/");
            match scc_engine::ops::describe(id) {
                None => json_err(404, format!("unknown operation '{id}' (see GET /v1/operations)")),
                Some(d) => {
                    let schema = scc_engine::ops::input_schema(id);
                    Ok((200, "application/json".to_string(), serde_json::to_string(&serde_json::json!({
                        "api_version": scc_api::API_VERSION,
                        "scc_version": env!("CARGO_PKG_VERSION"),
                        "operation": serde_json::to_value(d)?,
                        "input_schema": schema,
                    }))?))
                }
            }
        }
        ("POST", p) if p.starts_with("/v1/operations/") => {
            let id = p.trim_start_matches("/v1/operations/");
            if let Some(desc) = scc_engine::ops::describe(id) {
                if desc.mutation != scc_engine::ops::MutationClass::Read {
                    return json_err(
                        403,
                        format!(
                            "operation '{id}' mutates state or session state and is not allowed over the unauthenticated HTTP daemon; use the CLI"
                        ),
                    );
                }
            }
            let input: serde_json::Value = if body.trim().is_empty() {
                serde_json::json!({})
            } else {
                match serde_json::from_str(body) {
                    Ok(v) => v,
                    Err(_) => return json_err(400, "invalid JSON body".to_string()),
                }
            };
            // Custom plugin operations and `import.<plugin-id>` are not in
            // the static registry; invoke() is the authority on whether an
            // operation exists. Unknown ids still map to 404.
            match scc_engine::invoke(root, id, input) {
                Ok(output) => Ok((200, "application/json".to_string(), serde_json::to_string(&serde_json::json!({
                    "operation": id,
                    "api_version": scc_api::API_VERSION,
                    "scc_version": env!("CARGO_PKG_VERSION"),
                    "output": output,
                }))?)),
                Err(e) => {
                    let msg = e.to_string();
                    if msg.starts_with("unknown operation ") {
                        json_err(404, msg)
                    } else {
                        json_err(500, msg)
                    }
                }
            }
        }
        ("GET", "/healthz") => Ok((200, "text/plain".to_string(), "ok".into())),
        ("GET", "/") | ("GET", "/components") | ("GET", "/flows") | ("GET", "/diagram")
        | ("GET", "/search") => {
            let store = crate::open_store(root)?;
            if store.snapshot_status()?.is_none() {
                return json_err(409, "not indexed".into());
            }
            let (vstatus, body) = crate::viewer::serve_viewer(&store, url);
            if vstatus == 200 {
                return html_ok(body);
            }
            Ok((vstatus, "text/html; charset=utf-8".to_string(), body))
        }
        ("GET", p) if crate::viewer::is_viewer_path(p) => {
            let store = crate::open_store(root)?;
            if store.snapshot_status()?.is_none() {
                return json_err(409, "not indexed".into());
            }
            let (vstatus, body) = crate::viewer::serve_viewer(&store, url);
            Ok((vstatus, "text/html; charset=utf-8".to_string(), body))
        }
        _ => {
            let _ = addr;
            json_err(404, format!("no route for {method} {path}"))
        }
    }
}

// trace:v1 id=impl.crates-scc-cli-src-httpd.json-arr
fn json_arr(v: &serde_json::Value, key: &str) -> Vec<String> {
    v.get(key)
        .and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|s| s.as_str().map(|x| x.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

/// Runtime observation ingest: OTLP/JSON traces (`resourceSpans`) or the
/// simple `[{source, target, count}]` shape. Aggregates into runtime_edges
/// (OBSERVED provenance).
// trace:v1 id=impl.crates-scc-cli-src-httpd.ingest-runtime
pub fn ingest_runtime(store: &Store, body: &str) -> crate::Result<()> {
    if body.contains("resourceSpans") {
        scc_indexer::runtime::ingest_otlp_json(store, body)
            .map_err(|e| crate::CliError::Other(e.to_string()))?;
        return Ok(());
    }
    scc_indexer::runtime::ingest_simple_edges(store, body)
        .map_err(|e| crate::CliError::Other(e.to_string()))?;
    Ok(())
}


// ---------------------------------------------------------------------------
// file watcher
// ---------------------------------------------------------------------------

/// `scc watch`: foreground watcher loop.
// trace:v1 id=impl.crates-scc-cli-src-httpd.watch-loop
pub fn watch_loop(root: &Path) -> crate::Result<()> {
    watch_loop_inner(root, false)
}

/// Refresh files whose content hash no longer matches the snapshot.
/// Hash remains authority; used when the OS watcher cannot start.
// trace:v1 id=impl.scc.cli.hash-sweep work=WORK-phase-7-of-scc-x-ripwire-lessons-1-one-hop-type-narrowing-from-unique satisfies=REQ-implement-phase-7-of-scc-x-ripwire-lessons-1-one-hop-type-narrowing,REQ-implement-fix-pr-review-comments-without-collapsing-scc-type-script-no
pub fn refresh_stale_by_hash(root: &Path) -> crate::Result<Vec<String>> {
    let store = crate::open_store(root)?;
    // Single notion of staleness: modified, deleted, AND added files
    // (scan-diff lives in `stale_paths`, shared with verify/status).
    let mut paths = crate::stale_paths(&store)?;
    drop(store);
    paths.sort();
    paths.dedup();
    if !paths.is_empty() {
        crate::commands::cmd_index_paths(root, &paths, true)?;
    }
    Ok(paths)
}

// trace:v1 id=impl.crates-scc-cli-src-httpd.watch-loop-inner
fn watch_loop_inner(root: &Path, quiet: bool) -> crate::Result<()> {
    let (tx, rx) = mpsc::channel::<notify::Event>();
    let mut watcher = match notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        if let Ok(ev) = res {
            let _ = tx.send(ev);
        }
    }) {
        Ok(w) => w,
        Err(e) => {
            if !quiet {
                eprintln!("watcher unavailable ({e}); falling back to content-hash sweep");
            }
            return hash_sweep_loop(root, quiet);
        }
    };
    if let Err(e) = notify::Watcher::watch(&mut watcher, root, notify::RecursiveMode::Recursive) {
        if !quiet {
            eprintln!("watch {root:?} failed ({e}); falling back to content-hash sweep");
        }
        drop(watcher);
        return hash_sweep_loop(root, quiet);
    }

    if !quiet {
        println!("watching {} (ctrl-c to stop)", root.display());
    }
    let mut pending: std::collections::BTreeSet<String> = Default::default();
    let mut last: std::time::Instant = std::time::Instant::now();
    loop {
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(ev) => {
                for p in ev.paths {
                    if let Some(rel) = crate::relative_of(root, &p) {
                        pending.insert(rel);
                    }
                }
                last = std::time::Instant::now();
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if pending.is_empty() {
                    continue;
                }
                if last.elapsed() < Duration::from_millis(400) {
                    continue; // debounce
                }
                let paths: Vec<String> = std::mem::take(&mut pending).into_iter().collect();
                let res = crate::commands::cmd_index_paths(root, &paths, true);
                match res {
                    Ok(()) => {}
                    Err(e) => eprintln!("reindex error: {e}"),
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    Ok(())
}

// trace:exempt reason=internal-detail
fn hash_sweep_loop(root: &Path, quiet: bool) -> crate::Result<()> {
    if !quiet {
        println!("hash-sweep watching {} (ctrl-c to stop)", root.display());
    }
    loop {
        if let Err(e) = refresh_stale_by_hash(root) {
            eprintln!("hash sweep error: {e}");
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::benchctx::{copy_fixture, locate_fixtures_dir};

    #[test]
    // trace:v1 id=test.scc.cli.request-guard verifies=REQ-SI-503JSBGP exercises=impl.crates-scc-cli-src-httpd.validate-request
    fn request_guard_checks_host_origin_and_content_type() {
        let addr = "127.0.0.1:7777";
        assert!(host_allowed("127.0.0.1:7777", addr));
        assert!(host_allowed("localhost:7777", addr));
        assert!(!host_allowed("localhost", addr));
        assert!(!host_allowed("evil.example", addr));
        assert!(!host_allowed("127.0.0.1:9999", addr));
        assert!(!host_allowed("localhost@evil.example:7777", addr));
        assert!(host_allowed("localhost", "127.0.0.1:80"));
        assert!(host_allowed("localhost:7777", "0.0.0.0:7777"));
        assert!(!host_allowed("192.168.1.10:7777", "0.0.0.0:7777"));
        assert!(!host_allowed("evil.example:7777", "0.0.0.0:7777"));
        assert!(origin_allowed("http://localhost:7777", addr));
        assert!(origin_allowed("http://127.0.0.1:7777", addr));
        assert!(!origin_allowed("http://evil.example", addr));
        assert!(!origin_allowed("http://localhost:9999", addr));
        assert!(!origin_allowed("https://localhost:7777", addr));
        assert!(is_json_content_type("application/json"));
        assert!(is_json_content_type("Application/JSON; charset=utf-8"));
        assert!(!is_json_content_type("text/plain"));
    }

    #[test]
    // trace:v1 id=test.scc.cli.remote-listen-gate verifies=REQ-SI-503JSBGP exercises=impl.crates-scc-cli-src-httpd.require-remote-opt-in
    fn remote_listen_fails_closed_without_opt_in() {
        assert!(require_remote_opt_in("127.0.0.1:7777").is_ok());
        assert!(require_remote_opt_in("localhost:7777").is_ok());
        assert!(require_remote_opt_in("[::1]:7777").is_ok());
        // unauthenticated daemon: non-loopback refuses without opt-in
        assert!(require_remote_opt_in("0.0.0.0:7777").is_err());
        std::env::remove_var("SCC_ALLOW_REMOTE_LISTEN");
        assert!(require_remote_opt_in("192.168.1.10:7777").is_err());
    }

    #[test]
    // trace:v1 id=test.scc.cli.hash-sweep verifies=REQ-implement-phase-7-of-scc-x-ripwire-lessons-1-one-hop-type-narrowing,REQ-implement-fix-pr-review-comments-without-collapsing-scc-type-script-no exercises=impl.scc.cli.hash-sweep
    fn hash_sweep_refreshes_edited_file() {
        let fixtures = locate_fixtures_dir().expect("fixtures");
        let src = fixtures.join("behavior-native");
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("repo");
        copy_fixture(&src, &root);
        crate::commands::cmd_index(&root, true).unwrap();
        let store = crate::open_store(&root).unwrap();
        assert!(crate::stale_paths(&store).unwrap().is_empty());
        drop(store);
        let app = root.join("app.py");
        let mut text = std::fs::read_to_string(&app).unwrap();
        text.push_str("\n# hash-sweep probe\n");
        std::fs::write(&app, text).unwrap();
        let stale = refresh_stale_by_hash(&root).unwrap();
        assert!(
            stale.iter().any(|p| p == "app.py" || p.ends_with("/app.py")),
            "edited file must be in the hash sweep: {stale:?}"
        );
        let store = crate::open_store(&root).unwrap();
        assert!(
            crate::stale_paths(&store).unwrap().is_empty(),
            "after sweep the snapshot must match disk"
        );
    }

    #[test]
    // trace:v1 id=test.scc.cli.hash-sweep-new-file verifies=REQ-implement-phase-7-of-scc-x-ripwire-lessons-1-one-hop-type-narrowing,REQ-implement-fix-pr-review-comments-without-collapsing-scc-type-script-no exercises=impl.scc.cli.hash-sweep
    fn hash_sweep_indexes_newly_created_file() {
        let fixtures = locate_fixtures_dir().expect("fixtures");
        let src = fixtures.join("behavior-native");
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("repo");
        copy_fixture(&src, &root);
        crate::commands::cmd_index(&root, true).unwrap();
        std::fs::write(root.join("fresh.py"), "def fresh():\n    return 1\n").unwrap();
        let stale = refresh_stale_by_hash(&root).unwrap();
        assert!(
            stale.iter().any(|p| p == "fresh.py" || p.ends_with("/fresh.py")),
            "new file must be in the hash sweep: {stale:?}"
        );
        let store = crate::open_store(&root).unwrap();
        let files: Vec<_> = store
            .all_files()
            .unwrap()
            .into_iter()
            .map(|(p, _, _, _, _)| p)
            .collect();
        assert!(
            files.iter().any(|p| p == "fresh.py" || p.ends_with("/fresh.py")),
            "new file must be indexed: {files:?}"
        );
    }
    #[test]
    // trace:v1 id=test.scc.cli.component-route-decodes-id verifies=REQ-SCC-API exercises=impl.crates-scc-cli-src-httpd.decode-component-id
    fn component_route_decodes_percent_encoded_id() {
        let fixtures = locate_fixtures_dir().expect("fixtures");
        let src = fixtures.join("behavior-native");
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("repo");
        copy_fixture(&src, &root);
        crate::commands::cmd_index(&root, true).unwrap();
        let store = crate::open_store(&root).unwrap();
        let comps = store.components().unwrap();
        assert!(!comps.is_empty(), "fixture must yield at least one component");
        // Component ids always contain `/` and `:` (e.g.
        // `repo://repo/component/web~a1b2c3`), so encoding them the way a
        // standard HTTP client encodes a path segment exercises the bug
        // regardless of fixture component names.
        let id = comps[0].id.clone();
        drop(store);
        let encoded: String = id
            .bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                    (b as char).to_string()
                } else {
                    format!("%{b:02X}")
                }
            })
            .collect();
        assert_ne!(encoded, id, "encoded id must differ from the raw id");
        let (plain_status, _, plain) =
            route(&root, "GET", &format!("/v1/components/{id}"), "", "127.0.0.1:7777").unwrap();
        let (enc_status, _, enc) =
            route(&root, "GET", &format!("/v1/components/{encoded}"), "", "127.0.0.1:7777").unwrap();
        assert_eq!(plain_status, 200);
        assert_eq!(enc_status, 200);
        assert_eq!(enc, plain, "encoded and unencoded ids must resolve identically");
        assert!(
            !enc.contains("COMPONENT NOT FOUND"),
            "encoded id must resolve the component: {enc}"
        );
    }

    #[test]
    // trace:exempt reason=unit-test
    fn post_operation_routes_custom_plugin_and_import_plugin() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("main.py"), "def hi():\n    return 1\n").unwrap();
        crate::commands::cmd_index(&root, true).unwrap();
        let plugdir = root.join(".scc").join("plugins").join("acme.echo");
        std::fs::create_dir_all(&plugdir).unwrap();
        std::fs::write(
            plugdir.join("scc-plugin.toml"),
            "[plugin]\nid = \"acme.echo\"\nname = \"E\"\nversion = \"1.0.0\"\napi = \"1\"\noperations = [\"acme.echo\", \"evidence.import\"]\n\n[runtime]\ncommand = [\"python3\", \"plugin.py\"]\n\n[extensions]\n\"evidence-provider:acme.echo\" = {priority=1}\n\n[permissions]\nrepo_read = true\nevidence_contribute = true\n",
        )
        .unwrap();
        std::fs::write(
            plugdir.join("plugin.py"),
            "import json, sys\nreq = json.load(sys.stdin)\nop = req.get('operation', '')\nout = {'echo': req['input'].get('text', '')} if op == 'acme.echo' else {'batch': {'entities': [], 'relationships': [], 'evidence': []}}\nprint(json.dumps({'output': out}))\n",
        )
        .unwrap();
        std::fs::write(
            root.join(".scc").join("config.yaml"),
            "schema: 1\nplugins:\n  enabled:\n    - acme.echo\n",
        )
        .unwrap();
        let (status, _, body) = route(
            &root,
            "POST",
            "/v1/operations/acme.echo",
            "{\"text\": \"hello\"}",
            "127.0.0.1:7777",
        )
        .unwrap();
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("\"hello\""), "{body}");
        let (status, _, body) = route(
            &root,
            "POST",
            "/v1/operations/import.acme.echo",
            "{\"file\": \"main.py\"}",
            "127.0.0.1:7777",
        )
        .unwrap();
        assert_eq!(status, 200, "{body}");
        let (status, _, _) = route(
            &root,
            "POST",
            "/v1/operations/nope.unknown",
            "{}",
            "127.0.0.1:7777",
        )
        .unwrap();
        assert_eq!(status, 404);
    }
}
