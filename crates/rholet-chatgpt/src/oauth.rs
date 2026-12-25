use crate::{
    HTTP,
    store::{Session, Tokens},
};
use anyhow::{Context, Result, ensure};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header, jwk::JwkSet};
use reqwest::{RequestBuilder, Response};
use rholet_protocol::now_ms;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::Value;
use std::error::Error;

pub const ISSUER: &str = "https://auth.openai.com";
pub const RESOURCE: &str = "https://api.openai.com/v1";
const PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";
pub const SCOPE: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";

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
    revocation_endpoint: String,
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
    pub fn into_session(self, previous_refresh_token: Option<&str>) -> Session {
        let plan = self
            .scope
            .is_none_or(|scope| scope.split_whitespace().any(|s| s == PLAN_SCOPE));
        match self.refresh_token.or(previous_refresh_token.map(str::to_owned)) {
            Some(refresh_token) if plan => Session::SignedIn(Tokens {
                access_token: self.access_token,
                refresh_token,
                expires_at: now_ms() + self.expires_in * 1000,
            }),
            _ => Session::PlanDeclined,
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

impl Issuer {
    pub async fn discover(issuer: &str) -> Result<Self, Failure> {
        let found: Self = fetch(HTTP.get(format!("{issuer}/.well-known/openid-configuration"))).await?;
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
        fetch(HTTP.post(&self.token_endpoint).form(form)).await
    }

    pub async fn revoke(&self, client_id: &str, refresh_token: &str) -> Result<(), Failure> {
        let form = [
            ("token", refresh_token),
            ("token_type_hint", "refresh_token"),
            ("client_id", client_id),
        ];
        send(HTTP.post(&self.revocation_endpoint).form(&form)).await?;
        Ok(())
    }

    pub async fn identify(&self, id_token: &str, client_id: &str, nonce: &str) -> Result<Identity> {
        let keys: JwkSet = fetch(HTTP.get(&self.jwks_uri)).await?;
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
