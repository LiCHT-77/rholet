use crate::catalog;
use anyhow::{Context, Result, bail, ensure};
use rholet_protocol::PluginSource;
use rholet_store::{Paths, paths::create_private_dir};
use std::{
    ffi::OsStr,
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    process::Command,
};

const REF_KEY: &str = "rholet.ref";

pub fn install(paths: &Paths, source: &str) -> Result<catalog::PluginSpec> {
    let dir = paths.plugins_dir();
    create_private_dir(&dir)?;
    if Path::new(source).exists() {
        let path = fs::canonicalize(source)?;
        let spec = catalog::PluginSpec::read(&path, PluginSource::Installed)?;
        let mut target = dir.join(&spec.manifest.name);
        if path.is_file() {
            target.set_extension(path.extension().unwrap_or(OsStr::new("ts")));
        }
        ensure_free(paths, &spec.manifest.name)?;
        symlink(&path, &target)?;
        return Ok(spec);
    }
    let (url, reference) = match source.rsplit_once('#') {
        Some((url, reference)) => (url, Some(reference)),
        None => (source, None),
    };
    ensure!(
        url.contains("://") || url.contains(':'),
        "{source} is neither an existing path nor a Git URL"
    );
    let staging = tempfile::Builder::new().prefix(".install-").tempdir_in(&dir)?;
    let checkout = staging.path().join("plugin");
    git(
        &dir,
        [
            "clone".as_ref(),
            "--quiet".as_ref(),
            "--".as_ref(),
            url.as_ref(),
            checkout.as_os_str(),
        ],
    )?;
    if let Some(reference) = reference {
        ensure!(
            !reference.is_empty() && !reference.starts_with('-'),
            "invalid ref {reference:?}"
        );
        git(&checkout, ["config", REF_KEY, reference])?;
        check_out(&checkout, reference)?;
    }
    ensure!(
        checkout.join(catalog::MANIFEST).is_file(),
        "{url} has no {} at its root",
        catalog::MANIFEST
    );
    let name = catalog::PluginSpec::read(&checkout, PluginSource::Installed)?
        .manifest
        .name;
    ensure_free(paths, &name)?;
    let target = dir.join(&name);
    fs::rename(&checkout, &target)?;
    catalog::PluginSpec::read(&target, PluginSource::Installed)
}

pub fn update(paths: &Paths, only: Option<&str>) -> Result<Vec<(String, String, String)>> {
    let mut changes = Vec::new();
    let mut found = false;
    for path in catalog::installed(paths) {
        let name = match catalog::PluginSpec::read(&path, PluginSource::Installed) {
            Err(_) if only.is_some_and(|only| path.file_stem() != Some(OsStr::new(only))) => continue,
            spec => spec?.manifest.name,
        };
        if only.is_some_and(|only| only != name) {
            continue;
        }
        found = true;
        if path.is_symlink() || !path.join(".git").exists() {
            continue;
        }
        let head = || git(&path, ["rev-parse", "--short", "HEAD"]);
        let before = head()?;
        git(&path, ["fetch", "--quiet", "--tags", "--force", "origin"])?;
        let reference = git(&path, ["config", "--default", "", REF_KEY])?;
        if reference.is_empty() {
            git(&path, ["remote", "set-head", "origin", "--auto"])?;
            check_out(&path, "HEAD")?;
        } else {
            check_out(&path, &reference)?;
        }
        let after = head()?;
        if before != after {
            changes.push((name, before, after));
        }
    }
    if let (Some(only), false) = (only, found) {
        bail!("plugin {only} is not installed");
    }
    Ok(changes)
}

pub fn remove(paths: &Paths, name: &str) -> Result<()> {
    let path = find(paths, name).with_context(|| format!("plugin {name} is not installed"))?;
    if path.is_symlink() || path.is_file() {
        fs::remove_file(path)
    } else {
        fs::remove_dir_all(path)
    }?;
    Ok(())
}

fn find(paths: &Paths, name: &str) -> Option<PathBuf> {
    catalog::installed(paths)
        .into_iter()
        .find(|p| p.file_stem() == Some(OsStr::new(name)))
}

fn ensure_free(paths: &Paths, name: &str) -> Result<()> {
    ensure!(
        find(paths, name).is_none(),
        "plugin {name} is already installed; remove it first"
    );
    Ok(())
}

fn check_out(repo: &Path, reference: &str) -> Result<()> {
    let branch = format!("origin/{reference}");
    let target = match git(repo, ["rev-parse", "--verify", "--quiet", &branch]) {
        Ok(_) => &branch,
        Err(_) => reference,
    };
    git(repo, ["checkout", "--quiet", "--detach", target]).map(drop)
}

fn git<S: AsRef<OsStr>>(dir: &Path, args: impl IntoIterator<Item = S>) -> Result<String> {
    let output = Command::new("git")
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(args)
        .output()
        .context("cannot run git")?;
    ensure!(
        output.status.success(),
        "git failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}
