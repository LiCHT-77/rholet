//! Host operations on other sessions.

use crate::{
    args::{failed, parse, text},
    session::{Connection, Session},
};
use rholet_client::{RpcClient, check_compatible_session};
use rholet_plugin::{OpResult, PluginError};
use rholet_protocol::{
    ErrorObject,
    method::{CreateParams, notification},
};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicU32, Ordering},
};

impl Session {
    pub async fn call_sessions(&self, plugin: String, op: &str, args: Value) -> OpResult {
        match op {
            "list" => Ok(json!(self.broker.list().await.map_err(failed)?)),
            "create" => {
                let params: CreateParams = parse(args)?;
                let cwd = params
                    .cwd
                    .unwrap_or_else(|| self.hub.read(|s| s.meta.cwd.clone()));
                let params = CreateParams {
                    cwd: Some(cwd),
                    ..params
                };
                let id = self.broker.create(params).await.map_err(failed)?;
                Ok(json!({"session_id": id}))
            }
            "stop" | "delete" | "connect" => {
                let id = text(&args, "session_id")?.as_str().into();
                if op == "stop" {
                    return Ok(json!(self.broker.stop(&id).await.map_err(failed)?));
                }
                if op == "delete" {
                    return Ok(json!(self.broker.delete(&id).await.map_err(failed)?));
                }
                let (rpc, notifications) = RpcClient::new(self.broker.connect(&id).await.map_err(failed)?);
                check_compatible_session(&rpc, &id)
                    .await
                    .map_err(|e| PluginError::new(e.message))?;
                let connection = Connection {
                    plugin,
                    rpc,
                    notifications: Arc::new(tokio::sync::Mutex::new(notifications)),
                };
                static NEXT: AtomicU32 = AtomicU32::new(1);
                let rid = NEXT.fetch_add(1, Ordering::Relaxed);
                self.connections.lock().unwrap().insert(rid, connection);
                Ok(rid.into())
            }
            "call" => {
                let method = text(&args, "method")?;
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

    pub fn close_connection(&self, plugin: &str, args: &Value) {
        let rid = args["rid"].as_u64().unwrap_or_default() as u32;
        let mut open = self.connections.lock().unwrap();
        if open.get(&rid).is_some_and(|c| c.plugin == plugin) {
            open.remove(&rid);
        }
    }

    fn connection<T>(&self, plugin: &str, args: &Value, pick: impl Fn(&Connection) -> T) -> OpResult<T> {
        let rid = args["rid"].as_u64().unwrap_or_default() as u32;
        let open = self.connections.lock().unwrap();
        let connection = open.get(&rid).filter(|c| c.plugin == plugin);
        connection
            .map(pick)
            .ok_or_else(|| PluginError::new("the connection is closed"))
    }
}
