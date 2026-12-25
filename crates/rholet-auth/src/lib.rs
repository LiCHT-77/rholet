mod login;
mod oauth;
mod plugin;
mod store;

pub use login::Login;
pub use oauth::Failure;
pub use plugin::{ProviderSignIn, discover_provider};

use anyhow::{Context, Result, bail, ensure};
use login::Client;
use oauth::Issuer;
use rholet_protocol::now_ms;
use rholet_store::Paths;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, error::Error, sync::LazyLock, time::Duration};
use store::{Account, Session, Store};

/// Renewal starts early because issuers can answer the end of a token like an invalid one.
const RENEW_BEFORE_MS: u64 = 60 * 1000;
const REVOKE_ATTEMPTS: u32 = 3;

static HTTP: LazyLock<Result<reqwest::Client, String>> = LazyLock::new(|| {
    reqwest::Client::builder()
        .user_agent(concat!("rholet/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| explain_client_failure(&e))
});

fn explain_client_failure(e: &reqwest::Error) -> String {
    let mut detail = e.to_string();
    let mut source = e.source();
    while let Some(cause) = source {
        detail = format!("{detail}: {cause}");
        source = cause.source();
    }
    let advice = if detail.contains("No CA certificates were loaded from the system") {
        " HTTPS requires CA certificates. Install the ca-certificates package \
         (on Debian/Ubuntu: apt-get update && apt-get install -y ca-certificates) \
         or point SSL_CERT_FILE at a CA certificate bundle."
    } else {
        ""
    };
    format!("cannot initialize the HTTP client: {detail}.{advice}")
}

pub(crate) fn http() -> Result<&'static reqwest::Client, Failure> {
    HTTP.as_ref().map_err(|message| Failure {
        code: None,
        message: message.clone(),
        retryable: false,
    })
}

/// How a provider signs a user in and keeps the sign-in fresh.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProviderAuth {
    #[serde(rename = "oauth")]
    OAuth(OAuthSpec),
}

/// OpenID Connect authorization-code sign-in with PKCE and refresh tokens.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OAuthSpec {
    /// Shown to the user, for example `ChatGPT`.
    pub display_name: String,
    pub issuer: String,
    /// OAuth resource indicator, when the authorization server uses one.
    #[serde(default)]
    pub resource: Option<String>,
    pub scope: String,
    /// Scope without which the sign-in cannot serve provider requests.
    #[serde(default)]
    pub required_scope: Option<String>,
    /// Client id registered with the authorization server ahead of time.
    #[serde(default)]
    pub client_id: Option<String>,
    /// Client id asked for while the server completes a dynamic registration.
    #[serde(default)]
    pub registration_client_id: Option<String>,
    /// Agent name sent while a new dynamic registration is made.
    #[serde(default)]
    pub agent_name_hint: Option<String>,
    /// Authorization parameter that carries this machine's stable id.
    #[serde(default)]
    pub host_id_parameter: Option<String>,
    /// Extra static authorization parameters.
    #[serde(default)]
    pub authorization_params: BTreeMap<String, String>,
    #[serde(default)]
    pub usage_url: Option<String>,
}

impl ProviderAuth {
    pub fn connect(&self, paths: &Paths, provider: &str) -> Result<OAuthProvider> {
        match self {
            Self::OAuth(spec) => {
                ensure!(
                    spec.client_id.is_some() != spec.registration_client_id.is_some(),
                    "the account sign-in of {provider} needs exactly one of client_id and registration_client_id"
                );
                Ok(OAuthProvider {
                    provider: provider.into(),
                    spec: spec.clone(),
                    store: Store::new(paths, provider),
                })
            }
        }
    }
}

/// One machine-wide account connection of a provider, shared by every process of the user.
#[derive(Clone)]
pub struct OAuthProvider {
    provider: String,
    spec: OAuthSpec,
    store: Store,
}

#[derive(Debug, Serialize)]
pub struct Access {
    /// Stays the same until another account is connected.
    pub id: String,
    /// OAuth client registration that issued the token. Earlier versions used it as `id`.
    pub client_id: String,
    pub token: String,
}

#[derive(Debug, thiserror::Error)]
pub enum AccessError {
    #[error("not signed in to {display_name}; run `rh login {provider}`")]
    SignedOut { display_name: String, provider: String },
    #[error(
        "the sign-in does not include the access {display_name} needs; run `rh login {provider}` and allow it"
    )]
    ScopeDeclined { display_name: String, provider: String },
    #[error("cannot renew the {display_name} sign-in: {failure}")]
    Renewal { display_name: String, failure: Failure },
    #[error("{0:#}")]
    Store(anyhow::Error),
}

impl AccessError {
    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::Renewal { failure, .. } if failure.retryable)
    }
}

impl OAuthProvider {
    fn signed_out(&self) -> AccessError {
        AccessError::SignedOut {
            display_name: self.spec.display_name.clone(),
            provider: self.provider.clone(),
        }
    }

    fn scope_declined(&self) -> AccessError {
        AccessError::ScopeDeclined {
            display_name: self.spec.display_name.clone(),
            provider: self.provider.clone(),
        }
    }

    fn renewal(&self, failure: Failure) -> AccessError {
        AccessError::Renewal {
            display_name: self.spec.display_name.clone(),
            failure,
        }
    }

    pub fn spec(&self) -> &OAuthSpec {
        &self.spec
    }

    pub fn provider(&self) -> &str {
        &self.provider
    }
}

enum AccountAccess {
    Ready(Access),
    Renew,
    SignedOut,
    ScopeDeclined,
}

impl Account {
    fn access(&self) -> AccountAccess {
        match &self.session {
            Session::SignedOut => AccountAccess::SignedOut,
            Session::ScopeDeclined => AccountAccess::ScopeDeclined,
            Session::SignedIn(tokens) if tokens.expires_at > now_ms() + RENEW_BEFORE_MS => {
                AccountAccess::Ready(Access {
                    id: self.subject.clone(),
                    client_id: self.client_id.clone(),
                    token: tokens.access_token.clone(),
                })
            }
            Session::SignedIn(_) => AccountAccess::Renew,
        }
    }
}

impl OAuthProvider {
    fn account_access(&self, account: &Account) -> Result<Access, AccountAccess> {
        match account.access() {
            AccountAccess::Ready(access) => Ok(access),
            other => Err(other),
        }
    }

    fn access_error(&self, state: AccountAccess) -> AccessError {
        match state {
            AccountAccess::Ready(_) => unreachable!(),
            AccountAccess::Renew => self.renewal(Failure {
                code: None,
                message: "the token has already expired".into(),
                retryable: false,
            }),
            AccountAccess::SignedOut => self.signed_out(),
            AccountAccess::ScopeDeclined => self.scope_declined(),
        }
    }

    pub async fn access(&self) -> Result<Access, AccessError> {
        let host = self.store.read().map_err(AccessError::Store)?;
        let account = host.and_then(|h| h.account).ok_or_else(|| self.signed_out())?;
        match self.account_access(&account) {
            Ok(access) => return Ok(access),
            Err(AccountAccess::Renew) => {}
            Err(state) => return Err(self.access_error(state)),
        }
        let this = self.clone();
        // Dropped halfway, a renewal would lose the only valid refresh token.
        tokio::spawn(async move { this.renew().await })
            .await
            .map_err(|e| AccessError::Store(e.into()))?
    }

    async fn renew(&self) -> Result<Access, AccessError> {
        let mut store = self.store.lock().await.map_err(AccessError::Store)?;
        let Some(account) = store.host.account.as_mut() else {
            return Err(self.signed_out());
        };
        match self.account_access(account) {
            Ok(access) => return Ok(access),
            Err(AccountAccess::Renew) => {}
            Err(state) => return Err(self.access_error(state)),
        }
        let Session::SignedIn(tokens) = &account.session else {
            return Err(self.signed_out());
        };
        let mut form = vec![
            ("grant_type", "refresh_token"),
            ("client_id", account.client_id.as_str()),
            ("refresh_token", tokens.refresh_token.as_str()),
        ];
        if let Some(resource) = &self.spec.resource {
            form.push(("resource", resource));
        }
        let renewed = async { Issuer::discover(&account.issuer).await?.grant(&form).await };
        account.session = match renewed.await {
            Ok(grant) => grant.into_session(self.spec.required_scope.as_deref(), Some(&tokens.refresh_token)),
            Err(failure) if failure.ends_session() => Session::SignedOut,
            Err(failure) => return Err(self.renewal(failure)),
        };
        let access = match self.account_access(account) {
            Err(AccountAccess::Renew) => match &account.session {
                Session::SignedIn(tokens) if tokens.expires_at > now_ms() => Ok(Access {
                    id: account.subject.clone(),
                    client_id: account.client_id.clone(),
                    token: tokens.access_token.clone(),
                }),
                _ => Err(AccountAccess::Renew),
            },
            access => access,
        };
        store.save().map_err(AccessError::Store)?;
        access.map_err(|state| match state {
            AccountAccess::Renew => self.renewal(Failure {
                code: None,
                message: "the new token has already expired".into(),
                retryable: false,
            }),
            state => self.access_error(state),
        })
    }

    /// Returns whether an account was signed in.
    pub async fn logout(&self) -> Result<bool> {
        let mut store = self.store.lock().await?;
        let Some(account) = &mut store.host.account else {
            return Ok(false);
        };
        let session = std::mem::replace(&mut account.session, Session::SignedOut);
        let account = account.clone();
        let revoked = match &session {
            Session::SignedIn(tokens) => self.revoke(&account, &tokens.refresh_token).await,
            Session::SignedOut | Session::ScopeDeclined => Ok(()),
        };
        store.save()?;
        if let Err(failure) = revoked {
            bail!(
                "signed out on this machine, but {} did not confirm it: {failure}\n\
                 Disconnect the app in the settings of {} to be sure",
                self.spec.display_name,
                self.spec.display_name
            );
        }
        Ok(matches!(session, Session::SignedIn(_)))
    }

    async fn revoke(&self, account: &Account, refresh_token: &str) -> Result<(), Failure> {
        let mut attempt = 1;
        loop {
            let revoked = async {
                Issuer::discover(&account.issuer)
                    .await?
                    .revoke(&account.client_id, refresh_token)
                    .await
            };
            match revoked.await {
                Err(failure) if failure.retryable && attempt < REVOKE_ATTEMPTS => {
                    tokio::time::sleep(Duration::from_millis(500) * attempt).await;
                    attempt += 1;
                }
                result => return result,
            }
        }
    }

    /// Starts a sign-in. `another` connects a new account instead of a known one.
    pub async fn login(&self, issuer: Option<&str>, another: bool) -> Result<Login> {
        let issuer = issuer.unwrap_or(&self.spec.issuer);
        let host = {
            let store = self.store.lock().await?;
            store.save()?;
            store.host.clone()
        };
        let static_client = self.spec.client_id.as_deref();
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
        let issuer = Issuer::discover(issuer)
            .await
            .context("cannot reach the sign-in service")?;
        Login::start(self.clone(), issuer, host.id, client).await
    }
}
