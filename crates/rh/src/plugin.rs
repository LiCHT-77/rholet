use crate::args;
use crate::stdio;
use anyhow::{Context, Result, ensure};
use rholet_plugin::{SDK_TYPES, catalog, install};
use rholet_store::{Config, Paths, config::set_plugin_enabled};
use serde_json::json;
use std::{fs, path::Path};

const TEMPLATE: &str = r#"import { definePlugin } from "@rholet/sdk";

export default definePlugin((rholet) => {
  rholet.tools.register({
    name: "greet",
    description: "Greet someone by name.",
    parameters: {
      type: "object",
      properties: { name: { type: "string" } },
      required: ["name"],
      additionalProperties: false,
    },
    permission: ({ name }) => ({ kind: "none", title: `greet ${name}` }),
    run: ({ name }) => `Hello, ${name}!`,
  });
});
"#;

const TSCONFIG: &str = r#"{
  "compilerOptions": {
    "target": "es2024",
    "lib": ["es2024"],
    "module": "preserve",
    "strict": true,
    "noEmit": true,
    "types": [],
    "paths": { "@rholet/sdk": ["./rholet-sdk.d.ts"] }
  }
}
"#;

pub fn run(paths: &Paths, command: args::PluginCommand) -> Result<()> {
    match command {
        args::PluginCommand::List { json } => list(paths, json),
        args::PluginCommand::Install { source } => {
            let spec = install::install(paths, &source)?;
            stdio::print(format!("installed {} {}", spec.manifest.name, spec.manifest.version).trim_end())
        }
        args::PluginCommand::Update { name } => {
            for (name, before, after) in install::update(paths, name.as_deref())? {
                stdio::print(format!("{name} {before} -> {after}"))?;
            }
            Ok(())
        }
        args::PluginCommand::Remove { name } => install::remove(paths, &name),
        args::PluginCommand::Enable { name } => toggle(paths, &name, true),
        args::PluginCommand::Disable { name } => toggle(paths, &name, false),
        args::PluginCommand::New { dir } => scaffold(&dir),
    }
}

fn list(paths: &Paths, as_json: bool) -> Result<()> {
    let config = Config::load(paths, None)?;
    let (specs, errors) = catalog::discover(paths, &config);
    let rows: Vec<_> = specs
        .iter()
        .map(|spec| {
            json!({
                "name": spec.manifest.name,
                "version": spec.manifest.version,
                "description": spec.manifest.description,
                "source": spec.source,
                "enabled": config.plugins.get(&spec.manifest.name).is_none_or(|p| p.enabled),
            })
        })
        .collect();
    if as_json {
        stdio::print(json!(rows))?;
    } else {
        for row in rows {
            let field = |name: &str| row[name].as_str().unwrap_or_default().to_owned();
            let state = if row["enabled"] == true { "on" } else { "off" };
            stdio::print(format!(
                "{:<14} {state:<3} {:<9} {}",
                field("name"),
                field("source"),
                field("description")
            ))?;
        }
    }
    for (path, error) in errors {
        eprintln!("rh: {path}: {error:#}");
    }
    Ok(())
}

fn toggle(paths: &Paths, name: &str, enabled: bool) -> Result<()> {
    let (specs, _) = catalog::discover(paths, &Config::load(paths, None)?);
    ensure!(
        specs.iter().any(|s| s.manifest.name == name),
        "there is no plugin {name}"
    );
    set_plugin_enabled(paths, name, enabled)
}

fn scaffold(dir: &Path) -> Result<()> {
    let name = dir
        .file_name()
        .and_then(|n| n.to_str())
        .context("the path has no usable name")?;
    catalog::validate_name(name)?;
    ensure!(!dir.exists(), "{} already exists", dir.display());
    fs::create_dir_all(dir)?;
    let manifest =
        format!("name = \"{name}\"\nversion = \"0.1.0\"\ndescription = \"\"\nactivate = \"turn\"\n");
    fs::write(dir.join(catalog::MANIFEST), manifest)?;
    fs::write(dir.join("index.ts"), TEMPLATE)?;
    fs::write(dir.join("tsconfig.json"), TSCONFIG)?;
    fs::write(dir.join("rholet-sdk.d.ts"), SDK_TYPES)?;
    stdio::print(format!(
        "created {0}; install it with: rh plugin install {0}",
        dir.display()
    ))
}
