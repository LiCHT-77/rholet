use crate::oauth;
use crate::spec;
use crate::store;
use anyhow::{Context, Result, bail, ensure};
use aws_lc_rs::digest::{self, SHA256};
use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
use reqwest::Url;
use std::{collections::HashMap, time::Duration};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::mpsc,
    time::timeout,
};
use uuid::Uuid;

const PORT: u16 = 1455;
const CALLBACK: &str = "/auth/callback";
const MAX_REQUEST: usize = 64 * 1024;
const RESERVED: &[&str] = &[
    "response_type",
    "redirect_uri",
    "resource",
    "scope",
    "state",
    "nonce",
    "code_challenge",
    "code_challenge_method",
    "client_id",
];

enum Client {
    New,
    Pending(String),
    Known(store::Account),
}

impl Client {
    fn id(&self) -> Option<&str> {
        match self {
            Self::New => None,
            Self::Pending(id) => Some(id),
            Self::Known(account) => Some(&account.client_id),
        }
    }
}

/// A sign-in that waits for the user to finish it in a browser.
pub struct Login {
    provider: String,
    spec: spec::OAuthSpec,
    store: store::Store,
    issuer: oauth::Issuer,
    client: Client,
    listener: TcpListener,
    redirect_uri: String,
    state: String,
    nonce: String,
    verifier: String,
    url: Url,
}

struct Callback {
    code: String,
    client_id: String,
}

fn secret() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

async fn read_target(stream: &mut TcpStream) -> Option<String> {
    let mut request = Vec::new();
    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
        if stream.read_buf(&mut request).await.ok()? == 0 || request.len() > MAX_REQUEST {
            return None;
        }
    }
    let line = String::from_utf8_lossy(&request);
    Some(line.strip_prefix("GET ")?.split(' ').next()?.to_owned())
}

async fn respond(mut stream: TcpStream, status: &str, text: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\ncontent-type: text/plain; charset=utf-8\r\ncontent-length: {}\r\n\
         connection: close\r\n\r\n{text}",
        text.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

/// Completes `params` with what the provider and the known account ask for.
fn authorization_params(
    spec: &spec::OAuthSpec,
    client: &Client,
    host_id: String,
    mut params: Vec<(String, String)>,
) -> Result<Vec<(String, String)>> {
    for key in spec.authorization_params.keys() {
        ensure!(
            !RESERVED.contains(&key.as_str()) && Some(key) != spec.host_id_parameter.as_ref(),
            "authorization_params.{key} is reserved"
        );
    }
    if let Some(resource) = &spec.resource {
        params.push(("resource".into(), resource.clone()));
    }
    if let Some(parameter) = &spec.host_id_parameter {
        params.push((parameter.clone(), host_id));
    }
    params.extend(spec.authorization_params.clone());
    let registered = spec
        .client_id
        .as_deref()
        .or(spec.registration_client_id.as_deref())
        .expect("the client was validated");
    params.push(("client_id".into(), client.id().unwrap_or(registered).to_owned()));
    let mut suggest = |key: &str, value: &str| {
        if !spec.authorization_params.contains_key(key) {
            params.push((key.into(), value.into()));
        }
    };
    match client {
        Client::New => {
            if let Some(hint) = &spec.agent_name_hint {
                suggest("agent_name_hint", hint);
            }
        }
        Client::Pending(_) => {}
        Client::Known(account) => {
            if let Some(email) = &account.email {
                suggest("login_hint", email);
            }
            if matches!(account.session, store::Session::ScopeDeclined) {
                suggest("prompt", "consent");
            }
        }
    }
    Ok(params)
}

impl Login {
    /// `another` connects a new account instead of a known one.
    pub async fn start(
        provider: &str,
        spec: &spec::OAuthSpec,
        store: &store::Store,
        issuer: Option<&str>,
        another: bool,
    ) -> Result<Self> {
        let issuer = issuer.unwrap_or(&spec.issuer);
        let host = {
            let store = store.lock().await?;
            store.save()?;
            store.host.clone()
        };
        let static_client = spec.client_id.as_deref();
        let same_client = |client_id: &str| static_client.is_none_or(|expected| expected == client_id);
        let pending = host
            .pending
            .filter(|r| r.issuer == issuer && same_client(&r.client_id));
        let account = host
            .account
            .filter(|a| a.issuer == issuer && same_client(&a.client_id));
        let client = match (pending, account) {
            _ if another => Client::New,
            (Some(pending), _) => Client::Pending(pending.client_id),
            (None, Some(account)) => Client::Known(account),
            (None, None) => Client::New,
        };
        let issuer = oauth::Issuer::discover(issuer)
            .await
            .context("cannot reach the sign-in service")?;
        let listener = match TcpListener::bind(("127.0.0.1", PORT)).await {
            Ok(listener) => listener,
            Err(_) => TcpListener::bind("127.0.0.1:0")
                .await
                .context("cannot wait for the browser")?,
        };
        let redirect_uri = format!("http://{}{CALLBACK}", listener.local_addr()?);
        let (state, nonce, verifier) = (secret(), secret(), secret());
        let digest = digest::digest(&SHA256, verifier.as_bytes());
        let challenge = BASE64_URL_SAFE_NO_PAD.encode(digest);
        let params = authorization_params(
            spec,
            &client,
            host.id,
            vec![
                ("response_type".into(), "code".into()),
                ("redirect_uri".into(), redirect_uri.clone()),
                ("scope".into(), spec.scope.clone()),
                ("state".into(), state.clone()),
                ("nonce".into(), nonce.clone()),
                ("code_challenge".into(), challenge),
                ("code_challenge_method".into(), "S256".into()),
            ],
        )?;
        let url = Url::parse_with_params(&issuer.authorization_endpoint, params)?;
        Ok(Self {
            provider: provider.to_owned(),
            spec: spec.clone(),
            store: store.clone(),
            issuer,
            client,
            listener,
            redirect_uri,
            state,
            nonce,
            verifier,
            url,
        })
    }

    pub fn url(&self) -> &str {
        self.url.as_str()
    }

    /// Waits for the browser to come back, or for the address it ended up at as a line of
    /// `pasted` when it runs on another machine. Returns the email address of the account.
    pub async fn finish(self, pasted: impl AsyncBufRead + Unpin) -> Result<Option<String>> {
        let (callback, browser) = self.callback(pasted).await?;
        let result = match callback {
            Ok(callback) => self.complete(callback).await,
            Err(e) => Err(e),
        };
        if let Some(stream) = browser {
            let text = match &result {
                Ok(_) => "You are signed in. You can close this page.",
                Err(_) => "The sign-in failed. The terminal shows why. You can close this page.",
            };
            respond(stream, "200 OK", text).await;
        }
        result
    }

    async fn complete(self, Callback { code, client_id }: Callback) -> Result<Option<String>> {
        let mut form = vec![
            ("grant_type", "authorization_code"),
            ("client_id", client_id.as_str()),
            ("code", code.as_str()),
            ("code_verifier", self.verifier.as_str()),
            ("redirect_uri", self.redirect_uri.as_str()),
        ];
        if let Some(resource) = &self.spec.resource {
            form.push(("resource", resource));
        }
        if self.spec.registration_client_id.is_some() && !matches!(self.client, Client::Known(_)) {
            let mut store = self.store.lock().await?;
            store.host.pending = Some(store::Registration {
                issuer: self.issuer.issuer.clone(),
                client_id: client_id.clone(),
            });
            store.save()?;
        }
        let grant = self.issuer.grant(&form).await.context(format!(
            "{} did not complete the sign-in; run `rh login {}` to try again",
            self.spec.display_name, self.provider
        ))?;
        let id_token = grant.id_token.as_deref().context("the ID token is missing")?;
        let identity = self
            .issuer
            .identify(id_token, &client_id, &self.nonce)
            .await
            .context("the ID token is not valid")?;
        if let Client::Known(known) = &self.client {
            ensure!(
                known.subject == identity.subject,
                "that is not the account connected before; use `rh login {} --another` to replace it",
                self.provider
            );
        }
        let account = store::Account {
            issuer: self.issuer.issuer,
            client_id,
            subject: identity.subject,
            email: identity.email.clone(),
            session: grant.into_session(self.spec.required_scope.as_deref(), None),
        };
        let declined = matches!(account.session, store::Session::ScopeDeclined);
        let replaced = {
            let mut store = self.store.lock().await?;
            let issuer = account.issuer.clone();
            let client_id = account.client_id.clone();
            let subject = account.subject.clone();
            let replaced = store.host.account.replace(account);
            store.host.pending = None;
            store.save()?;
            replaced
                .filter(|old| old.issuer != issuer || old.client_id != client_id || old.subject != subject)
        };
        if let Some(old) = replaced
            && let store::Session::SignedIn(tokens) = &old.session
        {
            let _ = oauth::revoke(
                &old.issuer,
                &old.client_id,
                &tokens.refresh_token,
                self.spec.revoke_retry_base_ms,
            )
            .await;
        }
        ensure!(
            !declined,
            "the access {} needs was not allowed; run `rh login {}` again to allow it",
            self.spec.display_name,
            self.provider
        );
        Ok(identity.email)
    }

    /// Returns the browser too, which still waits for the result.
    async fn callback(
        &self,
        pasted: impl AsyncBufRead + Unpin,
    ) -> Result<(Result<Callback>, Option<TcpStream>)> {
        let mut pasted = pasted.lines();
        let mut can_paste = true;
        let (sender, mut requests) = mpsc::channel(8);
        loop {
            tokio::select! {
                connection = self.listener.accept() => {
                    let (mut stream, _) = connection?;
                    let sender = sender.clone();
                    // Browsers open connections ahead of time and leave them silent.
                    tokio::spawn(async move {
                        if let Ok(Some(target)) = timeout(Duration::from_secs(30), read_target(&mut stream)).await {
                            let _ = sender.send((target, stream)).await;
                        }
                    });
                }
                Some((target, stream)) = requests.recv() => {
                    let url = Url::parse(&self.redirect_uri)?.join(&target);
                    match url.ok().and_then(|url| self.read(&url)) {
                        None => respond(stream, "404 Not Found", "This address does not belong to the sign-in.").await,
                        Some(result) => return Ok((result, Some(stream))),
                    }
                }
                line = pasted.next_line(), if can_paste => match line? {
                    None => can_paste = false,
                    Some(line) if line.trim().is_empty() => {}
                    Some(line) => {
                        let url = Url::parse(line.trim()).ok();
                        let result = url
                            .and_then(|url| self.read(&url))
                            .context("that is not the address the browser ended up at after this sign-in")?;
                        return Ok((result, None));
                    }
                },
            }
        }
    }

    /// `None` when the address does not belong to this sign-in.
    fn read(&self, url: &Url) -> Option<Result<Callback>> {
        let mut params: HashMap<_, _> = url.query_pairs().into_owned().collect();
        if url.path() != CALLBACK || params.get("state") != Some(&self.state) {
            return None;
        }
        let known = self.client.id().or(self.spec.client_id.as_deref());
        let mut read = || {
            if params.get("iss").is_some_and(|iss| *iss != self.issuer.issuer) {
                bail!("the answer came from another sign-in service");
            }
            if let Some(error) = params.get("error") {
                let detail = params.get("error_description").unwrap_or(error);
                bail!("the sign-in was refused: {detail}");
            }
            let client_id = match (params.remove("client_id"), known) {
                (Some(given), Some(known)) if given != known => {
                    bail!("the answer belongs to another registration")
                }
                (_, Some(known)) => known.to_owned(),
                (given, None) => given
                    .filter(|id| Some(id) != self.spec.registration_client_id.as_ref())
                    .context("the registration was not completed")?,
            };
            let code = params
                .remove("code")
                .context("the authorization code is missing")?;
            Ok(Callback { code, client_id })
        };
        Some(read())
    }
}
