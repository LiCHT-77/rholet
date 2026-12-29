use anyhow::{Context, Result, ensure};
use rholet_protocol::PluginSource;
use rholet_store::{Config, Paths};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

pub const MANIFEST: &str = "rholet.toml";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Activate {
    /// Load with the session process.
    #[default]
    Startup,
    /// Load before the first turn.
    Turn,
    /// Load only when one of the declared providers or commands is used.
    Demand,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Manifest {
    pub name: String,
    pub version: String,
    pub description: String,
    pub main: Option<String>,
    pub activate: Activate,
    /// Leave the plugin alone until `plugins.<name>.config` has something in it.
    pub needs_config: bool,
    /// Provider ids that load this plugin when a model of theirs is used.
    pub providers: Vec<String>,
    /// Commands, by name, that load this plugin when they are run.
    pub commands: BTreeMap<String, String>,
}

#[derive(Clone, Debug)]
pub enum Entry {
    Embedded(&'static str),
    File(PathBuf),
}

#[derive(Clone, Debug)]
pub struct PluginSpec {
    pub manifest: Manifest,
    pub source: PluginSource,
    pub entry: Entry,
}

macro_rules! builtins {
    ($($name:literal),+ $(,)?) => {
        &[$((
            include_str!(concat!("../../../plugins/", $name, "/rholet.toml")),
            include_str!(concat!("../../../plugins/", $name, "/index.ts")),
        )),+]
    };
}

const BUILTINS: &[(&str, &str)] = builtins![
    "agent-loop",
    "anthropic",
    "chatgpt",
    "codemode",
    "commands",
    "context",
    "hooks",
    "mcp",
    "openai",
    "permissions",
    "skills",
    "subagent",
    "tools",
];

pub fn validate_name(name: &str) -> Result<()> {
    ensure!(
        name.starts_with(|c: char| c.is_ascii_alphanumeric())
            && name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
        "plugin name {name:?} must consist of a-z, 0-9 and -"
    );
    Ok(())
}

impl PluginSpec {
    pub fn read(path: &Path, source: PluginSource) -> Result<Self> {
        let path =
            fs::canonicalize(path).with_context(|| format!("cannot open plugin {}", path.display()))?;
        let (manifest, entry) = if path.is_file() {
            let stem = path.file_stem().unwrap_or_default().to_string_lossy();
            (
                Manifest {
                    name: stem.to_lowercase().replace('_', "-"),
                    ..Default::default()
                },
                path,
            )
        } else {
            let file = path.join(MANIFEST);
            let text =
                fs::read_to_string(&file).with_context(|| format!("cannot read {}", file.display()))?;
            let manifest: Manifest =
                toml::from_str(&text).with_context(|| format!("cannot parse {}", file.display()))?;
            let main = path.join(manifest.main.as_deref().unwrap_or("index.ts"));
            ensure!(main.is_file(), "{} does not exist", main.display());
            (manifest, main)
        };
        validate_name(&manifest.name)?;
        Ok(Self {
            manifest,
            source,
            entry: Entry::File(entry),
        })
    }
}

/// Every plugin a session can use. A plugin replaces an earlier one of the same name, in the
/// order built in, installed, configured by path. A plugin that cannot be read is reported
/// next to its location and does not hide the others.
pub fn discover(paths: &Paths, config: &Config) -> (Vec<PluginSpec>, Vec<(String, anyhow::Error)>) {
    let mut specs: BTreeMap<String, PluginSpec> = BTreeMap::new();
    let mut errors = Vec::new();
    for (manifest, code) in BUILTINS {
        let manifest: Manifest = toml::from_str(manifest).expect("built-in manifests are valid");
        let spec = PluginSpec {
            manifest,
            source: PluginSource::Builtin,
            entry: Entry::Embedded(code),
        };
        specs.insert(spec.manifest.name.clone(), spec);
    }
    let mut add =
        |path: &Path, source: PluginSource, name: Option<&String>| match PluginSpec::read(path, source) {
            Ok(mut spec) => {
                if let Some(name) = name {
                    spec.manifest.name.clone_from(name);
                }
                specs.insert(spec.manifest.name.clone(), spec);
            }
            Err(e) => errors.push((path.display().to_string(), e)),
        };
    for path in installed(paths) {
        add(&path, PluginSource::Installed, None);
    }
    for (name, plugin) in &config.plugins {
        if let Some(path) = &plugin.path {
            add(path, PluginSource::Path, Some(name));
        }
    }
    (specs.into_values().collect(), errors)
}

pub fn installed(paths: &Paths) -> Vec<PathBuf> {
    let mut found: Vec<_> = fs::read_dir(paths.plugins_dir())
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .map(|e| e.path())
        .collect();
    found.sort();
    found
}
