//! Config-reference detection (SCC-147): syntactic, line-based scan for
//! configuration-key reads (`os.environ[...]`, `os.environ.get(...)`,
//! `os.getenv(...)`, bare `getenv(...)`, `process.env.X`, `process.env["X"]`)
//! that links calling code to `configuration` entities through
//! `configured_by` edges.
//!
//! Design notes:
//! - No tree-sitter, no execution, no import tracking: purely lexical and
//!   deterministic — same content always produces the same hits and the same
//!   content-derived ids. Tokens are matched only in executable code
//!   (comments and string literals are skipped), and only standalone calls.
//! - Only single- and double-quoted string literals are read. Values are
//!   never stored — only the key, so secrets referenced through env reads
//!   never leak into the store.
//! - Ids reuse the blake3 schemes from `crate::write` (rel_id / evidence_id),
//!   which keeps re-indexing idempotent: the same hit maps to the same rel.

use crate::write::{evidence_id, rel_id};
use scc_core::kinds;
use scc_core::{entity_id, symbol_id, Evidence, EvidenceType, Provenance, Relationship};
use scc_store::Store;

/// One detected configuration-key read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigRefHit {
    /// Repo-relative path of the referencing file. Filled by the caller:
    /// [`scan_config_refs`] cannot know the path and leaves it empty.
    pub caller_file: String,
    /// Name of the enclosing function/class when determinable from the
    /// content (nearest preceding `def`/`class`/`function` boundary);
    /// methods get the bare name.
    pub caller_symbol: Option<String>,
    /// The configuration key that was read.
    pub key: String,
    /// 1-based line number of the read.
    pub line: u32,
}

/// Semantic version of the lexical scanner. Stored in store meta
/// (`configrefs_version`); bumping it forces the indexer to reprocess
/// unchanged files so semantic changes purge stale entities and FTS rows.
pub const SCANNER_VERSION: &str = "2";

/// Scan `content` for configuration-key reads in the given `language`
/// (`python`, `typescript`, or `javascript`; anything else yields nothing).
/// Pure and deterministic: identical input produces identical output.
// trace:v1 id=impl.scc.index.configrefs.scan-config-refs work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
pub fn scan_config_refs(content: &str, language: &str) -> Vec<ConfigRefHit> {
    let mut hits: Vec<ConfigRefHit> = Vec::new();
    match language {
        "python" => scan_env_refs(content, language, python_keys, &mut hits),
        "typescript" | "javascript" => scan_env_refs(content, language, ts_keys, &mut hits),
        _ => {}
    }
    hits.sort_by(|a, b| a.line.cmp(&b.line).then_with(|| a.key.cmp(&b.key)));
    hits.dedup();
    hits
}

/// Apply `hits` for one file into the store: ensure each referenced
/// configuration entity exists (name-only; never values), then create or
/// refresh a `configured_by` relationship from the configuration entity to
/// the calling symbol (or the file when no symbol is known), backed by a
/// `config` evidence row. Idempotent: the same hit always maps to the same
/// relationship and evidence ids. Returns the number of hits applied.
// trace:v1 id=impl.crates-scc-indexer-src-configrefs.apply-config-refs work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
pub fn apply_config_refs(
    store: &Store,
    file: &str,
    language: &str,
    content: &str,
    hits: Vec<ConfigRefHit>,
) -> Result<usize, String> {
    let repo = &store.repo_id;
    let file_id = entity_id(repo, kinds::FILE, file);

    // Configuration entities seen so far, so a key is only inserted once.
    let mut known_configs: std::collections::HashSet<String> = store
        .entities_by_kind(kinds::CONFIGURATION)
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|e| e.id)
        .collect();

    let mut hits = hits;
    hits.sort_by(|a, b| a.line.cmp(&b.line).then_with(|| a.key.cmp(&b.key)));

    let revision = store.meta_get("revision").ok().flatten();

    // Recorded symbol names for this file (symbols are written before
    // config refs run). Used to keep edge subjects attached to real
    // entities: the lexical scan below returns bare method names
    // (`__init__`) while the extractor records `Class.__init__`.
    let recorded: std::collections::HashSet<String> = store
        .symbols_in_file(file)
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|r| r.1)
        .collect();

    let mut applied = 0usize;
    for hit in hits {
        let key = hit.key.trim().to_string();
        if key.is_empty() {
            continue;
        }
        let config_id = entity_id(repo, kinds::CONFIGURATION, &key);
        if !known_configs.contains(&config_id) {
            let e = scc_core::Entity::new(config_id.clone(), kinds::CONFIGURATION, key.clone());
            store
                .insert_entity(&e, &[file.to_string()])
                .map_err(|e| e.to_string())?;
            known_configs.insert(config_id.clone());
        }

        // Subject: the enclosing symbol when the hit names a recorded
        // one (either filled by the caller or recovered from the content),
        // else the file. A bare method name resolves to its qualified form
        // when unambiguous; anything unrecorded falls back to the file
        // rather than emitting an edge to a non-entity (dangling subject).
        let caller = hit
            .caller_symbol
            .clone()
            .or_else(|| enclosing_symbol(content, language, hit.line));
        let subject = match &caller {
            Some(c) if recorded.contains(c) => symbol_id(repo, file, c),
            Some(c) => {
                let suffix = format!(".{c}");
                let mut hits = recorded.iter().filter(|n| n.ends_with(suffix.as_str()));
                match (hits.next(), hits.next()) {
                    (Some(full), None) => symbol_id(repo, file, full),
                    _ => file_id.clone(),
                }
            }
            None => file_id.clone(),
        };

        let mut ev = Evidence::source(evidence_id(file, "config", &key, hit.line), file);
        ev.r#type = EvidenceType::Config;
        ev.symbol = Some(key.clone());
        ev.start_line = Some(hit.line);
        ev.extractor = Some("scc-configrefs".to_string());
        if let Some(rev) = &revision {
            ev.revision = Some(rev.clone());
        }
        store.insert_evidence(&ev).map_err(|e| e.to_string())?;

        let canonical_id = rel_id(&["configured_by", &config_id, &subject]);
        let legacy_id = rel_id(&["configured_by", &subject, &config_id]);
        if legacy_id != canonical_id {
            store
                .delete_relationship(&legacy_id)
                .map_err(|e| e.to_string())?;
        }
        let rel = Relationship::new(
            canonical_id,
            config_id,
            scc_core::predicates::CONFIGURED_BY,
            subject,
            Provenance::Extracted,
        )
        .with_evidence(vec![ev.id.clone()]);
        store
            .insert_relationship(&rel, file)
            .map_err(|e| e.to_string())?;
        applied += 1;
    }
    Ok(applied)
}

/// Source path preserved across the legacy-edge rewrite: prefer the config
/// evidence path, then the caller symbol/file entity, then its sources.
// trace:exempt reason=internal-detail
fn relationship_source_path(
    store: &Store,
    rel: &Relationship,
    caller_id: &str,
) -> Result<String, String> {
    for ev_id in &rel.evidence {
        if let Ok(Some(ev)) = store.get_evidence(ev_id) {
            if let Some(path) = ev.path {
                if !path.is_empty() {
                    return Ok(path);
                }
            }
        }
    }
    if let Ok(Some(e)) = store.get_entity(caller_id) {
        if e.kind == kinds::FILE {
            return Ok(e.name);
        }
        if let Some(path) = e.attributes.get("file").and_then(|v| v.as_str()) {
            return Ok(path.to_string());
        }
    }
    if let Ok(sources) = store.entity_sources(caller_id) {
        if let Some(path) = sources.into_iter().find(|p| !p.is_empty()) {
            return Ok(path);
        }
    }
    Ok(String::new())
}

/// Migrate pre-fix `caller -> configuration` `configured_by` rows into the
/// canonical `configuration -> caller` orientation with the canonical
/// content-derived id, preserving evidence/provenance/confidence/source.
/// Covers unchanged files skipped by incremental writers; idempotent.
// trace:v1 id=impl.crates-scc-indexer-src-configrefs.migrate-legacy-edges work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
pub fn migrate_legacy_configured_by(store: &Store) -> Result<usize, String> {
    let mut migrated = 0usize;
    let relationships = store.all_relationships().map_err(|e| e.to_string())?;
    for rel in relationships {
        if rel.predicate != scc_core::predicates::CONFIGURED_BY {
            continue;
        }
        let Some(object) = store
            .get_entity(&rel.object)
            .map_err(|e| e.to_string())?
        else {
            continue;
        };
        if object.kind != kinds::CONFIGURATION {
            continue;
        }
        let Some(subject_entity) = store
            .get_entity(&rel.subject)
            .map_err(|e| e.to_string())?
        else {
            // Caller entity vanished (deleted/purged file): drop stale row.
            store
                .delete_relationship(&rel.id)
                .map_err(|e| e.to_string())?;
            migrated += 1;
            continue;
        };
        if subject_entity.kind == kinds::CONFIGURATION {
            continue;
        }
        let config_id = rel.object.clone();
        let caller_id = rel.subject.clone();
        let source_path = relationship_source_path(store, &rel, &caller_id)?;
        let canonical_id = rel_id(&["configured_by", &config_id, &caller_id]);
        let mut canonical = Relationship::new(
            canonical_id.clone(),
            config_id,
            scc_core::predicates::CONFIGURED_BY,
            caller_id,
            rel.provenance,
        )
        .with_confidence(rel.confidence)
        .with_evidence(rel.evidence.clone());
        canonical.verified_at = rel.verified_at.clone();
        store
            .insert_relationship(&canonical, &source_path)
            .map_err(|e| e.to_string())?;
        if rel.id != canonical_id {
            store
                .delete_relationship(&rel.id)
                .map_err(|e| e.to_string())?;
        }
        migrated += 1;
    }
    Ok(migrated)
}

// ---------------------------------------------------------------------------
// scanning
// ---------------------------------------------------------------------------

/// Walk `content` line by line; for each line collect keys via
/// `keys_for_line`, then remember the nearest preceding function/class
/// boundary as the caller symbol for any hits on that line.
// trace:v1 id=impl.scc.index.configrefs.scan-env-refs work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
fn scan_env_refs(
    content: &str,
    language: &str,
    keys_for_line: impl Fn(&str, &str, &mut bool, &mut Vec<String>),
    hits: &mut Vec<ConfigRefHit>,
) {
    let mut boundary: Option<String> = None;
    let mut in_block_comment = false;
    for (idx, raw) in content.lines().enumerate() {
        let line_no = (idx + 1) as u32;
        let mut keys: Vec<String> = Vec::new();
        keys_for_line(raw.trim_start(), language, &mut in_block_comment, &mut keys);
        for key in keys {
            if key.is_empty() {
                continue;
            }
            hits.push(ConfigRefHit {
                caller_file: String::new(),
                caller_symbol: boundary.clone(),
                key,
                line: line_no,
            });
        }
        // A boundary on this line applies to *later* lines ("nearest
        // preceding line" per SCC-147).
        if let Some(name) = boundary_name(raw, language) {
            boundary = Some(name);
        }
    }
}

/// Python reads: `os.environ["K"]` / `os.environ.get("K")` / `os.getenv("K")`
/// / bare `getenv("K")` / `environ.get("K")`. Only a quoted subscription key
/// or a quoted first call argument is a configuration key — later quoted
/// literals are values/defaults, not keys. Comments, strings, larger
/// identifiers (`settings.getenv`), and assignment targets are ignored.
// trace:v1 id=impl.scc.index.configrefs.python-keys work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
fn python_keys(line: &str, _language: &str, in_block: &mut bool, out: &mut Vec<String>) {
    let mask = code_mask(line, "python", in_block);
    for pos in token_positions(line, &mask, "os.environ") {
        let rest = line[pos + "os.environ".len()..].trim_start();
        if let Some((key, consumed)) = subscript_quoted(rest) {
            if !is_assignment_target(&rest[consumed..]) {
                out.push(key);
            }
        }
    }
    for token in ["os.environ.get(", "os.getenv(", "environ.get(", "getenv("] {
        for pos in token_positions(line, &mask, token) {
            if let Some(key) = first_arg_quoted(&line[pos + token.len()..]) {
                out.push(key);
            }
        }
    }
}

/// TypeScript/JavaScript reads: `process.env.KEY` and `process.env["KEY"]`.
// trace:v1 id=impl.scc.index.configrefs.ts-keys work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
fn ts_keys(line: &str, language: &str, in_block: &mut bool, out: &mut Vec<String>) {
    let mask = code_mask(line, language, in_block);
    for pos in token_positions(line, &mask, "process.env") {
        let rest = line[pos + "process.env".len()..].trim_start();
        if let Some(after) = rest.strip_prefix('.') {
            let region = after.trim_start();
            let ident = take_ident(region);
            if !ident.is_empty() && !is_assignment_target(&region[ident.len()..]) {
                out.push(ident.to_string());
            }
        } else if let Some((key, consumed)) = subscript_quoted(rest) {
            if !is_assignment_target(&rest[consumed..]) {
                out.push(key);
            }
        }
    }
}

/// Code positions (outside string literals and comments) across a line.
/// TS/JS block comments persist across lines via `in_block`.
// trace:v1 id=impl.scc.index.configrefs.code-mask work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
fn code_mask(line: &str, language: &str, in_block: &mut bool) -> Vec<bool> {
    let bytes = line.as_bytes();
    let n = bytes.len();
    let mut mask = vec![false; n];
    let is_ts = matches!(language, "typescript" | "javascript");
    let mut code_start = 0;
    let mut i = 0;
    while i < n {
        if *in_block {
            if is_ts && i + 1 < n && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                *in_block = false;
                i += 2;
                code_start = i;
            } else {
                i += 1;
            }
            continue;
        }
        if !is_ts && bytes[i] == b'#' {
            mask[code_start..i].fill(true);
            return mask;
        }
        if is_ts && i + 1 < n && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            mask[code_start..i].fill(true);
            return mask;
        }
        if is_ts && i + 1 < n && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            mask[code_start..i].fill(true);
            *in_block = true;
            i += 2;
            continue;
        }
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            mask[code_start..i].fill(true);
            let quote = bytes[i];
            i += 1;
            while i < n {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(n);
                } else if bytes[i] == quote {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            code_start = i;
            continue;
        }
        i += 1;
    }
    if !*in_block {
        mask[code_start..n].fill(true);
    }
    mask
}

/// Token positions in code (all bytes masked) whose preceding character is
/// not part of a larger identifier (or `.` member chain).
// trace:v1 id=impl.scc.index.configrefs.token-positions work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
fn token_positions(line: &str, mask: &[bool], needle: &str) -> Vec<usize> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(rel) = line[from..].find(needle) {
        let pos = from + rel;
        let end = pos + needle.len();
        let in_code = end <= mask.len() && mask[pos..end].iter().all(|&b| b);
        let boundary = match line[..pos].chars().next_back() {
            None => true,
            Some(c) => !(c.is_ascii_alphanumeric() || matches!(c, '_' | '$' | '.')),
        };
        if in_code && boundary {
            out.push(pos);
        }
        from = end;
    }
    out
}

/// Whether the text immediately after a quoted env key is an assignment
/// target (`=`, `+=`, `??=`, ...), excluding comparisons (`==`, `===`, `=>`).
// trace:v1 id=impl.scc.index.configrefs.is-assignment-target work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
fn is_assignment_target(after: &str) -> bool {
    let t = after.trim_start();
    if let Some(rest) = t.strip_prefix('=') {
        return !(rest.starts_with('=') || rest.starts_with('>'));
    }
    [
        "+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=", "<<=", ">>=", "**=", "//=",
        "??=", "&&=", "||=",
    ]
    .iter()
    .any(|op| t.starts_with(op))
}

/// First single- or double-quoted literal at the start of `s` (leading
/// whitespace allowed). Returns the contents without quotes and the byte
/// offset immediately after the closing quote. Escapes are not interpreted
/// (kept simple and deterministic).
// trace:v1 id=impl.scc.index.configrefs.quoted-literal work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
fn quoted_literal(s: &str) -> Option<(String, usize)> {
    let trimmed = s.trim_start();
    let lead = s.len() - trimmed.len();
    let q = *trimmed.as_bytes().first()?;
    if q != b'\'' && q != b'"' {
        return None;
    }
    let inner = &trimmed[1..];
    let end = inner.bytes().position(|b| b == q)?;
    Some((inner[..end].to_string(), lead + 1 + end + 1))
}

/// Quoted key literal of a subscript `["K"]` / `['K']`, requiring the
/// matching `]` immediately after it (whitespace allowed). Returns the key
/// and the byte offset after `]`.
// trace:v1 id=impl.scc.index.configrefs.subscript-quoted work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
fn subscript_quoted(s: &str) -> Option<(String, usize)> {
    let after_open = s.strip_prefix('[')?;
    let (key, consumed) = quoted_literal(after_open)?;
    let tail = &after_open[consumed..];
    let trimmed = tail.trim_start();
    if !trimmed.starts_with(']') {
        return None;
    }
    let total = 1 + consumed + (tail.len() - trimmed.len()) + 1;
    Some((key, total))
}

/// Quoted first call argument, requiring `,` or `)` after the literal.
// trace:v1 id=impl.scc.index.configrefs.first-arg-quoted work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
fn first_arg_quoted(s: &str) -> Option<String> {
    let (key, consumed) = quoted_literal(s)?;
    let rest = s[consumed..].trim_start();
    rest.starts_with([',', ')']).then_some(key)
}

/// Leading identifier characters ([A-Za-z0-9_$], never starting with a digit).
fn take_ident(s: &str) -> &str {
    let mut end = 0;
    for (i, c) in s.char_indices() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '$' {
            if end == 0 && c.is_ascii_digit() {
                break;
            }
            end = i + c.len_utf8();
        } else {
            break;
        }
    }
    &s[..end]
}

/// Name of the function/class declared on `line`, if any. Python matches
/// `def`/`async def`/`class`; TS/JS additionally matches `function` (with
/// optional `export`/`async` prefixes). Methods get the bare name.
fn boundary_name(line: &str, language: &str) -> Option<String> {
    let t = line.trim_start();
    let rest = match language {
        "python" => {
            if let Some(r) = t.strip_prefix("async def ") {
                r
            } else if let Some(r) = t.strip_prefix("def ") {
                r
            } else { t.strip_prefix("class ")? }
        }
        _ => {
            let mut r = t;
            if let Some(x) = r.strip_prefix("export ") {
                r = x;
            }
            if let Some(x) = r.strip_prefix("async function ") {
                x
            } else if let Some(x) = r.strip_prefix("function ") {
                x
            } else { r.strip_prefix("class ")? }
        }
    };
    let name: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '$')
        .collect();
    let valid = !name.is_empty() && !name.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false);
    valid.then_some(name)
}

/// Name of the nearest function/class declared on a line strictly above
/// 1-based `line` in `content`, if any.
// trace:exempt reason=internal-detail
fn enclosing_symbol(content: &str, language: &str, line: u32) -> Option<String> {
    if line < 2 {
        return None;
    }
    let lines: Vec<&str> = content.lines().collect();
    let mut i = ((line - 1) as usize).min(lines.len());
    while i > 0 {
        i -= 1;
        if let Some(name) = boundary_name(lines[i], language) {
            return Some(name);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use scc_core::kinds;

    fn store_for() -> (Store, tempfile::TempDir) {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let store = Store::open(&tmp.path().join("scc.db"), &root).unwrap();
        (store, tmp)
    }

    #[test]
    fn python_env_patterns() {
        let content = r#"import os

def main():
    db = os.environ["DATABASE_URL"]
    port = os.environ.get("PORT", "8080")
    host = os.getenv("HOST")
    user = getenv("USER")
    secret = environ.get('SECRET')
    return db
"#;
        let hits = scan_config_refs(content, "python");
        let keys: Vec<&str> = hits.iter().map(|h| h.key.as_str()).collect();
        assert_eq!(keys, ["DATABASE_URL", "PORT", "HOST", "USER", "SECRET"]);
        // sorted by line; all inside main()
        let lines: Vec<u32> = hits.iter().map(|h| h.line).collect();
        assert_eq!(lines, [4, 5, 6, 7, 8]);
        assert!(hits.iter().all(|h| h.caller_symbol.as_deref() == Some("main")));
    }

    #[test]
    fn python_multiple_keys_one_line() {
        let content = "a = os.getenv(\"X\") or os.environ.get(\"Y\")\n";
        let hits = scan_config_refs(content, "python");
        let keys: Vec<&str> = hits.iter().map(|h| h.key.as_str()).collect();
        // same line: sorted by key; duplicates collapsed
        assert_eq!(keys, ["X", "Y"]);
        assert!(hits.iter().all(|h| h.line == 1));
    }

    #[test]
    fn ts_env_patterns() {
        let content = r#"export function load() {
    const db = process.env.DATABASE_URL;
    const port = process.env["PORT"];
    const queue = process.env['QUEUE'];
    return db;
}
"#;
        let hits = scan_config_refs(content, "typescript");
        let keys: Vec<&str> = hits.iter().map(|h| h.key.as_str()).collect();
        assert_eq!(keys, ["DATABASE_URL", "PORT", "QUEUE"]);
        assert!(hits.iter().all(|h| h.caller_symbol.as_deref() == Some("load")));

        let js = scan_config_refs(content, "javascript");
        assert_eq!(js.len(), hits.len());
    }

    #[test]
    // trace:v1 id=test.scc.index.configrefs.security-configrefs-ignore-non-key-literals work=WORK-SI-MMMJA4G6 verifies=REQ-SI-503JSBGP exercises=impl.scc.index.configrefs.scan-config-refs
    fn security_configrefs_ignore_non_key_literals() {
        let py = r#"import os

def main():
    os.environ[key_var] = "sk-live-secret"
    os.getenv(key_var, "postgres://u:p@host/db")
    os.environ["WRITTEN_PY"] = "sk-live-secret"
    os.environ["AUG_PY"] += "sk-live-secret"
    first = os.environ["REAL_KEY"]
    second = os.getenv("REAL_GETENV", "fallback")
    # os.getenv("COMMENT_SECRET")
    comment = 1  # os.getenv("INLINE_COMMENT_SECRET")
    text = "os.getenv('STRING_SECRET')"
    fake = settings.getenv("SETTINGS_SECRET")
"#;
        let hits = scan_config_refs(py, "python");
        let keys: Vec<&str> = hits.iter().map(|h| h.key.as_str()).collect();
        assert_eq!(
            keys,
            ["REAL_KEY", "REAL_GETENV"],
            "only quoted read keys are config refs"
        );
        assert!(hits.iter().all(|h| {
            let k = h.key.as_str();
            !k.contains("sk-live-secret")
                && !k.contains("postgres://")
                && !k.contains("SECRET")
                && !k.contains("WRITTEN")
                && !k.contains("AUG")
        }));

        let ts = r#"const a = process.env[key_var] = "sk-live-secret";
process.env["WRITTEN_TS"] = "sk-live-secret";
process.env.DOT_WRITE = "sk-live-secret";
process.env["AUG_TS"] ??= "fallback";
const b = process.env["TS_KEY"];
const c = process.env.TS_DOT;
// process.env["LINE_COMMENT_SECRET"]
const d = "process.env['STRING_SECRET']";
/* process.env["BLOCK_SECRET"]
   process.env["BLOCK_SECRET_2"] */
const e = other.process.env["NESTED_SECRET"];
"#;
        let hits = scan_config_refs(ts, "typescript");
        let keys: Vec<&str> = hits.iter().map(|h| h.key.as_str()).collect();
        assert_eq!(keys, ["TS_KEY", "TS_DOT"], "only read keys are config refs");
        assert!(hits.iter().all(|h| !h.key.contains("SECRET") && !h.key.contains("WRITE")));
    }

    #[test]
    fn negative_no_match() {
        assert!(scan_config_refs("print('hello')\nconfig = load_config()\n", "python").is_empty());
        // a variable, not a literal, is not a config ref
        assert!(scan_config_refs("k = os.environ.get(varname)\n", "python").is_empty());
        // plain identifier access on process.env without a key
        assert!(scan_config_refs("const x = process.env;\n", "typescript").is_empty());
        // unsupported languages are skipped entirely
        assert!(scan_config_refs("x = os.getenv(\"K\")\n", "rust").is_empty());
        assert!(scan_config_refs("x = process.env.K\n", "go").is_empty());
    }

    #[test]
    // trace:exempt reason=unit-test
    fn enclosing_symbol_clamps_line_beyond_content() {
        let content = "def main():\n    pass\n";
        assert_eq!(
            enclosing_symbol(content, "python", 999),
            Some("main".to_string())
        );
        assert_eq!(enclosing_symbol("", "python", 999), None);
    }

    #[test]
    fn enclosing_symbol_extraction() {
        let content = r#"import os

class Api:
    def connect(self):
        return os.getenv("API_KEY")

def helper():
    return os.environ.get("EXTRA")
"#;
        let hits = scan_config_refs(content, "python");
        let by_key: std::collections::BTreeMap<_, _> = hits
            .into_iter()
            .map(|h| (h.key.clone(), h.caller_symbol))
            .collect();
        // methods get the bare name; the nearest boundary (def) beats class
        assert_eq!(by_key["API_KEY"].as_deref(), Some("connect"));
        assert_eq!(by_key["EXTRA"].as_deref(), Some("helper"));
    }

    #[test]
    fn no_symbol_means_file_subject() {
        let content = "import os\nx = os.getenv(\"TOP_LEVEL\")\n";
        let hits = scan_config_refs(content, "python");
        assert_eq!(hits.len(), 1);
        assert!(hits[0].caller_symbol.is_none());
    }

    #[test]
    fn apply_creates_entities_and_rels() {
        let (store, _t) = store_for();
        let file = "src/app.py";
        let content = "import os\n\ndef main():\n    return os.getenv(\"API_KEY\")\n";
        let hits = scan_config_refs(content, "python");
        assert_eq!(hits.len(), 1);

        // the indexer would create the symbol entity + symbols row
        let sym_id = scc_core::symbol_id(&store.repo_id, file, "main");
        store
            .insert_entity(
                &scc_core::Entity::new(sym_id.clone(), kinds::SYMBOL, "main"),
                &[file.to_string()],
            )
            .unwrap();
        store
            .insert_symbol(file, "main", "function", None, 3, 4, false, None)
            .unwrap();

        let n = apply_config_refs(&store, file, "python", content, hits).unwrap();
        assert_eq!(n, 1);

        // configuration entity created, name-only (no values, no attributes)
        let cfgs = store.entities_by_kind(kinds::CONFIGURATION).unwrap();
        assert_eq!(cfgs.len(), 1);
        assert_eq!(cfgs[0].name, "API_KEY");
        assert!(cfgs[0].attributes.is_empty());

        // configured_by rel: configuration -> symbol, EXTRACTED, confidence 1.0
        let cfg_rels: Vec<_> = store
            .all_relationships()
            .unwrap()
            .into_iter()
            .filter(|r| r.predicate == scc_core::predicates::CONFIGURED_BY)
            .collect();
        assert_eq!(cfg_rels.len(), 1);
        let rel = &cfg_rels[0];
        assert_eq!(
            rel.subject,
            scc_core::entity_id(&store.repo_id, kinds::CONFIGURATION, "API_KEY")
        );
        assert_eq!(rel.object, sym_id);
        assert_eq!(rel.provenance, scc_core::Provenance::Extracted);
        assert_eq!(rel.confidence, 1.0);
        assert_eq!(rel.evidence.len(), 1);

        // evidence row: type config, path, symbol = key, line, extractor
        let ev = store
            .evidence_for_path(file)
            .unwrap()
            .into_iter()
            .find(|e| e.extractor.as_deref() == Some("scc-configrefs"))
            .expect("configrefs evidence row");
        assert_eq!(ev.r#type, scc_core::EvidenceType::Config);
        assert_eq!(ev.symbol.as_deref(), Some("API_KEY"));
        assert_eq!(ev.start_line, Some(4));
        assert_eq!(rel.evidence[0], ev.id);

        // idempotent: re-applying the same scan changes nothing
        let hits2 = scan_config_refs(content, "python");
        let n2 = apply_config_refs(&store, file, "python", content, hits2).unwrap();
        assert_eq!(n2, 1);
        let cfg_rels2: Vec<_> = store
            .all_relationships()
            .unwrap()
            .into_iter()
            .filter(|r| r.predicate == scc_core::predicates::CONFIGURED_BY)
            .collect();
        assert_eq!(cfg_rels2.len(), 1);
        assert_eq!(cfg_rels2[0].id, rel.id);
        assert_eq!(store.entities_by_kind(kinds::CONFIGURATION).unwrap().len(), 1);
    }

    #[test]
    fn apply_file_subject_without_symbol() {
        let (store, _t) = store_for();
        let file = "top.py";
        let content = "import os\nx = os.getenv(\"TOP_LEVEL\")\n";
        let hits = scan_config_refs(content, "python");
        apply_config_refs(&store, file, "python", content, hits).unwrap();
        let rel = store
            .all_relationships()
            .unwrap()
            .into_iter()
            .find(|r| r.predicate == scc_core::predicates::CONFIGURED_BY)
            .expect("configured_by rel");
        assert_eq!(
            rel.subject,
            scc_core::entity_id(&store.repo_id, kinds::CONFIGURATION, "TOP_LEVEL")
        );
        assert_eq!(rel.object, scc_core::entity_id(&store.repo_id, kinds::FILE, file));
    }

    #[test]
    fn shared_key_shared_entity() {
        let (store, _t) = store_for();
        for (file, content) in [
            ("a.py", "import os\nx = os.getenv(\"SHARED\")\n"),
            ("b.py", "import os\ny = os.environ.get(\"SHARED\")\n"),
        ] {
            let hits = scan_config_refs(content, "python");
            apply_config_refs(&store, file, "python", content, hits).unwrap();
        }
        let cfgs = store.entities_by_kind(kinds::CONFIGURATION).unwrap();
        assert_eq!(cfgs.len(), 1, "one shared configuration entity");
        let rels = store
            .all_relationships()
            .unwrap()
            .into_iter()
            .filter(|r| r.predicate == scc_core::predicates::CONFIGURED_BY)
            .count();
        assert_eq!(rels, 2, "one configured_by per referencing file");
    }

    #[test]
    // trace:v1 id=test.crates-scc-indexer-src-configrefs.bare-dunder-resolves-to-qualified-method work=WORK-SI-MMMJA4G6 verifies=REQ-SI-503JSBGP
    fn bare_dunder_resolves_to_qualified_method() {
        let (store, _t) = store_for();
        let file = "src/api.py";
        let content =
            "import os\nclass Api:\n    def __init__(self):\n        self.x = os.getenv(\"K\")\n";
        // the indexer records the qualified method name
        let sym_id = scc_core::symbol_id(&store.repo_id, file, "Api.__init__");
        store
            .insert_entity(
                &scc_core::Entity::new(sym_id.clone(), kinds::SYMBOL, "Api.__init__"),
                &[file.to_string()],
            )
            .unwrap();
        store
            .insert_symbol(file, "Api.__init__", "method", None, 3, 4, false, None)
            .unwrap();
        let hits = scan_config_refs(content, "python");
        apply_config_refs(&store, file, "python", content, hits).unwrap();
        let rel = store
            .all_relationships()
            .unwrap()
            .into_iter()
            .find(|r| r.predicate == scc_core::predicates::CONFIGURED_BY)
            .expect("configured_by rel");
        assert_eq!(rel.object, sym_id, "bare __init__ attaches to Api.__init__");
        assert_eq!(
            rel.subject,
            scc_core::entity_id(&store.repo_id, kinds::CONFIGURATION, "K")
        );
    }

    #[test]
    // trace:v1 id=test.crates-scc-indexer-src-configrefs.unrecorded-caller-falls-back-to-file work=WORK-SI-MMMJA4G6 verifies=REQ-SI-503JSBGP
    fn unrecorded_caller_falls_back_to_file() {
        let (store, _t) = store_for();
        let file = "src/api.py";
        let content =
            "import os\nclass Api:\n    def __init__(self):\n        self.x = os.getenv(\"K\")\n";
        // no symbols recorded: the lexical __init__ must not become an edge
        // to a non-entity
        let hits = scan_config_refs(content, "python");
        apply_config_refs(&store, file, "python", content, hits).unwrap();
        let rel = store
            .all_relationships()
            .unwrap()
            .into_iter()
            .find(|r| r.predicate == scc_core::predicates::CONFIGURED_BY)
            .expect("configured_by rel");
        assert_eq!(
            rel.subject,
            scc_core::entity_id(&store.repo_id, kinds::CONFIGURATION, "K")
        );
        assert_eq!(
            rel.object,
            scc_core::entity_id(&store.repo_id, kinds::FILE, file)
        );
    }

    #[test]
    // trace:v1 id=test.crates-scc-indexer-src-configrefs.migrate-legacy-edges work=WORK-SI-MMMJA4G6 verifies=REQ-SI-503JSBGP exercises=impl.crates-scc-indexer-src-configrefs.migrate-legacy-edges
    fn migrate_legacy_caller_to_config_edges() {
        let (store, _t) = store_for();
        let file = "src/app.py";
        let sym_id = scc_core::symbol_id(&store.repo_id, file, "main");
        store
            .insert_entity(
                &scc_core::Entity::new(sym_id.clone(), kinds::SYMBOL, "main"),
                &[file.to_string()],
            )
            .unwrap();
        let cfg_id = scc_core::entity_id(&store.repo_id, kinds::CONFIGURATION, "API_KEY");
        store
            .insert_entity(
                &scc_core::Entity::new(cfg_id.clone(), kinds::CONFIGURATION, "API_KEY"),
                &[file.to_string()],
            )
            .unwrap();
        let legacy = Relationship::new(
            rel_id(&["configured_by", &sym_id, &cfg_id]),
            sym_id.clone(),
            scc_core::predicates::CONFIGURED_BY,
            cfg_id.clone(),
            Provenance::Extracted,
        )
        .with_confidence(0.9)
        .with_evidence(vec!["ev:legacy".into()]);
        store.insert_relationship(&legacy, file).unwrap();

        assert_eq!(migrate_legacy_configured_by(&store).unwrap(), 1);
        let rels: Vec<_> = store
            .all_relationships()
            .unwrap()
            .into_iter()
            .filter(|r| r.predicate == scc_core::predicates::CONFIGURED_BY)
            .collect();
        assert_eq!(rels.len(), 1);
        let rel = &rels[0];
        let canonical_id = rel_id(&["configured_by", &cfg_id, &sym_id]);
        assert_eq!(rel.id, canonical_id);
        assert_eq!(rel.subject, cfg_id);
        assert_eq!(rel.object, sym_id);
        assert_eq!(rel.confidence, 0.9);
        assert_eq!(rel.evidence, vec!["ev:legacy".to_string()]);
        assert!(
            !store
                .all_relationships()
                .unwrap()
                .iter()
                .any(|r| r.id == legacy.id),
            "legacy row must be removed"
        );
        assert!(
            store
                .relationship_ids_with_source(file, scc_core::predicates::CONFIGURED_BY)
                .unwrap()
                .contains(&canonical_id),
            "canonical row must preserve source path"
        );
        assert_eq!(migrate_legacy_configured_by(&store).unwrap(), 0);
    }
}
