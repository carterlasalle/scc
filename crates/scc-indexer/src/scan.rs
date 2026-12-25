//! Repository scanning: file discovery, classification, hashing, and the
//! filesystem sandbox (docs/SECURITY.md §5).

use crate::config::IndexConfig;
use blake3::Hash;
use globset::GlobMatcher;
use ignore::WalkBuilder;
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
// trace:exempt reason=internal-detail
pub enum Language {
    Python,
    TypeScript,
    JavaScript,
    Go,
    Rust,
    Java,
    Json,
    Yaml,
    Toml,
    Env,
    Dockerfile,
    Compose,
    Terraform,
    Markdown,
    Shell,
    Sql,
    C,
    Cpp,
    Objc,
    Csharp,
    Ruby,
    Php,
    Lua,
    Swift,
    Kotlin,
    Protobuf,
    Other,
}

// trace:exempt reason=internal-detail
impl Language {
    // trace:exempt reason=internal-detail
    pub fn as_str(&self) -> &'static str {
        match self {
            Language::Python => "python",
            Language::TypeScript => "typescript",
            Language::JavaScript => "javascript",
            Language::Go => "go",
            Language::Rust => "rust",
            Language::Java => "java",
            Language::Json => "json",
            Language::Yaml => "yaml",
            Language::Toml => "toml",
            Language::Env => "env",
            Language::Dockerfile => "dockerfile",
            Language::Compose => "compose",
            Language::Terraform => "terraform",
            Language::Markdown => "markdown",
            Language::Shell => "shell",
            Language::Sql => "sql",
            Language::C => "c",
            Language::Cpp => "cpp",
            Language::Objc => "objc",
            Language::Csharp => "csharp",
            Language::Ruby => "ruby",
            Language::Php => "php",
            Language::Lua => "lua",
            Language::Swift => "swift",
            Language::Kotlin => "kotlin",
            Language::Protobuf => "protobuf",
            Language::Other => "other",
        }
    }

    /// Config/infra extractors run for these languages (not AST walkers).
    // trace:exempt reason=internal-detail
    pub fn is_config_extract(self) -> bool {
        matches!(
            self,
            Language::Env
                | Language::Json
                | Language::Yaml
                | Language::Dockerfile
                | Language::Terraform
                | Language::Protobuf
        )
    }

    /// Every classified language. Tests bind this to LANGUAGE_REGISTRY.
    pub const ALL: &[Language] = &[
        Language::Python,
        Language::TypeScript,
        Language::JavaScript,
        Language::Go,
        Language::Rust,
        Language::Java,
        Language::Json,
        Language::Yaml,
        Language::Toml,
        Language::Env,
        Language::Dockerfile,
        Language::Compose,
        Language::Terraform,
        Language::Markdown,
        Language::Shell,
        Language::Sql,
        Language::C,
        Language::Cpp,
        Language::Objc,
        Language::Csharp,
        Language::Ruby,
        Language::Php,
        Language::Lua,
        Language::Swift,
        Language::Kotlin,
        Language::Protobuf,
        Language::Other,
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
// trace:exempt reason=internal-detail
pub enum FileKind {
    Source,
    Test,
    Config,
    Infra,
    Docs,
    Other,
}

impl FileKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            FileKind::Source => "source",
            FileKind::Test => "test",
            FileKind::Config => "config",
            FileKind::Infra => "infra",
            FileKind::Docs => "docs",
            FileKind::Other => "other",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ScannedFile {
    /// Repo-relative path, `/`-separated.
    pub path: String,
    pub hash: String,
    pub language: Language,
    pub kind: FileKind,
    pub size: u64,
}

/// Skip accounting for one repository scan. Every met file with a resolved
/// repo-relative path lands in exactly one bucket, so `discovered ==
/// indexed + ignored + unsupported + oversized + unreadable`. Pre-path
/// walker errors and symlink escapes are counted in their own buckets
/// without a path. Counts (never paths) surface in `scc status`,
/// `scc verify`, and analysis quality.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
// trace:v1 id=impl.crates-scc-indexer-src-scan.scan-stats work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-NX53P4B7
pub struct ScanStats {
    pub discovered: u64,
    pub indexed: u64,
    pub ignored: u64,
    pub unsupported: u64,
    pub oversized: u64,
    pub unreadable: u64,
    pub symlink_escape: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum ScanError {
    #[error("path escapes repository root: {0}")]
    Escape(PathBuf),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

/// Filesystem sandbox: canonicalize and verify a candidate path stays inside
/// the repository root. Symlinks pointing outside the root are rejected.
// trace:exempt reason=internal-detail
pub fn sandbox_path(root: &Path, candidate: &Path) -> Result<PathBuf, ScanError> {
    let root_c = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        root_c.join(candidate)
    };
    let canon = joined
        .canonicalize()
        .map_err(|_| ScanError::Escape(joined.clone()))?;
    if !canon.starts_with(&root_c) {
        return Err(ScanError::Escape(canon));
    }
    Ok(canon)
}

// trace:exempt reason=internal-detail
fn is_test_path(path: &Path, language: Language) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let dir = path.parent().and_then(|p| p.to_str()).unwrap_or("");
    let dirs = dir.split('/').collect::<Vec<_>>();
    match language {
        Language::Python => {
            let is_python_name = name.ends_with(".py") || name.ends_with(".pyi");
            (name.starts_with("test_") && is_python_name)
                || name.ends_with("_test.py")
                || name.ends_with("_test.pyi")
                || dirs.contains(&"tests")
                || dirs.contains(&"test")
        }
        Language::TypeScript | Language::JavaScript => {
            name.ends_with(".test.ts")
                || name.ends_with(".spec.ts")
                || name.ends_with(".test.tsx")
                || name.ends_with(".spec.tsx")
                || name.ends_with(".test.mts")
                || name.ends_with(".spec.mts")
                || name.ends_with(".test.cts")
                || name.ends_with(".spec.cts")
                || name.ends_with(".test.js")
                || name.ends_with(".spec.js")
                || name.ends_with(".test.jsx")
                || name.ends_with(".spec.jsx")
                || name.ends_with(".test.mjs")
                || name.ends_with(".spec.mjs")
                || name.ends_with(".test.cjs")
                || name.ends_with(".spec.cjs")
                || dirs.contains(&"__tests__")
        }
        Language::Java => {
            name.ends_with("Test.java")
                || name.ends_with("Tests.java")
                || dirs.contains(&"test")
                || dirs.contains(&"src/test")
                || dirs.iter().any(|d| d.starts_with("test"))
        }
        _ => false,
    }
}

// trace:exempt reason=internal-detail
fn classify(path: &Path) -> Option<(Language, FileKind)> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let lname = name.to_ascii_lowercase();
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let parent = path.parent().and_then(|p| p.to_str()).unwrap_or("");

    let language = if lname.starts_with(".env") {
        Language::Env
    } else {
        match ext.as_str() {
            "py" | "pyi" => Language::Python,
            "ts" | "tsx" | "mts" | "cts" => Language::TypeScript,
            "js" | "jsx" | "mjs" | "cjs" => Language::JavaScript,
            "go" => Language::Go,
            "rs" => Language::Rust,
            "java" => Language::Java,
            "json" | "jsonc" => Language::Json,
            "yaml" | "yml" => Language::Yaml,
            "toml" => Language::Toml,
            "tf" => Language::Terraform,
            "md" | "mdx" | "rst" => Language::Markdown,
            "sh" | "bash" | "zsh" => Language::Shell,
            "sql" => Language::Sql,
            "c" | "h" => Language::C,
            "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" => Language::Cpp,
            "m" | "mm" => Language::Objc,
            "cs" => Language::Csharp,
            "rb" => Language::Ruby,
            "php" => Language::Php,
            "lua" => Language::Lua,
            "swift" => Language::Swift,
            "kt" | "kts" => Language::Kotlin,
            "proto" => Language::Protobuf,
            "env" => Language::Env,
            "" => {
                if lname == "dockerfile" {
                    Language::Dockerfile
                } else {
                    Language::Other
                }
            }
            _ => Language::Other,
        }
    };

    if language == Language::Other && ext.as_str() != "" {
        return None;
    }

    let is_infra_file = matches!(language, Language::Terraform)
        || lname == "dockerfile"
        || (language == Language::Yaml
            && (lname.starts_with("compose")
                || parent.contains(".github")
                || lname.starts_with("helm")))
        || lname == "docker-compose.yml"
        || lname == "docker-compose.yaml";

    let kind = if is_test_path(path, language) {
        FileKind::Test
    } else if matches!(language, Language::Markdown) {
        FileKind::Docs
    } else if is_infra_file {
        FileKind::Infra
    } else if matches!(
        language,
        Language::Json
            | Language::Yaml
            | Language::Toml
            | Language::Env
            | Language::Dockerfile
            | Language::Sql
            | Language::Protobuf
    ) {
        FileKind::Config
    } else {
        FileKind::Source
    };

    Some((language, kind))
}

pub fn hash_bytes(bytes: &[u8]) -> String {
    let h: Hash = blake3::hash(bytes);
    h.to_hex().to_string()
}

/// Walk the repository, honoring `.gitignore` and the configured ignore
/// globs, and classify every file.
// trace:exempt reason=internal-detail
pub fn scan_repo(root: &Path, config: &IndexConfig) -> Result<Vec<ScannedFile>, ScanError> {
    Ok(scan_repo_with_stats(root, config)?.0)
}

/// [`scan_repo`] plus per-category skip counts. Every met file lands in
/// exactly one [`ScanStats`] bucket.
// trace:v1 id=impl.crates-scc-indexer-src-scan.scan-repo-with-stats work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-NX53P4B7
pub fn scan_repo_with_stats(
    root: &Path,
    config: &IndexConfig,
) -> Result<(Vec<ScannedFile>, ScanStats), ScanError> {
    let mut stats = ScanStats::default();
    let mut out = Vec::new();
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(false) // include dotfiles (.env, .scc/intent.yaml); .git is
        // excluded by git_ignore and our ignore globs
        .git_ignore(true)
        .git_global(false)
        .git_exclude(true)
        .parents(true)
        .follow_links(false)
        .require_git(false);
    // Descent pruning for the configured ignore globs: gitignored dirs are
    // already pruned by the WalkBuilder, but config-only globs (target/,
    // node_modules/ on repos without a .gitignore, …) would otherwise be
    // walked file-by-file and filtered after the fact. A dir whose entire
    // subtree is ignored is never descended. `.scc` still descends: only
    // `.scc/intent.yaml` is scannable and the per-file filter keeps it.
    let filter_root = root.to_path_buf();
    let filter_matchers = config.compile_ignore();
    builder.filter_entry(move |e| {
        if e.depth() == 0 {
            return true;
        }
        // Descent prune for heavyweight tool dot-dirs (mockingbird receipt
        // 2026-10-02: .venv/ alone cost ~30k file stats on a 25s scan).
        // ignore-glob semantics already exclude them; pruning at descent
        // skips the stat+classify per file. Narrow: exact top-level names
        // only — deeper `.venv` copies still match via ignore globs.
        if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            if let Some(name) = e.file_name().to_str() {
                let rel = e
                    .path()
                    .strip_prefix(&filter_root)
                    .map(|r| r.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_default();
                let top = rel.split('/').next().unwrap_or("");
                const PRUNE_TOPS: &[&str] = &[
                    ".venv", "venv", ".bughunt", ".bugcorpus", ".codeops", ".opencode",
                    "node_modules", "dist", "target", ".git",
                ];
                if top == name && PRUNE_TOPS.contains(&name) {
                    return false;
                }
            }
        }
        let rel = match e.path().strip_prefix(&filter_root) {
            Ok(r) => r,
            Err(_) => return true,
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if rel_str.is_empty() || rel_str == ".scc" {
            return true;
        }
        if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            // Probe must not be a dotfile: `**/.*` style ignores would
            // match `<dir>/.scc-probe` for EVERY dir and prune the whole
            // tree (mockingbird: 28 files). `__scc_probe__` avoids all
            // dotfile/suffix patterns while still matching `dir/**` globs.
            return !is_ignored_with(&filter_matchers, &rel_str)
                && !is_ignored_with(&filter_matchers, &format!("{rel_str}/__scc_probe__"));
        }
        true
    });

    // One canonical root for the whole walk: canonicalization is a
    // syscall per file when left inside the loop below.
    let root_c = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    // Glob compilation (regex build per pattern) hoisted out of the
    // per-file loop: same matchers, same semantics, ~6% wall on system_ir.
    let matchers = config.compile_ignore();
    for entry in builder.build() {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => {
                stats.unreadable += 1;
                continue;
            }
        };
        if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        let abs = entry.path();
        // Resolve symlinks defensively through the sandbox.
        let canon = match abs.canonicalize() {
            Ok(c) => c,
            Err(_) => {
                stats.unreadable += 1;
                continue;
            }
        };
        if !canon.starts_with(&root_c) {
            stats.symlink_escape += 1;
            continue; // symlink escape: ignore
        }
        let rel = match abs.strip_prefix(root) {
            Ok(r) => r,
            Err(_) => {
                stats.unreadable += 1;
                continue;
            }
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if rel_str.is_empty() {
            continue;
        }
        stats.discovered += 1;
        if is_ignored_with(&matchers, &rel_str) {
            stats.ignored += 1;
            continue;
        }
        let Some((language, kind)) = classify(rel) else {
            stats.unsupported += 1;
            continue;
        };
        let metadata_size = match abs.metadata() {
            Ok(m) => m.len(),
            Err(_) => {
                stats.unreadable += 1;
                continue;
            }
        };
        if metadata_size > MAX_INDEXED_BYTES {
            stats.oversized += 1;
            continue; // skip oversized files before reading them into memory
        }
        let bytes = match std::fs::read(abs) {
            Ok(b) => b,
            Err(_) => {
                stats.unreadable += 1;
                continue;
            }
        };
        if bytes.len() as u64 > MAX_INDEXED_BYTES {
            stats.oversized += 1;
            continue; // file grew between stat and read; re-check after read
        }
        let size = bytes.len() as u64;
        let hash = hash_bytes(&bytes);
        stats.indexed += 1;
        out.push(ScannedFile {
            path: rel_str,
            hash,
            language,
            kind,
            size,
        });
    }
    Ok((out, stats))
}

/// Check ignore globs: `**/node_modules/**` style patterns relative to the
/// repo root. `.scc/intent.yaml` is repository intent, not SCC state, so it
/// is always scanned.
// trace:v1 id=impl.crates-scc-indexer-src-scan.is-ignored work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-NX53P4B7
pub fn is_ignored(rel: &str, config: &IndexConfig) -> bool {
    is_ignored_with(&config.compile_ignore(), rel)
}

/// [`is_ignored`] over a precompiled matcher set: hoists glob compilation
/// (regex build per pattern) out of the per-file hot loop. Same matchers,
/// same semantics — the caller owns compilation.
// trace:v1 id=impl.crates-scc-indexer-src-scan.is-ignored-with work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-NX53P4B7
pub fn is_ignored_with(matchers: &[GlobMatcher], rel: &str) -> bool {
    if rel == ".scc/intent.yaml" {
        return false;
    }
    if rel == ".scc" || rel.starts_with(".scc/") {
        return true;
    }
    for pat in matchers {
        if pat.is_match(rel) {
            return true;
        }
        // also match directory-prefix semantics
        if rel.contains('/') {
            if let Some(dir) = rel.rsplit_once('/') {
                if pat.is_match(dir.0) {
                    return true;
                }
            }
        }
    }
    false
}

/// First `index.ignore` pattern matching `rel` (same semantics as
/// [`is_ignored_with`]), for scan diagnostics. Returns the pattern text so
/// `scc scan` can name the rule that skips a path. `None` means no config
/// pattern matches (the path may still be skipped as gitignored,
/// unsupported, or oversized).
// trace:v1 id=impl.crates-scc-indexer-src-scan.matching-ignore-pattern work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-NX53P4B7
pub fn matching_ignore_pattern<'a>(rel: &str, ignore: &'a [String]) -> Option<&'a str> {
    use globset::Glob;
    if rel == ".scc/intent.yaml" {
        return None;
    }
    if rel == ".scc" || rel.starts_with(".scc/") {
        return Some(".scc (built-in: only .scc/intent.yaml is indexed)");
    }
    for pat in ignore {
        let Ok(g) = Glob::new(pat) else { continue };
        let m = g.compile_matcher();
        if m.is_match(rel) {
            return Some(pat.as_str());
        }
        // same directory-prefix semantics as is_ignored_with
        if rel.contains('/') {
            if let Some(dir) = rel.rsplit_once('/') {
                if m.is_match(dir.0) {
                    return Some(pat.as_str());
                }
            }
        }
    }
    None
}

/// [`matching_ignore_pattern`] over a precompiled matcher set (C2): hoists
/// glob compilation (regex build per pattern) out of `explain_scan`'s
/// per-file loop. Same semantics, same rule naming — the caller owns
/// compilation via [`compile_matchers_with_names`].
// trace:v1 id=impl.crates-scc-indexer-src-scan.matching-ignore-pattern-precompiled work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
pub fn matching_ignore_pattern_with<'a>(
    rel: &str,
    matchers: &'a [(globset::GlobMatcher, String)],
) -> Option<&'a str> {
    if rel == ".scc/intent.yaml" {
        return None;
    }
    if rel == ".scc" || rel.starts_with(".scc/") {
        // Static string: same lifetime shape as pattern text for callers.
        // Hoisted out of the branch to keep the return type uniform.
        let builtin: &'static str = ".scc (built-in: only .scc/intent.yaml is indexed)";
        // SAFETY of lifetime: coerces 'static to 'a (shorter is sound).
        return Some(builtin);
    }
    for (m, pat) in matchers {
        if m.is_match(rel) {
            return Some(pat.as_str());
        }
        if rel.contains('/') {
            if let Some(dir) = rel.rsplit_once('/') {
                if m.is_match(dir.0) {
                    return Some(pat.as_str());
                }
            }
        }
    }
    None
}

/// Compile `(matcher, pattern-text)` pairs once for
/// [`matching_ignore_pattern_with`]. Invalid globs are skipped (same as the
/// compiling-per-file predecessor, which skipped them via `let Ok(g)`).
// trace:v1 id=impl.crates-scc-indexer-src-scan.compile-matchers-with-names work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
pub fn compile_matchers_with_names(ignore: &[String]) -> Vec<(globset::GlobMatcher, String)> {
    use globset::Glob;
    ignore
        .iter()
        .filter_map(|pat| Glob::new(pat).ok().map(|g| (g.compile_matcher(), pat.clone())))
        .collect()
}

/// Files larger than this are counted as oversized, never parsed.
// trace:exempt reason=internal-detail
pub const MAX_INDEXED_BYTES: u64 = 5 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
// trace:exempt reason=internal-detail
pub struct SkippedPath {
    pub path: String,
    pub reason: &'static str,
    pub rule: Option<String>,
}

#[derive(Debug, Clone)]
// trace:exempt reason=internal-detail
pub struct ExplainFile {
    pub path: String,
    pub language: Language,
    pub kind: FileKind,
    pub size: u64,
}

#[derive(Debug, Default)]
// trace:exempt reason=internal-detail
pub struct ScanExplanation {
    pub indexed: Vec<ExplainFile>,
    pub skipped: Vec<SkippedPath>,
    pub stats: ScanStats,
}

// trace:exempt reason=internal-detail
fn unsupported_rule(rel: &str) -> String {
    match Path::new(rel).extension().and_then(|e| e.to_str()) {
        Some(ext) if !ext.is_empty() => format!("`.{ext}` has no language mapping"),
        _ => format!("`{rel}` has no language mapping"),
    }
}

/// Gitignore rules for `paths`, via `git check-ignore -v` in argv
/// batches. Returns path -> `file:line:pattern`. Empty when git is missing
/// or the root is not a git checkout (then nothing is gitignored).
/// Argv batches, never `--stdin`: piping 100k+ paths to git's stdin while
/// its stdout pipe is undrained deadlocks both sides (mockingbird hung 2+
/// min in `write_all`). Exit status 1 means "none ignored", not failure.
// trace:exempt reason=internal-detail
fn git_ignore_rules(root: &Path, paths: &[String]) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    // one line per ignored path: `<source>:<lineno>:<pattern>\t<path>`
    let mut parse = |stdout: &[u8]| {
        for line in String::from_utf8_lossy(stdout).lines() {
            if let Some((rule, path)) = line.rsplit_once('\t') {
                // unquote C-quoted pathnames (core.quotePath)
                let path = path.strip_prefix('"').and_then(|s| s.strip_suffix('"')).unwrap_or(path);
                out.insert(path.to_string(), rule.to_string());
            }
        }
    };
    // C2: 4000-path batches (argv budget allows it; 500 spawned 12+
    // git processes on large repos). Same command, same parse — fewer spawns.
    for chunk in paths.chunks(4000) {
        let waited = match std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .arg("check-ignore")
            .arg("-v")
            .arg("--")
            .args(chunk)
            .stderr(std::process::Stdio::null())
            .output()
        {
            Ok(o) => o,
            Err(_) => return out,
        };
        // exit 0: some ignored; exit 1: none ignored. Both carry answers.
        if waited.status.success() || waited.status.code() == Some(1) {
            parse(&waited.stdout);
        }
    }
    out
}

/// Diagnose the scan without indexing: walk everything (no gitignore, no
/// descent pruning) and decide each path in the open so every skip names
/// its reason and rule. Reads nothing except directory entries and sizes.
// trace:v1 id=impl.crates-scc-indexer-src-scan.explain-scan work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-NX53P4B7
pub fn explain_scan(root: &Path, config: &IndexConfig) -> Result<ScanExplanation, ScanError> {
    // C2: compile ignore globs once (regex build per pattern), not per file.
    let matchers = compile_matchers_with_names(&config.effective_ignore());
    let mut exp = ScanExplanation::default();
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(false)
        .git_ignore(false)
        .git_global(false)
        .git_exclude(false)
        .parents(false)
        .follow_links(false)
        .require_git(false);
    let mut candidates: Vec<(String, u64)> = Vec::new();
    for entry in builder.build() {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => {
                exp.stats.unreadable += 1;
                continue;
            }
        };
        if entry.depth() == 0 {
            continue;
        }
        // Mirror the index walk: only regular files are candidates
        // (symlinks never count there either).
        if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        let rel = match entry.path().strip_prefix(root) {
            Ok(r) => r,
            Err(_) => {
                exp.stats.unreadable += 1;
                continue;
            }
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if rel_str.is_empty() {
            continue;
        }
        exp.stats.discovered += 1;
        if let Some(rule) = matching_ignore_pattern_with(&rel_str, &matchers) {
            exp.stats.ignored += 1;
            exp.skipped.push(SkippedPath {
                path: rel_str,
                reason: "ignored",
                rule: Some(rule.to_string()),
            });
            continue;
        }
        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
        candidates.push((rel_str, size));
    }
    let git_rules: Vec<String> = candidates.iter().map(|(p, _)| p.clone()).collect();
    let git_rules = git_ignore_rules(root, &git_rules);
    for (rel_str, size) in candidates {
        if let Some(rule) = git_rules.get(&rel_str) {
            exp.stats.ignored += 1;
            exp.skipped.push(SkippedPath {
                path: rel_str,
                reason: "gitignored",
                rule: Some(rule.clone()),
            });
            continue;
        }
        let Some((language, kind)) = classify(Path::new(&rel_str)) else {
            exp.stats.unsupported += 1;
            exp.skipped.push(SkippedPath {
                path: rel_str.clone(),
                reason: "unsupported",
                rule: Some(unsupported_rule(&rel_str)),
            });
            continue;
        };
        if size > MAX_INDEXED_BYTES {
            exp.stats.oversized += 1;
            exp.skipped.push(SkippedPath {
                path: rel_str,
                reason: "oversized",
                rule: Some(format!("{size} bytes exceeds 5 MiB index cap")),
            });
            continue;
        }
        exp.stats.indexed += 1;
        exp.indexed.push(ExplainFile {
            path: rel_str,
            language,
            kind,
            size,
        });
    }
    exp.indexed.sort_by(|a, b| a.path.cmp(&b.path));
    exp.skipped.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(exp)
}

/// Group scanned files by language for stats.
pub fn language_histogram(files: &[ScannedFile]) -> BTreeMap<String, usize> {
    let mut m = BTreeMap::new();
    for f in files {
        *m.entry(f.language.as_str().to_string()).or_insert(0) += 1;
    }
    m
}

/// Repo-relative path of a file under root, or None if it escapes.
// trace:exempt reason=internal-detail
pub fn relative_of(root: &Path, abs: &Path) -> Option<String> {
    let root_c = root.canonicalize().ok()?;
    let abs_c = abs.canonicalize().ok()?;
    let rel = abs_c.strip_prefix(&root_c).ok()?;
    if rel.as_os_str().is_empty() {
        return None;
    }
    let s = rel.to_string_lossy().replace('\\', "/");
    if Path::new(&s)
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return None;
    }
    Some(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    // trace:exempt reason=unit-test
    fn oversized_file_is_skipped_from_metadata() {
        let tmp = tempfile::TempDir::new().unwrap();
        let big = tmp.path().join("big.py");
        let file = std::fs::File::create(&big).unwrap();
        file.set_len(MAX_INDEXED_BYTES + 1).unwrap();
        drop(file);
        std::fs::write(tmp.path().join("small.py"), "def f():\n    pass\n").unwrap();
        let (files, stats) =
            scan_repo_with_stats(tmp.path(), &IndexConfig::default()).unwrap();
        assert_eq!(stats.oversized, 1);
        assert_eq!(stats.indexed, 1);
        assert!(files.iter().all(|f| f.path != "big.py"), "{files:?}");
    }

    #[test]
    // trace:v1 id=test.scc-scan-matcher-parity verifies=REQ-SI-503JSBGP exercises=impl.crates-scc-indexer-src-scan.matching-ignore-pattern
    fn precompiled_matcher_agrees_with_per_file() {
        // C2: the hoisted matcher must agree with the compiling-per-file
        // predecessor on every default ignore across representative paths.
        let ignore = IndexConfig::default().effective_ignore();
        let matchers = compile_matchers_with_names(&ignore);
        let paths = [
            "node_modules/a/index.js",
            "target/debug/scc",
            ".git/objects/x",
            ".omp/extensions/scc/index.ts",
            ".claude/skills/foo/SKILL.md",
            "src/main.rs",
            "README.md",
            ".scc/scc.db",
            ".scc/intent.yaml",
            "a/b/c.min.js",
            "dist/bundle.js",
            "__pycache__/x.pyc",
        ];
        for path in paths {
            assert_eq!(
                matching_ignore_pattern(path, &ignore),
                matching_ignore_pattern_with(path, &matchers),
                "divergence on {path}"
            );
        }
    }

    #[test]
    // trace:v1 id=test.scc.scan.registry-covers-classified verifies=REQ-language-support-matrix exercises=impl.scc.core.language-registry
    fn classified_languages_are_in_the_support_registry() {
        for lang in Language::ALL {
            if *lang == Language::Other {
                continue;
            }
            assert!(
                scc_core::language_registry()
                    .iter()
                    .any(|c| c.id == lang.as_str()),
                "scan Language::{} missing from LANGUAGE_REGISTRY",
                lang.as_str()
            );
        }
        for id in scc_core::extracted_language_ids() {
            assert!(
                Language::ALL.iter().any(|l| l.as_str() == id),
                "extracted language {id} is not classified by scan"
            );
            let cap = scc_core::language_by_id(id).unwrap();
            assert_eq!(
                cap.tier,
                scc_core::LanguageTier::SemanticDeep,
                "{id} extractor is not tier A"
            );
        }
        assert!(scc_core::language_by_id("c").is_some());
        assert!(scc_core::language_by_id("c").unwrap().extractor);
        assert_eq!(classify(Path::new("src/foo.c")).unwrap().0, Language::C);
        assert_eq!(classify(Path::new("src/foo.cpp")).unwrap().0, Language::Cpp);
        assert_eq!(classify(Path::new("src/foo.hxx")).unwrap().0, Language::Cpp);
        assert_eq!(classify(Path::new("src/foo.rb")).unwrap().0, Language::Ruby);
        assert!(!scc_core::language_by_id("objc").unwrap().extractor);
        assert_eq!(
            scc_core::language_by_id("objc").unwrap().tier,
            scc_core::LanguageTier::IndexSearch
        );
    }

    #[test]
    // trace:exempt reason=internal-detail
    fn classify_various() {
        assert_eq!(
            classify(Path::new("src/app.py")).unwrap().1,
            FileKind::Source
        );
        assert_eq!(
            classify(Path::new("tests/test_app.py")).unwrap().1,
            FileKind::Test
        );
        assert_eq!(
            classify(Path::new("src/app.test.ts")).unwrap().1,
            FileKind::Test
        );
        assert_eq!(
            classify(Path::new("docker-compose.yml")),
            Some((Language::Yaml, FileKind::Infra))
        );
        assert_eq!(classify(Path::new("README.md")).unwrap().1, FileKind::Docs);
        assert_eq!(classify(Path::new("logo.png")), None);
        assert_eq!(
            classify(Path::new(".env.example")).unwrap().0,
            Language::Env
        );
        assert_eq!(
            classify(Path::new("Dockerfile")).unwrap().0,
            Language::Dockerfile
        );
        assert_eq!(
            classify(Path::new("contracts/orders.proto")),
            Some((Language::Protobuf, FileKind::Config))
        );
        let proto = scc_core::language_by_id("protobuf").unwrap();
        assert_eq!(proto.tier, scc_core::LanguageTier::DataConfig);
        assert!(!proto.extractor);
        assert!(proto.contracts);
    }

    #[test]
    // trace:v1 id=test.scc.scan.indexsearch-classified verifies=REQ-scan-classifies-registry-languages exercises=impl.scc.core.language-registry
    fn indexsearch_registry_languages_are_scan_classified() {
        for cap in scc_core::language_registry() {
            if cap.tier != scc_core::LanguageTier::IndexSearch {
                continue;
            }
            let ext = cap
                .extensions
                .first()
                .expect("index/search languages list an extension");
            let (lang, _) = classify(Path::new(&format!("src/sample.{ext}"))).expect("classified");
            assert_eq!(lang.as_str(), cap.id, "scan vs registry id for .{ext}");
            assert!(!cap.extractor, "{} must not claim an extractor", cap.id);
        }
    }

    #[test]
    fn sandbox_rejects_escape() {
        let root = Path::new("/tmp");
        assert!(sandbox_path(root, Path::new("/etc/passwd")).is_err());
        assert!(sandbox_path(root, Path::new("..")).is_err());
    }

    #[test]
    fn ignore_globs() {
        let cfg = IndexConfig {
            ignore: vec!["vendor/**".into(), "generated/**".into()],
            watch: true,
            auto_resolve: false,
            ..Default::default()
        };
        assert!(is_ignored("vendor/foo/bar.py", &cfg));
        assert!(is_ignored("generated/x.ts", &cfg));
        assert!(!is_ignored("src/main.py", &cfg));
        assert!(is_ignored(".scc/data.db", &cfg));
    }

    #[test]
    // trace:v1 id=test.scc.scan.default-ignore-skips-tool-dirs work=WORK-SI-Z1KJWXDQ satisfies=REQ-SI-503JSBGP exercises=impl.history-retention-config-struct
    fn default_ignore_skips_tool_dirs() {
        // Tool working dirs (.bughunt cache/venvs/generated, .bugcorpus)
        // are tool exhaust, never system facts — same class as target/,
        // dist/, node_modules/. The user's scan showed 366 .bughunt/
        // files indexed that were all cache/venv/generated noise.
        let cfg = crate::config::IndexConfig::default();
        assert!(is_ignored(".bughunt/cache/mypy/x.py", &cfg));
        assert!(is_ignored(".bughunt/runtime/pysa-venv/y.py", &cfg));
        assert!(is_ignored(".bughunt/generated/z.py", &cfg));
        assert!(is_ignored(".bugcorpus/finding.json", &cfg));
        assert!(!is_ignored("src/main.py", &cfg));
    }

    #[test]
    // trace:v1 id=test.scc.scan.default-ignore-skips-os-metadata verifies=REQ-SI-NX53P4B7
    fn default_ignore_skips_os_metadata() {
        // macOS/Windows metadata must never enter the inventory: Finder
        // mutates .DS_Store spontaneously, which would otherwise flake
        // freshness (a file the user never touched reads as changed).
        let cfg = IndexConfig::default();
        assert!(is_ignored(".DS_Store", &cfg));
        assert!(is_ignored("services/.DS_Store", &cfg));
        assert!(is_ignored("Thumbs.db", &cfg));
        assert!(!is_ignored("services/app.py", &cfg));
    }

    #[test]
    // trace:v1 id=test.scc.scan.dotfile-ignores-do-not-prune-dirs verifies=REQ-SI-NX53P4B7 exercises=impl.crates-scc-indexer-src-scan.scan-repo-with-stats
    fn dotfile_ignores_do_not_prune_subdirs() {
        // `**/.*` must ignore dotfiles without pruning every directory:
        // the descent probe must not match dotfile patterns (mockingbird
        // indexed 28 root files instead of ~800).
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.py"), "def main(): pass\n").unwrap();
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::write(root.join("docs/guide.md"), "# g\n").unwrap();
        let cfg = IndexConfig {
            ignore: vec!["**/.*".into()],
            watch: true,
            auto_resolve: false,
            ..Default::default()
        };
        let files = scan_repo(root, &cfg).unwrap();
        let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
        assert!(paths.contains(&"src/main.py"), "got {paths:?}");
        assert!(paths.contains(&"docs/guide.md"), "got {paths:?}");
        // ...while a real dir glob still prunes descent.
        let cfg2 = IndexConfig {
            ignore: vec!["docs/**".into()],
            watch: true,
            auto_resolve: false,
            ..Default::default()
        };
        let files2 = scan_repo(root, &cfg2).unwrap();
        let paths2: Vec<&str> = files2.iter().map(|f| f.path.as_str()).collect();
        assert!(paths2.contains(&"src/main.py"), "got {paths2:?}");
        assert!(
            !paths2.iter().any(|p| p.starts_with("docs/")),
            "got {paths2:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.scan.explain-names-rule-per-path verifies=REQ-SI-NX53P4B7 exercises=impl.crates-scc-indexer-src-scan.explain-scan
    fn explain_names_rule_per_path() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.py"), "def main(): pass\n").unwrap();
        std::fs::create_dir_all(root.join("vendor")).unwrap();
        std::fs::write(root.join("vendor/dep.py"), "x = 1\n").unwrap();
        std::fs::write(root.join("notes.xyz"), "???\n").unwrap();
        let cfg = IndexConfig {
            ignore: vec!["vendor/**".into()],
            watch: true,
            auto_resolve: false,
            ..Default::default()
        };
        assert_eq!(
            matching_ignore_pattern("vendor/dep.py", &cfg.ignore),
            Some("vendor/**")
        );
        assert_eq!(matching_ignore_pattern("src/main.py", &cfg.ignore), None);
        let exp = explain_scan(root, &cfg).unwrap();
        assert!(exp.indexed.iter().any(|f| f.path == "src/main.py"));
        let v = exp
            .skipped
            .iter()
            .find(|s| s.path == "vendor/dep.py")
            .expect("vendor skipped");
        assert_eq!(v.reason, "ignored");
        assert_eq!(v.rule.as_deref(), Some("vendor/**"));
        let u = exp
            .skipped
            .iter()
            .find(|s| s.path == "notes.xyz")
            .expect("xyz skipped");
        assert_eq!(u.reason, "unsupported");
    }

    #[test]
    // trace:v1 id=test.scc.scan.security-option-like-paths work=WORK-SI-MMMJA4G6 verifies=REQ-SI-NX53P4B7 exercises=impl.crates-scc-indexer-src-scan.explain-scan
    fn security_explain_scan_handles_option_like_paths() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let init = std::process::Command::new("git")
            .arg("init")
            .arg("-q")
            .arg(root)
            .status();
        if init.map(|s| !s.success()).unwrap_or(true) {
            eprintln!("git unavailable — skipping");
            return;
        }
        std::fs::write(root.join(".gitignore"), "-ignored.py\n").unwrap();
        std::fs::write(root.join("-ignored.py"), "x = 1\n").unwrap();
        std::fs::write(root.join("kept.py"), "x = 1\n").unwrap();
        let exp = explain_scan(root, &IndexConfig::default()).unwrap();
        assert!(exp.indexed.iter().any(|f| f.path == "kept.py"));
        let skipped = exp
            .skipped
            .iter()
            .find(|s| s.path == "-ignored.py")
            .expect("option-like path must be skipped as gitignored");
        assert_eq!(skipped.reason, "gitignored");
    }

    #[test]
    fn scan_respects_gitignore() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.py"), "def main(): pass\n").unwrap();
        std::fs::write(root.join(".gitignore"), "ignored.py\n").unwrap();
        std::fs::write(root.join("ignored.py"), "x = 1\n").unwrap();
        std::fs::create_dir_all(root.join("node_modules")).unwrap();
        std::fs::write(root.join("node_modules/dep.js"), "//x\n").unwrap();
        let cfg = IndexConfig::default();
        let files = scan_repo(root, &cfg).unwrap();
        let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
        assert!(paths.contains(&"src/main.py"));
        assert!(!paths.contains(&"ignored.py"));
        assert!(!paths.iter().any(|p| p.contains("node_modules")));
    }

    #[test]
    // trace:v1 id=test.scc.scan.issue65-test-extensions verifies=REQ-SI-NX53P4B7 exercises=impl.crates-scc-indexer-src-scan.scan-repo-with-stats
    fn issue65_scan_classifies_new_test_extensions() {
        for p in [
            "src/app.test.mts",
            "src/app.spec.cts",
            "src/app.test.jsx",
            "src/app.spec.mjs",
            "src/app.test.cjs",
            "src/test_service.pyi",
            "src/service_test.pyi",
        ] {
            assert_eq!(
                classify(Path::new(p)).unwrap().1,
                FileKind::Test,
                "{p} must classify as test"
            );
        }
    }
}
