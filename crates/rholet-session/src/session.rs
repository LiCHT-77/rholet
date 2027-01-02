use crate::approvals;
use crate::elicitations;
use crate::exec;
use crate::hub;
use crate::mcp;
use crate::plugins;
use crate::prompts;
use crate::sessions;
use crate::telemetry;
use crate::tools;
use crate::turn;
use rholet_client::LocalBroker;
use rholet_plugin::HostOps;
use rholet_store::{Config, Paths};
use std::sync::{Arc, Weak};
use tokio_util::sync::CancellationToken;

/// The parts of a session. Each part guards its own state and holds the parts it depends on.
pub struct Session {
    pub paths: Paths,
    pub hub: Arc<hub::Hub>,
    pub telemetry: telemetry::Telemetry,
    pub shutdown: CancellationToken,
    pub approvals: Arc<approvals::Approvals>,
    pub elicitations: elicitations::Elicitations,
    pub execs: Arc<exec::Execs>,
    pub connections: Arc<sessions::Connections>,
    pub mcp: Arc<mcp::Mcp>,
    pub plugins: Arc<plugins::Plugins>,
    pub tools: Arc<tools::Tools>,
    pub turns: Arc<turn::Turns>,
    pub prompts: prompts::Prompts,
}

impl Session {
    /// `ops` are the operations that plugins call, which reach back into this session.
    pub fn new(
        hub: hub::Hub,
        config: Config,
        paths: Paths,
        broker: LocalBroker,
        telemetry: telemetry::Telemetry,
        ops: Weak<dyn HostOps>,
    ) -> Self {
        let hub = Arc::new(hub);
        let shutdown = CancellationToken::new();
        let approvals = Arc::new(approvals::Approvals::new(hub.clone(), shutdown.clone()));
        let connections = Arc::new(sessions::Connections::new(hub.clone(), broker));
        let mcp = Arc::new(mcp::Mcp::new(hub.clone(), paths.clone()));
        let plugins = Arc::new(plugins::Plugins::new(
            hub.clone(),
            paths.clone(),
            config,
            connections.clone(),
            mcp.clone(),
            ops,
            shutdown.clone(),
        ));
        let tools = Arc::new(tools::Tools::new(
            hub.clone(),
            plugins.clone(),
            approvals.clone(),
            telemetry.clone(),
        ));
        let turns = Arc::new(turn::Turns::new(
            hub.clone(),
            plugins.clone(),
            tools.clone(),
            telemetry.clone(),
            shutdown.clone(),
        ));
        Self {
            elicitations: elicitations::Elicitations::new(hub.clone(), shutdown.clone()),
            execs: Arc::new(exec::Execs::new(hub.clone(), paths.clone())),
            prompts: prompts::Prompts::new(hub.clone(), plugins.clone(), turns.clone(), shutdown.clone()),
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
