use serde::{Deserialize, Serialize};

use crate::identity::InstanceId;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AuthStatus {
    NotRequired,
    Unauthenticated,
    Authorizing,
    Authenticated,
    Refreshing,
    ScopeUpgradeRequired,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthStatusView {
    pub instance_id: InstanceId,
    pub status: AuthStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flow: Option<AuthFlow>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required_scope: Option<String>,
    /// A completed login was rejected for good: the resource server refused a
    /// freshly refreshed token, or the authorization server refused to refresh
    /// the stored grant (`invalid_grant`). Never set by a missing login or a
    /// transient refresh failure — those only return to `Unauthenticated`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub last_identity_rejected: bool,
    /// A completed tool result carried a sign-in challenge
    /// (`_meta["mcp/www_authenticate"]`) while the service has no grant a
    /// sign-in could start from: the session is open, but protected tools
    /// need a login. Without a grant the status reads `NotRequired`, so the
    /// challenge guidance hangs on this instead. In-memory only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_result_challenge: Option<ToolResultChallenge>,
    /// The system keyring holds a client secret for this exact grant (client
    /// identity, scopes, resource): `true` stored, `false` known absent,
    /// absent when the keyring could not be read. The value itself is never
    /// returned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret_stored: Option<bool>,
    /// Same for the private key: the `private_key_jwt` client key or the
    /// jwt-bearer signing key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_key_stored: Option<bool>,
    /// Ordered steps of the most recent auth operations for this instance,
    /// newest last. Diagnostic trace only — no provider-controlled error
    /// text, tokens, or secrets ever enter it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trace: Vec<AuthTraceStep>,
}

/// The sign-in challenge a completed tool result carried, as the guidance
/// shows it: which call was refused, and the scope the server asked for. The
/// challenge's other parameters are server text and stay out of the view.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolResultChallenge {
    /// The tool whose result was refused.
    pub tool: String,
    /// The `scope` parameter: a scope refusal's own, else the first named.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

/// Presence of the write-only keyring material of one grant. `None` means
/// the system keyring could not be read, so presence is unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyringCredentials {
    pub client_secret: Option<bool>,
    pub private_key: Option<bool>,
}

impl KeyringCredentials {
    /// A grant without an explicit identity slot can hold no key material,
    /// so both are known to be absent.
    pub const ABSENT: Self = Self {
        client_secret: Some(false),
        private_key: Some(false),
    };
}

/// One recorded step of an OAuth operation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthTraceStep {
    pub ts_unix_ms: i64,
    /// Which operation emitted the step (`prepare` / `authorize` /
    /// `callback` / `refresh` / `scope_upgrade`).
    pub operation: String,
    /// Lifecycle step name, e.g. `discovery`, `metadata`, `token`.
    pub step: String,
    /// `"ok"`, `"error"`, or a short fixed diagnostic code (e.g.
    /// `path_scoped_relaxed`, `missing_issuer`).
    pub outcome: String,
    /// Endpoint host or error class only — never a provider error body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthorizationStart {
    pub instance_id: InstanceId,
    pub authorization_url: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<String>,
}

impl AuthorizationStart {
    /// Identifies this browser flow without adding a field to the public record.
    pub fn expected_state(&self) -> Option<String> {
        let url = url::Url::parse(&self.authorization_url).ok()?;
        url.query_pairs()
            .find(|(key, value)| key == "state" && !value.is_empty())
            .map(|(_, value)| value.into_owned())
    }
}

impl std::fmt::Debug for AuthorizationStart {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AuthorizationStart")
            .field("instance_id", &self.instance_id)
            .field("authorization_url", &"[redacted]")
            .field("scopes", &self.scopes)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthRequired {
    pub instance_id: InstanceId,
    pub flow: AuthFlow,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<String>,
}

/// The grant a login has to complete. Failure messages name the service
/// around this ("service github: requires authentication (flow: …)") — an
/// instance id would mean nothing to a reader.
impl std::fmt::Display for AuthRequired {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "requires authentication (flow: {}", self.flow)?;
        if !self.scopes.is_empty() {
            write!(formatter, "; scopes: {}", self.scopes.join(" "))?;
        }
        formatter.write_str(")")
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AuthFlow {
    AuthorizationCode,
    ClientCredentials,
    /// RFC 7523 jwt-bearer grant: locally minted ID-JAG exchanged at the
    /// token endpoint. Non-interactive like client credentials; refresh
    /// re-mints the assertion.
    JwtBearer,
}

impl std::fmt::Display for AuthFlow {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::AuthorizationCode => "authorization_code",
            Self::ClientCredentials => "client_credentials",
            Self::JwtBearer => "jwt_bearer",
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("authentication required")]
    Required(AuthRequired),
    #[error("secure credential storage is unavailable during {operation}: {kind}")]
    SecureStorage {
        operation: &'static str,
        kind: &'static str,
    },
    #[error("stored authentication data is invalid")]
    InvalidStoredData,
    #[error("authentication configuration is invalid: {0}")]
    InvalidConfig(String),
    #[error("authorization cannot start")]
    AuthorizationStartFailed,
    #[error("authorization callback was rejected")]
    CallbackRejected,
    #[error("token refresh failed; authorization is required again")]
    RefreshFailed,
    #[error("client credentials are not available in secure storage")]
    MissingClientCredential,
    #[error("authentication operation is not supported for this flow")]
    UnsupportedFlow,
    /// The token endpoint refused a non-interactive grant with a 4xx status.
    /// `code` is the RFC 6749 §5.2 `error` member when the response carried a
    /// well-formed one; the provider's free text is never kept.
    #[error("token request failed: HTTP {status} {}", code.as_deref().unwrap_or("(no OAuth error code)"))]
    TokenRequestRejected { status: u16, code: Option<String> },
    #[error("authentication provider operation failed")]
    ProviderFailure,
}
