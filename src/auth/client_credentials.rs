//! Client-credentials grant (client secret or `private_key_jwt`), sent
//! directly instead of through rmcp's exchange, which flattens every
//! token-endpoint answer into an opaque failure. The request shape is rmcp's:
//! the secret goes in the request body unless the authorization server
//! advertises `client_secret_basic` only; `private_key_jwt` is a signed client
//! assertion with no `client_id` in the body (RFC 7523 §3).

use rmcp::transport::auth::AuthorizationMetadata;
use serde_json::json;
use url::{Host, Url};

use super::config::encoding_key;
use super::token_request::{basic_auth, now_epoch_secs, TokenRequest};
use super::{AuthError, OAuthClientCredentialsConfig};

const SECRET_BASIC: &str = "client_secret_basic";
const SECRET_POST: &str = "client_secret_post";
const PRIVATE_KEY_JWT: &str = "private_key_jwt";

/// Lifetime of the `private_key_jwt` client assertion.
const CLIENT_ASSERTION_TTL_SECS: u64 = 300;

/// The keyring material of the grant. It also selects the client
/// authentication: a secret authenticates in the body or the header, a key
/// signs the client assertion.
pub(crate) enum ClientCredential {
    Secret(String),
    PrivateKey(Vec<u8>),
}

/// Builds the client-credentials request against the discovered authorization
/// server. `resource` is the MCP service URL (RFC 8707).
pub(crate) fn client_credentials_request(
    config: &OAuthClientCredentialsConfig,
    credential: ClientCredential,
    metadata: &AuthorizationMetadata,
    resource: &str,
) -> Result<TokenRequest, AuthError> {
    validate_transport(resource, &metadata.token_endpoint)?;
    let mut request = TokenRequest::new(&metadata.token_endpoint);
    request.push("grant_type", "client_credentials");
    if !config.scopes.is_empty() {
        request.push("scope", config.scopes.join(" "));
    }
    request.push("resource", resource);
    match credential {
        ClientCredential::Secret(secret) => {
            let methods = supported_list(metadata, "token_endpoint_auth_methods_supported");
            if !methods.iter().any(|method| method == SECRET_POST) {
                if methods.iter().any(|method| method == SECRET_BASIC) {
                    // The header carries the client identity; repeating it in
                    // the body would be a second authentication method.
                    request.basic_auth = Some(basic_auth(&config.client_id, &secret));
                    return Ok(request);
                }
                if !methods.is_empty() {
                    return Err(unsupported(&methods));
                }
            }
            request.push("client_id", config.client_id.clone());
            request.push("client_secret", secret);
        }
        ClientCredential::PrivateKey(key) => {
            let methods = supported_list(metadata, "token_endpoint_auth_methods_supported");
            if !methods.is_empty() && !methods.iter().any(|method| method == PRIVATE_KEY_JWT) {
                return Err(unsupported(&methods));
            }
            let algorithm = config.jwt_signing_algorithm.jose_name();
            let algorithms =
                supported_list(metadata, "token_endpoint_auth_signing_alg_values_supported");
            if !algorithms.is_empty() && !algorithms.iter().any(|name| name == algorithm) {
                return Err(unsupported(&algorithms));
            }
            let audience = config
                .audience
                .as_deref()
                .or(metadata.issuer.as_deref())
                .ok_or_else(|| {
                    AuthError::InvalidConfig(
                        "authorization server metadata has no issuer to use as the private_key_jwt audience; set auth.audience"
                            .to_string(),
                    )
                })?;
            request.push(
                "client_assertion_type",
                "urn:ietf:params:oauth:client-assertion-type:jwt-bearer",
            );
            request.push(
                "client_assertion",
                client_assertion(config, &key, audience)?,
            );
        }
    }
    Ok(request)
}

/// RFC 7523 client assertion: the client identifies itself by the `iss`/`sub`
/// claims, so the request body carries no `client_id`.
fn client_assertion(
    config: &OAuthClientCredentialsConfig,
    key: &[u8],
    audience: &str,
) -> Result<String, AuthError> {
    let now = now_epoch_secs();
    let mut header = jsonwebtoken::Header::new(config.jwt_signing_algorithm.jsonwebtoken());
    header.typ = Some("client-authentication+jwt".to_string());
    let claims = json!({
        "iss": config.client_id,
        "sub": config.client_id,
        "aud": audience,
        "iat": now,
        "exp": now + CLIENT_ASSERTION_TTL_SECS,
        "jti": uuid::Uuid::new_v4().to_string(),
    });
    jsonwebtoken::encode(&header, &claims, &encoding_key(key)?).map_err(|_| {
        AuthError::InvalidConfig("auth private key could not sign the client assertion".to_string())
    })
}

/// A `Vec<String>` metadata member, keeping only short plain tokens so a
/// provider's text is never echoed back unchecked. Empty when absent.
fn supported_list(metadata: &AuthorizationMetadata, field: &str) -> Vec<String> {
    metadata
        .additional_fields
        .get(field)
        .and_then(serde_json::Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(serde_json::Value::as_str)
                .filter(|value| {
                    matches!(value.len(), 1..=32)
                        && value.bytes().all(|byte| {
                            byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
                        })
                })
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn unsupported(advertised: &[String]) -> AuthError {
    AuthError::InvalidConfig(format!(
        "authorization server does not support the configured client authentication method; it advertises {}",
        advertised.join(", ")
    ))
}

/// Credentials only travel to an HTTPS token endpoint. Plain HTTP is accepted
/// when both the resource and the token endpoint are loopback (local
/// development and test servers) — the rule rmcp applies to `private_key_jwt`,
/// here for the client secret too.
fn validate_transport(resource: &str, token_endpoint: &str) -> Result<(), AuthError> {
    let endpoint = Url::parse(token_endpoint).map_err(|_| {
        AuthError::InvalidConfig(
            "authorization server metadata has an invalid token_endpoint".to_string(),
        )
    })?;
    let loopback_pair = endpoint.scheme() == "http"
        && is_loopback(&endpoint)
        && Url::parse(resource).is_ok_and(|resource| is_loopback(&resource));
    if endpoint.scheme() == "https" || loopback_pair {
        return Ok(());
    }
    Err(AuthError::InvalidConfig(format!(
        "token endpoint must be HTTPS for the client credentials flow (plain HTTP is only allowed for loopback), got {token_endpoint}"
    )))
}

fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(domain)) => domain == "localhost" || domain.ends_with(".localhost"),
        Some(Host::Ipv4(address)) => address.is_loopback(),
        Some(Host::Ipv6(address)) => address.is_loopback(),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::TEST_RSA_PRIVATE_KEY;
    use super::super::ClientCredentialsAuthMethod;
    use super::*;

    const METHODS: &str = "token_endpoint_auth_methods_supported";

    fn metadata(
        token_endpoint: &str,
        issuer: Option<&str>,
        fields: &[(&str, serde_json::Value)],
    ) -> AuthorizationMetadata {
        let mut document = serde_json::json!({
            "authorization_endpoint": "https://issuer.example/authorize",
            "token_endpoint": token_endpoint,
            "issuer": issuer,
            "response_types_supported": ["code"],
        });
        for (name, value) in fields {
            document[name] = value.clone();
        }
        serde_json::from_value(document).unwrap()
    }

    fn config(method: ClientCredentialsAuthMethod) -> OAuthClientCredentialsConfig {
        let auth: super::super::AuthConfig = serde_json::from_value(serde_json::json!({
            "type": "oauth_client_credentials",
            "client_id": "machine-client",
            "scopes": ["tools.call"],
            "client_auth_method": method,
        }))
        .unwrap();
        let super::super::AuthConfig::OAuthClientCredentials(config) = auth else {
            panic!("expected the client-credentials grant");
        };
        config
    }

    fn pairs(request: &TokenRequest) -> Vec<(&str, &str)> {
        request
            .form
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect()
    }

    fn rejection<T>(result: Result<T, AuthError>) -> AuthError {
        result.err().expect("the request must be rejected")
    }

    /// Body by default, in the header only when the server leaves no other
    /// choice for a client secret, and never toward a non-loopback plain-HTTP
    /// endpoint.
    #[test]
    fn client_secret_takes_the_method_the_server_accepts() {
        use base64::Engine;
        let config = config(ClientCredentialsAuthMethod::ClientSecretPost);
        let secret = || ClientCredential::Secret("s3cret".to_string());
        let resource = "https://mcp.example/mcp";
        let build = |methods: Option<serde_json::Value>, token_endpoint: &str| {
            let fields = methods
                .map(|value| vec![(METHODS, value)])
                .unwrap_or_default();
            client_credentials_request(
                &config,
                secret(),
                &metadata(token_endpoint, Some("https://issuer.example"), &fields),
                resource,
            )
        };

        for advertised in [
            None,
            Some(json!(["client_secret_post"])),
            Some(json!(["client_secret_basic", "client_secret_post"])),
        ] {
            let request = build(advertised.clone(), "https://issuer.example/token").unwrap();
            assert_eq!(request.basic_auth, None, "{advertised:?}");
            assert_eq!(
                pairs(&request),
                vec![
                    ("grant_type", "client_credentials"),
                    ("scope", "tools.call"),
                    ("resource", resource),
                    ("client_id", "machine-client"),
                    ("client_secret", "s3cret"),
                ]
            );
        }

        let request = build(
            Some(json!(["client_secret_basic", "private_key_jwt"])),
            "https://issuer.example/token",
        )
        .unwrap();
        assert_eq!(
            request.basic_auth.as_deref(),
            Some(
                format!(
                    "Basic {}",
                    base64::engine::general_purpose::STANDARD.encode("machine-client:s3cret")
                )
                .as_str()
            )
        );
        assert_eq!(
            pairs(&request),
            vec![
                ("grant_type", "client_credentials"),
                ("scope", "tools.call"),
                ("resource", resource),
            ]
        );

        let error = rejection(build(
            Some(json!(["private_key_jwt"])),
            "https://issuer.example/token",
        ));
        assert_eq!(
            error.to_string(),
            "authentication configuration is invalid: authorization server does not support the configured client authentication method; it advertises private_key_jwt"
        );

        let error = rejection(build(None, "http://auth.example/token"));
        assert!(error.to_string().contains("must be HTTPS"), "{error}");
    }

    /// `private_key_jwt`: a signed client assertion in the body, no
    /// `client_id`, and the advertised method and algorithm are enforced.
    #[test]
    fn private_key_jwt_signs_a_client_assertion() {
        use base64::Engine;
        let config = config(ClientCredentialsAuthMethod::PrivateKeyJwt);
        let key = || ClientCredential::PrivateKey(TEST_RSA_PRIVATE_KEY.as_bytes().to_vec());
        let build = |issuer: Option<&str>, fields: &[(&str, serde_json::Value)]| {
            client_credentials_request(
                &config,
                key(),
                &metadata("https://issuer.example/token", issuer, fields),
                "https://mcp.example/mcp",
            )
        };

        let request = build(
            Some("https://issuer.example"),
            &[(METHODS, json!(["private_key_jwt"]))],
        )
        .unwrap();
        assert_eq!(request.basic_auth, None);
        let names: Vec<_> = request.form.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            [
                "grant_type",
                "scope",
                "resource",
                "client_assertion_type",
                "client_assertion"
            ]
        );
        let assertion = request.form[4].1.split('.').collect::<Vec<_>>();
        let decode = |segment: &str| -> serde_json::Value {
            serde_json::from_slice(
                &base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .decode(segment)
                    .unwrap(),
            )
            .unwrap()
        };
        let header = decode(assertion[0]);
        let claims = decode(assertion[1]);
        assert_eq!(header["alg"], "RS256");
        assert_eq!(header["typ"], "client-authentication+jwt");
        assert_eq!(claims["iss"], "machine-client");
        assert_eq!(claims["sub"], "machine-client");
        assert_eq!(claims["aud"], "https://issuer.example");

        let error = rejection(build(
            Some("https://issuer.example"),
            &[
                (METHODS, json!(["private_key_jwt"])),
                (
                    "token_endpoint_auth_signing_alg_values_supported",
                    json!(["ES256"]),
                ),
            ],
        ));
        assert!(error.to_string().contains("it advertises ES256"), "{error}");
        let error = rejection(build(
            Some("https://issuer.example"),
            &[(METHODS, json!(["client_secret_basic"]))],
        ));
        assert!(
            error
                .to_string()
                .contains("it advertises client_secret_basic"),
            "{error}"
        );
        let error = rejection(build(None, &[]));
        assert!(error.to_string().contains("set auth.audience"), "{error}");
    }
}
