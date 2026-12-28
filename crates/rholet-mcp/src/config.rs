use serde::Deserialize;
use std::{collections::BTreeMap, time::Duration};

#[derive(Clone, Debug, Deserialize)]
pub struct ServerConfig {
    #[serde(flatten)]
    pub endpoint: Endpoint,
    /// How long to wait for an answer that shows no progress.
    #[serde(default = "default_timeout")]
    pub timeout_seconds: f64,
    /// Skips the probe for the current protocol and starts with this version.
    pub protocol_version: Option<String>,
}

fn default_timeout() -> f64 {
    60.0
}

impl ServerConfig {
    pub fn timeout(&self) -> Duration {
        Duration::try_from_secs_f64(self.timeout_seconds).unwrap_or(Duration::MAX)
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum Endpoint {
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
        cwd: Option<String>,
    },
    Http(Box<HttpEndpoint>),
}

#[derive(Clone, Debug, Deserialize)]
pub struct HttpEndpoint {
    pub url: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub auth: Auth,
    /// Lets the authorization server live at a private address that the server's metadata names.
    #[serde(default)]
    pub allow_private_addresses: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Auth {
    /// The user signs in through a browser.
    Oauth(OauthClient),
    /// The client acts for itself.
    ClientCredentials(ClientCredentials),
    /// The user's sign-in at the company identity provider covers the server.
    Enterprise(Enterprise),
}

impl Default for Auth {
    fn default() -> Self {
        Self::Oauth(OauthClient::default())
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OauthClient {
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    /// HTTPS address of a client ID metadata document that describes this client.
    pub client_metadata_url: Option<String>,
    /// The only authorization server that may be used.
    pub issuer: Option<String>,
    /// Replaces the scopes the server asks for.
    #[serde(default)]
    pub scopes: Vec<String>,
    /// Port for the browser to return to, for clients registered with a fixed one.
    #[serde(default)]
    pub redirect_port: u16,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientCredentials {
    pub client_id: String,
    pub client_secret: Option<String>,
    pub private_key_pem: Option<String>,
    pub signing_algorithm: Option<String>,
    pub issuer: Option<String>,
    #[serde(default)]
    pub scopes: Vec<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Enterprise {
    pub client_id: String,
    pub client_secret: Option<String>,
    pub issuer: Option<String>,
    #[serde(default)]
    pub scopes: Vec<String>,
    pub idp: IdentityProvider,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdentityProvider {
    pub issuer: String,
    pub client_id: String,
    pub client_secret: Option<String>,
    pub token_endpoint: Option<String>,
    #[serde(default)]
    pub redirect_port: u16,
    /// Tokens obtained elsewhere. Without them the user signs in to the identity provider.
    pub id_token: Option<String>,
    pub refresh_token: Option<String>,
}
