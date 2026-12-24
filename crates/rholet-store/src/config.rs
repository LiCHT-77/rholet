use crate::Paths;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, fs, io, path::Path, path::PathBuf};
use toml::Table;

pub const PROJECT_CONFIG: &str = ".rholet/config.toml";

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// `provider/model`.
    pub model: Option<String>,
    pub slots: Slots,
    pub limits: Limits,
    pub plugins: BTreeMap<String, PluginConfig>,
}

/// Which plugin fills each role that only one plugin can have at a time.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Slots {
    #[serde(rename = "loop")]
    pub agent_loop: String,
    pub context: String,
    pub permissions: String,
}

impl Default for Slots {
    fn default() -> Self {
        Self {
            agent_loop: "agent-loop".into(),
            context: "context".into(),
            permissions: "permissions".into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    pub js_memory_mb: usize,
    /// How long a plugin may run without yielding before it is interrupted.
    pub js_busy_seconds: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            js_memory_mb: 256,
            js_busy_seconds: 10,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PluginConfig {
    pub enabled: bool,
    /// Loads the plugin from this file or directory. Relative to the config file.
    pub path: Option<PathBuf>,
    pub config: Value,
}

impl Default for PluginConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            path: None,
            config: Value::Object(Default::default()),
        }
    }
}

impl Config {
    /// The user's config with the project's layered on top. Pass `None` for a project that is
    /// absent or not trusted.
    pub fn load(paths: &Paths, project: Option<&Path>) -> Result<Self> {
        let mut merged = read(&paths.config_file())?.unwrap_or_default();
        if let Some(dir) = project
            && let Some(layer) = read(&dir.join(PROJECT_CONFIG))?
        {
            merge(&mut merged, layer);
        }
        merged.try_into().context("invalid configuration")
    }
}

/// The closest directory at or above `cwd` that carries a project config.
pub fn find_project(cwd: &Path) -> Option<&Path> {
    cwd.ancestors().find(|dir| dir.join(PROJECT_CONFIG).is_file())
}

fn read(path: &Path) -> Result<Option<Table>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    let mut table: Table =
        toml::from_str(&text).with_context(|| format!("cannot parse {}", path.display()))?;
    let base = path.parent().unwrap_or(Path::new("/"));
    for plugin in table
        .get_mut("plugins")
        .and_then(|v| v.as_table_mut())
        .into_iter()
        .flat_map(|t| t.iter_mut())
    {
        if let Some(toml::Value::String(p)) = plugin.1.get_mut("path") {
            *p = match (p.strip_prefix("~/"), std::env::home_dir()) {
                (Some(rest), Some(home)) => home.join(rest),
                _ => base.join(&*p),
            }
            .to_string_lossy()
            .into_owned();
        }
    }
    Ok(Some(table))
}

fn merge(base: &mut Table, layer: Table) {
    for (key, value) in layer {
        match (base.get_mut(&key), value) {
            (Some(toml::Value::Table(a)), toml::Value::Table(b)) => merge(a, b),
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
}

/// Flips `plugins.<name>.enabled` in the user's config and leaves the rest of the file,
/// comments included, as it was.
pub fn set_plugin_enabled(paths: &Paths, name: &str, enabled: bool) -> Result<()> {
    let file = paths.config_file();
    let text = match fs::read_to_string(&file) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .with_context(|| format!("cannot parse {}", file.display()))?;
    let implicit = || {
        let mut table = toml_edit::Table::new();
        table.set_implicit(true);
        toml_edit::Item::Table(table)
    };
    let plugins = doc.entry("plugins").or_insert_with(implicit);
    let plugin = plugins
        .as_table_like_mut()
        .context("`plugins` is not a table")?
        .entry(name)
        .or_insert_with(toml_edit::table);
    plugin
        .as_table_like_mut()
        .with_context(|| format!("`plugins.{name}` is not a table"))?
        .insert("enabled", toml_edit::value(enabled));
    fs::create_dir_all(&paths.config_dir)?;
    Ok(fs::write(file, doc.to_string())?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(root: &Path) -> Paths {
        Paths {
            config_dir: root.join("c"),
            data_dir: root.join("d"),
            state_dir: root.join("s"),
            runtime_dir: root.join("r"),
        }
    }

    #[test]
    fn project_values_override_user_values_key_by_key() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let project = dir.path().join("p");
        fs::create_dir_all(&paths.config_dir).unwrap();
        fs::create_dir_all(project.join(".rholet")).unwrap();
        fs::write(
            paths.config_file(),
            "model = \"a/b\"\n[plugins.x.config]\none = 1\ntwo = 2\n",
        )
        .unwrap();
        fs::write(
            project.join(PROJECT_CONFIG),
            "[plugins.x.config]\ntwo = 3\n[plugins.y]\npath = \"y.ts\"\n",
        )
        .unwrap();

        let user = Config::load(&paths, None).unwrap();
        assert_eq!(user.plugins["x"].config, serde_json::json!({"one": 1, "two": 2}));
        let merged = Config::load(&paths, find_project(&project.join("deep/er"))).unwrap();
        assert_eq!(merged.model.as_deref(), Some("a/b"));
        assert_eq!(
            merged.plugins["x"].config,
            serde_json::json!({"one": 1, "two": 3})
        );
        assert_eq!(merged.plugins["y"].path, Some(project.join(".rholet/y.ts")));
    }

    #[test]
    fn a_typo_in_a_key_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        fs::create_dir_all(&paths.config_dir).unwrap();
        fs::write(paths.config_file(), "modle = \"a/b\"\n").unwrap();
        assert!(Config::load(&paths, None).is_err());
    }

    #[test]
    fn toggling_a_plugin_keeps_the_rest_of_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        fs::create_dir_all(&paths.config_dir).unwrap();
        fs::write(paths.config_file(), "# mine\nmodel = \"a/b\"\n").unwrap();
        set_plugin_enabled(&paths, "mcp", false).unwrap();
        assert_eq!(
            fs::read_to_string(paths.config_file()).unwrap(),
            "# mine\nmodel = \"a/b\"\n\n[plugins.mcp]\nenabled = false\n"
        );
        set_plugin_enabled(&paths, "mcp", true).unwrap();
        assert!(Config::load(&paths, None).unwrap().plugins["mcp"].enabled);
    }
}
