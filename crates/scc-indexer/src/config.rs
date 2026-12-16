//! SCC configuration (`config.yaml` + `.scc/config.yaml`), per
//! docs/DEPLOYMENT_AND_INFRA.md and docs/config.example.yaml.

use globset::{Glob, GlobMatcher};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
// trace:exempt reason=internal-detail
pub struct Config {
    pub schema: u32,
    pub index: IndexConfig,
    pub history: HistoryConfig,
    pub languages: LanguagesConfig,
    pub context: ContextConfig,
    pub inference: InferenceConfig,
    pub runtime: RuntimeConfig,
    pub integrations: IntegrationsConfig,
    #[serde(default)]
    pub plugins: PluginsConfig,
    pub security: SecurityConfig,
    pub repository: RepositoryConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
#[derive(Default)]
// trace:exempt reason=internal-detail
pub struct RepositoryConfig {
    /// Explicit stable repository id. Overrides remote-derived and
    /// basename identity for this checkout (mission §XIV).
    pub id: Option<String>,
}


#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
// trace:exempt reason=internal-detail
pub struct IndexConfig {
    /// Additional ignore patterns, layered on top of the builtin set (see
    /// [`builtin_ignore`]) unless `ignore_builtin` is false.
    pub ignore: Vec<String>,
    /// Patterns dropped from the builtin set — the opt-back-in knob for
    /// harness/build dirs the builtin policy ignores (e.g. `.omp/**`).
    pub ignore_remove: Vec<String>,
    /// Apply the builtin ignore set. Default true; false restores the legacy
    /// exact-list behavior where `ignore` is the whole set.
    pub ignore_builtin: bool,
    pub watch: bool,
    /// Run the language-aware semantic backends (pyright, tsserver) after
    /// every index, before the derived layer compiles (Wave 4 §24).
    pub auto_resolve: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
// trace:v1 id=impl.history-retention-config-struct work=WORK-SI-Z1KJWXDQ satisfies=REQ-SI-503JSBGP
pub struct HistoryConfig {
    /// Bound on retained graph revisions (issue #16): after recording a
    /// revision, rows below `MAX(rev) - max_revisions` are deleted from
    /// `revision_members` + `graph_revisions`. Watch-mode repos append one
    /// full row-set per index; without a bound the DB grows without limit
    /// (8.3M rows / 4.7GB observed). Default 50.
    pub max_revisions: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
// trace:exempt reason=internal-detail
pub struct LanguagesConfig {
    pub typescript: bool,
    pub python: bool,
    pub go: bool,
    pub rust: bool,
    pub java: bool,
    pub c: bool,
    pub cpp: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
// trace:exempt reason=internal-detail
pub struct ContextConfig {
    pub startup_tokens: usize,
    pub task_tokens: usize,
    pub include_low_confidence_inference: bool,
    /// Full System Atlas token budget (agent startup architecture, 15–20k
    /// default; small repos naturally produce less).
    pub atlas_tokens: usize,
    /// Hard budget for on-demand detail packs (component/flow/impact/
    /// verify). Default 6000 (~30% of a default 20k startup total).
    pub detail_tokens: usize,
    /// UserPromptSubmit behavior: `false` (default) injects nothing — the
    /// atlas is already in context and the agent calls SCC on demand;
    /// `true` injects a small task focus (<= 1500 tokens) for
    /// repository-changing prompts.
    pub inject_task_focus: bool,
    /// Snapcompact-style bitmap export (`scc snap`): render the repo map
    /// as a dense PNG for vision-capable models. Default false — text
    /// packs remain the verified ceiling; the bitmap is an experiment
    /// hatch (SPEC-SCC-VIEWER §3), never a silent carrier switch.
    pub snap_enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
// trace:exempt reason=internal-detail
pub struct InferenceConfig {
    pub enabled: bool,
    /// ollama | openai | endpoint (any OpenAI-compatible API)
    pub provider: String,
    /// Embedding model name (ollama: nomic-embed-text / all-minilm; openai:
    /// text-embedding-3-small; endpoint: provider-specific).
    pub embedding_model: String,
    /// Separate rerank model (cross-encoder style). Empty = no reranking.
    /// Only providers exposing a Cohere/Jina-style `/rerank` endpoint use it.
    pub rerank_model: String,
    /// Base URL of an OpenAI-compatible API. Defaults per provider:
    /// ollama -> http://127.0.0.1:11434/v1, openai -> https://api.openai.com/v1.
    pub base_url: String,
    /// Environment variable name holding the API key (never stored in config
    /// or the database; empty for local providers).
    pub api_key_env: String,
}

// trace:exempt reason=internal-detail
impl Default for InferenceConfig {
    // trace:exempt reason=internal-detail
    fn default() -> Self {
        InferenceConfig {
            enabled: false,
            provider: "local".into(),
            embedding_model: "nomic-embed-text".into(),
            rerank_model: String::new(),
            base_url: String::new(),
            api_key_env: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
// trace:exempt reason=internal-detail
pub struct RuntimeConfig {
    pub opentelemetry: OtelConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
#[derive(Default)]
// trace:exempt reason=internal-detail
pub struct OtelConfig {
    pub enabled: bool,
}


#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
// trace:exempt reason=internal-detail
pub struct PluginsConfig {
    #[serde(default)]
    pub enabled: Vec<String>,
    #[serde(default)]
    pub config: std::collections::BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    pub grants: std::collections::BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
// trace:exempt reason=internal-detail
pub struct IntegrationsConfig {
    pub serena: bool,
    pub beads: bool,
    pub hindsight: bool,
    pub gitnexus: bool,
    pub narsil: bool,
    /// Command line launching the Context7 MCP server (argv-split, no shell).
    /// Empty = disabled.
    pub context7_command: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
// trace:exempt reason=internal-detail
pub struct SecurityConfig {
    pub allow_remote_models: bool,
    pub listen: String,
}

// trace:exempt reason=internal-detail
impl Default for Config {
    // trace:exempt reason=internal-detail
    fn default() -> Self {
        Config {
            schema: 1,
            index: IndexConfig::default(),
            history: HistoryConfig::default(),
            languages: LanguagesConfig::default(),
            context: ContextConfig::default(),
            inference: InferenceConfig::default(),
            runtime: RuntimeConfig::default(),
            integrations: IntegrationsConfig::default(),
            plugins: PluginsConfig::default(),
            security: SecurityConfig::default(),
            repository: RepositoryConfig::default(),
        }
    }
}

// trace:exempt reason=internal-detail
impl Default for HistoryConfig {
    // trace:exempt reason=internal-detail
    fn default() -> Self {
        HistoryConfig { max_revisions: 50 }
    }
}

// trace:exempt reason=internal-detail
impl Default for IndexConfig {
    // trace:exempt reason=internal-detail
    fn default() -> Self {
        IndexConfig {
            ignore: Vec::new(),
            ignore_remove: Vec::new(),
            ignore_builtin: true,
            watch: true,
            auto_resolve: false,
        }
    }
}

/// Builtin ignore patterns: VCS internals, agent-harness dirs, dependency and
/// build trees, caches, and OS metadata. Applied on top of (not instead of)
/// `index.ignore` unless `index.ignore_builtin: false`; `index.ignore_remove`
/// opts an individual builtin back in. Kept out of the serialized default so a
/// stored config never freezes the builtin policy of the day (#21).
pub fn builtin_ignore() -> Vec<String> {
    vec![
        ".git/**".into(),
        ".bughunt/**".into(),
        ".bugcorpus/**".into(),
        // Agent-harness dirs: per-invocation config, not product
        // code. Explicit list, NOT blanket `.*` — `.github/`
        // (CI), `.vscode/` (debug), `.env*`, `.gitignore` stay
        // indexed. Opt back in per-repo via `index.ignore_remove`
        // in .scc/config.yaml.
        ".omp/**".into(),
        ".claude/**".into(),
        ".agents/**".into(),
        ".codex/**".into(),
        ".cursor/**".into(),
        ".windsurf/**".into(),
        ".opencode/**".into(),
        ".hermes/**".into(),
        ".pi/**".into(),
        "vendor/**".into(),
        "generated/**".into(),
        // JS/TS (github/gitignore Node): deps, caches, builds.
        "node_modules/**".into(),
        "bower_components/**".into(),
        ".npm/**".into(),
        ".yarn/**".into(),
        ".pnpm-store/**".into(),
        ".next/**".into(),
        ".nuxt/**".into(),
        ".parcel-cache/**".into(),
        ".turbo/**".into(),
        ".svelte-kit/**".into(),
        ".astro/**".into(),
        ".docusaurus/**".into(),
        "*.tsbuildinfo".into(),
        "*.tgz".into(),
        // Python (github/gitignore Python): bytecode, venvs,
        // packaging, test caches. NOTE: `uv.lock`/`*.lock` stay
        // indexed elsewhere; lockfiles are dependency facts.
        "__pycache__/**".into(),
        "*.py[codz]".into(),
        ".venv/**".into(),
        "venv/**".into(),
        "env/**".into(),
        ".tox/**".into(),
        ".nox/**".into(),
        ".pytest_cache/**".into(),
        ".hypothesis/**".into(),
        ".mypy_cache/**".into(),
        ".ruff_cache/**".into(),
        "*.egg-info/**".into(),
        ".eggs/**".into(),
        ".ipynb_checkpoints/**".into(),
        // Rust (github/gitignore Rust): build output, backups.
        "target/**".into(),
        "debug/**".into(),
        "**/*.rs.bk".into(),
        "*.pdb".into(),
        // Go (github/gitignore Go): binaries, test artifacts.
        "*.exe".into(),
        "*.test".into(),
        "*.out".into(),
        "coverage.*".into(),
        // Java (github/gitignore Java): compiled + packages.
        "*.class".into(),
        "*.jar".into(),
        "*.war".into(),
        "*.ear".into(),
        // OS (github/gitignore Global/macOS): Finder/Spotlight.
        "**/.DS_Store".into(),
        "**/._*".into(),
        "**/.Spotlight-V100".into(),
        "**/.Trashes".into(),
        "Thumbs.db".into(),
        "**/Thumbs.db".into(),
        // Builds, bundles, maps, coverage, caches.
        "dist/**".into(),
        "build/**".into(),
        "out/**".into(),
        "coverage/**".into(),
        "*.lcov".into(),
        ".cache/**".into(),
        "*.min.js".into(),
        "*.map".into(),
        "*.log".into(),
    ]
}

// trace:exempt reason=internal-detail
impl Default for LanguagesConfig {
    // trace:exempt reason=internal-detail
    fn default() -> Self {
        LanguagesConfig {
            typescript: true,
            python: true,
            go: true,
            rust: true,
            java: true,
            c: true,
            cpp: true,
        }
    }
}

// trace:exempt reason=internal-detail
impl Default for ContextConfig {
    // trace:exempt reason=internal-detail
    fn default() -> Self {
        ContextConfig {
            startup_tokens: 6000,
            task_tokens: 10000,
            include_low_confidence_inference: false,
            atlas_tokens: 15000,
            detail_tokens: 6000,
            inject_task_focus: false,
            snap_enabled: false,
        }
    }
}

// trace:exempt reason=internal-detail
impl Default for RuntimeConfig {
    // trace:exempt reason=internal-detail
    fn default() -> Self {
        RuntimeConfig { opentelemetry: OtelConfig { enabled: false } }
    }
}

// trace:exempt reason=internal-detail
impl Default for IntegrationsConfig {
    // trace:exempt reason=internal-detail
    fn default() -> Self {
        IntegrationsConfig {
            serena: true,
            beads: false,
            hindsight: false,
            gitnexus: false,
            narsil: false,
            context7_command: String::new(),
        }
    }
}

// trace:exempt reason=internal-detail
impl Default for SecurityConfig {
    // trace:exempt reason=internal-detail
    fn default() -> Self {
        SecurityConfig {
            allow_remote_models: false,
            listen: "127.0.0.1:7777".into(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
// trace:exempt reason=internal-detail
pub enum ConfigError {
    #[error("cannot read {path}: {source}")]
    Io {
        path: std::path::PathBuf,
        source: std::io::Error,
    },
    #[error("invalid config yaml: {0}")]
    Yaml(#[from] serde_yaml::Error),
}

// trace:exempt reason=internal-detail
impl Config {
    // trace:exempt reason=internal-detail
    pub fn load(path: &std::path::Path) -> Result<Config, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let cfg: Config = serde_yaml::from_str(&text)?;
        Ok(cfg)
    }

    // trace:exempt reason=internal-detail
    pub fn default_yaml() -> String {
        serde_yaml::to_string(&Config::default()).unwrap()
    }

    // trace:v1 id=impl.scc-config-cfamily-languages work=WORK-phase-30-of-scc-x-ripwire-lessons-absorb-c-and-c-extractors-with-path satisfies=REQ-implement-phase-30-of-scc-x-ripwire-lessons-absorb-c-and-c-extracto implements=PLAN-phase-30-of-scc-x-ripwire-lessons-absorb-c-and-c-extractors-with-path
    pub fn language_enabled(&self, lang: crate::scan::Language) -> bool {
        match lang {
            crate::scan::Language::Python => self.languages.python,
            crate::scan::Language::TypeScript | crate::scan::Language::JavaScript => {
                self.languages.typescript
            }
            crate::scan::Language::Go => self.languages.go,
            crate::scan::Language::Rust => self.languages.rust,
            crate::scan::Language::Java => self.languages.java,
            crate::scan::Language::C => self.languages.c,
            crate::scan::Language::Cpp => self.languages.cpp,
            _ => true, // config/infra/docs always processed
        }
    }
}

// trace:exempt reason=internal-detail
impl IndexConfig {
    /// Effective ignore patterns: builtins (unless `ignore_builtin` is
    /// false), minus `ignore_remove`, plus `ignore` — order-preserving and
    /// deduped. A stored config's `ignore` is an addition, never a snapshot of
    /// the builtin policy at the time it was written (#21).
    pub fn effective_ignore(&self) -> Vec<String> {
        let mut out: Vec<String> = if self.ignore_builtin {
            builtin_ignore()
        } else {
            Vec::new()
        };
        let removed: std::collections::HashSet<&str> =
            self.ignore_remove.iter().map(String::as_str).collect();
        out.retain(|p| !removed.contains(p.as_str()));
        out.extend(self.ignore.iter().cloned());
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        out.retain(|p| seen.insert(p.clone()));
        out
    }

    // trace:exempt reason=internal-detail
    pub fn compile_ignore(&self) -> Vec<GlobMatcher> {
        self.effective_ignore()
            .iter()
            .filter_map(|p| Glob::new(p).ok().map(|g| g.compile_matcher()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    // trace:exempt reason=unit-test
    fn default_config_roundtrip() {
        let cfg = Config::default();
        let yaml = serde_yaml::to_string(&cfg).unwrap();
        let back: Config = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(back.context.task_tokens, 10000);
        assert_eq!(back.security.listen, "127.0.0.1:7777");
        assert!(back.index.effective_ignore().len() >= 5);
        assert!(!back.context.snap_enabled, "snap bitmap stays default-off");
    }

    #[test]
    // trace:exempt reason=unit-test
    fn parses_example_config() {
        let text = r#"
schema: 1
index:
  ignore:
    - vendor/**
  watch: true
languages:
  typescript: true
  python: true
context:
  startup_tokens: 6000
  task_tokens: 10000
security:
  listen: 127.0.0.1:7777
"#;
        let cfg: Config = serde_yaml::from_str(text).unwrap();
        assert_eq!(cfg.index.ignore, vec!["vendor/**"]);
        assert_eq!(cfg.context.startup_tokens, 6000);
    }

    #[test]
    fn stored_ignore_inherits_builtins_and_opts_out() {
        // #21: a config written before new builtins existed must not freeze
        // the old policy — `ignore` is additive on the builtin set.
        let cfg: Config =
            serde_yaml::from_str("schema: 1\nindex:\n  ignore:\n    - vendor/**\n").unwrap();
        let eff = cfg.index.effective_ignore();
        assert!(
            eff.iter().any(|p| p == ".omp/**"),
            "new builtins apply: {eff:?}"
        );
        // `ignore_remove` opts a single builtin back in.
        let removed: Config = serde_yaml::from_str("index:\n  ignore_remove: [.omp/**]\n").unwrap();
        assert!(!removed
            .index
            .effective_ignore()
            .iter()
            .any(|p| p == ".omp/**"));
        // `ignore_builtin: false` restores the legacy exact-list behavior.
        let legacy: Config =
            serde_yaml::from_str("index:\n  ignore_builtin: false\n  ignore: [vendor/**]\n")
                .unwrap();
        assert_eq!(
            legacy.index.effective_ignore(),
            vec!["vendor/**".to_string()]
        );
    }
}
