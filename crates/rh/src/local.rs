use crate::account;
use crate::args;
use crate::plugin;
use crate::stdio;
use anyhow::{Context, Result, bail};
use rholet_client::{LocalBroker, gateway};
use rholet_store::{Config, Index, Paths, config::find_project};
use std::{env, fs, path::Path};
use tokio::net::TcpListener;

pub async fn run(
    paths: &Paths,
    broker: LocalBroker,
    command: args::LocalCommand,
    remote: bool,
) -> Result<()> {
    if remote {
        bail!("{} works on the local machine only", command.name());
    }
    match command {
        args::LocalCommand::Serve { listen, print_token } => serve(paths, broker, &listen, print_token).await,
        args::LocalCommand::Plugin(command) => plugin::run(paths, command),
        args::LocalCommand::Login {
            provider,
            another,
            no_browser,
            issuer,
        } => {
            account::login(
                paths,
                provider.as_deref(),
                issuer.as_deref(),
                another,
                !no_browser,
            )
            .await
        }
        args::LocalCommand::Logout { provider } => account::logout(paths, provider.as_deref()).await,
        args::LocalCommand::Trust { dir, remove } => trust(paths, &dir, remove),
        args::LocalCommand::Config(command) => config(paths, command),
    }
}

async fn serve(paths: &Paths, broker: LocalBroker, listen: &str, print_token: bool) -> Result<()> {
    let token = gateway::token(paths)?;
    if print_token {
        return stdio::print(token);
    }
    let listener = TcpListener::bind(listen)
        .await
        .with_context(|| format!("cannot listen on {listen}"))?;
    let address = listener.local_addr()?;
    if !address.ip().is_loopback() {
        eprintln!("rh: the connection is not encrypted; put a TLS proxy in front of {address}");
    }
    stdio::print(format!("ws://{address}"))?;
    gateway::serve(listener, token, broker).await
}

fn trust(paths: &Paths, dir: &Path, remove: bool) -> Result<()> {
    let dir = fs::canonicalize(dir)?;
    let index = Index::open(paths)?;
    if remove {
        index.untrust(&dir)
    } else {
        index.trust(&dir)
    }
}

fn config(paths: &Paths, command: args::ConfigCommand) -> Result<()> {
    match command {
        args::ConfigCommand::Path => stdio::print(paths.config_file().display()),
        args::ConfigCommand::Show => {
            let cwd = env::current_dir()?;
            let index = Index::open(paths)?;
            let trusted = |dir: &Path| index.is_trusted(dir).unwrap_or(false);
            let config = Config::load(paths, find_project(&cwd).filter(|dir| trusted(dir)))?;
            stdio::print(serde_json::to_string_pretty(&config)?.trim_end())
        }
    }
}
