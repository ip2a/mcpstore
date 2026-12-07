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

use std::time::{SystemTime, UNIX_EPOCH};

use jsonwebtoken::{Algorithm, EncodingKey, Header};
use rmcp::transport::auth::OAuthTokenResponse;
use serde_json::json;

use super::{
    AuthError, AuthorizationCodeClientAuthMethod, JwtSigningAlgorithm, OAuthJwtBearerConfig,
};

/// Mirrors the MCPJam test-IdP TTL: short-lived, single-exchange assertions.
const ID_JAG_TTL_SECS: u64 = 300;

/// `typ` header value from the ID-JAG draft (`oauth-id-jag+jwt`).
const ID_JAG_TYP: &str = "oauth-id-jag+jwt";

pub(crate) const JWT_BEARER_GRANT: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";

/// Token documents are small; anything bigger is noise, not an OAuth body.
const MAX_TOKEN_BODY_BYTES: usize = 1024 * 1024;

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn jwt_algorithm(algorithm: &JwtSigningAlgorithm) -> Algorithm {
    match algorithm {
        JwtSigningAlgorithm::Rs256 => Algorithm::RS256,
        JwtSigningAlgorithm::Rs384 => Algorithm::RS384,
        JwtSigningAlgorithm::Rs512 => Algorithm::RS512,
        JwtSigningAlgorithm::Es256 => Algorithm::ES256,
        JwtSigningAlgorithm::Es384 => Algorithm::ES384,
    }
}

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
        json!(config.issuer.clone().unwrap_or_else(|| config.client_id.clone())),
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
        ..Header::new(jwt_algorithm(&config.jwt_signing_algorithm))
    };
    let encoding_key = EncodingKey::from_rsa_pem(signing_key)
        .or_else(|_| EncodingKey::from_ec_pem(signing_key))
        .map_err(|_| AuthError::InvalidConfig(
            "auth private key must be a PEM RSA or EC signing key".to_string(),
        ))?;
    jsonwebtoken::encode(&header, &claims, &encoding_key)
        .map_err(|_| AuthError::InvalidConfig("auth private key could not sign the ID-JAG".into()))
}

/// The token-exchange form body, mirroring `buildJwtBearerBody`: only the
/// populated fields are emitted (public client, no scope/resource).
pub(crate) fn build_jwt_bearer_body(
    config: &OAuthJwtBearerConfig,
    assertion: &str,
    resource: &str,
) -> Vec<(String, String)> {
    let mut pairs = vec![
        ("grant_type".to_string(), JWT_BEARER_GRANT.to_string()),
        ("assertion".to_string(), assertion.to_string()),
        ("client_id".to_string(), config.client_id.clone()),
    ];
    if !config.scopes.is_empty() {
        pairs.push(("scope".to_string(), config.scopes.join(" ")));
    }
    if !resource.is_empty() {
        pairs.push(("resource".to_string(), resource.to_string()));
    }
    pairs
}

/// Basic auth header value for `client_secret_basic` (RFC 6749 §2.3.1:
/// url-encode both values before joining and encoding).
pub(crate) fn basic_auth_header(client_id: &str, client_secret: &str) -> String {
    let encode = |value: &str| {
        let mut out = String::new();
        for byte in value.bytes() {
            match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                    out.push(byte as char)
                }
                b' ' => out.push_str("%20"),
                _ => out.push_str(&format!("%{byte:02X}")),
            }
        }
        out
    };
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(format!(
        "{}:{}",
        encode(client_id),
        encode(client_secret)
    ))
}

/// Exchanges the assertion at the token endpoint. Never logs the provider's
/// rejection body — the error class and status code are all callers get.
pub(crate) async fn exchange_jwt_bearer(
    config: &OAuthJwtBearerConfig,
    token_endpoint: &str,
    assertion: &str,
    resource: &str,
    client_secret: Option<&str>,
) -> Result<OAuthTokenResponse, AuthError> {
    let mut pairs = build_jwt_bearer_body(config, assertion, resource);
    let mut request = reqwest::Client::new()
        .post(token_endpoint)
        .header("Accept", "application/json")
        .timeout(std::time::Duration::from_secs(30));
    match config.client_auth_method {
        AuthorizationCodeClientAuthMethod::None => {}
        AuthorizationCodeClientAuthMethod::ClientSecretPost => {
            let secret = client_secret.ok_or(AuthError::MissingClientCredential)?;
            pairs.push(("client_secret".to_string(), secret.to_string()));
        }
        AuthorizationCodeClientAuthMethod::ClientSecretBasic => {
            let secret = client_secret.ok_or(AuthError::MissingClientCredential)?;
            request = request.header(
                "Authorization",
                format!("Basic {}", basic_auth_header(&config.client_id, secret)),
            );
        }
    }
    let response = request
        .form(&pairs)
        .send()
        .await
        .map_err(|_| AuthError::ProviderFailure)?;
    let status = response.status();
    let body = response
        .bytes()
        .await
        .map_err(|_| AuthError::ProviderFailure)?;
    if !status.is_success() {
        tracing::warn!(
            target: "mcpstore::auth",
            status = status.as_u16(),
            "jwt-bearer token exchange rejected"
        );
        return Err(AuthError::ProviderFailure);
    }
    // Token documents are small; anything bigger is noise, not an OAuth body.
    if body.len() > MAX_TOKEN_BODY_BYTES {
        return Err(AuthError::ProviderFailure);
    }
    serde_json::from_slice::<OAuthTokenResponse>(&body).map_err(|_| AuthError::InvalidStoredData)
}
