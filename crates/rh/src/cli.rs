use crate::acp;
use crate::args;
use crate::connect;
use crate::local;
use crate::run;
use crate::sessions;
use crate::stdio;
use anyhow::Result;
use clap::{CommandFactory, Parser};
use rholet_client::{Endpoint, LocalBroker};
use rholet_session::run as run_session;
use rholet_store::Paths;
use rholet_tui::{
    resume::{ProgramResume, TOKEN_ENV},
    run as run_tui,
};
use std::{
    env,
    io::{self, ErrorKind, Write},
    process::ExitCode,
};
use tokio::runtime::Builder;
use tracing_subscriber::EnvFilter;

fn take_program_resume_token() -> Option<String> {
    let token = env::var(TOKEN_ENV).ok().filter(|token| !token.is_empty());
    if env::var_os(TOKEN_ENV).is_some() {
        // SAFETY: this runs before the runtime starts, while the process is still single-threaded.
        #[allow(unsafe_code)]
        unsafe {
            env::remove_var(TOKEN_ENV);
        }
    }
    token
}

pub fn main() -> ExitCode {
    let resume_token = take_program_resume_token();
    let args = args::Args::parse();
    let level = if matches!(args.command, Some(args::Command::SessionHost { .. })) {
        "info"
    } else {
        "error"
    };
    let filter = EnvFilter::try_from_env("RHOLET_LOG").unwrap_or_else(|_| EnvFilter::new(level));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(io::stderr)
        .with_ansi(false)
        .init();

    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime starts");
    let result = runtime.block_on(dispatch(args, resume_token));
    // A blocked read of stdin would otherwise keep the process alive.
    runtime.shutdown_background();
    match result {
        Ok(code) => code,
        Err(e)
            if e.downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == ErrorKind::BrokenPipe) =>
        {
            ExitCode::SUCCESS
        }
        Err(e) => {
            let _ = writeln!(io::stderr(), "rh: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn program_resume(token: Option<String>, args: &args::Args) -> Option<ProgramResume> {
    let websocket_token_in_env = args
        .token
        .as_ref()
        .is_some_and(|token| env::var("RHOLET_TOKEN").ok().as_ref() == Some(token));
    Some(ProgramResume::new(
        token?,
        "rh".into(),
        program_resume_options(args, websocket_token_in_env)?,
    ))
}

fn program_resume_options(args: &args::Args, websocket_token_in_env: bool) -> Option<Vec<String>> {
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

async fn dispatch(args: args::Args, resume_token: Option<String>) -> Result<ExitCode> {
    let paths = Paths::from_env()?;
    let exe = env::current_exe()?;
    let local = LocalBroker::new(paths.clone(), exe.clone());
    let remote = args.remote.is_some();
    let resume = program_resume(resume_token, &args);
    let endpoint = match &args.remote {
        Some(url) => Endpoint::remote(url, args.token, args.remote_rh.unwrap_or_else(|| "rh".into()))?,
        None => Endpoint::Local(local.clone()),
    };

    match args.command {
        None => {
            let id = endpoint
                .connect()
                .await?
                .create(sessions::create_params(args.new, remote)?)
                .await?;
            run_tui(endpoint, id, resume).await?;
        }
        Some(args::Command::Session(command)) => {
            return session_command(endpoint, command, remote, resume).await;
        }
        Some(args::Command::Acp) => acp::run(endpoint).await?,
        Some(args::Command::Connect { session }) => connect::connect(&endpoint, session).await?,
        Some(args::Command::Local(command)) => local::run(&paths, local, command, remote).await?,
        Some(args::Command::Completions { shell }) => {
            let mut script = Vec::new();
            clap_complete::generate(shell, &mut args::Args::command(), "rh", &mut script);
            io::stdout().write_all(&script)?;
        }
        Some(args::Command::SessionHost { session }) => {
            run_session(paths, session.as_str().into(), exe).await?
        }
    }
    Ok(ExitCode::SUCCESS)
}

async fn session_command(
    endpoint: Endpoint,
    command: args::SessionCommand,
    remote: bool,
    resume: Option<ProgramResume>,
) -> Result<ExitCode> {
    match command {
        args::SessionCommand::Attach { session } => {
            let id = sessions::choose(&endpoint, session, remote).await?;
            run_tui(endpoint, id, resume).await?;
        }
        args::SessionCommand::New { new, prompt } => {
            sessions::start(&endpoint, sessions::create_params(new, remote)?, &prompt).await?
        }
        args::SessionCommand::Run(run) => return run::run(&endpoint, run, remote).await,
        args::SessionCommand::List { json } => sessions::list(&endpoint, json).await?,
        args::SessionCommand::Send { session, wait, text } => {
            return sessions::send_and_report(&endpoint, &session, stdio::read_text(&text)?, wait).await;
        }
        args::SessionCommand::Show { session, json } => sessions::show(&endpoint, &session, json).await?,
        args::SessionCommand::Events { session, snapshot } => {
            sessions::events(&endpoint, &session, snapshot).await?
        }
        args::SessionCommand::Approval(command) => sessions::approval(&endpoint, command).await?,
        args::SessionCommand::Cancel { session, all } => sessions::cancel(&endpoint, &session, all).await?,
        args::SessionCommand::Call {
            session,
            method,
            params,
        } => sessions::call(&endpoint, &session, &method, &params).await?,
        args::SessionCommand::Stop { sessions } => sessions::stop(&endpoint, &sessions).await?,
        args::SessionCommand::Rm { sessions } => sessions::remove(&endpoint, &sessions).await?,
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::program_resume_options;
    use crate::args;
    use clap::Parser;

    fn options(args: &[&str]) -> Option<Vec<String>> {
        program_resume_options(&args::Args::parse_from(args), false)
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
            program_resume_options(&args::Args::parse_from(["rh", "--remote", "ws://devbox"]), true).unwrap(),
            ["--remote", "ws://devbox"]
        );
    }
}
