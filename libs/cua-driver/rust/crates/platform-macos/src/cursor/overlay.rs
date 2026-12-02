// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! macOS agent-cursor overlay — transparent click-through NSWindow.
//!
//! ## Architecture
//!
//! The MCP/tokio server runs on a **background thread** (spawned in
//! `cua-driver/src/main.rs`).  AppKit MUST run on the **main thread**.
//! The two sides communicate through a global lock-free channel:
//!
//! - MCP tool calls → `send_command(OverlayCommand)` → `CMD_TX` (SyncSender)
//! - main thread → `run_on_main_thread()` → drains `CMD_RX` every frame
//!
//! The render loop uses a GCD background thread at ~60 fps.  Each tick it
//! renders the animation state into a `tiny_skia::Pixmap`, converts to a
//! `CGImage`, and dispatches `CALayer.setContents` back to the main queue.
//!
//! ## Coordinate system
//!
//! All coordinates are **screen points** with the **top-left origin**
//! (matching `OverlayCommand::MoveTo` and AX element coordinates).
//! Each display has a separate NSWindow and backing scale. AppKit bottom-left
//! frames are converted to the primary display's CG top-left coordinate space.
//!
//! ## Cross-platform note (2026-05 dedup audit)
//!
//! Animation state + render pipeline live in `cursor_overlay::render_state`
//! (`RenderStateCore`, `tick_motion`, `apply_command_base`,
//! `render_frame`). macOS uses the shared trajectory player and first-placement
//! variants of MoveTo / ClickPulse — see `apply_command_base` below.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Mutex, OnceLock,
};
use std::time::{Duration, Instant};

use cursor_overlay::{
    CursorConfig, CursorKey, KeyedOverlayCommand, MotionConfig, MsgOutcome, OverlayCommand,
    OverlayMsg, RenderEntry, RenderStateCore, ScreenFrame,
};

// ── Arrival-signal channels (bound to each MoveTo) ────────────────────────
//
// Each `animate_cursor_to` sends its oneshot sender inside `MacMsg::MoveWithArrival`.
// The render thread binds it to that cursor's `RenderState` with a monotonic
// `move_seq` when consuming the move, so an earlier move can never steal a
// newer move's waiter and only a frame that actually paints `(key, move_seq)`
// can acknowledge presentation.

/// Outcome of awaiting an overlay cursor movement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArrivalOutcome {
    /// The movement was queued and its arrival frame presented with the
    /// hotspot on a live display surface.
    Presented,
    /// No overlay was requested for this cursor/session (empty key,
    /// human-origin session, cursor disabled at launch/runtime, or overlay
    /// render loop not running).
    NotApplicable,
    /// An enabled cursor move failed to present (command channel full,
    /// destination off-display, pinned target on another Space, or cancelled
    /// before presentation).
    NotPresented,
}

struct CursorArrival {
    key: CursorKey,
    move_seq: u64,
    tx: tokio::sync::oneshot::Sender<ArrivalOutcome>,
}

struct DeferredArrival {
    arrival: CursorArrival,
    min_generation: u64,
}

fn resolve_waiter(
    tx: tokio::sync::oneshot::Sender<ArrivalOutcome>,
    outcome: Option<ArrivalOutcome>,
) {
    if let Some(outcome) = outcome {
        let _ = tx.send(outcome);
    }
}

fn cancel_deferred_arrivals(key: &CursorKey, outcome: Option<ArrivalOutcome>) {
    if let Ok(mut pending) = PENDING_PRESENTATIONS.lock() {
        let mut kept = Vec::with_capacity(pending.len());
        for deferred in pending.drain(..) {
            if &deferred.arrival.key == key {
                resolve_waiter(deferred.arrival.tx, outcome);
            } else {
                kept.push(deferred);
            }
        }
        *pending = kept;
    }
}

/// Resolve a removed, disabled, or suppressed session's queued/deferred arrival waiters.
fn finish_cursor_arrivals(key: &CursorKey, outcome: Option<ArrivalOutcome>) {
    if let Ok(mut queue) = PENDING_FRAMES.lock() {
        for frame in queue.frames.iter_mut() {
            let mut kept = Vec::with_capacity(frame.arrivals.len());
            for pending in frame.arrivals.drain(..) {
                if &pending.key == key {
                    resolve_waiter(pending.tx, outcome);
                } else {
                    kept.push(pending);
                }
            }
            frame.arrivals = kept;
        }
    }
    cancel_deferred_arrivals(key, outcome);
}

// ── Global overlay state ──────────────────────────────────────────────────

enum MacMsg {
    Overlay(OverlayMsg),
    MoveWithArrival {
        key: CursorKey,
        cmd: OverlayCommand,
        arrival: tokio::sync::oneshot::Sender<ArrivalOutcome>,
    },
    Redraw,
}
static TOPOLOGY: AtomicU64 = AtomicU64::new(0);
static RECONCILING: AtomicBool = AtomicBool::new(false);
static PENDING_PRESENTATIONS: Mutex<Vec<DeferredArrival>> = Mutex::new(Vec::new());
// Coalesced main-queue frame queue with an explicit count of outstanding
// main-queue callbacks so compacting timed-out arrival frames never accumulates
// surplus dispatch_async_f callbacks.
struct PendingFrameQueue {
    frames: VecDeque<PendingFrame>,
    scheduled_callbacks: usize,
}

impl PendingFrameQueue {
    const fn new() -> Self {
        Self {
            frames: VecDeque::new(),
            scheduled_callbacks: 0,
        }
    }
}

static PENDING_FRAMES: Mutex<PendingFrameQueue> = Mutex::new(PendingFrameQueue::new());

static CMD_TX: OnceLock<std::sync::mpsc::SyncSender<MacMsg>> = OnceLock::new();
// Single-consumer slot; receiver is moved into run_on_main_thread().
static CMD_RX_CELL: Mutex<Option<std::sync::mpsc::Receiver<MacMsg>>> = Mutex::new(None);
static RENDER: Mutex<Option<RenderMap>> = Mutex::new(None);
static OVERLAY_WINDOW_IDS: Mutex<Vec<u32>> = Mutex::new(Vec::new());
/// True while the render loop that fires arrival signals runs. Only
/// [`run_on_main_thread`] (through `run_appkit`) starts it: a host that
/// initializes the overlay but never hands it the main thread has no one to
/// fire an arrival, so [`animate_cursor_to`] must not wait for one.
static RENDER_LOOP_RUNNING: AtomicBool = AtomicBool::new(false);

pub(crate) fn is_overlay_window(window_id: u32) -> bool {
    window_id != 0
        && OVERLAY_WINDOW_IDS
            .lock()
            .is_ok_and(|ids| ids.contains(&window_id))
}

/// Bind capture exclusion to one main display and topology generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OverlayCaptureTarget {
    pub display_id: u32,
    pub window_id: u32,
    pub generation: u64,
}

pub(crate) fn overlay_capture_target() -> Option<OverlayCaptureTarget> {
    let display_id = core_graphics::display::CGDisplay::main().id;
    let guard = RENDER.lock().ok()?;
    let screen = &guard.as_ref()?.platform;
    if screen.generation != TOPOLOGY.load(Ordering::Acquire) {
        return None;
    }
    screen
        .surfaces
        .iter()
        .find(|surface| surface.display_id == display_id && surface.window_id != 0)
        .map(|surface| OverlayCaptureTarget {
            display_id,
            window_id: surface.window_id,
            generation: screen.generation,
        })
}

/// Set when another window was raised over the overlay's pin target, so the
/// render loop re-orders the overlay above it even though the target did not
/// change and no cursor is animating.
static REPIN_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Re-order the overlay above its pinned window. Call after raising a window
/// for input: the raise puts it over the normal-level overlay, and a resting
/// cursor's parked render loop would otherwise leave it covered.
pub(crate) fn request_repin() {
    REPIN_REQUESTED.store(true, Ordering::Release);
    request_redraw();
}

/// Whether the render loop re-orders the overlay above `pinned` this frame.
fn should_repin(
    pinned: Option<u64>,
    pin_changed: bool,
    requested: bool,
    repin_frames: u32,
) -> bool {
    pinned.is_some() && (pin_changed || requested || repin_frames >= 60)
}

fn finite_position(pos: (f64, f64)) -> bool {
    pos.0.is_finite() && pos.1.is_finite()
}

/// Paint cursor art across display seams, with one badge on its owning display.
fn paint_surface(
    pm: &mut tiny_skia::Pixmap,
    map: &RenderMap,
    origin: (f64, f64),
    surface: &Surface,
) {
    for state in map.cursors.values() {
        if !finite_position(state.core.pos) {
            continue;
        }
        let viewport = if cursor_screen(&map.platform.surfaces, state)
            .is_some_and(|owner| owner.display_id == surface.display_id)
        {
            let frame = surface.frame;
            tiny_skia::Rect::from_xywh(
                frame.x as f32,
                frame.y as f32,
                frame.width as f32,
                frame.height as f32,
            )
        } else {
            None
        };
        cursor_overlay::render_state::paint_cursor_tile(
            pm,
            &state.core,
            origin.0,
            origin.1,
            None,
            surface.backing_scale as f32,
            viewport,
        );
    }
}

#[cfg(test)]
fn paint_main_screen(pm: &mut tiny_skia::Pixmap, map: &RenderMap, origin: (f64, f64)) {
    paint_surface(pm, map, origin, &map.platform.surfaces[0]);
}

const CURSOR_TILE_MARGIN: f64 = 64.0;
const BADGE_GLOW_PAD: f64 = cursor_overlay::session_badge_extents().above as f64;

/// The global region `[left, top, right, bottom]`, in whole points, that
/// this frame paints, including cursor art, badges and motion effects.
/// A custom theme can use the full display. `None` when nothing paints.
#[cfg(test)]
fn paint_bounds(map: &RenderMap) -> Option<[f64; 4]> {
    paint_bounds_for(map, &map.platform.surfaces[0])
}

fn cursor_paint_bounds_on_surface(
    map: &RenderMap,
    rs: &RenderState,
    surface: &Surface,
) -> Option<[f64; 4]> {
    let core = &rs.core;
    if !finite_position(core.pos) || !core.is_revealed() || core.pinned_target_off_workspace {
        return None;
    }
    let mut bounds: Option<[f64; 4]> = None;
    let mut add = |[x0, y0, x1, y1]: [f64; 4]| {
        if ![x0, y0, x1, y1].iter().all(|v| v.is_finite()) {
            return;
        }
        bounds = Some(match bounds {
            None => [x0, y0, x1, y1],
            Some([a, b, c, d]) => [a.min(x0), b.min(y0), c.max(x1), d.max(y1)],
        });
    };
    let f = surface.frame;
    let (ox, oy, w, h) = (f.x, f.y, f.width, f.height);
    let scale = surface.backing_scale;
    if core
        .theme
        .as_ref()
        .is_some_and(|theme| theme.id != cursor_overlay::DEFAULT_THEME_ID)
    {
        let r = core.theme_radius_pt().max(CURSOR_TILE_MARGIN);
        let (tip_x, tip_y) =
            cursor_overlay::pointer_for_anchor(core.pos.0, core.pos.1, core.heading);
        add([tip_x - r, tip_y - r, tip_x + r, tip_y + r]);
    }
    add([
        core.pos.0 - CURSOR_TILE_MARGIN,
        core.pos.1 - CURSOR_TILE_MARGIN,
        core.pos.0 + CURSOR_TILE_MARGIN,
        core.pos.1 + CURSOR_TILE_MARGIN,
    ]);
    // The badge is clamped into the screen, so near an edge it shifts
    // away from the cursor.
    if cursor_screen(&map.platform.surfaces, rs)
        .is_some_and(|owner| owner.display_id == surface.display_id)
    {
        if let Some(layout) = cursor_overlay::session_badge_layout(core.session_badge_input(
            (
                ((core.pos.0 - ox) * scale) as f32,
                ((core.pos.1 - oy) * scale) as f32,
            ),
            scale as f32,
            Some(((w * scale) as f32, (h * scale) as f32)),
        )) {
            let rect = layout.rect;
            add([
                ox + f64::from(rect.left()) / scale - BADGE_GLOW_PAD,
                oy + f64::from(rect.top()) / scale - BADGE_GLOW_PAD,
                ox + f64::from(rect.right()) / scale + BADGE_GLOW_PAD,
                oy + f64::from(rect.bottom()) / scale + BADGE_GLOW_PAD,
            ]);
        }
    }
    if let Some([x, y, w, h]) = core.effect_bounds() {
        add([x, y, x + w, y + h]);
    }
    let [x0, y0, x1, y1] = bounds?;
    let left = x0.floor().clamp(ox, ox + w);
    let top = y0.floor().clamp(oy, oy + h);
    let right = x1.ceil().clamp(ox, ox + w);
    let bottom = y1.ceil().clamp(oy, oy + h);
    (right > left && bottom > top).then_some([left, top, right, bottom])
}

/// True when the cursor's arrival hotspot (tip) lies on `surface`.
/// Tile allocation keeps conservative padded bounds so art/badges are never
/// clipped, while arrival acknowledgement requires the hotspot itself to sit
/// on a live display surface rather than merely grazing it with padding.
fn cursor_hotspot_on_surface(rs: &RenderState, surface: &Surface) -> bool {
    let (tip_x, tip_y) =
        cursor_overlay::pointer_for_anchor(rs.core.pos.0, rs.core.pos.1, rs.core.heading);
    contains(surface.frame, tip_x, tip_y)
}

fn paint_bounds_and_keys_for(
    map: &RenderMap,
    surface: &Surface,
) -> Option<([f64; 4], HashMap<CursorKey, u64>)> {
    let mut bounds: Option<[f64; 4]> = None;
    let mut painted_keys = HashMap::new();
    for (key, rs) in &map.cursors {
        let Some([left, top, right, bottom]) = cursor_paint_bounds_on_surface(map, rs, surface)
        else {
            continue;
        };
        if cursor_hotspot_on_surface(rs, surface) {
            painted_keys.insert(key.clone(), rs.move_seq);
        }
        bounds = Some(match bounds {
            None => [left, top, right, bottom],
            Some([a, b, c, d]) => [a.min(left), b.min(top), c.max(right), d.max(bottom)],
        });
    }
    bounds.map(|rect| (rect, painted_keys))
}

#[cfg(test)]
fn paint_bounds_for(map: &RenderMap, surface: &Surface) -> Option<[f64; 4]> {
    paint_bounds_and_keys_for(map, surface).map(|(bounds, _)| bounds)
}

/// One frame's pixels and where they sit on their display.
struct PaintTile {
    /// `[left, top, width, height]` in display-local points.
    frame: [f64; 4],
    scale: f64,
    pixmap: tiny_skia::Pixmap,
    /// Cursor keys that contributed visible pixels to this tile, with their
    /// `move_seq` at paint time.
    painted_keys: HashMap<CursorKey, u64>,
}

/// Paint only the region this frame covers.
#[cfg(test)]
fn paint_tile(map: &RenderMap) -> Option<PaintTile> {
    paint_tile_for(map, &map.platform.surfaces[0])
}

fn paint_tile_for(map: &RenderMap, surface: &Surface) -> Option<PaintTile> {
    let ([left, top, right, bottom], painted_keys) = paint_bounds_and_keys_for(map, surface)?;
    let scale = surface.backing_scale;
    let mut pixmap = tiny_skia::Pixmap::new(
        ((right - left) * scale).ceil() as u32,
        ((bottom - top) * scale).ceil() as u32,
    )?;
    paint_surface(&mut pixmap, map, (left, top), surface);
    Some(PaintTile {
        frame: [
            left - surface.frame.x,
            top - surface.frame.y,
            right - left,
            bottom - top,
        ],
        scale,
        pixmap,
        painted_keys,
    })
}

/// Screen-global geometry kept beside the shared keyed render map
/// ([`cursor_overlay::RenderMap`], which owns the per-session lifecycle:
/// lazy creation, stable z-order, tombstones, revival, and the default guard).
/// Reconciled on the AppKit main queue when display geometry changes.
#[derive(Default)]
struct MacScreen {
    surfaces: Vec<Surface>,
    generation: u64,
}

// Each NSScreen has its own AppKit backing scale. A union-sized window loses
// that relationship on mixed-DPI desktops and allocates pixels for gaps.
#[derive(Clone, Copy)]
struct Surface {
    display_id: u32,
    frame: ScreenFrame,
    backing_scale: f64,
    layer_ptr: usize,
    win_ptr: usize,
    window_id: u32,
}
fn contains(frame: ScreenFrame, x: f64, y: f64) -> bool {
    x >= frame.x && y >= frame.y && x < frame.x + frame.width && y < frame.y + frame.height
}

fn cursor_screen<'a>(surfaces: &'a [Surface], state: &RenderState) -> Option<&'a Surface> {
    // MoveTo keeps the artwork centre 16 points behind the input point. The
    // centre may be outside a screen while the tip is legitimately on it.
    let (x, y) =
        cursor_overlay::pointer_for_anchor(state.core.pos.0, state.core.pos.1, state.core.heading);
    if let Some(surface) = surfaces
        .iter()
        .find(|surface| contains(surface.frame, x, y))
    {
        return Some(surface);
    }
    surfaces.iter().min_by(|a, b| {
        let distance = |frame: ScreenFrame| {
            let dx = (frame.x - x).max(0.0).max(x - frame.x - frame.width);
            let dy = (frame.y - y).max(0.0).max(y - frame.y - frame.height);
            dx * dx + dy * dy
        };
        distance(a.frame).total_cmp(&distance(b.frame))
    })
}

type RenderMap = cursor_overlay::RenderMap<RenderState, MacScreen>;

/// True when this cursor is enabled, visible, placed, and not suppressed on
/// another Space. Waiters are only attached while this holds so suppressed
/// cursors never hang awaiting a frame that is intentionally skipped.
fn cursor_can_paint(rs: &RenderState) -> bool {
    rs.core.animates() && !rs.core.pinned_target_off_workspace
}

/// Drain one message into the shared map, deciding runtime enablement and
/// pin-dependent eligibility in FIFO command order and releasing superseded,
/// removed, disabled, or off-workspace waiters. Returns the commanded key for
/// z-order pinning.
fn apply_mac_msg(map: &mut RenderMap, msg: MacMsg) -> Option<CursorKey> {
    match msg {
        MacMsg::Redraw => None,
        MacMsg::Overlay(msg) => apply_msg(map, msg),
        MacMsg::MoveWithArrival { key, cmd, arrival } => {
            let applied = apply_msg(
                map,
                OverlayMsg::Cmd(KeyedOverlayCommand {
                    key: key.clone(),
                    cmd,
                }),
            );
            if let Some(applied_key) = applied.as_ref() {
                if let Some(rs) = map.cursors.get_mut(applied_key) {
                    if !rs.core.animates() {
                        let _ = arrival.send(ArrivalOutcome::NotApplicable);
                    } else if rs.core.pinned_target_off_workspace {
                        let _ = arrival.send(ArrivalOutcome::NotPresented);
                    } else if !arrival.is_closed() {
                        rs.arrival_tx = Some((rs.move_seq, arrival));
                    }
                }
            }
            applied
        }
    }
}

fn apply_msg(map: &mut RenderMap, msg: OverlayMsg) -> Option<CursorKey> {
    let starts_move = matches!(
        &msg,
        OverlayMsg::Cmd(KeyedOverlayCommand {
            cmd: OverlayCommand::MoveTo { .. } | OverlayCommand::SnapTo { .. },
            ..
        })
    );
    let outcome = map.apply_msg(msg);
    if let MsgOutcome::Removed { key, .. } = &outcome {
        finish_cursor_arrivals(key, None);
    }
    let applied = outcome.applied_key().cloned();
    if let Some(key) = applied.as_ref() {
        let state_flags = map
            .cursors
            .get(key)
            .map(|rs| (rs.core.animates(), rs.core.pinned_target_off_workspace));
        if starts_move {
            if let Some(rs) = map.cursors.get_mut(key) {
                rs.move_seq = rs.move_seq.wrapping_add(1);
                rs.arrival_tx = None;
            }
            cancel_deferred_arrivals(key, None);
        } else if let Some((animates, off_workspace)) = state_flags {
            if !animates {
                if let Some((_, tx)) = map.cursors.get_mut(key).and_then(|rs| rs.arrival_tx.take())
                {
                    let _ = tx.send(ArrivalOutcome::NotApplicable);
                }
                finish_cursor_arrivals(key, Some(ArrivalOutcome::NotApplicable));
            } else if off_workspace {
                if let Some(rs) = map.cursors.get_mut(key) {
                    rs.arrival_tx = None;
                }
                finish_cursor_arrivals(key, None);
            }
        }
    }
    applied
}

/// Initialise global overlay state (call once, before run_on_main_thread).
pub fn init(cfg: CursorConfig) {
    static INITIALIZED: OnceLock<()> = OnceLock::new();
    INITIALIZED.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel(4096);
        CMD_TX
            .set(tx)
            .expect("cursor overlay sender is initialized exactly once");
        *CMD_RX_CELL.lock().unwrap() = Some(rx);
        *RENDER.lock().unwrap() = Some(RenderMap::new(cfg, MacScreen::default()));
    });
    cua_driver_core::cursor_events::install_cursor_event_sink(std::sync::Arc::new(
        |event: cua_driver_core::cursor_events::CursorEvent| {
            use cua_driver_core::cursor_events::{CursorEvent, CursorEventPhase};
            let (session, cmd) = match event {
                CursorEvent::SetSessionLabel { session, label } => {
                    (session, OverlayCommand::SetSessionLabel(label))
                }
                CursorEvent::Action {
                    session,
                    phase: CursorEventPhase::Begin,
                    semantics,
                } => (
                    session,
                    OverlayCommand::BeginAction {
                        action: semantics.action,
                        delivery: semantics.delivery,
                        target: semantics.target,
                    },
                ),
                CursorEvent::Action {
                    session,
                    phase: CursorEventPhase::End,
                    semantics,
                } => (session, OverlayCommand::EndAction(semantics.action)),
                CursorEvent::SelectTheme { session, selection } => (
                    session,
                    OverlayCommand::SetTheme {
                        theme_id: selection.theme_id,
                        reduced_motion: selection.reduced_motion,
                    },
                ),
                CursorEvent::KeyCombo { session, keys } => {
                    (session, OverlayCommand::ShowKeyCombo(keys))
                }
                CursorEvent::SelectMotion { session, motion } => {
                    (session, OverlayCommand::ApplyMotion(motion))
                }
            };
            send_command(session, cmd);
        },
    ));
}

/// Whether commands for `key` reach the renderer: not the empty no-cursor
/// key (direct platform calls that bypass lifecycle dispatch), and not a
/// human-origin session, whose client draws the human's own cursor (see
/// `cua_driver_core::agent_cursor`).
pub(crate) fn draws_cursor(key: &str) -> bool {
    !key.is_empty() && !cua_driver_core::agent_cursor::overlay_suppressed(key)
}

/// Send a keyed command from any thread (MCP tool, etc.).  Non-blocking; drops
/// if the channel is full (old commands are less important than new ones).
pub fn send_command(key: CursorKey, cmd: OverlayCommand) {
    if !draws_cursor(&key) {
        return;
    }
    if let Some(tx) = CMD_TX.get() {
        let _ = tx.try_send(MacMsg::Overlay(OverlayMsg::Cmd(KeyedOverlayCommand {
            key,
            cmd,
        })));
    }
}

/// Convenience for callsites not yet threaded with a session key: drives the
/// seeded `"default"` cursor (the anonymous / one-shot identity).
pub fn send_command_default(cmd: OverlayCommand) {
    send_command("default".to_owned(), cmd);
}

/// Truthful render acknowledgement for lifecycle inspection. This never falls
/// back to the seeded default cursor: an absent, off-screen, disabled, or
/// idle-faded session cursor is not reported as visible.
pub fn is_visible_for_session(key: &str) -> bool {
    RENDER
        .lock()
        .ok()
        .and_then(|guard| {
            guard.as_ref().and_then(|map| {
                map.cursors.get(key).map(|state| {
                    cursor_is_externally_visible(state)
                        && map.platform.surfaces.iter().any(|surface| {
                            contains(
                                surface.frame,
                                state.core.pos.0 - state.core.heading.cos() * 16.0,
                                state.core.pos.1 - state.core.heading.sin() * 16.0,
                            )
                        })
                })
            })
        })
        .unwrap_or(false)
}

/// Remove a session's owned cursor from the render collection (fired from the
/// `session_end` hook). The `"default"` key is guarded against removal on the
/// render side, so this is a no-op for it; removing an absent key (anonymous
/// session that never created a cursor) is a harmless no-op.
pub fn remove_cursor(key: CursorKey) {
    if key.is_empty() {
        return;
    }
    if let Some(tx) = CMD_TX.get() {
        let _ = tx.try_send(MacMsg::Overlay(OverlayMsg::Remove(key)));
    }
}

/// Clear the render-side tombstone after a successful explicit session
/// revival. Cursor recreation remains lazy until the next render command.
pub fn revive_cursor(key: CursorKey) {
    if key.is_empty() {
        return;
    }
    if let Some(tx) = CMD_TX.get() {
        let _ = tx.try_send(MacMsg::Overlay(OverlayMsg::Revive(key)));
    }
}

/// Return a snapshot of a cursor's current motion config (for use by
/// set_agent_cursor_motion to apply partial overrides without losing other
/// knobs). Reads the motion of the cursor `key`, falling back to the
/// `"default"` cursor's motion when that key has no own entry yet (e.g. a
/// session whose first motion call precedes any move/enable).
pub fn current_motion(key: &str) -> MotionConfig {
    let guard = RENDER.lock().unwrap();
    let Some(map) = guard.as_ref() else {
        return MotionConfig::default();
    };
    map.cursor_or_default(key)
        .map(|rs| rs.core.motion.clone())
        .unwrap_or_default()
}

/// Return the render-owned theme and semantic playback state for one cursor.
pub fn current_theme_state(
    key: &str,
) -> Option<(
    String,
    String,
    String,
    Option<String>,
    cursor_overlay::CursorVisualState,
)> {
    let guard = RENDER.lock().unwrap();
    let map = guard.as_ref()?;
    let state = map.cursor_or_default(key)?;
    let (id, version, profile, fallback) = state.core.active_theme_metadata();
    Some((id, version, profile, fallback, state.core.visual.clone()))
}

/// Seed a brand-new unplaced cursor at an on-screen start point
/// offset up-left of `(target_x, target_y)` so the immediately-following
/// `MoveTo` glides INTO the target instead of silently snapping. Without this,
/// a cursor's very first action (common on a pure-AX run — launch app, AX-press
/// a button) produces no visible motion: `animate_cursor_to` early-returned at
/// the sentinel and only `ClickPulse` snapped a static arrow, which is easy to
/// miss. See the AX-no-glide report.
///
/// No-op when the cursor has a position or is absent. The seed is clamped
/// to the target display, including displays with negative global coordinates.
/// Returns true if a seed was applied (i.e. the cursor was at the sentinel and
/// is now primed to glide).
fn seed_start_if_unplaced(key: &CursorKey, target_x: f64, target_y: f64) -> bool {
    let mut guard = RENDER.lock().unwrap();
    let Some(map) = guard.as_mut() else {
        return false;
    };
    let frame = map
        .platform
        .surfaces
        .iter()
        .find(|surface| contains(surface.frame, target_x, target_y))
        .map(|surface| surface.frame);
    map.seed_start_if_unplaced(key, target_x, target_y, frame)
}

/// Animate the overlay cursor to `(x, y)` and suspend until the arrival frame
/// has been presented.
///
/// Mirrors Swift's `AgentCursor.shared.animateAndWait(to:)`.
/// Returns immediately (no animation) only when the overlay is disabled for
/// this cursor. A brand-new cursor still at the off-screen sentinel is first
/// seeded on-screen via [`seed_start_if_unplaced`] so its FIRST action glides
/// in (it previously snapped silently via `ClickPulse`, invisible on a pure-AX
/// run).
pub async fn animate_cursor_to(key: CursorKey, x: f64, y: f64) {
    let _ = animate_cursor_to_target_outcome(key, x, y, None).await;
}

/// Animate the overlay cursor to `(x, y)` and report whether it presented, was
/// intentionally inapplicable (empty/human-origin/disabled/no render loop), or
/// failed to present.
pub async fn animate_cursor_to_outcome(key: CursorKey, x: f64, y: f64) -> ArrivalOutcome {
    animate_cursor_to_target_outcome(key, x, y, None).await
}

/// Animate the overlay cursor to `(x, y)` and return `true` only when the
/// movement was queued and its arrival frame actually presented on a current
/// display surface.
pub async fn animate_cursor_to_presented(key: CursorKey, x: f64, y: f64) -> bool {
    matches!(
        animate_cursor_to_target_outcome(key, x, y, None).await,
        ArrivalOutcome::Presented
    )
}

/// [`animate_cursor_to`] with the targeted element's screen rect
/// `[x, y, width, height]` (same space as `x`/`y`), so motion styles can use
/// Fitts timing and highlight the target. `None` when the action has no
/// element (pixel coordinates).
pub async fn animate_cursor_to_target(key: CursorKey, x: f64, y: f64, target: Option<[f64; 4]>) {
    let _ = animate_cursor_to_target_outcome(key, x, y, target).await;
}

fn try_queue_move_with_arrival(
    cmd_tx: &std::sync::mpsc::SyncSender<MacMsg>,
    key: CursorKey,
    x: f64,
    y: f64,
    target: Option<[f64; 4]>,
) -> Option<tokio::sync::oneshot::Receiver<ArrivalOutcome>> {
    let (tx, rx) = tokio::sync::oneshot::channel::<ArrivalOutcome>();
    cmd_tx
        .try_send(MacMsg::MoveWithArrival {
            key,
            cmd: OverlayCommand::MoveTo {
                x,
                y,
                // Arrive pointing upper-left (45°), matching the macOS system-cursor
                // convention and Swift reference (`endAngleDegrees: 45`).
                end_heading_radians: std::f64::consts::FRAC_PI_4,
                target,
            },
            arrival: tx,
        })
        .ok()?;
    Some(rx)
}

async fn await_arrival_outcome(
    rx: tokio::sync::oneshot::Receiver<ArrivalOutcome>,
    render_loop_running: bool,
) -> ArrivalOutcome {
    if !render_loop_running {
        return ArrivalOutcome::NotApplicable;
    }
    rx.await.unwrap_or(ArrivalOutcome::NotPresented)
}

async fn animate_cursor_to_target_outcome(
    key: CursorKey,
    x: f64,
    y: f64,
    target: Option<[f64; 4]>,
) -> ArrivalOutcome {
    // Empty or trusted human-origin keys intentionally draw no agent cursor.
    if !draws_cursor(&key) {
        return ArrivalOutcome::NotApplicable;
    }
    // Seed a sentinel cursor on-screen so the MoveTo below glides instead of
    // being short-circuited. Runtime enablement and Space pin eligibility are
    // decided on the render thread in strict FIFO order so preceding commands
    // such as SetEnabled(true) or PinAbove(visible_window) take effect first.
    seed_start_if_unplaced(&key, x, y);

    let Some(cmd_tx) = CMD_TX.get() else {
        return ArrivalOutcome::NotApplicable;
    };
    let Some(rx) = try_queue_move_with_arrival(cmd_tx, key, x, y, target) else {
        return ArrivalOutcome::NotPresented;
    };

    // Active overlays acknowledge only after the current-generation frame has
    // been presented. The owning operation supplies cancellation and its budget;
    // a fixed animation timeout must not permit input before presentation.
    await_arrival_outcome(rx, RENDER_LOOP_RUNNING.load(Ordering::Acquire)).await
}

pub(crate) async fn await_arrival(
    rx: tokio::sync::oneshot::Receiver<()>,
    render_loop_running: bool,
) -> bool {
    wait_for_arrival(rx, render_loop_running).await
}

async fn wait_for_arrival(
    rx: tokio::sync::oneshot::Receiver<()>,
    render_loop_running: bool,
) -> bool {
    if !render_loop_running {
        return false;
    }
    rx.await.is_ok()
}

/// Whether the overlay's render loop runs in this process (it fires the
/// arrivals [`animate_cursor_to`] waits for).
pub fn render_loop_running() -> bool {
    RENDER_LOOP_RUNNING.load(Ordering::Acquire)
}

/// Block the calling thread (must be the OS main thread) running the AppKit
/// event loop and the overlay window.  Never returns normally.
///
/// Call this from `main()` after spawning the tokio background thread.
pub fn run_on_main_thread() {
    // Take the receiver.
    let rx = match CMD_RX_CELL.lock().unwrap().take() {
        Some(r) => r,
        None => {
            // init() was never called — no overlay, just spin.
            loop {
                std::thread::park();
            }
        }
    };

    let cfg = {
        let guard = RENDER.lock().unwrap();
        match guard.as_ref() {
            Some(m) => m.template.clone(),
            None => return,
        }
    };

    if !cfg.enabled {
        loop {
            std::thread::park();
        }
    }

    // AppKit's `+[NSApplication sharedApplication]` registers the process with
    // the Window Server and ABORTS the whole process (SIGABRT in
    // `_RegisterApplication`) when there's no graphic-session access — e.g.
    // `mcp` run as a stdio child from SSH, a LaunchDaemon, or headless CI.
    // Detect that without touching AppKit and run headless: the MCP server
    // keeps serving on its background thread while this thread just parks,
    // exactly as it does when the overlay is disabled. See issue #1724.
    if !crate::session::has_graphic_access() {
        tracing::warn!(
            "no Window Server / graphic-session access — skipping cursor \
             overlay and running headless (issue #1724)"
        );
        loop {
            std::thread::park();
        }
    }

    // ------------------------------------------------------------------
    // AppKit setup (all on the main thread).
    // ------------------------------------------------------------------
    unsafe { run_appkit(cfg, rx) };
}

// ── Animation / render state ──────────────────────────────────────────────
//
// The platform-agnostic fields + tick + apply_command + render pipeline live
// in `cursor_overlay::render_state` (2026-05 dedup audit). What stays here
// is the macOS-specific NSScreen window dimensions.

struct RenderState {
    core: RenderStateCore,
    /// Monotonic counter bumped on each MoveTo/SnapTo applied to this cursor.
    move_seq: u64,
    /// Arrival waiter bound to the active MoveTo (`(move_seq, sender)`).
    arrival_tx: Option<(u64, tokio::sync::oneshot::Sender<ArrivalOutcome>)>,
}

impl RenderEntry for RenderState {
    fn from_config(cfg: CursorConfig) -> Self {
        RenderState {
            core: RenderStateCore::new(cfg),
            move_seq: 0,
            arrival_tx: None,
        }
    }

    fn core(&self) -> &RenderStateCore {
        &self.core
    }

    fn core_mut(&mut self) -> &mut RenderStateCore {
        &mut self.core
    }

    /// Advance the animation by `dt` with the shared trajectory player (see
    /// [`RenderStateCore::tick_motion`]). Returns true if an arrival signal
    /// should be fired (the cursor just reached its target).
    fn tick(&mut self, dt: f64) -> bool {
        self.core.tick_motion(dt)
    }

    fn apply_command(&mut self, cmd: OverlayCommand) -> bool {
        // macOS uses the sentinel-snap variants of MoveTo / ClickPulse:
        //   - MoveTo only snaps `self.pos` if the cursor is still at the
        //     off-screen sentinel `(-200, -200)` (otherwise the path starts
        //     from the current position so the animation is continuous).
        //   - ClickPulse only updates `self.pos` if the cursor is still at
        //     the sentinel (otherwise the animation already landed it there).
        match cmd {
            OverlayCommand::PinAbove(wid) => {
                // The overlay window joins every Space, so a target on another
                // Space would otherwise animate over the user's current one at
                // that window's coordinates. Unknown membership keeps painting.
                self.core.pinned_target_off_workspace = u32::try_from(wid)
                    .ok()
                    .and_then(crate::windows::window_on_current_space_by_id)
                    == Some(false);
                self.core.apply_command_base(cmd, true, true)
            }
            other => self.core.apply_command_base(other, true, true),
        }
    }

    /// The shared predicate (glide, spring, pulse, badge, resting motion,
    /// idle fade) plus one macOS term: the opaque idle-hide countdown. The macOS loop parks on a blocking `recv` with no
    /// deadline, so a reduced-motion cursor must keep frame ticks through the
    /// countdown for its idle fade to start on time.
    fn needs_frame_tick(&self) -> bool {
        self.core.needs_frame_tick()
            || (self.core.motion.idle_hide_ms > 0.0 && self.core.is_revealed())
    }
}

// ── AppKit / CGImage plumbing ─────────────────────────────────────────────

unsafe fn run_appkit(_cfg: CursorConfig, rx: std::sync::mpsc::Receiver<MacMsg>) {
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send};

    // ---- NSApplication ----
    // Verify main thread (MainThreadMarker is a zero-size compile-time token).
    let _mtm = objc2_foundation::MainThreadMarker::new()
        .expect("run_appkit must be called from the main thread");

    crate::input::input_source::main_thread_runs_event_loop();
    let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
    // NSApplicationActivationPolicyProhibited = 2 (the overlay cannot become active)
    // setActivationPolicy: returns BOOL (success), not void.
    let _: bool = msg_send![app, setActivationPolicy: 2i64];
    // Finish launching without presenting a UI (needed for NSApp.run())
    let _: () = msg_send![app, finishLaunching];

    reconcile_surfaces();
    install_screen_observers();
    RENDER_LOOP_RUNNING.store(true, Ordering::Release);
    std::thread::spawn(move || {
        render_loop(rx);
        RENDER_LOOP_RUNNING.store(false, Ordering::Release);
    });

    // ---- NSApplication run loop (blocks until process exits) ----
    let _: () = msg_send![app, run];
    OVERLAY_WINDOW_IDS.lock().unwrap().clear();
}

// AppKit objects are created, updated and retired exclusively on the main queue.
// Render workers carry only raw addresses plus a topology generation; queued
// callbacks validate that generation before ever dereferencing an address.
unsafe fn create_surface(
    screen_frame: objc2_foundation::NSRect,
) -> (
    *mut objc2::runtime::AnyObject,
    *mut objc2::runtime::AnyObject,
) {
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send};
    // ---- NSWindow: single alloc + initWithContentRect:... ----
    let win: *mut AnyObject = {
        let allocated: *mut AnyObject = msg_send![class!(NSWindow), alloc];
        // NSWindowStyleMaskBorderless = 0
        // NSBackingStoreBuffered = 2
        let w: *mut AnyObject = msg_send![allocated,
        initWithContentRect: screen_frame
        styleMask: 0u64
        backing: 2u64
        defer: false
        ];
        w
    };
    if win.is_null() {
        return (win, std::ptr::null_mut());
    }

    let _: () = msg_send![win, setOpaque: false];
    let clear: *mut AnyObject = msg_send![class!(NSColor), clearColor];
    let _: () = msg_send![win, setBackgroundColor: clear];
    let _: () = msg_send![win, setHasShadow: false];
    let _: () = msg_send![win, setIgnoresMouseEvents: true];
    // NSWindowSharingReadOnly = 1. AppKit documents this as the default, but
    // set it explicitly for the transparent agent overlay so ScreenCaptureKit
    // includes browser-session cursors in Cua Driver recordings. Tahoe can
    // otherwise show the overlay live while omitting it from an in-process
    // display recording.
    let _: () = msg_send![win, setSharingType: 1u64];
    // NSNormalWindowLevel = 0.  The overlay lives at the normal window level so
    // it appears in CGWindowList layer=0 results (which agents inspect via
    // list_windows).  Z-ordering above the target is managed dynamically via
    // orderWindow:relativeTo: (see dispatch_pin_above / render_loop repin).
    let _: () = msg_send![win, setLevel: 0i64];
    // NSWindowCollectionBehaviorCanJoinAllSpaces(1<<0) | FullScreenAuxiliary(1<<8) | Stationary(1<<4)
    let _: () = msg_send![win, setCollectionBehavior: (1u64 | (1<<8) | (1<<4))];
    let _: () = msg_send![win, setReleasedWhenClosed: false];
    let _: () = msg_send![win, setHidesOnDeactivate: false];

    // ---- Layer-backed content view ----
    let content_view: *mut AnyObject = msg_send![win, contentView];
    let _: () = msg_send![content_view, setWantsLayer: true];
    let layer: *mut AnyObject = msg_send![content_view, layer];

    let tile_layer: *mut AnyObject = msg_send![class!(CALayer), new];
    let _: () = msg_send![layer, addSublayer: tile_layer];

    let _: () = msg_send![tile_layer, release]; // retained by the root layer
    let _: () = msg_send![win, orderFrontRegardless];
    (win, tile_layer)
}

unsafe fn reconcile_surfaces() {
    use objc2::msg_send;
    use objc2::runtime::AnyObject;
    if RECONCILING.swap(true, Ordering::AcqRel) {
        return;
    }
    struct ReconcileGuard;
    impl Drop for ReconcileGuard {
        fn drop(&mut self) {
            RECONCILING.store(false, Ordering::Release);
        }
    }
    let _guard = ReconcileGuard;
    let Ok(layout) = super::display_layout::active_layout() else {
        return;
    };
    let primary_height = layout.primary_height().unwrap_or_default();
    let old = RENDER
        .lock()
        .unwrap()
        .as_ref()
        .map(|map| map.platform.surfaces.clone())
        .unwrap_or_default();
    let descriptors: Vec<_> = layout
        .displays
        .iter()
        .map(|display| {
            (
                display.id,
                display.appkit_frame(primary_height),
                ScreenFrame::new(display.x, display.y, display.width, display.height),
                display.backing_scale.max(1.0),
            )
        })
        .collect();
    if descriptors.len() == old.len()
        && descriptors
            .iter()
            .zip(&old)
            .all(|((id, _, frame, scale), surface)| {
                *id == surface.display_id
                    && *frame == surface.frame
                    && *scale == surface.backing_scale
            })
    {
        return;
    }
    // Invalidates every queued native callback before any old window is retired.
    let generation = TOPOLOGY.fetch_add(1, Ordering::AcqRel) + 1;
    let mut surfaces = Vec::new();
    for (display_id, native_frame, frame, scale) in descriptors {
        let (win, layer) =
            if let Some(surface) = old.iter().find(|surface| surface.display_id == display_id) {
                let win = surface.win_ptr as *mut AnyObject;
                let layer = surface.layer_ptr as *mut AnyObject;
                let _: () = msg_send![win, setFrame: native_frame display: false];
                (win, layer)
            } else {
                create_surface(native_frame)
            };
        if win.is_null() {
            continue;
        }
        let window_number: isize = msg_send![win, windowNumber];
        surfaces.push(Surface {
            display_id,
            frame,
            backing_scale: scale,
            layer_ptr: layer as usize,
            win_ptr: win as usize,
            window_id: u32::try_from(window_number).unwrap_or(0),
        });
    }
    *OVERLAY_WINDOW_IDS.lock().unwrap() =
        surfaces.iter().map(|surface| surface.window_id).collect();
    if let Some(map) = RENDER.lock().unwrap().as_mut() {
        map.platform = MacScreen {
            surfaces: surfaces.clone(),
            generation,
        };
    }
    for surface in old {
        if !surfaces
            .iter()
            .any(|current| current.display_id == surface.display_id)
        {
            let win = surface.win_ptr as *mut AnyObject;
            let _: () = msg_send![win, close];
            drop(objc2::rc::Retained::<AnyObject>::from_raw(win));
        }
    }
    request_redraw();
}

fn request_redraw() {
    if let Some(tx) = CMD_TX.get() {
        let _ = tx.try_send(MacMsg::Redraw);
    }
}

unsafe fn install_screen_observers() {
    use block2::RcBlock;
    use objc2_app_kit::{
        NSApplicationDidChangeScreenParametersNotification,
        NSWindowDidChangeBackingPropertiesNotification,
    };
    use objc2_foundation::{NSNotification, NSNotificationCenter, NSOperationQueue};
    let center = NSNotificationCenter::defaultCenter();
    let queue = NSOperationQueue::mainQueue();
    for name in [
        NSApplicationDidChangeScreenParametersNotification,
        NSWindowDidChangeBackingPropertiesNotification,
    ] {
        let block = RcBlock::new(|_: std::ptr::NonNull<NSNotification>| unsafe {
            reconcile_surfaces();
        });
        let token = center.addObserverForName_object_queue_usingBlock(
            Some(name),
            None,
            Some(&queue),
            &block,
        );
        // This singleton overlay and its observers live until helper-process exit.
        std::mem::forget(token);
    }
}

fn take_arrived_waiters(map: &mut RenderMap, arrived_keys: &[CursorKey]) -> Vec<CursorArrival> {
    let mut arrivals = Vec::new();
    for key in arrived_keys {
        if let Some((move_seq, tx)) = map.cursors.get_mut(key).and_then(|rs| rs.arrival_tx.take()) {
            if !tx.is_closed() {
                arrivals.push(CursorArrival {
                    key: key.clone(),
                    move_seq,
                    tx,
                });
            }
        }
    }
    arrivals
}

fn msg_move_key(msg: &MacMsg) -> Option<&CursorKey> {
    match msg {
        MacMsg::Overlay(OverlayMsg::Cmd(KeyedOverlayCommand {
            key,
            cmd: OverlayCommand::MoveTo { .. },
        }))
        | MacMsg::MoveWithArrival {
            key,
            cmd: OverlayCommand::MoveTo { .. },
            ..
        } => Some(key),
        _ => None,
    }
}

fn render_loop(rx: std::sync::mpsc::Receiver<MacMsg>) {
    let target_frame_ms = Duration::from_millis(16); // ~60 fps while pixels can change
    let hover_poll_ms = Duration::from_millis(80);
    let mut last_tick = Instant::now();
    let mut frame_tick_needed = false;
    let mut last_generation = 0;
    let mut hover_poll_needed = false;
    // Render-thread-private waiters from a failed `pixmap_to_cgimage` frame.
    // Kept off the global queue so older main-queue callbacks can never drain
    // and acknowledge them before the retry frame is actually rendered.
    let mut retry_arrivals: Vec<CursorArrival> = Vec::new();
    // Repin bookkeeping: track last pinned wid and a frame counter for
    // the periodic defensive-repin (every ~60 active frames ≈ 1 s).
    let mut last_pinned: Option<u64> = None;
    let mut repin_frames: u32 = 0;

    loop {
        // When no cursor animation/fade is active, block until the MCP side
        // sends a command. This is the idle-server fast path: no fullscreen
        // pixmap allocation, no CGImage conversion, no 60fps wakeup.
        let (first_msg, hover_poll_tick) = if frame_tick_needed {
            (None, hover_poll_needed)
        } else if hover_poll_needed {
            match rx.recv_timeout(hover_poll_ms) {
                Ok(msg) => (Some(msg), true),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => (None, true),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match rx.recv() {
                Ok(msg) => (Some(msg), false),
                Err(_) => break,
            }
        };

        let woke_from_idle = first_msg.is_some();
        let now = Instant::now();
        let dt = if woke_from_idle {
            // The blocking recv() above can span an arbitrarily long idle period.
            // Do not charge that time to the first animation tick after a command;
            // let the wake-up frame render the newly-applied state at t=0.
            0.0
        } else {
            now.duration_since(last_tick).as_secs_f64()
        };
        last_tick = now;

        // ── Phase 1: drain + tick all cursors (one lock acquisition) ──────
        // `pinned_wid` follows the most-recently-updated cursor: a single
        // NSWindow can occupy only one z-band, so the last-active cursor's
        // target wins. `arrived` collects the keys whose path just ended.
        let (
            pinned_wid,
            raise_unpinned,
            arrivals,
            surfaces,
            generation,
            had_msg,
            hover_changed,
            mut next_frame_tick_needed,
            next_hover_poll_needed,
        ) = {
            let mut guard = RENDER.lock().unwrap();
            match guard.as_mut() {
                Some(map) => {
                    // Drain via get-or-create; track the last-touched key so we
                    // can read its pinned_wid after ticking.
                    let mut last_key: Option<CursorKey> = None;
                    let mut had_msg = false;
                    let mut new_moves = HashSet::new();
                    if let Some(msg) = first_msg {
                        if let Some(key) = msg_move_key(&msg) {
                            new_moves.insert(key.clone());
                        }
                        had_msg = true;
                        if let Some(k) = apply_mac_msg(map, msg) {
                            last_key = Some(k);
                        }
                    }
                    while let Ok(msg) = rx.try_recv() {
                        if let Some(key) = msg_move_key(&msg) {
                            new_moves.insert(key.clone());
                        }
                        had_msg = true;
                        if let Some(k) = apply_mac_msg(map, msg) {
                            last_key = Some(k);
                        }
                    }
                    // Tick every cursor while an animation/fade is in progress
                    // or immediately after a command changed render state. The
                    // latter lets a just-created path/click/focus rect start on
                    // this frame without waiting for the next 16ms tick.
                    let mut arrivals: Vec<CursorArrival> = Vec::new();
                    if frame_tick_needed || had_msg {
                        let arrived_keys = map.tick_frame(dt, &new_moves);
                        arrivals = take_arrived_waiters(map, &arrived_keys);
                    }
                    for retry in std::mem::take(&mut retry_arrivals) {
                        if !retry.tx.is_closed()
                            && map.cursors.get(&retry.key).is_some_and(|rs| {
                                rs.move_seq == retry.move_seq && cursor_can_paint(rs)
                            })
                        {
                            arrivals.push(retry);
                        }
                    }
                    let pointer = if hover_poll_tick
                        || map
                            .cursors
                            .values()
                            .any(|rs| rs.core.session_badge_needs_hover_poll())
                    {
                        hardware_cursor_position()
                    } else {
                        None
                    };
                    let mut hover_changed = false;
                    if pointer.is_some() || hover_poll_tick {
                        for rs in map.cursors.values_mut() {
                            hover_changed |= rs.core.update_session_badge_hover(pointer);
                        }
                    }
                    let pinned = last_key
                        .as_ref()
                        .and_then(|k| map.cursors.get(k))
                        .map(|rs| rs.core.pinned_wid)
                        .unwrap_or(last_pinned);
                    let raise_unpinned = last_key
                        .as_ref()
                        .and_then(|k| map.cursors.get(k))
                        .is_some_and(cursor_is_externally_visible)
                        && pinned.is_none();
                    let next_frame_tick_needed = map.needs_frame_tick();
                    let next_hover_poll_needed = map
                        .cursors
                        .values()
                        .any(|rs| rs.core.session_badge_needs_hover_poll());
                    (
                        pinned,
                        raise_unpinned,
                        arrivals,
                        map.platform.surfaces.clone(),
                        map.platform.generation,
                        had_msg,
                        hover_changed,
                        next_frame_tick_needed,
                        next_hover_poll_needed,
                    )
                }
                None => break,
            }
        };

        // Repin: immediately on target change, then defensive every ~1 s while
        // the render loop is active. When quiescent, z-order is left unchanged
        // until the next command wakes the loop. Bundled into the frame payload
        // so ordering always applies on the main queue before layer flush and
        // arrival acknowledgement.
        let mut frame_z_order: Option<FrameZOrder> = None;
        if frame_tick_needed || had_msg {
            repin_frames += 1;
            let topology_changed = generation != last_generation;
            last_generation = generation;
            let pin_changed = pinned_wid != last_pinned;
            last_pinned = pinned_wid;
            let requested = REPIN_REQUESTED.swap(false, Ordering::AcqRel);
            if should_repin(
                pinned_wid,
                pin_changed || topology_changed,
                requested,
                repin_frames,
            ) {
                if let Some(target_wid) = pinned_wid {
                    let windows = crate::windows::visible_windows_without_spaces();
                    let raise_front = target_is_frontmost_visible_window(
                        target_wid,
                        crate::apps::frontmost_pid(),
                        &windows,
                    );
                    frame_z_order = Some(FrameZOrder::PinAbove {
                        windows: surfaces.iter().map(|surface| surface.win_ptr).collect(),
                        target_wid,
                        raise_front,
                    });
                }
                repin_frames = 0;
            } else if raise_unpinned
                || (topology_changed && pinned_wid.is_none() && {
                    RENDER
                        .lock()
                        .unwrap()
                        .as_ref()
                        .is_some_and(|map| map.cursors.values().any(cursor_is_externally_visible))
                })
            {
                // A direct move_cursor has no target window to pin against.
                // Raise the normal-level, click-through overlay without
                // activating the driver so a later foreground application
                // cannot cover a standalone session cursor.
                frame_z_order = Some(FrameZOrder::OrderFront {
                    windows: surfaces.iter().map(|surface| surface.win_ptr).collect(),
                });
                repin_frames = 0;
            } else if repin_frames >= 60 {
                repin_frames = 0;
            }
        }

        // ── Phase 2: composite one tile per display ─────────────────
        // Render only when a command arrived or the previous/next tick can
        // change pixels. A final frame is emitted as animations/fades finish so
        // the layer is left in the completed/cleared state before blocking.
        if had_msg
            || hover_changed
            || frame_tick_needed
            || next_frame_tick_needed
            || !arrivals.is_empty()
        {
            let tiles = {
                let guard = RENDER.lock().unwrap();
                let Some(map) = guard.as_ref() else {
                    break;
                };
                surfaces
                    .iter()
                    .map(|surface| (surface.layer_ptr, paint_tile_for(map, surface)))
                    .collect()
            };

            // Convert to CGImage and update layers on the main queue.
            if let Err(failed_arrivals) =
                dispatch_set_layer_contents(tiles, arrivals, frame_z_order, generation)
            {
                retry_arrivals = failed_arrivals
                    .into_iter()
                    .filter(|arrival| !arrival.tx.is_closed())
                    .collect();
                if !retry_arrivals.is_empty() {
                    next_frame_tick_needed = true;
                }
            }
        }

        frame_tick_needed = next_frame_tick_needed;
        hover_poll_needed = next_hover_poll_needed;
        if frame_tick_needed {
            // Sleep remainder of frame budget.
            let elapsed = Instant::now().duration_since(last_tick);
            if let Some(remaining) = target_frame_ms.checked_sub(elapsed) {
                std::thread::sleep(remaining);
            }
        }
    }
}

fn hardware_cursor_position() -> Option<(f64, f64)> {
    use core_graphics::{
        event::CGEvent,
        event_source::{CGEventSource, CGEventSourceStateID},
    };

    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState).ok()?;
    let event = CGEvent::new(source).ok()?;
    let location = event.location();
    Some((location.x, location.y))
}

fn cursor_is_externally_visible(state: &RenderState) -> bool {
    state.core.cfg.enabled
        && state.core.visible
        && !state.core.pinned_target_off_workspace
        && state.core.placed
        && finite_position(state.core.pos)
        && state.core.idle_alpha >= 0.004
}

struct LayerContents {
    layer: usize,
    image: usize,
    frame: [f64; 4],
    scale: f64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum FrameZOrder {
    PinAbove {
        windows: Vec<usize>,
        target_wid: u64,
        raise_front: bool,
    },
    OrderFront {
        windows: Vec<usize>,
    },
}

struct PendingFrame {
    layers: Vec<LayerContents>,
    arrivals: Vec<CursorArrival>,
    /// Cursor keys (and their `move_seq`) whose visible pixels were rasterized
    /// into non-null `CGImage`s in `layers`.
    painted_keys: HashMap<CursorKey, u64>,
    z_order: Option<FrameZOrder>,
    generation: u64,
}

fn release_layer_images(layers: Vec<LayerContents>) {
    extern "C" {
        fn CGImageRelease(image: *mut c_void);
    }
    for contents in layers {
        if contents.image != 0 {
            unsafe { CGImageRelease(contents.image as *mut c_void) };
        }
    }
}

/// Coalesce a rendered frame into the tail of the queue when the tail has no
/// live arrival waiters and shares the same topology generation, freeing
/// superseded images and preserving any pending z-order update. Closed waiters
/// (e.g. timed-out callers) are pruned before checking so stalled queues never
/// accumulate obsolete images. Frames carrying live arrival waiters remain
/// distinct until presented. Returns true when a new main-queue callback must
/// be scheduled.
fn enqueue_pending_frame(queue: &Mutex<PendingFrameQueue>, mut next: PendingFrame) -> bool {
    next.arrivals.retain(|arrival| !arrival.tx.is_closed());
    let mut guard = queue.lock().unwrap();
    let mut carried_z_order: Option<FrameZOrder> = None;
    let mut compacted = VecDeque::with_capacity(guard.frames.len() + 1);
    for mut frame in guard.frames.drain(..) {
        frame.arrivals.retain(|arrival| !arrival.tx.is_closed());
        if frame.arrivals.is_empty() && frame.generation == next.generation {
            release_layer_images(frame.layers);
            if frame.z_order.is_some() {
                carried_z_order = frame.z_order;
            }
        } else {
            if let Some(z_order) = carried_z_order.take() {
                if frame.z_order.is_none() {
                    frame.z_order = Some(z_order);
                }
            }
            compacted.push_back(frame);
        }
    }
    if next.z_order.is_none() {
        next.z_order = carried_z_order;
    }
    compacted.push_back(next);
    guard.frames = compacted;
    if guard.frames.len() > guard.scheduled_callbacks {
        guard.scheduled_callbacks += 1;
        true
    } else {
        false
    }
}

fn pop_pending_frame(queue: &Mutex<PendingFrameQueue>) -> Option<PendingFrame> {
    let mut guard = queue.lock().unwrap();
    guard.scheduled_callbacks = guard.scheduled_callbacks.saturating_sub(1);
    guard.frames.pop_front()
}

/// Apply window ordering on the AppKit main queue immediately before layer
/// contents are flushed so a coalesced frame can never overtake its own pin.
unsafe fn apply_frame_z_order(z_order: FrameZOrder) {
    use objc2::runtime::AnyObject;

    match z_order {
        FrameZOrder::PinAbove {
            windows,
            target_wid,
            raise_front,
        } => {
            for win_ptr in windows {
                let win = win_ptr as *mut AnyObject;
                // NSWindowAbove = 1; relativeTo: takes NSInteger (i64 on 64-bit)
                let _: () = objc2::msg_send![win, orderWindow: 1i64 relativeTo: target_wid as i64];
                if raise_front {
                    let _: () = objc2::msg_send![win, orderFrontRegardless];
                }
            }
        }
        FrameZOrder::OrderFront { windows } => {
            for win_ptr in windows {
                let win = win_ptr as *mut AnyObject;
                let _: () = objc2::msg_send![win, orderFrontRegardless];
            }
        }
    }
}

enum FramePresentation {
    Defer { stale: bool },
    Present { ready_arrivals: Vec<CursorArrival> },
}

/// Decide which arrival waiters a main-queue frame may acknowledge after
/// flushing. Stale or zero-surface frames defer waiters with a generation fence
/// until a newer-topology frame renders. Once a current-generation frame with
/// live surfaces renders, waiters whose `(key, move_seq)` hotspot is painted on
/// a surface are acknowledged, while waiters still unpainted on all current
/// surfaces (e.g. off-display destination or clear frame) are dropped so callers
/// receive a terminal non-presentation result instead of waiting indefinitely.
fn select_presented_arrivals(
    pending: &mut Vec<DeferredArrival>,
    mut arrivals: Vec<CursorArrival>,
    painted_keys: &HashMap<CursorKey, u64>,
    generation: u64,
    current_generation: u64,
    has_layers: bool,
) -> FramePresentation {
    arrivals.retain(|arrival| !arrival.tx.is_closed());
    pending.retain(|deferred| !deferred.arrival.tx.is_closed());

    let stale = generation != current_generation;
    if stale || !has_layers {
        let min_generation = current_generation.max(generation.saturating_add(1));
        pending.extend(arrivals.into_iter().map(|arrival| DeferredArrival {
            arrival,
            min_generation,
        }));
        return FramePresentation::Defer { stale };
    }

    let mut ready_arrivals = Vec::new();
    for arrival in arrivals {
        if painted_keys.get(&arrival.key) == Some(&arrival.move_seq) {
            ready_arrivals.push(arrival);
        }
        // Unpainted on this current-generation frame with live surfaces: drop
        // the sender to report terminal non-presentation.
    }

    let mut still_pending = Vec::with_capacity(pending.len());
    for deferred in pending.drain(..) {
        if generation < deferred.min_generation {
            still_pending.push(deferred);
        } else if painted_keys.get(&deferred.arrival.key) == Some(&deferred.arrival.move_seq) {
            ready_arrivals.push(deferred.arrival);
        }
        // Otherwise a current-generation frame at/after min_generation finished
        // without painting this movement: drop the sender as non-presented.
    }
    *pending = still_pending;

    FramePresentation::Present { ready_arrivals }
}

/// Prepare a frame for the main queue. An empty tile clears that display.
/// Returns `Err(arrivals)` if `pixmap_to_cgimage` fails so the render loop can
/// retry privately without exposing waiters to older already-queued callbacks.
fn dispatch_set_layer_contents(
    tiles: Vec<(usize, Option<PaintTile>)>,
    arrivals: Vec<CursorArrival>,
    z_order: Option<FrameZOrder>,
    generation: u64,
) -> Result<(), Vec<CursorArrival>> {
    let mut layers: Vec<LayerContents> = Vec::with_capacity(tiles.len());
    let mut painted_keys: HashMap<CursorKey, u64> = HashMap::new();
    for (layer, tile) in tiles {
        let (image, frame, scale) = match tile {
            Some(tile) => match pixmap_to_cgimage(&tile.pixmap) {
                Some(image) => {
                    painted_keys.extend(tile.painted_keys);
                    (image, tile.frame, tile.scale)
                }
                None => {
                    release_layer_images(layers);
                    if z_order.is_some() {
                        REPIN_REQUESTED.store(true, Ordering::Release);
                    }
                    request_redraw();
                    return Err(arrivals);
                }
            },
            None => (0, [0.0; 4], 1.0),
        };
        layers.push(LayerContents {
            layer,
            image,
            frame,
            scale,
        });
    }
    let should_dispatch = enqueue_pending_frame(
        &PENDING_FRAMES,
        PendingFrame {
            layers,
            arrivals,
            painted_keys,
            z_order,
            generation,
        },
    );
    if !should_dispatch {
        return Ok(());
    }

    #[link(name = "System", kind = "framework")]
    extern "C" {
        static _dispatch_main_q: u8;
        fn dispatch_async_f(
            queue: *const c_void,
            context: *mut c_void,
            work: unsafe extern "C" fn(*mut c_void),
        );
    }

    unsafe extern "C" fn set_contents_cb(_ctx: *mut c_void) {
        use objc2::runtime::AnyObject;
        use objc2::{class, msg_send};
        use objc2_foundation::{NSPoint, NSRect, NSSize};

        let Some(PendingFrame {
            layers,
            arrivals,
            painted_keys,
            z_order,
            generation,
        }) = pop_pending_frame(&PENDING_FRAMES)
        else {
            return;
        };
        let current_generation = TOPOLOGY.load(Ordering::Acquire);
        let ready_arrivals = {
            let mut pending = PENDING_PRESENTATIONS.lock().unwrap();
            match select_presented_arrivals(
                &mut pending,
                arrivals,
                &painted_keys,
                generation,
                current_generation,
                !layers.is_empty(),
            ) {
                FramePresentation::Defer { stale } => {
                    drop(pending);
                    release_layer_images(layers);
                    if z_order.is_some() {
                        REPIN_REQUESTED.store(true, Ordering::Release);
                    }
                    if stale {
                        request_redraw();
                    }
                    return;
                }
                FramePresentation::Present { ready_arrivals } => ready_arrivals,
            }
        };
        if let Some(z_order) = z_order {
            apply_frame_z_order(z_order);
        }
        let _: () = msg_send![class!(CATransaction), begin];
        let _: () = msg_send![class!(CATransaction), setDisableActions: true];
        for contents in &layers {
            let layer = contents.layer as *mut AnyObject;
            let [x, top, w, h] = contents.frame;
            if contents.image != 0 {
                let root: *mut AnyObject = msg_send![layer, superlayer];
                let flipped: bool = msg_send![root, isGeometryFlipped];
                let bounds: NSRect = msg_send![root, bounds];
                let y = if flipped {
                    top
                } else {
                    bounds.size.height - top - h
                };
                let frame = NSRect::new(NSPoint::new(x, y), NSSize::new(w, h));
                let _: () = msg_send![layer, setContentsScale: contents.scale];
                let _: () = msg_send![layer, setFrame: frame];
            }
            let image = contents.image as *mut AnyObject;
            let _: () = msg_send![layer, setContents: image];
        }
        let _: () = msg_send![class!(CATransaction), commit];
        let _: () = msg_send![class!(CATransaction), flush];
        release_layer_images(layers);
        for arrival in ready_arrivals {
            let _ = arrival.tx.send(ArrivalOutcome::Presented);
        }
    }

    unsafe {
        let main_queue = &raw const _dispatch_main_q as *const c_void;
        dispatch_async_f(main_queue, std::ptr::null_mut(), set_contents_cb);
    }
    Ok(())
}

/// Order the overlay NSWindow just above `target_wid` in the global window
/// server list.  Called from the render thread; dispatches to the main queue
/// (AppKit must be used on the main thread).
///
/// `NSWindowAbove = 1`; `orderWindow:relativeTo:` accepts any CGWindowID as
/// the `relativeTo` argument — it works cross-application via CGS.
fn target_is_frontmost_visible_window(
    target_wid: u64,
    frontmost_pid: Option<i32>,
    windows: &[crate::windows::WindowInfo],
) -> bool {
    let Some(target) = windows
        .iter()
        .find(|window| u64::from(window.window_id) == target_wid)
    else {
        return false;
    };
    if !target.is_on_screen || target.layer != 0 || frontmost_pid != Some(target.pid) {
        return false;
    }

    windows
        .iter()
        .filter(|window| {
            window.is_on_screen
                && window.layer == 0
                && window.pid == target.pid
                && window.bounds.width > 1.0
                && window.bounds.height > 1.0
        })
        .max_by_key(|window| window.z_index)
        .is_some_and(|window| u64::from(window.window_id) == target_wid)
}

/// Create a `CGImage` from a `tiny_skia::Pixmap` (premultiplied RGBA).
/// Returns a `+1` retained pointer that the caller must release.
fn pixmap_to_cgimage(pixmap: &tiny_skia::Pixmap) -> Option<usize> {
    let w = pixmap.width() as usize;
    let h = pixmap.height() as usize;
    if w == 0 || h == 0 {
        return None;
    }

    let data = pixmap.data();
    let bytes_per_row = w * 4;

    // tiny-skia produces premultiplied RGBA with bytes in memory order [R, G, B, A].
    // CGImage flag breakdown (Apple CGBitmapInfo / CGImageAlphaInfo enums):
    //   kCGImageAlphaPremultipliedLast = 0x0001  → alpha is the LAST channel  (RGBA)
    //   kCGImageAlphaPremultipliedFirst = 0x0002 → alpha is the FIRST channel (ARGB)  ← NOT what we want
    //   kCGBitmapByteOrder32Big        = 0x4000  → big-endian 32-bit pixel,
    //     so memory order is the same as component order (bytes = [R, G, B, A]).
    // Combined: kCGImageAlphaPremultipliedLast | kCGBitmapByteOrder32Big = 0x4001
    // This correctly maps tiny-skia's [R, G, B, A] bytes to the display RGB channels.
    const BITMAP_INFO: u32 = 0x0001 | 0x4000; // kCGImageAlphaPremultipliedLast | kCGBitmapByteOrder32Big

    // Release callback: CGDataProvider calls this when it is done with the buffer.
    // `info` is the Box<Vec<u8>> we passed as the `info` argument below.
    unsafe extern "C" fn release_pixel_data(info: *mut c_void, _data: *const c_void, _size: usize) {
        // Re-box and drop to free the buffer.
        drop(Box::from_raw(info as *mut Vec<u8>));
    }

    unsafe {
        extern "C" {
            fn CGColorSpaceCreateDeviceRGB() -> *mut c_void;
            fn CGColorSpaceRelease(cs: *mut c_void);
            fn CGDataProviderCreateWithData(
                info: *mut c_void,
                data: *const c_void,
                size: usize,
                release_data: Option<unsafe extern "C" fn(*mut c_void, *const c_void, usize)>,
            ) -> *mut c_void;
            fn CGDataProviderRelease(provider: *mut c_void);
            fn CGImageCreate(
                width: usize,
                height: usize,
                bits_per_component: usize,
                bits_per_pixel: usize,
                bytes_per_row: usize,
                color_space: *mut c_void,
                bitmap_info: u32,
                provider: *mut c_void,
                decode: *const f64,
                should_interpolate: bool,
                intent: u32,
            ) -> *mut c_void;
        }

        // Copy the pixel data into a heap Vec; the data provider will own it
        // and free it via release_pixel_data when the CGImage is released.
        let copied: Vec<u8> = data.to_vec();
        let len = copied.len();
        let ptr = copied.as_ptr();
        // Leak the Vec into a raw Box so we can pass it as the `info` opaque pointer.
        let copied_box: *mut Vec<u8> = Box::into_raw(Box::new(copied));

        let cs = CGColorSpaceCreateDeviceRGB();
        let provider = CGDataProviderCreateWithData(
            copied_box as *mut c_void,
            ptr as *const c_void,
            len,
            Some(release_pixel_data), // frees copied_box when provider is released
        );
        let img = CGImageCreate(
            w,
            h,
            8,  // bits_per_component
            32, // bits_per_pixel
            bytes_per_row,
            cs,
            BITMAP_INFO,
            provider,
            std::ptr::null(),
            false,
            0, // kCGRenderingIntentDefault
        );

        CGColorSpaceRelease(cs);
        CGDataProviderRelease(provider);
        // Do NOT drop copied_box here — release_pixel_data owns it now.

        if img.is_null() {
            None
        } else {
            Some(img as usize)
        }
    }
}

// ── Headless unit tests for the keyed render collection ───────────────────
//
// These prove the per-session ownership data model, the session_end removal
// lifecycle, the "default" guard, and per-key arrival isolation WITHOUT any
// AppKit / NSWindow. The on-screen rendering (CGImage / CALayer setContents)
// still needs a real display and is verified separately on the macOS VM.

#[cfg(test)]
mod tests {
    use super::*;

    /// A raised target window must get the overlay back above it at once,
    /// even with no pin change and a parked render loop; nothing re-orders
    /// an overlay that has no pin target.
    #[test]
    fn a_requested_repin_reorders_the_overlay_above_its_target() {
        assert!(should_repin(Some(7), false, true, 0));
        assert!(should_repin(Some(7), true, false, 0));
        assert!(should_repin(Some(7), false, false, 60));
        assert!(!should_repin(Some(7), false, false, 1));
        assert!(!should_repin(None, false, true, 60));
    }

    /// A human-origin session (a Cua Spaces viewer's relayed input) never
    /// reaches the renderer; an agent's session does. The rule itself lives
    /// in `cua_driver_core::agent_cursor`.
    #[test]
    fn human_origin_sessions_draw_no_agent_cursor() {
        use cua_driver_core::agent_cursor::{set_input_origin, InputOrigin};
        let human = "overlay-test-human-origin-session";
        assert!(draws_cursor(human));
        set_input_origin(human, InputOrigin::Human);
        assert!(!draws_cursor(human));
        assert!(draws_cursor("overlay-test-agent-session"));
        assert!(!draws_cursor(""));
        set_input_origin(human, InputOrigin::Agent);
        assert!(draws_cursor(human));
    }
    use std::collections::{HashMap, HashSet};

    // The keyed lifecycle, sentinel seed, and shared frame-tick predicate are
    // covered once in `cursor_overlay::render_map`. These tests cover only the
    // macOS adapter: window ordering, external visibility, and the macOS
    // frame-tick terms layered on the shared predicate.

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
    }

    /// cua-spacesd `serve` initialized the overlay (a GUI session) but never
    /// ran its AppKit loop, and the first animated click waited forever for
    /// an arrival only the render loop fires, wedging the driver.
    #[test]
    fn animate_without_a_render_loop_never_waits() {
        init(CursorConfig {
            enabled: true,
            ..CursorConfig::default()
        });
        assert!(!render_loop_running());
        let done = runtime().block_on(async {
            tokio::time::timeout(
                Duration::from_secs(2),
                animate_cursor_to("session-no-loop".to_owned(), 240.0, 180.0),
            )
            .await
        });
        assert!(
            done.is_ok(),
            "animate_cursor_to waited for a render loop that is not running"
        );
    }

    /// A cursor turned off with `set_agent_cursor_enabled(false)` after it was
    /// shown never registers a glide waiter, so the action does not wait for
    /// an arrival the hidden cursor never reports (#4276).
    static CMD_RX_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn a_cursor_turned_off_at_runtime_registers_no_glide_wait() {
        let mut map = empty_map();
        placed(&mut map, "sess-runtime");

        // Disabled cursor resolves immediately as NotApplicable without binding a waiter.
        apply_msg(
            &mut map,
            OverlayMsg::Cmd(KeyedOverlayCommand {
                key: "sess-runtime".into(),
                cmd: OverlayCommand::SetEnabled(false),
            }),
        );
        let (tx_off, mut rx_off) = tokio::sync::oneshot::channel();
        apply_mac_msg(
            &mut map,
            MacMsg::MoveWithArrival {
                key: "sess-runtime".into(),
                cmd: OverlayCommand::MoveTo {
                    x: 40.0,
                    y: 40.0,
                    end_heading_radians: std::f64::consts::FRAC_PI_4,
                    target: None,
                },
                arrival: tx_off,
            },
        );
        assert_eq!(rx_off.try_recv(), Ok(ArrivalOutcome::NotApplicable));
        assert!(map.cursors["sess-runtime"].arrival_tx.is_none());

        // Queued SetEnabled(true) followed immediately by MoveWithArrival applies
        // in FIFO order on the render thread and binds the arrival waiter.
        apply_msg(
            &mut map,
            OverlayMsg::Cmd(KeyedOverlayCommand {
                key: "sess-runtime".into(),
                cmd: OverlayCommand::SetEnabled(true),
            }),
        );
        let (tx_on, mut rx_on) = tokio::sync::oneshot::channel();
        apply_mac_msg(
            &mut map,
            MacMsg::MoveWithArrival {
                key: "sess-runtime".into(),
                cmd: OverlayCommand::MoveTo {
                    x: 60.0,
                    y: 60.0,
                    end_heading_radians: std::f64::consts::FRAC_PI_4,
                    target: None,
                },
                arrival: tx_on,
            },
        );
        assert!(map.cursors["sess-runtime"].arrival_tx.is_some());
        assert!(matches!(
            rx_on.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn enable_followed_by_move_queues_both_in_fifo_order_even_while_disabled() {
        let _serial = CMD_RX_TEST_LOCK.lock().unwrap();
        init(CursorConfig {
            enabled: true,
            ..CursorConfig::default()
        });
        let key = "session-enable-then-move";
        let drain_msgs = || {
            let mut msgs = Vec::new();
            let guard = CMD_RX_CELL.lock().unwrap();
            if let Some(rx) = guard.as_ref() {
                while let Ok(msg) = rx.try_recv() {
                    msgs.push(msg);
                }
            }
            msgs
        };
        drain_msgs();
        let rt = runtime();
        rt.block_on(animate_cursor_to(key.to_owned(), 100.0, 100.0));
        let _ = drain_msgs();
        {
            let mut guard = RENDER.lock().unwrap();
            guard
                .as_mut()
                .unwrap()
                .apply_command(key.to_owned(), OverlayCommand::SetEnabled(false));
        }

        // Caller queues SetEnabled(true) and immediately moves before the render
        // thread consumes SetEnabled(true). Both must arrive in FIFO order.
        send_command(key.to_owned(), OverlayCommand::SetEnabled(true));
        let outcome = rt.block_on(animate_cursor_to_outcome(key.to_owned(), 150.0, 150.0));
        assert_eq!(outcome, ArrivalOutcome::NotApplicable);
        let mut saw_enable = false;
        let mut saw_move = false;
        for msg in drain_msgs() {
            match &msg {
                MacMsg::Overlay(OverlayMsg::Cmd(KeyedOverlayCommand {
                    key: msg_key,
                    cmd: OverlayCommand::SetEnabled(true),
                })) if msg_key == key => saw_enable = true,
                MacMsg::MoveWithArrival { key: msg_key, .. } if msg_key == key => {
                    assert!(saw_enable, "SetEnabled(true) must precede MoveWithArrival");
                    saw_move = true;
                }
                _ => {}
            }
        }
        assert!(saw_move, "move must queue behind SetEnabled(true)");
    }

    #[test]
    fn arrival_wait_requires_presentation_when_the_loop_runs() {
        let rt = runtime();
        let (_tx, rx) = tokio::sync::oneshot::channel::<()>();
        assert!(!rt.block_on(wait_for_arrival(rx, false)));
        rt.block_on(async {
            let (tx, rx) = tokio::sync::oneshot::channel::<()>();
            let mut arrival = Box::pin(wait_for_arrival(rx, true));
            std::future::poll_fn(|cx| {
                use std::future::Future;
                assert!(arrival.as_mut().poll(cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            tx.send(()).unwrap();
            assert!(arrival.await);
            let (tx, rx) = tokio::sync::oneshot::channel::<()>();
            drop(tx);
            assert!(!wait_for_arrival(rx, true).await);
        });
    }

    #[test]
    fn a_batched_step_still_waits_for_presented_arrival() {
        use cua_driver_core::step_pacing::{scope, StepPacing};
        runtime().block_on(scope(StepPacing::Batched, async {
            let (tx, rx) = tokio::sync::oneshot::channel::<()>();
            let mut arrival = Box::pin(await_arrival(rx, true));
            std::future::poll_fn(|cx| {
                use std::future::Future;
                assert!(arrival.as_mut().poll(cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            tx.send(()).unwrap();
            assert!(arrival.await);
        }));
    }

    fn window(window_id: u32, pid: i32, z_index: usize) -> crate::windows::WindowInfo {
        crate::windows::WindowInfo {
            window_id,
            pid,
            app_name: format!("app-{pid}"),
            title: String::new(),
            bounds: crate::windows::WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 800.0,
                height: 600.0,
            },
            layer: 0,
            z_index,
            is_on_screen: true,
            current_space_id: None,
            on_current_space: None,
            space_ids: None,
        }
    }

    fn surface(frame: ScreenFrame, backing_scale: f64) -> Surface {
        Surface {
            frame,
            backing_scale,
            layer_ptr: 0,
            win_ptr: 0,
            window_id: 0,
            display_id: 0,
        }
    }

    fn empty_map() -> RenderMap {
        RenderMap::new(
            CursorConfig::default(),
            MacScreen {
                surfaces: vec![surface(ScreenFrame::new(0.0, 0.0, 100.0, 100.0), 1.0)],
                generation: 0,
            },
        )
    }

    fn placed<'a>(map: &'a mut RenderMap, key: &str) -> &'a mut RenderState {
        let frame = Some(ScreenFrame::new(0.0, 0.0, 100.0, 100.0));
        assert!(map.seed_start_if_unplaced(key, 60.0, 60.0, frame));
        map.cursors.get_mut(key).unwrap()
    }

    #[test]
    fn tiles_render_on_negative_and_lower_displays_at_each_backing_scale() {
        for (x, y) in [(-400.0, 0.0), (0.0, -300.0), (0.0, 820.0), (1180.0, 0.0)] {
            for scale in [1.0, 2.0] {
                let mut map = empty_map();
                placed(&mut map, "sessA").core.pos = (x + 150.0, y + 150.0);
                let surface = surface(ScreenFrame::new(x, y, 400.0, 300.0), scale);
                let tile = paint_tile_for(&map, &surface).expect("secondary display must paint");
                assert!(tile.pixmap.pixels().iter().any(|p| p.alpha() > 0));
                assert!(tile.frame[0] >= 0.0 && tile.frame[1] >= 0.0);
                assert!(tile.frame[0] + tile.frame[2] <= 400.0);
                assert_eq!(tile.pixmap.width(), (tile.frame[2] * scale).ceil() as u32);
                assert_eq!(tile.pixmap.height(), (tile.frame[3] * scale).ceil() as u32);
            }
        }
    }

    #[test]
    fn cross_display_art_paints_both_sides_and_clears_departed_display() {
        let mut map = empty_map();
        placed(&mut map, "sessA").core.pos = (-2.0, 50.0);
        let left = surface(ScreenFrame::new(-400.0, 0.0, 400.0, 300.0), 2.0);
        let right = surface(ScreenFrame::new(0.0, 0.0, 400.0, 300.0), 1.0);
        for surface in [&left, &right] {
            let tile = paint_tile_for(&map, surface).unwrap();
            assert!(
                tile.pixmap.pixels().iter().any(|p| p.alpha() > 0),
                "cursor crossing seam must not clip"
            );
        }
        map.cursors.get_mut("sessA").unwrap().core.pos = (200.0, 150.0);
        assert!(paint_tile_for(&map, &left).is_none());
        assert!(paint_tile_for(&map, &right).is_some());
    }

    /// The top-left corner of a tile's painted pixels, in global points.
    fn painted_origin(tile: &PaintTile, surface: &Surface) -> (f64, f64) {
        let width = tile.pixmap.width() as usize;
        let (col, row) = tile
            .pixmap
            .pixels()
            .iter()
            .enumerate()
            .filter(|(_, p)| p.alpha() > 128)
            .fold((usize::MAX, usize::MAX), |(c, r), (i, _)| {
                (c.min(i % width), r.min(i / width))
            });
        assert_ne!(col, usize::MAX, "tile paints");
        (
            surface.frame.x + tile.frame[0] + col as f64 / tile.scale,
            surface.frame.y + tile.frame[1] + row as f64 / tile.scale,
        )
    }

    /// trycua/cua#4907: with a 1728x1117 @2x primary and a 5120x1440 @1x
    /// display at (-4333, -1440), the cursor sits at the same offset from its
    /// target on either display as on a zero-origin display of that scale,
    /// and only the display holding the target paints it.
    #[test]
    fn cursor_lands_on_target_on_an_upper_left_mixed_scale_display() {
        let primary = surface(ScreenFrame::new(0.0, 0.0, 1728.0, 1117.0), 2.0);
        let external = surface(ScreenFrame::new(-4333.0, -1440.0, 5120.0, 1440.0), 1.0);
        let paint_at = |surface: &Surface, (x, y): (f64, f64)| {
            let mut map = empty_map();
            let core = &mut placed(&mut map, "sessA").core;
            core.pos = cursor_overlay::anchor_for_pointer(x, y, core.heading);
            let tile = paint_tile_for(&map, surface);
            (map, tile)
        };
        for (target, owner, other) in [
            ((800.0, 500.0), &primary, &external),
            ((-2000.0, -700.0), &external, &primary),
            ((-4000.0, -1400.0), &external, &primary),
        ] {
            let (map, tile) = paint_at(owner, target);
            assert!(paint_tile_for(&map, other).is_none(), "{target:?}");
            let tile = tile.expect("the display holding the target paints");
            assert_eq!(tile.scale, owner.backing_scale);
            let painted = painted_origin(&tile, owner);

            let reference = surface(
                ScreenFrame::new(0.0, 0.0, 400.0, 300.0),
                owner.backing_scale,
            );
            let (_, ref_tile) = paint_at(&reference, (200.0, 150.0));
            let ref_painted = painted_origin(&ref_tile.unwrap(), &reference);
            let expected = (
                target.0 + ref_painted.0 - 200.0,
                target.1 + ref_painted.1 - 150.0,
            );
            assert!(
                (painted.0 - expected.0).abs() <= 0.5 && (painted.1 - expected.1).abs() <= 0.5,
                "painted at {painted:?}, expected {expected:?} for target {target:?}"
            );
        }
    }

    #[test]
    fn frontmost_target_can_raise_overlay_without_covering_another_app() {
        let target_pid = 100;
        let mut windows = vec![window(10, target_pid, 20), window(11, 200, 10)];
        // WindowServer may retain another app's window ahead in its global
        // list; the active app identity is the authoritative cross-app guard.
        windows[1].z_index = 30;
        assert!(target_is_frontmost_visible_window(
            10,
            Some(target_pid),
            &windows,
        ));

        // A different foreground app blocks the fallback raise.
        assert!(!target_is_frontmost_visible_window(10, Some(200), &windows,));

        // So does another visible window belonging to the active target app.
        windows.push(window(13, target_pid, 40));
        assert!(!target_is_frontmost_visible_window(
            10,
            Some(target_pid),
            &windows,
        ));
    }

    #[test]
    fn screen_owner_follows_the_tip_at_edges_and_negative_display_origins() {
        let mut map = empty_map();
        let mut right = map.platform.surfaces[0];
        right.frame = ScreenFrame::new(100.0, 0.0, 100.0, 100.0);
        map.platform.surfaces.push(right);
        let core = &mut placed(&mut map, "edge").core;
        core.pos = (
            100.0 + 16.0 * core.heading.cos(),
            50.0 + 16.0 * core.heading.sin(),
        );
        let frame = cursor_screen(&map.platform.surfaces, &map.cursors["edge"])
            .unwrap()
            .frame;
        assert_eq!(
            frame.x, 100.0,
            "a shared edge belongs to the display containing the tip"
        );
        map.cursors.get_mut("edge").unwrap().core.pos = (211.0, 111.0);
        assert_eq!(
            cursor_screen(&map.platform.surfaces, &map.cursors["edge"])
                .unwrap()
                .frame
                .x,
            100.0
        );
        map.platform.surfaces[0].frame = ScreenFrame::new(-300.0, -200.0, 100.0, 100.0);
        map.cursors.get_mut("edge").unwrap().core.pos = (-250.0, -150.0);
        assert_eq!(
            cursor_screen(&map.platform.surfaces, &map.cursors["edge"])
                .unwrap()
                .frame
                .x,
            -300.0
        );
    }

    #[test]
    fn only_enabled_on_screen_cursor_is_externally_visible() {
        let mut map = empty_map();
        assert!(!cursor_is_externally_visible(&map.cursors["default"]));

        placed(&mut map, "sessA");
        assert!(cursor_is_externally_visible(&map.cursors["sessA"]));
        map.cursors.get_mut("sessA").unwrap().core.placed = false;
        assert!(!cursor_is_externally_visible(&map.cursors["sessA"]));
        map.cursors.get_mut("sessA").unwrap().core.placed = true;

        map.cursors.get_mut("sessA").unwrap().core.cfg.enabled = false;
        assert!(!cursor_is_externally_visible(&map.cursors["sessA"]));
    }

    #[test]
    fn a_cursor_on_a_negative_display_remains_externally_visible() {
        let mut map = empty_map();
        map.platform.surfaces.push(Surface {
            frame: ScreenFrame::new(-300.0, 0.0, 300.0, 100.0),
            display_id: 1,
            ..map.platform.surfaces[0]
        });
        let state = placed(&mut map, "sessA");
        state.core.pos = (-200.0, 30.0);
        state.core.session_label = Some("A".into());
        assert!(cursor_is_externally_visible(&map.cursors["sessA"]));
        assert!(paint_tile(&map).is_none());
        assert!(paint_tile_for(&map, &map.platform.surfaces[1]).is_some());
        map.cursors
            .get_mut("sessA")
            .unwrap()
            .core
            .pinned_target_off_workspace = true;
        assert!(!cursor_is_externally_visible(&map.cursors["sessA"]));
    }

    /// Painting at the tile's origin rounds sub-pixel coordinates apart from
    /// the full-screen paint, which moves an antialiased edge by at most one
    /// of its 16 coverage samples.
    const COVERAGE_SAMPLE: u8 = 17;

    fn assert_tile_matches_full_screen(map: &RenderMap) {
        let surface = &map.platform.surfaces[0];
        let scale = surface.backing_scale;
        let mut full = tiny_skia::Pixmap::new(
            (surface.frame.width * scale) as u32,
            (surface.frame.height * scale) as u32,
        )
        .unwrap();
        paint_main_screen(&mut full, map, (0.0, 0.0));
        let tile = paint_tile(map);
        let width = full.width() as usize;
        for (i, pixel) in full.pixels().iter().enumerate() {
            let (x, y) = (i % width, i / width);
            let in_tile = tile.as_ref().and_then(|tile| {
                let tx = x.checked_sub((tile.frame[0] * scale) as usize)?;
                let ty = y.checked_sub((tile.frame[1] * scale) as usize)?;
                (tx < tile.pixmap.width() as usize && ty < tile.pixmap.height() as usize)
                    .then(|| tile.pixmap.pixels()[ty * tile.pixmap.width() as usize + tx])
            });
            match in_tile {
                Some(tile_pixel) => {
                    let channels = |p: tiny_skia::PremultipliedColorU8| {
                        [p.red(), p.green(), p.blue(), p.alpha()]
                    };
                    let close = channels(tile_pixel)
                        .into_iter()
                        .zip(channels(*pixel))
                        .all(|(a, b)| a.abs_diff(b) <= COVERAGE_SAMPLE);
                    assert!(close, "pixel ({x}, {y}): {tile_pixel:?} vs {pixel:?}");
                }
                None => assert_eq!(pixel.alpha(), 0, "pixel ({x}, {y}) outside the tile"),
            }
        }
    }

    /// The tile holds every pixel the full-screen paint draws: cursor, badge,
    /// glide and click effects, also where the screen edge
    /// clamps the badge.
    #[test]
    fn the_tile_holds_every_pixel_of_the_full_screen_paint() {
        let starts = [(200.0, 150.0), (3.0, 4.0), (397.0, 296.0), (-30.0, 150.0)];
        let mut badge_frames = 0;
        let mut effect_frames = 0;
        for scale in [1.0, 2.0] {
            for (x, y) in starts {
                for label in [None, Some("a session with a long name")] {
                    {
                        let mut map = RenderMap::new(
                            CursorConfig::default(),
                            MacScreen {
                                surfaces: vec![Surface {
                                    frame: ScreenFrame::new(0.0, 0.0, 400.0, 300.0),
                                    backing_scale: scale,
                                    layer_ptr: 0,
                                    win_ptr: 0,
                                    window_id: 0,
                                    display_id: 0,
                                }],
                                generation: 0,
                            },
                        );
                        let frame = Some(ScreenFrame::new(0.0, 0.0, 400.0, 300.0));
                        assert!(map.seed_start_if_unplaced("sessA", x, y, frame));
                        let cursor = map.cursors.get_mut("sessA").unwrap();
                        // Every motion effect is opt-in; turn them all on so the
                        // tile must hold them.
                        cursor.core.options_override = Some(cursor_overlay::CursorOptions::ALL_ON);
                        cursor.core.motion.effects = cursor_overlay::MotionEffects {
                            trail: Some(true),
                            glow: Some(true),
                            magnet: Some(true),
                            ripple: Some(true),
                            squish: Some(true),
                        };
                        if let Some(label) = label {
                            cursor.core.badge_mode_override =
                                Some(cursor_overlay::BadgeMode::Verbose);
                            cursor.apply_command(OverlayCommand::SetSessionLabel(label.to_owned()));
                        }
                        cursor.apply_command(OverlayCommand::MoveTo {
                            x: 400.0 - x,
                            y: 300.0 - y,
                            end_heading_radians: 0.0,
                            target: None,
                        });
                        for step in 0..40 {
                            if step == 20 {
                                let cursor = map.cursors.get_mut("sessA").unwrap();
                                let (x, y) = cursor.core.pos;
                                cursor.apply_command(OverlayCommand::ClickPulse { x, y });
                            }
                            map.tick_all(1.0 / 60.0);
                            if step % 4 == 1 {
                                badge_frames += usize::from(
                                    map.cursors["sessA"].core.session_badge_is_visible(),
                                );
                                effect_frames += usize::from(
                                    map.cursors["sessA"].core.effect_bounds().is_some(),
                                );
                                assert_tile_matches_full_screen(&map);
                            }
                        }
                    }
                }
            }
        }
        assert!(badge_frames > 0, "no frame showed the session badge");
        assert!(effect_frames > 0, "no frame played a motion effect");
    }

    #[test]
    fn custom_theme_bounds_cover_geometry_without_full_screen_overpaint() {
        let mut map = empty_map();
        placed(&mut map, "sessA");
        map.platform.surfaces[0].frame = ScreenFrame::new(0.0, 0.0, 1440.0, 900.0);

        let mut compact = (*cursor_overlay::embedded_default_theme()).clone();
        compact.id = "com.example.compact".into();
        map.cursors.get_mut("sessA").unwrap().core.theme = Some(std::sync::Arc::new(compact));
        let bounds = paint_bounds(&map).expect("compact custom theme paints");
        assert_ne!(bounds, [0.0, 0.0, 1440.0, 900.0]);
        assert!(
            bounds[2] - bounds[0] < 350.0,
            "tile width stayed compact: {bounds:?}"
        );
        assert!(
            bounds[3] - bounds[1] < 350.0,
            "tile height stayed compact: {bounds:?}"
        );
        assert_tile_matches_full_screen(&map);

        let mut wide = (*cursor_overlay::embedded_default_theme()).clone();
        wide.id = "com.example.wide".into();
        if let Some(anim) = wide.actions.get_mut("idle") {
            if let Some(frame) = anim.frames.first_mut() {
                frame.commands.push(cursor_overlay::CompiledDrawCommand {
                    geometries: vec![cursor_overlay::CompiledGeometry::Rectangle {
                        center: [2000.0, 2000.0],
                        size: [100.0, 100.0],
                        roundness: 0.0,
                    }],
                    transform: cursor_overlay::CompiledTransform::default(),
                    opacity: 1.0,
                    fill: Some([255, 0, 0, 255]),
                    stroke: None,
                });
            }
        }
        map.cursors.get_mut("sessA").unwrap().core.theme = Some(std::sync::Arc::new(wide));
        let wide_bounds = paint_bounds(&map).expect("wide custom theme paints");
        assert!(
            wide_bounds[2] - wide_bounds[0] > 800.0,
            "wide theme expanded bounds: {wide_bounds:?}"
        );
        assert_tile_matches_full_screen(&map);
    }

    #[test]
    fn pending_frame_coalescing_preserves_z_order_and_never_clobbers_arrival_frames() {
        let queue = Mutex::new(PendingFrameQueue::new());
        let (tx_arrive, mut rx_arrive) = tokio::sync::oneshot::channel();

        assert!(enqueue_pending_frame(
            &queue,
            PendingFrame {
                layers: vec![LayerContents {
                    layer: 1,
                    image: 0,
                    frame: [0.0; 4],
                    scale: 2.0,
                }],
                arrivals: vec![],
                painted_keys: HashMap::new(),
                z_order: Some(FrameZOrder::PinAbove {
                    windows: vec![10],
                    target_wid: 42,
                    raise_front: false,
                }),
                generation: 1,
            },
        ));
        assert!(!enqueue_pending_frame(
            &queue,
            PendingFrame {
                layers: vec![LayerContents {
                    layer: 2,
                    image: 0,
                    frame: [10.0, 20.0, 64.0, 64.0],
                    scale: 2.0,
                }],
                arrivals: vec![CursorArrival {
                    key: "sessA".into(),
                    move_seq: 1,
                    tx: tx_arrive,
                }],
                painted_keys: HashMap::from([("sessA".into(), 1)]),
                z_order: None,
                generation: 1,
            },
        ));
        assert!(enqueue_pending_frame(
            &queue,
            PendingFrame {
                layers: vec![LayerContents {
                    layer: 3,
                    image: 0,
                    frame: [0.0; 4],
                    scale: 2.0,
                }],
                arrivals: vec![],
                painted_keys: HashMap::new(),
                z_order: None,
                generation: 1,
            },
        ));

        assert_eq!(queue.lock().unwrap().frames.len(), 2);
        assert_eq!(queue.lock().unwrap().scheduled_callbacks, 2);
        let first = pop_pending_frame(&queue).unwrap();
        assert_eq!(first.layers[0].layer, 2);
        assert_eq!(
            first.z_order,
            Some(FrameZOrder::PinAbove {
                windows: vec![10],
                target_wid: 42,
                raise_front: false,
            })
        );
        assert_eq!(first.arrivals.len(), 1);
        for arrival in first.arrivals {
            let _ = arrival.tx.send(ArrivalOutcome::Presented);
        }
        assert_eq!(rx_arrive.try_recv(), Ok(ArrivalOutcome::Presented));

        let second = pop_pending_frame(&queue).unwrap();
        assert_eq!(second.layers[0].layer, 3);
        assert!(second.arrivals.is_empty());
        assert_eq!(queue.lock().unwrap().scheduled_callbacks, 0);
    }

    #[test]
    fn closed_arrival_waiters_do_not_block_coalescing_or_accumulate_callbacks() {
        let queue = Mutex::new(PendingFrameQueue::new());
        let mut scheduled_count = 0usize;
        let (tx_first, rx_first) = tokio::sync::oneshot::channel();
        if enqueue_pending_frame(
            &queue,
            PendingFrame {
                layers: vec![LayerContents {
                    layer: 1,
                    image: 0,
                    frame: [0.0; 4],
                    scale: 2.0,
                }],
                arrivals: vec![CursorArrival {
                    key: "sessA".into(),
                    move_seq: 1,
                    tx: tx_first,
                }],
                painted_keys: HashMap::from([("sessA".into(), 1)]),
                z_order: None,
                generation: 1,
            },
        ) {
            scheduled_count += 1;
        }
        assert_eq!(scheduled_count, 1);

        // Repeated 1 -> 2 -> 1 timeout-compaction cycles must never accumulate
        // surplus main-queue callbacks beyond the peak live depth of 2.
        let mut prev_rx = rx_first;
        for cycle in 2..=6u64 {
            if enqueue_pending_frame(
                &queue,
                PendingFrame {
                    layers: vec![LayerContents {
                        layer: 99,
                        image: 0,
                        frame: [0.0; 4],
                        scale: 2.0,
                    }],
                    arrivals: vec![],
                    painted_keys: HashMap::new(),
                    z_order: Some(FrameZOrder::OrderFront { windows: vec![7] }),
                    generation: 1,
                },
            ) {
                scheduled_count += 1;
            }
            assert_eq!(queue.lock().unwrap().frames.len(), 2);

            drop(prev_rx);
            let (tx_next, rx_next) = tokio::sync::oneshot::channel();
            if enqueue_pending_frame(
                &queue,
                PendingFrame {
                    layers: vec![LayerContents {
                        layer: cycle as usize,
                        image: 0,
                        frame: [12.0, 12.0, 64.0, 64.0],
                        scale: 2.0,
                    }],
                    arrivals: vec![CursorArrival {
                        key: "sessA".into(),
                        move_seq: cycle,
                        tx: tx_next,
                    }],
                    painted_keys: HashMap::from([("sessA".into(), cycle)]),
                    z_order: None,
                    generation: 1,
                },
            ) {
                scheduled_count += 1;
            }
            assert_eq!(queue.lock().unwrap().frames.len(), 1);
            assert_eq!(scheduled_count, 2);
            assert_eq!(queue.lock().unwrap().scheduled_callbacks, 2);
            prev_rx = rx_next;
        }

        let frame = pop_pending_frame(&queue).unwrap();
        assert_eq!(frame.layers[0].layer, 6);
        assert_eq!(
            frame.z_order,
            Some(FrameZOrder::OrderFront { windows: vec![7] })
        );
        assert_eq!(frame.arrivals.len(), 1);
        assert_eq!(frame.arrivals[0].move_seq, 6);
        for arrival in frame.arrivals {
            let _ = arrival.tx.send(ArrivalOutcome::Presented);
        }
        assert_eq!(prev_rx.try_recv(), Ok(ArrivalOutcome::Presented));
        // The second already-scheduled callback drains cleanly with no extra work.
        assert!(pop_pending_frame(&queue).is_none());
        assert_eq!(queue.lock().unwrap().scheduled_callbacks, 0);
    }

    #[test]
    fn full_command_channel_reports_non_presentation() {
        let (tx, _rx) = std::sync::mpsc::sync_channel::<MacMsg>(0);
        assert!(
            try_queue_move_with_arrival(&tx, "sessA".into(), 50.0, 50.0, None).is_none(),
            "a dropped move must report non-presentation instead of succeeding"
        );
    }

    #[test]
    fn off_workspace_cursor_never_binds_or_hangs_arrival_waiter() {
        let mut map = empty_map();
        let rs = placed(&mut map, "sessA");
        rs.core.pinned_target_off_workspace = true;

        let (tx_suppressed, mut rx_suppressed) = tokio::sync::oneshot::channel();
        apply_mac_msg(
            &mut map,
            MacMsg::MoveWithArrival {
                key: "sessA".into(),
                cmd: OverlayCommand::MoveTo {
                    x: 40.0,
                    y: 40.0,
                    end_heading_radians: std::f64::consts::FRAC_PI_4,
                    target: None,
                },
                arrival: tx_suppressed,
            },
        );
        // Off-workspace move resolves immediately as NotPresented instead of hanging.
        assert_eq!(rx_suppressed.try_recv(), Ok(ArrivalOutcome::NotPresented));
        assert!(map.cursors["sessA"].arrival_tx.is_none());

        // When a cursor is visible and then disabled mid-glide, its waiter resolves NotApplicable.
        map.cursors
            .get_mut("sessA")
            .unwrap()
            .core
            .pinned_target_off_workspace = false;
        let (tx_mid, mut rx_mid) = tokio::sync::oneshot::channel();
        apply_mac_msg(
            &mut map,
            MacMsg::MoveWithArrival {
                key: "sessA".into(),
                cmd: OverlayCommand::MoveTo {
                    x: 80.0,
                    y: 80.0,
                    end_heading_radians: std::f64::consts::FRAC_PI_4,
                    target: None,
                },
                arrival: tx_mid,
            },
        );
        assert!(map.cursors["sessA"].arrival_tx.is_some());
        apply_msg(
            &mut map,
            OverlayMsg::Cmd(KeyedOverlayCommand {
                key: "sessA".into(),
                cmd: OverlayCommand::SetEnabled(false),
            }),
        );
        assert_eq!(rx_mid.try_recv(), Ok(ArrivalOutcome::NotApplicable));
        assert!(map.cursors["sessA"].arrival_tx.is_none());
    }

    #[test]
    fn off_screen_padding_overlap_does_not_mark_cursor_painted() {
        let mut map = empty_map();
        let surface = map.platform.surfaces[0];
        let rs = placed(&mut map, "sessA");
        // Place the hotspot 20pt beyond the right edge of the 100x100 display:
        // the 64pt tile padding still overlaps the display, but the hotspot itself
        // is off-screen (e.g. after a display disconnect).
        rs.core.heading = std::f64::consts::FRAC_PI_4;
        rs.core.pos = cursor_overlay::anchor_for_pointer(120.0, 50.0, rs.core.heading);
        rs.move_seq = 3;

        let tile =
            paint_tile_for(&map, &surface).expect("64pt padding near edge still allocates a tile");
        assert!(
            !tile.painted_keys.contains_key("sessA"),
            "padding overlap must not acknowledge an off-screen cursor"
        );

        // Moving the hotspot back onto the live surface marks it as painted.
        let rs = map.cursors.get_mut("sessA").unwrap();
        rs.core.pos = cursor_overlay::anchor_for_pointer(50.0, 50.0, rs.core.heading);
        let tile = paint_tile_for(&map, &surface).expect("on-screen cursor must paint");
        assert_eq!(tile.painted_keys.get("sessA"), Some(&3));
    }

    #[test]
    fn timed_out_move_arrival_cannot_steal_next_moves_waiter() {
        let mut map = empty_map();
        placed(&mut map, "sessA");
        // Snap immediately on arrival so one tick completes each move.
        map.cursors
            .get_mut("sessA")
            .unwrap()
            .core
            .visual
            .reduced_motion = cursor_overlay::ReducedMotion::On;

        let (tx_a, rx_a) = tokio::sync::oneshot::channel();
        let (tx_b, mut rx_b) = tokio::sync::oneshot::channel();

        // Move A is consumed by the render loop.
        apply_mac_msg(
            &mut map,
            MacMsg::MoveWithArrival {
                key: "sessA".into(),
                cmd: OverlayCommand::MoveTo {
                    x: 40.0,
                    y: 40.0,
                    end_heading_radians: std::f64::consts::FRAC_PI_4,
                    target: None,
                },
                arrival: tx_a,
            },
        );
        // Move A times out and Move B is queued in the channel (not yet consumed).
        drop(rx_a);
        let queued_b = MacMsg::MoveWithArrival {
            key: "sessA".into(),
            cmd: OverlayCommand::MoveTo {
                x: 80.0,
                y: 80.0,
                end_heading_radians: std::f64::consts::FRAC_PI_4,
                target: None,
            },
            arrival: tx_b,
        };

        // Render loop finishes Move A's glide: A's waiter is closed and B's waiter
        // is still inside `queued_b`, so Move A must not take Move B's waiter.
        let _ = map.tick_frame(0.0, &HashSet::from(["sessA".to_owned()]));
        let arrived_a = map.tick_frame(2.0, &HashSet::new());
        assert_eq!(arrived_a, vec!["sessA".to_owned()]);
        let waiters_a = take_arrived_waiters(&mut map, &arrived_a);
        assert!(waiters_a.is_empty());
        assert!(matches!(
            rx_b.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));

        // Next iteration consumes Move B and completes its glide.
        apply_mac_msg(&mut map, queued_b);
        let _ = map.tick_frame(0.0, &HashSet::from(["sessA".to_owned()]));
        let arrived_b = map.tick_frame(2.0, &HashSet::new());
        let waiters_b = take_arrived_waiters(&mut map, &arrived_b);
        assert_eq!(waiters_b.len(), 1);
        assert_eq!(waiters_b[0].move_seq, 2);
        for arrival in waiters_b {
            let _ = arrival.tx.send(ArrivalOutcome::Presented);
        }
        assert_eq!(rx_b.try_recv(), Ok(ArrivalOutcome::Presented));
    }

    #[test]
    fn presentation_acknowledges_only_matching_painted_key_and_generation() {
        let mut pending: Vec<DeferredArrival> = Vec::new();
        let (tx_clear, mut rx_clear) = tokio::sync::oneshot::channel();
        let (tx_off_display, mut rx_off_display) = tokio::sync::oneshot::channel();
        let (tx_b, mut rx_b) = tokio::sync::oneshot::channel();

        // 1. A clear frame on a current topology terminates its own arrival as
        //    not-presented (Closed) rather than falsely acknowledging or hanging.
        match select_presented_arrivals(
            &mut pending,
            vec![CursorArrival {
                key: "sessClear".into(),
                move_seq: 1,
                tx: tx_clear,
            }],
            &HashMap::new(),
            1,
            1,
            true,
        ) {
            FramePresentation::Present { ready_arrivals } => {
                assert!(
                    ready_arrivals.is_empty(),
                    "clear frame must not signal arrival"
                );
            }
            FramePresentation::Defer { .. } => panic!("non-stale frame with layers should present"),
        }
        assert!(matches!(
            rx_clear.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        ));
        assert!(pending.is_empty());

        // 2. Another cursor's pixels (sessB) acknowledge sessB while terminating an
        //    off-display cursor (sessOff) as non-presented instead of hanging.
        match select_presented_arrivals(
            &mut pending,
            vec![
                CursorArrival {
                    key: "sessOff".into(),
                    move_seq: 1,
                    tx: tx_off_display,
                },
                CursorArrival {
                    key: "sessB".into(),
                    move_seq: 1,
                    tx: tx_b,
                },
            ],
            &HashMap::from([("sessB".into(), 1)]),
            1,
            1,
            true,
        ) {
            FramePresentation::Present { ready_arrivals } => {
                assert_eq!(ready_arrivals.len(), 1);
                assert_eq!(ready_arrivals[0].key, "sessB");
                let _ = ready_arrivals
                    .into_iter()
                    .next()
                    .unwrap()
                    .tx
                    .send(ArrivalOutcome::Presented);
            }
            FramePresentation::Defer { .. } => panic!("expected present"),
        }
        assert_eq!(rx_b.try_recv(), Ok(ArrivalOutcome::Presented));
        assert!(matches!(
            rx_off_display.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        ));
        assert!(pending.is_empty());

        // 3. A stale frame defers with min_generation = current_generation (2);
        //    an older generation (1) callback cannot drain or drop it even if
        //    painted_keys matches.
        let (tx_stale_ok, mut rx_stale_ok) = tokio::sync::oneshot::channel();
        let (tx_stale_gone, mut rx_stale_gone) = tokio::sync::oneshot::channel();
        match select_presented_arrivals(
            &mut pending,
            vec![
                CursorArrival {
                    key: "sessC".into(),
                    move_seq: 1,
                    tx: tx_stale_ok,
                },
                CursorArrival {
                    key: "sessGone".into(),
                    move_seq: 1,
                    tx: tx_stale_gone,
                },
            ],
            &HashMap::from([("sessC".into(), 1), ("sessGone".into(), 1)]),
            1,
            2,
            true,
        ) {
            FramePresentation::Defer { stale } => assert!(stale),
            FramePresentation::Present { .. } => panic!("stale frame must defer"),
        }
        match select_presented_arrivals(
            &mut pending,
            vec![],
            &HashMap::from([("sessC".into(), 1)]),
            1,
            1,
            true,
        ) {
            FramePresentation::Present { ready_arrivals } => {
                assert!(
                    ready_arrivals.is_empty(),
                    "older generation must not drain deferred waiter"
                );
            }
            FramePresentation::Defer { .. } => panic!("expected present"),
        }
        assert!(matches!(
            rx_stale_ok.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        assert!(matches!(
            rx_stale_gone.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));

        // 4. Generation 2 painting only sessC(seq=1) acknowledges sessC and
        //    terminates sessGone (whose display disappeared) as Closed.
        match select_presented_arrivals(
            &mut pending,
            vec![],
            &HashMap::from([("sessC".into(), 1)]),
            2,
            2,
            true,
        ) {
            FramePresentation::Present { ready_arrivals } => {
                assert_eq!(ready_arrivals.len(), 1);
                assert_eq!(ready_arrivals[0].key, "sessC");
                let _ = ready_arrivals
                    .into_iter()
                    .next()
                    .unwrap()
                    .tx
                    .send(ArrivalOutcome::Presented);
            }
            FramePresentation::Defer { .. } => panic!("expected present"),
        }
        assert_eq!(rx_stale_ok.try_recv(), Ok(ArrivalOutcome::Presented));
        assert!(matches!(
            rx_stale_gone.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        ));
        assert!(pending.is_empty());
    }

    #[test]
    fn move_after_off_workspace_still_queues_so_preceding_unpin_applies_first() {
        let _serial = CMD_RX_TEST_LOCK.lock().unwrap();
        init(CursorConfig {
            enabled: true,
            ..CursorConfig::default()
        });
        let key = "session-off-space-repin";
        let drain_msgs = || {
            let mut msgs = Vec::new();
            let guard = CMD_RX_CELL.lock().unwrap();
            if let Some(rx) = guard.as_ref() {
                while let Ok(msg) = rx.try_recv() {
                    msgs.push(msg);
                }
            }
            msgs
        };
        drain_msgs();

        let rt = runtime();
        // Seed and mark the cursor currently off-workspace (e.g. previous pin).
        rt.block_on(animate_cursor_to(key.to_owned(), 100.0, 100.0));
        let _ = drain_msgs();
        {
            let mut guard = RENDER.lock().unwrap();
            let map = guard.as_mut().unwrap();
            map.cursors
                .get_mut(key)
                .unwrap()
                .core
                .pinned_target_off_workspace = true;
        }

        // Caller queues PinAbove(visible_window) then immediately moves.
        // The move must still be queued so the render thread applies them in FIFO order.
        send_command(key.to_owned(), OverlayCommand::PinAbove(0));
        let presented = rt.block_on(animate_cursor_to_presented(key.to_owned(), 200.0, 200.0));
        assert!(!presented, "render loop is not running in unit test");
        let queued = drain_msgs();
        let mut saw_pin = false;
        let mut saw_move = false;
        for msg in queued {
            match &msg {
                MacMsg::Overlay(OverlayMsg::Cmd(KeyedOverlayCommand {
                    key: msg_key,
                    cmd: OverlayCommand::PinAbove(0),
                })) if msg_key == key => {
                    saw_pin = true;
                }
                MacMsg::MoveWithArrival { key: msg_key, .. } if msg_key == key => {
                    assert!(
                        saw_pin,
                        "PinAbove must precede MoveWithArrival in FIFO order"
                    );
                    saw_move = true;
                }
                _ => {}
            }
        }
        assert!(
            saw_move,
            "move must be queued even while stale pinned_target_off_workspace is true"
        );
    }

    #[test]
    fn removal_through_the_adapter_releases_only_that_arrival_waiter() {
        let mut map = empty_map();
        assert_eq!(
            apply_msg(
                &mut map,
                OverlayMsg::Cmd(KeyedOverlayCommand {
                    key: "sessA".to_owned(),
                    cmd: OverlayCommand::SetEnabled(true),
                }),
            )
            .as_deref(),
            Some("sessA")
        );
        assert_eq!(
            apply_msg(&mut map, OverlayMsg::Remove("sessA".to_owned())),
            None
        );
        assert!(!map.cursors.contains_key("sessA"));
    }

    #[test]
    fn resting_cursor_floats_until_idle_hide_and_never_hide_parks() {
        let mut map = empty_map();
        let cursor = placed(&mut map, "sessA");
        cursor.core.motion.idle_hide_ms = 20_000.0;
        // With `cursor.float` off the cursor rests still; the default floats.
        cursor.core.options_override = Some(cursor_overlay::CursorOptions::NONE);
        assert!(!cursor.core.has_resting_motion());
        cursor.core.options_override = Some(cursor_overlay::CursorOptions::default());
        assert!(cursor.core.has_resting_motion());
        assert!(map.needs_frame_tick());

        let cursor = map.cursors.get_mut("sessA").unwrap();
        cursor.core.motion.idle_hide_ms = 0.0;
        assert!(!map.needs_frame_tick(), "a never-hiding cursor rests still");
    }

    #[test]
    fn reduced_motion_countdown_keeps_macos_frames() {
        let mut map = empty_map();
        let cursor = placed(&mut map, "sessA");
        cursor.core.visual.reduced_motion = cursor_overlay::ReducedMotion::On;
        cursor.core.motion.idle_hide_ms = 20_000.0;
        // The macOS loop has no idle deadline, so the opaque countdown ticks.
        assert!(!cursor.core.needs_frame_tick());
        assert!(cursor.needs_frame_tick());

        cursor.core.motion.idle_hide_ms = 0.0;
        assert!(!cursor.needs_frame_tick());
        // A retired focus-rect command draws nothing and keeps no frames alive.
        cursor.core.options_override = Some(cursor_overlay::CursorOptions::NONE);
        cursor.apply_command(OverlayCommand::ShowFocusRect(Some([0.0, 0.0, 10.0, 10.0])));
        assert!(!cursor.needs_frame_tick());

        cursor.core.idle_alpha = 0.0;
        assert!(!map.needs_frame_tick(), "a fully hidden cursor must park");
    }

    #[test]
    fn per_key_arrival_isolation() {
        // Two concurrent waiters keyed A and B; firing A must not cancel B.
        // This mirrors the ARRIVAL_TX HashMap logic in isolation (no statics).
        let mut waiters: HashMap<CursorKey, tokio::sync::oneshot::Sender<()>> = HashMap::new();
        let (txa, mut rxa) = tokio::sync::oneshot::channel::<()>();
        let (txb, mut rxb) = tokio::sync::oneshot::channel::<()>();
        waiters.insert("A".to_owned(), txa);
        waiters.insert("B".to_owned(), txb);

        // Fire A's arrival.
        if let Some(tx) = waiters.remove("A") {
            let _ = tx.send(());
        }
        // A resolved, B still pending.
        assert!(matches!(rxa.try_recv(), Ok(())));
        assert!(matches!(
            rxb.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
    }
}
