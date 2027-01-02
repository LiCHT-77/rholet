use serde::{Deserialize, Serialize};
use serde_json::Value;

pub type OpResult<T = Value> = Result<T, PluginError>;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, thiserror::Error)]
#[error("{message}")]
pub struct PluginError {
    #[serde(default = "PluginError::default_name")]
    pub name: String,
    pub message: String,
    #[serde(default)]
    pub retryable: bool,
}

impl PluginError {
    fn default_name() -> String {
        "Error".into()
    }
    pub fn new(message: impl ToString) -> Self {
        Self {
            name: Self::default_name(),
            message: message.to_string(),
            retryable: false,
        }
    }
    pub fn aborted() -> Self {
        Self {
            name: "AbortError".into(),
            message: "aborted".into(),
            retryable: false,
        }
    }
    pub fn is_abort(&self) -> bool {
        self.name == "AbortError"
    }
}

impl From<std::io::Error> for PluginError {
    fn from(e: std::io::Error) -> Self {
        Self::new(e)
    }
}

impl From<serde_json::Error> for PluginError {
    fn from(e: serde_json::Error) -> Self {
        Self::new(e)
    }
}
