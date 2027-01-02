//! Host operations on other sessions.

use crate::args;
use crate::hub;
use rholet_client::{LocalBroker, Notification, RpcClient, check_compatible_session};
use rholet_plugin::{OpResult, PluginError};
use rholet_protocol::{
    ErrorObject,
    method::{CreateParams, notification},
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
};
use tokio::sync::{self, mpsc};

struct Connection {
    plugin: String,
    rpc: RpcClient,
    notifications: Arc<sync::Mutex<mpsc::Receiver<Notification>>>,
}

pub struct Connections {
    hub: Arc<hub::Hub>,
    broker: LocalBroker,
    open: Mutex<HashMap<u32, Connection>>,
}

impl Connections {
    pub fn new(hub: Arc<hub::Hub>, broker: LocalBroker) -> Self {
        Self {
            hub,
            broker,
            open: Default::default(),
        }
    }

    pub async fn stop_children(&self) {
        let id = self.hub.read(|s| s.meta.id.clone());
        if let Err(e) = self.broker.stop_children(&id).await {
            tracing::error!("cannot stop the sessions started by this one: {e:#}");
        }
    }

    pub fn forget(&self, plugin: &str) {
        self.open.lock().unwrap().retain(|_, c| c.plugin != plugin);
    }

    pub async fn call(&self, plugin: String, op: &str, args: Value) -> OpResult {
        match op {
            "list" => Ok(json!(self.broker.list().await.map_err(args::failed)?)),
            "create" => {
                let params: CreateParams = args::parse(args)?;
                let cwd = params
                    .cwd
                    .unwrap_or_else(|| self.hub.read(|s| s.meta.cwd.clone()));
                let params = CreateParams {
                    cwd: Some(cwd),
                    ..params
                };
                let id = self.broker.create(params).await.map_err(args::failed)?;
                Ok(json!({"session_id": id}))
            }
            "stop" | "delete" | "connect" => {
                let id = args::text(&args, "session_id")?.as_str().into();
                if op == "stop" {
                    return Ok(json!(self.broker.stop(&id).await.map_err(args::failed)?));
                }
                if op == "delete" {
                    return Ok(json!(self.broker.delete(&id).await.map_err(args::failed)?));
                }
                let (rpc, notifications) =
                    RpcClient::new(self.broker.connect(&id).await.map_err(args::failed)?);
                check_compatible_session(&rpc, &id)
                    .await
                    .map_err(|e| PluginError::new(e.message))?;
                let connection = Connection {
                    plugin,
                    rpc,
                    notifications: Arc::new(sync::Mutex::new(notifications)),
                };
                static NEXT: AtomicU32 = AtomicU32::new(1);
                let rid = NEXT.fetch_add(1, Ordering::Relaxed);
                self.open.lock().unwrap().insert(rid, connection);
                Ok(rid.into())
            }
            "call" => {
                let method = args::text(&args, "method")?;
                let rpc = self.connection(&plugin, &args, |c| c.rpc.clone())?;
                let result = rpc.call(&method, args["params"].clone()).await;
                result.map_err(|e: ErrorObject| PluginError::new(e.message))
            }
            "next_event" => {
                let notifications = self.connection(&plugin, &args, |c| c.notifications.clone())?;
                let next = notifications.lock().await.recv().await;
                Ok(next.map_or(Value::Null, |n| match n.method.as_str() {
                    notification::EVENT => n.params,
                    other => json!({"type": other}),
                }))
            }
            _ => Err(PluginError::new(format!("unknown operation: sessions.{op}"))),
        }
    }

    pub fn close(&self, plugin: &str, args: &Value) {
        let rid = args["rid"].as_u64().unwrap_or_default() as u32;
        let mut open = self.open.lock().unwrap();
        if open.get(&rid).is_some_and(|c| c.plugin == plugin) {
            open.remove(&rid);
        }
    }

    fn connection<T>(&self, plugin: &str, args: &Value, pick: impl Fn(&Connection) -> T) -> OpResult<T> {
        let rid = args["rid"].as_u64().unwrap_or_default() as u32;
        let open = self.open.lock().unwrap();
        let connection = open.get(&rid).filter(|c| c.plugin == plugin);
        connection
            .map(pick)
            .ok_or_else(|| PluginError::new("the connection is closed"))
    }
}
