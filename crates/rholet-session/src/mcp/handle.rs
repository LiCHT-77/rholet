use rholet_mcp::{AppHost, Connection, SignIn};
use std::sync::Arc;

#[derive(Clone)]
pub enum McpResource {
    Connection(Arc<Connection>),
    SignIn(Arc<SignIn>),
    Apps(Arc<AppHost>),
}

impl McpResource {
    pub async fn close(&self) {
        match self {
            Self::Connection(connection) => connection.close().await,
            Self::SignIn(sign_in) => sign_in.close().await,
            Self::Apps(_) => {}
        }
    }
}

pub struct McpHandle {
    pub plugin: String,
    pub resource: McpResource,
}
