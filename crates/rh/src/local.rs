use crate::{
    account,
    args::{ConfigCommand, LocalCommand},
    plugin,
    stdio::print,
};
use anyhow::{Context, Result, bail};
use rholet_client::{LocalBroker, gateway};
use rholet_store::{Config, Index, Paths, config::find_project};
use std::path::Path;
use tokio::net::TcpListener;

pub async fn run(paths: &Paths, broker: LocalBroker, command: LocalCommand, remote: bool) -> Result<()> {
    if remote {
        bail!("{} works on the local machine only", command.name());
    }
    match command {
        LocalCommand::Serve { listen, print_token } => serve(paths, broker, &listen, print_token).await,
        LocalCommand::Plugin(command) => plugin::run(paths, command),
        LocalCommand::Login {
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
        LocalCommand::Logout { provider } => account::logout(paths, provider.as_deref()).await,
        LocalCommand::Trust { dir, remove } => trust(paths, &dir, remove),
        LocalCommand::Config(command) => config(paths, command),
    }
}

async fn serve(paths: &Paths, broker: LocalBroker, listen: &str, print_token: bool) -> Result<()> {
    let token = gateway::token(paths)?;
    if print_token {
        return print(token);
    }
    let listener = TcpListener::bind(listen)
        .await
        .with_context(|| format!("cannot listen on {listen}"))?;
    let address = listener.local_addr()?;
    if !address.ip().is_loopback() {
        eprintln!("rh: the connection is not encrypted; put a TLS proxy in front of {address}");
    }
    print(format!("ws://{address}"))?;
    gateway::serve(listener, token, broker).await
}

fn trust(paths: &Paths, dir: &Path, remove: bool) -> Result<()> {
    let dir = std::fs::canonicalize(dir)?;
    let index = Index::open(paths)?;
    if remove {
        index.untrust(&dir)
    } else {
        index.trust(&dir)
    }
}

fn config(paths: &Paths, command: ConfigCommand) -> Result<()> {
    match command {
        ConfigCommand::Path => print(paths.config_file().display()),
        ConfigCommand::Show => {
            let cwd = std::env::current_dir()?;
            let index = Index::open(paths)?;
            let trusted = |dir: &Path| index.is_trusted(dir).unwrap_or(false);
            let config = Config::load(paths, find_project(&cwd).filter(|dir| trusted(dir)))?;
            print(serde_json::to_string_pretty(&config)?.trim_end())
        }
    }
}
