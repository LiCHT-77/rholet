//! Host operations of the MCP plugin.

use crate::session::Session;
use rholet_mcp::{
    AppCsp, AppHost, ClientFeatures, ConnectError, Connection, Endpoint, HttpEndpoint, ServerConfig, SignIn,
};
use rholet_plugin::{PluginError, host::OpResult};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

const CLOSE_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Clone)]
pub enum McpResource {
    Connection(Arc<Connection>),
    SignIn(Arc<SignIn>),
    Apps(Arc<AppHost>),
}

pub struct McpHandle {
    pub plugin: String,
    pub resource: McpResource,
}

#[derive(Deserialize)]
struct Connect {
    name: String,
    server: ServerConfig,
    client: ClientFeatures,
}

#[derive(Deserialize)]
struct StartSignIn {
    server: ServerConfig,
    challenge: Option<String>,
}

#[derive(Deserialize)]
struct Respond {
    id: u64,
    result: Value,
}

fn parse<T: DeserializeOwned>(args: Value) -> OpResult<T> {
    Ok(serde_json::from_value(args)?)
}

fn http(server: &ServerConfig) -> OpResult<&HttpEndpoint> {
    match &server.endpoint {
        Endpoint::Http(server) => Ok(server),
        Endpoint::Stdio { .. } => Err(PluginError::new(
            "only servers with a url use sign-in; a command gets its credentials from env",
        )),
    }
}

fn failed(e: anyhow::Error) -> PluginError {
    PluginError::new(format!("{e:#}"))
}

impl Session {
    fn keep_mcp(&self, plugin: String, resource: McpResource) -> u32 {
        // Never used twice, so that a late answer cannot reach the connection that came after.
        static NEXT: AtomicU32 = AtomicU32::new(1);
        let rid = NEXT.fetch_add(1, Ordering::Relaxed);
        self.mcp
            .lock()
            .unwrap()
            .insert(rid, McpHandle { plugin, resource });
        rid
    }

    fn mcp_resource(&self, plugin: &str, args: &Value) -> OpResult<McpResource> {
        let rid = args["rid"].as_u64().unwrap_or_default() as u32;
        let open = self.mcp.lock().unwrap();
        let handle = open.get(&rid).filter(|handle| handle.plugin == plugin);
        handle
            .map(|handle| handle.resource.clone())
            .ok_or_else(|| PluginError::new("the connection is closed"))
    }

    fn mcp_connection(&self, plugin: &str, args: &Value) -> OpResult<Arc<Connection>> {
        match self.mcp_resource(plugin, args)? {
            McpResource::Connection(connection) => Ok(connection),
            _ => Err(PluginError::new("the connection is closed")),
        }
    }

    fn mcp_sign_in(&self, plugin: &str, args: &Value) -> OpResult<Arc<SignIn>> {
        match self.mcp_resource(plugin, args)? {
            McpResource::SignIn(sign_in) => Ok(sign_in),
            _ => Err(PluginError::new("the sign-in ended")),
        }
    }

    fn mcp_apps(&self, plugin: &str, args: &Value) -> OpResult<Arc<AppHost>> {
        match self.mcp_resource(plugin, args)? {
            McpResource::Apps(apps) => Ok(apps),
            _ => Err(PluginError::new("the page of the apps is closed")),
        }
    }

    pub(crate) async fn call_mcp(self: Arc<Self>, plugin: String, op: &str, args: Value) -> OpResult {
        match op {
            "connect" => {
                let Connect { name, server, client } = parse(args)?;
                let cwd = self.hub.read(|s| s.meta.cwd.clone());
                match Connection::open(&name, &server, client, Path::new(&cwd), &self.paths).await {
                    Ok(connection) => {
                        let server = connection.server().clone();
                        let rid = self.keep_mcp(plugin, McpResource::Connection(connection.into()));
                        Ok(json!({"rid": rid, "server": server}))
                    }
                    Err(ConnectError::Unauthorized { challenge }) => {
                        Ok(json!({"unauthorized": challenge.unwrap_or_default()}))
                    }
                    Err(e) => Err(PluginError::new(e)),
                }
            }
            "request" => {
                let connection = self.mcp_connection(&plugin, &args)?;
                let outcome = connection.request(parse(args)?).await;
                Ok(json!(outcome.map_err(PluginError::new)?))
            }
            "next_event" => {
                let connection = self.mcp_connection(&plugin, &args)?;
                Ok(json!(connection.next_event().await))
            }
            "respond" => {
                let connection = self.mcp_connection(&plugin, &args)?;
                let Respond { id, result } = parse(args)?;
                connection.respond(id, result).map_err(PluginError::new)?;
                Ok(Value::Null)
            }
            "close" => {
                let resource = self.mcp_resource(&plugin, &args)?;
                let rid = args["rid"].as_u64().unwrap_or_default() as u32;
                self.mcp.lock().unwrap().remove(&rid);
                match resource {
                    McpResource::Connection(connection) => connection.close().await,
                    McpResource::SignIn(sign_in) => sign_in.close().await,
                    McpResource::Apps(_) => {}
                }
                Ok(Value::Null)
            }
            "sign_in" => {
                let StartSignIn { server, challenge } = parse(args)?;
                let challenge = challenge.filter(|challenge| !challenge.is_empty());
                let sign_in = SignIn::start(&self.paths, http(&server)?, challenge.as_deref()).await;
                let sign_in = sign_in.map_err(failed)?;
                let url = sign_in.url().to_owned();
                let rid = self.keep_mcp(plugin, McpResource::SignIn(sign_in.into()));
                Ok(json!({"rid": rid, "url": url}))
            }
            "sign_in_finished" => {
                let sign_in = self.mcp_sign_in(&plugin, &args)?;
                sign_in.finish().await.map_err(failed)?;
                Ok(Value::Null)
            }
            "sign_in_paste" => {
                let address = args["address"].as_str().unwrap_or_default();
                let sign_in = self.mcp_sign_in(&plugin, &args)?;
                sign_in.paste(address).map_err(failed)?;
                Ok(Value::Null)
            }
            "sign_out" => {
                let server: ServerConfig = parse(args["server"].clone())?;
                let removed = rholet_mcp::sign_out(&self.paths, http(&server)?);
                Ok(removed.map_err(failed)?.into())
            }
            "apps_open" => {
                let apps = AppHost::start().await.map_err(failed)?;
                let url = apps.url();
                let rid = self.keep_mcp(plugin, McpResource::Apps(apps.into()));
                Ok(json!({"rid": rid, "url": url}))
            }
            "apps_sandbox" => {
                let apps = self.mcp_apps(&plugin, &args)?;
                let mut csp: AppCsp = parse(args["csp"].clone())?;
                let refused = csp.sanitize();
                let url = apps.sandbox(&csp).map_err(failed)?;
                Ok(json!({"url": url, "csp": csp, "refused": refused}))
            }
            "apps_close_sandbox" => {
                let apps = self.mcp_apps(&plugin, &args)?;
                apps.close_sandbox(args["url"].as_str().unwrap_or_default());
                Ok(Value::Null)
            }
            "apps_send" => {
                let apps = self.mcp_apps(&plugin, &args)?;
                Ok(apps.send(args["message"].clone()).into())
            }
            "apps_next_event" => {
                let apps = self.mcp_apps(&plugin, &args)?;
                Ok(json!(apps.next_event().await))
            }
            _ => Err(PluginError::new(format!("unknown operation: mcp.{op}"))),
        }
    }

    /// Lets servers end cleanly before the runtime that serves them goes away.
    pub async fn close_mcp(&self) {
        let open: Vec<_> = self.mcp.lock().unwrap().drain().collect();
        let closing = open.iter().filter_map(|(_, handle)| match &handle.resource {
            McpResource::Connection(connection) => Some(connection.close()),
            _ => None,
        });
        let closing = futures_util::future::join_all(closing);
        if tokio::time::timeout(CLOSE_TIMEOUT, closing).await.is_err() {
            tracing::warn!("some MCP servers did not stop in time");
        }
    }
}
