use crate::{
    args::{parse, text},
    session::Session,
};
use futures_util::future::BoxFuture;
use rholet_auth::ProviderAuth;
use rholet_plugin::{
    HostOps, OpResult, PluginError,
    registry::{Kind, Offer},
};
use rholet_protocol::{CallId, Event, NoticeLevel, TurnId, method::UpdateParams};
use serde_json::{Value, json};
use std::sync::Arc;

fn log(plugin: &str, args: &Value) -> OpResult<()> {
    let text = text(args, "text")?;
    match args["level"].as_str() {
        Some("error") => tracing::error!(plugin, "{text}"),
        Some("warn") => tracing::warn!(plugin, "{text}"),
        Some("debug") => tracing::debug!(plugin, "{text}"),
        _ => tracing::info!(plugin, "{text}"),
    }
    Ok(())
}

impl HostOps for Session {
    fn call(self: Arc<Self>, plugin: String, op: String, args: Value) -> BoxFuture<'static, OpResult> {
        Box::pin(async move {
            match op.split_once('.').unwrap_or_default() {
                ("turn", op) => self.call_turn(op, args).await,
                ("exec", op) => self.call_exec(op, args).await,
                ("model", op) => self.call_model(op, args).await,
                ("sessions", op) => self.call_sessions(plugin, op, args).await,
                ("mcp", op) => self.call_mcp(plugin, op, args).await,
                ("approvals", "request") => self.ask_approval(args).await,
                ("elicitations", "request") => self.ask_elicitation(args).await,
                ("accounts", "get") => self.account(args).await,
                ("codemode", "run") => crate::codemode::run(self.clone(), plugin.clone(), args).await,
                _ => Err(PluginError::new(format!("unknown operation: {op}"))),
            }
        })
    }

    fn call_sync(&self, plugin: &str, op: &str, args: Value) -> OpResult {
        match op {
            "log" => log(plugin, &args)?,
            "notify" => {
                let level: NoticeLevel = parse(args["level"].clone())?;
                self.notify(plugin, level, text(&args, "text")?);
            }
            "env" => return Ok(std::env::var(text(&args, "name")?).ok().into()),
            "register" | "unregister" | "tools.list" | "commands.list" => {
                return self.call_registry(plugin, op, args);
            }
            "messages" | "session.meta" | "session.update" | "state.get" | "state.set" => {
                return self.call_state(plugin, op, args);
            }
            "turn.open_calls" => {
                self.active_turn(&TurnId(text(&args, "turn_id")?))?;
                return Ok(json!(self.open_calls()));
            }
            "schema.validate" => {
                let result =
                    crate::schema::validate_as(&text(&args, "what")?, &args["schema"], &args["value"]);
                return Ok(json!(result.err()));
            }
            "mcp.verify_skill_file" => {
                let result = rholet_mcp::verify_skill_file(&args["skill"], &args["contents"]);
                return Ok(json!(result.err()));
            }
            "events.emit" => {
                let (name, payload) = (text(&args, "name")?, args["payload"].clone());
                let _ = self.hub.commit(Event::Custom {
                    plugin: plugin.into(),
                    name,
                    payload,
                });
            }
            "tool.output" => self.buffer_output(CallId(text(&args, "call_id")?), &text(&args, "text")?),
            "stream.event" => {
                let stream = args["stream_id"].as_u64().unwrap_or_default() as u32;
                self.stream_event(stream, parse(args["event"].clone())?)?;
            }
            "sessions.close" => self.close_connection(plugin, &args),
            _ => return Err(PluginError::new(format!("unknown operation: {op}"))),
        }
        Ok(Value::Null)
    }
}

impl Session {
    fn call_registry(&self, plugin: &str, op: &str, args: Value) -> OpResult {
        match op {
            "register" => {
                let offer: Offer = parse(args)?;
                let source = self.specs.lock().unwrap().get(plugin).map(|s| s.source);
                let source = source.ok_or_else(|| PluginError::new("the plugin was removed"))?;
                if offer.kind == Kind::Event {
                    self.listening.notify_one();
                }
                let kind = offer.kind;
                let id = self.registry.lock().unwrap().add(plugin, source, offer);
                if kind == Kind::Command {
                    let _ = self.hub.commit(Event::CommandsChanged);
                }
                return Ok(id.into());
            }
            "unregister" => {
                let removed = self
                    .registry
                    .lock()
                    .unwrap()
                    .remove(plugin, args["id"].as_u64().unwrap_or_default() as u32);
                if let Some(entry) = removed {
                    self.close_event_lane(&entry);
                    if entry.offer.kind == Kind::Command {
                        let _ = self.hub.commit(Event::CommandsChanged);
                    }
                }
            }
            "tools.list" => return Ok(self.tool_definitions()),
            "commands.list" => return Ok(json!(self.commands())),
            _ => return Err(PluginError::new(format!("unknown operation: {op}"))),
        }
        Ok(Value::Null)
    }

    fn call_state(&self, plugin: &str, op: &str, args: Value) -> OpResult {
        match op {
            "messages" => return Ok(json!(self.hub.read(|s| s.model_messages()))),
            "session.meta" => return Ok(json!(self.hub.read(|s| s.meta.clone()))),
            "session.update" => {
                let params: UpdateParams = parse(args)?;
                self.update(params).map_err(|e| PluginError::new(e.message))?;
            }
            "state.get" => {
                let key = text(&args, "key")?;
                return Ok(self
                    .hub
                    .read(|s| s.plugin_state.get(plugin).and_then(|p| p.get(&key)).cloned())
                    .into());
            }
            "state.set" => {
                let (key, value) = (text(&args, "key")?, args["value"].clone());
                self.hub
                    .commit_if(|s| {
                        let current = s
                            .plugin_state
                            .get(plugin)
                            .and_then(|p| p.get(&key))
                            .unwrap_or(&Value::Null);
                        (current != &value).then(|| Event::PluginStateChanged {
                            plugin: plugin.into(),
                            key,
                            value,
                        })
                    })
                    .map_err(PluginError::new)?;
            }
            _ => return Err(PluginError::new(format!("unknown operation: {op}"))),
        }
        Ok(Value::Null)
    }

    async fn account(self: &Arc<Self>, args: Value) -> OpResult {
        let name = text(&args, "name")?;
        let entry = self.provider(&name).await?;
        let auth: Option<ProviderAuth> = parse(entry.offer.spec["auth"].clone())?;
        let auth =
            auth.ok_or_else(|| PluginError::new(format!("the provider {name} has no account sign-in")))?;
        let connection = auth.connect(&self.paths, &name).map_err(PluginError::new)?;
        let access = connection.access().await;
        Ok(json!(access.map_err(|e| PluginError {
            retryable: e.is_retryable(),
            ..PluginError::new(e)
        })?))
    }
}
