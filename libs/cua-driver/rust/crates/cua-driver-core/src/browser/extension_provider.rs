// SPDX-License-Identifier: MIT

//! Lean Rust client for one connected Chrome extension host endpoint.

use super::{
    cdp_ws::{CdpConnection, ExtensionCdpCommand, ExtensionCdpInbound},
    local_ipc::{self, ExtensionEndpointIdentity, IpcError, ValidatedExtensionEndpoint},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::sync::{broadcast, mpsc, oneshot};

const RPC_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionTabInfo {
    pub id: u64,
    #[serde(default)]
    pub window_id: Option<u64>,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub group_title: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionDownloadInfo {
    pub id: u64,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub final_url: Option<String>,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub mime: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub total_bytes: Option<i64>,
    #[serde(default)]
    pub bytes_received: Option<i64>,
    #[serde(default)]
    pub start_time: Option<String>,
    #[serde(default)]
    pub end_time: Option<String>,
}

#[derive(Clone, Debug)]
pub enum ExtensionProviderEvent {
    DownloadChanged(Value),
    TabRemoved { tab_id: u64 },
    DebuggerDetached { tab_id: u64, reason: String },
    Disconnected { reason: String },
}

#[derive(Debug, thiserror::Error)]
pub enum ExtensionProviderError {
    #[error("extension IPC failed: {0}")]
    Ipc(#[from] IpcError),
    #[error("extension connection closed")]
    Closed,
    #[error("Chrome extension error: {0}")]
    Chrome(String),
    #[error("extension protocol error: {0}")]
    Protocol(String),
    #[error("extension request timed out")]
    Timeout,
}

pub struct ExtensionBrowserProvider {
    identity: ExtensionEndpointIdentity,
    out_tx: mpsc::Sender<Value>,
    next_id: AtomicU64,
    closed: AtomicBool,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>,
    cdp_routes: Arc<Mutex<HashMap<u64, (u64, mpsc::Sender<ExtensionCdpInbound>)>>>,
    events: broadcast::Sender<ExtensionProviderEvent>,
    read_abort: tokio::task::AbortHandle,
    write_abort: tokio::task::AbortHandle,
}

impl Drop for ExtensionBrowserProvider {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
        self.read_abort.abort();
        self.write_abort.abort();
    }
}

impl ExtensionBrowserProvider {
    pub async fn connect(
        endpoint: ValidatedExtensionEndpoint,
    ) -> Result<Arc<Self>, ExtensionProviderError> {
        let identity = endpoint.identity().clone();
        let stream = endpoint.connect().await?;
        let (mut reader, mut writer) = tokio::io::split(stream);

        let (out_tx, mut out_rx) = mpsc::channel::<Value>(256);
        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let cdp_routes: Arc<Mutex<HashMap<u64, (u64, mpsc::Sender<ExtensionCdpInbound>)>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let (events, _) = broadcast::channel(256);

        let provider = Arc::new_cyclic(|weak: &std::sync::Weak<Self>| {
            let write_handle = tokio::spawn(async move {
                while let Some(msg) = out_rx.recv().await {
                    if local_ipc::write_json(&mut writer, &msg).await.is_err() {
                        break;
                    }
                }
            });
            let write_abort = write_handle.abort_handle();
            let write_abort_for_read = write_abort.clone();
            let pending_for_read = pending.clone();
            let cdp_routes_for_read = cdp_routes.clone();
            let events_for_read = events.clone();
            let weak = weak.clone();
            let read_handle = tokio::spawn(async move {
                let pending = pending_for_read;
                let cdp_routes = cdp_routes_for_read;
                let events = events_for_read;
                let write_handle = write_abort_for_read;
                let reason = loop {
                    match local_ipc::read_json(&mut reader).await {
                        Ok(Some(msg)) => match msg.get("type").and_then(Value::as_str) {
                            Some("res") => {
                                if let Some(id) = msg.get("id").and_then(Value::as_u64) {
                                    if let Some(tx) = pending.lock().unwrap().remove(&id) {
                                        let outcome = if let Some(err) =
                                            msg.get("error").and_then(Value::as_str)
                                        {
                                            Err(err.to_owned())
                                        } else {
                                            Ok(msg.get("result").cloned().unwrap_or(Value::Null))
                                        };
                                        let _ = tx.send(outcome);
                                    }
                                }
                            }
                            Some("event") => {
                                let name =
                                    msg.get("event").and_then(Value::as_str).unwrap_or_default();
                                let payload = msg.get("payload").cloned().unwrap_or(Value::Null);
                                match name {
                                    "debugger.event" => {
                                        if let (Some(tab_id), Some(method)) = (
                                            payload.get("tabId").and_then(Value::as_u64),
                                            payload.get("method").and_then(Value::as_str),
                                        ) {
                                            let route = cdp_routes
                                                .lock()
                                                .unwrap()
                                                .get(&tab_id)
                                                .map(|(_, tx)| tx.clone());
                                            if let Some(tx) = route {
                                                let params = payload
                                                    .get("params")
                                                    .cloned()
                                                    .unwrap_or_else(|| json!({}));
                                                let mut chrome_msg = json!({
                                                    "method": method,
                                                    "params": params,
                                                });
                                                if let Some(sid) =
                                                    payload.get("sessionId").and_then(Value::as_str)
                                                {
                                                    chrome_msg["sessionId"] = json!(sid);
                                                }
                                                let _ = tx.try_send(
                                                    ExtensionCdpInbound::ChromeMessage(chrome_msg),
                                                );
                                            }
                                        }
                                    }
                                    "debugger.detached" => {
                                        if let Some(tab_id) =
                                            payload.get("tabId").and_then(Value::as_u64)
                                        {
                                            let reason = payload
                                                .get("reason")
                                                .and_then(Value::as_str)
                                                .unwrap_or("detached")
                                                .to_owned();
                                            if let Some((_, tx)) =
                                                cdp_routes.lock().unwrap().remove(&tab_id)
                                            {
                                                let _ = tx.try_send(
                                                    ExtensionCdpInbound::TransportFailure(format!(
                                                        "debugger detached: {reason}"
                                                    )),
                                                );
                                            }
                                            let _ = events.send(
                                                ExtensionProviderEvent::DebuggerDetached {
                                                    tab_id,
                                                    reason,
                                                },
                                            );
                                        }
                                    }
                                    "tabs.removed" => {
                                        if let Some(tab_id) =
                                            payload.get("tabId").and_then(Value::as_u64)
                                        {
                                            if let Some((_, tx)) =
                                                cdp_routes.lock().unwrap().remove(&tab_id)
                                            {
                                                let _ = tx.try_send(
                                                    ExtensionCdpInbound::TransportFailure(
                                                        "tab closed".into(),
                                                    ),
                                                );
                                            }
                                            let _ =
                                                events.send(ExtensionProviderEvent::TabRemoved {
                                                    tab_id,
                                                });
                                        }
                                    }
                                    "downloads.changed" => {
                                        let _ = events
                                            .send(ExtensionProviderEvent::DownloadChanged(payload));
                                    }
                                    _ => {}
                                }
                            }
                            _ => {}
                        },
                        Ok(None) => break "extension disconnected".to_owned(),
                        Err(e) => break format!("extension IPC error: {e}"),
                    }
                };

                write_handle.abort();
                if let Some(p) = weak.upgrade() {
                    p.closed.store(true, Ordering::SeqCst);
                }
                for (_, tx) in pending.lock().unwrap().drain() {
                    let _ = tx.send(Err(reason.clone()));
                }
                for (_, (_, tx)) in cdp_routes.lock().unwrap().drain() {
                    let _ = tx.try_send(ExtensionCdpInbound::TransportFailure(reason.clone()));
                }
                let _ = events.send(ExtensionProviderEvent::Disconnected { reason });
            });
            let read_abort = read_handle.abort_handle();

            Self {
                identity,
                out_tx,
                next_id: AtomicU64::new(1),
                closed: AtomicBool::new(false),
                pending,
                cdp_routes,
                events,
                read_abort,
                write_abort,
            }
        });

        if let Err(err) = provider
            .call_with_timeout("ping", json!({}), Duration::from_secs(2))
            .await
        {
            provider.closed.store(true, Ordering::SeqCst);
            return Err(ExtensionProviderError::Protocol(format!(
                "extension handshake failed ({err}); reload the Maka browser extension"
            )));
        }

        Ok(provider)
    }

    pub fn identity(&self) -> &ExtensionEndpointIdentity {
        &self.identity
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<ExtensionProviderEvent> {
        self.events.subscribe()
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, ExtensionProviderError> {
        self.call_with_timeout(method, params, RPC_TIMEOUT).await
    }

    async fn call_with_timeout(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, ExtensionProviderError> {
        if self.is_closed() {
            return Err(ExtensionProviderError::Closed);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let req = json!({
            "type": "req",
            "id": id,
            "method": method,
            "params": params,
        });
        if self.out_tx.send(req).await.is_err() {
            self.pending.lock().unwrap().remove(&id);
            self.closed.store(true, Ordering::SeqCst);
            return Err(ExtensionProviderError::Closed);
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(val))) => Ok(val),
            Ok(Ok(Err(err))) => Err(ExtensionProviderError::Chrome(err)),
            Ok(Err(_)) => Err(ExtensionProviderError::Closed),
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                Err(ExtensionProviderError::Timeout)
            }
        }
    }

    pub async fn list_tabs(&self) -> Result<Vec<ExtensionTabInfo>, ExtensionProviderError> {
        let val = self.call("tabs.list", json!({})).await?;
        serde_json::from_value(val.get("tabs").cloned().unwrap_or_else(|| json!([])))
            .map_err(|e| ExtensionProviderError::Protocol(format!("decode tabs: {e}")))
    }

    pub async fn create_tab(
        &self,
        url: Option<&str>,
        group_title: Option<&str>,
    ) -> Result<ExtensionTabInfo, ExtensionProviderError> {
        let mut params = json!({ "url": url.unwrap_or("about:blank"), "active": false });
        if let Some(title) = group_title.map(str::trim).filter(|s| !s.is_empty()) {
            params["groupTitle"] = json!(title);
        }
        let val = self.call("tabs.create", params).await?;
        serde_json::from_value(val.get("tab").cloned().unwrap_or(Value::Null))
            .map_err(|e| ExtensionProviderError::Protocol(format!("decode created tab: {e}")))
    }

    pub async fn activate_tab(&self, tab_id: u64) -> Result<(), ExtensionProviderError> {
        self.call("tabs.activate", json!({ "tabId": tab_id }))
            .await?;
        Ok(())
    }

    pub async fn close_tab(&self, tab_id: u64) -> Result<(), ExtensionProviderError> {
        self.cdp_routes.lock().unwrap().remove(&tab_id);
        self.call("tabs.close", json!({ "tabId": tab_id })).await?;
        Ok(())
    }

    pub async fn detach_cdp(&self, tab_id: u64) -> Result<(), ExtensionProviderError> {
        self.cdp_routes.lock().unwrap().remove(&tab_id);
        let _ = self
            .call("debugger.detach", json!({ "tabId": tab_id }))
            .await;
        Ok(())
    }

    async fn detach_cdp_if_current(&self, tab_id: u64, route_id: u64) {
        let still_current = {
            let mut routes = self.cdp_routes.lock().unwrap();
            if routes.get(&tab_id).is_some_and(|(id, _)| *id == route_id) {
                routes.remove(&tab_id);
                true
            } else {
                false
            }
        };
        if still_current {
            let _ = self
                .call("debugger.detach", json!({ "tabId": tab_id }))
                .await;
        }
    }

    pub async fn list_downloads(
        &self,
    ) -> Result<Vec<ExtensionDownloadInfo>, ExtensionProviderError> {
        let val = self.call("downloads.list", json!({})).await?;
        serde_json::from_value(val.get("downloads").cloned().unwrap_or_else(|| json!([])))
            .map_err(|e| ExtensionProviderError::Protocol(format!("decode downloads: {e}")))
    }

    pub async fn attach_cdp(
        self: &Arc<Self>,
        tab_id: u64,
    ) -> Result<Arc<CdpConnection>, ExtensionProviderError> {
        let (outbound_tx, mut outbound_rx) = mpsc::channel::<ExtensionCdpCommand>(128);
        let (inbound_tx, inbound_rx) = mpsc::channel::<ExtensionCdpInbound>(256);
        let (close_tx, mut close_rx) = oneshot::channel::<()>();

        // Claim route ownership before issuing the attach RPC so an in-flight
        // stale connection cleanup cannot send debugger.detach for this tab.
        let route_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.cdp_routes
            .lock()
            .unwrap()
            .insert(tab_id, (route_id, inbound_tx.clone()));

        if let Err(err) = self
            .call("debugger.attach", json!({ "tabId": tab_id }))
            .await
        {
            let mut routes = self.cdp_routes.lock().unwrap();
            if routes.get(&tab_id).is_some_and(|(id, _)| *id == route_id) {
                routes.remove(&tab_id);
            }
            return Err(err);
        }

        let provider = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut close_rx => break,
                    maybe_cmd = outbound_rx.recv() => {
                        let Some(cmd) = maybe_cmd else { break };
                        let Some(dispatch) = cmd.into_dispatch_if_live() else { continue };
                        let inner_id = dispatch.message.get("id").and_then(Value::as_u64);
                        let method = dispatch.message.get("method").and_then(Value::as_str).map(str::to_owned);
                        let session_id = dispatch.message.get("sessionId").and_then(Value::as_str).map(str::to_owned);
                        let params = dispatch.message.get("params").cloned().unwrap_or_else(|| json!({}));
                        let (Some(inner_id), Some(method)) = (inner_id, method) else { continue };
                        let prov = Arc::clone(&provider);
                        let in_tx = inbound_tx.clone();
                        tokio::spawn(async move {
                            let mut send_params = json!({ "tabId": tab_id, "method": method, "params": params });
                            if let Some(sid) = session_id {
                                send_params["sessionId"] = json!(sid);
                            }
                            let reply = match prov
                                .call("debugger.send", send_params)
                                .await
                            {
                                Ok(val) => json!({
                                    "id": inner_id,
                                    "result": val.get("result").cloned().unwrap_or_else(|| json!({})),
                                }),
                                Err(err) => json!({
                                    "id": inner_id,
                                    "error": { "code": -32000, "message": err.to_string() },
                                }),
                            };
                            let _ = in_tx.send(ExtensionCdpInbound::ChromeMessage(reply)).await;
                        });
                    }
                }
            }
            provider.detach_cdp_if_current(tab_id, route_id).await;
        });

        Ok(Arc::new(CdpConnection::from_extension_channels(
            outbound_tx,
            inbound_rx,
            close_tx,
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::local_ipc::PublishedEndpoint;

    #[tokio::test]
    async fn provider_end_to_end_tabs_and_cdp_over_local_ipc() {
        let dir = tempfile::Builder::new()
            .prefix("mc")
            .tempdir_in("/tmp")
            .unwrap();
        let runtime_dir = std::fs::canonicalize(dir.path()).unwrap().join("r");
        let identity = ExtensionEndpointIdentity {
            adapter: crate::browser::extension_host::MAKA_HOST_NAME.to_owned(),
            extension_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
            instance_id: "0.1.0".to_owned(),
            generation: "11111111-1111-4111-8111-111111111111".to_owned(),
            capabilities: json!({ "protocol": 2 }),
            host_pid: std::process::id(),
        };
        let mut published = PublishedEndpoint::publish(&runtime_dir, identity)
            .await
            .unwrap();
        let desc_path = runtime_dir.join("11111111-1111-4111-8111-111111111111.json");
        let endpoint = ValidatedExtensionEndpoint::load(
            &desc_path,
            crate::browser::extension_host::MAKA_HOST_NAME,
        )
        .unwrap();

        let server = tokio::spawn(async move {
            let (mut stream, _peer) = published.accept().await.unwrap();
            published.handshake(&mut stream).await.unwrap();
            while let Ok(Some(req)) = local_ipc::read_json(&mut stream).await {
                let id = req["id"].as_u64().unwrap();
                let method = req["method"].as_str().unwrap();
                match method {
                    "ping" => {
                        local_ipc::write_json(
                            &mut stream,
                            &json!({ "type": "res", "id": id, "result": { "ok": true } }),
                        )
                        .await
                        .unwrap();
                    }
                    "tabs.list" => {
                        local_ipc::write_json(
                            &mut stream,
                            &json!({
                                "type": "res",
                                "id": id,
                                "result": {
                                    "tabs": [{
                                        "id": 7,
                                        "windowId": 1,
                                        "url": "https://example.com",
                                        "title": "Example",
                                        "active": true,
                                        "pinned": false,
                                        "groupTitle": "Maka"
                                    }]
                                }
                            }),
                        )
                        .await
                        .unwrap();
                    }
                    "debugger.attach" => {
                        local_ipc::write_json(
                            &mut stream,
                            &json!({ "type": "res", "id": id, "result": { "ok": true } }),
                        )
                        .await
                        .unwrap();
                    }
                    "debugger.send" => {
                        let cdp_method = req["params"]["method"].as_str().unwrap();
                        local_ipc::write_json(
                            &mut stream,
                            &json!({
                                "type": "res",
                                "id": id,
                                "result": { "result": { "echo": cdp_method } }
                            }),
                        )
                        .await
                        .unwrap();
                        // Also push a synthetic CDP event back
                        local_ipc::write_json(
                            &mut stream,
                            &json!({
                                "type": "event",
                                "event": "debugger.event",
                                "payload": {
                                    "tabId": 7,
                                    "method": "Page.loadEventFired",
                                    "params": { "timestamp": 123 }
                                }
                            }),
                        )
                        .await
                        .unwrap();
                    }
                    "debugger.detach" => {
                        local_ipc::write_json(
                            &mut stream,
                            &json!({ "type": "res", "id": id, "result": { "ok": true } }),
                        )
                        .await
                        .unwrap();
                        break;
                    }
                    _ => {}
                }
            }
        });

        let provider = ExtensionBrowserProvider::connect(endpoint).await.unwrap();
        let tabs = provider.list_tabs().await.unwrap();
        assert_eq!(tabs.len(), 1);
        assert_eq!(tabs[0].title.as_deref(), Some("Example"));
        assert_eq!(tabs[0].group_title.as_deref(), Some("Maka"));

        let cdp = provider.attach_cdp(7).await.unwrap();
        let mut cdp_events = cdp.subscribe();
        let res = cdp
            .call(None, "Runtime.evaluate", json!({ "expression": "1+1" }))
            .await
            .unwrap();
        assert_eq!(res["echo"], "Runtime.evaluate");
        let ev = tokio::time::timeout(Duration::from_secs(2), cdp_events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev.method, "Page.loadEventFired");
        drop(cdp);
        let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
    }

    #[tokio::test]
    async fn connect_rejects_stale_or_incompatible_peer() {
        let dir = tempfile::Builder::new()
            .prefix("mc")
            .tempdir_in(std::fs::canonicalize("/tmp").unwrap())
            .unwrap();
        let runtime_dir = dir.path().join("r");
        let gen_id = "22222222-2222-4222-8222-222222222222".to_owned();
        let identity = ExtensionEndpointIdentity {
            adapter: crate::browser::extension_host::MAKA_HOST_NAME.to_owned(),
            extension_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            instance_id: "inst-stale".into(),
            generation: gen_id.clone(),
            capabilities: json!({ "protocol": 2 }),
            host_pid: std::process::id(),
        };
        let mut published = PublishedEndpoint::publish(&runtime_dir, identity)
            .await
            .unwrap();
        let desc_path = runtime_dir.join(format!("{gen_id}.json"));
        let endpoint = ValidatedExtensionEndpoint::load(
            &desc_path,
            crate::browser::extension_host::MAKA_HOST_NAME,
        )
        .unwrap();

        let server = tokio::spawn(async move {
            let (mut stream, _peer) = published.accept().await.unwrap();
            published.handshake(&mut stream).await.unwrap();
            let _ = local_ipc::read_json(&mut stream).await;
            drop(stream);
        });

        let Err(err) = ExtensionBrowserProvider::connect(endpoint).await else {
            panic!("expected handshake failure on stale peer");
        };
        assert!(err.to_string().contains("handshake failed"), "{err}");
        let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
    }

    #[tokio::test]
    async fn drop_closes_ipc_socket_so_peer_sees_eof() {
        let dir = tempfile::Builder::new()
            .prefix("mc")
            .tempdir_in(std::fs::canonicalize("/tmp").unwrap())
            .unwrap();
        let runtime_dir = dir.path().join("r");
        let gen_id = "33333333-3333-4333-8333-333333333333".to_owned();
        let identity = ExtensionEndpointIdentity {
            adapter: crate::browser::extension_host::MAKA_HOST_NAME.to_owned(),
            extension_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            instance_id: "inst-drop".into(),
            generation: gen_id.clone(),
            capabilities: json!({ "protocol": 2 }),
            host_pid: std::process::id(),
        };
        let mut published = PublishedEndpoint::publish(&runtime_dir, identity)
            .await
            .unwrap();
        let desc_path = runtime_dir.join(format!("{gen_id}.json"));
        let endpoint = ValidatedExtensionEndpoint::load(
            &desc_path,
            crate::browser::extension_host::MAKA_HOST_NAME,
        )
        .unwrap();

        let server = tokio::spawn(async move {
            let (mut stream, _peer) = published.accept().await.unwrap();
            published.handshake(&mut stream).await.unwrap();
            let req = local_ipc::read_json(&mut stream).await.unwrap().unwrap();
            assert_eq!(req["method"], "ping");
            let id = req["id"].as_u64().unwrap();
            local_ipc::write_json(
                &mut stream,
                &json!({ "type": "res", "id": id, "result": { "ok": true, "protocol": 2 } }),
            )
            .await
            .unwrap();
            // After client drops provider, peer must promptly observe EOF.
            let next =
                tokio::time::timeout(Duration::from_secs(2), local_ipc::read_json(&mut stream))
                    .await
                    .expect("peer timed out waiting for EOF after provider drop")
                    .unwrap();
            assert!(
                next.is_none(),
                "expected EOF after provider drop, got {next:?}"
            );
        });

        let provider = ExtensionBrowserProvider::connect(endpoint).await.unwrap();
        drop(provider);
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .expect("server task timed out")
            .unwrap();
    }

    #[tokio::test]
    async fn rapid_reattach_does_not_detach_new_connection_and_forwards_session_id() {
        let dir = tempfile::Builder::new()
            .prefix("mc")
            .tempdir_in(std::fs::canonicalize("/tmp").unwrap())
            .unwrap();
        let runtime_dir = dir.path().join("r");
        let gen_id = "44444444-4444-4444-8444-444444444444".to_owned();
        let identity = ExtensionEndpointIdentity {
            adapter: crate::browser::extension_host::MAKA_HOST_NAME.to_owned(),
            extension_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            instance_id: "inst-reattach".into(),
            generation: gen_id.clone(),
            capabilities: json!({ "protocol": 2 }),
            host_pid: std::process::id(),
        };
        let mut published = PublishedEndpoint::publish(&runtime_dir, identity)
            .await
            .unwrap();
        let desc_path = runtime_dir.join(format!("{gen_id}.json"));
        let endpoint = ValidatedExtensionEndpoint::load(
            &desc_path,
            crate::browser::extension_host::MAKA_HOST_NAME,
        )
        .unwrap();

        let detach_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let detach_count_srv = Arc::clone(&detach_count);
        let server = tokio::spawn(async move {
            let (mut stream, _peer) = published.accept().await.unwrap();
            published.handshake(&mut stream).await.unwrap();
            while let Ok(Some(req)) = local_ipc::read_json(&mut stream).await {
                let id = req["id"].as_u64().unwrap();
                match req["method"].as_str().unwrap() {
                    "ping" => {
                        local_ipc::write_json(
                            &mut stream,
                            &json!({ "type": "res", "id": id, "result": { "ok": true, "protocol": 2 } }),
                        )
                        .await
                        .unwrap();
                    }
                    "debugger.attach" => {
                        local_ipc::write_json(
                            &mut stream,
                            &json!({ "type": "res", "id": id, "result": { "ok": true } }),
                        )
                        .await
                        .unwrap();
                    }
                    "debugger.detach" => {
                        detach_count_srv.fetch_add(1, Ordering::SeqCst);
                        local_ipc::write_json(
                            &mut stream,
                            &json!({ "type": "res", "id": id, "result": { "ok": true } }),
                        )
                        .await
                        .unwrap();
                    }
                    "debugger.send" => {
                        let sid = req["params"]["sessionId"].as_str().map(str::to_owned);
                        local_ipc::write_json(
                            &mut stream,
                            &json!({ "type": "res", "id": id, "result": { "result": { "sessionId": sid } } }),
                        )
                        .await
                        .unwrap();
                        local_ipc::write_json(
                            &mut stream,
                            &json!({
                                "type": "event",
                                "event": "debugger.event",
                                "payload": {
                                    "tabId": 7,
                                    "sessionId": "child-1",
                                    "method": "Page.frameNavigated",
                                    "params": { "ok": true }
                                }
                            }),
                        )
                        .await
                        .unwrap();
                    }
                    _ => {}
                }
            }
        });

        let provider = ExtensionBrowserProvider::connect(endpoint).await.unwrap();
        let cdp1 = provider.attach_cdp(7).await.unwrap();
        let cdp2 = provider.attach_cdp(7).await.unwrap();
        let mut ev2 = cdp2.subscribe();
        drop(cdp1);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            detach_count.load(Ordering::SeqCst),
            0,
            "stale connection must not detach active re-attach"
        );

        let res = cdp2
            .call(Some("child-1"), "Page.getFrameTree", json!({}))
            .await
            .unwrap();
        assert_eq!(res["sessionId"], "child-1");
        let ev = tokio::time::timeout(Duration::from_secs(2), ev2.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev.session_id.as_deref(), Some("child-1"));
        assert_eq!(ev.method, "Page.frameNavigated");

        drop(cdp2);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            detach_count.load(Ordering::SeqCst),
            1,
            "last connection drop must detach once"
        );
        drop(provider);
        let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
    }

    #[tokio::test]
    async fn repeated_connect_and_drop_reclaims_slots_past_32() {
        let dir = tempfile::Builder::new()
            .prefix("mc")
            .tempdir_in(std::fs::canonicalize("/tmp").unwrap())
            .unwrap();
        let runtime_dir = dir.path().join("r");
        let gen_id = "55555555-5555-4555-8555-555555555555".to_owned();
        let identity = ExtensionEndpointIdentity {
            adapter: crate::browser::extension_host::MAKA_HOST_NAME.to_owned(),
            extension_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            instance_id: "inst-reuse".into(),
            generation: gen_id.clone(),
            capabilities: json!({ "protocol": 2 }),
            host_pid: std::process::id(),
        };
        let mut published = PublishedEndpoint::publish(&runtime_dir, identity)
            .await
            .unwrap();
        let desc_path = runtime_dir.join(format!("{gen_id}.json"));
        let endpoint = ValidatedExtensionEndpoint::load(
            &desc_path,
            crate::browser::extension_host::MAKA_HOST_NAME,
        )
        .unwrap();

        let server = tokio::spawn(async move {
            for _ in 0..40 {
                let (mut stream, _peer) = published.accept().await.unwrap();
                published.handshake(&mut stream).await.unwrap();
                let req = local_ipc::read_json(&mut stream).await.unwrap().unwrap();
                let id = req["id"].as_u64().unwrap();
                local_ipc::write_json(
                    &mut stream,
                    &json!({ "type": "res", "id": id, "result": { "ok": true, "protocol": 2 } }),
                )
                .await
                .unwrap();
                let eof =
                    tokio::time::timeout(Duration::from_secs(2), local_ipc::read_json(&mut stream))
                        .await
                        .expect("expected prompt EOF on drop")
                        .unwrap();
                assert!(eof.is_none());
            }
        });

        for _ in 0..40 {
            let provider = ExtensionBrowserProvider::connect(endpoint.clone())
                .await
                .unwrap();
            drop(provider);
        }
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn drop_during_inflight_reattach_does_not_detach_new_connection() {
        let dir = tempfile::Builder::new()
            .prefix("mc")
            .tempdir_in(std::fs::canonicalize("/tmp").unwrap())
            .unwrap();
        let runtime_dir = dir.path().join("r");
        let gen_id = "66666666-6666-4666-8666-666666666666".to_owned();
        let identity = ExtensionEndpointIdentity {
            adapter: crate::browser::extension_host::MAKA_HOST_NAME.to_owned(),
            extension_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            instance_id: "inst-inflight".into(),
            generation: gen_id.clone(),
            capabilities: json!({ "protocol": 2 }),
            host_pid: std::process::id(),
        };
        let mut published = PublishedEndpoint::publish(&runtime_dir, identity)
            .await
            .unwrap();
        let desc_path = runtime_dir.join(format!("{gen_id}.json"));
        let endpoint = ValidatedExtensionEndpoint::load(
            &desc_path,
            crate::browser::extension_host::MAKA_HOST_NAME,
        )
        .unwrap();

        let (second_attach_seen_tx, second_attach_seen_rx) = oneshot::channel::<()>();
        let (release_second_attach_tx, release_second_attach_rx) = oneshot::channel::<()>();
        let detach_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let detach_count_srv = Arc::clone(&detach_count);

        let server = tokio::spawn(async move {
            let (mut stream, _peer) = published.accept().await.unwrap();
            published.handshake(&mut stream).await.unwrap();
            let mut attach_n = 0usize;
            let mut seen_tx = Some(second_attach_seen_tx);
            let mut release_rx = Some(release_second_attach_rx);
            while let Ok(Some(req)) = local_ipc::read_json(&mut stream).await {
                let id = req["id"].as_u64().unwrap();
                match req["method"].as_str().unwrap() {
                    "ping" => {
                        local_ipc::write_json(
                            &mut stream,
                            &json!({ "type": "res", "id": id, "result": { "ok": true, "protocol": 2 } }),
                        )
                        .await
                        .unwrap();
                    }
                    "debugger.attach" => {
                        attach_n += 1;
                        if attach_n == 2 {
                            if let Some(tx) = seen_tx.take() {
                                let _ = tx.send(());
                            }
                            if let Some(rx) = release_rx.take() {
                                let _ = rx.await;
                            }
                        }
                        local_ipc::write_json(
                            &mut stream,
                            &json!({ "type": "res", "id": id, "result": { "ok": true } }),
                        )
                        .await
                        .unwrap();
                    }
                    "debugger.detach" => {
                        detach_count_srv.fetch_add(1, Ordering::SeqCst);
                        local_ipc::write_json(
                            &mut stream,
                            &json!({ "type": "res", "id": id, "result": { "ok": true } }),
                        )
                        .await
                        .unwrap();
                    }
                    "debugger.send" => {
                        local_ipc::write_json(
                            &mut stream,
                            &json!({ "type": "res", "id": id, "result": { "result": { "ok": true } } }),
                        )
                        .await
                        .unwrap();
                    }
                    _ => {}
                }
            }
        });

        let provider = ExtensionBrowserProvider::connect(endpoint).await.unwrap();
        let cdp1 = provider.attach_cdp(7).await.unwrap();

        // Start second attach and wait until server holds its reply in flight.
        let p2 = Arc::clone(&provider);
        let attach2 = tokio::spawn(async move { p2.attach_cdp(7).await });
        tokio::time::timeout(Duration::from_secs(2), second_attach_seen_rx)
            .await
            .unwrap()
            .unwrap();

        // Drop cdp1 while attach2 is still in flight; stale cleanup must not detach.
        drop(cdp1);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(detach_count.load(Ordering::SeqCst), 0);

        let _ = release_second_attach_tx.send(());
        let cdp2 = tokio::time::timeout(Duration::from_secs(2), attach2)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let res = cdp2
            .call(None, "Runtime.evaluate", json!({ "expression": "1" }))
            .await
            .unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(detach_count.load(Ordering::SeqCst), 0);

        drop(cdp2);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(detach_count.load(Ordering::SeqCst), 1);
        drop(provider);
        let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
    }
}
