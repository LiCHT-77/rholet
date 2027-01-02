mod account;
mod acp;
mod args;
mod cli;
mod connect;
mod local;
mod plugin;
mod run;
mod sessions;
mod stdio;

use std::process::ExitCode;

fn main() -> ExitCode {
    cli::main()
}
