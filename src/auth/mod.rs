mod callback_listener;
mod config;
mod coordinator;
mod credentials;
pub(crate) mod discovery;
mod key;
mod keyring;
mod models;
mod state;

pub use callback_listener::{
    CallbackPage, LocalCallbackListener, OAuthCallback, OAuthCallbackOutcome, PendingOAuthCallback,
};
pub use config::{
    default_oauth_redirect_uri, AuthConfig, AuthorizationCodeClientAuthMethod,
    ClientCredentialsAuthMethod, ClientRegistrationMode, JwtSigningAlgorithm,
    OAuthAuthorizationCodeConfig, OAuthClientCredentialsConfig, DEFAULT_OAUTH_REDIRECT_URI,
};
pub use coordinator::AuthCoordinator;
#[cfg(test)]
pub(crate) use coordinator::test_state_manager;
pub use credentials::{
    ClientSecret, KeyringClientSecretStore, KeyringCredentialStore, KeyringPrivateKeyStore,
    PrivateKey,
};
pub use discovery::http_endpoint_requires_oauth;
pub use key::AuthCredentialKey;
pub(crate) use keyring::SystemKeyring;
pub use models::{
    AuthError, AuthFlow, AuthRequired, AuthStatus, AuthStatusView, AuthorizationStart,
};
pub use state::KeyringStateStore;

#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
mod tests;
