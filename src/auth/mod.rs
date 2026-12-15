mod callback_listener;
mod client_credentials;
mod config;
mod coordinator;
mod credentials;
pub(crate) mod discovery;
mod jwt_bearer;
mod key;
mod keyring;
mod models;
mod path_scoped;
mod state;
mod token_request;

pub use callback_listener::{
    CallbackPage, LocalCallbackListener, OAuthCallback, OAuthCallbackOutcome, PendingOAuthCallback,
};
pub use config::{
    default_oauth_redirect_uri, AuthConfig, AuthMethod, AuthorizationCodeClientAuthMethod,
    ClientCredentialsAuthMethod, ClientRegistrationMode, JwtSigningAlgorithm,
    OAuthAuthorizationCodeConfig, OAuthClientCredentialsConfig, OAuthJwtBearerConfig,
    DEFAULT_OAUTH_REDIRECT_URI,
};
pub(crate) use coordinator::is_bearer_challenge;
#[cfg(test)]
pub(crate) use coordinator::test_state_manager;
pub use coordinator::AuthCoordinator;
pub use credentials::{
    ClientSecret, KeyringClientSecretStore, KeyringCredentialStore, KeyringPrivateKeyStore,
    PrivateKey,
};
pub use discovery::http_endpoint_requires_oauth;
pub use key::AuthCredentialKey;
pub(crate) use keyring::SystemKeyring;
pub use models::{
    AuthError, AuthFlow, AuthRequired, AuthStatus, AuthStatusView, AuthTraceStep,
    AuthorizationStart, KeyringCredentials, ToolResultChallenge,
};
pub use state::KeyringStateStore;

#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
mod tests;
