use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const DEFAULT_REVOKE_RETRY_BASE_MS: u64 = 500;

fn revoke_retry_base_ms() -> u64 {
    DEFAULT_REVOKE_RETRY_BASE_MS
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
    /// Base delay before another attempt to revoke a refresh token. It is multiplied by the attempt number.
    #[serde(default = "revoke_retry_base_ms")]
    pub revoke_retry_base_ms: u64,
}
