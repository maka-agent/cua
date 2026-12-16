// SPDX-License-Identifier: MIT

//! Lean Chrome-extension Native Messaging <-> Local IPC relay.
//!
//! Translates 4-byte length-prefixed JSON messages (with transparent chunking
//! for >512 KiB payloads) between one Chrome native-messaging port and local
//! current-user IPC clients. No page-UI injection or durable ledger lives here.

use base64::Engine;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    sync::atomic::{AtomicU64, Ordering},
};

const MAX_REASSEMBLED_BYTES: usize = 32 * 1024 * 1024;
const OUTGOING_CHUNK_RAW_BYTES: usize = 512 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LocalPrincipal {
    #[cfg(any(unix, test))]
    UnixUid(u32),
    #[cfg(windows)]
    WindowsSid(String),
}

impl LocalPrincipal {
    pub(crate) fn matches(&self, other: &Self) -> bool {
        match (self, other) {
            #[cfg(any(unix, test))]
            (Self::UnixUid(left), Self::UnixUid(right)) => left == right,
            #[cfg(windows)]
            (Self::WindowsSid(left), Self::WindowsSid(right)) => left.eq_ignore_ascii_case(right),
            #[cfg(all(windows, test))]
            _ => false,
        }
    }
}

/// Constructed only after the IPC adapter checked socket credentials or pipe token.
pub(crate) struct CheckedLocalPeer {
    principal: LocalPrincipal,
}

impl CheckedLocalPeer {
    pub(crate) fn from_checked_principal(principal: LocalPrincipal) -> Self {
        Self { principal }
    }

    pub(crate) fn matches(&self, expected: &LocalPrincipal) -> bool {
        self.principal.matches(expected)
    }
}

static NEXT_CHUNK_ID: AtomicU64 = AtomicU64::new(1);

pub(crate) fn split_native_outgoing(value: &Value) -> Result<Vec<Value>, String> {
    let raw = serde_json::to_vec(value).map_err(|e| format!("encode native frame: {e}"))?;
    if raw.len() <= OUTGOING_CHUNK_RAW_BYTES {
        return Ok(vec![value.clone()]);
    }
    let chunk_id = NEXT_CHUNK_ID.fetch_add(1, Ordering::Relaxed).to_string();
    let part_bytes = (OUTGOING_CHUNK_RAW_BYTES * 3) / 4;
    let parts = raw.len().div_ceil(part_bytes);
    let mut frames = Vec::with_capacity(parts);
    for (part, slice) in raw.chunks(part_bytes).enumerate() {
        frames.push(json!({
            "type": "chunk",
            "chunkId": chunk_id,
            "part": part,
            "parts": parts,
            "data": base64::engine::general_purpose::STANDARD.encode(slice),
        }));
    }
    Ok(frames)
}

#[derive(Default)]
pub(crate) struct ChunkReassembler {
    pending: HashMap<String, ChunkState>,
}

struct ChunkState {
    parts: usize,
    next: usize,
    bytes: Vec<u8>,
}

impl ChunkReassembler {
    pub(crate) fn accept(&mut self, frame: Value) -> Result<Option<Value>, String> {
        if frame.get("type").and_then(Value::as_str) != Some("chunk") {
            return Ok(Some(frame));
        }
        let chunk_id = frame
            .get("chunkId")
            .and_then(Value::as_str)
            .ok_or_else(|| "chunk frame missing chunkId".to_owned())?
            .to_owned();
        let part = frame
            .get("part")
            .and_then(Value::as_u64)
            .ok_or_else(|| "chunk frame missing part".to_owned())? as usize;
        let parts = frame
            .get("parts")
            .and_then(Value::as_u64)
            .ok_or_else(|| "chunk frame missing parts".to_owned())? as usize;
        let data = frame
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| "chunk frame missing data".to_owned())?;
        if parts == 0 || part >= parts {
            self.pending.remove(&chunk_id);
            return Err("invalid chunk bounds".into());
        }
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|e| {
                self.pending.remove(&chunk_id);
                format!("invalid chunk base64: {e}")
            })?;
        let state = match self.pending.get_mut(&chunk_id) {
            Some(state) => state,
            None => {
                if part != 0 {
                    return Err("out-of-order chunk start".into());
                }
                self.pending.insert(
                    chunk_id.clone(),
                    ChunkState {
                        parts,
                        next: 0,
                        bytes: Vec::new(),
                    },
                );
                self.pending.get_mut(&chunk_id).unwrap()
            }
        };
        if state.parts != parts || state.next != part {
            self.pending.remove(&chunk_id);
            return Err("chunk sequence mismatch".into());
        }
        if state.bytes.len().saturating_add(decoded.len()) > MAX_REASSEMBLED_BYTES {
            self.pending.remove(&chunk_id);
            return Err("reassembled frame exceeds size budget".into());
        }
        state.bytes.extend_from_slice(&decoded);
        state.next += 1;
        if state.next < state.parts {
            return Ok(None);
        }
        let finished = self.pending.remove(&chunk_id).unwrap();
        let message: Value = serde_json::from_slice(&finished.bytes)
            .map_err(|e| format!("decode reassembled JSON: {e}"))?;
        Ok(Some(message))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RelayAction {
    Forward(u64),
    LocalOk,
}

/// Pure routing state shared by the extension-host event loop and unit tests.
#[derive(Default)]
pub(crate) struct RelayState {
    next_broker_id: u64,
    pending: HashMap<u64, (u64, u64, Option<u64>)>,
    attached_by_client: HashMap<u64, HashMap<u64, usize>>,
}

impl RelayState {
    fn dec_attachment(&mut self, client_id: u64, tab_id: u64) {
        if let Some(tabs) = self.attached_by_client.get_mut(&client_id) {
            if let Some(count) = tabs.get_mut(&tab_id) {
                if *count > 1 {
                    *count -= 1;
                } else {
                    tabs.remove(&tab_id);
                }
            }
        }
    }

    fn any_attached(&self, tab_id: u64) -> bool {
        self.attached_by_client
            .values()
            .any(|tabs| tabs.contains_key(&tab_id))
    }

    pub(crate) fn register_request(
        &mut self,
        client_id: u64,
        client_req_id: u64,
        method: &str,
        params: &Value,
    ) -> RelayAction {
        let mut attach_tab = None;
        if let Some(tab_id) = params.get("tabId").and_then(Value::as_u64) {
            if method == "debugger.attach" {
                *self
                    .attached_by_client
                    .entry(client_id)
                    .or_default()
                    .entry(tab_id)
                    .or_insert(0) += 1;
                attach_tab = Some(tab_id);
            } else if method == "debugger.detach" {
                self.dec_attachment(client_id, tab_id);
                if self.any_attached(tab_id) {
                    return RelayAction::LocalOk;
                }
            } else if method == "tabs.close" {
                if let Some(tabs) = self.attached_by_client.get_mut(&client_id) {
                    tabs.remove(&tab_id);
                }
            }
        }
        self.next_broker_id += 1;
        let broker_id = self.next_broker_id;
        self.pending
            .insert(broker_id, (client_id, client_req_id, attach_tab));
        RelayAction::Forward(broker_id)
    }

    pub(crate) fn take_response(&mut self, broker_id: u64, ok: bool) -> Option<(u64, u64)> {
        let (client_id, client_req_id, attach_tab) = self.pending.remove(&broker_id)?;
        if !ok {
            if let Some(tab_id) = attach_tab {
                self.dec_attachment(client_id, tab_id);
            }
        }
        Some((client_id, client_req_id))
    }

    pub(crate) fn observe_tab_detached(&mut self, tab_id: u64) {
        for tabs in self.attached_by_client.values_mut() {
            tabs.remove(&tab_id);
        }
    }

    /// Removes a disconnected client and returns tab IDs that no remaining
    /// client has attached so the host can send best-effort debugger.detach.
    pub(crate) fn disconnect_client(&mut self, client_id: u64) -> Vec<u64> {
        self.pending.retain(|_, (cid, _, _)| *cid != client_id);
        let Some(owned) = self.attached_by_client.remove(&client_id) else {
            return Vec::new();
        };
        owned
            .into_keys()
            .filter(|tab_id| !self.any_attached(*tab_id))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_split_and_reassemble_round_trip() {
        let large = json!({
            "type": "res",
            "id": 9,
            "result": { "image": "X".repeat(900_000) }
        });
        let frames = split_native_outgoing(&large).unwrap();
        assert!(frames.len() >= 2);
        let mut reassembler = ChunkReassembler::default();
        let mut out = None;
        for f in frames {
            out = reassembler.accept(f).unwrap();
        }
        assert_eq!(out, Some(large));
    }

    #[test]
    fn disconnect_detaches_only_unshared_tabs() {
        let mut state = RelayState::default();
        let _ = state.register_request(1, 1, "debugger.attach", &json!({ "tabId": 10 }));
        let _ = state.register_request(1, 2, "debugger.attach", &json!({ "tabId": 20 }));
        let _ = state.register_request(2, 1, "debugger.attach", &json!({ "tabId": 20 }));
        let detach = state.disconnect_client(1);
        assert_eq!(detach, vec![10]);
        let detach2 = state.disconnect_client(2);
        assert_eq!(detach2, vec![20]);
    }

    #[test]
    fn explicit_detach_is_suppressed_while_another_client_owns_tab() {
        let mut state = RelayState::default();
        assert!(matches!(
            state.register_request(1, 1, "debugger.attach", &json!({ "tabId": 7 })),
            RelayAction::Forward(_)
        ));
        assert!(matches!(
            state.register_request(2, 1, "debugger.attach", &json!({ "tabId": 7 })),
            RelayAction::Forward(_)
        ));
        // Client 1 detaches while client 2 still holds tab 7 -> stay attached in Chrome.
        assert_eq!(
            state.register_request(1, 2, "debugger.detach", &json!({ "tabId": 7 })),
            RelayAction::LocalOk
        );
        // Once client 2 detaches as the last owner -> forward real debugger.detach.
        assert!(matches!(
            state.register_request(2, 2, "debugger.detach", &json!({ "tabId": 7 })),
            RelayAction::Forward(_)
        ));
    }

    #[test]
    fn same_client_overlapping_attach_suppresses_stale_detach() {
        let mut state = RelayState::default();
        assert!(matches!(
            state.register_request(1, 1, "debugger.attach", &json!({ "tabId": 7 })),
            RelayAction::Forward(_)
        ));
        assert!(matches!(
            state.register_request(1, 2, "debugger.attach", &json!({ "tabId": 7 })),
            RelayAction::Forward(_)
        ));
        assert_eq!(
            state.register_request(1, 3, "debugger.detach", &json!({ "tabId": 7 })),
            RelayAction::LocalOk
        );
        assert!(matches!(
            state.register_request(1, 4, "debugger.detach", &json!({ "tabId": 7 })),
            RelayAction::Forward(_)
        ));
    }
}
