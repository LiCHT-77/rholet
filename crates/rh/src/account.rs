use crate::print;
use anyhow::Result;
use rholet_auth::discover_provider;
use rholet_store::Paths;
use std::process::{Command, Stdio};
use tokio::io::BufReader;

pub async fn login(
    paths: &Paths,
    provider: Option<&str>,
    issuer: Option<&str>,
    another: bool,
    browser: bool,
) -> Result<()> {
    let sign_in = discover_provider(paths, provider, false).await?;
    for message in &sign_in.messages {
        eprintln!("rh: {message}");
    }
    let provider = sign_in.name;
    let connection = sign_in.auth.connect(paths, &provider)?;
    let spec = connection.spec().clone();
    let login = connection.login(issuer, another).await?;
    print(format!("Continue with {} in your browser:", spec.display_name))?;
    print(format!("\n{}\n", login.url()))?;
    print("If the browser runs on another machine, paste the address it ends up at here.")?;
    if browser {
        let opener = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        let _ = Command::new(opener)
            .arg(login.url())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
    let email = login.finish(BufReader::new(tokio::io::stdin())).await?;
    let who = email.map_or(String::new(), |email| format!(" as {email}"));
    let usage = spec
        .usage_url
        .map(|url| format!(" Manage usage: {url}"))
        .unwrap_or_default();
    print(format!(
        "\nSigned in to {}{who}. The models of this account are named {provider}/...; \
         /models lists them.{usage}",
        spec.display_name
    ))
}

pub async fn logout(paths: &Paths, provider: Option<&str>) -> Result<()> {
    let sign_in = discover_provider(paths, provider, true).await?;
    for message in &sign_in.messages {
        eprintln!("rh: {message}");
    }
    let provider = sign_in.name;
    let connection = sign_in.auth.connect(paths, &provider)?;
    let display_name = connection.spec().display_name.clone();
    let signed_in = connection.logout().await?;
    print(if signed_in {
        format!("Signed out of {display_name}")
    } else {
        format!("No {display_name} account was signed in")
    })
}
