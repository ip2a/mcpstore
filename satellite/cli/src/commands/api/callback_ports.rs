//! Share an explicitly registered redirect URI without changing its port. Each
//! waiter can accept for any flow on this socket; state selects the recipient.
use mcpstore::{CallbackPage, LocalCallbackListener, PendingOAuthCallback};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use tokio::{
    net::TcpListener,
    sync::oneshot,
    time::{timeout, Instant},
};

#[derive(Default)]
pub(super) struct CallbackPorts(tokio::sync::Mutex<HashMap<String, Weak<Endpoint>>>);

pub(super) struct Endpoint {
    uri: String,
    listener: tokio::sync::Mutex<TcpListener>,
    flows: Mutex<HashMap<String, oneshot::Sender<PendingOAuthCallback>>>,
}

impl CallbackPorts {
    pub(super) async fn reserve(&self, uri: &str) -> Result<Arc<Endpoint>, String> {
        let mut ports = self.0.lock().await;
        ports.retain(|_, endpoint| endpoint.strong_count() != 0);
        if let Some(endpoint) = ports.get(uri).and_then(Weak::upgrade) {
            return Ok(endpoint);
        }
        let listener = LocalCallbackListener::bind(uri).await.map_err(|error| {
            format!("Cannot bind the registered OAuth loopback callback: {error}. Free its port or configure a different registered redirect URI.")
        })?;
        let endpoint = Arc::new(Endpoint {
            uri: uri.to_owned(),
            listener: tokio::sync::Mutex::new(listener.into_listener()),
            flows: Mutex::new(HashMap::new()),
        });
        ports.insert(uri.to_owned(), Arc::downgrade(&endpoint));
        Ok(endpoint)
    }
}

impl Endpoint {
    pub(super) fn subscribe(
        self: Arc<Self>,
        state: &str,
        lifetime: Duration,
    ) -> Result<oneshot::Receiver<PendingOAuthCallback>, &'static str> {
        let (deliver, mut receive) = oneshot::channel();
        let key = state.to_owned();
        {
            use std::collections::hash_map::Entry;
            match self.flows.lock().unwrap().entry(key.clone()) {
                Entry::Vacant(slot) if !key.is_empty() => {
                    slot.insert(deliver);
                }
                _ => return Err("Missing or duplicate OAuth callback state"),
            }
        }
        let (output, receiver) = oneshot::channel();
        tokio::spawn(async move {
            let deadline = Instant::now() + lifetime;
            loop {
                tokio::select! {
                    result = &mut receive => {
                        if let Ok(callback) = result { let _ = output.send(callback); }
                        break;
                    }
                    _ = tokio::time::sleep_until(deadline) => break,
                    accepted = async { self.listener.lock().await.accept().await } => {
                        let Ok((socket, _)) = accepted else { break };
                        // Bound partial local requests without blocking other subscribers.
                        if let Ok(Ok(mut callback)) = tokio::time::timeout_at(deadline.min(Instant::now() + Duration::from_secs(2)), LocalCallbackListener::read_request(&self.uri, socket)).await {
                            let target = callback.state().and_then(|s| self.flows.lock().unwrap().remove(s));
                            match target {
                                Some(sender) => { let _ = sender.send(callback); }
                                None => { let _ = timeout(Duration::from_secs(1), callback.respond(CallbackPage::Failed)).await; }
                            }
                        }
                    }
                }
            }
            self.flows.lock().unwrap().remove(&key);
        });
        Ok(receiver)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;
    #[tokio::test]
    async fn simultaneous_logins_share_port_and_route_by_state() {
        let ports = CallbackPorts::default();
        let free = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = free.local_addr().unwrap();
        let uri = format!("http://{addr}/callback");
        // An unrelated process on the registered port must fail, not trigger a new registration.
        assert!(ports.reserve(&uri).await.is_err());
        drop(free);
        let first = ports.reserve(&uri).await.unwrap();
        let second = ports.reserve(&uri).await.unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        let a = first.subscribe("a", Duration::from_secs(2)).unwrap();
        let b = second.subscribe("b", Duration::from_secs(2)).unwrap();
        for state in ["unknown", "b", "a"] {
            let mut socket = tokio::net::TcpStream::connect(addr).await.unwrap();
            socket
                .write_all(
                    format!(
                        "GET /callback?code=sample&state={state} HTTP/1.1\r\nHost: {addr}\r\n\r\n"
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        }
        assert_eq!(a.await.unwrap().state(), Some("a"));
        assert_eq!(b.await.unwrap().state(), Some("b"));
        let endpoint = ports.reserve(&uri).await.unwrap();
        assert!(endpoint
            .subscribe("timeout", Duration::from_millis(10))
            .unwrap()
            .await
            .is_err());
        assert!(TcpListener::bind(addr).await.is_ok());
    }
}
