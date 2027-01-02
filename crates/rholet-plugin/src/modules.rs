use crate::transpile;
use rquickjs::{
    Ctx, Error, Module, Result,
    loader::{ImportAttributes, Loader, Resolver},
    module::Declared,
};
use std::{
    fs, iter,
    path::{Component, Path, PathBuf},
};

const SDK: &str = "@rholet/sdk";
const SDK_CODE: &str = include_str!("../../../sdk/index.js");
const EXTENSIONS: [&str; 4] = ["ts", "mts", "js", "mjs"];

pub const SDK_TYPES: &str = include_str!("../../../sdk/index.d.ts");

macro_rules! embedded {
    ($($path:literal),+ $(,)?) => {
        &[$((concat!("/builtin/", $path), include_str!(concat!("../../../plugins/", $path)))),+]
    };
}

/// Files that built-in plugins import, at the paths their entry modules have.
const EMBEDDED: &[(&str, &str)] = embedded![
    "mcp/apps.ts",
    "mcp/content.ts",
    "mcp/elicitation.ts",
    "mcp/events.ts",
    "mcp/headers.ts",
    "mcp/inbox.ts",
    "mcp/prompts.ts",
    "mcp/resources.ts",
    "mcp/server.ts",
    "mcp/skills.ts",
    "mcp/tasks.ts",
    "mcp/tools.ts",
];

fn embedded(path: &str) -> Option<&'static str> {
    EMBEDDED
        .iter()
        .find(|(name, _)| *name == path)
        .map(|(_, code)| *code)
}

pub struct PluginModules;

impl Resolver for PluginModules {
    fn resolve<'js>(
        &mut self,
        _: &Ctx<'js>,
        base: &str,
        name: &str,
        _: Option<ImportAttributes<'js>>,
    ) -> Result<String> {
        if name == SDK {
            return Ok(name.into());
        }
        let fail = |message: String| Error::new_resolving_message(base, name, message);
        if !(name.starts_with("./") || name.starts_with("../") || name.starts_with('/')) {
            return Err(fail(format!(
                "only relative paths and {SDK} can be imported; bundle npm packages into the plugin"
            )));
        }
        let target = normalize(&Path::new(base).parent().unwrap_or(Path::new("/")).join(name));
        candidates(&target)
            .into_iter()
            .find(|p| p.to_str().and_then(embedded).is_some() || p.is_file())
            .map(|p| p.to_string_lossy().into_owned())
            .ok_or_else(|| fail(format!("{} does not exist", target.display())))
    }
}

fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            part => out.push(part),
        }
    }
    out
}

/// TypeScript sources import `./x.js` to mean `./x.ts`, and may leave the extension out.
fn candidates(target: &Path) -> Vec<PathBuf> {
    let appended = |ext: &str| PathBuf::from(format!("{}.{ext}", target.display()));
    iter::once(target.to_owned())
        .chain(
            EXTENSIONS
                .iter()
                .map(|ext| target.with_extension(ext))
                .filter(|_| target.extension().is_some()),
        )
        .chain(EXTENSIONS.iter().map(|ext| appended(ext)))
        .chain(EXTENSIONS.iter().map(|ext| target.join(format!("index.{ext}"))))
        .collect()
}

impl Loader for PluginModules {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
        _: Option<ImportAttributes<'js>>,
    ) -> Result<Module<'js, Declared>> {
        if name == SDK {
            return Module::declare(ctx.clone(), name, SDK_CODE);
        }
        let fail = |e: anyhow::Error| Error::new_loading_message(name, format!("{e:#}"));
        let source = match embedded(name) {
            Some(code) => code.to_owned(),
            None => fs::read_to_string(name).map_err(|e| fail(e.into()))?,
        };
        let code = if name.ends_with(".json") {
            format!("export default {source}")
        } else {
            transpile::transpile(Path::new(name), &source).map_err(fail)?
        };
        Module::declare(ctx.clone(), name, code)
    }
}
