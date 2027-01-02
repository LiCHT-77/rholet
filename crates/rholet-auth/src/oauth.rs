use crate::store;
use anyhow::{Context, Result, ensure};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header, jwk::JwkSet};
use reqwest::{RequestBuilder, Response};
use rholet_protocol::now_ms;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::Value;
use std::{error::Error, sync::LazyLock, time::Duration};
use tokio::time;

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

fn http() -> Result<&'static reqwest::Client, Failure> {
    HTTP.as_ref().map_err(|message| Failure {
        code: None,
        message: message.clone(),
        retryable: false,
    })
}

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct Failure {
    pub code: Option<String>,
    pub message: String,
    pub retryable: bool,
}

impl Failure {
    pub fn ends_session(&self) -> bool {
        matches!(
            self.code.as_deref(),
            Some(
                "invalid_grant"
                    | "invalid_refresh_token"
                    | "token_expired"
                    | "refresh_token_expired"
                    | "refresh_token_invalidated"
                    | "refresh_token_reused"
            )
        )
    }
}

impl From<reqwest::Error> for Failure {
    fn from(e: reqwest::Error) -> Self {
        let mut message = e.to_string();
        let mut source = e.source();
        while let Some(cause) = source {
            message = format!("{message}: {cause}");
            source = cause.source();
        }
        Self {
            code: None,
            message,
            retryable: !e.is_decode() && !e.is_builder(),
        }
    }
}

async fn send(request: RequestBuilder) -> Result<Response, Failure> {
    let response = request.send().await?;
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let body: Value = response.json().await.unwrap_or_default();
    let error = &body["error"];
    let code = error.as_str().or(error["code"].as_str()).map(str::to_owned);
    let text = body["error_description"]
        .as_str()
        .or(body["error_reason"].as_str())
        .or(error["message"].as_str())
        .or(code.as_deref())
        .unwrap_or("no explanation was given");
    Err(Failure {
        message: format!("{status}: {text}"),
        code,
        retryable: status.is_server_error() || matches!(status.as_u16(), 408 | 429),
    })
}

async fn fetch<T: DeserializeOwned>(request: RequestBuilder) -> Result<T, Failure> {
    Ok(send(request).await?.json().await?)
}

#[derive(Deserialize)]
pub struct Issuer {
    pub issuer: String,
    pub authorization_endpoint: String,
    token_endpoint: String,
    #[serde(default)]
    revocation_endpoint: Option<String>,
    jwks_uri: String,
}

#[derive(Deserialize)]
pub struct Grant {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: u64,
    scope: Option<String>,
    pub id_token: Option<String>,
}

impl Grant {
    pub fn into_session(
        self,
        required_scope: Option<&str>,
        previous_refresh_token: Option<&str>,
    ) -> store::Session {
        let covered = required_scope.is_none_or(|required| {
            self.scope
                .is_none_or(|scope| scope.split_whitespace().any(|s| s == required))
        });
        match self.refresh_token.or(previous_refresh_token.map(str::to_owned)) {
            Some(refresh_token) if covered => store::Session::SignedIn(store::Tokens {
                access_token: self.access_token,
                refresh_token,
                expires_at: now_ms() + self.expires_in * 1000,
            }),
            _ => store::Session::ScopeDeclined,
        }
    }
}

#[derive(Deserialize)]
pub struct Identity {
    #[serde(rename = "sub")]
    pub subject: String,
    pub email: Option<String>,
    nonce: Option<String>,
}

/// Ends the access of a refresh token, again after failures that may pass.
pub async fn revoke(
    issuer: &str,
    client_id: &str,
    refresh_token: &str,
    retry_base_ms: u64,
) -> Result<(), Failure> {
    let mut attempt = 1;
    loop {
        let revoked = async {
            Issuer::discover(issuer)
                .await?
                .revoke(client_id, refresh_token)
                .await
        };
        match revoked.await {
            Err(failure) if failure.retryable && attempt < REVOKE_ATTEMPTS => {
                time::sleep(Duration::from_millis(retry_base_ms).saturating_mul(attempt)).await;
                attempt += 1;
            }
            result => return result,
        }
    }
}

impl Issuer {
    pub async fn discover(issuer: &str) -> Result<Self, Failure> {
        let found: Self = fetch(http()?.get(format!("{issuer}/.well-known/openid-configuration"))).await?;
        if found.issuer != issuer {
            return Err(Failure {
                code: None,
                message: format!("{issuer} describes itself as {}", found.issuer),
                retryable: false,
            });
        }
        Ok(found)
    }

    pub async fn grant(&self, form: &[(&str, &str)]) -> Result<Grant, Failure> {
        fetch(http()?.post(&self.token_endpoint).form(form)).await
    }

    pub async fn revoke(&self, client_id: &str, refresh_token: &str) -> Result<(), Failure> {
        let Some(endpoint) = &self.revocation_endpoint else {
            return Ok(());
        };
        let form = [
            ("token", refresh_token),
            ("token_type_hint", "refresh_token"),
            ("client_id", client_id),
        ];
        send(http()?.post(endpoint).form(&form)).await?;
        Ok(())
    }

    pub async fn identify(&self, id_token: &str, client_id: &str, nonce: &str) -> Result<Identity> {
        let keys: JwkSet = fetch(http()?.get(&self.jwks_uri)).await?;
        let kid = decode_header(id_token)?.kid.context("it names no key")?;
        let key = DecodingKey::from_jwk(keys.find(&kid).context("it is signed with an unknown key")?)?;
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_required_spec_claims(&["aud", "exp", "iss", "sub"]);
        validation.set_audience(&[client_id]);
        validation.set_issuer(&[&self.issuer]);
        let identity = decode::<Identity>(id_token, &key, &validation)?.claims;
        ensure!(
            identity.nonce.as_deref() == Some(nonce),
            "it belongs to another sign-in"
        );
        Ok(identity)
    }
}
