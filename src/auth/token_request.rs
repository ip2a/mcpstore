//! Direct token-endpoint requests for the non-interactive grants (client
//! credentials, jwt-bearer). One request path, so every grant reports a
//! rejection the same way: the HTTP status plus the RFC 6749 §5.2 `error`
//! code. The provider's free text is dropped — it can echo request material,
//! and the code is what the user acts on.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rmcp::transport::auth::OAuthTokenResponse;

use super::AuthError;

/// Token documents are small; anything bigger is noise, not an OAuth body.
const MAX_TOKEN_BODY_BYTES: usize = 1024 * 1024;

pub(crate) fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Whether `value` is shaped like an OAuth protocol name (`invalid_client`,
/// `client_secret_basic`, …): bounded, lowercase snake_case. Provider-supplied
/// text is only ever repeated back to the user when it passes this.
pub(crate) fn is_protocol_name(value: &str) -> bool {
    matches!(value.len(), 1..=64)
        && value.bytes().enumerate().all(|(index, byte)| {
            byte.is_ascii_lowercase() || (index > 0 && (byte.is_ascii_digit() || byte == b'_'))
        })
}

/// The RFC 6749 §5.2 `error` member of a rejection body, when it is shaped
/// like one.
fn oauth_error_code(body: &[u8]) -> Option<String> {
    let value: serde_json::Value = serde_json::from_slice(body).ok()?;
    let code = value.get("error")?.as_str()?;
    is_protocol_name(code).then(|| code.to_string())
}

/// `Authorization` header value for `client_secret_basic`. RFC 6749 §2.3.1:
/// each credential is form-urlencoded first (space becomes `+`), then the
/// `id:secret` pair is base64-encoded.
pub(crate) fn basic_auth(client_id: &str, client_secret: &str) -> String {
    let form_urlencode = |value: &str| {
        let mut out = String::new();
        for byte in value.bytes() {
            match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => {
                    out.push(byte as char)
                }
                b' ' => out.push('+'),
                _ => out.push_str(&format!("%{byte:02X}")),
            }
        }
        out
    };
    use base64::Engine;
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!(
            "{}:{}",
            form_urlencode(client_id),
            form_urlencode(client_secret)
        ))
    )
}

/// A token-endpoint request ready to send.
pub(crate) struct TokenRequest {
    pub(crate) endpoint: String,
    pub(crate) form: Vec<(String, String)>,
    /// Full `Authorization` header value for `client_secret_basic`.
    pub(crate) basic_auth: Option<String>,
}

impl TokenRequest {
    pub(crate) fn new(endpoint: &str) -> Self {
        Self {
            endpoint: endpoint.to_string(),
            form: Vec::new(),
            basic_auth: None,
        }
    }

    pub(crate) fn push(&mut self, name: &str, value: impl Into<String>) {
        self.form.push((name.to_string(), value.into()));
    }

    /// POSTs the form to the token endpoint.
    ///
    /// A 4xx answer is a rejection and keeps its status and error code; anything
    /// else that is not a success — a 5xx, a redirect, an unreachable host — is
    /// a provider failure.
    pub(crate) async fn send(&self) -> Result<OAuthTokenResponse, AuthError> {
        let mut request = reqwest::Client::new()
            .post(&self.endpoint)
            .header("Accept", "application/json")
            .timeout(Duration::from_secs(30));
        if let Some(value) = &self.basic_auth {
            request = request.header("Authorization", value);
        }
        let response = request
            .form(&self.form)
            .send()
            .await
            .map_err(|_| AuthError::ProviderFailure)?;
        let status = response.status();
        let body = response
            .bytes()
            .await
            .map_err(|_| AuthError::ProviderFailure)?;
        if !status.is_success() {
            if !(400..500).contains(&status.as_u16()) {
                return Err(AuthError::ProviderFailure);
            }
            let code = oauth_error_code(&body);
            tracing::warn!(
                target: "mcpstore::auth",
                status = status.as_u16(),
                code = code.as_deref().unwrap_or(""),
                "token request rejected"
            );
            return Err(AuthError::TokenRequestRejected {
                status: status.as_u16(),
                code,
            });
        }
        if body.len() > MAX_TOKEN_BODY_BYTES {
            return Err(AuthError::ProviderFailure);
        }
        serde_json::from_slice(&body).map_err(|_| AuthError::InvalidStoredData)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only a well-formed RFC 6749 error code is kept from a rejection body;
    /// the description, an HTML page, or an oversized value contribute
    /// nothing.
    #[test]
    fn rejection_keeps_only_a_well_formed_error_code() {
        let parse = |body: &str| oauth_error_code(body.as_bytes());
        assert_eq!(
            parse(r#"{"error":"invalid_client","error_description":"bad secret"}"#).as_deref(),
            Some("invalid_client")
        );
        for body in [
            "<html>404</html>",
            r#"{"error_description":"no code"}"#,
            r#"{"error":"Client Authentication failed."}"#,
            &format!(r#"{{"error":"{}"}}"#, "a".repeat(65)),
        ] {
            assert_eq!(parse(body), None, "body: {body}");
        }
        assert_eq!(
            AuthError::TokenRequestRejected {
                status: 404,
                code: None
            }
            .to_string(),
            "token request failed: HTTP 404 (no OAuth error code)"
        );
    }

    /// RFC 6749 §2.3.1 form-encodes each credential before the pair is
    /// base64-encoded; the id is carried by the header, not the body.
    #[test]
    fn basic_auth_form_encodes_each_credential() {
        use base64::Engine;
        let encode = |value: &str| base64::engine::general_purpose::STANDARD.encode(value);
        assert_eq!(
            basic_auth("user:one", "pass/word"),
            format!("Basic {}", encode("user%3Aone:pass%2Fword"))
        );
        assert_eq!(
            basic_auth("a b~c", "s e'c"),
            format!("Basic {}", encode("a+b%7Ec:s+e%27c"))
        );
    }
}
