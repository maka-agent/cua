// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Pooled CDP browser-endpoint client with a shared reply/event demultiplexer.
//!
//! v2 demultiplexer: a dedicated reader task owns the receive half of
//! each connection and routes frames by `id` to per-call oneshot
//! channels, while unsolicited events fan out to [`CdpConnection::subscribe`]
//! subscribers in arrival order. This replaces v1's hold-the-socket
//! serialization and is what makes `Target.*` auto-attach (OOPIF child
//! sessions) usable: events emitted before a command's reply are
//! guaranteed to be queued on a subscriber created before the call by
//! the time that call returns.
//!
//! WebSocket constructors accept only loopback `ws://` URLs. The crate-private
//! extension channel seam receives only an already authenticated, claim-scoped
//! bridge; its local failures never become remote CDP rejections.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Weak;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};

use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{value::RawValue, Value};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, Mutex, Semaphore};
use tokio_tungstenite::tungstenite::{protocol::WebSocketConfig, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

const CALL_TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Extension bridge calls remain bounded even after their outbound queue drains.
const NATIVE_MAX_PENDING_CALLS: usize = 64;

/// Upper bound for a first existing-profile dial, whose handshake the browser
/// holds until its remote-debugging prompt is answered. Longer than the
/// person-consent bound of `browser_prepare`, which cancels the dial first.
const CONSENT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(150);

/// Connection-scoped command policy. Grant-owned personal-profile sockets
/// always use the reviewed set below; callers cannot opt out or relax it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CdpMethodPolicy {
    Unrestricted,
    ExistingProfile,
}

const EXISTING_PROFILE_METHODS: &[&str] = &[
    "Accessibility.getFullAXTree",
    "Browser.getWindowBounds",
    "Browser.getWindowForTarget",
    "Browser.setDownloadBehavior",
    "DOM.describeNode",
    "DOM.focus",
    "DOM.getBoxModel",
    "DOM.getDocument",
    "DOM.getNodeForLocation",
    "DOM.resolveNode",
    "DOM.scrollIntoViewIfNeeded",
    "DOM.setFileInputFiles",
    "DOMSnapshot.captureSnapshot",
    "Emulation.clearDeviceMetricsOverride",
    "Emulation.setDeviceMetricsOverride",
    "Emulation.setFocusEmulationEnabled",
    "Input.dispatchKeyEvent",
    "Input.dispatchMouseEvent",
    "Input.insertText",
    "Page.bringToFront",
    "Page.captureScreenshot",
    "Page.enable",
    "Page.getFrameTree",
    "Page.getLayoutMetrics",
    "Page.getResourceContent",
    "Page.getResourceTree",
    "Page.handleJavaScriptDialog",
    "Page.navigate",
    "Page.screencastFrameAck",
    "Page.setInterceptFileChooserDialog",
    "Page.startScreencast",
    "Page.stopScreencast",
    "Runtime.callFunctionOn",
    "Runtime.evaluate",
    "Runtime.getProperties",
    "Target.activateTarget",
    "Target.attachToTarget",
    "Target.detachFromTarget",
    "Target.getTargetInfo",
    "Target.getTargets",
    "Target.setAutoAttach",
];

impl CdpMethodPolicy {
    fn allows(self, method: &str) -> bool {
        match self {
            Self::Unrestricted => true,
            Self::ExistingProfile => EXISTING_PROFILE_METHODS.binary_search(&method).is_ok(),
        }
    }
}

/// Validate that `url` is a plain-`ws` loopback WebSocket URL.
/// Anything else — `wss`, remote hosts, hostnames that merely *resolve*
/// to loopback — is rejected; the endpoint contract is a literal
/// loopback address handed over by the platform adapter.
pub fn validate_loopback_ws_url(url: &str) -> Result<(), String> {
    let rest = url
        .strip_prefix("ws://")
        .ok_or_else(|| format!("endpoint URL must use the ws:// scheme: {url}"))?;
    let authority = rest.split('/').next().unwrap_or("");
    let host = if let Some(bracketed) = authority.strip_prefix('[') {
        // [::1]:9222 form.
        bracketed.split(']').next().unwrap_or("")
    } else {
        authority.rsplit_once(':').map_or(authority, |(h, _)| h)
    };
    match host {
        "127.0.0.1" | "::1" | "localhost" => Ok(()),
        other => Err(format!("endpoint host {other:?} is not loopback: {url}")),
    }
}

/// An unsolicited CDP event as delivered by the browser endpoint.
#[derive(Debug, Clone)]
pub struct CdpEvent {
    pub method: String,
    /// The (parent) session the event is scoped to under flattened
    /// sessions, when present.
    pub session_id: Option<String>,
    /// Actual extension debuggee source target, independent of CDP params.
    /// WebSocket events without this source metadata leave it unset.
    pub source_target_id: Option<String>,
    pub params: Value,
    /// Original parameters for the closed target-attachment data projection.
    /// The text remains encoded until a consumer explicitly reads its fields.
    pub params_json: Option<String>,
}

/// Bounded state for one page-owned JavaScript dialog. Message text and URLs
/// are deliberately not retained.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CdpDialogState {
    pub generation: u64,
    pub kind: String,
    pub session_id: String,
    /// The session that saw the dialog open detached while it was showing.
    /// Chromium answers every other session `No dialog is showing`, so the
    /// driver cannot resolve it, yet the page stays blocked until it closes.
    pub detached: bool,
}

/// Closed metadata reads whose result may contain non-scalar JavaScript text.
///
/// This selects only the reply representation. The original method policy,
/// authorization, writer, pending ID and observation lifetime still apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CdpMetadataRead {
    /// The node identity and its opaque browser metadata.
    DescribeNode,
    /// Property handles and their opaque browser descriptions.
    GetProperties,
    /// Target identities and their lossless title metadata.
    GetTargets,
}

impl CdpMetadataRead {
    /// Return the exact protocol method for this metadata read.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DescribeNode => "DOM.describeNode",
            Self::GetProperties => "Runtime.getProperties",
            Self::GetTargets => "Target.getTargets",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReplyRepresentation {
    Value,
    MetadataJson,
}

enum ReplyPayload {
    Value(Value),
    MetadataJson(String),
    Dialog(CdpDialogState),
}

impl ReplyPayload {
    fn into_value(self) -> anyhow::Result<Value> {
        match self {
            Self::Value(value) => Ok(value),
            Self::MetadataJson(_) | Self::Dialog(_) => {
                anyhow::bail!("CDP reply representation changed")
            }
        }
    }

    fn into_metadata_json(self) -> anyhow::Result<String> {
        match self {
            Self::MetadataJson(json) => Ok(json),
            Self::Value(_) | Self::Dialog(_) => anyhow::bail!("CDP reply representation changed"),
        }
    }
}

/// What the reader routed back for one in-flight call.
enum CallOutcome {
    Result(ReplyPayload),
    Error {
        code: Option<i64>,
        message: String,
        disposition: CdpFailureDisposition,
    },
    ExtensionFailure {
        message: String,
        disposition: CdpFailureDisposition,
    },
    TransportFailure(String),
    LocalRejected {
        code: String,
        message: String,
    },
    Undecodable(String),
}

/// Trusted failure classification for the caller's existing effect ledger.
/// These values are produced inside Rust; extension/page JSON cannot choose them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CdpFailureDisposition {
    /// An actual failed reply without locally retained unknown effect custody.
    ReplyFailure,
    /// The extension provider retained this exact request's unknown effect.
    ExtensionEffectUnknown,
    /// The connector proved that it did not dispatch this request.
    NotDispatched,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CdpFailureOrigin {
    Reply,
    ExtensionTransport,
}

/// A request-matched failed reply or extension invocation terminal.
///
/// Disposition separates a locally retained unknown effect from an ordinary
/// failed reply. A extension invocation terminal is not a Chrome rejection or an
/// effect-settlement proof. Missing replies and whole-transport loss retain
/// their existing generic unknown errors. Numeric codes are never invented.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CdpReplyError {
    method: String,
    code: Option<i64>,
    message: String,
    disposition: CdpFailureDisposition,
    origin: CdpFailureOrigin,
}

impl CdpReplyError {
    pub fn disposition(&self) -> CdpFailureDisposition {
        self.disposition
    }
    pub fn method(&self) -> &str {
        &self.method
    }

    pub fn code(&self) -> Option<i64> {
        self.code
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for CdpReplyError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.origin == CdpFailureOrigin::ExtensionTransport {
            return write!(
                formatter,
                "CDP transport failed during {}: {}",
                self.method, self.message
            );
        }
        match self.code {
            Some(code) => write!(
                formatter,
                "CDP {} failed ({code}): {}",
                self.method, self.message
            ),
            None => write!(formatter, "CDP {} failed: {}", self.method, self.message),
        }
    }
}

impl std::error::Error for CdpReplyError {}

/// A definite request-matched refusal from the local extension connector.
///
/// This is not a Chrome CDP error. The adapter may use it only when it knows
/// this request was refused without dispatching its Chrome command; loss,
/// revocation races and uncertain effects remain transport/unknown outcomes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionCdpRefusal {
    method: String,
    code: String,
    message: String,
}

impl ExtensionCdpRefusal {
    pub fn disposition(&self) -> CdpFailureDisposition {
        CdpFailureDisposition::NotDispatched
    }
    pub fn method(&self) -> &str {
        &self.method
    }

    pub fn code(&self) -> &str {
        &self.code
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for ExtensionCdpRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Extension CDP {} refused ({}): {}",
            self.method, self.code, self.message
        )
    }
}

impl std::error::Error for ExtensionCdpRefusal {}

struct PendingReply {
    sender: oneshot::Sender<CallOutcome>,
    representation: ReplyRepresentation,
}

impl PendingReply {
    fn send(self, outcome: CallOutcome) -> Result<(), CallOutcome> {
        self.sender.send(outcome)
    }
}

/// Full-depth `DOM.getDocument` replies nest two JSON levels per DOM level,
/// so ordinary pages (ChatGPT renders about 70 levels deep) exceed serde_json's
/// default 128-level recursion limit. Chromium itself refuses to serialize
/// replies past its CBOR stack limit of 300 levels, so this bound accepts every
/// reply it sends while still capping parser recursion and stack use.
const MAX_FRAME_NESTING: usize = 512;

fn decode_frame(text: &str) -> Result<Value, String> {
    let nesting = json_nesting(text.as_bytes());
    if nesting > MAX_FRAME_NESTING {
        return Err(format!(
            "it nests {nesting} levels deep, above the {MAX_FRAME_NESTING}-level limit"
        ));
    }
    let mut de = serde_json::Deserializer::from_str(text);
    de.disable_recursion_limit();
    let value = Value::deserialize(&mut de).map_err(|e| e.to_string())?;
    de.end().map_err(|e| e.to_string())?;
    Ok(value)
}

fn json_nesting(bytes: &[u8]) -> usize {
    let (mut depth, mut max, mut in_string, mut escaped) = (0usize, 0usize, false, false);
    for &byte in bytes {
        if in_string {
            match byte {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' | b'[' => {
                depth += 1;
                max = max.max(depth);
            }
            b'}' | b']' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    max
}

/// Chromium writes `id` first in every reply, which identifies the caller of a
/// reply whose body cannot be decoded.
fn leading_reply_id(text: &str) -> Option<u64> {
    let rest = text.trim_start().strip_prefix('{')?.trim_start();
    let rest = rest.strip_prefix("\"id\"")?.trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    rest[..digits].parse().ok()
}

/// State shared between the caller side and the reader task.
struct Demux {
    pending: StdMutex<HashMap<u64, PendingReply>>,
    subscribers: StdMutex<Vec<mpsc::UnboundedSender<CdpEvent>>>,
    session_targets: StdMutex<HashMap<String, String>>,
    dialogs: StdMutex<HashMap<String, CdpDialogState>>,
    /// Target id -> the session holding its emulated media override. Chromium
    /// keeps an `Emulation.*` override only while the session that set it
    /// stays attached, so clearing it must reuse that session.
    media_override_sessions: StdMutex<HashMap<String, String>>,
    next_dialog_generation: AtomicU64,
    closed: AtomicBool,
    extension_close: StdMutex<Option<oneshot::Sender<()>>>,
    pending_slots: Option<Semaphore>,
}

impl Demux {
    fn new(extension_close: Option<oneshot::Sender<()>>) -> Self {
        let pending_slots = extension_close
            .as_ref()
            .map(|_| Semaphore::new(NATIVE_MAX_PENDING_CALLS));
        Self {
            pending: StdMutex::new(HashMap::new()),
            subscribers: StdMutex::new(Vec::new()),
            session_targets: StdMutex::new(HashMap::new()),
            dialogs: StdMutex::new(HashMap::new()),
            media_override_sessions: StdMutex::new(HashMap::new()),
            next_dialog_generation: AtomicU64::new(1),
            closed: AtomicBool::new(false),
            extension_close: StdMutex::new(extension_close),
            pending_slots,
        }
    }

    fn pending_representation(&self, id: u64) -> Option<ReplyRepresentation> {
        self.pending
            .lock()
            .unwrap()
            .get(&id)
            .map(|reply| reply.representation)
    }

    fn fail_transport(&self, message: String) {
        self.close_inner(Some(message));
    }

    fn close(&self) {
        self.close_inner(None);
    }

    fn close_inner(&self, failure: Option<String>) {
        self.closed.store(true, Ordering::SeqCst);
        if let Some(slots) = &self.pending_slots {
            slots.close();
        }
        if let Some(signal) = self.extension_close.lock().unwrap().take() {
            let _ = signal.send(());
        }
        let mut pending = self.pending.lock().unwrap();
        if let Some(message) = failure {
            for (_, reply) in pending.drain() {
                let _ = reply.send(CallOutcome::TransportFailure(message.clone()));
            }
        } else {
            // Dropping senders preserves the existing socket-close outcome.
            pending.clear();
        }
        drop(pending);
        self.subscribers.lock().unwrap().clear();
        self.session_targets.lock().unwrap().clear();
        self.dialogs.lock().unwrap().clear();
        self.media_override_sessions.lock().unwrap().clear();
    }
}

/// Route one trusted CDP message through the existing pending/event state.
fn route_json(v: Value, demux: &Demux) {
    route_json_with_disposition(v, demux, CdpFailureDisposition::ReplyFailure);
}
fn route_json_with_disposition(v: Value, demux: &Demux, disposition: CdpFailureDisposition) {
    route_value_message(v, demux, disposition, None);
}
fn route_value_message(
    v: Value,
    demux: &Demux,
    disposition: CdpFailureDisposition,
    params_json: Option<String>,
) {
    if let Some(id) = v.get("id").and_then(Value::as_u64) {
        let Some(reply) = demux.pending.lock().unwrap().remove(&id) else {
            return; // reply to a timed-out or unknown call
        };
        let outcome = match v.get("error") {
            Some(err) => CallOutcome::Error {
                disposition,
                code: err.get("code").and_then(Value::as_i64),
                message: err
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown CDP error")
                    .to_owned(),
            },
            None => CallOutcome::Result(match reply.representation {
                ReplyRepresentation::Value => {
                    ReplyPayload::Value(v.get("result").cloned().unwrap_or(Value::Null))
                }
                ReplyRepresentation::MetadataJson => {
                    ReplyPayload::MetadataJson(v.get("result").unwrap_or(&Value::Null).to_string())
                }
            }),
        };
        let _ = reply.send(outcome);
    } else if let Some(method) = v.get("method").and_then(Value::as_str) {
        let event = CdpEvent {
            method: method.to_owned(),
            session_id: v
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_owned),
            source_target_id: v
                .get("sourceTargetId")
                .and_then(Value::as_str)
                .map(str::to_owned),
            params: v.get("params").cloned().unwrap_or(Value::Null),
            params_json,
        };
        if event.method == "Target.detachedFromTarget" {
            // A detached session reports nothing more and cannot resolve
            // its dialog, but the page stays blocked. Keep the record,
            // marked unresolvable, so callers fail fast; the next attach
            // subscribes a new session whose close event clears it.
            if let Some(session_id) = event.params.get("sessionId").and_then(Value::as_str) {
                demux.session_targets.lock().unwrap().remove(session_id);
                demux
                    .media_override_sessions
                    .lock()
                    .unwrap()
                    .retain(|_, owner| owner != session_id);
                for dialog in demux.dialogs.lock().unwrap().values_mut() {
                    if dialog.session_id == session_id {
                        dialog.detached = true;
                    }
                }
            }
        }
        if let Some(session_id) = event.session_id.as_deref() {
            let target_id = demux
                .session_targets
                .lock()
                .unwrap()
                .get(session_id)
                .cloned();
            match event.method.as_str() {
                "Page.javascriptDialogOpening" => {
                    let kind = match event.params.get("type").and_then(Value::as_str) {
                        Some("alert") => "alert",
                        Some("confirm") => "confirm",
                        Some("prompt") => "prompt",
                        Some("beforeunload") => "beforeunload",
                        _ => "other",
                    };
                    let generation = demux.next_dialog_generation.fetch_add(1, Ordering::Relaxed);
                    if let Some(target_id) = target_id {
                        demux.dialogs.lock().unwrap().insert(
                            target_id,
                            CdpDialogState {
                                generation,
                                kind: kind.to_owned(),
                                session_id: session_id.to_owned(),
                                detached: false,
                            },
                        );
                    }
                }
                "Page.javascriptDialogClosed" => {
                    if let Some(target_id) = target_id {
                        demux.dialogs.lock().unwrap().remove(&target_id);
                    }
                }
                _ => {}
            }
        }
        demux
            .subscribers
            .lock()
            .unwrap()
            .retain(|s| s.send(event.clone()).is_ok());
    }
}

/// Read only the Chrome reply ID without expanding its JavaScript data.
/// This value is correlation data, never an effect or cleanup proof.
#[allow(dead_code)]
pub(crate) fn chrome_json_reply_id(message_json: &str) -> Option<u64> {
    let fields: BTreeMap<String, &RawValue> = serde_json::from_str(message_json).ok()?;
    fields
        .get("id")
        .and_then(|id| serde_json::from_str(id.get()).ok())
}

/// Project only the source-consumed target attachment metadata. The caller
/// retains the complete original parameters separately as ordinary JSON text.
///
/// # Errors
/// Rejects malformed parameters or an ambiguous encoded target metadata field.
pub(crate) fn chrome_json_attached_params(params_json: &str) -> Result<Value, serde_json::Error> {
    let raw: &RawValue = serde_json::from_str(params_json)?;
    if raw.get().as_bytes().first() != Some(&b'{') {
        return serde_json::from_str(params_json);
    }
    let fields: BTreeMap<String, &RawValue> = serde_json::from_str(raw.get())?;
    let mut projected = serde_json::Map::new();
    for (name, raw) in fields {
        let value = if name == "targetInfo" && raw.get().as_bytes().first() == Some(&b'{') {
            super::js_string::normalize_cdp_target_info(raw)?
        } else {
            serde_json::from_str(raw.get())?
        };
        projected.insert(name, value);
    }
    Ok(Value::Object(projected))
}

fn route_json_text(message_json: &str, demux: &Demux, disposition: CdpFailureDisposition) {
    // The normal Value/event path keeps its existing single eager decode.
    // Only a trusted metadata entry, the consumed attachment event, or an
    // undecodable frame needs the raw-token pass below.
    let mut decode_err = None;
    let decoded = match decode_frame(message_json) {
        Ok(message) => {
            let id = message.get("id").and_then(Value::as_u64);
            let metadata = id.and_then(|id| demux.pending_representation(id))
                == Some(ReplyRepresentation::MetadataJson);
            let attachment = id.is_none()
                && message.get("method").and_then(Value::as_str) == Some("Target.attachedToTarget");
            if attachment {
                // Existing scalar events retain their exact public params
                // shape, including targetInfo.title. Raw text is additive.
                let params_json = serde_json::from_str::<BTreeMap<String, &RawValue>>(message_json)
                    .ok()
                    .map(|fields| {
                        fields
                            .get("params")
                            .map_or_else(|| "null".to_owned(), |params| params.get().to_owned())
                    });
                route_value_message(message, demux, disposition, params_json);
                return;
            }
            if !metadata {
                route_json_with_disposition(message, demux, disposition);
                return;
            }
            Some(message)
        }
        Err(reason) => {
            decode_err = Some(reason);
            None
        }
    };
    let fields: BTreeMap<String, &RawValue> = match serde_json::from_str(message_json) {
        Ok(fields) => fields,
        Err(_) => {
            if let Some(reason) = decode_err {
                if let Some(reply) = leading_reply_id(message_json)
                    .and_then(|id| demux.pending.lock().unwrap().remove(&id))
                {
                    let _ = reply.send(CallOutcome::Undecodable(reason));
                }
            }
            return;
        }
    };
    let id = fields
        .get("id")
        .and_then(|id| serde_json::from_str::<u64>(id.get()).ok());
    if id.is_none()
        && fields.get("method").is_some_and(|method| {
            serde_json::from_str::<String>(method.get()).ok().as_deref()
                == Some("Target.attachedToTarget")
        })
    {
        let params_json = fields
            .get("params")
            .map_or_else(|| "null".to_owned(), |params| params.get().to_owned());
        let Ok(params) = chrome_json_attached_params(&params_json) else {
            return;
        };
        let mut projected = serde_json::Map::new();
        for (name, raw) in fields {
            if name == "params" {
                continue;
            }
            let Ok(value) = serde_json::from_str(raw.get()) else {
                return;
            };
            projected.insert(name, value);
        }
        projected.insert("params".to_owned(), params);
        route_value_message(
            Value::Object(projected),
            demux,
            disposition,
            Some(params_json),
        );
        return;
    }
    let representation = id.and_then(|id| demux.pending_representation(id));
    if representation != Some(ReplyRepresentation::MetadataJson) {
        if let Some(message) = decoded {
            route_json_with_disposition(message, demux, disposition);
        } else if let Some(reason) = decode_err {
            if let Some(reply) = id
                .or_else(|| leading_reply_id(message_json))
                .and_then(|id| demux.pending.lock().unwrap().remove(&id))
            {
                let _ = reply.send(CallOutcome::Undecodable(reason));
            }
        }
        return;
    }
    let Some(id) = id else { return };
    if let Some(error) = fields.get("error") {
        // Preserve error presence, including explicit null. Error diagnostics
        // retain their current Value contract; this seam changes metadata data.
        if let Ok(error) = serde_json::from_str::<Value>(error.get()) {
            route_json_with_disposition(
                serde_json::json!({"id":id,"error":error}),
                demux,
                disposition,
            );
        }
        return;
    }
    let json = fields
        .get("result")
        .map_or_else(|| "null".to_owned(), |result| result.get().to_owned());
    if let Some(reply) = demux.pending.lock().unwrap().remove(&id) {
        let _ = reply.send(CallOutcome::Result(ReplyPayload::MetadataJson(json)));
    }
}

/// The WebSocket reader retains its existing parsing and close behavior.
async fn read_loop(mut read: SplitStream<WsStream>, demux: Arc<Demux>) {
    loop {
        let frame = match read.next().await {
            Some(Ok(frame)) => frame,
            Some(Err(_)) | None => break,
        };
        let text = match frame {
            Message::Text(t) => t,
            Message::Close(_) => break,
            _ => continue,
        };
        route_json_text(&text, &demux, CdpFailureDisposition::ReplyFailure);
    }
    demux.close();
}

/// A extension bridge may forward only messages actually received from Chrome.
/// Definite pre-dispatch refusals use LocalRejected; uncertain broker/claim/
/// lifetime failures use TransportFailure, never a fabricated ChromeMessage.
/// The bridge validates generation, owner, claim and byte budget before this
/// internal boundary; this enum is not an external or model-facing wire API.
#[allow(dead_code)]
pub(crate) enum ExtensionCdpInbound {
    ChromeMessage(Value),
    /// Original Chrome JSON carried as ordinary text through the existing IPC.
    /// The trusted bridge supplies disposition beside, never inside, that data.
    ChromeJson {
        message_json: String,
        disposition: CdpFailureDisposition,
    },
    /// Trusted client metadata travels beside raw JSON, never inside it.
    ClassifiedChromeMessage {
        message: Value,
        disposition: CdpFailureDisposition,
    },
    /// Known pre-dispatch connector refusal; kind is validated upstream.
    LocalRejected {
        id: u64,
        code: String,
        message: String,
    },
    /// Fail only this exact extension request. Neighboring requests retain their
    /// maka ordered write-phase facts and cannot be closed by this terminal.
    RequestFailure {
        id: u64,
        reason: String,
        disposition: CdpFailureDisposition,
    },
    TransportFailure(String),
}

/// A queued command cannot expose its payload after the connection closes.
/// The bridge must call `into_dispatch_if_live` immediately before dispatch.
/// Once released to the bridge, Chrome execution can still race cancellation;
/// that outcome is unknown and must never be retried automatically.
pub(crate) struct ExtensionCdpCommand {
    message: Value,
    reply_disposition: ReplyDisposition,
    connection: Weak<Demux>,
}

/// An admitted extension message retains exact immutable trusted call metadata.
/// Context is carried beside CDP JSON and is never a Chrome CDP parameter.
pub(crate) struct ExtensionCdpDispatch {
    pub(crate) message: Value,
    #[allow(dead_code)]
    pub(crate) reply_disposition: ReplyDisposition,
}

impl ExtensionCdpCommand {
    pub(crate) fn into_dispatch_if_live(self) -> Option<ExtensionCdpDispatch> {
        let connection = self.connection.upgrade()?;
        if connection.closed.load(Ordering::SeqCst) {
            None
        } else {
            Some(ExtensionCdpDispatch {
                message: self.message,
                reply_disposition: self.reply_disposition,
            })
        }
    }
}

async fn read_extension_loop(mut inbound: mpsc::Receiver<ExtensionCdpInbound>, demux: Arc<Demux>) {
    while let Some(message) = inbound.recv().await {
        match message {
            ExtensionCdpInbound::ChromeMessage(message) => route_json(message, &demux),
            ExtensionCdpInbound::ChromeJson {
                message_json,
                disposition,
            } => route_json_text(&message_json, &demux, disposition),
            ExtensionCdpInbound::ClassifiedChromeMessage {
                message,
                disposition,
            } => route_json_with_disposition(message, &demux, disposition),
            ExtensionCdpInbound::LocalRejected { id, code, message } => {
                if let Some(reply) = demux.pending.lock().unwrap().remove(&id) {
                    let _ = reply.send(CallOutcome::LocalRejected { code, message });
                }
            }
            ExtensionCdpInbound::RequestFailure {
                id,
                reason,
                disposition,
            } => {
                if let Some(reply) = demux.pending.lock().unwrap().remove(&id) {
                    let _ = reply.send(CallOutcome::ExtensionFailure {
                        message: reason,
                        disposition,
                    });
                }
            }
            ExtensionCdpInbound::TransportFailure(message) => {
                demux.fail_transport(message);
                return;
            }
        }
    }
    demux.close();
}

enum CdpWriter {
    WebSocket(SplitSink<WsStream, Message>),
    Extension(mpsc::Sender<ExtensionCdpCommand>),
}

impl CdpWriter {
    async fn send(
        &mut self,
        message: Value,
        demux: &Arc<Demux>,
        reply_disposition: ReplyDisposition,
    ) -> anyhow::Result<()> {
        match self {
            Self::WebSocket(writer) => writer
                .send(Message::Text(message.to_string().into()))
                .await
                .map_err(anyhow::Error::from),
            Self::Extension(writer) => writer
                .send(ExtensionCdpCommand {
                    message,
                    reply_disposition,
                    connection: Arc::downgrade(demux),
                })
                .await
                .map_err(|_| anyhow::anyhow!("extension CDP bridge is closed")),
        }
    }
}

/// A single browser-endpoint connection.
pub struct CdpConnection {
    writer: Mutex<CdpWriter>,
    demux: Arc<Demux>,
    next_id: AtomicU64,
    existing_profile_policy: AtomicBool,
    reader: tokio::task::JoinHandle<()>,
}

impl Drop for CdpConnection {
    fn drop(&mut self) {
        self.reader.abort();
        self.demux.close();
    }
}

// Trusted caller intent stays inside Rust; extension peers cannot deserialize it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReplyDisposition {
    Required,
    Observation,
}

struct CallReply<'a> {
    disposition: ReplyDisposition,
    representation: ReplyRepresentation,
    timeout: Duration,
    dialog_target: Option<&'a str>,
}

impl CallReply<'_> {
    fn value(disposition: ReplyDisposition, timeout: Duration) -> Self {
        Self {
            disposition,
            representation: ReplyRepresentation::Value,
            timeout,
            dialog_target: None,
        }
    }
}

#[derive(Clone, Copy)]
enum PendingCallPhase {
    Sending,
    AwaitingReply(ReplyDisposition),
    Settled,
}

// A cancelled send may leave a partial frame, and an unanswered mutation may
// have applied. Only reviewed commands can abandon a reply after the full send.
struct PendingCall<'a> {
    connection: &'a CdpConnection,
    id: u64,
    phase: PendingCallPhase,
}

impl Drop for PendingCall<'_> {
    fn drop(&mut self) {
        self.connection
            .demux
            .pending
            .lock()
            .unwrap()
            .remove(&self.id);
        if !matches!(
            self.phase,
            PendingCallPhase::Settled
                | PendingCallPhase::AwaitingReply(ReplyDisposition::Observation)
        ) {
            self.connection.reader.abort();
            self.connection.demux.close();
        }
    }
}

/// Whether the browser answered the WebSocket upgrade with HTTP 403, Chromium's reply to a connection its approval prompt denied.
pub(crate) fn handshake_refused(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<tokio_tungstenite::tungstenite::Error>(),
            Some(tokio_tungstenite::tungstenite::Error::Http(response)) if response.status() == 403
        )
    })
}

impl CdpConnection {
    pub async fn connect(ws_url: &str) -> anyhow::Result<Self> {
        Self::connect_bounded(ws_url, 64 * 1024 * 1024).await
    }

    /// Reuse the shared event/session demultiplexer with a host's observation
    /// byte budget. The bound is enforced by the WebSocket before JSON parsing.
    pub async fn connect_bounded(ws_url: &str, max_message_bytes: usize) -> anyhow::Result<Self> {
        Self::connect_with_budget(ws_url, max_message_bytes, CONNECT_TIMEOUT).await
    }

    async fn connect_within(ws_url: &str, timeout: Duration) -> anyhow::Result<Self> {
        Self::connect_with_budget(ws_url, 64 * 1024 * 1024, timeout).await
    }

    async fn connect_with_budget(
        ws_url: &str,
        max_message_bytes: usize,
        timeout: Duration,
    ) -> anyhow::Result<Self> {
        if max_message_bytes == 0 {
            anyhow::bail!("CDP message budget must be positive");
        }
        validate_loopback_ws_url(ws_url).map_err(|e| anyhow::anyhow!(e))?;
        let config = WebSocketConfig::default()
            .max_frame_size(Some(max_message_bytes))
            .max_message_size(Some(max_message_bytes));
        let (ws, _resp) = tokio::time::timeout(
            timeout,
            tokio_tungstenite::connect_async_with_config(ws_url, Some(config), false),
        )
        .await
        .map_err(|_| anyhow::anyhow!("CDP connect to {ws_url} timed out"))??;
        let (write, read) = ws.split();
        let demux = Arc::new(Demux::new(None));
        let reader = tokio::spawn(read_loop(read, demux.clone()));
        Ok(Self {
            writer: Mutex::new(CdpWriter::WebSocket(write)),
            demux,
            next_id: AtomicU64::new(1),
            existing_profile_policy: AtomicBool::new(false),
            reader,
        })
    }

    /// Bind the shared CDP state to an already validated extension bridge.
    ///
    /// The bridge owns physical attachment, generation and claim validation.
    /// It must stop forwarding when `close` resolves, discard queued commands
    /// whose liveness check fails, and never replay accepted commands. Sending
    /// into `outbound` acknowledges queue acceptance, not Chrome execution.
    /// Inbound Chrome messages must be byte-bounded and owner/claim-scoped by
    /// the bridge. Definite pre-dispatch refusals use `LocalRejected`; unknown
    /// effects and route loss use `TransportFailure`. Inner CDP ids start at1
    /// per connection; the bridge must scope its outer-id mapping by this
    /// exact connection and claim, never treat these ids as globally unique.
    /// Extension pending calls are bounded independently of the outbound queue.
    pub(crate) fn from_extension_channels(
        outbound: mpsc::Sender<ExtensionCdpCommand>,
        inbound: mpsc::Receiver<ExtensionCdpInbound>,
        close: oneshot::Sender<()>,
    ) -> Self {
        let demux = Arc::new(Demux::new(Some(close)));
        let reader = tokio::spawn(read_extension_loop(inbound, demux.clone()));
        Self {
            writer: Mutex::new(CdpWriter::Extension(outbound)),
            demux,
            next_id: AtomicU64::new(1),
            existing_profile_policy: AtomicBool::new(false),
            reader,
        }
    }

    pub fn method_policy(&self) -> CdpMethodPolicy {
        if self.existing_profile_policy.load(Ordering::SeqCst) {
            CdpMethodPolicy::ExistingProfile
        } else {
            CdpMethodPolicy::Unrestricted
        }
    }

    /// Monotonic restriction: once a socket is claimed for a personal
    /// profile it can never return to the unrestricted command surface.
    pub fn restrict_to_existing_profile(&self) {
        self.existing_profile_policy.store(true, Ordering::SeqCst);
    }

    /// Whether the reader observed the socket close. A closed connection
    /// never recovers; the pool redials.
    pub fn is_closed(&self) -> bool {
        self.demux.closed.load(Ordering::SeqCst)
    }

    /// Subscribe to unsolicited CDP events. Delivery is in socket
    /// arrival order, and any event the endpoint emitted before a
    /// command's reply is already queued here by the time [`Self::call`]
    /// for that command returns — callers can drain with `try_recv`
    /// deterministically (the Target.setAutoAttach pattern).
    pub fn subscribe(&self) -> mpsc::UnboundedReceiver<CdpEvent> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.demux.subscribers.lock().unwrap().push(tx);
        rx
    }

    /// Associate the one Page-enabled dialog session with its exact target.
    /// Later calls may use fresh attachment sessions, but dialog events keep
    /// arriving on this bounded, persistent event session.
    pub fn register_dialog_session(&self, session_id: &str, target_id: &str) {
        let mut sessions = self.demux.session_targets.lock().unwrap();
        sessions.retain(|_, mapped_target| mapped_target != target_id);
        sessions.insert(session_id.to_owned(), target_id.to_owned());
    }

    pub fn unregister_dialog_session(&self, session_id: &str, target_id: &str) {
        let mut sessions = self.demux.session_targets.lock().unwrap();
        if sessions.get(session_id).map(String::as_str) == Some(target_id) {
            sessions.remove(session_id);
        }
    }

    /// The session holding `target_id`'s emulated media override, if any.
    pub fn media_override_session(&self, target_id: &str) -> Option<String> {
        self.demux
            .media_override_sessions
            .lock()
            .unwrap()
            .get(target_id)
            .cloned()
    }

    /// Record `session_id` as the holder of `target_id`'s media override.
    /// Record it before sending the override, so a detach that lands while
    /// the command is in flight removes it again.
    pub fn set_media_override_session(&self, target_id: &str, session_id: &str) {
        self.demux
            .media_override_sessions
            .lock()
            .unwrap()
            .insert(target_id.to_owned(), session_id.to_owned());
    }

    /// Forget `session_id` as `target_id`'s holder, unless another session
    /// took over.
    pub fn clear_media_override_session(&self, target_id: &str, session_id: &str) {
        let mut sessions = self.demux.media_override_sessions.lock().unwrap();
        if sessions.get(target_id).map(String::as_str) == Some(session_id) {
            sessions.remove(target_id);
        }
    }

    pub fn has_dialog_session(&self, target_id: &str) -> bool {
        self.demux
            .session_targets
            .lock()
            .unwrap()
            .values()
            .any(|mapped_target| mapped_target == target_id)
    }

    pub fn dialog_state(&self, target_id: &str) -> Option<CdpDialogState> {
        self.demux.dialogs.lock().unwrap().get(target_id).cloned()
    }

    pub fn clear_dialog_state(&self, target_id: &str, generation: u64) {
        let mut dialogs = self.demux.dialogs.lock().unwrap();
        if dialogs.get(target_id).map(|state| state.generation) == Some(generation) {
            dialogs.remove(target_id);
        }
    }

    /// Issue one CDP command and await its `id`-matched reply.
    /// `session_id` targets an attached (flattened) target session.
    /// Returns the `result` object, or an error carrying the CDP
    /// `error.code` (as `({code})`) and `error.message`.
    pub async fn call(
        &self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
    ) -> anyhow::Result<Value> {
        self.call_with_reply_disposition(
            session_id,
            method,
            params,
            CallReply::value(ReplyDisposition::Required, CALL_TIMEOUT),
        )
        .await?
        .into_value()
    }

    /// Issue a command with a caller-chosen deadline for send and reply.
    /// Dialog subscription and disabling focus emulation may complete after
    /// the deadline without repeating an input or changing page content.
    pub async fn call_with_timeout(
        &self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> anyhow::Result<Value> {
        let disposition = if method == "Page.enable"
            || (method == "Emulation.setFocusEmulationEnabled"
                && self.demux.pending_slots.is_none()
                && params.get("enabled").and_then(Value::as_bool) == Some(false))
        {
            ReplyDisposition::Observation
        } else {
            ReplyDisposition::Required
        };
        self.call_with_reply_disposition(
            session_id,
            method,
            params,
            CallReply::value(disposition, timeout),
        )
        .await?
        .into_value()
    }

    /// A dialog may block its triggering command until the caller resolves it.
    /// An exact target dialog can end the wait after a complete WebSocket send.
    /// Extension transport commands still require their correlated settlement.
    pub(crate) async fn call_until_dialog(
        &self,
        session_id: &str,
        target_id: &str,
        method: &str,
        params: Value,
    ) -> Result<anyhow::Result<Value>, CdpDialogState> {
        match self
            .call_with_reply_disposition(
                Some(session_id),
                method,
                params,
                CallReply {
                    dialog_target: Some(target_id),
                    ..CallReply::value(ReplyDisposition::Required, CALL_TIMEOUT)
                },
            )
            .await
        {
            Ok(ReplyPayload::Dialog(dialog)) => Err(dialog),
            reply => Ok(reply.and_then(ReplyPayload::into_value)),
        }
    }

    /// Issue a known observation whose late reply can be discarded after its
    /// complete request is sent. Callers must not use this for input or mutation.
    /// Method policy and partial-send cleanup remain identical to `call`.
    pub async fn call_observation(
        &self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
    ) -> anyhow::Result<Value> {
        self.call_with_reply_disposition(
            session_id,
            method,
            params,
            CallReply::value(ReplyDisposition::Observation, CALL_TIMEOUT),
        )
        .await?
        .into_value()
    }

    /// Pass exact trusted session/turn metadata to a extension wire adapter.
    /// WebSocket calls keep their original CDP payload and ignore this metadata.
    /// Captured old context is never replaced with an ambient latest turn.
    pub async fn call_metadata(
        &self,
        session_id: Option<&str>,
        read: CdpMetadataRead,
        params: Value,
    ) -> anyhow::Result<String> {
        self.call_with_reply_disposition(
            session_id,
            read.as_str(),
            params,
            CallReply {
                disposition: ReplyDisposition::Required,
                representation: ReplyRepresentation::MetadataJson,
                timeout: CALL_TIMEOUT,
                dialog_target: None,
            },
        )
        .await?
        .into_metadata_json()
    }

    /// Read one of the closed metadata results without decoding JavaScript
    /// strings into Rust scalar strings. Returns the original result JSON text.
    ///
    /// # Errors
    /// Preserves the same policy, transport, timeout and matched-reply failures
    /// as an ordinary observation. Callers must decode only their typed fields.
    pub async fn call_metadata_observation(
        &self,
        session_id: Option<&str>,
        read: CdpMetadataRead,
        params: Value,
    ) -> anyhow::Result<String> {
        self.call_with_reply_disposition(
            session_id,
            read.as_str(),
            params,
            CallReply {
                disposition: ReplyDisposition::Observation,
                representation: ReplyRepresentation::MetadataJson,
                timeout: CALL_TIMEOUT,
                dialog_target: None,
            },
        )
        .await?
        .into_metadata_json()
    }

    async fn call_with_reply_disposition(
        &self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
        reply: CallReply<'_>,
    ) -> anyhow::Result<ReplyPayload> {
        let CallReply {
            disposition: reply_disposition,
            representation,
            timeout,
            dialog_target,
        } = reply;
        let dialog_target = dialog_target.filter(|_| self.demux.pending_slots.is_none());
        let policy = self.method_policy();
        if !policy.allows(method) {
            anyhow::bail!(
                "existing-profile CDP policy refused method {method}; the reviewed personal-profile command set cannot be bypassed"
            );
        }
        if self.is_closed() {
            anyhow::bail!("CDP socket closed before {method}");
        }
        let _pending_slot = match &self.demux.pending_slots {
            Some(slots) => Some(
                slots
                    .acquire()
                    .await
                    .map_err(|_| anyhow::anyhow!("CDP socket closed before {method}"))?,
            ),
            None => None,
        };
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.demux.pending.lock().unwrap().insert(
            id,
            PendingReply {
                sender: tx,
                representation,
            },
        );
        let mut pending = PendingCall {
            connection: self,
            id,
            phase: PendingCallPhase::Sending,
        };
        // Close can race the initial check. If the reader cleared the
        // pending map just before this insertion, remove the orphaned
        // sender now instead of waiting for the call timeout.
        if self.is_closed() {
            self.demux.pending.lock().unwrap().remove(&id);
            anyhow::bail!("CDP socket closed before {method}");
        }

        let mut msg = serde_json::json!({ "id": id, "method": method, "params": params });
        if let Some(sid) = session_id {
            msg["sessionId"] = Value::String(sid.to_owned());
        }
        let outcome = tokio::time::timeout(timeout, async {
            {
                let mut writer = self.writer.lock().await;
                if self.is_closed() {
                    anyhow::bail!("CDP socket closed before sending {method}");
                }
                writer
                    .send(msg, &self.demux, reply_disposition)
                    .await
                    .map_err(|e| anyhow::anyhow!("CDP send failed during {method}: {e}"))?;
                pending.phase = PendingCallPhase::AwaitingReply(reply_disposition);
            }
            let reply = async {
                rx.await
                    .map_err(|_| anyhow::anyhow!("CDP socket closed during {method}"))
            };
            let Some(target_id) = dialog_target else {
                return reply.await;
            };
            tokio::pin!(reply);
            loop {
                tokio::select! {
                    result = &mut reply => return result,
                    _ = tokio::time::sleep(Duration::from_millis(25)) => {
                        if let Some(dialog) = self.dialog_state(target_id) {
                            return Ok(CallOutcome::Result(ReplyPayload::Dialog(dialog)));
                        }
                    }
                }
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("CDP {method} timed out after {timeout:?}"))??;
        pending.phase = PendingCallPhase::Settled;
        match outcome {
            CallOutcome::Result(v) => Ok(v),
            CallOutcome::TransportFailure(message) => {
                anyhow::bail!("CDP transport failed during {method}: {message}")
            }
            CallOutcome::LocalRejected { code, message } => Err(ExtensionCdpRefusal {
                method: method.to_owned(),
                code,
                message,
            }
            .into()),
            CallOutcome::ExtensionFailure {
                message,
                disposition,
            } => Err(CdpReplyError {
                method: method.to_owned(),
                code: None,
                message,
                disposition,
                origin: CdpFailureOrigin::ExtensionTransport,
            }
            .into()),
            CallOutcome::Error {
                code,
                message,
                disposition,
            } => Err(CdpReplyError {
                method: method.to_owned(),
                code,
                message,
                disposition,
                origin: CdpFailureOrigin::Reply,
            }
            .into()),
            CallOutcome::Undecodable(reason) => {
                anyhow::bail!("CDP {method} reply could not be decoded: {reason}")
            }
        }
    }
}

/// Absolute bound measured from the browser consent that opened the socket.
/// Matches the existing-profile grant absolute bound.
pub const SHARED_SOCKET_ABSOLUTE_TTL: Duration = Duration::from_secs(8 * 60 * 60);

/// One browser-level existing-profile socket and the grant generations that
/// hold it. Chrome asks the person to approve every new browser-level
/// WebSocket, but not target attaches over an existing one, so every approved
/// session for the same browser instance multiplexes over this one socket
/// through flattened target sessions. Whether a holder is attached or parked
/// after its session ended is the grant's state, not the pool's.
#[derive(Clone)]
struct SharedSocket {
    /// Grant generations bound to this socket. Generations are unique per
    /// engine, so one holder can never release another holder's claim.
    holders: HashSet<u64>,
    opened_at: Instant,
}

impl SharedSocket {
    fn new(generation: u64, now: Instant) -> Self {
        Self {
            holders: HashSet::from([generation]),
            opened_at: now,
        }
    }

    fn expired(&self, now: Instant, absolute_ttl: Duration) -> bool {
        now.duration_since(self.opened_at) > absolute_ttl
    }
}

#[derive(Clone)]
struct PoolEntry {
    conn: Arc<CdpConnection>,
    /// `None` for an unrestricted driver-owned endpoint.
    shared: Option<SharedSocket>,
}

fn claimed_ports() -> &'static StdMutex<HashMap<u16, usize>> {
    static CLAIMED: OnceLock<StdMutex<HashMap<u16, usize>>> = OnceLock::new();
    CLAIMED.get_or_init(|| StdMutex::new(HashMap::new()))
}

fn loopback_port(url: &str) -> Option<u16> {
    let rest = url.strip_prefix("ws://")?;
    let authority = rest.split('/').next()?;
    if let Some(bracketed) = authority.strip_prefix('[') {
        return bracketed.split_once("]:")?.1.parse().ok();
    }
    authority.rsplit_once(':')?.1.parse().ok()
}

/// Whether an existing-profile grant owns the DevTools listener used by this
/// URL. The legacy page route consults this before opening its maka page socket.
pub fn endpoint_port_is_grant_owned(url: &str) -> bool {
    loopback_port(url).is_some_and(|port| claimed_ports().lock().unwrap().contains_key(&port))
}

/// Per-pool record of which endpoint URLs are grant-owned, so the global
/// per-port marker is held exactly while at least one grant-owned entry for
/// that port exists in this pool.
#[derive(Default)]
struct Markers {
    urls: HashSet<String>,
    ports: HashMap<u16, usize>,
}

/// Which holders of a shared socket still keep it in use. The grant registry
/// answers this: a grant parked past its idle bound holds the socket only
/// until its reaper runs, and no grant may join the socket through it.
pub(crate) trait SharedSocketHolders: Send + Sync {
    /// Whether any of `holders` keeps the socket usable at `now`.
    fn keep_in_use(&self, holders: &HashSet<u64>, now: Instant) -> bool;
}

struct PoolInner {
    conns: Mutex<HashMap<String, PoolEntry>>,
    /// Serializes every browser-level dial for grant-owned sockets so two
    /// sessions can never open two sockets (and two consent prompts) at once.
    dial_gate: Mutex<()>,
    markers: StdMutex<Markers>,
    absolute_ttl: Duration,
    holders: Option<Arc<dyn SharedSocketHolders>>,
}

impl PoolInner {
    fn mark_shared(&self, url: &str) {
        let Some(port) = loopback_port(url) else {
            return;
        };
        let mut markers = self.markers.lock().unwrap();
        if !markers.urls.insert(url.to_owned()) {
            return;
        }
        let count = markers.ports.entry(port).or_default();
        *count += 1;
        if *count == 1 {
            *claimed_ports().lock().unwrap().entry(port).or_default() += 1;
        }
    }

    fn unmark_shared(&self, url: &str) {
        let Some(port) = loopback_port(url) else {
            return;
        };
        let mut markers = self.markers.lock().unwrap();
        if !markers.urls.remove(url) {
            return;
        }
        if let Some(count) = markers.ports.get_mut(&port) {
            *count -= 1;
            if *count == 0 {
                markers.ports.remove(&port);
                release_claimed_port(port);
            }
        }
    }

    fn insert_shared(&self, conns: &mut HashMap<String, PoolEntry>, url: &str, entry: PoolEntry) {
        conns.insert(url.to_owned(), entry);
        self.mark_shared(url);
    }

    fn remove_entry(&self, conns: &mut HashMap<String, PoolEntry>, url: &str) {
        if conns
            .remove(url)
            .is_some_and(|entry| entry.shared.is_some())
        {
            self.unmark_shared(url);
        }
    }

    /// Return the live shared socket for `url`, dropping it first when it is
    /// closed, past its absolute bound, or held only by grants parked past
    /// their idle bound. Runs under the entry lock, right before a holder joins.
    fn live_shared<'a>(
        &self,
        conns: &'a mut HashMap<String, PoolEntry>,
        url: &str,
        now: Instant,
    ) -> Option<&'a mut PoolEntry> {
        let stale = conns.get(url).is_some_and(|entry| {
            entry.shared.as_ref().is_some_and(|shared| {
                entry.conn.is_closed()
                    || shared.expired(now, self.absolute_ttl)
                    || self
                        .holders
                        .as_ref()
                        .is_some_and(|holders| !holders.keep_in_use(&shared.holders, now))
            })
        });
        if stale {
            self.remove_entry(conns, url);
        }
        conns.get_mut(url).filter(|entry| entry.shared.is_some())
    }
}

impl Drop for PoolInner {
    fn drop(&mut self) {
        let markers = std::mem::take(self.markers.get_mut().unwrap());
        for port in markers.ports.into_keys() {
            release_claimed_port(port);
        }
    }
}

/// One pooled browser-level connection per endpoint URL. Existing-profile
/// entries are shared by every grant for that browser instance: each grant
/// generation is a refcounted holder. A grant parked after its session ended
/// stays a holder, so the socket outlives sessions only while the grant
/// registry keeps one parked.
pub struct CdpPool {
    inner: Arc<PoolInner>,
}

impl CdpPool {
    /// Share the pool for internal asynchronous cleanup without creating new state.
    pub(super) fn shared_handle(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }

    pub fn new() -> Self {
        Self::build(SHARED_SOCKET_ABSOLUTE_TTL, None)
    }

    /// A pool whose shared sockets are reused only while `holders` says a
    /// holder keeps them in use.
    pub(crate) fn with_shared_socket_holders(holders: Arc<dyn SharedSocketHolders>) -> Self {
        Self::build(SHARED_SOCKET_ABSOLUTE_TTL, Some(holders))
    }

    #[cfg(test)]
    fn with_shared_socket_absolute_ttl(absolute_ttl: Duration) -> Self {
        Self::build(absolute_ttl, None)
    }

    fn build(absolute_ttl: Duration, holders: Option<Arc<dyn SharedSocketHolders>>) -> Self {
        Self {
            inner: Arc::new(PoolInner {
                conns: Mutex::new(HashMap::new()),
                dial_gate: Mutex::new(()),
                markers: StdMutex::new(Markers::default()),
                absolute_ttl,
                holders,
            }),
        }
    }

    /// Get the pooled connection for `ws_url`, dialing if needed.
    /// A connection whose socket closed is replaced transparently.
    pub async fn get(&self, ws_url: &str) -> anyhow::Result<Arc<CdpConnection>> {
        if endpoint_port_is_grant_owned(ws_url) {
            anyhow::bail!(
                "this DevTools endpoint is owned by a first-class existing-profile attachment"
            );
        }
        let mut conns = self.inner.conns.lock().await;
        if let Some(existing) = conns.get(ws_url) {
            if existing.shared.is_some() {
                anyhow::bail!("this DevTools endpoint is owned by an attachment generation");
            }
            if !existing.conn.is_closed() {
                return Ok(existing.conn.clone());
            }
            conns.remove(ws_url);
        }
        let conn = Arc::new(CdpConnection::connect(ws_url).await?);
        conns.insert(
            ws_url.to_owned(),
            PoolEntry {
                conn: conn.clone(),
                shared: None,
            },
        );
        Ok(conn)
    }

    /// Bind grant `generation` to the browser socket for `ws_url`. A live
    /// shared socket (held by another session, or parked after one ended) is
    /// joined without dialing, so no new browser consent prompt appears. Only
    /// when no usable socket exists is exactly one new socket opened.
    pub async fn claim_existing(
        &self,
        ws_url: &str,
        generation: u64,
    ) -> anyhow::Result<Arc<CdpConnection>> {
        loopback_port(ws_url)
            .ok_or_else(|| anyhow::anyhow!("existing-profile endpoint has no loopback port"))?;
        let _dial = self.inner.dial_gate.lock().await;
        {
            let mut conns = self.inner.conns.lock().await;
            let now = Instant::now();
            if let Some(entry) = self.inner.live_shared(&mut conns, ws_url, now) {
                let shared = entry
                    .shared
                    .as_mut()
                    .expect("live_shared returns shared entries");
                shared.holders.insert(generation);
                return Ok(entry.conn.clone());
            }
            match conns.get(ws_url) {
                Some(entry) if !entry.conn.is_closed() => {
                    // Convert the one live socket that proved the endpoint
                    // into grant-owned state in place, without redialing.
                    let conn = entry.conn.clone();
                    conn.restrict_to_existing_profile();
                    self.inner.insert_shared(
                        &mut conns,
                        ws_url,
                        PoolEntry {
                            conn: conn.clone(),
                            shared: Some(SharedSocket::new(generation, now)),
                        },
                    );
                    return Ok(conn);
                }
                Some(_) => {
                    anyhow::bail!("the approved browser socket closed before it was claimed")
                }
                None => {}
            }
        }

        // The WebSocket handshake can wait for browser-owned consent UI.
        // Never hold the entry mutex across that wait: other sessions keep
        // using their sockets and revocation stays responsive. The browser
        // answers the handshake only once its prompt is approved, so the dial
        // must outlive a person's answer; `browser_prepare` bounds the wait.
        let conn =
            Arc::new(CdpConnection::connect_within(ws_url, CONSENT_HANDSHAKE_TIMEOUT).await?);
        conn.restrict_to_existing_profile();
        let mut conns = self.inner.conns.lock().await;
        self.inner.insert_shared(
            &mut conns,
            ws_url,
            PoolEntry {
                conn: conn.clone(),
                shared: Some(SharedSocket::new(generation, Instant::now())),
            },
        );
        Ok(conn)
    }

    /// Reuse the shared socket only while `generation` still holds it.
    /// Closed sockets are not replaced here; reconnect is an explicit state
    /// transition owned by the browser engine.
    pub async fn get_existing(
        &self,
        ws_url: &str,
        generation: u64,
    ) -> anyhow::Result<Arc<CdpConnection>> {
        let now = Instant::now();
        let mut conns = self.inner.conns.lock().await;
        let entry = conns
            .get_mut(ws_url)
            .ok_or_else(|| anyhow::anyhow!("the grant-owned browser socket is missing"))?;
        let shared = entry
            .shared
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("the browser socket is not grant-owned"))?;
        if !shared.holders.contains(&generation) {
            anyhow::bail!("the browser socket belongs to a different connection generation");
        }
        if entry.conn.is_closed() {
            anyhow::bail!("the grant-owned browser socket is closed");
        }
        if shared.expired(now, self.inner.absolute_ttl) {
            anyhow::bail!("the grant-owned browser socket reached its absolute lifetime");
        }
        Ok(entry.conn.clone())
    }

    /// Move one grant from `old_generation` to `new_generation`. If another
    /// session already re-established a live shared socket, join it without
    /// dialing; otherwise open exactly one replacement socket (which the
    /// browser treats as a new connection and may ask the person to approve).
    pub async fn reconnect_existing(
        &self,
        ws_url: &str,
        old_generation: u64,
        new_generation: u64,
    ) -> anyhow::Result<Arc<CdpConnection>> {
        let _dial = self.inner.dial_gate.lock().await;
        {
            let mut conns = self.inner.conns.lock().await;
            let now = Instant::now();
            if let Some(entry) = self.inner.live_shared(&mut conns, ws_url, now) {
                let shared = entry
                    .shared
                    .as_mut()
                    .expect("live_shared returns shared entries");
                shared.holders.remove(&old_generation);
                shared.holders.insert(new_generation);
                return Ok(entry.conn.clone());
            }
        }

        // See claim_existing: never hold the entry mutex across a dial that
        // can wait for browser-owned consent UI.
        let conn = Arc::new(CdpConnection::connect(ws_url).await?);
        conn.restrict_to_existing_profile();
        let mut conns = self.inner.conns.lock().await;
        // Holders of the dead socket rebind through their maka reconnect,
        // which joins this socket without dialing.
        self.inner.insert_shared(
            &mut conns,
            ws_url,
            PoolEntry {
                conn: conn.clone(),
                shared: Some(SharedSocket::new(new_generation, Instant::now())),
            },
        );
        Ok(conn)
    }

    /// Drop a (likely dead) unrestricted connection so the next call
    /// redials. Grant-owned sockets are never evicted by the legacy route.
    pub async fn evict(&self, ws_url: &str) {
        let mut conns = self.inner.conns.lock().await;
        if conns
            .get(ws_url)
            .is_some_and(|entry| entry.shared.is_none())
        {
            conns.remove(ws_url);
        }
    }

    /// Release grant `generation`'s hold on the socket for `ws_url`, closing
    /// it when no holder remains. Only a current holder can affect the
    /// socket, and the socket is never closed while another grant, attached or
    /// parked, still holds it.
    pub async fn release_existing(&self, ws_url: &str, generation: u64) {
        let mut conns = self.inner.conns.lock().await;
        let Some(shared) = conns
            .get_mut(ws_url)
            .and_then(|entry| entry.shared.as_mut())
        else {
            return;
        };
        if shared.holders.remove(&generation) && shared.holders.is_empty() {
            self.inner.remove_entry(&mut conns, ws_url);
        }
    }

    /// Whether a grant-owned socket for `ws_url` is open and within its
    /// absolute bound.
    pub async fn existing_socket_is_live(&self, ws_url: &str) -> bool {
        let conns = self.inner.conns.lock().await;
        conns.get(ws_url).is_some_and(|entry| {
            !entry.conn.is_closed()
                && entry
                    .shared
                    .as_ref()
                    .is_some_and(|shared| !shared.expired(Instant::now(), self.inner.absolute_ttl))
        })
    }

    /// Number of sessions holding the shared socket for `ws_url`, or `None`
    /// when no grant-owned socket exists (diagnostics/tests).
    pub async fn shared_socket_holders(&self, ws_url: &str) -> Option<usize> {
        let conns = self.inner.conns.lock().await;
        conns
            .get(ws_url)
            .and_then(|entry| entry.shared.as_ref())
            .map(|shared| shared.holders.len())
    }
}

impl Default for CdpPool {
    fn default() -> Self {
        Self::new()
    }
}

fn release_claimed_port(port: u16) {
    let mut global = claimed_ports().lock().unwrap();
    if let Some(count) = global.get_mut(&port) {
        *count -= 1;
        if *count == 0 {
            global.remove(&port);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::mock_cdp::{MockCdpServer, MockEvent, MockReply};
    use serde_json::json;
    use std::sync::Arc as StdArc;

    #[test]
    fn extension_source_target_is_separate_from_payload_and_session() {
        let demux = Demux::new(None);
        let (sender, mut events) = mpsc::unbounded_channel();
        demux.subscribers.lock().unwrap().push(sender);
        for (target, session) in [
            (Some("actual-debuggee-target"), None),
            (None, None),
            (Some("actual-debuggee-target"), Some("actual-child-session")),
        ] {
            let mut message = json!({
                "method":"Page.fileChooserOpened",
                "params":{"backendNodeId":17,"targetId":"payload-target","sourceTargetId":"payload-source"},
            });
            if let Some(target) = target {
                message["sourceTargetId"] = json!(target);
            }
            if let Some(session) = session {
                message["sessionId"] = json!(session);
            }
            route_json(message, &demux);
            let actual = events.try_recv().unwrap();
            assert_eq!(actual.source_target_id.as_deref(), target);
            assert_eq!(actual.session_id.as_deref(), session);
            assert_eq!(actual.params["targetId"], "payload-target");
            assert_eq!(actual.params["sourceTargetId"], "payload-source");
        }
    }

    #[tokio::test]
    async fn websocket_payload_cannot_create_debuggee_source_target_metadata() {
        let server = MockCdpServer::start(StdArc::new(|_| {
            MockReply::ok(json!({})).with_events(vec![MockEvent {
                method: "Page.fileChooserOpened".into(),
                session_id: None,
                params: json!({"backendNodeId":17,"sourceTargetId":"payload-only","targetId":"also-payload"}),
            }])
        }))
        .await;
        let connection = CdpConnection::connect(&server.ws_url()).await.unwrap();
        let mut events = connection.subscribe();
        connection
            .call(None, "Emitter.go", json!({}))
            .await
            .unwrap();
        let actual = events.try_recv().unwrap();
        assert_eq!(actual.method, "Page.fileChooserOpened");
        assert_eq!(actual.source_target_id, None);
        assert_eq!(actual.session_id, None);
        assert_eq!(actual.params["sourceTargetId"], "payload-only");
    }

    #[test]
    fn loopback_urls_are_accepted() {
        for ok in [
            "ws://127.0.0.1:9222/devtools/browser/abc",
            "ws://localhost:9222/devtools/browser/abc",
            "ws://[::1]:9222/devtools/browser/abc",
            "ws://127.0.0.1/devtools/browser/abc",
        ] {
            assert!(validate_loopback_ws_url(ok).is_ok(), "{ok}");
        }
    }

    #[test]
    fn non_loopback_and_non_ws_urls_are_rejected() {
        for bad in [
            "wss://127.0.0.1:9222/devtools/browser/abc",
            "http://127.0.0.1:9222/json",
            "ws://10.0.0.5:9222/devtools/browser/abc",
            "ws://example.com:9222/devtools/browser/abc",
            "ws://127.0.0.1.evil.test:9222/x",
            "ws://[fe80::1]:9222/x",
            "",
        ] {
            assert!(validate_loopback_ws_url(bad).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn only_a_403_answer_to_the_handshake_is_a_refusal() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn dial(answer: &'static [u8]) -> anyhow::Error {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = [0u8; 1024];
                let _ = stream.read(&mut request).await;
                let _ = stream.write_all(answer).await;
            });
            let url = format!("ws://127.0.0.1:{port}/devtools/browser/x");
            match CdpConnection::connect(&url).await {
                Ok(_) => panic!("the handshake must fail"),
                Err(error) => error,
            }
        }

        assert!(handshake_refused(
            &dial(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n").await
        ));
        assert!(!handshake_refused(
            &dial(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n").await
        ));
        assert!(!handshake_refused(&dial(b"").await));
    }

    #[tokio::test]
    async fn call_returns_the_id_matched_result() {
        let server = MockCdpServer::start(StdArc::new(|call| {
            assert_eq!(call.method, "Echo.params");
            MockReply::ok(json!({ "echoed": call.params.clone() }))
        }))
        .await;
        let conn = CdpConnection::connect(&server.ws_url()).await.unwrap();
        let result = conn
            .call(None, "Echo.params", json!({ "x": 7 }))
            .await
            .unwrap();
        assert_eq!(result["echoed"]["x"], 7);
    }

    fn nested_arrays(levels: usize) -> String {
        format!("{}{}", "[".repeat(levels), "]".repeat(levels))
    }

    #[tokio::test]
    async fn deep_replies_up_to_the_frame_bound_are_delivered() {
        // Chromium sends up to 300 levels; one level is the reply envelope.
        for levels in [300, MAX_FRAME_NESTING - 1] {
            let server =
                MockCdpServer::start(StdArc::new(move |_| MockReply::raw(nested_arrays(levels))))
                    .await;
            let conn = CdpConnection::connect(&server.ws_url()).await.unwrap();
            let result = tokio::time::timeout(
                Duration::from_secs(5),
                conn.call(None, "DOM.getDocument", json!({ "depth": -1 })),
            )
            .await
            .expect("a deep reply must not wait for CALL_TIMEOUT")
            .unwrap();
            assert!(result.is_array(), "{levels} levels");
        }
    }

    #[tokio::test]
    async fn an_undecodable_reply_fails_its_call_and_keeps_the_socket() {
        let server = MockCdpServer::start(StdArc::new(|call| match call.method.as_str() {
            "DOM.getDocument" => MockReply::raw(nested_arrays(MAX_FRAME_NESTING + 10)),
            _ => MockReply::ok(json!({ "ok": true })),
        }))
        .await;
        let conn = CdpConnection::connect(&server.ws_url()).await.unwrap();
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            conn.call(None, "DOM.getDocument", json!({ "depth": -1 })),
        )
        .await
        .expect("an undecodable reply must not wait for CALL_TIMEOUT")
        .unwrap_err();
        assert!(
            error.to_string().contains("reply could not be decoded"),
            "{error}"
        );
        let next = conn.call(None, "Page.getLayoutMetrics", json!({})).await;
        assert_eq!(next.unwrap()["ok"], true);
    }

    #[test]
    fn frame_nesting_ignores_brackets_inside_strings() {
        assert_eq!(json_nesting(br#"{"a":"[[{\"]]","b":[1,[2]]}"#), 3);
        assert_eq!(leading_reply_id(r#" { "id" : 42, "result": [[["#), Some(42));
        assert_eq!(
            leading_reply_id(r#"{"method":"DOM.childNodeInserted"}"#),
            None
        );
    }

    #[tokio::test]
    async fn matched_remote_rejection_is_typed_without_changing_its_diagnostic() {
        let server = MockCdpServer::start(StdArc::new(|_| {
            MockReply::err(-32601, "unsupported fixture method")
        }))
        .await;
        let conn = CdpConnection::connect(&server.ws_url()).await.unwrap();
        let error = conn
            .call(None, "Fixture.optional", json!({}))
            .await
            .unwrap_err();
        let reply = error
            .downcast_ref::<CdpReplyError>()
            .expect("matched reply");
        assert_eq!(reply.disposition(), CdpFailureDisposition::ReplyFailure);
        assert_eq!(reply.method(), "Fixture.optional");
        assert_eq!(reply.code(), Some(-32601));
        assert_eq!(reply.message(), "unsupported fixture method");
        assert_eq!(
            error.to_string(),
            "CDP Fixture.optional failed (-32601): unsupported fixture method"
        );
        assert!(!conn.is_closed());
    }

    #[test]
    fn remote_rejection_without_numeric_code_remains_typed() {
        let error = anyhow::Error::new(CdpReplyError {
            method: "Fixture.optional".into(),
            code: None,
            message: "fixture rejection".into(),
            disposition: CdpFailureDisposition::ReplyFailure,
            origin: CdpFailureOrigin::Reply,
        });
        assert_eq!(error.downcast_ref::<CdpReplyError>().unwrap().code(), None);
        assert_eq!(
            error.to_string(),
            "CDP Fixture.optional failed: fixture rejection"
        );
    }

    #[tokio::test]
    async fn local_policy_rejection_is_not_a_remote_reply_error() {
        let methods = StdArc::new(StdMutex::new(Vec::new()));
        let received = methods.clone();
        let server = MockCdpServer::start(StdArc::new(move |call| {
            received.lock().unwrap().push(call.method.clone());
            MockReply::ok(json!({}))
        }))
        .await;
        let conn = CdpConnection::connect(&server.ws_url()).await.unwrap();
        conn.restrict_to_existing_profile();
        let error = conn
            .call(None, "Fixture.refused", json!({}))
            .await
            .unwrap_err();
        assert!(error.downcast_ref::<CdpReplyError>().is_none());
        assert!(error
            .to_string()
            .contains("existing-profile CDP policy refused"));
        conn.call(None, "Page.getFrameTree", json!({}))
            .await
            .unwrap();
        assert_eq!(*methods.lock().unwrap(), ["Page.getFrameTree".to_owned()]);
    }

    #[tokio::test]
    async fn stalled_writer_is_bounded_and_retires_the_connection() {
        let server = MockCdpServer::start(StdArc::new(|_| MockReply::ok(json!({})))).await;
        let conn = CdpConnection::connect(&server.ws_url()).await.unwrap();
        let _writer = conn.writer.lock().await;
        let error = tokio::time::timeout(
            CALL_TIMEOUT + Duration::from_secs(2),
            conn.call(None, "Input.insertText", json!({ "text": "once" })),
        )
        .await
        .expect("the command deadline must also cover waiting for the writer")
        .unwrap_err();
        assert!(error.to_string().contains("timed out"));
        assert!(conn.is_closed());
        assert!(conn.demux.pending.lock().unwrap().is_empty());
        assert!(conn.call(None, "Echo.params", json!({})).await.is_err());
    }

    #[tokio::test]
    async fn cancelled_call_removes_pending_and_retires_the_connection() {
        for observation in [false, true] {
            let server = MockCdpServer::start(StdArc::new(|_| MockReply::ok(json!({})))).await;
            let conn = CdpConnection::connect(&server.ws_url()).await.unwrap();
            let _writer = conn.writer.lock().await;
            let mut call = Box::pin(async {
                if observation {
                    conn.call_observation(None, "DOM.getDocument", json!({}))
                        .await
                } else {
                    conn.call(None, "Input.insertText", json!({ "text": "once" }))
                        .await
                }
            });
            tokio::select! {
                _ = &mut call => panic!("call must wait for the held writer"),
                _ = tokio::task::yield_now() => {}
            }
            assert_eq!(conn.demux.pending.lock().unwrap().len(), 1);
            drop(call);
            assert!(conn.is_closed());
            assert!(conn.demux.pending.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn only_a_fully_sent_observation_can_abandon_its_reply() {
        for observation in [false, true] {
            let (received, mut seen) = mpsc::unbounded_channel();
            let server = MockCdpServer::start(StdArc::new(move |call| {
                if call.method == "Fixture.pending" {
                    received.send(()).unwrap();
                    let mut reply = MockReply::ok(json!({}));
                    reply.suppress_response = true;
                    reply
                } else {
                    MockReply::ok(json!({"echoed": call.params.clone()}))
                }
            }))
            .await;
            let conn = StdArc::new(CdpConnection::connect(&server.ws_url()).await.unwrap());
            let active = conn.clone();
            let call = tokio::spawn(async move {
                if observation {
                    active
                        .call_observation(None, "Fixture.pending", json!({}))
                        .await
                } else {
                    active.call(None, "Fixture.pending", json!({})).await
                }
            });
            tokio::time::timeout(CALL_TIMEOUT, seen.recv())
                .await
                .expect("the peer must receive the complete request")
                .expect("the fixture must report the received request");
            assert_eq!(conn.demux.pending.lock().unwrap().len(), 1);
            call.abort();
            assert!(call.await.unwrap_err().is_cancelled());
            assert!(conn.demux.pending.lock().unwrap().is_empty());
            assert_eq!(conn.is_closed(), !observation);
            let next = conn.call(None, "Echo.params", json!({"next": 7})).await;
            if observation {
                assert_eq!(next.unwrap()["echoed"]["next"], 7);
            } else {
                assert!(next.unwrap_err().to_string().contains("socket closed"));
            }
        }
    }

    #[tokio::test]
    async fn claimed_existing_profile_socket_is_generation_owned() {
        let server = MockCdpServer::start(StdArc::new(|_| MockReply::ok(json!({})))).await;
        let url = server.ws_url();
        let pool = CdpPool::new();
        let initial = pool.get(&url).await.unwrap();
        let claimed = pool.claim_existing(&url, 1).await.unwrap();
        assert!(Arc::ptr_eq(&initial, &claimed), "claim must not redial");
        assert_eq!(
            claimed.method_policy(),
            CdpMethodPolicy::ExistingProfile,
            "claiming a personal-profile socket must restrict it in place"
        );
        assert!(pool.get(&url).await.is_err(), "legacy access must refuse");
        assert!(pool.get_existing(&url, 2).await.is_err());
        let reused = pool.get_existing(&url, 1).await.unwrap();
        assert!(Arc::ptr_eq(&claimed, &reused));
        pool.release_existing(&url, 1).await;
        assert!(
            pool.get(&url).await.is_ok(),
            "closing the last holder releases ownership"
        );
    }

    /// Accepts browser-level sockets and counts each handshake, i.e. each
    /// time a real browser would show its remote-debugging consent prompt.
    async fn counting_browser() -> (
        String,
        StdArc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let dials = StdArc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = dials.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let counter = counter.clone();
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                        return;
                    };
                    counter.fetch_add(1, Ordering::SeqCst);
                    while let Some(Ok(_)) = ws.next().await {}
                });
            }
        });
        (
            format!("ws://127.0.0.1:{port}/devtools/browser/shared"),
            dials,
            task,
        )
    }

    #[tokio::test]
    async fn sessions_share_one_browser_socket_and_cannot_close_each_other() {
        let (url, dials, server) = counting_browser().await;
        let pool = CdpPool::new();
        let a = pool.claim_existing(&url, 10).await.unwrap();
        let b = pool.claim_existing(&url, 11).await.unwrap();
        assert!(Arc::ptr_eq(&a, &b), "second session must join, not redial");
        assert_eq!(
            dials.load(Ordering::SeqCst),
            1,
            "one consent for both sessions"
        );
        assert_eq!(pool.shared_socket_holders(&url).await, Some(2));

        // A security close by one session leaves the other session's socket alone.
        pool.release_existing(&url, 10).await;
        assert!(!b.is_closed());
        let still = pool.get_existing(&url, 11).await.unwrap();
        assert!(Arc::ptr_eq(&b, &still));
        assert!(
            pool.get_existing(&url, 10).await.is_err(),
            "a released generation cannot keep using the shared socket"
        );

        // Releasing a generation that never held the socket is a no-op.
        pool.release_existing(&url, 99).await;
        assert_eq!(pool.shared_socket_holders(&url).await, Some(1));
        server.abort();
    }

    #[tokio::test]
    async fn socket_past_its_absolute_bound_is_not_joined() {
        let (url, dials, server) = counting_browser().await;
        let pool = CdpPool::with_shared_socket_absolute_ttl(std::time::Duration::from_millis(50));
        let old = pool.claim_existing(&url, 1).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(pool.get_existing(&url, 1).await.is_err());
        let fresh = pool.claim_existing(&url, 2).await.unwrap();
        assert!(!Arc::ptr_eq(&old, &fresh));
        assert_eq!(dials.load(Ordering::SeqCst), 2);
        server.abort();
    }

    #[tokio::test]
    async fn a_socket_no_holder_keeps_in_use_is_not_joined() {
        struct Retired(u64);
        impl SharedSocketHolders for Retired {
            fn keep_in_use(&self, holders: &HashSet<u64>, _now: Instant) -> bool {
                holders.iter().any(|generation| *generation != self.0)
            }
        }
        let (url, dials, server) = counting_browser().await;
        let pool = CdpPool::with_shared_socket_holders(Arc::new(Retired(1)));
        let retired = pool.claim_existing(&url, 1).await.unwrap();
        let fresh = pool.claim_existing(&url, 2).await.unwrap();
        assert!(!Arc::ptr_eq(&retired, &fresh));
        assert_eq!(dials.load(Ordering::SeqCst), 2);
        let joined = pool.claim_existing(&url, 3).await.unwrap();
        assert!(Arc::ptr_eq(&fresh, &joined), "a holder in use is joined");
        server.abort();
    }

    #[tokio::test]
    async fn a_socket_past_its_absolute_bound_is_not_live() {
        let (url, _dials, server) = counting_browser().await;
        let pool = CdpPool::with_shared_socket_absolute_ttl(std::time::Duration::from_millis(50));
        assert!(!pool.existing_socket_is_live(&url).await, "no socket yet");
        pool.claim_existing(&url, 1).await.unwrap();
        assert!(pool.existing_socket_is_live(&url).await);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!pool.existing_socket_is_live(&url).await);
        server.abort();
    }

    #[tokio::test]
    async fn releasing_the_last_holder_closes_the_socket() {
        let (url, _dials, server) = counting_browser().await;
        let pool = CdpPool::new();
        pool.claim_existing(&url, 1).await.unwrap();
        pool.release_existing(&url, 1).await;
        assert_eq!(pool.shared_socket_holders(&url).await, None);
        assert!(!endpoint_port_is_grant_owned(&url));
        server.abort();
    }

    #[tokio::test]
    async fn reconnect_joins_a_socket_another_session_already_reopened() {
        let (url, dials, server) = counting_browser().await;
        let pool = CdpPool::new();
        let dead = pool.claim_existing(&url, 1).await.unwrap();
        pool.claim_existing(&url, 2).await.unwrap();
        dead.demux.close();

        let reopened = pool.reconnect_existing(&url, 1, 3).await.unwrap();
        let joined = pool.reconnect_existing(&url, 2, 4).await.unwrap();
        assert!(Arc::ptr_eq(&reopened, &joined));
        assert_eq!(
            dials.load(Ordering::SeqCst),
            2,
            "one reconnect dial for both sessions"
        );
        assert_eq!(pool.shared_socket_holders(&url).await, Some(2));
        server.abort();
    }

    #[tokio::test]
    async fn existing_profile_policy_rejects_fingerprint_and_interception_methods() {
        let seen = StdArc::new(StdMutex::new(Vec::<String>::new()));
        let server_seen = seen.clone();
        let server = MockCdpServer::start(StdArc::new(move |call| {
            server_seen.lock().unwrap().push(call.method.clone());
            MockReply::ok(json!({}))
        }))
        .await;
        let conn = CdpConnection::connect(&server.ws_url()).await.unwrap();
        conn.restrict_to_existing_profile();

        for method in [
            "Runtime.enable",
            "Target.setDiscoverTargets",
            "Page.addScriptToEvaluateOnNewDocument",
            "Network.enable",
            "Fetch.enable",
            "Emulation.setUserAgentOverride",
            "Emulation.setTimezoneOverride",
        ] {
            let error = conn.call(None, method, json!({})).await.unwrap_err();
            assert!(
                error.to_string().contains("policy refused"),
                "{method}: {error}"
            );
        }
        assert!(
            seen.lock().unwrap().is_empty(),
            "refused methods must not reach the browser socket"
        );

        conn.call(None, "Target.getTargets", json!({}))
            .await
            .expect("reviewed method remains available");
        assert_eq!(&*seen.lock().unwrap(), &["Target.getTargets"]);
        for (method, params) in [
            (
                "Emulation.setDeviceMetricsOverride",
                json!({"width":320,"height":640,"deviceScaleFactor":1,"mobile":false}),
            ),
            ("Emulation.clearDeviceMetricsOverride", json!({})),
            (
                "Page.getResourceContent",
                json!({"frameId":"main","url":"https://fixture.test/loaded.png"}),
            ),
            ("Page.getResourceTree", json!({})),
        ] {
            conn.call(None, method, params)
                .await
                .expect("effective viewport/pageAssets methods are reviewed");
        }
        conn.call_metadata_observation(
            None,
            CdpMetadataRead::GetProperties,
            json!({"objectId":"fixed-utility-array","ownProperties":true}),
        )
        .await
        .expect("admitted fixed utility metadata read remains available");
        assert_eq!(
            &*seen.lock().unwrap(),
            &[
                "Target.getTargets",
                "Emulation.setDeviceMetricsOverride",
                "Emulation.clearDeviceMetricsOverride",
                "Page.getResourceContent",
                "Page.getResourceTree",
                "Runtime.getProperties"
            ]
        );
    }

    #[tokio::test]
    async fn dropping_a_pool_releases_its_claim_marker() {
        let server = MockCdpServer::start(StdArc::new(|_| MockReply::ok(json!({})))).await;
        let url = server.ws_url();
        {
            let pool = CdpPool::new();
            pool.claim_existing(&url, 1).await.unwrap();
            assert!(endpoint_port_is_grant_owned(&url));
        }
        assert!(!endpoint_port_is_grant_owned(&url));
    }

    #[tokio::test]
    async fn claim_marker_is_reference_counted_across_pools() {
        let server = MockCdpServer::start(StdArc::new(|_| MockReply::ok(json!({})))).await;
        let url = server.ws_url();
        let first = CdpPool::new();
        let second = CdpPool::new();
        first.claim_existing(&url, 1).await.unwrap();
        second.claim_existing(&url, 2).await.unwrap();

        drop(first);
        assert!(endpoint_port_is_grant_owned(&url));
        drop(second);
        assert!(!endpoint_port_is_grant_owned(&url));
    }

    #[tokio::test]
    async fn stalled_reconnect_does_not_block_generation_release() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (first, _) = listener.accept().await.unwrap();
            let _first_ws = tokio_tungstenite::accept_async(first).await.unwrap();
            let (_stalled_reconnect, _) = listener.accept().await.unwrap();
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
        });
        let url = format!("ws://127.0.0.1:{port}/devtools/browser/reconnect");
        let pool = CdpPool::new();
        let claimed = pool.claim_existing(&url, 1).await.unwrap();
        claimed.demux.close();

        let mut reconnect = Box::pin(pool.reconnect_existing(&url, 1, 2));
        tokio::select! {
            _ = &mut reconnect => panic!("reconnect unexpectedly completed"),
            _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {}
        }
        tokio::time::timeout(
            std::time::Duration::from_millis(500),
            pool.release_existing(&url, 1),
        )
        .await
        .expect("grant release must not wait for the reconnect handshake");
        drop(reconnect);
        server.abort();
    }

    #[tokio::test]
    async fn cdp_error_codes_are_preserved_in_the_message() {
        let server = MockCdpServer::start(StdArc::new(|_| {
            MockReply::method_not_found("Target.setAutoAttach")
        }))
        .await;
        let conn = CdpConnection::connect(&server.ws_url()).await.unwrap();
        let err = conn
            .call(Some("sess-1"), "Target.setAutoAttach", json!({}))
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("(-32601)"), "{msg}");
        assert!(msg.contains("Target.setAutoAttach"), "{msg}");
    }

    #[tokio::test]
    async fn events_emitted_before_a_reply_are_drainable_after_the_call() {
        let server = MockCdpServer::start(StdArc::new(|call| {
            if call.method == "Emitter.go" {
                MockReply::ok(json!({})).with_events(vec![
                    MockEvent {
                        method: "Thing.happened".into(),
                        session_id: None,
                        params: json!({ "n": 1 }),
                    },
                    MockEvent {
                        method: "Thing.happened".into(),
                        session_id: Some("child-sess".into()),
                        params: json!({ "n": 2 }),
                    },
                ])
            } else {
                MockReply::ok(json!({}))
            }
        }))
        .await;
        let conn = CdpConnection::connect(&server.ws_url()).await.unwrap();
        let mut events = conn.subscribe();
        conn.call(None, "Emitter.go", json!({})).await.unwrap();

        // The demux guarantees pre-reply events are queued: no awaiting.
        let first = events.try_recv().expect("first event queued");
        assert_eq!(first.method, "Thing.happened");
        assert_eq!(first.session_id, None);
        assert_eq!(first.params["n"], 1);
        let second = events.try_recv().expect("second event queued");
        assert_eq!(second.session_id.as_deref(), Some("child-sess"));
        assert_eq!(second.params["n"], 2);
        assert!(events.try_recv().is_err(), "no phantom events");
    }

    #[tokio::test]
    async fn javascript_dialog_journal_is_bounded_and_generation_checked() {
        let server = MockCdpServer::start(StdArc::new(|call| match call.method.as_str() {
            "Dialog.open" => MockReply::ok(json!({})).with_events(vec![MockEvent {
                method: "Page.javascriptDialogOpening".into(),
                session_id: call.session_id.clone(),
                params: json!({
                    "type": "prompt",
                    "message": "private dialog text",
                    "url": "https://private.example"
                }),
            }]),
            "Dialog.close" => MockReply::ok(json!({})).with_events(vec![MockEvent {
                method: "Page.javascriptDialogClosed".into(),
                session_id: call.session_id.clone(),
                params: json!({}),
            }]),
            _ => MockReply::ok(json!({})),
        }))
        .await;
        let conn = CdpConnection::connect(&server.ws_url()).await.unwrap();
        conn.register_dialog_session("tab-session-a", "page-target");
        conn.call(Some("tab-session-a"), "Dialog.open", json!({}))
            .await
            .unwrap();
        let dialog = conn.dialog_state("page-target").expect("dialog journaled");
        assert_eq!(dialog.kind, "prompt");
        assert_eq!(dialog.session_id, "tab-session-a");
        assert!(!format!("{dialog:?}").contains("private"));
        conn.call(Some("tab-session-a"), "Dialog.close", json!({}))
            .await
            .unwrap();
        assert!(conn.dialog_state("page-target").is_none());
    }

    #[tokio::test]
    async fn a_detached_session_stops_holding_its_media_override() {
        let server = MockCdpServer::start(StdArc::new(|call| match call.method.as_str() {
            "Target.detachFromTarget" => MockReply::ok(json!({})).with_events(vec![MockEvent {
                method: "Target.detachedFromTarget".into(),
                session_id: None,
                params: json!({ "sessionId": call.params["sessionId"], "targetId": "page-target" }),
            }]),
            _ => MockReply::ok(json!({})),
        }))
        .await;
        let conn = CdpConnection::connect(&server.ws_url()).await.unwrap();
        conn.set_media_override_session("page-target", "tab-session-a");
        conn.set_media_override_session("other-target", "tab-session-b");
        conn.call(
            None,
            "Target.detachFromTarget",
            json!({ "sessionId": "tab-session-a" }),
        )
        .await
        .unwrap();
        assert_eq!(conn.media_override_session("page-target"), None);
        assert_eq!(
            conn.media_override_session("other-target").as_deref(),
            Some("tab-session-b")
        );
        // A stale clear leaves a newer holder in place.
        conn.set_media_override_session("page-target", "tab-session-c");
        conn.clear_media_override_session("page-target", "tab-session-a");
        assert_eq!(
            conn.media_override_session("page-target").as_deref(),
            Some("tab-session-c")
        );
    }

    #[tokio::test]
    async fn a_detached_dialog_session_marks_its_dialog_unresolvable() {
        let server = MockCdpServer::start(StdArc::new(|call| match call.method.as_str() {
            "Dialog.open" => MockReply::ok(json!({})).with_events(vec![MockEvent {
                method: "Page.javascriptDialogOpening".into(),
                session_id: call.session_id.clone(),
                params: json!({ "type": "alert" }),
            }]),
            "Target.detachFromTarget" => MockReply::ok(json!({})).with_events(vec![MockEvent {
                method: "Target.detachedFromTarget".into(),
                session_id: None,
                params: json!({ "sessionId": call.params["sessionId"], "targetId": "page-target" }),
            }]),
            "Dialog.close" => MockReply::ok(json!({})).with_events(vec![MockEvent {
                method: "Page.javascriptDialogClosed".into(),
                session_id: call.session_id.clone(),
                params: json!({}),
            }]),
            _ => MockReply::ok(json!({})),
        }))
        .await;
        let conn = CdpConnection::connect(&server.ws_url()).await.unwrap();
        conn.register_dialog_session("tab-session-a", "page-target");
        conn.call(Some("tab-session-a"), "Dialog.open", json!({}))
            .await
            .unwrap();
        assert!(conn.dialog_state("page-target").is_some());
        conn.call(
            None,
            "Target.detachFromTarget",
            json!({ "sessionId": "tab-session-a" }),
        )
        .await
        .unwrap();
        // The page is still blocked, so the record stays, marked unresolvable.
        let dialog = conn.dialog_state("page-target").expect("dialog kept");
        assert!(dialog.detached);
        assert!(!conn.has_dialog_session("page-target"));
        // A new subscriber's close event clears it.
        conn.register_dialog_session("tab-session-b", "page-target");
        conn.call(Some("tab-session-b"), "Dialog.close", json!({}))
            .await
            .unwrap();
        assert!(conn.dialog_state("page-target").is_none());
    }

    #[tokio::test]
    async fn out_of_order_replies_route_to_the_right_callers() {
        // Raw server: read two requests, reply to the SECOND first.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut ids = Vec::new();
            while ids.len() < 2 {
                if let Some(Ok(Message::Text(text))) = ws.next().await {
                    let v: Value = serde_json::from_str(&text).unwrap();
                    ids.push(v["id"].as_u64().unwrap());
                }
            }
            for id in ids.iter().rev() {
                let reply = json!({ "id": id, "result": { "for_id": id } });
                ws.send(Message::Text(reply.to_string().into()))
                    .await
                    .unwrap();
            }
        });

        let conn = CdpConnection::connect(&format!("ws://127.0.0.1:{port}/devtools/browser/x"))
            .await
            .unwrap();
        let (a, b) = tokio::join!(
            conn.call(None, "First.call", json!({})),
            conn.call(None, "Second.call", json!({})),
        );
        let (a, b) = (a.unwrap(), b.unwrap());
        assert_ne!(a["for_id"], b["for_id"]);
        assert_eq!(a["for_id"], 1, "first call gets the id-1 payload");
        assert_eq!(b["for_id"], 2, "second call gets the id-2 payload");
    }

    #[tokio::test]
    async fn oversized_cdp_frame_is_rejected_before_reading_its_payload() {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = ws.next().await;
            // Advertise a frame above the bound, without allocating or sending
            // its payload. The reader must reject the header, not await 64 MiB.
            let mut header = vec![0x81, 127];
            header.extend_from_slice(&((64_u64 * 1024 * 1024) + 1).to_be_bytes());
            ws.get_mut().write_all(&header).await.unwrap();
            let _ = ws.next().await;
        });
        let conn = CdpConnection::connect(&format!("ws://127.0.0.1:{port}/devtools/browser/limit"))
            .await
            .unwrap();
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            conn.call(None, "DOM.getDocument", json!({})),
        )
        .await
        .expect("an oversized header must not wait for its payload")
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "CDP socket closed during DOM.getDocument"
        );
        assert!(conn.is_closed());
        server.abort();
    }

    #[tokio::test]
    async fn fragmented_cdp_message_keeps_the_aggregate_size_bound() {
        use tokio_tungstenite::tungstenite::protocol::frame::{
            coding::{Data, OpCode},
            Frame,
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = ws.next().await;
            // Each frame fits, but the complete message exceeds 64 MiB.
            for (opcode, size, final_frame) in [
                (Data::Text, 32 * 1024 * 1024, false),
                (Data::Continue, 32 * 1024 * 1024 + 1, true),
            ] {
                let frame = Frame::message(vec![b' '; size], OpCode::Data(opcode), final_frame);
                if ws.send(Message::Frame(frame)).await.is_err() {
                    return;
                }
            }
            // Keep the peer open: EOF must not substitute for size rejection.
            let _ = ws.next().await;
        });
        let conn = CdpConnection::connect(&format!("ws://127.0.0.1:{port}/devtools/browser/limit"))
            .await
            .unwrap();
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            conn.call(None, "DOM.getDocument", json!({})),
        )
        .await
        .expect("an oversized fragmented message must be rejected")
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "CDP socket closed during DOM.getDocument"
        );
        assert!(conn.is_closed());
        server.abort();
    }

    #[tokio::test]
    async fn socket_close_fails_pending_calls_and_marks_the_connection() {
        // Raw server: accept, read one request, close without replying.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = ws.next().await;
            let _ = ws.close(None).await;
        });

        let conn = CdpConnection::connect(&format!("ws://127.0.0.1:{port}/devtools/browser/x"))
            .await
            .unwrap();
        let err = conn
            .call(None, "Never.replies", json!({}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("closed"), "{err}");
        assert!(conn.is_closed());
        let err = conn.call(None, "After.close", json!({})).await.unwrap_err();
        assert!(err.to_string().contains("closed"), "{err}");
    }

    #[tokio::test]
    async fn pool_replaces_closed_connections() {
        let server = MockCdpServer::start(StdArc::new(|_| MockReply::ok(json!({})))).await;
        let url = server.ws_url();
        let pool = CdpPool::new();
        let first = pool.get(&url).await.unwrap();
        first.demux.close(); // simulate a dead socket
        let second = pool.get(&url).await.unwrap();
        assert!(
            !StdArc::ptr_eq(&first, &second),
            "pool must redial a closed connection"
        );
        second.call(None, "Ping.pong", json!({})).await.unwrap();
    }

    /// Live check against a real Chrome whose remote debugging was allowed in
    /// `chrome://inspect/#remote-debugging`. Chrome shows its "Allow remote
    /// debugging?" prompt for the first socket; a person (or the driver's
    /// consent adapter) must accept it within the connect timeout. Every later
    /// session must reuse that socket without a second prompt.
    ///
    /// CUA_E2E_CHROME_DEVTOOLS_ACTIVE_PORT=<user-data-dir>/DevToolsActivePort \
    ///   cargo test -p cua-driver-core --lib real_chrome -- --ignored --nocapture
    #[tokio::test]
    #[ignore = "needs a disposable Chrome with remote debugging allowed and a person to accept one prompt"]
    async fn real_chrome_sessions_share_one_consented_socket() {
        let Some(path) = std::env::var_os("CUA_E2E_CHROME_DEVTOOLS_ACTIVE_PORT") else {
            return;
        };
        let active = std::fs::read_to_string(path).unwrap();
        let mut lines = active.lines();
        let port = lines.next().unwrap().trim();
        let browser_path = lines.next().unwrap().trim();
        let url = format!("ws://127.0.0.1:{port}{browser_path}");
        let pool = CdpPool::new();
        let started = std::time::Instant::now();
        let log = |step: &str| eprintln!("[{:>7.3}s] {step}", started.elapsed().as_secs_f64());

        log("session A: claim (Chrome prompts for this first socket)");
        let a = pool.claim_existing(&url, 1).await.unwrap();
        log("session A: socket open");

        let page = |conn: Arc<CdpConnection>| async move {
            let targets = conn
                .call(None, "Target.getTargets", json!({}))
                .await
                .unwrap();
            targets["targetInfos"]
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["type"] == "page")
                .map(|t| t["targetId"].as_str().unwrap().to_owned())
                .unwrap()
        };
        let attach_and_eval = |conn: Arc<CdpConnection>, target: String| async move {
            let attached = conn
                .call(
                    None,
                    "Target.attachToTarget",
                    json!({ "targetId": target, "flatten": true }),
                )
                .await
                .unwrap();
            let session = attached["sessionId"].as_str().unwrap().to_owned();
            let value = conn
                .call(
                    Some(&session),
                    "Runtime.evaluate",
                    json!({ "expression": "1 + 1", "returnByValue": true }),
                )
                .await
                .unwrap();
            assert_eq!(value["result"]["value"], 2);
            session
        };
        let target = page(a.clone()).await;
        let session_a = attach_and_eval(a.clone(), target.clone()).await;

        let t = std::time::Instant::now();
        let b = pool.claim_existing(&url, 2).await.unwrap();
        log("session B: claimed");
        assert!(
            Arc::ptr_eq(&a, &b),
            "session B must reuse the consented socket"
        );
        assert!(
            t.elapsed() < std::time::Duration::from_millis(500),
            "no consent wait"
        );
        let session_b = attach_and_eval(b.clone(), target.clone()).await;
        assert_ne!(
            session_a, session_b,
            "each session gets its own flattened CDP session"
        );

        pool.release_existing(&url, 1).await;
        log("session A: ended");
        let b = pool.get_existing(&url, 2).await.unwrap();
        attach_and_eval(b, target.clone()).await;
        log("session B: still working after A ended");

        // Session B ends: its parked grant keeps holding generation 2.
        log("session B: ended (socket parked)");
        let t = std::time::Instant::now();
        let c = pool.claim_existing(&url, 3).await.unwrap();
        assert!(
            Arc::ptr_eq(&a, &c),
            "a later session must reuse the parked socket"
        );
        assert!(
            t.elapsed() < std::time::Duration::from_millis(500),
            "no consent wait"
        );
        attach_and_eval(c, target).await;
        log("session C: working on the parked socket without a prompt");
        pool.release_existing(&url, 2).await;
        pool.release_existing(&url, 3).await;
        log("session C: ended; socket closed");
    }

    #[test]
    fn chrome_json_id_uses_only_the_original_numeric_correlation_field() {
        assert_eq!(
            chrome_json_reply_id(r#"{"id":7,"result":{"description":"\ud800"}}"#),
            Some(7)
        );
        assert_eq!(
            chrome_json_reply_id(r#"{"id":1,"id":7,"result":null}"#),
            Some(7)
        );
        for input in [
            r#"{"id":"7"}"#,
            r#"{"id":7.0}"#,
            r#"{"id":-0}"#,
            r#"{"id":null}"#,
            r#"[7]"#,
            r#"{"id":7,"result":"\ud800\!"}"#,
        ] {
            assert_eq!(chrome_json_reply_id(input), None, "{input}");
        }
    }

    #[test]
    fn raw_metadata_result_does_not_settle_a_neighbor_or_accept_page_disposition() {
        let demux = Demux::new(None);
        let (sent, mut received) = oneshot::channel();
        let (neighbor, mut waiting) = oneshot::channel();
        demux.pending.lock().unwrap().insert(
            1,
            PendingReply {
                sender: sent,
                representation: ReplyRepresentation::MetadataJson,
            },
        );
        demux.pending.lock().unwrap().insert(
            2,
            PendingReply {
                sender: neighbor,
                representation: ReplyRepresentation::Value,
            },
        );
        route_json_text(
            r#"{"id":1,"result":{"node":{"backendNodeId":17,"attributes":["title","\ud800"]}},"disposition":"not_dispatched"}"#,
            &demux,
            CdpFailureDisposition::ExtensionEffectUnknown,
        );
        let CallOutcome::Result(ReplyPayload::MetadataJson(json)) = received.try_recv().unwrap()
        else {
            panic!("the original metadata pending entry must receive its raw result");
        };
        assert_eq!(
            json,
            r#"{"node":{"backendNodeId":17,"attributes":["title","\ud800"]}}"#
        );
        assert!(serde_json::from_str::<Value>(&json).is_err());
        assert!(matches!(
            waiting.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert_eq!(demux.pending.lock().unwrap().len(), 1);
        assert!(!demux.closed.load(Ordering::SeqCst));
    }

    #[test]
    fn raw_metadata_error_presence_keeps_the_trusted_failure_disposition() {
        let demux = Demux::new(None);
        let (sent, mut received) = oneshot::channel();
        demux.pending.lock().unwrap().insert(
            1,
            PendingReply {
                sender: sent,
                representation: ReplyRepresentation::MetadataJson,
            },
        );
        route_json_text(
            r#"{"id":1,"error":null,"result":null,"disposition":"not_dispatched"}"#,
            &demux,
            CdpFailureDisposition::ExtensionEffectUnknown,
        );
        let CallOutcome::Error {
            code,
            message,
            disposition,
        } = received.try_recv().unwrap()
        else {
            panic!("an explicitly present error is not a metadata success or local refusal");
        };
        assert_eq!(code, None);
        assert_eq!(message, "unknown CDP error");
        assert_eq!(disposition, CdpFailureDisposition::ExtensionEffectUnknown);
        assert!(demux.pending.lock().unwrap().is_empty());
    }

    #[test]
    fn attached_target_raw_title_keeps_lifecycle_identity_and_event_order() {
        let demux = Demux::new(None);
        let (send, mut events) = mpsc::unbounded_channel();
        demux.subscribers.lock().unwrap().push(send);
        route_json_text(
            r#"{"method":"Page.loadEventFired","params":{"timestamp":1}}"#,
            &demux,
            CdpFailureDisposition::ReplyFailure,
        );
        let scalar_params = r#"{"sessionId":"scalar-child","targetInfo":{"targetId":"scalar-target","type":"iframe","title":"Normal","url":"https://fixture.test/"}}"#;
        route_json_text(
            &format!(
                r#"{{"method":"Target.attachedToTarget","sessionId":"parent-session","params":{scalar_params}}}"#
            ),
            &demux,
            CdpFailureDisposition::ReplyFailure,
        );
        let params = r#"{"sessionId":"child-session","targetInfo":{"targetId":"child-target","type":"iframe","title":"\ud800","url":"https://fixture.test/"},"waitingForDebugger":false}"#;
        let attached = format!(
            r#"{{"method":"Target.attachedToTarget","sessionId":"parent-session","sourceTargetId":"actual-debuggee","params":{params}}}"#
        );
        route_json_text(&attached, &demux, CdpFailureDisposition::ReplyFailure);
        route_json_text(
            r#"{"method":"Target.detachedFromTarget","sessionId":"parent-session","params":{"sessionId":"child-session"}}"#,
            &demux,
            CdpFailureDisposition::ReplyFailure,
        );
        let before = events.try_recv().unwrap();
        assert_eq!(before.method, "Page.loadEventFired");
        assert_eq!(before.params_json, None);
        let scalar = events.try_recv().unwrap();
        assert_eq!(scalar.method, "Target.attachedToTarget");
        assert_eq!(scalar.params["targetInfo"]["title"], "Normal");
        assert!(scalar.params["targetInfo"].get("titleJson").is_none());
        assert_eq!(scalar.params_json.as_deref(), Some(scalar_params));
        let actual = events.try_recv().unwrap();
        assert_eq!(actual.method, "Target.attachedToTarget");
        assert_eq!(actual.session_id.as_deref(), Some("parent-session"));
        assert_eq!(actual.source_target_id.as_deref(), Some("actual-debuggee"));
        assert_eq!(actual.params["sessionId"], "child-session");
        assert_eq!(actual.params["targetInfo"]["targetId"], "child-target");
        assert_eq!(actual.params["targetInfo"]["type"], "iframe");
        assert_eq!(actual.params["targetInfo"]["titleJson"], r#""\ud800""#);
        assert_eq!(actual.params_json.as_deref(), Some(params));
        assert!(serde_json::from_str::<Value>(actual.params_json.as_deref().unwrap()).is_err());
        let after = events.try_recv().unwrap();
        assert_eq!(after.method, "Target.detachedFromTarget");
        assert_eq!(after.params["sessionId"], "child-session");
        assert_eq!(after.params_json, None);
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn real_reader_delivers_metadata_utf16_and_fails_undecodable_legacy_value() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut ids = HashMap::new();
            while ids.len() != 3 {
                let Some(Ok(Message::Text(text))) = ws.next().await else {
                    panic!("expected three actual requests")
                };
                let value: Value = serde_json::from_str(&text).unwrap();
                ids.insert(
                    value["method"].as_str().unwrap().to_owned(),
                    value["id"].as_u64().unwrap(),
                );
            }
            let legacy = ids["Fixture.legacy"];
            let metadata = ids["DOM.describeNode"];
            let barrier = ids["Fixture.barrier"];
            ws.send(Message::Text(
                format!(r#"{{"id":{legacy},"result":{{"title":"\udc00"}}}}"#).into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                format!(r#"{{"id":{metadata},"result":{{"node":{{"backendNodeId":17,"attributes":["title","\ud800"]}}}}}}"#).into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                json!({"id":barrier,"result":{"earlierFramesRead":true}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        });
        let connection =
            CdpConnection::connect(&format!("ws://127.0.0.1:{port}/devtools/browser/utf16"))
                .await
                .unwrap();
        let (legacy, metadata, barrier) = tokio::join!(
            connection.call_observation(None, "Fixture.legacy", json!({})),
            connection.call_metadata(None, CdpMetadataRead::DescribeNode, json!({})),
            connection.call_observation(None, "Fixture.barrier", json!({})),
        );
        let err = legacy.expect_err("undecodable legacy Value frame must fail fast");
        assert!(
            err.to_string().contains("could not be decoded"),
            "unexpected error: {err:#}"
        );
        assert!(metadata.unwrap().contains(r#"\ud800"#));
        assert_eq!(barrier.unwrap()["earlierFramesRead"], json!(true));
        server.await.unwrap();
    }
}

#[cfg(test)]
mod extension_transport_tests {
    use super::*;
    use serde_json::json;
    use std::future::Future;

    struct ExtensionPeer {
        commands: mpsc::Receiver<ExtensionCdpCommand>,
        inbound: mpsc::Sender<ExtensionCdpInbound>,
        closed: oneshot::Receiver<()>,
    }

    fn extension_connection(capacity: usize) -> (CdpConnection, ExtensionPeer) {
        let (outbound, commands) = mpsc::channel(capacity);
        let (inbound, incoming) = mpsc::channel(128);
        let (close, closed) = oneshot::channel();
        (
            CdpConnection::from_extension_channels(outbound, incoming, close),
            ExtensionPeer {
                commands,
                inbound,
                closed,
            },
        )
    }

    async fn bounded<T>(future: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(1), future)
            .await
            .expect("hermetic channel operation must complete")
    }

    async fn next_command(peer: &mut ExtensionPeer) -> Value {
        bounded(peer.commands.recv())
            .await
            .expect("extension command")
            .into_dispatch_if_live()
            .expect("live transport may dispatch queued command")
            .message
    }

    async fn reply(peer: &ExtensionPeer, message: Value) {
        peer.inbound
            .send(ExtensionCdpInbound::ChromeMessage(message))
            .await
            .expect("live inbound bridge");
    }

    #[tokio::test]
    async fn raw_chrome_json_cannot_forge_failure_disposition() {
        let (connection, mut peer) = extension_connection(4);
        let connection = Arc::new(connection);
        let call = {
            let connection = connection.clone();
            tokio::spawn(async move { connection.call(None, "Runtime.evaluate", json!({})).await })
        };
        let sent = next_command(&mut peer).await;
        reply(&peer,json!({"id":sent["id"],"disposition":"nativeEffectUnknown","nativeEffectUnknown":true,"error":{"code":1,"message":"raw unchanged error","disposition":"notDispatched"}})).await;
        let error = bounded(call).await.unwrap().unwrap_err();
        let typed = error.downcast_ref::<CdpReplyError>().unwrap();
        assert_eq!(typed.disposition(), CdpFailureDisposition::ReplyFailure);
        assert_eq!(typed.code(), Some(1));
        assert_eq!(typed.message(), "raw unchanged error");
    }

    #[tokio::test]
    async fn extension_event_preceding_reply_is_queued_before_call_completes() {
        let (connection, mut peer) = extension_connection(4);
        let connection = Arc::new(connection);
        let mut events = connection.subscribe();
        let call = {
            let connection = connection.clone();
            tokio::spawn(async move {
                connection
                    .call(Some("owned-child"), "Runtime.enable", json!({}))
                    .await
            })
        };
        let sent = next_command(&mut peer).await;
        assert_eq!(sent["method"], "Runtime.enable");
        assert_eq!(sent["sessionId"], "owned-child");
        reply(
            &peer,
            json!({"method":"Runtime.executionContextCreated", "sessionId":"owned-child", "params":{"context":{"id":27}}}),
        )
        .await;
        reply(&peer, json!({"id":sent["id"], "result":{"enabled":true}})).await;
        assert_eq!(
            bounded(call).await.unwrap().unwrap(),
            json!({"enabled":true})
        );
        let event = events
            .try_recv()
            .expect("event is queued before reply completion");
        assert_eq!(event.method, "Runtime.executionContextCreated");
        assert_eq!(event.session_id.as_deref(), Some("owned-child"));
        assert_eq!(event.params["context"]["id"], 27);
        assert!(!connection.is_closed());
    }

    #[tokio::test]
    async fn extension_out_of_order_replies_reuse_existing_id_routing() {
        let (connection, mut peer) = extension_connection(4);
        let connection = Arc::new(connection);
        let first = {
            let connection = connection.clone();
            tokio::spawn(async move { connection.call(None, "Runtime.first", json!({})).await })
        };
        let first_sent = next_command(&mut peer).await;
        let second = {
            let connection = connection.clone();
            tokio::spawn(async move { connection.call(None, "Runtime.second", json!({})).await })
        };
        let second_sent = next_command(&mut peer).await;
        assert_ne!(first_sent["id"], second_sent["id"]);
        reply(&peer, json!({"id":second_sent["id"], "result":{"which":2}})).await;
        reply(&peer, json!({"id":first_sent["id"], "result":{"which":1}})).await;
        assert_eq!(bounded(first).await.unwrap().unwrap(), json!({"which":1}));
        assert_eq!(bounded(second).await.unwrap().unwrap(), json!({"which":2}));
    }

    #[tokio::test]
    async fn matched_chrome_error_keeps_actual_reply_classification() {
        let (connection, mut peer) = extension_connection(4);
        let connection = Arc::new(connection);
        let call = {
            let connection = connection.clone();
            tokio::spawn(async move { connection.call(None, "Runtime.evaluate", json!({})).await })
        };
        let sent = next_command(&mut peer).await;
        reply(
            &peer,
            json!({"id":sent["id"], "error":{"message":"Chrome rejected this fixture command"}}),
        )
        .await;
        let error = bounded(call).await.unwrap().unwrap_err();
        let remote = error
            .downcast_ref::<CdpReplyError>()
            .expect("exact Chrome error reply remains typed");
        assert_eq!(remote.method(), "Runtime.evaluate");
        assert_eq!(remote.code(), None);
        assert_eq!(remote.message(), "Chrome rejected this fixture command");
        assert!(!connection.is_closed());
    }

    #[tokio::test]
    async fn broker_failure_is_not_a_chrome_rejection_and_closes_the_bridge() {
        let (connection, mut peer) = extension_connection(4);
        let connection = Arc::new(connection);
        let call = {
            let connection = connection.clone();
            tokio::spawn(async move {
                connection
                    .call(None, "Input.insertText", json!({"text":"once"}))
                    .await
            })
        };
        let _sent = next_command(&mut peer).await;
        peer.inbound
            .send(ExtensionCdpInbound::TransportFailure(
                "extension generation ended".into(),
            ))
            .await
            .unwrap();
        let error = bounded(call).await.unwrap().unwrap_err();
        assert!(error.downcast_ref::<CdpReplyError>().is_none());
        assert_eq!(
            error.to_string(),
            "CDP transport failed during Input.insertText: extension generation ended"
        );
        assert!(connection.is_closed());
        bounded(peer.closed)
            .await
            .expect("connection fences bridge on broker failure");
        assert!(matches!(
            peer.commands.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn extension_eof_fails_pending_call_without_retry_or_remote_error() {
        let (connection, mut peer) = extension_connection(4);
        let connection = Arc::new(connection);
        let call = {
            let connection = connection.clone();
            tokio::spawn(async move {
                connection
                    .call(
                        None,
                        "Input.dispatchMouseEvent",
                        json!({"type":"mousePressed"}),
                    )
                    .await
            })
        };
        let sent = next_command(&mut peer).await;
        assert_eq!(sent["method"], "Input.dispatchMouseEvent");
        drop(peer.inbound);
        let error = bounded(call).await.unwrap().unwrap_err();
        assert!(error.downcast_ref::<CdpReplyError>().is_none());
        assert_eq!(
            error.to_string(),
            "CDP socket closed during Input.dispatchMouseEvent"
        );
        assert!(connection.is_closed());
        bounded(peer.closed)
            .await
            .expect("EOF fences outbound bridge");
        assert!(matches!(
            peer.commands.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn cancelled_mutation_fences_queued_unsent_command_and_signals_close() {
        let (connection, mut peer) = extension_connection(1);
        {
            let call = connection.call(None, "Input.insertText", json!({"text":"once"}));
            tokio::pin!(call);
            assert!(futures_util::poll!(call.as_mut()).is_pending());
        }
        assert!(connection.is_closed());
        let queued = bounded(peer.commands.recv())
            .await
            .expect("accepted queue item");
        assert!(
            queued.into_dispatch_if_live().is_none(),
            "cancelled mutation must not leave dispatchable queued work"
        );
        bounded(peer.closed)
            .await
            .expect("mutation cancellation closes extension claim route");
        assert!(matches!(
            peer.commands.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn cancelled_sent_observation_drops_late_reply_and_keeps_connection_live() {
        let (connection, mut peer) = extension_connection(2);
        {
            let call = connection.call_observation(None, "Page.getLayoutMetrics", json!({}));
            tokio::pin!(call);
            assert!(futures_util::poll!(call.as_mut()).is_pending());
        }
        assert!(!connection.is_closed());
        let abandoned = next_command(&mut peer).await;
        reply(&peer, json!({"id":abandoned["id"], "result":{"old":true}})).await;
        let connection = Arc::new(connection);
        let call = {
            let connection = connection.clone();
            tokio::spawn(async move { connection.call(None, "Page.enable", json!({})).await })
        };
        let sent = next_command(&mut peer).await;
        reply(&peer, json!({"id":sent["id"], "result":{"current":true}})).await;
        assert_eq!(
            bounded(call).await.unwrap().unwrap(),
            json!({"current":true})
        );
        assert!(!connection.is_closed());
        assert!(matches!(
            peer.closed.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn cancelling_observation_while_its_send_is_blocked_fences_old_queue() {
        let (connection, mut peer) = extension_connection(1);
        {
            let first = connection.call_observation(None, "Page.getLayoutMetrics", json!({}));
            tokio::pin!(first);
            assert!(futures_util::poll!(first.as_mut()).is_pending());
        }
        assert!(
            !connection.is_closed(),
            "first observation was wholly queued"
        );
        {
            let blocked = connection.call_observation(None, "DOM.getDocument", json!({}));
            tokio::pin!(blocked);
            assert!(futures_util::poll!(blocked.as_mut()).is_pending());
        }
        assert!(
            connection.is_closed(),
            "abandoning incomplete send must fence the route"
        );
        let queued = bounded(peer.commands.recv()).await.unwrap();
        assert!(queued.into_dispatch_if_live().is_none());
        bounded(peer.closed).await.unwrap();
        assert!(matches!(
            peer.commands.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn dropping_connection_invalidates_held_unsent_command() {
        let (connection, mut peer) = extension_connection(1);
        {
            let observation = connection.call_observation(None, "DOM.getDocument", json!({}));
            tokio::pin!(observation);
            assert!(futures_util::poll!(observation.as_mut()).is_pending());
        }
        let queued = bounded(peer.commands.recv()).await.unwrap();
        drop(connection);
        assert!(queued.into_dispatch_if_live().is_none());
        bounded(peer.closed).await.unwrap();
    }

    #[tokio::test]
    async fn extension_pending_bound_survives_draining_the_outbound_queue() {
        let (connection, mut peer) = extension_connection(64);
        let connection = Arc::new(connection);
        let mut calls = tokio::task::JoinSet::new();
        let mut sent = Vec::new();
        for _ in 0..64 {
            let connection = connection.clone();
            // Tokio may cooperatively yield before queueing even with capacity.
            // Keep callers scheduled and observe admission through actual output.
            calls.spawn(async move { connection.call(None, "Runtime.evaluate", json!({})).await });
            sent.push(next_command(&mut peer).await);
        }
        let (attempted, attempt_observed) = oneshot::channel();
        let excess = {
            let connection = connection.clone();
            tokio::spawn(async move {
                let call = connection.call(None, "Runtime.evaluate", json!({}));
                tokio::pin!(call);
                assert!(futures_util::poll!(call.as_mut()).is_pending());
                attempted.send(()).expect("test observes the 65th attempt");
                call.await
            })
        };
        bounded(attempt_observed)
            .await
            .expect("65th caller was polled");
        assert!(
            matches!(
                peer.commands.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ),
            "65th call must await a reply slot even though queue drained"
        );
        reply(
            &peer,
            json!({"id":sent[0]["id"], "result":{"released":true}}),
        )
        .await;
        assert_eq!(
            bounded(calls.join_next()).await.unwrap().unwrap().unwrap(),
            json!({"released":true})
        );
        let excess_sent = next_command(&mut peer).await;
        assert_eq!(excess_sent["id"], 65);
        reply(
            &peer,
            json!({"id":excess_sent["id"], "result":{"excess":true}}),
        )
        .await;
        assert_eq!(
            bounded(excess).await.unwrap().unwrap(),
            json!({"excess":true})
        );
        for command in &sent[1..] {
            reply(&peer, json!({"id":command["id"], "result":{}})).await;
        }
        for _ in 1..64 {
            assert_eq!(
                bounded(calls.join_next()).await.unwrap().unwrap().unwrap(),
                json!({})
            );
        }
        assert!(!connection.is_closed());
    }

    #[tokio::test]
    async fn request_matched_local_refusal_keeps_unrelated_call_and_connection_live() {
        let (connection, mut peer) = extension_connection(4);
        let connection = Arc::new(connection);
        let refused = {
            let connection = connection.clone();
            tokio::spawn(async move {
                connection
                    .call(None, "Browser.getWindowBounds", json!({}))
                    .await
            })
        };
        let refused_sent = next_command(&mut peer).await;
        let healthy = {
            let connection = connection.clone();
            tokio::spawn(async move { connection.call(None, "Page.enable", json!({})).await })
        };
        let healthy_sent = next_command(&mut peer).await;
        peer.inbound
            .send(ExtensionCdpInbound::LocalRejected {
                id: 999,
                code: "unsupported".into(),
                message: "stale unmatched reply".into(),
            })
            .await
            .unwrap();
        peer.inbound
            .send(ExtensionCdpInbound::LocalRejected {
                id: refused_sent["id"].as_u64().unwrap(),
                code: "unsupported".into(),
                message: "Browser domain is unavailable through chrome.debugger".into(),
            })
            .await
            .unwrap();
        reply(
            &peer,
            json!({"id":healthy_sent["id"], "result":{"enabled":true}}),
        )
        .await;
        let error = bounded(refused).await.unwrap().unwrap_err();
        assert!(error.downcast_ref::<CdpReplyError>().is_none());
        assert_eq!(
            error
                .downcast_ref::<ExtensionCdpRefusal>()
                .unwrap()
                .disposition(),
            CdpFailureDisposition::NotDispatched
        );
        let refusal = error
            .downcast_ref::<ExtensionCdpRefusal>()
            .expect("known local refusal retains separate provenance");
        assert_eq!(refusal.method(), "Browser.getWindowBounds");
        assert_eq!(refusal.code(), "unsupported");
        assert_eq!(
            refusal.message(),
            "Browser domain is unavailable through chrome.debugger"
        );
        assert_eq!(
            bounded(healthy).await.unwrap().unwrap(),
            json!({"enabled":true})
        );
        assert!(!connection.is_closed());
        assert!(matches!(
            peer.closed.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
    }
}
