use crate::config;
use crate::store;
use anyhow::{Context, Result, anyhow, bail};
use oauth2::{ClientSecret, RefreshToken, TokenResponse};
use rholet_store::Paths;
use rmcp::transport::auth::{
    AuthError, AuthorizationManager, AuthorizationMetadata, AuthorizationRequest, AuthorizationSession,
    ClientCredentialsConfig, JwtSigningAlgorithm, OAuthClientConfig, OAuthState, WWWAuthenticateParams,
    default_oauth_http_client,
    enterprise::{EmaAuthorizationServer, EmaClientAuthentication, EmaExchangeRequest},
};
use std::{collections::BTreeSet, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    runtime::Handle,
    sync::{Mutex, mpsc},
    task,
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use url::Url;

const CALLBACK: &str = "/callback";
const CLIENT_NAME: &str = "Rholet";
const OFFLINE_ACCESS: &str = "offline_access";
const MAX_REQUEST: usize = 64 * 1024;
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// What a request carries to prove who sends it.
pub(crate) struct Credentials {
    pub manager: AuthorizationManager,
    /// A token that replaces the ones of `manager`.
    pub token: Option<String>,
    /// The client that the stored sign-in of the user belongs to.
    pub client_id: Option<String>,
}

/// Keeps an open connection on the stored sign-in, which may move to a newly registered client.
pub(crate) struct SignInFollower {
    paths: Paths,
    server: config::HttpEndpoint,
    manager: Arc<Mutex<AuthorizationManager>>,
    client_id: Mutex<Option<String>>,
}

impl SignInFollower {
    pub fn new(
        paths: &Paths,
        server: &config::HttpEndpoint,
        manager: Arc<Mutex<AuthorizationManager>>,
        client_id: Option<String>,
    ) -> Self {
        Self {
            paths: paths.clone(),
            server: server.clone(),
            manager,
            client_id: Mutex::new(client_id),
        }
    }

    pub async fn follow(&self) -> Result<()> {
        let config::Auth::Oauth(client) = &self.server.auth else {
            return Ok(());
        };
        let file = store::CredentialFile::new(&self.paths, &self.server.url, client.client_id.as_deref());
        let Some(saved) = file.read()? else {
            return Ok(());
        };
        let mut client_id = self.client_id.lock().await;
        if client_id.as_ref() != Some(&saved.credentials.client_id) {
            let credentials = credentials(&self.paths, &self.server).await?;
            *self.manager.lock().await = credentials.manager;
            *client_id = credentials.client_id;
        }
        Ok(())
    }
}

async fn open_manager(address: &str, private: bool, issuer: Option<&str>) -> Result<AuthorizationManager> {
    let mut manager = if private {
        AuthorizationManager::new_allowing_private_addresses(address).await?
    } else {
        AuthorizationManager::new(address).await?
    };
    if let Some(issuer) = issuer {
        manager.set_expected_issuer(issuer)?;
    }
    Ok(manager)
}

/// What the server asks for, unless the configuration decides. The scopes that the authorization
/// server lists for everybody stay out, because the specification wants none requested then.
async fn scopes(configured: &[String], manager: &AuthorizationManager) -> Vec<String> {
    if configured.is_empty() {
        manager.select_initial_scopes(&[]).await
    } else {
        configured.to_owned()
    }
}

fn sign_in_file(paths: &Paths, server: &config::HttpEndpoint) -> Option<store::CredentialFile> {
    match &server.auth {
        config::Auth::Oauth(client) => Some(store::CredentialFile::new(
            paths,
            &server.url,
            client.client_id.as_deref(),
        )),
        config::Auth::ClientCredentials(_) => None,
        config::Auth::Enterprise(config::Enterprise { idp, .. }) => Some(store::CredentialFile::new(
            paths,
            &idp.issuer,
            Some(idp.client_id.as_str()),
        )),
    }
}

/// Forgets the sign-in. `false` means there was none.
pub fn sign_out(paths: &Paths, server: &config::HttpEndpoint) -> Result<bool> {
    Ok(match sign_in_file(paths, server) {
        Some(file) => file.remove()?,
        None => false,
    })
}

pub(crate) async fn credentials(paths: &Paths, server: &config::HttpEndpoint) -> Result<Credentials> {
    let private = server.allow_private_addresses;
    match &server.auth {
        config::Auth::Oauth(client) => {
            let mut manager = open_manager(&server.url, private, client.issuer.as_deref()).await?;
            let file = store::CredentialFile::new(paths, &server.url, client.client_id.as_deref());
            let saved = file.read()?;
            let (client_id, registered_secret) = match saved {
                Some(saved) => (Some(saved.credentials.client_id), saved.client_secret),
                None => (None, None),
            };
            manager.set_credential_store(file.with_client_secret(registered_secret.clone()));
            let secret = match &client.client_id {
                Some(_) => client.client_secret.clone(),
                None => registered_secret,
            };
            if manager.initialize_from_store().await?
                && let (Some(id), Some(secret)) = (&client_id, secret)
            {
                let config = OAuthClientConfig::new(id, format!("http://127.0.0.1{CALLBACK}"));
                manager.configure_client(config.with_client_secret(secret))?;
            }
            Ok(Credentials {
                manager,
                token: None,
                client_id,
            })
        }
        config::Auth::ClientCredentials(client) => {
            let mut manager = open_manager(&server.url, private, client.issuer.as_deref()).await?;
            manager.set_metadata(manager.resolve_metadata().await?.metadata);
            let config = client_credentials(client, &server.url, &manager).await?;
            manager.configure_client_credentials(&config)?;
            // The SDK's future for signed assertions cannot move between threads.
            let runtime = Handle::current();
            let exchange = move || {
                let exchanged = runtime.block_on(manager.exchange_client_credentials(&config));
                exchanged.map(|_| manager)
            };
            let manager = task::spawn_blocking(exchange).await??;
            Ok(Credentials {
                manager,
                token: None,
                client_id: None,
            })
        }
        config::Auth::Enterprise(client) => {
            let manager = open_manager(&server.url, private, client.issuer.as_deref()).await?;
            let token = enterprise_token(paths, server, client, &manager).await?;
            Ok(Credentials {
                manager,
                token: Some(token),
                client_id: None,
            })
        }
    }
}

async fn client_credentials(
    client: &config::ClientCredentials,
    resource: &str,
    manager: &AuthorizationManager,
) -> Result<ClientCredentialsConfig> {
    let client_id = client.client_id.clone();
    let resource = Some(resource.to_owned());
    let scopes = scopes(&client.scopes, manager).await;
    if let Some(key) = &client.private_key_pem {
        let signing_algorithm = match client.signing_algorithm.as_deref().unwrap_or("ES256") {
            "RS256" => JwtSigningAlgorithm::RS256,
            "RS384" => JwtSigningAlgorithm::RS384,
            "RS512" => JwtSigningAlgorithm::RS512,
            "ES256" => JwtSigningAlgorithm::ES256,
            "ES384" => JwtSigningAlgorithm::ES384,
            other => bail!("auth.signing_algorithm {other} is not supported"),
        };
        return Ok(ClientCredentialsConfig::PrivateKeyJwt {
            client_id,
            signing_key: key.as_bytes().to_vec(),
            signing_algorithm,
            token_endpoint_audience: None,
            scopes,
            resource,
        });
    }
    let client_secret = client.client_secret.clone();
    Ok(ClientCredentialsConfig::ClientSecret {
        client_id,
        client_secret: client_secret.context("auth needs client_secret or private_key_pem")?,
        scopes,
        resource,
    })
}

fn registration(
    issuer: &str,
    token_endpoint: &str,
    id: &str,
    secret: Option<&str>,
) -> EmaAuthorizationServer {
    let server = EmaAuthorizationServer::new(issuer, token_endpoint, id);
    match secret {
        Some(secret) => server.with_client_authentication(EmaClientAuthentication::ClientSecretBasic(
            ClientSecret::new(secret.to_owned()),
        )),
        None => server,
    }
}

async fn enterprise_token(
    paths: &Paths,
    server: &config::HttpEndpoint,
    client: &config::Enterprise,
    manager: &AuthorizationManager,
) -> Result<String> {
    let idp = &client.idp;
    let stored = store::CredentialFile::new(paths, &idp.issuer, Some(&idp.client_id)).read()?;
    let stored = stored.and_then(|stored| stored.credentials.token_response);
    let refresh_token = idp.refresh_token.clone().map(RefreshToken::new);
    let refresh_token = refresh_token.or_else(|| stored.as_ref()?.refresh_token().cloned());
    let id_token = idp.id_token.clone().or_else(|| {
        let id_token = stored.as_ref()?.extra_fields().0.get("id_token")?;
        Some(id_token.as_str()?.to_owned())
    });
    if refresh_token.is_none() && id_token.is_none() {
        return Err(AuthError::AuthorizationRequired.into());
    }

    let metadata = manager.resolve_metadata().await?.metadata;
    let issuer = metadata
        .issuer
        .context("the authorization server names no issuer")?;
    let resource_server = registration(
        &issuer,
        &metadata.token_endpoint,
        &client.client_id,
        client.client_secret.as_deref(),
    );
    let token_endpoint = match &idp.token_endpoint {
        Some(endpoint) => endpoint.clone(),
        None => {
            let idp = open_manager(&idp.issuer, server.allow_private_addresses, Some(&idp.issuer)).await?;
            idp.resolve_metadata().await?.metadata.token_endpoint
        }
    };
    let identity_provider = registration(
        &idp.issuer,
        &token_endpoint,
        &idp.client_id,
        idp.client_secret.as_deref(),
    );
    let scopes = scopes(&client.scopes, manager).await;
    let resource = server.url.as_str();
    let request = match (&refresh_token, &id_token) {
        (Some(token), _) => EmaExchangeRequest::new(identity_provider, resource_server, resource, token),
        (None, Some(token)) => {
            EmaExchangeRequest::new_with_id_token(identity_provider, resource_server, resource, token)
        }
        (None, None) => unreachable!("checked above"),
    };
    let http = default_oauth_http_client()?;
    let token = request.with_scopes(scopes).exchange(&http, &http).await;
    match token {
        Ok(token) => Ok(token.access_token.secret().clone()),
        Err(e) => Err(anyhow!(e).context("the identity provider sign-in does not open this server")),
    }
}

/// Whether the authorization server knows the client only after registering it. Fails when it
/// cannot know the client at all.
fn needs_registration(client: &config::OauthClient, metadata: &AuthorizationMetadata) -> Result<bool> {
    let reads_documents = metadata
        .additional_fields
        .get("client_id_metadata_document_supported")
        .is_some_and(|supported| supported == true);
    match (&client.client_id, &client.client_metadata_url) {
        (Some(_), _) => Ok(false),
        (None, Some(_)) if reads_documents => Ok(false),
        _ if metadata.registration_endpoint.is_some() => Ok(true),
        (None, Some(_)) => bail!(
            "the authorization server does not support auth.client_metadata_url; \
             register a client there and set auth.client_id"
        ),
        (None, None) if reads_documents => {
            bail!("the sign-in needs auth.client_id or auth.client_metadata_url")
        }
        (None, None) => bail!(
            "the sign-in needs a client; register one at the authorization server and set auth.client_id"
        ),
    }
}

async fn register(
    manager: &mut AuthorizationManager,
    metadata: &AuthorizationMetadata,
    redirect_uri: &str,
    requested: &[String],
) -> Result<OAuthClientConfig> {
    let mut scopes = scopes(requested, manager).await;
    let mut supported = metadata.scopes_supported.iter().flatten();
    // The SDK adds this scope to every sign-in that requests any.
    if !scopes.is_empty()
        && !scopes.iter().any(|scope| scope == OFFLINE_ACCESS)
        && supported.any(|scope| scope == OFFLINE_ACCESS)
    {
        scopes.push(OFFLINE_ACCESS.into());
    }
    let scopes: Vec<&str> = scopes.iter().map(String::as_str).collect();
    let registered = manager.register_client(CLIENT_NAME, redirect_uri, &scopes).await;
    registered.context(
        "the authorization server did not register a client; register one there and set auth.client_id",
    )
}

/// A sign-in that waits for the user to finish it in a browser.
pub struct SignIn {
    state: Mutex<OAuthState>,
    listener: Mutex<Option<TcpListener>>,
    closed: CancellationToken,
    redirect_uri: Url,
    url: String,
    /// The `state` parameter that marks the answer to this sign-in.
    expected: String,
    pasted: (mpsc::Sender<Url>, Mutex<mpsc::Receiver<Url>>),
}

impl SignIn {
    /// `challenge` is the `WWW-Authenticate` header of the refusal that led here.
    pub async fn start(
        paths: &Paths,
        server: &config::HttpEndpoint,
        challenge: Option<&str>,
    ) -> Result<Self> {
        let private = server.allow_private_addresses;
        match &server.auth {
            config::Auth::Oauth(client) => Self::open(paths, &server.url, private, client, challenge).await,
            config::Auth::ClientCredentials(_) => {
                bail!("this server uses client credentials, which need no sign-in")
            }
            config::Auth::Enterprise(config::Enterprise { idp, .. }) => {
                let config::IdentityProvider {
                    issuer,
                    client_id,
                    client_secret,
                    redirect_port,
                    ..
                } = idp;
                let client = config::OauthClient {
                    client_id: Some(client_id.clone()),
                    client_secret: client_secret.clone(),
                    issuer: Some(issuer.clone()),
                    scopes: vec!["openid".into(), "offline_access".into()],
                    redirect_port: *redirect_port,
                    ..Default::default()
                };
                Self::open(paths, issuer, private, &client, None).await
            }
        }
    }

    async fn open(
        paths: &Paths,
        address: &str,
        private: bool,
        client: &config::OauthClient,
        challenge: Option<&str>,
    ) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", client.redirect_port)).await;
        let listener = listener.context("cannot wait for the browser")?;
        let redirect_uri = format!("http://127.0.0.1:{}{CALLBACK}", listener.local_addr()?.port());

        let file = store::CredentialFile::new(paths, address, client.client_id.as_deref());
        let mut manager = open_manager(address, private, client.issuer.as_deref()).await?;
        let granted = file.read()?.map(|saved| saved.credentials.granted_scopes);
        let metadata = manager.resolve_metadata_from_challenge(challenge).await?.metadata;
        let registers = needs_registration(client, &metadata)?;
        manager.set_metadata(metadata.clone());

        let mut request = AuthorizationRequest::new(&redirect_uri).with_initial_scope_selection();
        if let Some(challenge) = challenge {
            request = request.with_challenge(challenge);
        }
        let mut scopes = client.scopes.clone();
        let base = address.parse()?;
        let challenge = challenge.map(|header| WWWAuthenticateParams::parse(header, &base));
        if let Some(challenge) = challenge.filter(WWWAuthenticateParams::is_insufficient_scope) {
            let asked = challenge.scope.iter().flat_map(|s| s.split_whitespace());
            let all = granted.into_iter().flatten().chain(scopes);
            let all: BTreeSet<String> = all.chain(asked.map(Into::into)).collect();
            scopes = all.into_iter().collect();
        }

        if registers {
            let registered = register(&mut manager, &metadata, &redirect_uri, &scopes).await?;
            manager.set_credential_store(file.with_client_secret(registered.client_secret.clone()));
            request.client_id = Some(registered.client_id);
            request.client_secret = registered.client_secret;
        } else {
            manager.set_credential_store(file);
            request.client_id = client.client_id.clone();
            request.client_secret = client.client_secret.clone();
            request.client_metadata_url = client.client_metadata_url.clone();
        }
        let request = request.with_scopes(scopes);

        let session = AuthorizationSession::new(manager, request).await;
        let session = session.map_err(|(_, error)| error)?;
        let url = session.get_authorization_url().to_owned();
        let expected = state_of(&url.parse()?).context("the sign-in page has no state")?;
        let (paste, pasted) = mpsc::channel(1);
        Ok(Self {
            state: Mutex::new(OAuthState::Session(session)),
            listener: Mutex::new(Some(listener)),
            closed: CancellationToken::new(),
            redirect_uri: redirect_uri.parse()?,
            url,
            expected,
            pasted: (paste, Mutex::new(pasted)),
        })
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    /// Takes the address the browser ended up at, for a browser on another machine.
    pub fn paste(&self, address: &str) -> Result<()> {
        let address = address.trim().parse();
        let Some(address) = address.ok().filter(|address| self.is_answer(address)) else {
            bail!("this is not the address that the sign-in ended at");
        };
        let _ = self.pasted.0.try_send(address);
        Ok(())
    }

    pub async fn finish(&self) -> Result<()> {
        tokio::select! {
            finished = timeout(SIGN_IN_TIMEOUT, self.wait()) => {
                finished.context("nobody finished the sign-in in time")?
            }
            () = self.closed.cancelled() => bail!("the sign-in was cancelled"),
        }
    }

    /// Stops waiting and frees the port, so that another sign-in can use it at once.
    pub async fn close(&self) {
        self.closed.cancel();
        self.listener.lock().await.take();
    }

    /// Any program on this machine can call the address, so only the answer that carries the state
    /// of this sign-in may end it.
    fn is_answer(&self, address: &Url) -> bool {
        address.path() == CALLBACK && state_of(address).as_ref() == Some(&self.expected)
    }

    async fn wait(&self) -> Result<()> {
        let listener = self.listener.lock().await;
        let listener = listener.as_ref().context("the sign-in was cancelled")?;
        let mut pasted = self.pasted.1.lock().await;
        let (sender, mut requests) = mpsc::channel(8);
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let (mut stream, _) = accepted?;
                    let sender = sender.clone();
                    tokio::spawn(async move {
                        let target = timeout(Duration::from_secs(30), read_target(&mut stream)).await;
                        if let Ok(Some(target)) = target {
                            let _ = sender.send((target, stream)).await;
                        }
                    });
                }
                Some((target, stream)) = requests.recv() => {
                    let address = self.redirect_uri.join(&target).ok();
                    let Some(address) = address.filter(|address| self.is_answer(address)) else {
                        respond(stream, "404 Not Found", "This address does not belong to the sign-in.").await;
                        continue;
                    };
                    let result = self.accept(&address).await;
                    let (status, text) = match &result {
                        Ok(()) => ("200 OK", "Signed in. You can close this page.".to_owned()),
                        Err(e) => ("400 Bad Request", format!("The sign-in failed: {e:#}")),
                    };
                    respond(stream, status, &text).await;
                    return result;
                }
                Some(address) = pasted.recv() => return self.accept(&address).await,
            }
        }
    }

    async fn accept(&self, address: &Url) -> Result<()> {
        let mut state = self.state.lock().await;
        Ok(state.handle_callback_url(address.as_str()).await?)
    }
}

fn state_of(address: &Url) -> Option<String> {
    let state = address.query_pairs().find(|(name, _)| name == "state");
    state.map(|(_, value)| value.into_owned())
}

async fn read_target(stream: &mut TcpStream) -> Option<String> {
    let mut request = Vec::new();
    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
        if stream.read_buf(&mut request).await.ok()? == 0 || request.len() > MAX_REQUEST {
            return None;
        }
    }
    let line = String::from_utf8(request).ok()?;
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
