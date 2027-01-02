use crate::login;
use crate::oauth;
use crate::spec;
use crate::store;
use anyhow::{Result, bail, ensure};
use rholet_protocol::now_ms;
use rholet_store::Paths;
use serde::{Deserialize, Serialize};
use std::mem;

/// Renewal starts early because issuers can answer the end of a token like an invalid one.
const RENEW_BEFORE_MS: u64 = 60 * 1000;

/// How a provider signs a user in and keeps the sign-in fresh.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProviderAuth {
    #[serde(rename = "oauth")]
    OAuth(spec::OAuthSpec),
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
                    store: store::Store::new(paths, provider),
                })
            }
        }
    }
}

/// One machine-wide account connection of a provider, shared by every process of the user.
#[derive(Clone)]
pub struct OAuthProvider {
    provider: String,
    spec: spec::OAuthSpec,
    store: store::Store,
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
    Renewal {
        display_name: String,
        failure: oauth::Failure,
    },
    #[error("{0:#}")]
    Store(anyhow::Error),
}

impl AccessError {
    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::Renewal { failure, .. } if failure.retryable)
    }
}

/// Why the stored tokens give no access.
enum NoAccess {
    Renew,
    SignedOut,
    ScopeDeclined,
}

fn stored_access(account: &store::Account) -> Result<Access, NoAccess> {
    match &account.session {
        store::Session::SignedOut => Err(NoAccess::SignedOut),
        store::Session::ScopeDeclined => Err(NoAccess::ScopeDeclined),
        store::Session::SignedIn(tokens) if !tokens.expired_at(now_ms() + RENEW_BEFORE_MS) => Ok(Access {
            id: account.subject.clone(),
            client_id: account.client_id.clone(),
            token: tokens.access_token.clone(),
        }),
        store::Session::SignedIn(_) => Err(NoAccess::Renew),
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

    fn renewal(&self, failure: oauth::Failure) -> AccessError {
        AccessError::Renewal {
            display_name: self.spec.display_name.clone(),
            failure,
        }
    }

    pub fn spec(&self) -> &spec::OAuthSpec {
        &self.spec
    }

    /// Starts a sign-in. `another` connects a new account instead of a known one.
    pub async fn login(&self, issuer: Option<&str>, another: bool) -> Result<login::Login> {
        login::Login::start(&self.provider, &self.spec, &self.store, issuer, another).await
    }

    fn access_error(&self, state: NoAccess) -> AccessError {
        match state {
            NoAccess::Renew => self.renewal(oauth::Failure {
                code: None,
                message: "the token has already expired".into(),
                retryable: false,
            }),
            NoAccess::SignedOut => self.signed_out(),
            NoAccess::ScopeDeclined => self.scope_declined(),
        }
    }

    pub async fn access(&self) -> Result<Access, AccessError> {
        let host = self.store.read().map_err(AccessError::Store)?;
        let account = host.and_then(|h| h.account).ok_or_else(|| self.signed_out())?;
        match stored_access(&account) {
            Ok(access) => return Ok(access),
            Err(NoAccess::Renew) => {}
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
        match stored_access(account) {
            Ok(access) => return Ok(access),
            Err(NoAccess::Renew) => {}
            Err(state) => return Err(self.access_error(state)),
        }
        let store::Session::SignedIn(tokens) = &account.session else {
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
        let renewed = async { oauth::Issuer::discover(&account.issuer).await?.grant(&form).await };
        account.session = match renewed.await {
            Ok(grant) => grant.into_session(self.spec.required_scope.as_deref(), Some(&tokens.refresh_token)),
            Err(failure) if failure.ends_session() => store::Session::SignedOut,
            Err(failure) => return Err(self.renewal(failure)),
        };
        let access = match stored_access(account) {
            Err(NoAccess::Renew) => match &account.session {
                store::Session::SignedIn(tokens) if !tokens.expired_at(now_ms()) => Ok(Access {
                    id: account.subject.clone(),
                    client_id: account.client_id.clone(),
                    token: tokens.access_token.clone(),
                }),
                _ => Err(NoAccess::Renew),
            },
            access => access,
        };
        store.save().map_err(AccessError::Store)?;
        access.map_err(|state| match state {
            NoAccess::Renew => self.renewal(oauth::Failure {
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
        let session = mem::replace(&mut account.session, store::Session::SignedOut);
        let account = account.clone();
        let revoked = match &session {
            store::Session::SignedIn(tokens) => {
                oauth::revoke(
                    &account.issuer,
                    &account.client_id,
                    &tokens.refresh_token,
                    self.spec.revoke_retry_base_ms,
                )
                .await
            }
            store::Session::SignedOut | store::Session::ScopeDeclined => Ok(()),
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
        Ok(matches!(session, store::Session::SignedIn(_)))
    }
}
