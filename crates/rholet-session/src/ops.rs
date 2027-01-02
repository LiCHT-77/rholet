use crate::{
    args::{parse, text},
    codemode, schema,
    session::Session,
    settings,
};
use futures_util::future::BoxFuture;
use rholet_auth::ProviderAuth;
use rholet_plugin::{HostOps, OpResult, PluginError};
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
                ("turn", op) => self.turns.call(op, args).await,
                ("exec", op) => self.execs.call(op, args).await,
                ("model", op) => self.turns.call_model(op, args).await,
                ("sessions", op) => self.connections.call(plugin, op, args).await,
                ("mcp", op) => self.mcp.call(plugin, op, args).await,
                ("approvals", "request") => self.approvals.ask(args).await,
                ("elicitations", "request") => self.elicitations.ask(args).await,
                ("accounts", "get") => account(&self, args).await,
                ("codemode", "run") => codemode::run(self.clone(), plugin.clone(), args).await,
                _ => Err(PluginError::new(format!("unknown operation: {op}"))),
            }
        })
    }

    fn call_sync(&self, plugin: &str, op: &str, args: Value) -> OpResult {
        match op {
            "log" => log(plugin, &args)?,
            "notify" => {
                let level: NoticeLevel = parse(args["level"].clone())?;
                self.hub.notify(plugin, level, text(&args, "text")?);
            }
            "env" => return Ok(std::env::var(text(&args, "name")?).ok().into()),
            "register" | "unregister" | "tools.list" | "commands.list" => {
                return call_registry(self, plugin, op, args);
            }
            "messages" | "session.meta" | "session.update" | "state.get" | "state.set" => {
                return call_state(self, plugin, op, args);
            }
            "turn.open_calls" => {
                self.turns.active(&TurnId(text(&args, "turn_id")?))?;
                return Ok(json!(self.tools.open_calls()));
            }
            "schema.validate" => {
                let result = schema::validate_as(&text(&args, "what")?, &args["schema"], &args["value"]);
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
            "tool.output" => self
                .tools
                .output(CallId(text(&args, "call_id")?), &text(&args, "text")?),
            "stream.event" => {
                let stream = args["stream_id"].as_u64().unwrap_or_default() as u32;
                self.turns
                    .streams
                    .receive(stream, parse(args["event"].clone())?)?;
            }
            "sessions.close" => self.connections.close(plugin, &args),
            _ => return Err(PluginError::new(format!("unknown operation: {op}"))),
        }
        Ok(Value::Null)
    }
}

fn call_registry(session: &Session, plugin: &str, op: &str, args: Value) -> OpResult {
    match op {
        "register" => return Ok(session.plugins.register(plugin, parse(args)?)?.into()),
        "unregister" => session
            .plugins
            .unregister(plugin, args["id"].as_u64().unwrap_or_default() as u32),
        "tools.list" => return Ok(session.tools.definitions()),
        "commands.list" => return Ok(json!(session.plugins.commands())),
        _ => return Err(PluginError::new(format!("unknown operation: {op}"))),
    }
    Ok(Value::Null)
}

fn call_state(session: &Session, plugin: &str, op: &str, args: Value) -> OpResult {
    match op {
        "messages" => return Ok(json!(session.hub.read(|s| s.model_messages()))),
        "session.meta" => return Ok(json!(session.hub.read(|s| s.meta.clone()))),
        "session.update" => {
            let params: UpdateParams = parse(args)?;
            settings::update(&session.hub, params).map_err(|e| PluginError::new(e.message))?;
        }
        "state.get" => {
            let key = text(&args, "key")?;
            return Ok(session
                .hub
                .read(|s| s.plugin_state.get(plugin).and_then(|p| p.get(&key)).cloned())
                .into());
        }
        "state.set" => {
            let (key, value) = (text(&args, "key")?, args["value"].clone());
            session
                .hub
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

async fn account(session: &Session, args: Value) -> OpResult {
    let name = text(&args, "name")?;
    let entry = session.plugins.provider(&name).await?;
    let auth: Option<ProviderAuth> = parse(entry.offer.spec["auth"].clone())?;
    let auth = auth.ok_or_else(|| PluginError::new(format!("the provider {name} has no account sign-in")))?;
    let connection = auth.connect(&session.paths, &name).map_err(PluginError::new)?;
    let access = connection.access().await;
    Ok(json!(access.map_err(|e| PluginError {
        retryable: e.is_retryable(),
        ..PluginError::new(e)
    })?))
}
