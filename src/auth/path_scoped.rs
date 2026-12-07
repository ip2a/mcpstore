//! Opt-in support for path-scoped authorization servers.
//!
//! rmcp enforces the strict RFC 8414 issuer check during discovery: the issuer
//! advertised by authorization-server metadata must equal the issuer derived
//! from the discovery URL (path insertion) or the authorization-server URL
//! named by protected-resource metadata. A multi-tenant, path-scoped AS —
//! metadata under `/.well-known/oauth-authorization-server/<tenant>` with
//! `issuer` at the origin root — fails that comparison and the flow aborts
//! with `AuthorizationServerMismatch`.
//!
//! `allow_path_scoped_issuer` opts the service into the relaxation MCPJam
//! ships. The coordinator builds its rmcp `AuthorizationManager` with a custom
//! `OAuthHttpClient` (public API) that intercepts the discovery responses
//! flowing through rmcp's own funnel and applies the two verdict rules:
//!
//! 1. the advertised issuer must be a same-origin path-prefix ancestor of the
//!    discovery URL (segment-aware, no query or fragment), and
//! 2. the token and registration endpoints must stay on the issuer's own
//!    origin — a same-origin tenant cannot steer the client secret or the
//!    authorization code off-origin.
//!
//! When the verdict accepts a document rmcp's comparison would reject, the
//! wrapper serves it with `issuer` set to the value rmcp expects, and records
//! the original. The coordinator then restores the *true* advertised issuer
//! through `set_metadata` before any authorization session starts, so the
//! RFC 9207 `iss` callback check still compares against the issuer the AS
//! actually sends. Every other rmcp security check — protected-resource
//! validation, PKCE, dynamic registration — runs unchanged.
//!
//! The base executor mirrors rmcp's private `ReqwestOAuthHttpClient` policy:
//! both redirect modes resolve through an address-filtering DNS resolver
//! (public always allowed; loopback/private only when the resource base URL
//! itself names that class; cloud-metadata hosts never), IP-literal URLs and
//! redirect targets are checked against the same policy, and response bodies
//! are capped.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use rmcp::transport::auth::{
    AuthorizationMetadata, OAuthHttpClient, OAuthHttpClientError, OAuthHttpClientFuture,
    OAuthHttpRedirectPolicy, OAuthHttpRequest,
};
use serde::Deserialize;
use tokio::sync::Mutex;
use url::Url;

const HTTP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const MAX_REDIRECTS: usize = 5;
/// Metadata and token documents are small; anything bigger is noise.
const MAX_BODY_BYTES: usize = 1024 * 1024;

/// Shared state between the wrapper client and the coordinator. Created per
/// manager construction; dropped with the flow.
pub(crate) struct RelaxedDiscoveryState {
    base: Url,
    base_classes: Vec<AddressClass>,
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    /// Authorization-server candidates seen in protected-resource documents
    /// flowing through this client, in discovery order.
    prm_candidates: Vec<String>,
    /// Original metadata of the last document the wrapper had to rewrite.
    correction: Option<AuthorizationMetadata>,
}

impl RelaxedDiscoveryState {
    pub(crate) fn new(base: &str) -> Option<Self> {
        let base = Url::parse(base).ok()?;
        let base_classes = base_classes(&base);
        Some(Self {
            base,
            base_classes,
            inner: Mutex::new(Inner::default()),
        })
    }

    /// Replaces a rewritten issuer with the true advertised one after rmcp
    /// accepted the document. Returns whether a correction was applied;
    /// `false` means the last resolution passed strict and nothing changes.
    pub(crate) async fn apply_correction(&self, metadata: &mut AuthorizationMetadata) -> bool {
        match self.inner.lock().await.correction.take() {
            Some(correction) => {
                *metadata = correction;
                true
            }
            None => false,
        }
    }
}

/// The rmcp-expected issuer for a discovery URL: the protected-resource
/// candidate this URL was generated from (rmcp compares against that string),
/// else the RFC 8414 derivation from the URL itself.
async fn expected_issuer_for(
    state: &RelaxedDiscoveryState,
    discovery_url: &Url,
) -> Option<String> {
    let candidates = state.inner.lock().await.prm_candidates.clone();
    for candidate in candidates {
        let Ok(candidate_url) = Url::parse(candidate.trim()) else {
            continue;
        };
        if candidate_url.path().contains("/.well-known/") {
            if candidate_url == *discovery_url {
                return expected_issuer(discovery_url);
            }
        } else if discovery_urls(&candidate_url)
            .iter()
            .any(|url| url == discovery_url)
        {
            return Some(candidate_url.as_str().to_string());
        }
    }
    expected_issuer(discovery_url)
}

/// HTTP client wrapper implementing the opt-in relaxation.
pub(crate) struct RelaxedDiscoveryClient {
    inner: Arc<dyn OAuthHttpClient>,
    state: Arc<RelaxedDiscoveryState>,
}

/// Builds the manager-ready client: an address-filtering executor wrapped in
/// the issuer interceptor. Returns the shared state so the coordinator can
/// restore the true issuer after resolution.
pub(crate) fn build(
    base_url: &str,
) -> Result<(Arc<dyn OAuthHttpClient>, Arc<RelaxedDiscoveryState>), String> {
    let state = Arc::new(
        RelaxedDiscoveryState::new(base_url)
            .ok_or_else(|| "path-scoped issuer opt-in requires a parseable service URL".to_string())?,
    );
    let executor = Arc::new(PolicyHttpClient::new(&state)?);
    Ok((wrap(executor, &state), state))
}

/// Wraps an existing executor (used by tests to keep the mock client).
pub(crate) fn wrap(
    inner: Arc<dyn OAuthHttpClient>,
    state: &Arc<RelaxedDiscoveryState>,
) -> Arc<dyn OAuthHttpClient> {
    Arc::new(RelaxedDiscoveryClient {
        inner,
        state: Arc::clone(state),
    })
}

impl OAuthHttpClient for RelaxedDiscoveryClient {
    fn execute(&self, request: OAuthHttpRequest) -> OAuthHttpClientFuture<'_> {
        Box::pin(async move {
            let url = request.request.uri().to_string();
            let is_get = request.request.method() == http::Method::GET;
            let kind = DiscoveryKind::of(&url);
            let mut response = self.inner.execute(request).await?;
            if !is_get || !response.status().is_success() {
                return Ok(response);
            }
            let Some(kind) = kind else {
                return Ok(response);
            };
            match kind {
                DiscoveryKind::ProtectedResource => {
                    if let Ok(resource) =
                        serde_json::from_slice::<ResourceServerMetadata>(response.body())
                    {
                        let mut inner = self.state.inner.lock().await;
                        for candidate in resource.servers() {
                            if !inner.prm_candidates.contains(&candidate) {
                                inner.prm_candidates.push(candidate);
                            }
                        }
                    }
                }
                DiscoveryKind::AuthorizationServer => {
                    let discovery_url = Url::parse(&url).map_err(|error| {
                        Box::new(error) as OAuthHttpClientError
                    })?;
                    let Ok(mut metadata) =
                        serde_json::from_slice::<AuthorizationMetadata>(response.body())
                    else {
                        return Ok(response);
                    };
                    let Some(issuer) = metadata.issuer.clone() else {
                        return Ok(response);
                    };
                    let Some(expected) =
                        expected_issuer_for(&self.state, &discovery_url).await
                    else {
                        return Ok(response);
                    };
                    if normalize_root_slash(&issuer) == normalize_root_slash(&expected) {
                        // Strict match: rmcp accepts as-is, nothing to correct.
                        return Ok(response);
                    }
                    if !relaxed_verdict_accepts(&metadata, &discovery_url) {
                        return Ok(response);
                    }
                    let mut inner = self.state.inner.lock().await;
                    inner.correction = Some(metadata.clone());
                    metadata.issuer = Some(expected);
                    *response.body_mut() = serde_json::to_vec(&metadata).map_err(|error| {
                        Box::new(error) as OAuthHttpClientError
                    })?;
                    if let Ok(value) =
                        http::HeaderValue::from_str(&response.body().len().to_string())
                    {
                        response
                            .headers_mut()
                            .insert(http::header::CONTENT_LENGTH, value);
                    }
                }
            }
            Ok(response)
        })
    }
}

enum DiscoveryKind {
    ProtectedResource,
    AuthorizationServer,
}

impl DiscoveryKind {
    fn of(url: &str) -> Option<Self> {
        if url.contains(".well-known/oauth-protected-resource") {
            Some(Self::ProtectedResource)
        } else if url.contains(".well-known/oauth-authorization-server")
            || url.contains(".well-known/openid-configuration")
        {
            Some(Self::AuthorizationServer)
        } else {
            None
        }
    }
}

/// The relaxed verdict (strict mismatch already established): the advertised
/// issuer must be a same-origin path-prefix ancestor of the discovery URL
/// while the credential-bearing endpoints stay on the issuer's own origin.
fn relaxed_verdict_accepts(metadata: &AuthorizationMetadata, discovery_url: &Url) -> bool {
    let Some(issuer) = metadata.issuer.as_deref() else {
        return false;
    };
    if !is_origin_prefix_issuer(issuer, discovery_url) {
        return false;
    }
    let token_ok = Url::parse(&metadata.token_endpoint)
        .is_ok_and(|endpoint| same_origin(&endpoint, issuer));
    let registration_ok = metadata
        .registration_endpoint
        .as_deref()
        .map(|endpoint| Url::parse(endpoint).is_ok_and(|url| same_origin(&url, issuer)))
        .unwrap_or(true);
    token_ok && registration_ok
}

/// `https://host` is a path-prefix ancestor of
/// `https://host/.well-known/oauth-authorization-server/tenant`; equality is
/// not a prefix (that is the strict case), and any query or fragment
/// disqualifies both sides.
fn is_origin_prefix_issuer(issuer: &str, discovery_url: &Url) -> bool {
    let Ok(issuer_url) = Url::parse(issuer) else {
        return false;
    };
    if !same_origin(&issuer_url, discovery_url.as_str()) {
        return false;
    }
    if issuer_url.query().is_some()
        || issuer_url.fragment().is_some()
        || discovery_url.query().is_some()
        || discovery_url.fragment().is_some()
    {
        return false;
    }
    let issuer_path = issuer_url.path().trim_end_matches('/');
    let discovery_path = discovery_url.path().trim_end_matches('/');
    if issuer_path == discovery_path {
        return false;
    }
    if issuer_path.is_empty() {
        return !discovery_path.is_empty();
    }
    discovery_path.starts_with(&format!("{issuer_path}/"))
}

fn same_origin(url: &Url, other: &str) -> bool {
    Url::parse(other).is_ok_and(|other| {
        url.scheme() == other.scheme()
            && url
                .host_str()
                .zip(other.host_str())
                .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
            && url.port_or_known_default() == other.port_or_known_default()
    })
}

fn normalize_root_slash(issuer: &str) -> String {
    Url::parse(issuer)
        .ok()
        .filter(|url| url.path() == "/" || url.path().is_empty())
        .and_then(|_| issuer.strip_suffix('/'))
        .unwrap_or(issuer)
        .to_string()
}

/// The RFC 8414 derivation rmcp enforces, on the discovery URL actually used.
fn expected_issuer(discovery_url: &Url) -> Option<String> {
    let path = discovery_url.path();
    let oauth_prefix = "/.well-known/oauth-authorization-server";
    let oidc_prefix = "/.well-known/openid-configuration";
    let issuer_path = if path == oauth_prefix || path == oidc_prefix {
        ""
    } else if let Some(suffix) = path.strip_prefix(&format!("{oauth_prefix}/")) {
        suffix
    } else if let Some(suffix) = path.strip_prefix(&format!("{oidc_prefix}/")) {
        suffix
    } else if let Some(prefix) = path.strip_suffix(oidc_prefix) {
        prefix.trim_start_matches('/')
    } else {
        return None;
    };
    let mut issuer = discovery_url.clone();
    issuer.set_query(None);
    issuer.set_fragment(None);
    if issuer_path.is_empty() {
        issuer.set_path("");
    } else {
        issuer.set_path(&format!("/{issuer_path}"));
    }
    Some(issuer.to_string())
}

/// RFC 8414 path-insertion candidates plus the OpenID Connect forms, matching
/// rmcp's `generate_discovery_urls` order.
fn discovery_urls(server: &Url) -> Vec<Url> {
    let trimmed = server.path().trim_start_matches('/').trim_end_matches('/');
    let mut urls = Vec::new();
    let mut push = |path: String| {
        let mut url = server.clone();
        url.set_query(None);
        url.set_fragment(None);
        url.set_path(&path);
        urls.push(url);
    };
    if trimmed.is_empty() {
        push("/.well-known/oauth-authorization-server".to_string());
        push("/.well-known/openid-configuration".to_string());
    } else {
        push(format!("/.well-known/oauth-authorization-server/{trimmed}"));
        push(format!("/.well-known/openid-configuration/{trimmed}"));
        push(format!("/{trimmed}/.well-known/openid-configuration"));
        push("/.well-known/oauth-authorization-server".to_string());
    }
    urls
}

#[derive(Debug, Deserialize)]
struct ResourceServerMetadata {
    authorization_server: Option<String>,
    authorization_servers: Option<Vec<String>>,
}

impl ResourceServerMetadata {
    fn servers(&self) -> Vec<String> {
        let mut servers: Vec<String> = Vec::new();
        let mut push = |candidate: String| {
            let candidate = candidate.trim();
            if !candidate.is_empty() && !servers.iter().any(|kept| kept == candidate) {
                servers.push(candidate.to_string());
            }
        };
        if let Some(single) = &self.authorization_server {
            push(single.clone());
        }
        for candidate in self.authorization_servers.iter().flatten() {
            push(candidate.clone());
        }
        servers
    }
}

// ---------------------------------------------------------------------------
// Address-filtering executor (mirrors rmcp's private ReqwestOAuthHttpClient).
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AddressClass {
    Public,
    Loopback,
    Private,
    Blocked,
}

impl AddressClass {
    fn of(addr: IpAddr) -> Self {
        let addr = match addr {
            IpAddr::V6(v6) => embedded_ipv4(v6).map(IpAddr::V4).unwrap_or(IpAddr::V6(v6)),
            v4 => v4,
        };
        match addr {
            IpAddr::V4(v4) => {
                let octets = v4.octets();
                if !is_disallowed_ipv4(v4) {
                    Self::Public
                } else if v4.is_loopback() {
                    Self::Loopback
                } else if v4.is_private()
                    || (octets[0] == 100 && (64..=127).contains(&octets[1]))
                {
                    Self::Private
                } else {
                    Self::Blocked
                }
            }
            IpAddr::V6(v6) => {
                if !is_disallowed_ipv6(v6) {
                    Self::Public
                } else if v6.is_loopback() {
                    Self::Loopback
                } else if (v6.segments()[0] & 0xfe00) == 0xfc00 {
                    Self::Private
                } else {
                    Self::Blocked
                }
            }
        }
    }
}

fn is_disallowed_ipv4(addr: std::net::Ipv4Addr) -> bool {
    let octets = addr.octets();
    addr.is_private()
        || addr.is_loopback()
        || addr.is_link_local()
        || addr.is_broadcast()
        || addr.is_unspecified()
        || addr.is_multicast()
        || octets[0] == 0
        || (octets[0] == 100 && (64..=127).contains(&octets[1]))
        || (octets[0] == 198 && matches!(octets[1], 18 | 19))
}

fn is_disallowed_ipv6(addr: std::net::Ipv6Addr) -> bool {
    if let Some(embedded) = embedded_ipv4(addr) {
        return is_disallowed_ipv4(embedded);
    }
    let segments = addr.segments();
    addr.is_loopback()
        || addr.is_unspecified()
        || addr.is_multicast()
        || (segments[0] & 0xffc0) == 0xfe80
        || (segments[0] & 0xfe00) == 0xfc00
        || segments[..2] == [0x2001, 0]
        || segments[..3] == [0x64, 0xff9b, 1]
}

/// IPv4 embedded by IPv4-mapped, NAT64 and 6to4 addresses; Teredo and local-use
/// NAT64 return `None` and stay blocked.
fn embedded_ipv4(addr: std::net::Ipv6Addr) -> Option<std::net::Ipv4Addr> {
    let [a, b, c, d, e, f, g, h] = addr.segments();
    let low = std::net::Ipv4Addr::from((u32::from(g) << 16) | u32::from(h));
    match [a, b, c, d, e, f] {
        [0, 0, 0, 0, 0, 0xffff] | [0x64, 0xff9b, 0, 0, 0, 0] => Some(low),
        [0, 0, 0, 0, 0, 0] if !addr.is_loopback() && !addr.is_unspecified() => Some(low),
        [0x2002, ..] => Some(std::net::Ipv4Addr::from((u32::from(b) << 16) | u32::from(c))),
        _ => None,
    }
}

fn allows_class(class: AddressClass, base_classes: &[AddressClass]) -> bool {
    match class {
        AddressClass::Public => true,
        AddressClass::Loopback | AddressClass::Private => base_classes.contains(&class),
        AddressClass::Blocked => false,
    }
}

fn is_loopback_host(domain: &str) -> bool {
    let domain = domain.trim_end_matches('.').to_ascii_lowercase();
    domain == "localhost" || domain.ends_with(".localhost")
}

fn disallowed_hostname(host: &str) -> bool {
    matches!(host, "metadata" | "metadata.google.internal" | "metadata.azure.internal")
        || is_loopback_host(host)
}

fn base_classes(base: &Url) -> Vec<AddressClass> {
    match base.host() {
        Some(url::Host::Ipv4(v4)) => vec![AddressClass::of(IpAddr::V4(v4))],
        Some(url::Host::Ipv6(v6)) => vec![AddressClass::of(IpAddr::V6(v6))],
        Some(url::Host::Domain(domain)) if is_loopback_host(domain) => {
            vec![AddressClass::Loopback]
        }
        _ => Vec::new(),
    }
}

fn literal_ip(url: &Url) -> Option<IpAddr> {
    match url.host()? {
        url::Host::Ipv4(v4) => Some(IpAddr::V4(v4)),
        url::Host::Ipv6(v6) => Some(IpAddr::V6(v6)),
        url::Host::Domain(_) => None,
    }
}

/// Resolves through the OS and keeps only addresses whose class the resource
/// base URL itself names. A disallowed hostname never resolves to anything.
#[derive(Clone)]
struct AddressFilteringResolver {
    base_ip: Option<IpAddr>,
    base_classes: Arc<[AddressClass]>,
}

impl Resolve for AddressFilteringResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let base_classes = Arc::clone(&self.base_classes);
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs = tokio::task::spawn_blocking(move || {
                use std::net::ToSocketAddrs;
                (host.as_str(), 0).to_socket_addrs()
            })
            .await??;
            let filtered: Vec<SocketAddr> = addrs
                .filter(|addr| allows_class(AddressClass::of(addr.ip()), &base_classes))
                .collect();
            if filtered.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "address not allowed for this resource",
                )) as OAuthHttpClientError);
            }
            Ok(Box::new(filtered.into_iter()) as Addrs)
        })
    }
}

/// The real executor: reqwest under the address policy, honoring rmcp's
/// per-request redirect mode and timeout, capping response bodies.
struct PolicyHttpClient {
    follow_redirects: reqwest::Client,
    stop_redirects: reqwest::Client,
    base_ip: Option<IpAddr>,
    base_classes: Arc<[AddressClass]>,
}

impl PolicyHttpClient {
    fn new(state: &RelaxedDiscoveryState) -> Result<Self, String> {
        let resolver = AddressFilteringResolver {
            base_ip: literal_ip(&state.base),
            base_classes: state.base_classes.clone().into(),
        };
        let base_ip = literal_ip(&state.base);
        let base_classes: Arc<[AddressClass]> = state.base_classes.clone().into();
        let build = |redirect: reqwest::redirect::Policy| {
            reqwest::Client::builder()
                .timeout(HTTP_TIMEOUT)
                .redirect(redirect)
                .dns_resolver(resolver.clone())
                .build()
                .map_err(|error| format!("oauth http client initialization failed: {error}"))
        };
        let policy_ip = base_ip;
        let policy_classes = Arc::clone(&base_classes);
        let follow = reqwest::redirect::Policy::custom(move |attempt| {
            let allowed = match literal_ip(attempt.url()) {
                Some(ip) => {
                    policy_ip == Some(ip) || allows_class(AddressClass::of(ip), &policy_classes)
                }
                None => true,
            };
            if !allowed {
                attempt.error("address not allowed for this resource")
            } else if attempt.previous().len() > MAX_REDIRECTS {
                attempt.error("too many redirects")
            } else {
                attempt.follow()
            }
        });
        Ok(Self {
            follow_redirects: build(follow)?,
            stop_redirects: build(reqwest::redirect::Policy::none())?,
            base_ip,
            base_classes,
        })
    }
}

impl OAuthHttpClient for PolicyHttpClient {
    fn execute(&self, request: OAuthHttpRequest) -> OAuthHttpClientFuture<'_> {
        Box::pin(async move {
            let redirect_policy = request.redirect_policy;
            let timeout = request.timeout;
            let request = request.request;
            let client = match redirect_policy {
                OAuthHttpRedirectPolicy::Follow => &self.follow_redirects,
                OAuthHttpRedirectPolicy::Stop => &self.stop_redirects,
                _ => &self.follow_redirects,
            };
            if let Ok(url) = Url::parse(request.uri().to_string().as_str()) {
                if let Some(ip) = literal_ip(&url) {
                    if self.base_ip != Some(ip)
                        && !allows_class(AddressClass::of(ip), &self.base_classes)
                    {
                        return Err(Box::new(std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            "address not allowed for this resource",
                        ))
                            as OAuthHttpClientError);
                    }
                }
                if let Some(domain) = url.domain() {
                    if disallowed_hostname(domain)
                        && !(self.base_classes.contains(&AddressClass::Loopback)
                            && is_loopback_host(domain))
                    {
                        return Err(Box::new(std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            "address not allowed for this resource",
                        ))
                            as OAuthHttpClientError);
                    }
                }
            }
            let mut request = reqwest::Request::try_from(request).map_err(|error| {
                Box::new(error) as OAuthHttpClientError
            })?;
            if let Some(timeout) = timeout {
                *request.timeout_mut() = Some(timeout);
            }
            let response = client
                .execute(request)
                .await
                .map_err(|error| Box::new(error) as OAuthHttpClientError)?;
            let status = response.status();
            let headers = response.headers().clone();
            let body = response
                .bytes()
                .await
                .map_err(|error| Box::new(error) as OAuthHttpClientError)?;
            if body.len() > MAX_BODY_BYTES {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "oauth http response body too large",
                )) as OAuthHttpClientError);
            }
            let mut converted = http::Response::new(body.to_vec());
            *converted.status_mut() = status;
            *converted.headers_mut() = headers;
            Ok(converted)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_prefix_issuer_accepts_root_over_path_insertion() {
        let discovery =
            Url::parse("https://auth.example.com/.well-known/oauth-authorization-server/tenant1")
                .unwrap();
        assert!(is_origin_prefix_issuer("https://auth.example.com", &discovery));
        assert!(is_origin_prefix_issuer("https://auth.example.com/", &discovery));
        assert!(is_origin_prefix_issuer(
            "https://auth.example.com/tenant1",
            &Url::parse("https://auth.example.com/tenant1/.well-known/openid-configuration")
                .unwrap()
        ));
        // Different origin, deeper-than-discovery path, query, fragment: all reject.
        assert!(!is_origin_prefix_issuer("https://evil.example.com", &discovery));
        assert!(!is_origin_prefix_issuer(
            "https://auth.example.com/tenant1/sub",
            &discovery
        ));
        assert!(!is_origin_prefix_issuer(
            "https://auth.example.com?x=1",
            &discovery
        ));
        assert!(!is_origin_prefix_issuer(
            "https://auth.example.com#frag",
            &discovery
        ));
    }

    #[test]
    fn verdict_requires_same_origin_endpoints() {
        let discovery =
            Url::parse("https://auth.example.com/.well-known/oauth-authorization-server/tenant1")
                .unwrap();
        let metadata = |token: &str, registration: Option<&str>| {
            serde_json::from_value(serde_json::json!({
                "authorization_endpoint": "https://auth.example.com/authorize",
                "token_endpoint": token,
                "registration_endpoint": registration,
                "issuer": "https://auth.example.com",
            }))
            .unwrap()
        };
        assert!(relaxed_verdict_accepts(
            &metadata("https://auth.example.com/token", None),
            &discovery
        ));
        assert!(!relaxed_verdict_accepts(
            &metadata("https://evil.example.com/token", None),
            &discovery
        ));
        assert!(!relaxed_verdict_accepts(
            &metadata(
                "https://auth.example.com/token",
                Some("https://evil.example.com/register")
            ),
            &discovery
        ));
    }

    #[test]
    fn discovery_path_parity() {
        let server = Url::parse("https://auth.example.com/tenant1").unwrap();
        assert_eq!(
            discovery_urls(&server)
                .iter()
                .map(url::Url::as_str)
                .collect::<Vec<_>>(),
            vec![
                "https://auth.example.com/.well-known/oauth-authorization-server/tenant1",
                "https://auth.example.com/.well-known/openid-configuration/tenant1",
                "https://auth.example.com/tenant1/.well-known/openid-configuration",
                "https://auth.example.com/.well-known/oauth-authorization-server",
            ]
        );
    }

    #[test]
    fn expected_issuer_derivation_covers_all_forms() {
        assert_eq!(
            expected_issuer(
                &Url::parse("https://ex.com/.well-known/oauth-authorization-server/tenant1")
                    .unwrap()
            )
            .as_deref(),
            Some("https://ex.com/tenant1")
        );
        assert_eq!(
            expected_issuer(&Url::parse("https://ex.com/.well-known/oauth-authorization-server").unwrap())
                .as_deref(),
            Some("https://ex.com/")
        );
        assert_eq!(
            expected_issuer(&Url::parse("https://ex.com/api/.well-known/openid-configuration").unwrap())
                .as_deref(),
            Some("https://ex.com/api")
        );
        assert_eq!(
            expected_issuer(&Url::parse("https://ex.com/custom/path").unwrap()),
            None
        );
    }

    #[test]
    fn address_classes_match_rmcp_policy() {
        assert_eq!(
            AddressClass::of("127.0.0.1".parse().unwrap()),
            AddressClass::Loopback
        );
        assert_eq!(
            AddressClass::of("10.0.0.1".parse().unwrap()),
            AddressClass::Private
        );
        assert_eq!(
            AddressClass::of("100.64.0.1".parse().unwrap()),
            AddressClass::Private
        );
        assert_eq!(
            AddressClass::of("169.254.169.254".parse().unwrap()),
            AddressClass::Blocked
        );
        assert_eq!(
            AddressClass::of("8.8.8.8".parse().unwrap()),
            AddressClass::Public
        );
        assert!(allows_class(AddressClass::Public, &[]));
        assert!(!allows_class(AddressClass::Loopback, &[]));
        assert!(allows_class(
            AddressClass::Loopback,
            &[AddressClass::Loopback]
        ));
        assert!(!allows_class(AddressClass::Blocked, &[AddressClass::Blocked]));
    }
}

#[cfg(test)]
mod interception_tests {
    use super::*;

    /// Serves a protected-resource document naming a path-scoped AS whose
    /// metadata advertises the origin root as issuer — the document rmcp's
    /// strict comparison rejects unless the wrapper rewrites it.
    struct PathScopedMock {
        token_endpoint: &'static str,
    }

    impl rmcp::transport::auth::OAuthHttpClient for PathScopedMock {
        fn execute(
            &self,
            request: rmcp::transport::auth::OAuthHttpRequest,
        ) -> rmcp::transport::auth::OAuthHttpClientFuture<'_> {
            let uri = request.request.uri().to_string();
            let document = if uri == "https://mcp.example/mcp" {
                http::Response::builder()
                    .status(401)
                    .header(
                        http::header::WWW_AUTHENTICATE,
                        r#"Bearer resource_metadata="https://mcp.example/.well-known/oauth-protected-resource""#,
                    )
                    .body(Vec::new())
            } else if uri == "https://mcp.example/.well-known/oauth-protected-resource" {
                http::Response::builder().status(200).body(
                    serde_json::to_vec(&serde_json::json!({
                        "resource": "https://mcp.example/mcp",
                        "authorization_servers": ["https://auth.example.com/tenant1"]
                    }))
                    .unwrap(),
                )
            } else if uri
                == "https://auth.example.com/.well-known/oauth-authorization-server/tenant1"
            {
                http::Response::builder().status(200).body(
                    serde_json::to_vec(&serde_json::json!({
                        "issuer": "https://auth.example.com",
                        "authorization_endpoint": "https://auth.example.com/authorize",
                        "token_endpoint": self.token_endpoint,
                        "response_types_supported": ["code"],
                        "code_challenge_methods_supported": ["S256"]
                    }))
                    .unwrap(),
                )
            } else {
                http::Response::builder().status(404).body(Vec::new())
            }
            .unwrap();
            Box::pin(async move { Ok(document) })
        }
    }

    #[tokio::test]
    async fn strict_discovery_fails_without_the_wrapper() {
        let manager = rmcp::transport::auth::AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example/mcp",
            Arc::new(PathScopedMock {
                token_endpoint: "https://auth.example.com/token",
            }),
        )
        .await
        .unwrap();
        let error = manager.resolve_metadata_from_challenge(None).await.unwrap_err();
        assert!(
            matches!(
                error,
                rmcp::transport::auth::AuthError::AuthorizationServerMismatch { .. }
            ),
            "{error}"
        );
    }

    #[tokio::test]
    async fn wrapper_rewrites_and_records_the_true_issuer() {
        let state = Arc::new(RelaxedDiscoveryState::new("https://mcp.example/mcp").unwrap());
        let client = wrap(
            Arc::new(PathScopedMock {
                token_endpoint: "https://auth.example.com/token",
            }),
            &state,
        );
        let manager = rmcp::transport::auth::AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example/mcp",
            client,
        )
        .await
        .unwrap();
        let mut resolution = manager.resolve_metadata_from_challenge(None).await.unwrap();
        // rmcp accepted the rewritten issuer; the correction restores the one
        // the AS actually advertises (what RFC 9207 `iss` will carry).
        assert_eq!(
            resolution.metadata.issuer.as_deref(),
            Some("https://auth.example.com/tenant1")
        );
        assert!(state.apply_correction(&mut resolution.metadata).await);
        assert_eq!(
            resolution.metadata.issuer.as_deref(),
            Some("https://auth.example.com")
        );
        // Endpoints untouched by the rewrite.
        assert_eq!(
            resolution.metadata.token_endpoint,
            "https://auth.example.com/token"
        );
        // A second strict resolution consumes nothing more.
        assert!(!state.apply_correction(&mut resolution.metadata).await);
    }

    #[tokio::test]
    async fn off_origin_token_endpoint_is_not_relaxed() {
        let state = Arc::new(RelaxedDiscoveryState::new("https://mcp.example/mcp").unwrap());
        let client = wrap(
            Arc::new(PathScopedMock {
                token_endpoint: "https://evil.example.com/token",
            }),
            &state,
        );
        let manager = rmcp::transport::auth::AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example/mcp",
            client,
        )
        .await
        .unwrap();
        let error = manager.resolve_metadata_from_challenge(None).await.unwrap_err();
        assert!(
            matches!(
                error,
                rmcp::transport::auth::AuthError::AuthorizationServerMismatch { .. }
            ),
            "{error}"
        );
    }
}
