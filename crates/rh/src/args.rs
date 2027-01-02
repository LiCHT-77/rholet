use clap::{Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

/// A coding agent whose sessions are processes of their own
///
/// Without a command, starts a session in the current directory and opens it.
#[derive(Parser)]
#[command(version, args_conflicts_with_subcommands = false)]
pub struct Args {
    #[command(subcommand)]
    pub command: Option<Command>,
    #[command(flatten)]
    pub new: SessionOptions,
    /// Work with the sessions of another machine: ssh://user@host, ws://host:port or wss://host
    #[arg(long, global = true, env = "RHOLET_REMOTE", value_name = "URL")]
    pub remote: Option<String>,
    /// Token for a WebSocket remote
    #[arg(long, global = true, env = "RHOLET_TOKEN", hide_env_values = true)]
    pub token: Option<String>,
    /// Name or path of rh on an SSH remote
    #[arg(long, global = true, env = "RHOLET_REMOTE_RH", value_name = "PATH")]
    pub remote_rh: Option<String>,
}

#[derive(clap::Args)]
pub struct SessionOptions {
    /// Model as provider/name. Defaults to `model` in config.json
    #[arg(short, long)]
    pub model: Option<String>,
    /// Reasoning effort passed to the model, such as low, medium, high, xhigh, max, or default
    #[arg(long)]
    pub effort: Option<String>,
    /// Title shown in the session list
    #[arg(long)]
    pub title: Option<String>,
    /// Working directory of the session
    #[arg(short = 'C', long, value_name = "DIR")]
    pub cwd: Option<PathBuf>,
}

#[derive(Clone, Copy, PartialEq, ValueEnum)]
pub enum OnApproval {
    /// Wait until any client answers
    Wait,
    Allow,
    Deny,
}

#[derive(clap::Args)]
pub struct Run {
    #[command(flatten)]
    pub new: SessionOptions,
    /// Continue this session instead of starting one
    #[arg(short, long)]
    pub session: Option<String>,
    /// Print every event as a line of JSON
    #[arg(long)]
    pub json: bool,
    /// What to do when a tool call needs approval
    #[arg(long, value_enum, default_value = "wait")]
    pub on_approval: OnApproval,
    /// The prompt, or stdin if there is none or it is -
    pub prompt: Vec<String>,
}

#[derive(clap::Args)]
pub struct ApprovalTarget {
    pub session: String,
    /// Needed when the session has more than one open approval
    pub approval: Option<String>,
}

#[derive(Subcommand)]
pub enum Command {
    #[command(flatten)]
    Session(SessionCommand),
    /// Serve the Agent Client Protocol on stdin and stdout
    Acp,
    /// Speak JSON-RPC on stdin and stdout, with the broker or with one session
    Connect { session: Option<String> },
    #[command(flatten)]
    Local(LocalCommand),
    /// Print a shell completion script
    Completions { shell: clap_complete::Shell },
    #[command(hide = true)]
    SessionHost { session: String },
}

#[derive(Subcommand)]
pub enum SessionCommand {
    /// Open a session, by default the latest one of this directory
    #[command(visible_alias = "a")]
    Attach { session: Option<String> },
    /// Start a session in the background and print its id
    New {
        #[command(flatten)]
        new: SessionOptions,
        prompt: Vec<String>,
    },
    /// Answer one prompt on stdout, then stop the session process
    Run(Run),
    /// List sessions
    #[command(visible_alias = "ls")]
    List {
        #[arg(long)]
        json: bool,
    },
    /// Send a prompt or a /command to a session
    Send {
        session: String,
        /// Wait for the answer and print it
        #[arg(short, long)]
        wait: bool,
        text: Vec<String>,
    },
    /// Print the conversation of a session
    Show {
        session: String,
        #[arg(long)]
        json: bool,
    },
    /// Print the events of a session as lines of JSON
    Events {
        session: String,
        /// Print the current state first
        #[arg(long)]
        snapshot: bool,
    },
    #[command(flatten)]
    Approval(ApprovalCommand),
    /// Cancel the running turn
    Cancel {
        session: String,
        /// Drop queued prompts as well
        #[arg(long)]
        all: bool,
    },
    /// Call a method of the public API and print the result
    Call {
        session: String,
        method: String,
        #[arg(default_value = "{}")]
        params: String,
    },
    /// Stop session processes. Their history stays and they can be opened again
    Stop {
        #[arg(required = true)]
        sessions: Vec<String>,
    },
    /// Delete sessions and their history
    Rm {
        #[arg(required = true)]
        sessions: Vec<String>,
    },
}

#[derive(Subcommand)]
pub enum ApprovalCommand {
    /// List open approvals
    Approvals {
        session: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Allow a tool call that waits for approval
    Approve {
        #[command(flatten)]
        target: ApprovalTarget,
        /// Also allow calls like it for the rest of the session
        #[arg(long)]
        always: bool,
    },
    /// Refuse a tool call that waits for approval
    Deny {
        #[command(flatten)]
        target: ApprovalTarget,
        /// Told to the model
        #[arg(long)]
        reason: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum LocalCommand {
    /// Accept WebSocket clients
    Serve {
        #[arg(long, default_value = "127.0.0.1:7433")]
        listen: String,
        /// Print the token clients need, and exit
        #[arg(long)]
        print_token: bool,
    },
    /// Manage plugins
    #[command(subcommand)]
    Plugin(PluginCommand),
    /// Sign in to a provider account
    Login {
        /// Provider such as chatgpt. Needed when more than one can sign in
        provider: Option<String>,
        /// Connect another account or workspace instead of the one used before
        #[arg(long)]
        another: bool,
        /// Only print the address to open
        #[arg(long)]
        no_browser: bool,
        #[arg(long, hide = true)]
        issuer: Option<String>,
    },
    /// Sign out of a provider account
    Logout {
        /// Provider such as chatgpt. Needed when more than one can sign in
        provider: Option<String>,
    },
    /// Use the .rholet/config.json of a directory
    Trust {
        #[arg(default_value = ".")]
        dir: PathBuf,
        /// Stop using it
        #[arg(long)]
        remove: bool,
    },
    /// Inspect the configuration
    #[command(subcommand)]
    Config(ConfigCommand),
}

impl LocalCommand {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Serve { .. } => "rh serve",
            Self::Plugin(_) => "rh plugin",
            Self::Login { .. } => "rh login",
            Self::Logout { .. } => "rh logout",
            Self::Trust { .. } => "rh trust",
            Self::Config(_) => "rh config",
        }
    }
}

#[derive(Subcommand)]
pub enum PluginCommand {
    /// List plugins
    List {
        #[arg(long)]
        json: bool,
    },
    /// Install from a Git URL, with an optional #ref, or link a local file or directory
    Install {
        source: String,
    },
    /// Update plugins that came from Git
    Update {
        name: Option<String>,
    },
    Remove {
        name: String,
    },
    Enable {
        name: String,
    },
    Disable {
        name: String,
    },
    /// Create a plugin to start from
    New {
        dir: PathBuf,
    },
}

#[derive(Subcommand)]
pub enum ConfigCommand {
    /// Print where the configuration file is
    Path,
    /// Print the configuration in effect here
    Show,
}
