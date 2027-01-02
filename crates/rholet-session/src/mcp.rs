//! Host operations of the MCP plugin.

use crate::args;
use crate::hub;
use futures_util::future;
use rholet_mcp::{
    AppCsp, AppHost, ClientFeatures, ConnectError, Connection, Endpoint, HttpEndpoint, ServerConfig, SignIn,
    sign_out,
};
use rholet_plugin::{OpResult, PluginError};
use rholet_store::Paths;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};
use tokio::time;

const CLOSE_TIMEOUT: Duration = Duration::from_secs(8);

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

fn http(server: &ServerConfig) -> OpResult<&HttpEndpoint> {
    match &server.endpoint {
        Endpoint::Http(server) => Ok(server),
        Endpoint::Stdio { .. } => Err(PluginError::new(
            "only servers with a url use sign-in; a command gets its credentials from env",
        )),
    }
}

#[derive(Clone)]
enum Resource {
    Connection(Arc<Connection>),
    SignIn(Arc<SignIn>),
    Apps(Arc<AppHost>),
}

impl Resource {
    async fn close(&self) {
        match self {
            Self::Connection(connection) => connection.close().await,
            Self::SignIn(sign_in) => sign_in.close().await,
            Self::Apps(_) => {}
        }
    }
}

struct Handle {
    plugin: String,
    resource: Resource,
}

/// The connections, sign-ins and app pages that plugins hold open.
pub struct Mcp {
    hub: Arc<hub::Hub>,
    paths: Paths,
    open: Mutex<HashMap<u32, Handle>>,
}

impl Mcp {
    pub fn new(hub: Arc<hub::Hub>, paths: Paths) -> Self {
        Self {
            hub,
            paths,
            open: Default::default(),
        }
    }

    pub fn forget(&self, plugin: &str) {
        self.open
            .lock()
            .unwrap()
            .retain(|_, handle| handle.plugin != plugin);
    }

    fn keep(&self, plugin: String, resource: Resource) -> u32 {
        // Never used twice, so that a late answer cannot reach the connection that came after.
        static NEXT: AtomicU32 = AtomicU32::new(1);
        let rid = NEXT.fetch_add(1, Ordering::Relaxed);
        self.open.lock().unwrap().insert(rid, Handle { plugin, resource });
        rid
    }

    fn resource(&self, plugin: &str, args: &Value) -> OpResult<Resource> {
        let rid = args["rid"].as_u64().unwrap_or_default() as u32;
        let open = self.open.lock().unwrap();
        let handle = open.get(&rid).filter(|handle| handle.plugin == plugin);
        handle
            .map(|handle| handle.resource.clone())
            .ok_or_else(|| PluginError::new("the connection is closed"))
    }

    fn connection(&self, plugin: &str, args: &Value) -> OpResult<Arc<Connection>> {
        match self.resource(plugin, args)? {
            Resource::Connection(connection) => Ok(connection),
            _ => Err(PluginError::new("the connection is closed")),
        }
    }

    fn sign_in(&self, plugin: &str, args: &Value) -> OpResult<Arc<SignIn>> {
        match self.resource(plugin, args)? {
            Resource::SignIn(sign_in) => Ok(sign_in),
            _ => Err(PluginError::new("the sign-in ended")),
        }
    }

    fn apps(&self, plugin: &str, args: &Value) -> OpResult<Arc<AppHost>> {
        match self.resource(plugin, args)? {
            Resource::Apps(apps) => Ok(apps),
            _ => Err(PluginError::new("the page of the apps is closed")),
        }
    }

    pub async fn call(&self, plugin: String, op: &str, args: Value) -> OpResult {
        match op {
            "connect" => self.connect(plugin, args::parse(args)?).await,
            "request" => {
                let connection = self.connection(&plugin, &args)?;
                let outcome = connection.request(args::parse(args)?).await;
                Ok(json!(outcome.map_err(PluginError::new)?))
            }
            "next_event" => {
                let connection = self.connection(&plugin, &args)?;
                Ok(json!(connection.next_event().await))
            }
            "respond" => {
                let connection = self.connection(&plugin, &args)?;
                let Respond { id, result } = args::parse(args)?;
                connection.respond(id, result).map_err(PluginError::new)?;
                Ok(Value::Null)
            }
            "close" => {
                let resource = self.resource(&plugin, &args)?;
                let rid = args["rid"].as_u64().unwrap_or_default() as u32;
                self.open.lock().unwrap().remove(&rid);
                resource.close().await;
                Ok(Value::Null)
            }
            "sign_in" => {
                let StartSignIn { server, challenge } = args::parse(args)?;
                let challenge = challenge.filter(|challenge| !challenge.is_empty());
                let sign_in = SignIn::start(&self.paths, http(&server)?, challenge.as_deref()).await;
                let sign_in = sign_in.map_err(args::failed)?;
                let url = sign_in.url().to_owned();
                let rid = self.keep(plugin, Resource::SignIn(sign_in.into()));
                Ok(json!({"rid": rid, "url": url}))
            }
            "sign_in_finished" => {
                let sign_in = self.sign_in(&plugin, &args)?;
                sign_in.finish().await.map_err(args::failed)?;
                Ok(Value::Null)
            }
            "sign_in_paste" => {
                let address = args["address"].as_str().unwrap_or_default();
                let sign_in = self.sign_in(&plugin, &args)?;
                sign_in.paste(address).map_err(args::failed)?;
                Ok(Value::Null)
            }
            "sign_out" => {
                let server: ServerConfig = args::parse(args["server"].clone())?;
                let removed = sign_out(&self.paths, http(&server)?);
                Ok(removed.map_err(args::failed)?.into())
            }
            _ => match op.strip_prefix("apps_") {
                Some(op) => self.call_apps(plugin, op, args).await,
                None => Err(PluginError::new(format!("unknown operation: mcp.{op}"))),
            },
        }
    }

    async fn connect(&self, plugin: String, Connect { name, server, client }: Connect) -> OpResult {
        let cwd = self.hub.read(|s| s.meta.cwd.clone());
        match Connection::open(&name, &server, client, Path::new(&cwd), &self.paths).await {
            Ok(connection) => {
                let server = connection.server().clone();
                let rid = self.keep(plugin, Resource::Connection(connection.into()));
                Ok(json!({"rid": rid, "server": server}))
            }
            Err(ConnectError::Unauthorized { challenge }) => {
                Ok(json!({"unauthorized": challenge.unwrap_or_default()}))
            }
            Err(e) => Err(PluginError::new(e)),
        }
    }

    async fn call_apps(&self, plugin: String, op: &str, args: Value) -> OpResult {
        match op {
            "open" => {
                let apps = AppHost::start().await.map_err(args::failed)?;
                let url = apps.url();
                let rid = self.keep(plugin, Resource::Apps(apps.into()));
                Ok(json!({"rid": rid, "url": url}))
            }
            "sandbox" => {
                let apps = self.apps(&plugin, &args)?;
                let mut csp: AppCsp = args::parse(args["csp"].clone())?;
                let refused = csp.sanitize();
                let url = apps.sandbox(&csp).map_err(args::failed)?;
                Ok(json!({"url": url, "csp": csp, "refused": refused}))
            }
            "close_sandbox" => {
                let apps = self.apps(&plugin, &args)?;
                apps.close_sandbox(args["url"].as_str().unwrap_or_default());
                Ok(Value::Null)
            }
            "send" => {
                let apps = self.apps(&plugin, &args)?;
                Ok(apps.send(args["message"].clone()).into())
            }
            "next_event" => {
                let apps = self.apps(&plugin, &args)?;
                Ok(json!(apps.next_event().await))
            }
            _ => Err(PluginError::new(format!("unknown operation: mcp.apps_{op}"))),
        }
    }

    /// Lets servers end cleanly before the runtime that serves them goes away.
    pub async fn close_all(&self) {
        let open: Vec<_> = self.open.lock().unwrap().drain().collect();
        let closing = open.iter().filter_map(|(_, handle)| match &handle.resource {
            Resource::Connection(connection) => Some(connection.close()),
            _ => None,
        });
        let closing = future::join_all(closing);
        if time::timeout(CLOSE_TIMEOUT, closing).await.is_err() {
            tracing::warn!("some MCP servers did not stop in time");
        }
    }
}
