//! Pluggable constrained compression (docs/CONTEXT_COMPILER.md §7, SCC-072)
//! and cross-harness capsule export (docs/G7).

use std::io::Read;
use std::io::Write;
use std::path::Path;

#[cfg(unix)]
extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

/// `scc context compress <goal> [--cmd <cmd>] [--budget N] [--json]`
///
/// The pack builder already applies the structural compression ladder
/// (dedup, component collapse, evidence compression, priority-preserving
/// truncation). `--cmd` additionally pipes the markdown through an external
/// summarizer; its output is treated as UNTRUSTED inference and labeled.
// trace:v1 id=impl.crates-scc-cli-src-compress.cmd-context-compress-json
pub fn cmd_context_compress_json(
    root: &Path,
    goal: &str,
    cmd: Option<String>,
    budget: Option<usize>,
) -> crate::Result<String> {
    cmd_context_compress_json_claims(root, goal, cmd, budget, false)
}

/// Constrained generation seam (SCC-072, docs §71): with `claims=true` the
/// external summarizer receives structured pack JSON (goal, content,
/// entity_ids, evidence_summary) and MUST emit typed claims referencing
/// known evidence; claims without valid evidence references are rejected —
/// the LLM may label evidence, it may not invent it.
// trace:v1 id=impl.crates-scc-cli-src-compress.cmd-context-compress-json-claims
pub fn cmd_context_compress_json_claims(
    root: &Path,
    goal: &str,
    cmd: Option<String>,
    budget: Option<usize>,
    claims: bool,
) -> crate::Result<String> {
    // delta is dynamic surface text, not compressible pack content). The
    // pure builder is used — NOT `build_task_context` — so compression
    // never builds a Surface delta or records its ids into the
    // ContextLedger (a pack-only caller discarding the delta must not mark
    // APIs the agent never saw as already visible).
    let mut pack: scc_context::ContextPack =
        crate::commands::build_enriched_task_pack(root, goal, &[], &[], budget, false)?;
    if let Some(command) = cmd {
        if claims {
            return compress_with_claims(&command, &mut pack);
        }
        let input = pack.content.clone();
        let out = run_external(&command, &input)?;
        let max = input.len().saturating_mul(2).max(4096);
        if out.len() > max {
            return Err(crate::CliError::Other(format!(
                "external summarizer produced {} bytes (limit {max})",
                out.len()
            )));
        }
        let cmd_hint: String = command.chars().take(80).collect();
        pack.content = format!(
            "<!-- compressed by external summarizer: {cmd_hint} — treat as INFERRED, not verified facts -->\n\n{out}"
        );
        pack.kind = "task-compressed".into();
        pack.compression_policy = Some(serde_json::json!({
            "external": cmd_hint,
            "note": "output is untrusted inference; repository facts remain authoritative"
        }));
    }

    Ok(serde_json::to_string_pretty(&pack)?)
}

// trace:v1 id=impl.crates-scc-cli-src-compress.compress-with-claims
fn compress_with_claims(command: &str, pack: &mut scc_context::ContextPack) -> crate::Result<String> {
    let input = serde_json::json!({
        "goal": pack.content.split('\n').next().unwrap_or("").to_string(),
        "content": pack.content,
        "entity_ids": pack.entity_ids,
        "evidence_summary": pack.evidence_summary,
    });
    let input_str = input.to_string();
    let out = run_external(command, &input_str)?;
    let max = input_str.len().saturating_mul(2).max(4096);
    if out.len() > max {
        return Err(crate::CliError::Other(format!(
            "external summarizer produced {} bytes (limit {max})",
            out.len()
        )));
    }
    let parsed: serde_json::Value = serde_json::from_str(&out)
        .map_err(|e| crate::CliError::Other(format!("summarizer output is not JSON: {e}")))?;
    let claims_arr = parsed
        .get("claims")
        .or_else(|| parsed.as_array().map(|_| &parsed))
        .and_then(|v| v.as_array())
        .ok_or_else(|| crate::CliError::Other("summarizer must emit {\"claims\": [...]} or an array".into()))?;

    let known: std::collections::BTreeSet<String> = pack
        .entity_ids
        .iter()
        .cloned()
        .chain(pack.evidence_summary.keys().cloned())
        .collect();
    let mut rendered = String::new();
    let mut rejected: Vec<String> = Vec::new();
    for (i, c) in claims_arr.iter().enumerate() {
        let claim = c.get("claim").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let ev: Vec<String> = c
            .get("evidence")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        if claim.is_empty() {
            rejected.push(format!("claim #{i}: empty claim text"));
            continue;
        }
        let bad: Vec<&String> = ev.iter().filter(|e| !known.contains(*e)).collect();
        if !bad.is_empty() {
            rejected.push(format!("claim #{i} ({claim:?}): unknown evidence {bad:?}"));
            continue;
        }
        let ev_disp = if ev.is_empty() {
            "none (unverified)".to_string()
        } else {
            ev.join(", ")
        };
        rendered.push_str(&format!("- {claim} [evidence: {ev_disp}]\n"));
    }
    if !rejected.is_empty() {
        return Err(crate::CliError::Other(format!(
            "{} claim(s) rejected — the summarizer may label evidence but not invent it:\n{}",
            rejected.len(),
            rejected.join("\n")
        )));
    }
    pack.content = format!(
        "<!-- claims compressed by external summarizer: {} — INFERRED, not verified facts -->\n\n{}\n## EXTERNAL CLAIMS (INFERRED)\n{}",
        command.chars().take(80).collect::<String>(),
        pack.content,
        rendered
    );
    pack.kind = "task-claims".into();
    Ok(serde_json::to_string_pretty(pack)?)
}

// trace:v1 id=impl.crates-scc-cli-src-compress.cmd-context-compress
pub fn cmd_context_compress(
    root: &Path,
    goal: &str,
    cmd: Option<String>,
    budget: Option<usize>,
    json: bool,
) -> crate::Result<()> {
    let out = cmd_context_compress_json(root, goal, cmd, budget)?;
    if json {
        println!("{out}");
    } else {
        let pack: scc_context::ContextPack = serde_json::from_str(&out)?;
        print!("{}", pack.content);
    }
    Ok(())
}

// trace:exempt reason=internal-detail
const EXTERNAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);
// trace:exempt reason=internal-detail
const MAX_EXTERNAL_STDOUT_BYTES: usize = 16 * 1024 * 1024;
// trace:exempt reason=internal-detail
const MAX_EXTERNAL_STDERR_BYTES: usize = 64 * 1024;

// trace:exempt reason=internal-detail
fn drain_external<R: Read>(
    mut reader: R,
    limit: usize,
    exceeded: Option<&std::sync::atomic::AtomicBool>,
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
                        flag.store(true, std::sync::atomic::Ordering::Relaxed);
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

// trace:v1 id=impl.crates-scc-cli-src-compress.run-external
fn run_external(command: &str, input: &str) -> crate::Result<String> {
    run_external_with_timeout(command, input, EXTERNAL_TIMEOUT)
}

// trace:exempt reason=internal-detail
fn run_external_with_timeout(
    command: &str,
    input: &str,
    timeout: std::time::Duration,
) -> crate::Result<String> {
    let mut cmd = std::process::Command::new("sh");
    cmd.arg("-c")
        .arg(command)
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
        .map_err(|e| crate::CliError::Other(format!("cannot spawn summarizer: {e}")))?;
    let pgid = child.id();
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let exceeded = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let exceeded_writer = std::sync::Arc::clone(&exceeded);
    let body = input.to_string();

    let writer = std::thread::spawn(move || {
        if let Some(mut stdin) = stdin {
            let _ = stdin.write_all(body.as_bytes());
        }
    });
    let stdout_reader = std::thread::spawn(move || {
        stdout
            .map(|r| drain_external(r, MAX_EXTERNAL_STDOUT_BYTES, Some(&exceeded_writer)))
            .unwrap_or_default()
    });
    let stderr_reader = std::thread::spawn(move || {
        stderr
            .map(|r| drain_external(r, MAX_EXTERNAL_STDERR_BYTES, None))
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
                    terminate_tree(&mut child, pgid);
                    failure = Some(crate::CliError::Other(format!("summarizer wait: {e}")));
                    break;
                }
            }
        }
        if exited.is_some() && stdout_reader.is_finished() && stderr_reader.is_finished() && writer.is_finished() {
            break;
        }
        if exceeded.load(std::sync::atomic::Ordering::Relaxed) {
            terminate_tree(&mut child, pgid);
            failure = Some(crate::CliError::Other(format!(
                "summarizer produced more than {MAX_EXTERNAL_STDOUT_BYTES} bytes"
            )));
            break;
        }
        if start.elapsed() >= timeout {
            terminate_tree(&mut child, pgid);
            failure = Some(crate::CliError::Other("summarizer timed out".into()));
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    if let Some(err) = failure {
        return Err(err);
    }
    let status = exited.expect("summarizer exit status recorded before loop break");
    let out = stdout_reader.join().unwrap_or_default();
    let err = stderr_reader.join().unwrap_or_default();
    let _ = writer.join();
    if exceeded.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(crate::CliError::Other(format!(
            "summarizer produced more than {MAX_EXTERNAL_STDOUT_BYTES} bytes"
        )));
    }
    if !status.success() {
        let err = String::from_utf8_lossy(&err);
        let err = err.trim();
        return Err(crate::CliError::Other(if err.is_empty() {
            format!("summarizer exited with {status}")
        } else {
            format!("summarizer exited with {status}: {err}")
        }));
    }
    String::from_utf8(out).map_err(|e| {
        crate::CliError::Other(format!("summarizer output is not valid UTF-8: {e}"))
    })
}

/// `scc export capsule.md` — portable startup capsule for any harness
/// (Claude Code, Codex, Hermes, OpenCode...).
///
/// A durable committed file cannot BE the live 20k-token startup artifact,
/// so the capsule is a deliberately defined derivative: the compact
/// overview PLUS the bounded repository skeleton. Every SCC-supported
/// agent therefore receives the physical layout before its first
/// reasoning turn; the skeleton also tells it to run `scc context
/// startup` for the fused live architecture.
// trace:v1 id=impl.crates-scc-cli-src-compress.capsule-markdown
pub fn capsule_markdown(root: &Path) -> crate::Result<String> {
    let store = crate::open_store(root)?;
    let config = crate::load_config(root)?;
    let stale = crate::stale_paths(&store)?;
    let comp = crate::compiler(&store, &config, stale)?;
    let overview = comp.ctx().system_overview();
    let revision = overview.repository_revision.clone();
    let repo = store.repository();
    let paths: Vec<String> = store
        .all_files()
        .unwrap_or_default()
        .into_iter()
        .map(|(p, _, _, _, _)| p)
        .collect();
    let skeleton = scc_context::skeleton::build_skeleton(
        &paths,
        scc_context::skeleton::skeleton_budget(config.context.startup_tokens),
    );
    Ok(format!(
        "<!-- SCC-CAPSULE v1 repo={} revision={} generated={} -->\n# SYSTEM CAPSULE\n\n{}\n## REPOSITORY SKELETON\n\n{}\n\n(Physical layout above; run `scc context startup` for the fused live architecture.)\n",
        repo.id,
        revision,
        scc_core::now_rfc3339(),
        overview.content,
        skeleton.text
    ))
}

// Shared SessionStart update checker (same file the Claude installer bakes
// in): cache-only startup path, detached background refresh, systemMessage
// JSON solely when an update is due.
// trace:exempt reason=internal-detail
const CHECK_UPDATE_SH: &str = include_str!("../embed/plugins/claude/hooks/scc/check-update.sh");
// trace:exempt reason=internal-detail
const OPENCODE_UPDATE_TS: &str = include_str!("../embed/plugins/opencode/scc-update.ts");

/// `scc setup codex` — write AGENTS.md with the capsule + usage rules
/// (docs/API_AND_INTEGRATIONS.md §5 for the Codex harness).
// trace:v1 id=impl.crates-scc-cli-src-compress.cmd-setup-codex
pub fn cmd_setup_codex(root: &Path) -> crate::Result<()> {
    let capsule = capsule_markdown(root)?;
    let path = root.join("AGENTS.md");
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let section = format!(
        "<!-- SCC-SECTION -->\n{capsule}\n## SCC usage rules\n\
         - The repository is indexed by SCC. For a task, run: `scc context task \"<goal>\"` and work within it.\n\
         - For the fused startup architecture (Atlas + Surface + coverage) at session start, run `scc context startup` — `scc atlas` is only its Level-0 Atlas component.\n\
         - `scc verify` reports freshness and drift — do not trust stale facts; re-index with `scc index` first.\n\
         - Authority ordering: source/runtime > SCC System IR > checkpoint > Hindsight > model assumption.\n\
         - Drift and invariants: `scc drift`, `scc ci check`, and `scc impact <files>` before cross-layer edits.\n\
         <!-- /SCC-SECTION -->\n"
    );
    // Marker-aware replacement: keep user text BEFORE the opening marker
    // AND everything AFTER the closing marker (the previous rewrite
    // dropped later user edits).
    let out = crate::agents_md::replace_scc_section(&existing, &section);
    std::fs::write(&path, out)?;
    println!("wrote {}", path.display());
    println!("AGENTS.md now carries the system capsule; normal Codex sessions start with system understanding.");

    install_codex_update_check(root)?;
    Ok(())
}

// Update reminder: Codex hooks live in user scope (~/.codex/hooks.json),
// which setup must never edit — install the checker into the repo and
// print the exact entry for the user to add under "SessionStart".
// trace:v1 id=impl.crates-scc-cli-src-compress.cmd-setup-codex-update-check work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
fn install_codex_update_check(root: &Path) -> crate::Result<()> {
    let hook_path = root.join(".codex").join("scc-check-update.sh");
    std::fs::create_dir_all(hook_path.parent().unwrap())?;
    std::fs::write(&hook_path, crate::plugin_omp::strip_authoring_markers(CHECK_UPDATE_SH))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook_path, std::fs::Permissions::from_mode(0o755))?;
    }
    println!("wrote {}", hook_path.display());
    println!();
    println!("To enable the SCC update reminder, add this entry to the");
    println!("\"SessionStart\" array in ~/.codex/hooks.json:");
    println!("  {{\"matcher\": \"\", \"hooks\": [{{\"type\": \"command\",");
    println!("   \"command\": \"{}\", \"timeout\": 10}}]}}", hook_path.display());
    Ok(())
}

/// `scc setup opencode` (M10): AGENTS.md already carries the capsule
/// (Codex/OpenCode/Hermes all read AGENTS.md); additionally write
/// .opencode/opencode.json wiring the SCC MCP server so OpenCode sessions
/// get the six semantic tools.
// trace:v1 id=impl.crates-scc-cli-src-compress.cmd-setup-opencode
pub fn cmd_setup_opencode(root: &Path) -> crate::Result<()> {
    if !root.join("AGENTS.md").exists() {
        cmd_setup_codex(root)?;
    }
    let dir = root.join(".opencode");
    std::fs::create_dir_all(&dir)?;
    let config = dir.join("opencode.json");
    let existing = if config.exists() {
        let text = std::fs::read_to_string(&config)?;
        crate::parse_jsonc(&text)
            .map_err(|e| crate::CliError::Other(format!("cannot parse {}: {e}", config.display())))?
    } else {
        serde_json::json!({})
    };
    if !existing.is_object() {
        return Err(crate::CliError::Other(format!(
            "{} must contain a JSON object",
            config.display()
        )));
    }
    let mut v = existing;
    let mut mcp: serde_json::Map<String, serde_json::Value> = match v.get("mcp") {
        Some(serde_json::Value::Object(m)) => m.clone(),
        Some(serde_json::Value::Null) | None => serde_json::Map::new(),
        Some(_) => {
            return Err(crate::CliError::Other(format!(
                "{}: \"mcp\" must be an object",
                config.display()
            )))
        }
    };
    let command = vec![crate::plugin_omp::scc_bin(), "mcp".to_string()];
    mcp.insert(
        "scc".to_string(),
        serde_json::json!({"type": "local", "command": command}),
    );
    v["mcp"] = serde_json::Value::Object(mcp);
    std::fs::write(&config, serde_json::to_string_pretty(&v)?)?;
    println!("wrote {}", config.display());
    install_opencode_update_plugin(root)?;
    println!("OpenCode sessions will auto-connect the SCC MCP server (six semantic tools).");
    println!("Hermes and other harnesses read AGENTS.md (system capsule) — no per-harness config needed.");
    Ok(())
}

// Update reminder project plugin: `session.created` shows a TUI toast when
// a newer release is due (cache-only path, detached refresh). Installed
// into the repo so no user-scope change is needed.
// trace:v1 id=impl.crates-scc-cli-src-compress.cmd-setup-opencode-update-plugin work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
fn install_opencode_update_plugin(root: &Path) -> crate::Result<()> {
    let path = root.join(".opencode").join("plugins").join("scc-update.ts");
    std::fs::create_dir_all(path.parent().unwrap())?;
    std::fs::write(&path, crate::plugin_omp::strip_authoring_markers(OPENCODE_UPDATE_TS))?;
    println!("wrote {}", path.display());
    println!("OpenCode shows an update toast on session start when a newer SCC release exists.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    // trace:exempt reason=unit-test
    fn opencode_setup_installs_update_plugin() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(root.join(".opencode")).unwrap();
        std::fs::write(
            root.join(".opencode/opencode.json"),
            "{\n  // keep my settings\n  \"theme\": \"dark\",\n  \"mcp\": {\"existing\": {\"type\": \"local\", \"command\": [\"foo\"]}},\n}\n",
        )
        .unwrap();
        cmd_setup_opencode(&root).unwrap();
        let config: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(root.join(".opencode/opencode.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(config["theme"], "dark", "JSONC settings must survive: {config}");
        assert_eq!(config["mcp"]["existing"]["command"][0], "foo");
        assert_eq!(config["mcp"]["scc"]["type"], "local");
        let command = config["mcp"]["scc"]["command"].as_array().unwrap();
        assert_eq!(command.last().and_then(|v| v.as_str()), Some("mcp"));
        assert!(config["mcp"]["scc"].get("args").is_none(), "OpenCode uses array command, not args: {config}");
        let path = root.join(".opencode").join("plugins").join("scc-update.ts");
        assert!(path.exists(), "opencode update plugin installed");
        let body = std::fs::read_to_string(&path).unwrap();
        assert!(body.contains("session.created"), "plugin hooks session creation");
        assert!(body.contains("showToast"), "plugin notifies via TUI toast");
        assert!(body.contains("start_new_session") || body.contains("refreshInBackground"),
            "plugin refreshes cache off the startup path");
        assert!(body.contains("process.env.SCC_BIN"), "plugin honors SCC_BIN");
    }

    #[test]
// trace:exempt reason=unit-test
    #[cfg(unix)]
    fn external_summarizer_inherited_pipe_times_out_without_hanging() {
        let start = std::time::Instant::now();
        let err = run_external_with_timeout(
            "sleep 5 & echo ok",
            "",
            std::time::Duration::from_millis(400),
        )
        .expect_err("descendant holding stdout must time out");
        assert!(start.elapsed() < std::time::Duration::from_secs(3), "{err}");
        assert!(err.to_string().contains("timed out"), "{err}");
    }

    #[test]
// trace:exempt reason=unit-test
    fn external_summarizer_handles_large_input_without_deadlock() {
        let input = "x".repeat(200_000);
        let out = run_external("cat", &input).unwrap();
        assert_eq!(out.len(), 200_000);
    }

    #[test]
// trace:v1 id=impl.crates-scc-cli-src-compress.external-summarizer-runs-and-is-labeled
    fn external_summarizer_runs_and_is_labeled() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.py"), "def helper():\n    pass\n").unwrap();
        crate::commands::cmd_index(&root, true).unwrap();
        let out = cmd_context_compress_json(&root, "helper", Some("tr -d '#'".into()), None).unwrap();
        assert!(out.contains("compressed by external summarizer"), "{out}");
        assert!(out.contains("INFERRED"), "{out}");
        assert!(out.contains("TASK"), "{out}");
    }

    #[test]
// trace:v1 id=impl.crates-scc-cli-src-compress.claims-mode-rejects-invented-evidence
    fn claims_mode_rejects_invented_evidence() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.py"), "def helper():\n    return 1\n").unwrap();
        crate::commands::cmd_index(&root, true).unwrap();
        let fake = "python3 -c 'import json,sys; print(json.dumps({\"claims\":[{\"claim\":\"x\",\"evidence\":[\"evidence:nope\"]}]}))'";
        let err = cmd_context_compress_json_claims(&root, "helper", Some(fake.into()), None, true)
            .expect_err("invented evidence must be rejected");
        assert!(err.to_string().contains("rejected"), "{err}");
        assert!(err.to_string().contains("evidence:nope"), "{err}");
    }

    #[test]
// trace:v1 id=impl.crates-scc-cli-src-compress.capsule-export-has-header
    fn capsule_export_has_header() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.py"), "def helper():\n    pass\n").unwrap();
        crate::commands::cmd_index(&root, true).unwrap();
        let md = capsule_markdown(&root).unwrap();
        assert!(md.starts_with("<!-- SCC-CAPSULE v1"), "{md}");
        assert!(md.contains("# SYSTEM CAPSULE"), "{md}");
        assert!(md.contains("IDENTITY"), "{md}");
    }

    #[test]
// trace:v1 id=impl.crates-scc-cli-src-compress.codex-setup-idempotent-with-user-content
    fn codex_setup_idempotent_with_user_content() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.py"), "def helper():\n    pass\n").unwrap();
        crate::commands::cmd_index(&root, true).unwrap();
        std::fs::write(root.join("AGENTS.md"), "# user content\nkeep me\n").unwrap();
        cmd_setup_codex(&root).unwrap();
        cmd_setup_codex(&root).unwrap();
        // Update reminder checker installs alongside the capsule.
        let hook = root.join(".codex").join("scc-check-update.sh");
        assert!(hook.exists(), "codex checker script installed");
        let body = std::fs::read_to_string(&hook).unwrap();
        assert!(body.contains("systemMessage"), "checker emits systemMessage JSON");
        assert!(body.contains("start_new_session"), "checker refresh detaches");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&hook).unwrap().permissions().mode() & 0o111,
                0o111,
                "checker script executable"
            );
        }
        let text = std::fs::read_to_string(root.join("AGENTS.md")).unwrap();
        assert!(text.contains("keep me"), "user content preserved");
        assert!(text.contains("SCC-SECTION"), "{text}");
        assert_eq!(text.matches("SCC-SECTION").count(), 2, "one SCC section only");
        // the generated AGENTS.md must point at `scc context startup` as
        // the fused startup architecture source and carry the authority
        // ordering line
        assert!(text.contains("scc context startup"), "fused startup reference: {text}");
        assert!(
            text.contains("source/runtime > SCC System IR > checkpoint > Hindsight > model assumption"),
            "authority ordering: {text}"
        );
    }

    #[test]
    // trace:v1 id=test.scc-cli-compress.codex-preserves-after-marker work=WORK-SCC-001 verifies=REQ-SCC-API,REQ-implement-p0-omp-integration-correctness-and-writable-benchmark-scient
    fn codex_setup_preserves_text_after_closing_marker() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.py"), "def helper():\n    pass\n").unwrap();
        crate::commands::cmd_index(&root, true).unwrap();
        std::fs::write(
            root.join("AGENTS.md"),
            "# user before\n<!-- SCC-SECTION -->\nold\n<!-- /SCC-SECTION -->\n# user after — keep me too\n",
        )
        .unwrap();
        cmd_setup_codex(&root).unwrap();
        let text = std::fs::read_to_string(root.join("AGENTS.md")).unwrap();
        assert!(text.contains("user before"), "{text}");
        assert!(
            text.contains("user after — keep me too"),
            "text after the closing marker must survive: {text}"
        );
        assert!(!text.contains("\nold\n"), "{text}");
    }
}
