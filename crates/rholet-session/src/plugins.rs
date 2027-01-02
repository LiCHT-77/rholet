use crate::hub;
use crate::lane;
use crate::mcp;
use crate::sessions;
use crate::settings;
use futures_util::future;
use rholet_plugin::{
    Activate, HostOps, Limits, OpResult, PluginError, PluginHost, PluginSpec, catalog,
    registry::{Entry, Kind, Offer, Registry},
};
use rholet_protocol::{
    ErrorObject, Event, NoticeLevel, PluginInfo, PluginState, RpcResult, method::CommandInfo,
};
use rholet_store::{Config, Paths};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    path::Path,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::{self, RwLock, RwLockReadGuard};
use tokio_util::sync::CancellationToken;

fn info(spec: &PluginSpec, state: PluginState) -> PluginInfo {
    PluginInfo {
        name: spec.manifest.name.clone(),
        version: spec.manifest.version.clone(),
        description: spec.manifest.description.clone(),
        source: spec.source,
        state,
    }
}

pub enum CommandResult {
    Output(String),
    Prompt(String),
}

pub struct Plugins {
    hub: Arc<hub::Hub>,
    paths: Paths,
    connections: Arc<sessions::Connections>,
    mcp: Arc<mcp::Mcp>,
    ops: Weak<dyn HostOps>,
    shutdown: CancellationToken,
    config: Mutex<Arc<Config>>,
    event_queue_bytes: Arc<AtomicUsize>,
    specs: Mutex<BTreeMap<String, PluginSpec>>,
    registry: Mutex<Registry>,
    host: Mutex<Option<PluginHost>>,
    loading: sync::Mutex<()>,
    reload_lock: RwLock<()>,
    pub lanes: lane::EventLanes,
}

impl Plugins {
    pub fn new(
        hub: Arc<hub::Hub>,
        paths: Paths,
        config: Config,
        connections: Arc<sessions::Connections>,
        mcp: Arc<mcp::Mcp>,
        ops: Weak<dyn HostOps>,
        shutdown: CancellationToken,
    ) -> Self {
        let event_queue_bytes = Arc::new(AtomicUsize::new(config.limits.event_queue_bytes.get()));
        Self {
            hub,
            paths,
            connections,
            mcp,
            ops,
            shutdown,
            config: Mutex::new(Arc::new(config)),
            event_queue_bytes,
            specs: Default::default(),
            registry: Default::default(),
            host: Default::default(),
            loading: Default::default(),
            reload_lock: Default::default(),
            lanes: Default::default(),
        }
    }

    pub fn config(&self) -> Arc<Config> {
        self.config.lock().unwrap().clone()
    }

    pub(crate) fn event_queue_bytes(&self) -> Arc<AtomicUsize> {
        self.event_queue_bytes.clone()
    }

    /// Waits for a reload of the configuration to end, and keeps the next one waiting.
    pub async fn hold_reload(&self) -> RwLockReadGuard<'_, ()> {
        self.reload_lock.read().await
    }

    pub fn register(&self, plugin: &str, offer: Offer) -> OpResult<u32> {
        let source = self.specs.lock().unwrap().get(plugin).map(|s| s.source);
        let source = source.ok_or_else(|| PluginError::new("the plugin was removed"))?;
        let kind = offer.kind;
        let id = self.registry.lock().unwrap().add(plugin, source, offer);
        if kind == Kind::Command {
            let _ = self.hub.commit(Event::CommandsChanged);
        }
        Ok(id)
    }

    pub fn unregister(&self, plugin: &str, id: u32) {
        let removed = self.registry.lock().unwrap().remove(plugin, id);
        if let Some(entry) = removed {
            self.lanes.close(&entry);
            if entry.offer.kind == Kind::Command {
                let _ = self.hub.commit(Event::CommandsChanged);
            }
        }
    }

    pub fn is_registered(&self, entry: &Entry) -> bool {
        let registry = self.registry.lock().unwrap();
        registry.all(entry.offer.kind).any(|e| e.id == entry.id)
    }

    pub fn find(&self, kind: Kind, name: &str) -> Option<Entry> {
        self.registry.lock().unwrap().find(kind, name)
    }

    pub fn unique(&self, kind: Kind) -> Vec<Entry> {
        self.registry.lock().unwrap().unique(kind)
    }

    pub fn rpc(&self, plugin: &str, method: &str) -> Option<Entry> {
        self.registry.lock().unwrap().rpc(plugin, method)
    }

    pub fn listeners(&self, event: &str) -> Vec<Entry> {
        self.registry
            .lock()
            .unwrap()
            .all(Kind::Event)
            .filter(|e| [event, "*"].contains(&&*e.offer.name))
            .cloned()
            .collect()
    }

    pub fn refresh_catalog(&self) -> anyhow::Result<()> {
        let cwd = self.hub.read(|s| s.meta.cwd.clone());
        let (config, untrusted) = settings::load_config(&self.paths, Path::new(&cwd))?;
        if let Some(dir) = untrusted {
            let text = format!("ignoring the project config in {dir}; run `rh trust {dir}` to use it");
            if !self.hub.read(|s| s.notices.iter().any(|n| n.text == text)) {
                self.hub.notify("config", NoticeLevel::Warning, text);
            }
        }
        let (found, errors) = catalog::discover(&self.paths, &config);
        for (path, error) in errors {
            self.hub
                .notify("plugins", NoticeLevel::Error, format!("{path}: {error:#}"));
        }
        let mut specs = self.specs.lock().unwrap();
        specs.clear();
        for spec in found {
            let name = spec.manifest.name.clone();
            let enabled = config.plugins.get(&name).is_none_or(|p| p.enabled);
            let known = self.plugin_state(&name);
            let state = match (known, enabled) {
                (Some(state), _) => state,
                (None, true) => PluginState::Inactive,
                (None, false) => PluginState::Disabled,
            };
            let _ = self.hub.commit_if(|s| {
                let plugin = info(&spec, state);
                (!s.plugins.contains(&plugin)).then_some(Event::PluginUpdated { plugin })
            });
            specs.insert(name, spec);
        }
        self.event_queue_bytes
            .store(config.limits.event_queue_bytes.get(), Ordering::Relaxed);
        *self.config.lock().unwrap() = Arc::new(config);
        Ok(())
    }

    fn plugin_state(&self, name: &str) -> Option<PluginState> {
        self.hub
            .read(|s| s.plugins.iter().find(|p| p.name == name).map(|p| p.state.clone()))
    }

    fn set_plugin_state(&self, spec: &PluginSpec, state: PluginState) {
        let _ = self.hub.commit(Event::PluginUpdated {
            plugin: info(spec, state),
        });
    }

    fn set_plugin_info_state(&self, mut plugin: PluginInfo, state: PluginState) {
        plugin.state = state;
        let _ = self.hub.commit(Event::PluginUpdated { plugin });
    }

    pub fn available(&self) -> Vec<PluginSpec> {
        let config = self.config();
        let configured = |name: &str| {
            let value = config.plugins.get(name).map(|p| &p.config);
            value.and_then(Value::as_object).is_some_and(|c| !c.is_empty())
        };
        let specs = self.specs.lock().unwrap();
        specs
            .values()
            .filter(|s| !s.manifest.needs_config || configured(&s.manifest.name))
            .filter(|s| self.plugin_state(&s.manifest.name) != Some(PluginState::Disabled))
            .cloned()
            .collect()
    }

    fn host(&self) -> OpResult<PluginHost> {
        if let Some(host) = self.host.lock().unwrap().as_ref() {
            return Ok(host.clone());
        }
        let limits = self.config().limits.clone();
        let limits = Limits {
            memory: limits.js_memory_mb * 1024 * 1024,
            busy: Duration::from_secs(limits.js_busy_seconds),
        };
        let cwd = self.hub.read(|s| s.meta.cwd.clone());
        let ops = self
            .ops
            .upgrade()
            .ok_or_else(|| PluginError::new("the session has ended"))?;
        let host = PluginHost::spawn(cwd.into(), limits, ops)?;
        let mut current = self.host.lock().unwrap();
        if let Some(existing) = current.as_ref() {
            return Ok(existing.clone());
        }
        *current = Some(host.clone());
        Ok(host)
    }

    pub async fn activate(&self, wanted: impl Fn(&PluginSpec) -> bool) {
        let _reload = self.reload_lock.read().await;
        self.activate_loads(wanted).await;
    }

    async fn activate_loads(&self, wanted: impl Fn(&PluginSpec) -> bool) {
        let missing = || {
            let mut specs = self.available();
            specs.retain(|s| wanted(s) && self.plugin_state(&s.manifest.name) == Some(PluginState::Inactive));
            specs
        };
        if missing().is_empty() {
            return;
        }
        let _loading = self.loading.lock().await;
        self.activate_locked(wanted).await;
    }

    async fn activate_locked(&self, wanted: impl Fn(&PluginSpec) -> bool) {
        let missing = || {
            let mut specs = self.available();
            specs.retain(|s| wanted(s) && self.plugin_state(&s.manifest.name) == Some(PluginState::Inactive));
            specs
        };
        future::join_all(missing().into_iter().map(|spec| self.load(spec))).await;
    }

    pub async fn activate_startup(&self) {
        self.activate(|spec| spec.manifest.activate == Activate::Startup)
            .await;
    }

    pub async fn activate_for_turn(&self) {
        let slots = self.config().slots.clone();
        let slots = [slots.agent_loop, slots.context, slots.permissions];
        self.activate(|spec| {
            spec.manifest.activate != Activate::Demand || slots.contains(&spec.manifest.name)
        })
        .await;
    }

    async fn load(&self, spec: PluginSpec) {
        let name = spec.manifest.name.clone();
        let config = self
            .config()
            .plugins
            .get(&name)
            .map_or(json!({}), |p| p.config.clone());
        let host_info = self.hub.read(|s| {
            json!({
                "plugin": {"name": name, "version": spec.manifest.version},
                "config": config,
                "paths": {"config": self.paths.config_dir},
                "session": {
                    "id": s.meta.id,
                    "cwd": s.meta.cwd,
                    "parent": s.meta.parent,
                    "depth": s.meta.depth,
                    "created_at": s.meta.created_at,
                },
            })
        });
        let result = match self.host() {
            Ok(host) => host.load(spec.clone(), host_info).await,
            Err(e) => Err(e),
        };
        match result {
            Ok(()) => self.set_plugin_state(&spec, PluginState::Active),
            Err(e) => {
                self.forget(&name);
                self.hub.notify(
                    &name,
                    NoticeLevel::Error,
                    format!("plugin {name} failed to load: {e}"),
                );
                self.set_plugin_state(&spec, PluginState::Failed { error: e.message });
            }
        }
    }

    fn forget(&self, name: &str) {
        let removed = self.registry.lock().unwrap().remove_plugin(name);
        if removed.iter().any(|entry| entry.offer.kind == Kind::Command) {
            let _ = self.hub.commit(Event::CommandsChanged);
        }
        self.connections.forget(name);
        self.mcp.forget(name);
        for entry in removed {
            self.lanes.close(&entry);
        }
    }

    async fn unload(&self, name: &str) {
        self.forget(name);
        let host = self.host.lock().unwrap().as_ref().cloned();
        if let Some(host) = host {
            let _ = host.unload(name).await;
            self.forget(name);
        }
    }

    pub async fn reload(&self, busy: impl Fn() -> bool) -> RpcResult<()> {
        if busy() {
            return Err(ErrorObject::new(
                ErrorObject::CONFLICT,
                "wait for the current turn to finish before reloading the configuration",
            ));
        }
        let _reload = self.reload_lock.write().await;
        if busy() {
            return Err(ErrorObject::new(
                ErrorObject::CONFLICT,
                "wait for the current turn to finish before reloading the configuration",
            ));
        }
        let was_active = {
            let before = self.hub.read(|s| s.plugins.clone());
            let was_active: Vec<String> = before
                .iter()
                .filter(|plugin| plugin.state == PluginState::Active)
                .map(|plugin| plugin.name.clone())
                .collect();
            self.refresh_catalog()
                .map_err(|e| ErrorObject::internal(format!("{e:#}")))?;
            for name in &was_active {
                self.unload(name).await;
            }
            let config = self.config();
            let specs: Vec<_> = self.specs.lock().unwrap().values().cloned().collect();
            let catalog: HashSet<_> = specs.iter().map(|spec| spec.manifest.name.clone()).collect();
            for spec in &specs {
                let enabled = config
                    .plugins
                    .get(&spec.manifest.name)
                    .is_none_or(|plugin| plugin.enabled);
                self.set_plugin_state(
                    spec,
                    if enabled {
                        PluginState::Inactive
                    } else {
                        PluginState::Disabled
                    },
                );
            }
            for plugin in before
                .into_iter()
                .filter(|plugin| was_active.contains(&plugin.name) && !catalog.contains(&plugin.name))
            {
                self.set_plugin_info_state(plugin, PluginState::Disabled);
            }
            self.host.lock().unwrap().take();
            was_active
        };
        self.activate_locked(|spec| {
            spec.manifest.activate == Activate::Startup || was_active.contains(&spec.manifest.name)
        })
        .await;
        settings::apply_config_defaults(&self.hub, &self.config()).map_err(ErrorObject::internal)?;
        Ok(())
    }

    pub async fn restart(&self, name: &str, enabled: bool) -> RpcResult<PluginInfo> {
        let _reload = self.reload_lock.read().await;
        {
            let _loading = self.loading.lock().await;
            self.refresh_catalog()
                .map_err(|e| ErrorObject::internal(format!("{e:#}")))?;
            let spec = self.specs.lock().unwrap().get(name).cloned();
            let spec = spec.ok_or_else(|| ErrorObject::not_found(format!("there is no plugin {name}")))?;
            self.unload(name).await;
            self.set_plugin_state(
                &spec,
                if enabled {
                    PluginState::Inactive
                } else {
                    PluginState::Disabled
                },
            );
        }
        if enabled {
            self.activate_loads(|spec| spec.manifest.name == name).await;
        }
        self.hub
            .read(|s| s.plugins.iter().find(|p| p.name == name).cloned())
            .ok_or_else(|| ErrorObject::not_found(format!("there is no plugin {name}")))
    }

    pub async fn unload_all(&self) {
        let plugins = self.hub.read(|s| s.plugins.clone());
        for plugin in plugins {
            self.unload(&plugin.name).await;
        }
    }

    pub async fn invoke(
        &self,
        entry: &Entry,
        handler: &str,
        args: Value,
        cancel: &CancellationToken,
    ) -> OpResult {
        self.invoke_serialized(entry, handler, args.to_string(), cancel)
            .await
    }

    pub async fn invoke_serialized(
        &self,
        entry: &Entry,
        handler: &str,
        args: String,
        cancel: &CancellationToken,
    ) -> OpResult {
        let id = entry
            .offer
            .handlers
            .get(handler)
            .ok_or_else(|| PluginError::new(format!("{} has no {handler} handler", entry.offer.name)))?;
        let host = self.host()?;
        host.invoke_serialized(&entry.plugin, *id, args, cancel.child_token())
            .await
    }

    pub fn slot(&self, kind: Kind, plugin: &str) -> Option<Entry> {
        self.registry.lock().unwrap().of_plugin(kind, plugin)
    }

    pub async fn run_hooks(
        &self,
        name: &str,
        payload: Value,
        cancel: &CancellationToken,
    ) -> Result<Value, String> {
        self.run_hooks_tracking(name, payload, cancel)
            .await
            .map(|(payload, _)| payload)
    }

    fn hook_entries(&self, name: &str) -> Vec<Entry> {
        self.registry
            .lock()
            .unwrap()
            .all(Kind::Hook)
            .filter(|e| e.offer.name == name)
            .cloned()
            .collect()
    }

    pub async fn run_hooks_tracking(
        &self,
        name: &str,
        payload: Value,
        cancel: &CancellationToken,
    ) -> Result<(Value, bool), String> {
        let hooks = self.hook_entries(name);
        let ran = !hooks.is_empty();
        let payload = self.run_hook_list(name, payload, hooks, cancel).await?;
        Ok((payload, ran))
    }

    /// Runs hooks without evaluating `payload` when no hook is registered. Large model requests
    /// use this so the common hookless path does not clone the conversation only to discard it.
    pub async fn run_hooks_lazy(
        &self,
        name: &str,
        payload: impl FnOnce() -> Value,
        cancel: &CancellationToken,
    ) -> Result<Option<Value>, String> {
        let hooks = self.hook_entries(name);
        if hooks.is_empty() {
            return Ok(None);
        }
        let payload = self.run_hook_list(name, payload(), hooks, cancel).await?;
        Ok(Some(payload))
    }

    async fn run_hook_list(
        &self,
        name: &str,
        mut payload: Value,
        hooks: Vec<Entry>,
        cancel: &CancellationToken,
    ) -> Result<Value, String> {
        for hook in hooks {
            match self.invoke(&hook, "run", payload.clone(), cancel).await {
                Ok(Value::Object(patch)) => {
                    if let Some(reason) = patch.get("deny").and_then(Value::as_str) {
                        return Err(reason.to_owned());
                    }
                    for (key, value) in patch {
                        payload[key] = value;
                    }
                }
                Ok(_) => {}
                Err(e) if matches!(name, "prompt.submit" | "tool.before" | "tool.access") => {
                    return Err(format!("a {name} hook of {} failed: {e}", hook.plugin));
                }
                Err(e) if e.is_abort() => {}
                Err(e) => self.hub.notify(
                    &hook.plugin,
                    NoticeLevel::Warning,
                    format!("the {name} hook failed: {e}"),
                ),
            }
        }
        Ok(payload)
    }

    pub fn commands(&self) -> Vec<CommandInfo> {
        let mut commands = BTreeMap::new();
        for spec in self.available() {
            for (name, description) in &spec.manifest.commands {
                let info = CommandInfo {
                    name: name.clone(),
                    description: description.clone(),
                    plugin: spec.manifest.name.clone(),
                };
                commands.insert(name.clone(), info);
            }
        }
        for entry in self.unique(Kind::Command) {
            let info = CommandInfo {
                name: entry.offer.name.clone(),
                description: entry.offer.spec["description"]
                    .as_str()
                    .unwrap_or_default()
                    .into(),
                plugin: entry.plugin,
            };
            commands.insert(entry.offer.name, info);
        }
        commands.into_values().collect()
    }

    pub async fn run_command(
        &self,
        name: &str,
        args: &str,
        cancel: &CancellationToken,
    ) -> RpcResult<CommandResult> {
        let find = || self.find(Kind::Command, name);
        if find().is_none() {
            self.activate(|spec| spec.manifest.commands.contains_key(name))
                .await;
        }
        let command = find().ok_or_else(|| ErrorObject::not_found(format!("there is no command /{name}")))?;
        let output = self.invoke(&command, "run", json!({"args": args}), cancel).await;
        let output = output.map_err(|e| ErrorObject::internal(format!("/{name}: {e}")))?;
        match output {
            Value::Null => Ok(CommandResult::Output(String::new())),
            Value::String(output) => Ok(CommandResult::Output(output)),
            Value::Object(object) => match object.get("prompt").and_then(Value::as_str) {
                Some(prompt) => Ok(CommandResult::Prompt(prompt.to_owned())),
                None => Err(ErrorObject::internal(format!(
                    "/{name}: a command must return text or an object with a prompt string"
                ))),
            },
            _ => Err(ErrorObject::internal(format!(
                "/{name}: a command must return text or an object with a prompt string"
            ))),
        }
    }

    pub async fn provider(&self, id: &str) -> OpResult<Entry> {
        let find = || self.find(Kind::Provider, id);
        let declares = |spec: &PluginSpec| spec.manifest.providers.iter().any(|p| p == id);
        if find().is_none() {
            self.activate(declares).await;
        }
        if find().is_none() {
            self.activate(|spec| !spec.manifest.providers.is_empty()).await;
        }
        find().ok_or_else(|| PluginError::new(format!("no plugin provides the models of {id}")))
    }

    pub async fn models(&self) -> Vec<String> {
        self.activate(|spec| !spec.manifest.providers.is_empty()).await;
        let providers = self.unique(Kind::Provider);
        let lists = providers
            .iter()
            .filter(|p| p.offer.handlers.contains_key("models"))
            .map(async |provider| {
                let id = &provider.offer.name;
                match self.invoke(provider, "models", Value::Null, &self.shutdown).await {
                    Ok(models) => {
                        let models = models.as_array().cloned().unwrap_or_default();
                        models
                            .iter()
                            .filter_map(Value::as_str)
                            .map(|m| format!("{id}/{m}"))
                            .collect()
                    }
                    Err(e) => {
                        tracing::info!("cannot list the models of {id}: {e}");
                        Vec::new()
                    }
                }
            });
        future::join_all(lists).await.concat()
    }
}
