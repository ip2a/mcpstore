//! RFC 7523 jwt-bearer grant (cross-app access / XAA).
//!
//! mcpstore mints the ID-JAG identity assertion locally — claims follow the
//! MCPJam reference (`iss`, `sub`, `aud` = the resource authorization server's
//! issuer, `client_id`, `jti`, `iat`, `exp`, plus optional `resource`,
//! `scope`, `email`) — signs it with the keyring private key, and exchanges it
//! at the configured token endpoint. The returned token is a regular OAuth
//! response, so it enters the standard stored-credential path and the
//! transport serves it as a plain bearer token.
//!
//! The token endpoint is validated at config parse time (HTTPS, loopback
//! excepted) because the assertion is identity-bearing credential material.

use jsonwebtoken::Header;
use serde_json::json;

use super::token_request::{basic_auth, now_epoch_secs, TokenRequest};
use super::{AuthError, AuthorizationCodeClientAuthMethod, OAuthJwtBearerConfig};

/// Mirrors the MCPJam test-IdP TTL: short-lived, single-exchange assertions.
const ID_JAG_TTL_SECS: u64 = 300;

/// `typ` header value from the ID-JAG draft (`oauth-id-jag+jwt`).
const ID_JAG_TYP: &str = "oauth-id-jag+jwt";

pub(crate) const JWT_BEARER_GRANT: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";

/// Signs the ID-JAG identity assertion. `audience` is the pre-resolved
/// audience (configured override, else the advertised AS issuer, else the
/// service URL); `resource` is the RFC 8707 resource indicator carried on the
/// assertion when the AS supports it.
pub(crate) fn mint_id_jag(
    config: &OAuthJwtBearerConfig,
    signing_key: &[u8],
    audience: &str,
    resource: &str,
) -> Result<String, AuthError> {
    let now = now_epoch_secs();
    let mut claims = serde_json::Map::new();
    claims.insert(
        "iss".into(),
        json!(config
            .issuer
            .clone()
            .unwrap_or_else(|| config.client_id.clone())),
    );
    claims.insert("sub".into(), json!(config.subject));
    claims.insert("aud".into(), json!(audience));
    claims.insert("client_id".into(), json!(config.client_id));
    claims.insert("jti".into(), json!(uuid::Uuid::new_v4().to_string()));
    claims.insert("iat".into(), json!(now));
    claims.insert("exp".into(), json!(now + ID_JAG_TTL_SECS));
    if !resource.is_empty() {
        claims.insert("resource".into(), json!(resource));
    }
    if !config.scopes.is_empty() {
        claims.insert("scope".into(), json!(config.scopes.join(" ")));
    }
    if let Some(email) = config.email.as_deref() {
        claims.insert("email".into(), json!(email));
    }
    let header = Header {
        typ: Some(ID_JAG_TYP.to_string()),
        ..Header::new(config.jwt_signing_algorithm.jsonwebtoken())
    };
    jsonwebtoken::encode(&header, &claims, &super::config::encoding_key(signing_key)?)
        .map_err(|_| AuthError::InvalidConfig("auth private key could not sign the ID-JAG".into()))
}

/// The token request, mirroring the MCPJam `buildJwtBearerRequest`: only the
/// populated fields are emitted, and `client_secret_basic` carries the client
/// identity in the header alone.
pub(crate) fn token_request(
    config: &OAuthJwtBearerConfig,
    token_endpoint: &str,
    assertion: &str,
    resource: &str,
    client_secret: Option<&str>,
) -> Result<TokenRequest, AuthError> {
    let mut request = TokenRequest::new(token_endpoint);
    request.push("grant_type", JWT_BEARER_GRANT);
    request.push("assertion", assertion);
    // The header carries the client identity under `client_secret_basic`;
    // every other method states it in the body.
    if config.client_auth_method != AuthorizationCodeClientAuthMethod::ClientSecretBasic {
        request.push("client_id", config.client_id.clone());
    }
    match config.client_auth_method {
        AuthorizationCodeClientAuthMethod::None => {}
        AuthorizationCodeClientAuthMethod::ClientSecretPost => {
            let secret = client_secret.ok_or(AuthError::MissingClientCredential)?;
            request.push("client_secret", secret);
        }
        AuthorizationCodeClientAuthMethod::ClientSecretBasic => {
            let secret = client_secret.ok_or(AuthError::MissingClientCredential)?;
            request.basic_auth = Some(basic_auth(&config.client_id, secret));
        }
    }
    if !config.scopes.is_empty() {
        request.push("scope", config.scopes.join(" "));
    }
    if !resource.is_empty() {
        request.push("resource", resource);
    }
    Ok(request)
}
