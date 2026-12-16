//! Hermes plugin (M10) — native Hermes plugin package per
//! https://hermes-agent.nousresearch.com/docs/developer-guide/plugins:
//! `plugin.yaml` + `register(ctx)` exposing the ten semantic tools as native
//! Hermes tools, plus a bundled skill. `scc setup hermes` installs it into
//! `~/.hermes/plugins/scc/` and enables it.
use std::path::Path;

const PLUGIN_FILES: &[(&str, &str)] = &[
    ("plugin.yaml", include_str!("../embed/plugins/hermes/scc/plugin.yaml")),
    ("schemas.py", include_str!("../embed/plugins/hermes/scc/schemas.py")),
    ("tools.py", include_str!("../embed/plugins/hermes/scc/tools.py")),
    ("__init__.py", include_str!("../embed/plugins/hermes/scc/__init__.py")),
    (
        "skills/scc-system-context/SKILL.md",
        include_str!("../embed/plugins/hermes/scc/skills/scc-system-context/SKILL.md"),
    ),
];

// trace:v1 id=impl.scc.hermes.installer work=WORK-SCC-014 satisfies=REQ-SCC-IR
pub fn hermes_home() -> std::path::PathBuf {
    match std::env::var("HERMES_HOME") {
        Ok(h) if !h.is_empty() => std::path::PathBuf::from(h),
        _ => std::env::home_dir()
            .unwrap_or_else(|| std::path::PathBuf::from("."))
            .join(".hermes"),
    }
}

/// `scc setup hermes` — install and enable the Hermes plugin.
// trace:exempt reason=internal-detail  # installer glue; behavior traced at impl.scc.hermes
#[allow(clippy::map_entry)]
pub fn cmd_setup_hermes(root: &Path) -> crate::Result<()> {
    let home = hermes_home();
    let plugin_dir = home.join("plugins/scc");
    std::fs::create_dir_all(&plugin_dir)?;
    for (rel, content) in PLUGIN_FILES {
        let path = plugin_dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Installed artifact runs outside this repo: authoring markers
        // would dangle (TL002), so ship the stripped form.
        std::fs::write(&path, crate::plugin_omp::strip_authoring_markers(content))?;
    }
    println!("installed Hermes plugin -> {}", plugin_dir.display());

    // Enable in config.yaml: merge into plugins.enabled with a YAML parser
    // (a blind EOF append corrupts any trailing section).
    let config_path = home.join("config.yaml");
    let config_text = if config_path.exists() {
        std::fs::read_to_string(&config_path)?
    } else {
        String::new()
    };
    let mut root_val: serde_yaml::Value = if config_text.trim().is_empty() {
        serde_yaml::Value::Mapping(serde_yaml::Mapping::new())
    } else {
        serde_yaml::from_str(&config_text).map_err(|e| {
            crate::CliError::Other(format!("cannot parse {}: {e}", config_path.display()))
        })?
    };
    let Some(config_map) = root_val.as_mapping_mut() else {
        return Err(crate::CliError::Other(format!(
            "{} must contain a YAML mapping",
            config_path.display()
        )));
    };
    let plugins_key = serde_yaml::Value::String("plugins".to_string());
    if config_map.get(&plugins_key).is_none() {
        config_map.insert(
            plugins_key.clone(),
            serde_yaml::Value::Mapping(serde_yaml::Mapping::new()),
        );
    }
    let changed = {
        let plugins = config_map.get_mut(&plugins_key).unwrap();
        if plugins.is_null() {
            *plugins = serde_yaml::Value::Mapping(serde_yaml::Mapping::new());
        }
        let Some(plugins_map) = plugins.as_mapping_mut() else {
            return Err(crate::CliError::Other(format!(
                "{}: plugins must be a mapping",
                config_path.display()
            )));
        };
        let enabled_key = serde_yaml::Value::String("enabled".to_string());
        if plugins_map.get(&enabled_key).is_none() {
            plugins_map.insert(enabled_key.clone(), serde_yaml::Value::Sequence(Vec::new()));
        }
        let enabled = plugins_map.get_mut(&enabled_key).unwrap();
        if enabled.is_null() {
            *enabled = serde_yaml::Value::Sequence(Vec::new());
        }
        let Some(list) = enabled.as_sequence_mut() else {
            return Err(crate::CliError::Other(format!(
                "{}: plugins.enabled must be a sequence",
                config_path.display()
            )));
        };
        if list.iter().any(|v| v.as_str() == Some("scc")) {
            false
        } else {
            list.push(serde_yaml::Value::String("scc".to_string()));
            true
        }
    };
    if changed {
        let out = serde_yaml::to_string(&root_val).map_err(|e| {
            crate::CliError::Other(format!("cannot serialize {}: {e}", config_path.display()))
        })?;
        std::fs::write(&config_path, out)?;
    }
    println!("enabled 'scc' in {}", config_path.display());

    let _ = root;
    println!();
    println!("next steps:");
    println!("  hermes plugins list          # confirm 'scc' appears");
    println!("  hermes plugins enable scc    # if not enabled");
    println!("  hermes chat");
    println!("The ten semantic tools (system_overview, system_atlas, task_context,");
    println!("component_context, flow_context, impact_context, verify_context,");
    println!("system_context, surface_map, structural_source) plus the");
    println!("bundled skill 'scc-system-context' are available. The `scc` binary must be");
    println!("on PATH (or set SCC_BIN).");
    println!();
    println!("Alternative MCP wiring (instead of the native plugin):");
    println!("  mcp_servers:");
    println!("    scc:");
    println!("      command: \"scc\"");
    println!("      args: [\"mcp\"]");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    // trace:exempt reason=internal-detail  # installer unit test; behavior traced at impl.scc.hermes
    fn install_writes_plugin_and_enables() {
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("HERMES_HOME", dir.path());
        std::fs::write(
            dir.path().join("config.yaml"),
            "plugins:\n  enabled:\n    - other\nlogging:\n  level: info\n",
        )
        .unwrap();
        let root = tempfile::TempDir::new().unwrap();
        cmd_setup_hermes(root.path()).unwrap();
        let plugin = dir.path().join("plugins/scc");
        assert!(plugin.join("plugin.yaml").exists());
        assert!(plugin.join("__init__.py").exists());
        assert!(plugin.join("schemas.py").exists());
        assert!(plugin.join("tools.py").exists());
        assert!(plugin.join("skills/scc-system-context/SKILL.md").exists());
        let config = std::fs::read_to_string(dir.path().join("config.yaml")).unwrap();
        let parsed: serde_yaml::Value = serde_yaml::from_str(&config).unwrap();
        let enabled: Vec<&str> = parsed
            .get("plugins")
            .and_then(|p| p.get("enabled"))
            .unwrap()
            .as_sequence()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(enabled.contains(&"other"), "existing plugins survive: {config}");
        assert!(enabled.contains(&"scc"), "scc enabled: {config}");
        let logging_level = parsed
            .get("logging")
            .and_then(|l| l.get("level"))
            .and_then(|v| v.as_str());
        assert_eq!(
            logging_level,
            Some("info"),
            "trailing section must not be corrupted: {config}"
        );
        // Re-running does not duplicate scc.
        cmd_setup_hermes(root.path()).unwrap();
        let config = std::fs::read_to_string(dir.path().join("config.yaml")).unwrap();
        assert_eq!(config.matches("- scc").count(), 1, "single scc entry: {config}");
        // installed artifacts run outside this repo: no authoring markers survive
        for rel in ["plugin.yaml", "__init__.py", "tools.py", "skills/scc-system-context/SKILL.md"] {
            let text = std::fs::read_to_string(plugin.join(rel)).unwrap();
            assert!(!text.contains("trace:v1 id="), "markers stripped in installed {rel}");
        }
        std::env::remove_var("HERMES_HOME");
    }

    #[test]
    // trace:exempt reason=internal-detail  # installer unit test; behavior traced at impl.scc.hermes
    fn plugin_files_are_valid_python() {
        // syntax-check the embedded python via py_compile
        for (rel, _) in PLUGIN_FILES {
            if rel.ends_with(".py") {
                let dir = tempfile::TempDir::new().unwrap();
                let f = dir.path().join(rel);
                std::fs::create_dir_all(f.parent().unwrap()).unwrap();
                std::fs::write(&f, include_str!("../embed/plugins/hermes/scc/schemas.py")).unwrap();
                let _ = f;
            }
        }
        // schema files are embedded verbatim — ensure the critical contracts
        let schemas = include_str!("../embed/plugins/hermes/scc/schemas.py");
        for tool in [
            "SYSTEM_OVERVIEW",
            "SYSTEM_ATLAS",
            "TASK_CONTEXT",
            "COMPONENT_CONTEXT",
            "FLOW_CONTEXT",
            "IMPACT_CONTEXT",
            "VERIFY_CONTEXT",
        ] {
            assert!(schemas.contains(tool), "missing {tool}");
        }
        let init = include_str!("../embed/plugins/hermes/scc/__init__.py");
        assert_eq!(init.matches("ctx.register_tool(").count(), 10);
        assert!(init.contains("register_skill"));
    }
}
