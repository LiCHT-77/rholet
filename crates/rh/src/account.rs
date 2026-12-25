use crate::print;
use anyhow::Result;
use rholet_chatgpt::ChatGpt;
use rholet_store::Paths;
use std::process::{Command, Stdio};
use tokio::io::BufReader;

const USAGE: &str = "https://chatgpt.com/settings/usage";

pub async fn login(paths: &Paths, issuer: &str, another: bool, browser: bool) -> Result<()> {
    let login = ChatGpt::new(paths).login(issuer, another).await?;
    print("Continue with ChatGPT in your browser:")?;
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
    print(format!(
        "\nSigned in{who}. You're using your ChatGPT plan with the models named chatgpt/...\n\
         /models lists them. Manage usage: {USAGE}"
    ))
}

pub async fn logout(paths: &Paths) -> Result<()> {
    let signed_in = ChatGpt::new(paths).logout().await?;
    print(if signed_in {
        "Signed out of ChatGPT"
    } else {
        "No ChatGPT account was signed in"
    })
}
