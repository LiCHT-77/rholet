use crate::session::{CommandResult, EventLane, EventLanePush, Session};
use rholet_plugin::{
    Activate, Limits, PluginError, PluginHost, PluginSpec, catalog,
    host::OpResult,
    registry::{Entry, Kind},
};
use rholet_protocol::{ErrorObject, Event, NoticeLevel, PluginInfo, PluginState, RpcResult};
use rholet_store::{Config, Index, config::find_project};
use serde_json::{Value, json};
use std::{path::Path, sync::Arc, time::Duration};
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

fn lane_key(listener: &Entry) -> String {
    format!("{}:{}:{}", listener.plugin, listener.offer.name, listener.id)
}

pub fn load_config(paths: &rholet_store::Paths, cwd: &Path) -> anyhow::Result<(Config, Option<String>)> {
    let project = find_project(cwd);
    let trusted = match project {
        Some(dir) => Index::open(paths)?.is_trusted(dir)?,
        None => false,
    };
    let config = Config::load(paths, project.filter(|_| trusted))?;
    Ok((
        config,
        project.filter(|_| !trusted).map(|dir| dir.display().to_string()),
    ))
}

impl Session {
    pub fn refresh_catalog(&self) -> anyhow::Result<()> {
        let cwd = self.hub.read(|s| s.meta.cwd.clone());
        let (config, untrusted) = load_config(&self.paths, Path::new(&cwd))?;
        if let Some(dir) = untrusted {
            let text = format!("ignoring the project config in {dir}; run `rh trust {dir}` to use it");
            if !self.hub.read(|s| s.notices.iter().any(|n| n.text == text)) {
                self.notify("config", NoticeLevel::Warning, text);
            }
        }
        let (found, errors) = catalog::discover(&self.paths, &config);
        for (path, error) in errors {
            self.notify("plugins", NoticeLevel::Error, format!("{path}: {error:#}"));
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

    fn host(self: &Arc<Self>) -> OpResult<PluginHost> {
        if let Some(host) = self.host.lock().unwrap().as_ref() {
            return Ok(host.clone());
        }
        let limits = self.config().limits.clone();
        let limits = Limits {
            memory: limits.js_memory_mb * 1024 * 1024,
            busy: Duration::from_secs(limits.js_busy_seconds),
        };
        let cwd = self.hub.read(|s| s.meta.cwd.clone());
        let host = PluginHost::spawn(cwd.into(), limits, self.clone())?;
        let mut current = self.host.lock().unwrap();
        if let Some(existing) = current.as_ref() {
            return Ok(existing.clone());
        }
        *current = Some(host.clone());
        Ok(host)
    }

    pub async fn activate(self: &Arc<Self>, wanted: impl Fn(&PluginSpec) -> bool) {
        let _reload = self.reload_lock.read().await;
        self.activate_loads(wanted).await;
    }

    async fn activate_loads(self: &Arc<Self>, wanted: impl Fn(&PluginSpec) -> bool) {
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

    async fn activate_locked(self: &Arc<Self>, wanted: impl Fn(&PluginSpec) -> bool) {
        let missing = || {
            let mut specs = self.available();
            specs.retain(|s| wanted(s) && self.plugin_state(&s.manifest.name) == Some(PluginState::Inactive));
            specs
        };
        futures_util::future::join_all(missing().into_iter().map(|spec| self.load(spec))).await;
    }

    pub async fn activate_startup(self: &Arc<Self>) {
        self.activate(|spec| spec.manifest.activate == Activate::Startup)
            .await;
    }

    pub async fn activate_for_turn(self: &Arc<Self>) {
        let slots = self.config().slots.clone();
        let slots = [slots.agent_loop, slots.context, slots.permissions];
        self.activate(|spec| {
            spec.manifest.activate != Activate::Demand || slots.contains(&spec.manifest.name)
        })
        .await;
    }

    async fn load(self: &Arc<Self>, spec: PluginSpec) {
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
                self.notify(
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
        self.connections.lock().unwrap().retain(|_, c| c.plugin != name);
        self.mcp.lock().unwrap().retain(|_, handle| handle.plugin != name);
        for entry in removed {
            self.close_event_lane(&entry);
        }
    }

    pub fn close_event_lane(&self, listener: &Entry) {
        if let Some(lane) = self.event_lanes.lock().unwrap().remove(&lane_key(listener)) {
            lane.close();
        }
    }

    fn is_registered(&self, listener: &Entry) -> bool {
        let registry = self.registry.lock().unwrap();
        registry.all(listener.offer.kind).any(|e| e.id == listener.id)
    }

    fn event_lane(self: &Arc<Self>, listener: &Entry) -> Arc<EventLane> {
        const MAX_QUEUED_EVENTS: usize = 16;
        let key = lane_key(listener);
        let mut lanes = self.event_lanes.lock().unwrap();
        if let Some(lane) = lanes.get(&key) {
            return lane.clone();
        }
        let lane = Arc::new(EventLane::new(MAX_QUEUED_EVENTS));
        lanes.insert(key, lane.clone());
        drop(lanes);
        let session = self.clone();
        let listener = listener.clone();
        let worker_lane = lane.clone();
        tokio::spawn(async move {
            while let Some(event) = worker_lane.next().await {
                if !session.is_registered(&listener) {
                    break;
                }
                if let Err(e) = session
                    .invoke(&listener, "run", json!(event.clone()), &session.shutdown)
                    .await
                    && session.is_registered(&listener)
                {
                    tracing::warn!(
                        plugin = listener.plugin,
                        seq = event.seq,
                        kind = event.event.kind(),
                        "an event listener failed: {e}"
                    );
                    if event.event.is_durable() && event.event.kind() != "notice" {
                        session.notify(
                            &listener.plugin,
                            rholet_protocol::NoticeLevel::Warning,
                            format!(
                                "the {} event listener missed {} at sequence {}: {e}; resynchronize by replaying session.events from the beginning",
                                listener.offer.name,
                                event.event.kind(),
                                event.seq
                            ),
                        );
                    }
                }
            }
            // An event that was on its way when the listener went can have opened the lane again.
            session.close_event_lane(&listener);
        });
        lane
    }

    async fn unload(&self, name: &str) {
        self.forget(name);
        let host = self.host.lock().unwrap().as_ref().cloned();
        if let Some(host) = host {
            let _ = host.unload(name).await;
            // Until then the plugin thread could still run its code, which may have registered more.
            self.forget(name);
        }
    }

    pub fn apply_config_defaults(&self) -> Result<(), String> {
        fn default_update(
            current: &Option<String>,
            from_config: Option<bool>,
            configured: &Option<String>,
        ) -> Option<Option<String>> {
            match configured {
                Some(configured) => {
                    if current.as_ref() == Some(configured) {
                        return None;
                    }
                    let take = match from_config {
                        Some(from_config) => from_config,
                        // Journals written before provenance was recorded cannot distinguish an
                        // explicit value equal to the old default from a default. Preserve them.
                        None => current.is_none(),
                    };
                    take.then(|| Some(configured.clone()))
                }
                // Absence clears only values known to have come from configuration. Unknown
                // legacy values are still preserved because they may have been explicit.
                None => (current.is_some() && from_config == Some(true)).then_some(None),
            }
        }

        let config = self.config();
        self.hub.commit_if(|s| {
            let model = default_update(&s.meta.model, s.meta.model_from_config, &config.model);
            let effort = default_update(&s.meta.effort, s.meta.effort_from_config, &config.effort);
            let model_updated = model.is_some();
            let clear_model = matches!(model, Some(None));
            let model = model.flatten();
            let effort_updated = effort.is_some();
            let clear_effort = matches!(effort, Some(None));
            let effort = effort.flatten();
            (model_updated || effort_updated).then_some(Event::SessionUpdated {
                model_from_config: model_updated.then_some(true),
                effort_from_config: effort_updated.then_some(true),
                clear_model,
                clear_effort,
                title: None,
                model,
                effort,
            })
        })?;
        Ok(())
    }

    pub async fn reload_config(self: &Arc<Self>) -> RpcResult<()> {
        let busy = || {
            self.submissions.lock().unwrap().1 > 0
                || self.turn.lock().unwrap().is_some()
                || self.hub.read(|s| s.turn.is_some() || !s.queue.is_empty())
        };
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
            let catalog: std::collections::HashSet<_> =
                specs.iter().map(|spec| spec.manifest.name.clone()).collect();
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
        self.apply_config_defaults().map_err(ErrorObject::internal)?;
        Ok(())
    }

    pub async fn restart_plugin(self: &Arc<Self>, name: &str, enabled: bool) -> RpcResult<PluginInfo> {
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
        // `specs` lacks the plugins that left the configuration while they ran.
        let plugins = self.hub.read(|s| s.plugins.clone());
        for plugin in plugins {
            self.unload(&plugin.name).await;
        }
    }

    pub async fn invoke(
        self: &Arc<Self>,
        entry: &Entry,
        handler: &str,
        args: Value,
        cancel: &CancellationToken,
    ) -> OpResult {
        self.invoke_serialized(entry, handler, args.to_string(), cancel)
            .await
    }

    pub async fn invoke_serialized(
        self: &Arc<Self>,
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
        self: &Arc<Self>,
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
        self: &Arc<Self>,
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
        self: &Arc<Self>,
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
        self: &Arc<Self>,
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
                Err(e) => self.notify(
                    &hook.plugin,
                    NoticeLevel::Warning,
                    format!("the {name} hook failed: {e}"),
                ),
            }
        }
        Ok(payload)
    }

    pub async fn run_command(
        self: &Arc<Self>,
        name: &str,
        args: &str,
        cancel: &CancellationToken,
    ) -> RpcResult<CommandResult> {
        let find = || self.registry.lock().unwrap().find(Kind::Command, name);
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

    pub async fn provider(self: &Arc<Self>, id: &str) -> OpResult<Entry> {
        let find = || self.registry.lock().unwrap().find(Kind::Provider, id);
        let declares = |spec: &PluginSpec| spec.manifest.providers.iter().any(|p| p == id);
        if find().is_none() {
            self.activate(declares).await;
        }
        if find().is_none() {
            self.activate(|spec| !spec.manifest.providers.is_empty()).await;
        }
        find().ok_or_else(|| PluginError::new(format!("no plugin provides the models of {id}")))
    }

    pub async fn models(self: &Arc<Self>) -> Vec<String> {
        self.activate(|spec| !spec.manifest.providers.is_empty()).await;
        let providers = self.registry.lock().unwrap().unique(Kind::Provider);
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
        futures_util::future::join_all(lists).await.concat()
    }

    pub fn dispatch_events(self: &Arc<Self>) {
        let Some(mut events) = self.hub.tap() else { return };
        let session = self.clone();
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                let kind = event.event.kind();
                let listeners: Vec<_> = {
                    let registry = session.registry.lock().unwrap();
                    registry
                        .all(Kind::Event)
                        .filter(|e| [kind, "*"].contains(&&*e.offer.name))
                        .cloned()
                        .collect()
                };
                for listener in listeners {
                    let lane = session.event_lane(&listener);
                    match lane.push((*event).clone()) {
                        EventLanePush::Queued => lane
                            .overflow_notified
                            .store(false, std::sync::atomic::Ordering::Relaxed),
                        EventLanePush::VolatileDropped => {
                            tracing::debug!(
                                plugin = listener.plugin,
                                seq = event.seq,
                                kind = event.event.kind(),
                                "dropping a volatile event for a slow listener"
                            );
                        }
                        EventLanePush::DurableOverflow(event) => {
                            if event.event.kind() != "notice"
                                && !lane
                                    .overflow_notified
                                    .swap(true, std::sync::atomic::Ordering::Relaxed)
                            {
                                session.notify(
                                    &listener.plugin,
                                    rholet_protocol::NoticeLevel::Warning,
                                    format!(
                                        "the {} event listener is too slow and missed {} at sequence {}; resynchronize by replaying session.events from the beginning",
                                        listener.offer.name,
                                        event.event.kind(),
                                        event.seq
                                    ),
                                );
                            }
                        }
                        EventLanePush::Closed => {
                            tracing::warn!(plugin = listener.plugin, "cannot queue a plugin event");
                        }
                    }
                }
            }
        });
    }
}
