use crate::provider::ProviderAuth;
use anyhow::{Context, Result, bail};
use futures_util::future::BoxFuture;
use rholet_plugin::{
    Activate, HostOps, Limits, OpResult, PluginError, PluginHost, PluginSpec, catalog,
    registry::{Kind, Offer, Registry},
};
use rholet_protocol::PluginSource;
use rholet_store::{Config, Index, Paths, config::find_project};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

/// Operations a provider may touch while it declares itself outside a session.
struct DeclarationOps {
    sources: HashMap<String, PluginSource>,
    registry: Mutex<Registry>,
    messages: Mutex<Vec<String>>,
}

impl HostOps for DeclarationOps {
    fn call(self: Arc<Self>, _plugin: String, op: String, _args: Value) -> BoxFuture<'static, OpResult> {
        Box::pin(async move {
            Err(PluginError::new(format!(
                "{op} is only available while a session runs"
            )))
        })
    }

    fn call_sync(&self, plugin: &str, op: &str, args: Value) -> OpResult {
        match op {
            "env" => {
                return Ok(std::env::var(args["name"].as_str().unwrap_or_default())
                    .ok()
                    .into());
            }
            "register" => {
                let offer: Offer = serde_json::from_value(args)?;
                let source = self
                    .sources
                    .get(plugin)
                    .copied()
                    .ok_or_else(|| PluginError::new("the plugin was removed"))?;
                return Ok(self.registry.lock().unwrap().add(plugin, source, offer).into());
            }
            "unregister" => {
                self.registry
                    .lock()
                    .unwrap()
                    .remove(plugin, args["id"].as_u64().unwrap_or_default() as u32);
            }
            "log" => {}
            "notify" => {
                self.messages
                    .lock()
                    .unwrap()
                    .push(format!("{plugin}: {}", args["text"].as_str().unwrap_or_default()));
            }
            _ => {
                return Err(PluginError::new(format!(
                    "{op} is only available while a session runs"
                )));
            }
        }
        Ok(Value::Null)
    }
}

fn effective_config(paths: &Paths, cwd: &Path) -> Result<Config> {
    let project = find_project(cwd);
    let trusted = match project {
        Some(dir) => Index::open(paths)?.is_trusted(dir)?,
        None => false,
    };
    Config::load(paths, project.filter(|_| trusted))
}

fn info(spec: &PluginSpec, config: &Config, paths: &Paths, cwd: &Path) -> Value {
    let name = &spec.manifest.name;
    json!({
        "plugin": {"name": name, "version": spec.manifest.version},
        "config": config.plugins.get(name).map_or(json!({}), |p| p.config.clone()),
        "paths": {"config": paths.config_dir},
        "session": {
            "id": "",
            "cwd": cwd,
            "parent": null,
            "depth": 0,
            "created_at": 0,
        },
    })
}

fn available(spec: &PluginSpec, config: &Config) -> bool {
    let configured = config
        .plugins
        .get(&spec.manifest.name)
        .map(|p| &p.config)
        .and_then(Value::as_object)
        .is_some_and(|c| !c.is_empty());
    let enabled = config.plugins.get(&spec.manifest.name).is_none_or(|p| p.enabled);
    enabled && (!spec.manifest.needs_config || configured)
}

/// A provider account sign-in discovered by loading provider plugins.
pub struct ProviderSignIn {
    pub name: String,
    pub auth: ProviderAuth,
    pub messages: Vec<String>,
}

/// The plugins that may declare the requested account, or any account when none is requested.
fn sign_in_candidates(
    specs: Vec<PluginSpec>,
    config: &Config,
    requested: Option<&str>,
    include_unavailable: bool,
) -> Result<Vec<PluginSpec>> {
    let mut specs: Vec<_> = specs
        .into_iter()
        .filter(|spec| {
            let may_sign_in = !spec.manifest.providers.is_empty()
                || (spec.manifest.activate != Activate::Demand && spec.source != PluginSource::Builtin);
            may_sign_in && (include_unavailable || available(spec, config))
        })
        .collect();
    if let Some(provider) = requested {
        specs.retain(|spec| {
            spec.manifest.activate != Activate::Demand
                || spec.manifest.providers.iter().any(|p| p == provider)
        });
        if specs.is_empty() {
            bail!("no plugin provides the account of {provider}");
        }
    }
    if specs.is_empty() {
        bail!("no provider with an account sign-in is installed");
    }
    Ok(specs)
}

type Named<T> = Vec<(String, T)>;

/// The account sign-ins that the loaded providers declared, and the declarations that are invalid.
fn declared_accounts(
    ops: &DeclarationOps,
    requested: Option<&str>,
) -> Result<(Named<ProviderAuth>, Named<serde_json::Error>)> {
    let providers = ops.registry.lock().unwrap().unique(Kind::Provider);
    let mut accounts = Vec::new();
    let mut invalid = Vec::new();
    for provider in providers {
        let auth = provider.offer.spec.get("auth").cloned().unwrap_or(Value::Null);
        let parsed: Result<Option<ProviderAuth>, _> = serde_json::from_value(auth);
        match parsed {
            Ok(Some(auth)) => accounts.push((provider.offer.name.clone(), auth)),
            Ok(None) => {}
            Err(error) => {
                if requested == Some(provider.offer.name.as_str()) {
                    return Err(error).context(format!(
                        "the account sign-in of {} is invalid",
                        provider.offer.name
                    ));
                }
                ops.messages.lock().unwrap().push(format!(
                    "the account sign-in of {} is invalid: {error}",
                    provider.offer.name
                ));
                invalid.push((provider.offer.name.clone(), error));
            }
        }
    }
    Ok((accounts, invalid))
}

/// Loads provider plugins far enough to read the authentication they declare.
pub async fn discover_provider(
    paths: &Paths,
    requested: Option<&str>,
    include_unavailable: bool,
) -> Result<ProviderSignIn> {
    let cwd = std::env::current_dir()?;
    let config = effective_config(paths, &cwd)?;
    let (specs, errors) = catalog::discover(paths, &config);
    let specs = sign_in_candidates(specs, &config, requested, include_unavailable)?;

    let sources = specs
        .iter()
        .map(|spec| (spec.manifest.name.clone(), spec.source))
        .collect();
    let ops = Arc::new(DeclarationOps {
        sources,
        registry: Mutex::new(Registry::default()),
        messages: Mutex::new(Vec::new()),
    });
    let host = PluginHost::spawn(
        cwd.clone(),
        Limits {
            memory: config.limits.js_memory_mb * 1024 * 1024,
            busy: Duration::from_secs(config.limits.js_busy_seconds),
        },
        ops.clone(),
    )?;
    let mut load_errors = Vec::new();
    for spec in &specs {
        let result = host.load(spec.clone(), info(spec, &config, paths, &cwd)).await;
        if let Err(e) = result {
            ops.registry.lock().unwrap().remove_plugin(&spec.manifest.name);
            load_errors.push((spec.manifest.name.clone(), e));
        }
    }
    let (mut accounts, invalid) = declared_accounts(&ops, requested)?;
    for (name, error) in &load_errors {
        ops.messages
            .lock()
            .unwrap()
            .push(format!("plugin {name} failed to load: {error}"));
    }
    let messages = ops.messages.lock().unwrap().clone();
    let sign_in = |(name, auth)| ProviderSignIn {
        name,
        auth,
        messages: messages.clone(),
    };
    match requested {
        Some(provider) => accounts
            .into_iter()
            .find(|(name, _)| name == provider)
            .map(sign_in)
            .ok_or_else(|| {
                if let Some((name, error)) = load_errors.first() {
                    anyhow::anyhow!(
                        "the provider {provider} has no account sign-in; plugin {name} failed to load: {error}"
                    )
                } else {
                    anyhow::anyhow!("the provider {provider} has no account sign-in")
                }
            }),
        None if accounts.len() == 1 => Ok(sign_in(accounts.remove(0))),
        None if accounts.is_empty() => {
            if let Some((name, error)) = invalid.first() {
                bail!("the account sign-in of {name} is invalid: {error}")
            }
            if let Some((name, error)) = load_errors.first() {
                bail!(
                    "no provider with an account sign-in is installed; plugin {name} failed to load: {error}"
                )
            }
            if errors.is_empty() {
                bail!("no provider with an account sign-in is installed")
            } else {
                bail!(
                    "no provider with an account sign-in is installed: {}",
                    errors[0].1
                )
            }
        }
        None => {
            let names = accounts.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>();
            bail!(
                "more than one provider can sign in; run `rh login <provider>` ({})",
                names.join(", ")
            )
        }
    }
}
