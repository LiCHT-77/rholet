pub mod catalog;
mod error;
pub mod host;
pub mod install;
mod modules;
mod ops;
pub mod registry;
pub mod transpile;

pub use catalog::{Activate, Manifest, PluginSpec};
pub use error::{OpResult, PluginError};
pub use host::{HostOps, Limits, PluginHost};

pub const SDK_TYPES: &str = include_str!("../../../sdk/index.d.ts");
