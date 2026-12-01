use std::net::IpAddr;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use url::{Host, Url};

const MAX_CALLBACK_REQUEST_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone)]
pub struct OAuthCallback {
    pub code: String,
    pub state: String,
    pub issuer: Option<String>,
}

/// A parsed browser callback: either a successful authorization redirect
/// carrying `code/state` or the provider's denial redirect (`error=...`).
#[derive(Debug, Clone)]
pub enum OAuthCallbackOutcome {
    Authorized(OAuthCallback),
    Denied {
        error: String,
        state: Option<String>,
    },
}

/// The page the browser should see once the pending flow settles.
#[derive(Debug, Clone, Copy)]
pub enum CallbackPage {
    /// Token exchange succeeded.
    Complete,
    /// The user denied the authorization request at the provider.
    Denied,
    /// The callback was received but the flow failed (exchange error or
    /// malformed callback).
    Failed,
}

/// A callback accepted from the browser, held open until the caller has
/// settled the pending flow so the response can reflect the real outcome.
#[derive(Debug)]
pub struct PendingOAuthCallback {
    pub outcome: OAuthCallbackOutcome,
    stream: TcpStream,
}

impl PendingOAuthCallback {
    /// The CSRF `state` this callback carries, if any. A shared dispatcher
    /// uses it to route the socket to the pending authorization that issued
    /// the state.
    pub fn state(&self) -> Option<&str> {
        match &self.outcome {
            OAuthCallbackOutcome::Authorized(callback) => Some(&callback.state),
            OAuthCallbackOutcome::Denied { state, .. } => state.as_deref(),
        }
    }

    pub async fn respond(&mut self, page: CallbackPage) -> Result<(), String> {
        write_browser_response(&mut self.stream, page).await?;
        // The response declares `connection: close`, and the deferred caller
        // may hold `self` long after the browser page is due — shut the write
        // half down so the browser actually sees the end of the response.
        self.stream
            .shutdown()
            .await
            .map_err(|error| error.to_string())
    }
}

pub struct LocalCallbackListener {
    listener: TcpListener,
    callback_uri: Url,
}

impl LocalCallbackListener {
    pub async fn bind(callback_uri: &str) -> Result<Self, String> {
        let callback_uri = Url::parse(callback_uri).map_err(|error| error.to_string())?;
        if callback_uri.scheme() != "http" {
            return Err("OAuth callback URI must use http on a loopback host".to_string());
        }
        if callback_uri.fragment().is_some() {
            return Err("OAuth callback URI must not contain a fragment".to_string());
        }
        let host = callback_uri
            .host()
            .ok_or_else(|| "OAuth callback URI must include a loopback host".to_string())?;
        if !is_loopback_host(&host) {
            return Err(
                "OAuth callback URI must use localhost or a loopback IP address".to_string(),
            );
        }
        let host_text = callback_uri
            .host_str()
            .ok_or_else(|| "OAuth callback URI must include a host".to_string())?;
        let port = callback_uri
            .port_or_known_default()
            .ok_or_else(|| "OAuth callback URI must include a port".to_string())?;
        if port == 0 {
            return Err("OAuth callback URI port must not be zero".to_string());
        }
        let address = match host {
            Host::Ipv6(_) => format!("[{host_text}]:{port}"),
            _ => format!("{host_text}:{port}"),
        };
        let listener = TcpListener::bind(address)
            .await
            .map_err(|error| error.to_string())?;
        Ok(Self {
            listener,
            callback_uri,
        })
    }

    /// Hand the raw listener socket to an external dispatcher, e.g. one
    /// listener sharing a fixed registered port across several services'
    /// redirect URIs.
    pub fn into_listener(self) -> TcpListener {
        self.listener
    }

    /// The callback URI this listener validates incoming requests against.
    pub fn callback_uri(&self) -> &Url {
        &self.callback_uri
    }

    /// Backward-compatible wait: accepts callbacks until a valid one arrives,
    /// answers it inline, and returns the parsed callback. A provider denial
    /// settles the wait with an error instead of a code.
    pub async fn wait(self, timeout_seconds: u64) -> Result<OAuthCallback, String> {
        let mut pending = self.wait_deferred(timeout_seconds).await?;
        let denied = matches!(pending.outcome, OAuthCallbackOutcome::Denied { .. });
        pending
            .respond(if denied {
                CallbackPage::Denied
            } else {
                CallbackPage::Complete
            })
            .await?;
        match pending.outcome {
            OAuthCallbackOutcome::Authorized(callback) => Ok(callback),
            OAuthCallbackOutcome::Denied { error, .. } => {
                Err(format!("OAuth authorization was denied: {error}"))
            }
        }
    }

    /// Deferred-response wait: returns the parsed callback with the socket
    /// still open so the caller can settle the flow (e.g. run the token
    /// exchange) before writing the browser page via
    /// [`PendingOAuthCallback::respond`].
    pub async fn wait_deferred(self, timeout_seconds: u64) -> Result<PendingOAuthCallback, String> {
        let timeout = Duration::from_secs(timeout_seconds.max(1));
        tokio::time::timeout(timeout, self.wait_for_callback())
            .await
            .map_err(|_| "OAuth callback timed out".to_string())?
    }

    async fn wait_for_callback(self) -> Result<PendingOAuthCallback, String> {
        loop {
            let (stream, _) = self
                .listener
                .accept()
                .await
                .map_err(|error| error.to_string())?;
            match Self::read_request(self.callback_uri.as_str(), stream).await {
                Ok(pending) => return Ok(pending),
                Err(_) => continue,
            }
        }
    }

    /// Parse ONE HTTP request from an already-accepted socket. Intended for a
    /// shared dispatcher: the request line and any fixed redirect-URI query
    /// parameters are validated against `callback_uri`, so a request meant for
    /// a different URI on the same port is rejected. On success the socket is
    /// handed back inside [`PendingOAuthCallback`] (still unanswered); on
    /// failure the socket receives a failure page and `Err` is returned.
    pub async fn read_request(
        callback_uri: &str,
        mut socket: TcpStream,
    ) -> Result<PendingOAuthCallback, String> {
        let callback_uri = Url::parse(callback_uri).map_err(|error| error.to_string())?;
        let request = read_http_request(&mut socket).await?;
        match parse_callback_request(&callback_uri, &request) {
            Ok(outcome) => Ok(PendingOAuthCallback {
                outcome,
                stream: socket,
            }),
            Err(error) => {
                write_browser_response(&mut socket, CallbackPage::Failed)
                    .await
                    .ok();
                Err(error)
            }
        }
    }
}

fn is_loopback_host(host: &Host<&str>) -> bool {
    match host {
        Host::Domain(domain) => domain.eq_ignore_ascii_case("localhost"),
        Host::Ipv4(address) => IpAddr::V4(*address).is_loopback(),
        Host::Ipv6(address) => IpAddr::V6(*address).is_loopback(),
    }
}

async fn read_http_request(stream: &mut TcpStream) -> Result<String, String> {
    let mut request = Vec::new();
    let mut chunk = [0_u8; 1024];
    loop {
        let count = stream
            .read(&mut chunk)
            .await
            .map_err(|error| error.to_string())?;
        if count == 0 {
            break;
        }
        request.extend_from_slice(&chunk[..count]);
        if request.len() > MAX_CALLBACK_REQUEST_BYTES {
            return Err("OAuth callback request is too large".to_string());
        }
        if request.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
    }
    String::from_utf8(request).map_err(|error| error.to_string())
}

fn parse_callback_request(
    callback_uri: &Url,
    request: &str,
) -> Result<OAuthCallbackOutcome, String> {
    let request_line = request.lines().next().ok_or("Missing HTTP request line")?;
    let mut parts = request_line.split_whitespace();
    if parts.next() != Some("GET") {
        return Err("OAuth callback must use GET".to_string());
    }
    let target = parts
        .next()
        .ok_or("OAuth callback request target is missing")?;
    let target =
        Url::parse(&format!("http://localhost{target}")).map_err(|error| error.to_string())?;
    if target.path() != callback_uri.path() {
        return Err("OAuth callback path does not match the configured redirect URI".to_string());
    }
    let target_query: Vec<_> = target.query_pairs().collect();
    if callback_uri.query_pairs().any(|expected| {
        !target_query
            .iter()
            .any(|actual| actual.0 == expected.0 && actual.1 == expected.1)
    }) {
        return Err("OAuth callback query does not match the configured redirect URI".to_string());
    }

    let state = target
        .query_pairs()
        .find(|(key, _)| key == "state")
        .map(|(_, value)| value.into_owned())
        .filter(|value| !value.is_empty());
    // A denial redirect carries `error` (RFC 6749 section 4.1.2.1) instead of
    // `code`; it settles the pending flow rather than keeping the listener
    // waiting for an authorization that will never arrive.
    if let Some(error) = target
        .query_pairs()
        .find(|(key, _)| key == "error")
        .map(|(_, value)| value.into_owned())
        .filter(|value| !value.is_empty())
    {
        return Ok(OAuthCallbackOutcome::Denied { error, state });
    }

    let code = target
        .query_pairs()
        .find(|(key, _)| key == "code")
        .map(|(_, value)| value.into_owned())
        .filter(|value| !value.is_empty())
        .ok_or("OAuth callback is missing code".to_string())?;
    let state = state.ok_or("OAuth callback is missing state".to_string())?;
    let issuer = target
        .query_pairs()
        .find(|(key, _)| key == "iss")
        .map(|(_, value)| value.into_owned())
        .filter(|value| !value.is_empty());

    Ok(OAuthCallbackOutcome::Authorized(OAuthCallback {
        code,
        state,
        issuer,
    }))
}

async fn write_browser_response(stream: &mut TcpStream, page: CallbackPage) -> Result<(), String> {
    let (status, title, body) = match page {
        CallbackPage::Complete => (
            "200 OK",
            "Authorization complete",
            "You can close this window and return to MCPStore.",
        ),
        CallbackPage::Denied => (
            "200 OK",
            "Authorization denied",
            "The authorization request was denied. Return to MCPStore and try again.",
        ),
        CallbackPage::Failed => (
            "400 Bad Request",
            "Authorization failed",
            "The OAuth callback could not be processed. Return to MCPStore and try again.",
        ),
    };
    let html = format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>{title}</title></head><body><p>{body}</p></body></html>"
    );
    let response = format!(
        "HTTP/1.1 {status}\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{html}",
        html.len()
    );
    stream
        .write_all(response.as_bytes())
        .await
        .map_err(|error| error.to_string())?;
    stream.flush().await.map_err(|error| error.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        CallbackPage, LocalCallbackListener, OAuthCallbackOutcome, parse_callback_request,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use url::Url;

    #[test]
    fn callback_parser_requires_matching_path_code_and_state() {
        let callback_uri = Url::parse("http://127.0.0.1:8787/oauth/callback").unwrap();
        let OAuthCallbackOutcome::Authorized(callback) = parse_callback_request(
            &callback_uri,
            "GET /oauth/callback?code=abc&state=xyz&iss=https%3A%2F%2Fissuer.example HTTP/1.1\r\n\r\n",
        )
        .unwrap()
        else {
            panic!("expected authorized callback");
        };
        assert_eq!(callback.code, "abc");
        assert_eq!(callback.state, "xyz");
        assert_eq!(callback.issuer.as_deref(), Some("https://issuer.example"));

        assert!(
            parse_callback_request(
                &callback_uri,
                "GET /wrong?code=abc&state=xyz HTTP/1.1\r\n\r\n",
            )
            .is_err()
        );
        assert!(
            parse_callback_request(
                &callback_uri,
                "GET /oauth/callback?code=abc HTTP/1.1\r\n\r\n",
            )
            .is_err()
        );
    }

    #[test]
    fn callback_parser_parses_provider_denial_redirect() {
        let callback_uri = Url::parse("http://127.0.0.1:8787/oauth/callback").unwrap();
        let outcome = parse_callback_request(
            &callback_uri,
            "GET /oauth/callback?state=xyz&error=access_denied HTTP/1.1\r\n\r\n",
        )
        .unwrap();
        match outcome {
            OAuthCallbackOutcome::Denied { error, state } => {
                assert_eq!(error, "access_denied");
                assert_eq!(state.as_deref(), Some("xyz"));
            }
            OAuthCallbackOutcome::Authorized(_) => panic!("expected denial"),
        }

        assert!(
            parse_callback_request(&callback_uri, "GET /oauth/callback?error= HTTP/1.1\r\n\r\n",)
                .is_err()
        );
    }

    #[tokio::test]
    async fn callback_listener_receives_browser_redirect() {
        let reservation = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = reservation.local_addr().unwrap().port();
        drop(reservation);

        let listener =
            LocalCallbackListener::bind(&format!("http://127.0.0.1:{port}/oauth/callback"))
                .await
                .unwrap();
        let callback_task = tokio::spawn(listener.wait(2));

        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream
            .write_all(
                b"GET /oauth/callback?code=abc&state=xyz HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            )
            .await
            .unwrap();

        let callback = callback_task.await.unwrap().unwrap();
        assert_eq!(callback.code, "abc");
        assert_eq!(callback.state, "xyz");
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK"));
    }

    #[tokio::test]
    async fn deferred_response_reflects_flow_settlement() {
        let reservation = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = reservation.local_addr().unwrap().port();
        drop(reservation);

        let listener =
            LocalCallbackListener::bind(&format!("http://127.0.0.1:{port}/oauth/callback"))
                .await
                .unwrap();
        let callback_task = tokio::spawn(listener.wait_deferred(2));

        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream
            .write_all(
                b"GET /oauth/callback?code=abc&state=xyz HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            )
            .await
            .unwrap();

        let mut pending = callback_task.await.unwrap().unwrap();
        assert_eq!(pending.state(), Some("xyz"));
        // Nothing is written until the caller settles the flow; a failed
        // exchange must reach the browser as a failure page.
        pending.respond(CallbackPage::Failed).await.unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 400 Bad Request"));
    }

    #[tokio::test]
    async fn read_request_rejects_request_for_different_uri() {
        let reservation = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = reservation.local_addr().unwrap().port();
        drop(reservation);

        let listener =
            LocalCallbackListener::bind(&format!("http://127.0.0.1:{port}/oauth/callback-a"))
                .await
                .unwrap();
        // Serve the same port but validate against another URI's path.
        let shared = listener.into_listener();

        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream
            .write_all(
                b"GET /oauth/callback-a?code=abc&state=xyz HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            )
            .await
            .unwrap();
        let (socket, _) = shared.accept().await.unwrap();
        let error = LocalCallbackListener::read_request(
            &format!("http://127.0.0.1:{port}/oauth/callback-b"),
            socket,
        )
        .await
        .unwrap_err();
        assert!(error.contains("path does not match"));
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 400 Bad Request"));

        // A request matching the intended URI parses and stays unanswered.
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream
            .write_all(
                b"GET /oauth/callback-a?code=abc&state=xyz HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            )
            .await
            .unwrap();
        let (socket, _) = shared.accept().await.unwrap();
        let pending = LocalCallbackListener::read_request(
            &format!("http://127.0.0.1:{port}/oauth/callback-a"),
            socket,
        )
        .await
        .unwrap();
        assert_eq!(pending.state(), Some("xyz"));
        let OAuthCallbackOutcome::Authorized(callback) = pending.outcome else {
            panic!("expected authorized callback");
        };
        assert_eq!(callback.code, "abc");
    }

    #[tokio::test]
    async fn callback_listener_rejects_non_loopback_redirects() {
        assert!(
            LocalCallbackListener::bind("https://example.com/oauth/callback")
                .await
                .is_err()
        );
        assert!(
            LocalCallbackListener::bind("http://example.com:8787/oauth/callback")
                .await
                .is_err()
        );
    }
}
