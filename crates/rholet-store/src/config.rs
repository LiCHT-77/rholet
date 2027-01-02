use crate::paths;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{
    collections::BTreeMap,
    env, fs,
    io::{self, Write},
    num::NonZeroUsize,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

pub const PROJECT_CONFIG: &str = ".rholet/config.json";
const LEGACY_PROJECT_CONFIG: &str = ".rholet/config.toml";

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// `provider/model`.
    pub model: Option<String>,
    /// Provider-specific reasoning effort, such as `low`, `medium`, or `high`. `default` omits it.
    pub effort: Option<String>,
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
    /// How many bytes of events one client connection may queue before events are dropped.
    pub event_queue_bytes: NonZeroUsize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            js_memory_mb: 256,
            js_busy_seconds: 10,
            event_queue_bytes: NonZeroUsize::new(8 * 1024 * 1024).unwrap(),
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
    pub fn load(paths: &paths::Paths, project: Option<&Path>) -> Result<Self> {
        let mut merged = read(&paths.config_file(), &paths.legacy_config_file())?.unwrap_or_default();
        if let Some(dir) = project
            && let Some(layer) = read(&dir.join(PROJECT_CONFIG), &dir.join(LEGACY_PROJECT_CONFIG))?
        {
            merge(&mut merged, layer);
        }
        serde_json::from_value(Value::Object(merged)).context("invalid configuration")
    }
}

/// The closest directory at or above `cwd` that carries a project config.
pub fn find_project(cwd: &Path) -> Option<&Path> {
    cwd.ancestors()
        .find(|dir| dir.join(PROJECT_CONFIG).is_file() || dir.join(LEGACY_PROJECT_CONFIG).is_file())
}

fn read(path: &Path, legacy_path: &Path) -> Result<Option<Map<String, Value>>> {
    let mut object = match read_json(path)? {
        Some(object) => object,
        None => match read_legacy_toml(legacy_path)? {
            Some(object) => object,
            None => return Ok(None),
        },
    };
    resolve_plugin_paths(&mut object, path.parent().unwrap_or(Path::new("/")));
    Ok(Some(object))
}

fn read_json(path: &Path) -> Result<Option<Map<String, Value>>> {
    let Some(text) = read_text(path)? else {
        return Ok(None);
    };
    let value: Value =
        serde_json::from_str(&text).with_context(|| format!("cannot parse {}", path.display()))?;
    json_object(value, path).map(Some)
}

fn read_legacy_toml(path: &Path) -> Result<Option<Map<String, Value>>> {
    let Some(text) = read_text(path)? else {
        return Ok(None);
    };
    let table: toml::Table =
        toml::from_str(&text).with_context(|| format!("cannot parse {}", path.display()))?;
    let value = serde_json::to_value(table)
        .with_context(|| format!("cannot convert legacy TOML config {}", path.display()))?;
    json_object(value, path).map(Some)
}

fn read_text(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

fn json_object(value: Value, path: &Path) -> Result<Map<String, Value>> {
    match value {
        Value::Object(object) => Ok(object),
        _ => anyhow::bail!("{} must contain a JSON object", path.display()),
    }
}

fn resolve_plugin_paths(object: &mut Map<String, Value>, base: &Path) {
    for plugin in object
        .get_mut("plugins")
        .and_then(Value::as_object_mut)
        .into_iter()
        .flat_map(Map::iter_mut)
        .filter_map(|(_, plugin)| plugin.as_object_mut())
    {
        if let Some(Value::String(p)) = plugin.get_mut("path") {
            let path = Path::new(&*p);
            *p = match (p.strip_prefix("~/"), env::home_dir()) {
                (Some(rest), Some(home)) => home.join(rest),
                _ => base.join(path),
            }
            .to_string_lossy()
            .into_owned();
        }
    }
}

fn merge(base: &mut Map<String, Value>, layer: Map<String, Value>) {
    for (key, value) in layer {
        match (base.get_mut(&key), value) {
            (Some(Value::Object(a)), Value::Object(b)) => merge(a, b),
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
}

/// Flips `plugins.<name>.enabled` in the user's config.
pub fn set_plugin_enabled(paths: &paths::Paths, name: &str, enabled: bool) -> Result<()> {
    let file = paths.config_file();
    let legacy_file = paths.legacy_config_file();
    let mut root = match read_json(&file)? {
        Some(root) => Value::Object(root),
        None => match read_legacy_toml(&legacy_file)? {
            Some(root) => Value::Object(root),
            None => Value::Object(Map::new()),
        },
    };
    let root = root
        .as_object_mut()
        .with_context(|| format!("{} must contain a JSON object", file.display()))?;
    let plugins = root.entry("plugins").or_insert_with(|| Value::Object(Map::new()));
    let plugins = plugins.as_object_mut().context("`plugins` is not an object")?;
    let plugin = plugins.entry(name).or_insert_with(|| Value::Object(Map::new()));
    plugin
        .as_object_mut()
        .with_context(|| format!("`plugins.{name}` is not an object"))?
        .insert("enabled".into(), Value::Bool(enabled));
    paths::create_private_dir(&paths.config_dir)?;
    write_private(&file, &serde_json::to_string_pretty(&root)?)
}

fn write_private(path: &Path, text: &str) -> Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true).mode(0o600);
    options.open(path)?.write_all(text.as_bytes())?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Config, LEGACY_PROJECT_CONFIG, PROJECT_CONFIG, find_project, set_plugin_enabled};
    use crate::paths;
    use serde_json::Value;
    use std::{env, fs, os::unix::fs::PermissionsExt, path::Path};

    fn paths(root: &Path) -> paths::Paths {
        paths::Paths {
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
            r#"{
              "model": "a/b",
              "plugins": {"x": {"config": {"one": 1, "two": 2}}}
            }"#,
        )
        .unwrap();
        fs::write(
            project.join(PROJECT_CONFIG),
            r#"{
              "plugins": {
                "x": {"config": {"two": 3}},
                "y": {"path": "y.ts"}
              }
            }"#,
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
        fs::write(paths.config_file(), r#"{"modle": "a/b"}"#).unwrap();
        assert!(Config::load(&paths, None).is_err());
    }

    #[test]
    fn a_zero_event_queue_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        fs::create_dir_all(&paths.config_dir).unwrap();
        fs::write(paths.config_file(), r#"{"limits":{"event_queue_bytes":0}}"#).unwrap();
        assert!(Config::load(&paths, None).is_err());
    }

    #[test]
    fn legacy_toml_is_read_only_until_a_json_config_exists() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let project = dir.path().join("p");
        fs::create_dir_all(&paths.config_dir).unwrap();
        fs::create_dir_all(project.join(".rholet")).unwrap();
        fs::write(paths.legacy_config_file(), "model = \"toml/model\"\n").unwrap();
        fs::write(
            project.join(LEGACY_PROJECT_CONFIG),
            "[plugins.y]\npath = \"y.ts\"\n",
        )
        .unwrap();

        let merged = Config::load(&paths, find_project(&project.join("deep"))).unwrap();
        assert_eq!(merged.model.as_deref(), Some("toml/model"));
        assert_eq!(merged.plugins["y"].path, Some(project.join(".rholet/y.ts")));

        fs::write(paths.config_file(), r#"{"model": "json/model"}"#).unwrap();
        assert_eq!(
            Config::load(&paths, None).unwrap().model.as_deref(),
            Some("json/model")
        );
    }

    #[test]
    fn toggling_a_plugin_migrates_a_legacy_toml_config() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        fs::create_dir_all(&paths.config_dir).unwrap();
        fs::write(
            paths.legacy_config_file(),
            "model = \"a/b\"\n[plugins.x.config]\none = 1\n",
        )
        .unwrap();
        set_plugin_enabled(&paths, "mcp", false).unwrap();
        assert_eq!(
            fs::metadata(paths.config_file()).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let written: Value = serde_json::from_str(&fs::read_to_string(paths.config_file()).unwrap()).unwrap();
        assert_eq!(
            written,
            serde_json::json!({
                "model": "a/b",
                "plugins": {
                    "x": {"config": {"one": 1}},
                    "mcp": {"enabled": false}
                }
            })
        );
    }

    #[test]
    fn toggling_a_plugin_keeps_the_rest_of_the_configuration() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        fs::create_dir_all(&paths.config_dir).unwrap();
        fs::write(paths.config_file(), r#"{"model": "a/b"}"#).unwrap();
        set_plugin_enabled(&paths, "mcp", false).unwrap();
        let written: Value = serde_json::from_str(&fs::read_to_string(paths.config_file()).unwrap()).unwrap();
        assert_eq!(
            written,
            serde_json::json!({"model": "a/b", "plugins": {"mcp": {"enabled": false}}})
        );
        set_plugin_enabled(&paths, "mcp", true).unwrap();
        assert!(Config::load(&paths, None).unwrap().plugins["mcp"].enabled);
    }

    #[test]
    fn a_config_that_cannot_be_read_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        fs::create_dir_all(paths.config_file()).unwrap();
        let error = Config::load(&paths, None).unwrap_err().to_string();
        assert_eq!(error, format!("cannot read {}", paths.config_file().display()));
    }

    #[test]
    fn a_plugin_path_may_start_at_the_home_directory() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        fs::create_dir_all(&paths.config_dir).unwrap();
        fs::write(
            paths.config_file(),
            r#"{"plugins": {"home": {"path": "~/p/x.ts"}, "absolute": {"path": "/p/x.ts"}}}"#,
        )
        .unwrap();
        let plugins = Config::load(&paths, None).unwrap().plugins;
        let home = env::home_dir().unwrap();
        assert_eq!(plugins["home"].path, Some(home.join("p/x.ts")));
        assert_eq!(plugins["absolute"].path.as_deref(), Some(Path::new("/p/x.ts")));
    }
}
