// SPDX-License-Identifier: MIT

//! Chrome Native Messaging host entrypoint and endpoint discovery.
//!
//! Chrome launches `maka chrome-extension://<id>/` via the registered native
//! messaging manifest. This module validates the registration, waits for the
//! extension's v2 hello, publishes a private current-user local IPC endpoint,
//! and relays RPC + events until Chrome closes the native port.

use super::{
    extension_broker::{split_native_outgoing, ChunkReassembler, RelayAction, RelayState},
    extension_catalog,
    extension_framing::{self, Direction, FrameError},
    extension_host::{
        AdapterRegistration, ExtensionInvocation, ExtensionOrigin, HostError, Platform,
        MAKA_HOST_NAME, OFFICIAL_MAKA_EXTENSION_ID,
    },
    local_ipc::{
        self, ExtensionEndpointIdentity, IpcError, PublishedEndpoint, ValidatedExtensionEndpoint,
    },
};
use serde_json::{json, Value};
use std::{collections::HashMap, io, path::PathBuf, process::ExitCode};
use tokio::sync::mpsc;
use uuid::Uuid;

const MAX_CLIENTS: usize = 32;

pub(crate) const CHATGPT_HOST_NAME: &str = "com.openai.codexextension";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExtensionAdapterMode {
    Maka,
}

impl ExtensionAdapterMode {
    pub fn from_host_name(host_name: &str) -> Option<Self> {
        (host_name == MAKA_HOST_NAME).then_some(Self::Maka)
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ProcessError {
    #[error("extension host IO failed: {0}")]
    Io(#[from] io::Error),
    #[error("extension host frame failed: {0}")]
    Frame(#[from] FrameError),
    #[error("extension host registration failed: {0}")]
    Host(#[from] HostError),
    #[error("extension host IPC failed: {0}")]
    Ipc(#[from] IpcError),
    #[error("extension host protocol failed: {0}")]
    Protocol(String),
}

#[derive(Clone, Debug)]
pub(crate) struct ExtensionProcessConfig {
    pub(crate) registration: AdapterRegistration,
    pub(crate) expected_extension: ExtensionOrigin,
    pub(crate) runtime_directory: PathBuf,
}


fn load_installed_config_for(
    executable: &std::path::Path,
    runtime_directory: PathBuf,
) -> Result<Option<ExtensionProcessConfig>, ProcessError> {
    let catalog =
        extension_catalog::load(executable).map_err(|e| ProcessError::Protocol(e.to_string()))?;
    let entry = match catalog.entry(MAKA_HOST_NAME) {
        Ok(entry) => entry,
        Err(_) => return Ok(None),
    };
    let installed = &entry.config;
    let expected_extension = ExtensionOrigin::from_id(&installed.expected_extension_id)?;
    let registration = AdapterRegistration::maka(expected_extension.clone());
    Ok(Some(ExtensionProcessConfig {
        registration,
        expected_extension,
        runtime_directory,
    }))
}

pub(crate) fn resolve_maka_invocation_config(
    first_arg: &str,
    runtime_directory: &std::path::Path,
    executable: Option<&std::path::Path>,
) -> Result<Option<ExtensionProcessConfig>, ProcessError> {
    let Some(id) = first_arg
        .strip_prefix("chrome-extension://")
        .and_then(|rest| rest.strip_suffix('/'))
    else {
        return Ok(None);
    };
    let expected_extension = match ExtensionOrigin::from_id(id) {
        Ok(origin) => origin,
        Err(_) => return Ok(None),
    };
    if id == OFFICIAL_MAKA_EXTENSION_ID {
        let registration = AdapterRegistration::maka(expected_extension.clone());
        return Ok(Some(ExtensionProcessConfig {
            registration,
            expected_extension,
            runtime_directory: runtime_directory.to_path_buf(),
        }));
    }
    let registered_dev_ids = super::extension_install::load_registered_dev_ids(runtime_directory)
        .map_err(|e| ProcessError::Protocol(e.to_string()))?;
    if registered_dev_ids.iter().any(|registered| registered == id) {
        let registration = AdapterRegistration::maka(expected_extension.clone());
        return Ok(Some(ExtensionProcessConfig {
            registration,
            expected_extension,
            runtime_directory: runtime_directory.to_path_buf(),
        }));
    }
    if let Some(exe) = executable {
        if let Some(legacy) = load_installed_config_for(exe, runtime_directory.to_path_buf())? {
            if legacy.expected_extension.id() == id {
                return Ok(Some(legacy));
            }
        }
    }
    Ok(None)
}

pub fn discover_extension_endpoints() -> Result<Vec<ValidatedExtensionEndpoint>, IpcError> {
    let directory = local_ipc::current_user_runtime_directory()?;
    let entries = match std::fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(IpcError::Io(error)),
    };
    let mut endpoints = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        if let Ok(endpoint) = ValidatedExtensionEndpoint::load(&path, MAKA_HOST_NAME) {
            endpoints.push(endpoint);
        }
    }
    Ok(endpoints)
}

/// Run explicit browser connector setup commands (`maka browser install|uninstall|extension`).
pub fn bootstrap_setup(arguments: &[std::ffi::OsString]) -> Option<ExitCode> {
    super::extension_install::bootstrap_setup(arguments)
}

/// Idempotently register or refresh the current executable path for the
/// official Chrome Web Store Maka extension across installed Chromium browsers.
pub fn sync_official_registration() -> Result<(), String> {
    super::extension_install::sync_official_current_user()
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// Entrypoint called before CLI logging/async startup. Returns `Some(ExitCode)`
/// when Chrome invoked this binary as a Native Messaging host.
fn extract_origin_argument(arguments: &[std::ffi::OsString], platform: Platform) -> Option<&str> {
    let first = arguments.first()?.to_str()?;
    if first.starts_with("chrome-extension://") {
        return Some(first);
    }
    if platform == Platform::Windows && first.starts_with("--parent-window=") {
        return arguments
            .iter()
            .skip(1)
            .filter_map(|arg| arg.to_str())
            .find(|arg| arg.starts_with("chrome-extension://"));
    }
    None
}

pub fn bootstrap_installed() -> Option<ExitCode> {
    let arguments = std::env::args_os().skip(1).collect::<Vec<_>>();
    if let Some(exit) = super::extension_install::bootstrap_setup(&arguments) {
        return Some(exit);
    }
    let platform = match std::env::consts::OS {
        "linux" => Platform::Linux,
        "macos" => Platform::Macos,
        "windows" => Platform::Windows,
        _ => return None,
    };
    let origin_arg = extract_origin_argument(&arguments, platform)?;
    let runtime_directory = match local_ipc::current_user_runtime_directory() {
        Ok(dir) => dir,
        Err(error) => {
            eprintln!("Maka extension host failed to resolve runtime directory: {error}");
            return Some(ExitCode::FAILURE);
        }
    };
    let executable = std::env::current_exe().ok();
    let config =
        match resolve_maka_invocation_config(origin_arg, &runtime_directory, executable.as_deref())
        {
            Ok(Some(config)) => config,
            Ok(None) => {
                eprintln!("Maka extension host is not registered for this extension");
                return Some(ExitCode::FAILURE);
            }
            Err(error) => {
                eprintln!("Maka extension host failed to load config: {error}");
                return Some(ExitCode::FAILURE);
            }
        };
    let invocation = match config.registration.invocation(&arguments, platform) {
        Ok(Some(inv)) => inv,
        Ok(None) => return None,
        Err(error) => {
            eprintln!("Maka extension host refused invocation: {error}");
            return Some(ExitCode::FAILURE);
        }
    };
    let result = run_extension_host(
        invocation,
        config.expected_extension,
        config.runtime_directory,
    );
    Some(match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Maka extension host ended: {error}");
            ExitCode::FAILURE
        }
    })
}

enum BrokerEvent {
    ClientRequest { client_id: u64, message: Value },
    ClientDisconnected { client_id: u64 },
}

fn run_extension_host(
    invocation: ExtensionInvocation,
    expected_extension: ExtensionOrigin,
    runtime_directory: PathBuf,
) -> Result<(), ProcessError> {
    let principal = local_ipc::current_user_principal()?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;

    let (chrome_in_tx, mut chrome_in_rx) = mpsc::channel::<Result<Value, String>>(128);
    let (chrome_out_tx, mut chrome_out_rx) = mpsc::channel::<Value>(128);

    std::thread::Builder::new()
        .name("maka-ext-stdin".into())
        .spawn(move || {
            let stdin = io::stdin();
            let mut lock = stdin.lock();
            let mut reassembler = ChunkReassembler::default();
            loop {
                match extension_framing::read_frame(&mut lock, Direction::ChromeToHost) {
                    Ok(Some(bytes)) => match serde_json::from_slice::<Value>(&bytes) {
                        Ok(frame) => match reassembler.accept(frame) {
                            Ok(Some(msg)) => {
                                if chrome_in_tx.blocking_send(Ok(msg)).is_err() {
                                    break;
                                }
                            }
                            Ok(None) => {}
                            Err(err) => {
                                let _ = chrome_in_tx.blocking_send(Err(err));
                                break;
                            }
                        },
                        Err(err) => {
                            let _ = chrome_in_tx.blocking_send(Err(err.to_string()));
                            break;
                        }
                    },
                    Ok(None) => break,
                    Err(err) => {
                        let _ = chrome_in_tx.blocking_send(Err(err.to_string()));
                        break;
                    }
                }
            }
        })?;

    std::thread::Builder::new()
        .name("maka-ext-stdout".into())
        .spawn(move || {
            let stdout = io::stdout();
            let mut lock = stdout.lock();
            while let Some(msg) = chrome_out_rx.blocking_recv() {
                let frames = match split_native_outgoing(&msg) {
                    Ok(f) => f,
                    Err(_) => break,
                };
                for frame in frames {
                    if extension_framing::write_frame(&mut lock, &frame, Direction::HostToChrome)
                        .is_err()
                    {
                        return;
                    }
                }
            }
        })?;

    runtime.block_on(async move {
        let hello = chrome_in_rx
            .recv()
            .await
            .ok_or_else(|| ProcessError::Protocol("extension closed before hello".into()))?
            .map_err(ProcessError::Protocol)?;
        if hello.get("type").and_then(Value::as_str) != Some("hello")
            || hello.get("protocol").and_then(Value::as_u64) != Some(2)
        {
            return Err(ProcessError::Protocol("expected protocol v2 hello from extension".into()));
        }
        let ext_id = hello
            .get("extensionId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let expected_origin = format!("chrome-extension://{ext_id}/");
        if ext_id != expected_extension.id() || expected_origin != invocation.declared_origin {
            return Err(ProcessError::Protocol("extension hello ID mismatch".into()));
        }
        let version = hello
            .get("version")
            .and_then(Value::as_str)
            .unwrap_or("0.1.0")
            .to_owned();

        let identity = ExtensionEndpointIdentity {
            adapter: MAKA_HOST_NAME.to_owned(),
            extension_id: expected_extension.id().to_owned(),
            instance_id: version,
            generation: Uuid::new_v4().to_string(),
            capabilities: json!({ "protocol": 2 }),
            host_pid: std::process::id(),
        };
        let mut endpoint = PublishedEndpoint::publish(&runtime_directory, identity).await?;

        let (event_tx, mut event_rx) = mpsc::channel::<BrokerEvent>(256);
        let mut clients: HashMap<u64, mpsc::Sender<Value>> = HashMap::new();
        let mut next_client_id = 1u64;
        let mut relay = RelayState::default();

        loop {
            tokio::select! {
                chrome_msg = chrome_in_rx.recv() => {
                    let Some(result) = chrome_msg else {
                        break;
                    };
                    let msg = result.map_err(ProcessError::Protocol)?;
                    match msg.get("type").and_then(Value::as_str) {
                        Some("res") => {
                            if let Some(broker_id) = msg.get("id").and_then(Value::as_u64) {
                                let ok = msg.get("error").is_none();
                                if let Some((client_id, client_req_id)) = relay.take_response(broker_id, ok) {
                                    if let Some(tx) = clients.get(&client_id) {
                                        let mut out = msg;
                                        out["id"] = json!(client_req_id);
                                        let _ = tx.try_send(out);
                                    }
                                }
                            }
                        }
                        Some("event") => {
                            if matches!(
                                msg.get("event").and_then(Value::as_str),
                                Some("debugger.detached" | "tabs.removed")
                            ) {
                                if let Some(tab_id) = msg.pointer("/payload/tabId").and_then(Value::as_u64) {
                                    relay.observe_tab_detached(tab_id);
                                }
                            }
                            for tx in clients.values() {
                                let _ = tx.try_send(msg.clone());
                            }
                        }
                        _ => {}
                    }
                }

                accepted = endpoint.accept() => {
                    let Ok((mut stream, peer)) = accepted else {
                        continue;
                    };
                    if !peer.matches(&principal) || clients.len() >= MAX_CLIENTS {
                        continue;
                    }
                    if endpoint.handshake(&mut stream).await.is_err() {
                        continue;
                    }
                    let client_id = next_client_id;
                    next_client_id += 1;
                    let (out_tx, mut out_rx) = mpsc::channel::<Value>(256);
                    clients.insert(client_id, out_tx);
                    let ev_tx = event_tx.clone();
                    tokio::spawn(async move {
                        let (mut reader, mut writer) = tokio::io::split(stream);
                        let write_task = tokio::spawn(async move {
                            while let Some(msg) = out_rx.recv().await {
                                if local_ipc::write_json(&mut writer, &msg).await.is_err() {
                                    break;
                                }
                            }
                        });
                        loop {
                            match local_ipc::read_json(&mut reader).await {
                                Ok(Some(msg)) => {
                                    if ev_tx.send(BrokerEvent::ClientRequest { client_id, message: msg }).await.is_err() {
                                        break;
                                    }
                                }
                                _ => break,
                            }
                        }
                        write_task.abort();
                        let _ = ev_tx.send(BrokerEvent::ClientDisconnected { client_id }).await;
                    });
                }

                Some(ev) = event_rx.recv() => {
                    match ev {
                        BrokerEvent::ClientRequest { client_id, message } => {
                            let req_id = message.get("id").and_then(Value::as_u64);
                            let method = message.get("method").and_then(Value::as_str);
                            let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
                            if let (Some(client_req_id), Some(method)) = (req_id, method) {
                                match relay.register_request(client_id, client_req_id, method, &params) {
                                    RelayAction::LocalOk => {
                                        if let Some(tx) = clients.get(&client_id) {
                                            let _ = tx.try_send(json!({
                                                "type": "res",
                                                "id": client_req_id,
                                                "result": { "ok": true },
                                            }));
                                        }
                                    }
                                    RelayAction::Forward(broker_id) => {
                                        let outbound = json!({
                                            "type": "req",
                                            "id": broker_id,
                                            "method": method,
                                            "params": params,
                                        });
                                        if chrome_out_tx.send(outbound).await.is_err() {
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                        BrokerEvent::ClientDisconnected { client_id } => {
                            clients.remove(&client_id);
                            for tab_id in relay.disconnect_client(client_id) {
                                let _ = chrome_out_tx.try_send(json!({
                                    "type": "req",
                                    "id": 0,
                                    "method": "debugger.detach",
                                    "params": { "tabId": tab_id },
                                }));
                            }
                        }
                    }
                }
            }
        }
        let _ = endpoint.cleanup();
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_to_chrome_frame_serializes_as_json_object_not_byte_array() {
        let msg = json!({ "type": "req", "id": 1, "method": "ping", "params": {} });
        let frames = split_native_outgoing(&msg).unwrap();
        assert_eq!(frames.len(), 1);
        let mut wire = Vec::new();
        extension_framing::write_frame(&mut wire, &frames[0], Direction::HostToChrome).unwrap();
        let mut cursor = std::io::Cursor::new(wire);
        let raw = extension_framing::read_frame(&mut cursor, Direction::HostToChrome)
            .unwrap()
            .unwrap();
        let decoded: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(decoded, msg);
    }

    #[test]
    fn extract_origin_argument_accepts_windows_parent_window_before_or_after_origin() {
        let origin = "chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/";
        let after = vec![origin.into(), "--parent-window=42".into()];
        let before = vec!["--parent-window=-42".into(), origin.into()];
        assert_eq!(
            extract_origin_argument(&after, Platform::Windows),
            Some(origin)
        );
        assert_eq!(
            extract_origin_argument(&before, Platform::Windows),
            Some(origin)
        );
        assert_eq!(extract_origin_argument(&before, Platform::Linux), None);
        assert_eq!(extract_origin_argument(&before, Platform::Macos), None);
        assert_eq!(
            extract_origin_argument(&["browser".into(), origin.into()], Platform::Windows),
            None
        );
    }
}
