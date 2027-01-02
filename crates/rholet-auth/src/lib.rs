mod login;
mod oauth;
mod plugin;
mod provider;
mod store;

pub use login::Login;
pub use oauth::Failure;
pub use plugin::{ProviderSignIn, discover_provider};
pub use provider::{Access, AccessError, OAuthProvider, OAuthSpec, ProviderAuth};
