//! Stable SCC plugin contracts (spec sections 15-16, 21, 31).
//!
//! Plugins depend on THIS crate only — never on `scc-engine` or `scc-cli`.
//! Manifests are `scc-plugin.toml`; the process-plugin wire protocol is
//! plain JSON over stdio using [`PluginRequest`]/[`PluginResponse`].

use serde::{Deserialize, Serialize};

// trace:exempt reason=internal-detail
pub const PLUGIN_API_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
// trace:exempt reason=internal-detail
pub enum Permission {
    #[serde(rename = "repo.read")]
    RepoRead,
    #[serde(rename = "graph.read")]
    GraphRead,
    #[serde(rename = "graph.contribute")]
    GraphContribute,
    #[serde(rename = "evidence.contribute")]
    EvidenceContribute,
    #[serde(rename = "state.read")]
    StateRead,
    #[serde(rename = "state.write")]
    StateWrite,
    #[serde(rename = "network")]
    Network,
    #[serde(rename = "subprocess")]
    Subprocess,
}

// trace:exempt reason=internal-detail
impl Permission {
// trace:exempt reason=internal-detail
    pub fn as_str(&self) -> &'static str {
        match self {
            Permission::RepoRead => "repo.read",
            Permission::GraphRead => "graph.read",
            Permission::GraphContribute => "graph.contribute",
            Permission::EvidenceContribute => "evidence.contribute",
            Permission::StateRead => "state.read",
            Permission::StateWrite => "state.write",
            Permission::Network => "network",
            Permission::Subprocess => "subprocess",
        }
    }

    /// Parse a project-config grant name. Unknown names are an `Err` —
    /// callers must surface it (diagnostic or hard error), never silently
    /// narrow the grant set (a typo'd permission must not read as "deny").
    // trace:exempt reason=internal-detail
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "repo.read" => Ok(Permission::RepoRead),
            "graph.read" => Ok(Permission::GraphRead),
            "graph.contribute" => Ok(Permission::GraphContribute),
            "evidence.contribute" => Ok(Permission::EvidenceContribute),
            "state.read" => Ok(Permission::StateRead),
            "state.write" => Ok(Permission::StateWrite),
            "network" => Ok(Permission::Network),
            "subprocess" => Ok(Permission::Subprocess),
            other => Err(format!(
                "unknown permission '{other}' (known: repo.read, graph.read, graph.contribute, evidence.contribute, state.read, state.write, network, subprocess)"
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
// trace:v1 id=impl.crates-scc-plugin-api-src-lib.plugin-manifest work=WORK-SI-MMMJA4G6 implements=PLAN-SI-SYKFPBEC
pub struct PluginManifest {
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default = "default_api")]
    pub api: String,
    #[serde(default)]
    pub operations: Vec<String>,
    #[serde(default)]
    pub permissions: Vec<Permission>,
    #[serde(default = "default_timeout")]
    pub timeout_ms: u64,
    #[serde(default = "default_policy")]
    pub failure_policy: String,
    #[serde(default = "default_true")]
    pub deterministic: bool,
    #[serde(skip)]
    pub command: Vec<String>,
    #[serde(default = "default_runtime")]
    pub runtime: PluginRuntime,
    /// Declared extension registrations (spec §17): (extension-type, id,
    /// priority, after, before). Process plugins declare these in
    /// `[extensions] "rank-feature:acme.id" = {priority=10, after=[...]}`.
    #[serde(default)]
    pub extensions: Vec<ExtensionRegistration>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
// trace:exempt reason=internal-detail
pub struct ExtensionRegistration {
    #[serde(rename = "type")]
    pub extension_type: String,
    pub id: String,
    #[serde(default)]
    pub priority: i32,
    #[serde(default)]
    pub after: Vec<String>,
    #[serde(default)]
    pub before: Vec<String>,
}

// trace:exempt reason=internal-detail
impl ExtensionRegistration {
    /// Canonical id `type:id` (e.g. `rank-feature:acme.risk`).
// trace:exempt reason=internal-detail
    pub fn canonical_id(&self) -> String { format!("{}:{}", self.extension_type, self.id) }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
// trace:exempt reason=internal-detail
pub enum PluginRuntime {
    /// External process over stdio (spec §15). The only supported runtime
    /// today; `command` carries the argv.
    #[default]
    Process,
    /// WASM Component Model (spec §14): declared via the checked-in WIT.
    /// Loading is a loud `UnsupportedRuntime` diagnostic until the wasmtime
    /// host lands — never silent misloading.
    Wasm,
}

// trace:exempt reason=internal-detail
fn default_runtime() -> PluginRuntime { PluginRuntime::Process }

// trace:exempt reason=internal-detail
fn default_api() -> String { "1".into() }
// trace:exempt reason=internal-detail
fn default_timeout() -> u64 { 5000 }
// trace:exempt reason=internal-detail
fn default_policy() -> String { "warn".into() }
// trace:exempt reason=internal-detail
fn default_true() -> bool { true }

// trace:exempt reason=internal-detail
#[derive(Debug, Default, Deserialize)]
struct ManifestDoc {
    #[serde(default)]
    plugin: PluginSection,
    #[serde(default)]
    runtime: Option<RuntimeField>,
    #[serde(default)]
    permissions: std::collections::BTreeMap<String, bool>,
    #[serde(default)]
    extensions: std::collections::BTreeMap<String, ExtensionValue>,
}

// trace:exempt reason=internal-detail
#[derive(Debug, Default, Deserialize)]
struct PluginSection {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    version: String,
    #[serde(default = "default_api")]
    api: String,
    #[serde(default)]
    operations: Vec<String>,
    #[serde(default = "default_timeout")]
    timeout_ms: u64,
    #[serde(default = "default_policy")]
    failure_policy: String,
    #[serde(default = "default_true")]
    deterministic: bool,
    #[serde(default)]
    runtime: Option<PluginRuntime>,
    #[serde(default)]
    permissions: Option<Vec<Permission>>,
}

// trace:exempt reason=internal-detail
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RuntimeField {
    Kind(PluginRuntime),
    Section(RuntimeSection),
}

// trace:exempt reason=internal-detail
#[derive(Debug, Default, Deserialize)]
struct RuntimeSection {
    #[serde(default)]
    command: Vec<String>,
    #[serde(default, rename = "type")]
    kind: Option<PluginRuntime>,
}

// trace:exempt reason=internal-detail
#[derive(Debug, Default, Deserialize)]
struct ExtensionValue {
    #[serde(default)]
    priority: i32,
    #[serde(default)]
    after: Vec<String>,
    #[serde(default)]
    before: Vec<String>,
}

/// Map a manifest permission flag name to its [`Permission`]. Accepts the
/// documented snake_case manifest keys and the canonical dotted names.
// trace:exempt reason=internal-detail
fn manifest_permission(key: &str) -> Option<Permission> {
    match key {
        "repo_read" => Some(Permission::RepoRead),
        "graph_read" => Some(Permission::GraphRead),
        "graph_contribute" => Some(Permission::GraphContribute),
        "evidence_contribute" => Some(Permission::EvidenceContribute),
        "state_read" => Some(Permission::StateRead),
        "state_write" => Some(Permission::StateWrite),
        "network" => Some(Permission::Network),
        "subprocess" => Some(Permission::Subprocess),
        other => Permission::parse(other).ok(),
    }
}

// trace:v1 id=impl.crates-scc-plugin-api-src-lib.plugin-manifest-extension work=WORK-SI-MMMJA4G6 implements=PLAN-SI-SYKFPBEC
fn parse_extensions(
    entries: std::collections::BTreeMap<String, ExtensionValue>,
) -> Result<Vec<ExtensionRegistration>, String> {
    let mut extensions = Vec::new();
    for (key, ext) in entries {
        let (extension_type, id) = key
            .split_once(':')
            .ok_or_else(|| format!("bad extension key {key:?} (want \"type:id\")"))?;
        let (extension_type, id) = (extension_type.trim(), id.trim());
        if extension_type.is_empty() || id.is_empty() {
            return Err(format!("bad extension key {key:?}"));
        }
        extensions.push(ExtensionRegistration {
            extension_type: extension_type.to_string(),
            id: id.to_string(),
            priority: ext.priority,
            after: ext.after,
            before: ext.before,
        });
    }
    Ok(extensions)
}

impl PluginManifest {
// trace:exempt reason=internal-detail
    pub fn from_toml(text: &str) -> Result<Self, String> {
        let doc: ManifestDoc = toml::from_str(text).map_err(|e| format!("invalid manifest TOML: {e}"))?;
        let p = doc.plugin;
        let mut runtime = PluginRuntime::Process;
        if let Some(r) = p.runtime {
            runtime = r;
        }
        let mut command = Vec::new();
        if let Some(r) = doc.runtime {
            match r {
                RuntimeField::Kind(kind) => runtime = kind,
                RuntimeField::Section(section) => {
                    if let Some(kind) = section.kind {
                        runtime = kind;
                    }
                    command = section.command;
                }
            }
        }
        let mut permissions: Vec<Permission> = Vec::new();
        if let Some(declared) = p.permissions {
            for perm in declared {
                if !permissions.contains(&perm) {
                    permissions.push(perm);
                }
            }
        }
        for (key, enabled) in doc.permissions {
            if !enabled {
                continue;
            }
            let perm = manifest_permission(&key)
                .ok_or_else(|| format!("unknown permission '{key}'"))?;
            if !permissions.contains(&perm) {
                permissions.push(perm);
            }
        }
        let extensions = parse_extensions(doc.extensions)?;
        let m = PluginManifest {
            id: p.id,
            name: p.name,
            version: p.version,
            api: p.api,
            operations: p.operations,
            permissions,
            timeout_ms: p.timeout_ms,
            failure_policy: p.failure_policy,
            deterministic: p.deterministic,
            command,
            runtime,
            extensions,
        };
        if m.id.is_empty() {
            return Err("missing plugin.id".into());
        }
        if m.runtime == PluginRuntime::Process && m.command.is_empty() {
            return Err("missing runtime.command".into());
        }
        Ok(m)
    }

    /// Compatibility check (spec 41): never "try it and see whether it crashes".
// trace:exempt reason=internal-detail
    pub fn check_api_compatible(&self) -> Result<(), String> {
        let major = self.api.split('.').next().unwrap_or("");
        if major == "1" || self.api == "1" { Ok(()) } else {
            Err(format!("plugin '{}' requires plugin API {}, host provides {}", self.id, self.api, PLUGIN_API_VERSION))
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
// trace:exempt reason=internal-detail
pub struct PluginRequest {
    pub operation: String,
    pub input: serde_json::Value,
    pub config: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
// trace:exempt reason=internal-detail
pub struct PluginResponse {
    #[serde(default)]
    pub output: serde_json::Value,
    #[serde(default)]
    pub error: Option<String>,
}

/// WIT interface definition for the WASM Component Model host (spec §14).
/// Checked in as the versioned ABI contract: any runtime implementing this
/// world (wasmtime-based or otherwise) hosts `scc-plugin.wit` plugins.
/// The JSON shapes (`PluginRequest`/`PluginResponse`) are identical to the
/// process-plugin wire protocol, so a plugin written against these schemas
/// runs on either runtime unchanged.
// trace:exempt reason=internal-detail
pub const PLUGIN_WIT: &str = include_str!("plugin.wit");

#[cfg(test)]
mod tests {
    #[test]
// trace:exempt reason=unit-test
    fn manifest_parses() {
        let m = super::PluginManifest::from_toml("[plugin]\nid = \"acme.demo\"\noperations = [\"acme.echo\"]\n[runtime]\ncommand = [\"python3\", \"p.py\"]\n[permissions]\nrepo_read = true\n").unwrap();
        assert_eq!(m.id, "acme.demo");
        assert_eq!(m.command, vec!["python3", "p.py"]);
        assert!(m.check_api_compatible().is_ok());
    }

    #[test]
// trace:exempt reason=unit-test
    fn incompatible_api_rejected() {
        let m = super::PluginManifest::from_toml("[plugin]\nid = \"x\"\napi = \"2\"\n[runtime]\ncommand = [\"a\"]\n").unwrap();
        assert!(m.check_api_compatible().is_err());
    }

    #[test]
// trace:exempt reason=unit-test
    fn extensions_parse_with_ordering() {
        let m = super::PluginManifest::from_toml("[plugin]\nid = \"x\"\n[runtime]\ncommand = [\"a\"]\n[extensions]\n\"rank-feature:acme.risk\" = {priority=10, after=[\"core.lex\"], before=[]}\n").unwrap();
        assert_eq!(m.extensions.len(), 1);
        let e = &m.extensions[0];
        assert_eq!(e.canonical_id(), "rank-feature:acme.risk");
        assert_eq!(e.priority, 10);
        assert_eq!(e.after, vec!["core.lex"]);
    }

    #[test]
// trace:exempt reason=unit-test
    fn manifest_parses_multi_entry_orderings_and_quoted_commands() {
        let m = super::PluginManifest::from_toml(
            "[plugin]\nid = \"x\"\nname = \"X\"\nversion = \"1\"\napi = \"1\"\noperations = [\"x.op\"]\n[runtime]\ncommand = [\"sh\", \"-c\", \"printf a,b # literal\"]\n[extensions]\n\"rank-feature:x.f\" = {priority=5, after=[\"a:1\", \"a:2\"], before=[\"b:1\"]}\n",
        )
        .unwrap();
        assert_eq!(m.command, vec!["sh", "-c", "printf a,b # literal"]);
        assert_eq!(m.extensions.len(), 1);
        assert_eq!(m.extensions[0].after, vec!["a:1", "a:2"]);
        assert_eq!(m.extensions[0].before, vec!["b:1"]);
    }

    #[test]
// trace:exempt reason=unit-test
    fn wasm_manifest_needs_no_command() {
        let m = super::PluginManifest::from_toml(
            "[plugin]\nid = \"x\"\nname = \"X\"\nversion = \"1\"\napi = \"1\"\n[runtime]\ntype = \"wasm\"\n",
        )
        .unwrap();
        assert_eq!(m.runtime, super::PluginRuntime::Wasm);
    }

    #[test]
// trace:exempt reason=unit-test
    fn permission_serde_matches_parse_names() {
        for p in [
            super::Permission::RepoRead,
            super::Permission::GraphRead,
            super::Permission::GraphContribute,
            super::Permission::EvidenceContribute,
            super::Permission::StateRead,
            super::Permission::StateWrite,
            super::Permission::Network,
            super::Permission::Subprocess,
        ] {
            let json = serde_json::to_string(&p).unwrap();
            assert_eq!(json, format!("\"{}\"", p.as_str()));
            let round: super::Permission = serde_json::from_str(&json).unwrap();
            assert_eq!(round, p);
            assert_eq!(super::Permission::parse(&json.trim_matches('"')).unwrap(), p);
        }
    }

    #[test]
// trace:exempt reason=unit-test
    fn unknown_enabled_permission_is_rejected() {
        let err = super::PluginManifest::from_toml(
            "[plugin]\nid = \"x\"\n[runtime]\ncommand = [\"a\"]\n[permissions]\nrepo_rade = true\n",
        )
        .unwrap_err();
        assert!(err.contains("unknown permission"), "{err}");
    }

    #[test]
// trace:exempt reason=unit-test
    fn wit_contract_declares_plugin_world() {
        // The checked-in WIT is the versioned ABI: world, host imports,
        // and the three plugin exports must all be present.
        assert!(super::PLUGIN_WIT.contains("world scc-plugin"));
        assert!(super::PLUGIN_WIT.contains("invoke-hook"));
        assert!(super::PLUGIN_WIT.contains("manifest: func()"));
        assert!(super::PLUGIN_WIT.contains("register: func()"));
    }
}

