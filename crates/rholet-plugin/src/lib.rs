pub mod catalog;
pub mod host;
pub mod install;
mod modules;
mod ops;
pub mod registry;
pub mod transpile;

pub use catalog::{Activate, Manifest, PluginSpec};
pub use host::{HostOps, Limits, PluginError, PluginHost};

pub const SDK_TYPES: &str = include_str!("../../../sdk/index.d.ts");
