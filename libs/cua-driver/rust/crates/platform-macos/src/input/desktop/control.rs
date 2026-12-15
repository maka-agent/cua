// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::{Button, DesktopBatch, Route, Target};
use crate::input::native_focus::tap::{Disposition, Tap};
use anyhow::{ensure, Result};
use core_graphics::event::{
    CGEvent, CGEventFlags as Flags, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement,
    CGEventType as Event, EventField as Field,
};
use foreign_types::ForeignType;
use std::{
    sync::{Arc, Condvar, Mutex, MutexGuard, Weak},
    time::{Duration, Instant},
};

pub(crate) const EVENT_TAG: i64 = i64::from_be_bytes(*b"maka-cua");

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum Stop {
    #[error("desktop batch cancelled")]
    Cancelled,
    #[error("user took control")]
    UserInput,
    #[error("double Escape")]
    Emergency,
}

#[derive(Default)]
struct KillSwitch {
    last: Option<Instant>,
    stopped: bool,
}

impl KillSwitch {
    fn escape(&mut self, now: Instant) -> bool {
        self.stopped |= self
            .last
            .replace(now)
            .is_some_and(|last| now.duration_since(last) <= Duration::from_secs(1));
        self.stopped
    }
}

enum Input {
    MouseMoved,
    Escape,
    Other,
}

#[derive(Default)]
struct InputArbiter {
    kill: KillSwitch,
    active: Weak<Control>,
    moves: [Option<Instant>; 2],
}

impl InputArbiter {
    fn observe(&mut self, now: Instant, input: Input, tag: i64) {
        if tag == EVENT_TAG {
            return;
        }
        let emergency = matches!(input, Input::Escape) && self.kill.escape(now);
        if let Some(batch) = self.active.upgrade() {
            let mut state = batch.state.lock().unwrap();
            if emergency {
                state.stop(Stop::Emergency);
            } else if state.route == Route::Drive {
                if matches!(input, Input::MouseMoved) {
                    let oldest = self.moves[0];
                    self.moves = [self.moves[1], Some(now)];
                    if oldest
                        .is_none_or(|first| now.duration_since(first) > Duration::from_millis(250))
                    {
                        return;
                    }
                }
                state.stop(Stop::UserInput);
            } else {
                return;
            }
            batch.wake.notify_all();
        }
    }
}

pub struct DesktopInput {
    _tap: Tap,
    arbiter: Arc<Mutex<InputArbiter>>,
    pub interval: Duration,
}

impl DesktopInput {
    pub fn listen() -> Result<Self> {
        let arbiter = Arc::new(Mutex::new(InputArbiter::default()));
        let listener = Arc::clone(&arbiter);
        let mask = [
            Event::KeyDown,
            Event::FlagsChanged,
            Event::LeftMouseDown,
            Event::RightMouseDown,
            Event::OtherMouseDown,
            Event::MouseMoved,
            Event::LeftMouseDragged,
            Event::RightMouseDragged,
            Event::OtherMouseDragged,
            Event::ScrollWheel,
        ]
        .into_iter()
        .fold(0, |mask, kind| mask | 1u64 << kind as u32);
        let tap = Tap::global(
            CGEventTapLocation::Session as u32,
            CGEventTapPlacement::HeadInsertEventTap as u32,
            CGEventTapOptions::ListenOnly as u32,
            mask,
            move |event| {
                let input = if event.event_type() == Event::MouseMoved as u32 {
                    Input::MouseMoved
                } else if event.event_type() == Event::KeyDown as u32
                    && event.integer_value_field(Field::KEYBOARD_EVENT_KEYCODE) == 53
                    && event.integer_value_field(Field::KEYBOARD_EVENT_AUTOREPEAT) == 0
                {
                    Input::Escape
                } else {
                    Input::Other
                };
                listener.lock().unwrap().observe(
                    Instant::now(),
                    input,
                    event.integer_value_field(Field::EVENT_SOURCE_USER_DATA),
                );
                Disposition::Keep
            },
        )?;
        Ok(Self {
            _tap: tap,
            arbiter,
            interval: Duration::from_millis(40),
        })
    }

    pub fn stopped(&self) -> bool {
        self.arbiter.lock().unwrap().kill.stopped
    }

    pub fn reset(&mut self) {
        self.arbiter.lock().unwrap().kill = KillSwitch::default();
    }

    pub(super) fn begin(&mut self, route: Route) -> Result<Arc<Control>> {
        let mut arbiter = self.arbiter.lock().unwrap();
        if arbiter.kill.stopped {
            return Err(Stop::Emergency.into());
        }
        let control = Arc::new(Control::new(route));
        arbiter.moves = [None; 2];
        arbiter.active = Arc::downgrade(&control);
        Ok(control)
    }
}

pub(super) struct Control {
    state: Mutex<HeldState>,
    wake: Condvar,
}

impl Control {
    fn new(route: Route) -> Self {
        Self {
            state: Mutex::new(HeldState {
                route,
                held: Vec::new(),
                stopped: None,
            }),
            wake: Condvar::new(),
        }
    }

    pub(super) fn lock(&self) -> Result<MutexGuard<'_, HeldState>> {
        let state = self.state.lock().unwrap();
        state.check()?;
        Ok(state)
    }

    pub(super) fn wait(&self, duration: Duration) -> Result<()> {
        let (state, _) = self
            .wake
            .wait_timeout_while(self.lock()?, duration, |state| state.stopped.is_none())
            .unwrap();
        state.check()
    }

    pub(super) fn finish(&self) {
        self.state.lock().unwrap().release_from(0);
    }
}

#[derive(Clone)]
pub struct Cancellation(Weak<Control>);

impl Cancellation {
    pub fn cancel(&self) {
        if let Some(batch) = self.0.upgrade() {
            batch.state.lock().unwrap().stop(Stop::Cancelled);
            batch.wake.notify_all();
        }
    }
}

impl DesktopBatch<'_> {
    pub fn cancellation(&self) -> Cancellation {
        Cancellation(Arc::downgrade(&self.control))
    }
}

unsafe extern "C" {
    fn clock_gettime_nsec_np(clock: libc::clockid_t) -> u64;
    fn CGEventSetTimestamp(event: core_graphics::sys::CGEventRef, timestamp: u64);
}

struct PendingUp {
    target: Target,
    event: CGEvent,
}

// SAFETY: the +1 CGEvent is uniquely owned, never shared. Only the holder of
// the batch mutex can mutate or post it. CoreGraphics posting has no thread affinity.
unsafe impl Send for PendingUp {}

pub(super) struct HeldState {
    pub route: Route,
    held: Vec<PendingUp>,
    stopped: Option<Stop>,
}

impl HeldState {
    fn check(&self) -> Result<()> {
        if let Some(stop) = self.stopped {
            return Err(stop.into());
        }
        Ok(())
    }

    fn stop(&mut self, stop: Stop) {
        if self.stopped.is_none() || stop == Stop::Emergency {
            self.stopped = Some(stop);
        }
        self.release_from(0);
    }

    pub fn len(&self) -> usize {
        self.held.len()
    }

    pub fn button(&self) -> Option<Button> {
        self.held.iter().rev().find_map(|h| match h.target {
            Target::Mouse(b) => Some(b),
            _ => None,
        })
    }

    pub fn contains(&self, target: Target) -> bool {
        self.held.iter().any(|h| h.target == target)
    }

    pub fn down(&mut self, target: Target, (down, up): (CGEvent, CGEvent)) -> Result<()> {
        ensure!(!self.contains(target), "already held: {target:?}");
        self.held.push(PendingUp { target, event: up });
        self.post(&down);
        Ok(())
    }

    pub fn moved(&self, point: super::Pointer) -> Result<()> {
        for h in &self.held {
            if matches!(h.target, Target::Mouse(_)) {
                point.apply(&h.event)?;
            }
        }
        Ok(())
    }

    pub fn release(&mut self, target: Target) -> Result<()> {
        let index = self
            .held
            .iter()
            .position(|h| h.target == target)
            .ok_or_else(|| anyhow::anyhow!("not held: {target:?}"))?;
        self.up(index);
        Ok(())
    }

    fn up(&mut self, index: usize) {
        let pending = self.held.remove(index);
        // SAFETY: the stored up event is retained and uniquely owned. CGEvent
        // timestamps are uptime nanoseconds, not the time we prepared the pair.
        unsafe {
            CGEventSetTimestamp(
                pending.event.as_ptr(),
                clock_gettime_nsec_np(libc::CLOCK_UPTIME_RAW),
            )
        };
        self.post(&pending.event);
    }

    pub fn release_from(&mut self, start: usize) {
        while self.held.len() > start {
            self.up(self.held.len() - 1);
        }
    }

    pub fn post(&self, event: &CGEvent) {
        let mut flags = Flags::CGEventFlagNull;
        for h in &self.held {
            if let Target::Modifier(_, flag) = h.target {
                flags |= flag;
            }
        }
        event.set_integer_value_field(Field::EVENT_SOURCE_USER_DATA, EVENT_TAG);
        // Catalyst ignores PID key-up with Command set, leaving the key held.
        if matches!(self.route, Route::Background(_)) && matches!(event.get_type(), Event::KeyUp) {
            flags.remove(Flags::CGEventFlagCommand);
        }
        event.set_flags(flags);
        match self.route {
            Route::Background(pid) => event.post_to_pid(pid),
            Route::Drive => crate::input::keyboard::post_hid_key(event),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::stream::{FrameGeometry, FrameTarget};
    use crate::input::keyboard::hid_sink::Capture;
    use crate::windows::WindowBounds;
    use core_graphics::{
        event_source::{CGEventSource, CGEventSourceStateID},
        geometry::CGPoint,
    };

    fn drive(work: impl FnOnce(&mut DesktopBatch<'_>, &mut InputArbiter)) {
        let control = Arc::new(Control::new(Route::Drive));
        let mut arbiter = InputArbiter {
            active: Arc::downgrade(&control),
            ..Default::default()
        };
        let geometry = FrameGeometry {
            bounds: WindowBounds {
                x: 0.,
                y: 0.,
                width: 100.,
                height: 100.,
            },
            display_scale: 2.,
        };
        let mut batch = DesktopBatch {
            target: FrameTarget::Display(1),
            geometry: &geometry,
            requested: super::super::TargetedDelivery::Auto,
            source: CGEventSource::new(CGEventSourceStateID::Private).unwrap(),
            control,
            interval: Duration::ZERO,
            point: None,
            pointer_checked: false,
        };
        batch
            .move_screen(CGPoint::new(20., 30.), &geometry.bounds)
            .unwrap();
        work(&mut batch, &mut arbiter);
    }

    #[test]
    fn drop_releases_chord_and_button_in_reverse_order() {
        let capture = Capture::start();
        drive(|batch, _| {
            batch.hold("shift").unwrap();
            batch.press("shift+Return", Some(0)).unwrap();
            batch.hold("mouse_left").unwrap();
        });
        let events = capture.events();
        let posted: Vec<_> = events.iter().map(|e| (e.kind, e.flags)).collect();
        let shift = Flags::CGEventFlagShift.bits();
        assert_eq!(
            posted,
            [
                (5, 0),
                (12, shift),
                (10, shift),
                (11, shift),
                (1, shift),
                (2, shift),
                (12, 0)
            ]
        );
        assert_eq!(events[2].key_code, 36);
    }

    #[test]
    fn cancel_and_user_takeover_release_immediately_and_only_once() {
        for reason in [Stop::Cancelled, Stop::UserInput] {
            let capture = Capture::start();
            drive(|batch, arbiter| {
                batch.hold("mouse_right").unwrap();
                arbiter.observe(Instant::now(), Input::Other, EVENT_TAG);
                batch.check().unwrap();
                if reason == Stop::Cancelled {
                    batch.cancellation().cancel();
                } else {
                    arbiter.observe(Instant::now(), Input::Other, 0);
                }
                assert_eq!(capture.events().last().unwrap().kind, 4);
                assert_eq!(
                    batch
                        .wait(Duration::ZERO)
                        .unwrap_err()
                        .downcast::<Stop>()
                        .unwrap(),
                    reason
                );
            });
            assert_eq!(
                capture.events().iter().map(|e| e.kind).collect::<Vec<_>>(),
                [5, 3, 4]
            );
        }
    }

    #[test]
    fn drive_yields_on_three_moves_in_a_sliding_quarter_second() {
        let batch = Arc::new(Control::new(Route::Drive));
        let mut arbiter = InputArbiter {
            active: Arc::downgrade(&batch),
            ..Default::default()
        };
        let start = Instant::now();
        for ms in [0, 100, 251] {
            arbiter.observe(start + Duration::from_millis(ms), Input::MouseMoved, 0);
            batch.wait(Duration::ZERO).unwrap();
        }
        arbiter.observe(start + Duration::from_millis(350), Input::MouseMoved, 0);
        assert_eq!(
            batch
                .wait(Duration::ZERO)
                .unwrap_err()
                .downcast::<Stop>()
                .unwrap(),
            Stop::UserInput
        );
    }

    #[test]
    fn double_escape_also_stops_background_across_batches() {
        let mut arbiter = InputArbiter::default();
        let now = Instant::now();
        arbiter.observe(now, Input::Escape, 0);
        let batch = Arc::new(Control::new(Route::Background(42)));
        arbiter.active = Arc::downgrade(&batch);
        arbiter.observe(now + Duration::from_secs(2), Input::Escape, 0);
        arbiter.observe(now + Duration::from_secs(2), Input::Escape, EVENT_TAG);
        batch.wait(Duration::ZERO).unwrap();
        arbiter.observe(now + Duration::from_millis(2500), Input::Escape, 0);
        assert_eq!(
            batch
                .wait(Duration::ZERO)
                .unwrap_err()
                .downcast::<Stop>()
                .unwrap(),
            Stop::Emergency
        );
        assert!(arbiter.kill.stopped);
    }
}
