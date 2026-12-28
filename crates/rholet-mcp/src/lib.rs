//! Connections to Model Context Protocol servers. This crate speaks the protocol through the
//! official SDK and hands plain JSON to the plugin, which decides what to do with it.

mod apps;
pub mod auth;
pub mod config;
mod connection;
mod http;
mod skills;
mod store;

pub use apps::{AppCsp, AppEvent, AppHost};
pub use auth::{SignIn, sign_out};
pub use config::{Endpoint, HttpEndpoint, ServerConfig};
pub use connection::{ClientFeatures, ConnectError, Connection, Event, Outcome, Request};
pub use skills::verify_skill_file;
