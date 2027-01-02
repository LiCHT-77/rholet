//! Reads the arguments of host operations.

use rholet_plugin::{OpResult, PluginError};
use serde::de::DeserializeOwned;
use serde_json::Value;

pub fn parse<T: DeserializeOwned>(args: Value) -> OpResult<T> {
    Ok(serde_json::from_value(args)?)
}

pub fn text(args: &Value, key: &str) -> OpResult<String> {
    let value = args[key]
        .as_str()
        .ok_or_else(|| PluginError::new(format!("{key} must be a string")))?;
    Ok(value.to_owned())
}

pub fn failed(e: impl Into<anyhow::Error>) -> PluginError {
    PluginError::new(format!("{:#}", e.into()))
}
