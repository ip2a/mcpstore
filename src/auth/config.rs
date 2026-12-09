use serde::{Deserialize, Deserializer, Serialize};
use url::Url;

use super::models::AuthError;

/// Default OAuth redirect URI for browser login flows (CLI and API listener).
pub const DEFAULT_OAUTH_REDIRECT_URI: &str = "http://127.0.0.1:8787/oauth/callback";

/// Credential-slot sentinel used as the key's client_id for dynamically
/// registered clients. Dynamic slots are issuer-namespaced (see
/// `AuthCredentialKey::with_issuer`), so they never collide with an explicit
/// `client_id` that happens to equal this string — explicit identities keep
/// their legacy issuer-less key shape and remain fully legal here.
pub(crate) const RESERVED_DYNAMIC_CLIENT_ID: &str = "dynamic";

pub fn default_oauth_redirect_uri() -> String {
    DEFAULT_OAUTH_REDIRECT_URI.to_string()
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AuthConfig {
    #[default]
    None,
    #[serde(rename = "oauth_authorization_code")]
    OAuthAuthorizationCode(OAuthAuthorizationCodeConfig),
    #[serde(rename = "oauth_client_credentials")]
    OAuthClientCredentials(OAuthClientCredentialsConfig),
    #[serde(rename = "oauth_jwt_bearer")]
    OAuthJwtBearer(OAuthJwtBearerConfig),
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum AuthConfigInput {
    None,
    #[serde(rename = "oauth_authorization_code")]
    OAuthAuthorizationCode(OAuthAuthorizationCodeConfig),
    #[serde(rename = "oauth_client_credentials")]
    OAuthClientCredentials(OAuthClientCredentialsConfig),
    #[serde(rename = "oauth_jwt_bearer")]
    OAuthJwtBearer(OAuthJwtBearerConfig),
}

impl<'de> Deserialize<'de> for AuthConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let config = match AuthConfigInput::deserialize(deserializer)? {
            AuthConfigInput::None => Self::None,
            AuthConfigInput::OAuthAuthorizationCode(mut config) => {
                config.normalize();
                Self::OAuthAuthorizationCode(config)
            }
            AuthConfigInput::OAuthClientCredentials(config) => Self::OAuthClientCredentials(config),
            AuthConfigInput::OAuthJwtBearer(config) => Self::OAuthJwtBearer(config),
        };
        config.validate().map_err(serde::de::Error::custom)?;
        Ok(config)
    }
}

impl AuthConfig {
    pub fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }

    pub fn scopes(&self) -> &[String] {
        match self {
            Self::None => &[],
            Self::OAuthAuthorizationCode(config) => &config.scopes,
            Self::OAuthClientCredentials(config) => &config.scopes,
            Self::OAuthJwtBearer(config) => &config.scopes,
        }
    }

    pub fn resource(&self) -> Option<&str> {
        match self {
            Self::None => None,
            Self::OAuthAuthorizationCode(config) => config.resource.as_deref(),
            Self::OAuthClientCredentials(config) => config.resource.as_deref(),
            Self::OAuthJwtBearer(config) => config.resource.as_deref(),
        }
    }

    pub fn audience(&self) -> Option<&str> {
        match self {
            Self::None => None,
            Self::OAuthAuthorizationCode(config) => config.audience.as_deref(),
            Self::OAuthClientCredentials(config) => config.audience.as_deref(),
            Self::OAuthJwtBearer(config) => config.audience.as_deref(),
        }
    }

    pub fn credential_profile(&self) -> Option<&str> {
        match self {
            Self::None => None,
            Self::OAuthAuthorizationCode(config) => config.credential_profile.as_deref(),
            Self::OAuthClientCredentials(config) => config.credential_profile.as_deref(),
            Self::OAuthJwtBearer(config) => config.credential_profile.as_deref(),
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::None => Ok(()),
            Self::OAuthAuthorizationCode(config) => {
                let mut config = config.clone();
                config.normalize();
                require_non_empty("auth.redirect_uri", &config.redirect_uri)?;
                match (
                    &config.client_id,
                    &config.client_metadata_url,
                    config.client_registration,
                ) {
                    (
                        None,
                        None,
                        ClientRegistrationMode::Dynamic | ClientRegistrationMode::Auto,
                    ) => {
                        if !matches!(
                            config.client_auth_method,
                            AuthorizationCodeClientAuthMethod::None
                        ) {
                            return Err(
                                "dynamic client registration creates a public client; auth.client_auth_method requires a pre-registered auth.client_id"
                                    .to_string(),
                            );
                        }
                    }
                    (_, Some(_), ClientRegistrationMode::Dynamic)
                    | (Some(_), _, ClientRegistrationMode::Dynamic) => {
                        return Err(
                            "dynamic registration is mutually exclusive with auth.client_id and auth.client_metadata_url"
                                .to_string(),
                        );
                    }
                    (Some(client_id), None, _) => require_non_empty("auth.client_id", client_id)?,
                    (None, Some(client_metadata_url), _) => {
                        validate_client_metadata_url(client_metadata_url)?;
                        if !matches!(
                            config.client_auth_method,
                            AuthorizationCodeClientAuthMethod::None
                        ) {
                            return Err(
                                "auth.client_auth_method requires a pre-registered auth.client_id"
                                    .to_string(),
                            );
                        }
                    }
                    (Some(_), Some(_), _) => {
                        return Err(
                            "configure exactly one of auth.client_id or auth.client_metadata_url"
                                .to_string(),
                        );
                    }
                    (None, None, ClientRegistrationMode::Explicit) => {
                        return Err(
                            "configure auth.client_id, auth.client_metadata_url, or set auth.client_registration to dynamic"
                                .to_string(),
                        );
                    }
                }
                validate_common_fields(
                    &config.scopes,
                    config.resource.as_deref(),
                    config.audience.as_deref(),
                    config.credential_profile.as_deref(),
                )
            }
            Self::OAuthClientCredentials(config) => {
                require_non_empty("auth.client_id", &config.client_id)?;
                validate_common_fields(
                    &config.scopes,
                    config.resource.as_deref(),
                    config.audience.as_deref(),
                    config.credential_profile.as_deref(),
                )
            }
            Self::OAuthJwtBearer(config) => {
                require_non_empty("auth.client_id", &config.client_id)?;
                require_non_empty("auth.subject", &config.subject)?;
                validate_token_endpoint(&config.token_endpoint)?;
                validate_common_fields(
                    &config.scopes,
                    config.resource.as_deref(),
                    config.audience.as_deref(),
                    config.credential_profile.as_deref(),
                )
            }
        }
    }
}

fn validate_common_fields(
    scopes: &[String],
    resource: Option<&str>,
    audience: Option<&str>,
    credential_profile: Option<&str>,
) -> Result<(), String> {
    for scope in scopes {
        require_non_empty("auth.scopes", scope)?;
    }
    for (field, value) in [
        ("auth.resource", resource),
        ("auth.audience", audience),
        ("auth.credential_profile", credential_profile),
    ] {
        if let Some(value) = value {
            require_non_empty(field, value)?;
        }
    }
    Ok(())
}

fn require_non_empty(field: &str, value: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        return Err(format!("{field} must not be empty"));
    }
    Ok(())
}

fn validate_client_metadata_url(value: &str) -> Result<(), String> {
    let url = Url::parse(value)
        .map_err(|_| "auth.client_metadata_url must be a valid HTTPS URL".to_string())?;
    if url.scheme() != "https" || url.host_str().is_none() || url.path() == "/" {
        return Err(
            "auth.client_metadata_url must be an HTTPS URL with a non-root path".to_string(),
        );
    }
    Ok(())
}

/// The jwt-bearer token endpoint carries the signed identity assertion, so it
/// must be HTTPS — plain HTTP only for loopback, matching the registration
/// endpoint rule.
fn validate_token_endpoint(value: &str) -> Result<(), String> {
    let url =
        Url::parse(value).map_err(|_| "auth.token_endpoint must be a valid URL".to_string())?;
    let loopback = matches!(
        url.host_str(),
        Some("localhost") | Some("127.0.0.1") | Some("::1")
    );
    if url.scheme() != "https" && !(url.scheme() == "http" && loopback) {
        return Err(format!(
            "auth.token_endpoint must be HTTPS (plain HTTP only for loopback), got {value}"
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct OAuthAuthorizationCodeConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_metadata_url: Option<String>,
    /// How the OAuth client identity is obtained. Defaults to the Automatic
    /// strategy: pre-registered client when configured, else CIMD when a
    /// metadata document URL is configured, else dynamic registration at the
    /// authorization server. Registration only ever happens through the
    /// explicit login action, never while connecting.
    #[serde(default, skip_serializing_if = "ClientRegistrationMode::is_auto")]
    pub client_registration: ClientRegistrationMode,
    #[serde(default = "default_oauth_redirect_uri")]
    pub redirect_uri: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audience: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_profile: Option<String>,
    #[serde(default)]
    pub client_auth_method: AuthorizationCodeClientAuthMethod,
    /// Opt-in relaxation for multi-tenant, path-scoped authorization servers:
    /// when strict RFC 8414 discovery rejects the metadata because the
    /// advertised issuer is the origin root while the endpoints live under a
    /// path, discovery is retried with the same-origin ancestor verdict and
    /// credential-bearing endpoints pinned to the issuer origin. Off keeps
    /// the strict issuer match.
    #[serde(default)]
    pub allow_path_scoped_issuer: bool,
}

impl OAuthAuthorizationCodeConfig {
    pub fn normalize(&mut self) {
        if self.redirect_uri.trim().is_empty() {
            self.redirect_uri = default_oauth_redirect_uri();
        }
    }

    /// True when the client identity is registered at the authorization
    /// server (DCR): either an explicit `dynamic` mode or the Automatic
    /// strategy with no out-of-band identity. Such identities use the
    /// issuer-namespaced dynamic credential slots.
    pub fn uses_dynamic_identity(&self) -> bool {
        self.client_id.is_none() && self.client_metadata_url.is_none()
    }
}

/// The authentication method the user intends for a service. Persisted user
/// intent: `Auto` stays `Auto` after a login materializes an OAuth grant in
/// `auth` — the grant is the resolved artifact of that login, not a rewrite
/// of the method.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AuthMethod {
    /// Anonymous first; sign in only when the server challenges, reusing any
    /// stored identity. The effective grant lives in `auth`.
    #[default]
    Auto,
    /// No authentication intended, even if the server challenges.
    None,
    /// Static bearer token in the `Authorization` header (plain config).
    Bearer,
    /// Interactive OAuth (authorization code) is required to connect.
    OAuth,
    /// Machine-to-machine OAuth (client credentials / private key JWT).
    ClientCredentials,
    /// Cross-app access: exchange a locally signed ID-JAG (RFC 7523
    /// jwt-bearer grant) for an access token at the resource's token endpoint.
    JwtBearer,
}

impl AuthMethod {
    pub fn is_auto(&self) -> bool {
        matches!(self, Self::Auto)
    }

    /// The method implied by a concrete grant, used when `auth_method` is
    /// left at the Auto default but a grant is configured.
    pub fn of_grant(grant: &AuthConfig) -> Self {
        match grant {
            AuthConfig::None => Self::Auto,
            AuthConfig::OAuthAuthorizationCode(_) => Self::OAuth,
            AuthConfig::OAuthClientCredentials(_) => Self::ClientCredentials,
            AuthConfig::OAuthJwtBearer(_) => Self::JwtBearer,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AuthorizationCodeClientAuthMethod {
    #[default]
    None,
    ClientSecretBasic,
    ClientSecretPost,
}

/// Cross-app access (XAA): RFC 7523 jwt-bearer grant. mcpstore mints the
/// ID-JAG identity assertion locally with a signing key from the system
/// keyring (the same slot the private_key_jwt client auth uses) and exchanges
/// it at the resource authorization server's token endpoint for a regular
/// access token, which then flows through the standard stored-credential path.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct OAuthJwtBearerConfig {
    pub client_id: String,
    /// ID-JAG `sub` claim: the user the assertion represents.
    pub subject: String,
    /// Token endpoint of the resource authorization server that validates the
    /// assertion. Required up front: the exchange never invents one.
    pub token_endpoint: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
    /// ID-JAG `aud` claim override. Defaults to the issuer the authorization
    /// server advertises in its metadata (falling back to the service URL),
    /// matching the MCPJam behavior of pinning the audience to the AS issuer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audience: Option<String>,
    /// ID-JAG `iss` claim. Defaults to `client_id` (the client-signed
    /// assertion shape of RFC 7523).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issuer: Option<String>,
    /// Optional `email` claim carried on the assertion so the authorization
    /// server can resolve or provision the subject.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_profile: Option<String>,
    #[serde(default)]
    pub client_auth_method: AuthorizationCodeClientAuthMethod,
    #[serde(default)]
    pub jwt_signing_algorithm: JwtSigningAlgorithm,
}

/// How the OAuth client identity for the Authorization Code flow is obtained.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ClientRegistrationMode {
    /// Automatic strategy: use the pre-registered client when one is
    /// configured, else CIMD when a metadata document URL is configured,
    /// else dynamic registration at the authorization server.
    #[default]
    Auto,
    /// A client identity configured out of band (`client_id` or
    /// `client_metadata_url`). Never registers anything.
    Explicit,
    /// Dynamic Client Registration at the authorization server, started only
    /// by an explicit user login. The registered client id and tokens persist
    /// in the system keychain, so later connects reuse the registration.
    Dynamic,
}

impl ClientRegistrationMode {
    pub fn is_explicit(&self) -> bool {
        matches!(self, Self::Explicit)
    }

    pub fn is_dynamic(&self) -> bool {
        matches!(self, Self::Dynamic)
    }

    pub fn is_auto(&self) -> bool {
        matches!(self, Self::Auto)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct OAuthClientCredentialsConfig {
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audience: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_profile: Option<String>,
    #[serde(default)]
    pub client_auth_method: ClientCredentialsAuthMethod,
    #[serde(default)]
    pub jwt_signing_algorithm: JwtSigningAlgorithm,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ClientCredentialsAuthMethod {
    #[default]
    ClientSecretPost,
    PrivateKeyJwt,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JwtSigningAlgorithm {
    #[default]
    Rs256,
    Rs384,
    Rs512,
    Es256,
    Es384,
}

impl JwtSigningAlgorithm {
    pub(crate) fn jsonwebtoken(&self) -> jsonwebtoken::Algorithm {
        match self {
            Self::Rs256 => jsonwebtoken::Algorithm::RS256,
            Self::Rs384 => jsonwebtoken::Algorithm::RS384,
            Self::Rs512 => jsonwebtoken::Algorithm::RS512,
            Self::Es256 => jsonwebtoken::Algorithm::ES256,
            Self::Es384 => jsonwebtoken::Algorithm::ES384,
        }
    }

    /// The JOSE name an authorization server advertises in
    /// `token_endpoint_auth_signing_alg_values_supported`.
    pub(crate) fn jose_name(&self) -> &'static str {
        match self {
            Self::Rs256 => "RS256",
            Self::Rs384 => "RS384",
            Self::Rs512 => "RS512",
            Self::Es256 => "ES256",
            Self::Es384 => "ES384",
        }
    }
}

/// The signing key of a PEM file (RSA or EC), as `jsonwebtoken` encodes with it.
pub(crate) fn encoding_key(pem: &[u8]) -> Result<jsonwebtoken::EncodingKey, AuthError> {
    jsonwebtoken::EncodingKey::from_rsa_pem(pem)
        .or_else(|_| jsonwebtoken::EncodingKey::from_ec_pem(pem))
        .map_err(|_| {
            AuthError::InvalidConfig("auth private key must be a PEM RSA or EC signing key".into())
        })
}
