pub const GET: &str = "session.get";
pub const HISTORY: &str = "session.history";
pub const EVENTS: &str = "session.events";
pub const SUMMARY: &str = "session.summary";
pub const SUBSCRIBE: &str = "session.subscribe";
pub const UNSUBSCRIBE: &str = "session.unsubscribe";
pub const PROMPT: &str = "session.prompt";
pub const CANCEL: &str = "session.cancel";
pub const UPDATE: &str = "session.update";
pub const CONFIG_RELOAD: &str = "config.reload";
pub const WAIT: &str = "session.wait";
pub const SHUTDOWN: &str = "session.shutdown";
pub const APPROVAL_LIST: &str = "approval.list";
pub const APPROVAL_RESPOND: &str = "approval.respond";
pub const ELICITATION_LIST: &str = "elicitation.list";
pub const ELICITATION_RESPOND: &str = "elicitation.respond";
pub const COMMAND_LIST: &str = "command.list";
pub const COMMAND_RUN: &str = "command.run";
pub const TOOL_LIST: &str = "tool.list";
pub const EXEC_LIST: &str = "exec.list";
pub const EXEC_WAIT: &str = "exec.wait";
pub const EXEC_READ: &str = "exec.read";
pub const EXEC_STOP: &str = "exec.stop";
pub const MODEL_LIST: &str = "model.list";
pub const PLUGIN_LIST: &str = "plugin.list";
pub const PLUGIN_ENABLE: &str = "plugin.enable";
pub const PLUGIN_DISABLE: &str = "plugin.disable";
pub const PLUGIN_RELOAD: &str = "plugin.reload";
pub const PLUGIN_CALL: &str = "plugin.call";
pub const DISCOVER: &str = "rpc.discover";

pub const ALL: &[&str] = &[
    GET,
    HISTORY,
    EVENTS,
    SUMMARY,
    SUBSCRIBE,
    UNSUBSCRIBE,
    PROMPT,
    CANCEL,
    UPDATE,
    CONFIG_RELOAD,
    WAIT,
    SHUTDOWN,
    APPROVAL_LIST,
    APPROVAL_RESPOND,
    ELICITATION_LIST,
    ELICITATION_RESPOND,
    COMMAND_LIST,
    COMMAND_RUN,
    TOOL_LIST,
    EXEC_LIST,
    EXEC_WAIT,
    EXEC_READ,
    EXEC_STOP,
    MODEL_LIST,
    PLUGIN_LIST,
    PLUGIN_ENABLE,
    PLUGIN_DISABLE,
    PLUGIN_RELOAD,
    PLUGIN_CALL,
    DISCOVER,
];
