mod login;
mod oauth;
mod store;

pub use login::Login;
pub use oauth::{Failure, ISSUER};

use anyhow::{Context, Result, bail};
use login::Client;
use oauth::{Issuer, RESOURCE};
use rholet_protocol::now_ms;
use rholet_store::Paths;
use serde::Serialize;
use std::{sync::LazyLock, time::Duration};
use store::{Account, Session, Store};

/// OpenAI answers a renewal long before the end like one with an invalid token.
const RENEW_BEFORE_MS: u64 = 60 * 1000;
const REVOKE_ATTEMPTS: u32 = 3;

static HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .user_agent(concat!("rholet/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(30))
        .build()
        .expect("the TLS backend initializes")
});

/// The ChatGPT account of this machine, shared by every process of the user.
#[derive(Clone)]
pub struct ChatGpt {
    store: Store,
}

#[derive(Debug, Serialize)]
pub struct Access {
    /// Stays the same until another account is connected.
    pub id: String,
    pub token: String,
}

#[derive(Debug, thiserror::Error)]
pub enum AccessError {
    #[error("not signed in to ChatGPT; run `rh login`")]
    SignedOut,
    #[error("the sign-in does not cover your ChatGPT plan; run `rh login` and allow its use")]
    PlanDeclined,
    #[error("cannot renew the ChatGPT sign-in: {0}")]
    Renewal(Failure),
    #[error("{0:#}")]
    Store(anyhow::Error),
}

impl AccessError {
    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::Renewal(failure) if failure.retryable)
    }
}

impl Account {
    /// `None` when the token has to be renewed first.
    fn access(&self) -> Result<Option<Access>, AccessError> {
        match &self.session {
            Session::SignedOut => Err(AccessError::SignedOut),
            Session::PlanDeclined => Err(AccessError::PlanDeclined),
            Session::SignedIn(tokens) => {
                Ok((tokens.expires_at > now_ms() + RENEW_BEFORE_MS).then(|| Access {
                    id: self.client_id.clone(),
                    token: tokens.access_token.clone(),
                }))
            }
        }
    }
}

impl ChatGpt {
    pub fn new(paths: &Paths) -> Self {
        Self {
            store: Store::new(paths),
        }
    }

    pub async fn access(&self) -> Result<Access, AccessError> {
        let host = self.store.read().map_err(AccessError::Store)?;
        let account = host.and_then(|h| h.account).ok_or(AccessError::SignedOut)?;
        if let Some(access) = account.access()? {
            return Ok(access);
        }
        let this = self.clone();
        // Dropped halfway, a renewal would lose the only valid refresh token.
        tokio::spawn(async move { this.renew().await })
            .await
            .map_err(|e| AccessError::Store(e.into()))?
    }

    async fn renew(&self) -> Result<Access, AccessError> {
        let mut store = self.store.lock().await.map_err(AccessError::Store)?;
        let account = store.host.account.as_mut().ok_or(AccessError::SignedOut)?;
        if let Some(access) = account.access()? {
            return Ok(access);
        }
        let Session::SignedIn(tokens) = &account.session else {
            return Err(AccessError::SignedOut);
        };
        let form = [
            ("grant_type", "refresh_token"),
            ("client_id", &account.client_id),
            ("refresh_token", &tokens.refresh_token),
            ("resource", RESOURCE),
        ];
        let renewed = async { Issuer::discover(&account.issuer).await?.grant(&form).await };
        account.session = match renewed.await {
            Ok(grant) => grant.into_session(Some(&tokens.refresh_token)),
            Err(failure) if failure.ends_session() => Session::SignedOut,
            Err(failure) => return Err(AccessError::Renewal(failure)),
        };
        let access = account.access();
        store.save().map_err(AccessError::Store)?;
        access?.ok_or_else(|| {
            AccessError::Renewal(Failure {
                code: None,
                message: "the new token has already expired".into(),
                retryable: false,
            })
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
            Session::SignedOut | Session::PlanDeclined => Ok(()),
        };
        store.save()?;
        if let Err(failure) = revoked {
            bail!(
                "signed out on this machine, but OpenAI did not confirm it: {failure}\n\
                 Disconnect the app in the settings of ChatGPT to be sure"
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
    pub async fn login(&self, issuer: &str, another: bool) -> Result<Login> {
        let host = {
            let store = self.store.lock().await?;
            store.save()?;
            store.host.clone()
        };
        let pending = host.pending.filter(|r| r.issuer == issuer);
        let account = host.account.filter(|a| a.issuer == issuer);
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
