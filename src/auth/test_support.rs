use std::any::Any;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub(crate) const TEST_RSA_PRIVATE_KEY: &str = r#"-----BEGIN PRIVATE KEY-----
MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQCJRLsJP9477ViY
DNLZsxZImyGh8axjlvwhhNPuEfnQotshElqMYg3yVJUK01vwP3HAb43rfPNBi63M
7zj8yvjF9OVaowmrVWvh1jY2PATToN2o8fjvE8DnXAiUrwTwLnj+7TA39BQB2z1r
2BXNl2jL9Xdy25seOOu6xKtkRyRJ6GNtUuFC1JRTlnb9maHJd5XOY2k2DqgtD0zg
9Yy9Sf8cFJIK2n54K4Iry3oqm23NVB7E/PIZmpg2O12XxIlYcz6lWAm/FPKDqD2R
96W0NH34lVtq9HGJyl0huWeWKFryxuDGGl2Xg0Bn3tyOtS3b5/hEn60UVaTsJbnQ
uU0Es1fnAgMBAAECggEAFHhXQLKxZD6+8p8dmxENq9J/36O9FqA6RZCxKV8CjIjv
ZE1ViyVyOVGWD6Zjnv5ZwHNCTDxMFa8L7N7odiuZ5qy1voryqFtq5PjqCQjGmtKc
oOhDZvpgpCqBgxQIiKgS1h1ZOUw2PEKitGA7JszDTYBztCv97rIEAUxOgiaTyaDc
sWLGxsbt+x3P4+egHn86Y296FR/E+rrRdZU01W5V939/eTBsMqiahICPtIMmuo0F
NV8o+Mv6WHapgzj2nwOi+K8rgYPqZdHlIh96yiP1voLj+otnj5pyOegCYp3Bu80+
FDd/JGogYVo2ZXLGnxV1kKSLtaHZgz03aQsJyvam+QKBgQDBfnOCdRAV07YZyGMs
VkUa4Z2JkiHEy4B0x0qhdAZv4yrDLfkUxhF/locSfkq4MsbdDwzkytBkgKnkBXPz
c1ZTw3bLJHJY6pU7JAY5BcUY/wl25kithty9TQtzKgASGJ281zHndQqQEzTC0Cx8
MgFcCVMocH719SeNJbgI5nLQqQKBgQC1nIynU0c49Qfpqf/Aazq7/cWp38hsV3li
25VH0EFnze/vEodmSdCQ1QWRhmy/kLfUGYJyUoYaJk7KHgWjrZVS4dvTe4S+yre3
HctvwYzjQfTrHvHQmhX7HfFbm1VuB2cs94heEsGyg511sLmhsXpBEsB1F+zdulI4
DAMVB5zuDwKBgEkli3cq19zYfwO6LDuLlW43Ej36f0eNAs+is0Tbvr83amgEjh/b
TKwl9IP6ODbwAxt4YBBx11vXA+KOaSoEVQMvZk4fRhb0/1svICcYVk0/xI0tOxZW
YEYzxPtRSluM8Lx9wYDVTxvuFsj6t4ZvxPHNGKG1/Vjvx3blZm/+5jKZAoGAFGX2
AmE/Ma2L6vnWKQWiPjU9u1vQRiL5Flp1hPBmOEOQPHkHTjziOTJEAtlnY4jcrO0E
ktSkDVHaLad7mKvJhtqpdzJ7cXaRdfbZv76slWX2HWaHYJe9+kudrV1gFhCszQcs
gOx4ZxWTXQGxh/DIO4DgrwY1652e2H645ebKAI8CgYEAuS1uLivMnMq/qZ7tZZcH
1wNScMgC//FnLdDCym798kmcdV206cwFpNDjGVIoAzu6NLCP1ZXoIAV3tpy5xutX
4aJhudwgENuY3/dA/Ctg/z+gdrTORZArJk/wPbaDZl50z2IAAZOKIsE4j2dMjhuv
KQ5gIE4DfZfX//DZbSy2UiQ=
-----END PRIVATE KEY-----"#;

use keyring::credential::{
    Credential, CredentialApi, CredentialBuilder, CredentialBuilderApi, CredentialPersistence,
};
use keyring::{Error as KeyringError, Result as KeyringResult};

use super::SystemKeyring;

#[derive(Default)]
struct TestSecrets {
    values: Mutex<HashMap<(String, String), Vec<u8>>>,
}

struct TestCredentialBuilder {
    secrets: Arc<TestSecrets>,
}

impl CredentialBuilderApi for TestCredentialBuilder {
    fn build(
        &self,
        _target: Option<&str>,
        service: &str,
        user: &str,
    ) -> KeyringResult<Box<Credential>> {
        Ok(Box::new(TestCredential {
            secrets: Arc::clone(&self.secrets),
            key: (service.to_string(), user.to_string()),
        }))
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn persistence(&self) -> CredentialPersistence {
        CredentialPersistence::UntilDelete
    }
}

struct TestCredential {
    secrets: Arc<TestSecrets>,
    key: (String, String),
}

impl CredentialApi for TestCredential {
    fn set_secret(&self, secret: &[u8]) -> KeyringResult<()> {
        self.secrets
            .values
            .lock()
            .unwrap()
            .insert(self.key.clone(), secret.to_vec());
        Ok(())
    }

    fn get_secret(&self) -> KeyringResult<Vec<u8>> {
        self.secrets
            .values
            .lock()
            .unwrap()
            .get(&self.key)
            .cloned()
            .ok_or(KeyringError::NoEntry)
    }

    fn delete_credential(&self) -> KeyringResult<()> {
        self.secrets
            .values
            .lock()
            .unwrap()
            .remove(&self.key)
            .map(|_| ())
            .ok_or(KeyringError::NoEntry)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

pub(crate) fn test_keyring() -> SystemKeyring {
    let builder: Box<CredentialBuilder> = Box::new(TestCredentialBuilder {
        secrets: Arc::new(TestSecrets::default()),
    });
    SystemKeyring::for_tests(builder).unwrap()
}

/// A keyring whose every operation fails: the "storage unavailable" path.
pub(crate) fn closed_keyring() -> SystemKeyring {
    SystemKeyring::for_tests(Box::new(ClosedCredentialBuilder)).unwrap()
}

struct ClosedCredentialBuilder;

impl CredentialBuilderApi for ClosedCredentialBuilder {
    fn build(
        &self,
        _target: Option<&str>,
        _service: &str,
        _user: &str,
    ) -> KeyringResult<Box<Credential>> {
        Ok(Box::new(ClosedCredential))
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn persistence(&self) -> CredentialPersistence {
        CredentialPersistence::UntilDelete
    }
}

struct ClosedCredential;

impl CredentialApi for ClosedCredential {
    fn set_secret(&self, _secret: &[u8]) -> KeyringResult<()> {
        Err(KeyringError::NoStorageAccess("keyring is closed".into()))
    }

    fn get_secret(&self) -> KeyringResult<Vec<u8>> {
        Err(KeyringError::NoStorageAccess("keyring is closed".into()))
    }

    fn delete_credential(&self) -> KeyringResult<()> {
        Err(KeyringError::NoStorageAccess("keyring is closed".into()))
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// A loopback token endpoint for the non-interactive grants: records every
/// request and answers each with the same status and JSON body.
pub(crate) struct TokenServer {
    /// `http://127.0.0.1:<port>` — also the authorization-server issuer.
    pub(crate) origin: String,
    pub(crate) endpoint: String,
    requests: Arc<Mutex<Vec<RecordedTokenRequest>>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RecordedTokenRequest {
    pub(crate) authorization: Option<String>,
    /// The `application/x-www-form-urlencoded` body.
    pub(crate) form: HashMap<String, String>,
}

pub(crate) async fn spawn_token_server(status: u16, body: serde_json::Value) -> TokenServer {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let endpoint = format!("{origin}/token");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&requests);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let raw = read_until_complete(&mut socket).await;
            sink.lock().unwrap().push(parse_request(&raw));
            let body = body.to_string();
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = tokio::io::AsyncWriteExt::write_all(&mut socket, response.as_bytes()).await;
        }
    });
    TokenServer {
        origin,
        endpoint,
        requests,
    }
}

impl TokenServer {
    /// The most recent request; panics when none arrived.
    pub(crate) fn last(&self) -> RecordedTokenRequest {
        self.requests
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("no token request reached the loopback server")
    }

    pub(crate) fn requests(&self) -> Vec<RecordedTokenRequest> {
        self.requests.lock().unwrap().clone()
    }
}

/// Reads one request: headers, then exactly `Content-Length` body bytes.
async fn read_until_complete(socket: &mut tokio::net::TcpStream) -> Vec<u8> {
    let mut raw = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        if let Some(end) = raw
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .map(|position| position + 4)
        {
            let content_length = raw[..end]
                .split(|byte| *byte == b'\n')
                .find_map(|line| {
                    let colon = line.iter().position(|byte| *byte == b':')?;
                    let (name, value) = line.split_at(colon);
                    name.trim_ascii()
                        .eq_ignore_ascii_case(b"content-length")
                        .then(|| String::from_utf8_lossy(value).trim().parse::<usize>().ok())?
                })
                .unwrap_or(0);
            if raw.len() >= end + content_length {
                return raw;
            }
        }
        let read = tokio::io::AsyncReadExt::read(socket, &mut chunk)
            .await
            .unwrap_or(0);
        if read == 0 {
            return raw;
        }
        raw.extend_from_slice(&chunk[..read]);
    }
}

fn parse_request(raw: &[u8]) -> RecordedTokenRequest {
    let end = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|position| position + 4)
        .unwrap_or(raw.len());
    let headers = String::from_utf8_lossy(&raw[..end]).to_string();
    let authorization = headers.lines().skip(1).find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("authorization")
            .then(|| value.trim().to_string())
    });
    let body = String::from_utf8_lossy(&raw[end..]).to_string();
    let form = reqwest::Url::parse(&format!("http://fixture.invalid/?{body}"))
        .unwrap()
        .query_pairs()
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect();
    RecordedTokenRequest {
        authorization,
        form,
    }
}
