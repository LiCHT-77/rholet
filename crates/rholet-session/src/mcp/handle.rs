use rholet_mcp::{AppHost, Connection, SignIn};
use std::sync::Arc;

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
