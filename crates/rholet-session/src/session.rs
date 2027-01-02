use crate::{
    approvals::Approvals, elicitations::Elicitations, exec::Execs, hub::Hub, mcp::Mcp, plugins::Plugins,
    prompts::Prompts, sessions::Connections, telemetry::Telemetry, tools::Tools, turn::Turns,
};
use rholet_client::LocalBroker;
use rholet_plugin::HostOps;
use rholet_store::{Config, Paths};
use std::sync::{Arc, Weak};
use tokio_util::sync::CancellationToken;

/// The parts of a session. Each part guards its own state and holds the parts it depends on.
pub struct Session {
    pub paths: Paths,
    pub hub: Arc<Hub>,
    pub telemetry: Telemetry,
    pub shutdown: CancellationToken,
    pub approvals: Arc<Approvals>,
    pub elicitations: Elicitations,
    pub execs: Arc<Execs>,
    pub connections: Arc<Connections>,
    pub mcp: Arc<Mcp>,
    pub plugins: Arc<Plugins>,
    pub tools: Arc<Tools>,
    pub turns: Arc<Turns>,
    pub prompts: Prompts,
}

impl Session {
    /// `ops` are the operations that plugins call, which reach back into this session.
    pub fn new(
        hub: Hub,
        config: Config,
        paths: Paths,
        broker: LocalBroker,
        telemetry: Telemetry,
        ops: Weak<dyn HostOps>,
    ) -> Self {
        let hub = Arc::new(hub);
        let shutdown = CancellationToken::new();
        let approvals = Arc::new(Approvals::new(hub.clone(), shutdown.clone()));
        let connections = Arc::new(Connections::new(hub.clone(), broker));
        let mcp = Arc::new(Mcp::new(hub.clone(), paths.clone()));
        let plugins = Arc::new(Plugins::new(
            hub.clone(),
            paths.clone(),
            config,
            connections.clone(),
            mcp.clone(),
            ops,
            shutdown.clone(),
        ));
        let tools = Arc::new(Tools::new(
            hub.clone(),
            plugins.clone(),
            approvals.clone(),
            telemetry.clone(),
        ));
        let turns = Arc::new(Turns::new(
            hub.clone(),
            plugins.clone(),
            tools.clone(),
            telemetry.clone(),
            shutdown.clone(),
        ));
        Self {
            elicitations: Elicitations::new(hub.clone(), shutdown.clone()),
            execs: Arc::new(Execs::new(hub.clone(), paths.clone())),
            prompts: Prompts::new(hub.clone(), plugins.clone(), turns.clone(), shutdown.clone()),
            paths,
            hub,
            telemetry,
            shutdown,
            approvals,
            connections,
            mcp,
            plugins,
            tools,
            turns,
        }
    }

    pub fn is_busy(&self) -> bool {
        self.prompts.is_submitting()
            || self.turns.current().is_some()
            || self.hub.read(|s| s.turn.is_some() || !s.queue.is_empty())
    }
}
