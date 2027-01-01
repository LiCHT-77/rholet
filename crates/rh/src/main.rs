mod account;
mod acp;
mod args;
mod plugin;
mod run;
mod sessions;

use anyhow::{Context, Result, bail};
use args::{Args, Command, ConfigCommand};
use clap::{CommandFactory, Parser};
use rholet_client::{Endpoint, LocalBroker, Wire, gateway};
use rholet_protocol::{
    Message, RpcId,
    method::{CreateParams, SessionParams, broker},
};
use rholet_store::{Config, Index, Paths, config::find_project};
use rholet_tui::resume::{ProgramResume, TOKEN_ENV};
use serde_json::json;
use std::{
    io::{ErrorKind, IsTerminal, Read, Write},
    path::{Path, PathBuf},
    process::ExitCode,
};
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

fn take_program_resume_token() -> Option<String> {
    let token = std::env::var(TOKEN_ENV).ok().filter(|token| !token.is_empty());
    if std::env::var_os(TOKEN_ENV).is_some() {
        // SAFETY: this runs before the runtime starts, while the process is still single-threaded.
        #[allow(unsafe_code)]
        unsafe {
            std::env::remove_var(TOKEN_ENV);
        }
    }
    token
}

fn main() -> ExitCode {
    let resume_token = take_program_resume_token();
    let args = Args::parse();
    let level = if matches!(args.command, Some(Command::SessionHost { .. })) {
        "info"
    } else {
        "error"
    };
    let filter = EnvFilter::try_from_env("RHOLET_LOG").unwrap_or_else(|_| EnvFilter::new(level));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime starts");
    let result = runtime.block_on(dispatch(args, resume_token));
    // A blocked read of stdin would otherwise keep the process alive.
    runtime.shutdown_background();
    match result {
        Ok(code) => code,
        Err(e)
            if e.downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == ErrorKind::BrokenPipe) =>
        {
            ExitCode::SUCCESS
        }
        Err(e) => {
            let _ = writeln!(std::io::stderr(), "rh: {e:#}");
            ExitCode::FAILURE
        }
    }
}

pub fn print(text: impl std::fmt::Display) -> Result<()> {
    Ok(writeln!(std::io::stdout(), "{text}")?)
}

/// Writes one confirmed answer. Like the former streaming output, it terminates the final line
/// without adding a second newline when the answer already ends with one.
pub fn print_answer(text: &str) -> Result<()> {
    use std::io::Write;
    let mut stdout = std::io::stdout();
    stdout.write_all(text.as_bytes())?;
    if !text.ends_with('\n') {
        stdout.write_all(b"\n")?;
    }
    Ok(stdout.flush()?)
}

pub fn read_text(words: &[String]) -> Result<String> {
    if !words.is_empty() && words != ["-"] {
        return Ok(words.join(" "));
    }
    if words.is_empty() && std::io::stdin().is_terminal() {
        bail!("give a prompt as an argument or on stdin");
    }
    let mut text = String::new();
    std::io::stdin().read_to_string(&mut text)?;
    Ok(text.trim_end().to_owned())
}

pub fn read_prompt(words: &[String]) -> Result<String> {
    let prompt = read_text(words)?;
    if prompt.trim().is_empty() {
        bail!("the prompt is empty");
    }
    Ok(prompt)
}

fn session_cwd(cwd: Option<PathBuf>, remote: bool) -> Result<Option<String>> {
    let cwd = match cwd {
        None if remote => return Ok(None),
        None => std::env::current_dir()?,
        Some(cwd) if remote => cwd,
        Some(cwd) => std::path::absolute(cwd)?,
    };
    Ok(Some(
        cwd.to_str().context("the path is not valid UTF-8")?.to_owned(),
    ))
}

fn program_resume(token: Option<String>, args: &Args) -> Option<ProgramResume> {
    let websocket_token_in_env = args
        .token
        .as_ref()
        .is_some_and(|token| std::env::var("RHOLET_TOKEN").ok().as_ref() == Some(token));
    Some(ProgramResume::new(
        token?,
        "rh".into(),
        program_resume_options(args, websocket_token_in_env)?,
    ))
}

fn program_resume_options(args: &Args, websocket_token_in_env: bool) -> Option<Vec<String>> {
    let mut options = Vec::new();
    if let Some(remote) = &args.remote {
        // A WebSocket token cannot go in argv. It can only resume when the terminal keeps RHOLET_TOKEN.
        if (remote.starts_with("ws://") || remote.starts_with("wss://")) && !websocket_token_in_env {
            return None;
        }
        options.extend(["--remote".into(), remote.clone()]);
        if let Some(remote_rh) = &args.remote_rh {
            options.extend(["--remote-rh".into(), remote_rh.clone()]);
        }
    }
    Some(options)
}

async fn dispatch(args: Args, resume_token: Option<String>) -> Result<ExitCode> {
    let paths = Paths::from_env()?;
    let exe = std::env::current_exe()?;
    let local = LocalBroker::new(paths.clone(), exe.clone());
    let remote = args.remote.is_some();
    let resume = program_resume(resume_token, &args);
    let endpoint = match &args.remote {
        Some(url) => Endpoint::remote(url, args.token, args.remote_rh.unwrap_or_else(|| "rh".into()))?,
        None => Endpoint::Local(local.clone()),
    };
    let ensure_local = |what: &str| {
        if remote {
            bail!("{what} works on the local machine only")
        } else {
            Ok(())
        }
    };
    let create = |new: args::SessionOptions| -> Result<CreateParams> {
        Ok(CreateParams {
            cwd: session_cwd(new.cwd, remote)?,
            model: new.model,
            effort: new.effort,
            model_from_config: None,
            effort_from_config: None,
            title: new.title,
            parent: None,
        })
    };

    match args.command {
        None => {
            let id = endpoint.connect().await?.create(create(args.new)?).await?;
            rholet_tui::run(endpoint, id, resume).await?;
        }
        Some(Command::Attach { session }) => {
            let id = sessions::choose(&endpoint, session, remote).await?;
            rholet_tui::run(endpoint, id, resume).await?;
        }
        Some(Command::New { new, prompt }) => {
            let params = create(new)?;
            let text = match prompt.as_slice() {
                [] => None,
                words => Some(read_prompt(words)?),
            };
            let id = endpoint.connect().await?.create(params).await?;
            if let Some(text) = text {
                let session = endpoint.connect().await?.attach(id.as_str()).await?;
                sessions::send(&session, text).await?;
            }
            print(id)?;
        }
        Some(Command::Run(run)) => return run::run(&endpoint, run, create).await,
        Some(Command::List { json }) => sessions::list(&endpoint, json).await?,
        Some(Command::Send { session, wait, text }) => {
            return sessions::send_and_report(&endpoint, &session, read_text(&text)?, wait).await;
        }
        Some(Command::Show { session, json }) => sessions::show(&endpoint, &session, json).await?,
        Some(Command::Events { session, snapshot }) => {
            sessions::events(&endpoint, &session, snapshot).await?
        }
        Some(Command::Approvals { session, json }) => {
            sessions::approvals(&endpoint, session.as_deref(), json).await?
        }
        Some(Command::Approve { target, always }) => {
            let decision = if always { "allow_always" } else { "allow" };
            sessions::respond(&endpoint, target, decision, None).await?;
        }
        Some(Command::Deny { target, reason }) => {
            sessions::respond(&endpoint, target, "deny", reason).await?
        }
        Some(Command::Cancel { session, all }) => {
            let session = endpoint.connect().await?.attach(&session).await?;
            session
                .rpc
                .call::<serde_json::Value>("session.cancel", json!({"clear_queue": all}))
                .await?;
        }
        Some(Command::Call {
            session,
            method,
            params,
        }) => {
            let params: serde_json::Value =
                serde_json::from_str(&params).context("the parameters are not JSON")?;
            let session = endpoint.connect().await?.attach(&session).await?;
            print(session.rpc.call::<serde_json::Value>(&method, params).await?)?;
        }
        Some(Command::Stop { sessions }) => {
            let broker = endpoint.connect().await?;
            for session in sessions {
                broker.stop(&session).await?;
            }
        }
        Some(Command::Rm { sessions }) => {
            let broker = endpoint.connect().await?;
            for session in sessions {
                broker.delete(&session).await?;
            }
        }
        Some(Command::Acp) => acp::run(endpoint.clone()).await?,
        Some(Command::Connect { session }) => connect(&endpoint, session).await?,
        Some(Command::Serve { listen, print_token }) => {
            ensure_local("rh serve")?;
            let token = gateway::token(&paths)?;
            if print_token {
                print(token)?;
                return Ok(ExitCode::SUCCESS);
            }
            let listener = TcpListener::bind(&listen)
                .await
                .with_context(|| format!("cannot listen on {listen}"))?;
            let address = listener.local_addr()?;
            if !address.ip().is_loopback() {
                eprintln!("rh: the connection is not encrypted; put a TLS proxy in front of {address}");
            }
            print(format!("ws://{address}"))?;
            gateway::serve(listener, token, local).await?;
        }
        Some(Command::Plugin(command)) => {
            ensure_local("rh plugin")?;
            plugin::run(&paths, command)?;
        }
        Some(Command::Login {
            provider,
            another,
            no_browser,
            issuer,
        }) => {
            ensure_local("rh login")?;
            account::login(
                &paths,
                provider.as_deref(),
                issuer.as_deref(),
                another,
                !no_browser,
            )
            .await?;
        }
        Some(Command::Logout { provider }) => {
            ensure_local("rh logout")?;
            account::logout(&paths, provider.as_deref()).await?;
        }
        Some(Command::Trust { dir, remove }) => {
            ensure_local("rh trust")?;
            let dir = std::fs::canonicalize(dir)?;
            let index = Index::open(&paths)?;
            if remove {
                index.untrust(&dir)?
            } else {
                index.trust(&dir)?
            }
        }
        Some(Command::Config(command)) => {
            ensure_local("rh config")?;
            config(&paths, command)?;
        }
        Some(Command::Completions { shell }) => {
            let mut script = Vec::new();
            clap_complete::generate(shell, &mut Args::command(), "rh", &mut script);
            std::io::stdout().write_all(&script)?;
        }
        Some(Command::SessionHost { session }) => {
            rholet_session::run(paths, session.as_str().into(), exe).await?
        }
    }
    Ok(ExitCode::SUCCESS)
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

async fn connect(endpoint: &Endpoint, session: Option<String>) -> Result<()> {
    let (mut wire, complaints) = endpoint.open().await?;
    if let Some(session_id) = session {
        let params = json!(SessionParams { session_id });
        let attach = Message::Request {
            id: RpcId::Null,
            method: broker::ATTACH.into(),
            params,
        };
        wire.tx.send(attach.to_line()).await?;
        let reply = wire.rx.recv().await;
        let reply = reply.with_context(|| complaints.lock().unwrap().trim_end().to_owned())?;
        if let Message::Response { result, .. } = Message::parse(&reply)? {
            result?;
        }
    }
    let (near, mut far) = Wire::pair();
    let stdio = tokio::spawn(async move {
        // The last answers have to be out before the process ends.
        while let Some(line) = far.rx.recv().await {
            print(line)?;
        }
        Ok::<_, anyhow::Error>(())
    });
    let input = Wire::from_io(tokio::io::stdin(), tokio::io::sink());
    let client = Wire {
        tx: near.tx,
        rx: input.rx,
    };
    client.bridge(wire).await;
    stdio.await?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(args: &[&str]) -> Option<Vec<String>> {
        program_resume_options(&Args::parse_from(args), false)
    }

    #[test]
    fn the_resume_options_keep_only_what_attaching_needs() {
        assert_eq!(options(&["rh"]).unwrap(), Vec::<String>::new());
        assert_eq!(
            options(&["rh", "--remote", "ssh://devbox", "attach"]).unwrap(),
            ["--remote", "ssh://devbox"]
        );
        assert_eq!(
            options(&[
                "rh",
                "--remote",
                "ssh://devbox",
                "--remote-rh",
                "/opt/rh",
                "attach"
            ])
            .unwrap(),
            ["--remote", "ssh://devbox", "--remote-rh", "/opt/rh"]
        );
    }

    #[test]
    fn an_explicit_remote_rh_is_kept_even_when_it_is_the_default_name() {
        assert_eq!(
            options(&["rh", "--remote", "ssh://devbox", "--remote-rh", "rh", "attach"]).unwrap(),
            ["--remote", "ssh://devbox", "--remote-rh", "rh"]
        );
    }

    #[test]
    fn websocket_remotes_need_their_token_in_the_environment() {
        assert_eq!(options(&["rh", "--remote", "ws://devbox"]), None);
        assert_eq!(options(&["rh", "--remote", "wss://devbox"]), None);
        assert_eq!(
            program_resume_options(&Args::parse_from(["rh", "--remote", "ws://devbox"]), true).unwrap(),
            ["--remote", "ws://devbox"]
        );
    }
}
