// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

mod control;

use super::{interactive::pointer_event_type, keyboard, pointer_toolkit, PointerPhase};
use crate::{
    ax::{bindings as ax, exact_target, main_thread::run_ax_mutation, snapshot::RetainedElement},
    capture::stream::{FrameGeometry, FrameTarget},
    tools::menu_equivalent::{self, Combo, PressResult},
    windows::window_server_description,
};
use anyhow::{anyhow, ensure, Context, Result};
use control::Control;
use core_graphics::{
    event::{
        CGEvent, CGEventFlags as Flags, CGEventType, CGMouseButton, EventField, ScrollEventUnit,
    },
    event_source::{CGEventSource, CGEventSourceStateID},
    geometry::CGPoint,
};
use foreign_types::ForeignType;
use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication};
use std::{sync::Arc, time::Duration};

pub use super::PointerButton as Button;
pub(crate) use control::EVENT_TAG;
pub use control::{Cancellation, DesktopInput, Stop};
pub use cua_driver_core::interactive_input::TargetedDelivery;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Background(i32),
    Drive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("AXPress outcome unknown (AX error {0})")]
pub struct UnknownOutcome(pub i32);

#[derive(Debug, PartialEq, Eq)]
enum CommandRoute {
    Pressed,
    Drive,
    Keyboard,
}

fn background_command(
    target: FrameTarget,
    focused: Option<exact_target::AxWindowId>,
    combo: Option<&Combo>,
    press: impl FnOnce(&Combo) -> PressResult,
) -> Result<CommandRoute, UnknownOutcome> {
    // AXMenuBar acts on the application's focused window, even in the background.
    if let FrameTarget::Window(id) = target {
        if !focused.is_some_and(|w| w.is(id)) {
            return Ok(CommandRoute::Drive);
        }
    }
    match combo.map_or(PressResult::NotFound, press) {
        PressResult::Pressed => Ok(CommandRoute::Pressed),
        PressResult::NotFound => Ok(CommandRoute::Keyboard),
        PressResult::Unknown(code) => Err(UnknownOutcome(code)),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    Modifier(u16, Flags),
    Key(u16),
    Mouse(Button),
}

impl Target {
    fn parse(name: &str) -> Result<Self> {
        Ok(match name {
            "mouse_left" => Self::Mouse(Button::Left),
            "mouse_right" => Self::Mouse(Button::Right),
            "mouse_middle" => Self::Mouse(Button::Middle),
            _ => Self::modifier(name)?,
        })
    }

    fn modifier(name: &str) -> Result<Self> {
        let (code, flag) = keyboard::modifier_key_code_and_flag(name)
            .with_context(|| format!("unknown modifier: {name}"))?;
        Ok(Self::Modifier(code, flag))
    }
}

#[derive(Clone, Copy)]
struct Pointer {
    screen: CGPoint,
    local: Option<CGPoint>,
}

impl Pointer {
    fn apply(self, event: &CGEvent) -> Result<()> {
        super::set_event_location(event, self.screen);
        if let Some(local) = self.local {
            super::page_scroll::set_window_location(event.as_ptr(), local)?;
        }
        Ok(())
    }
}

pub struct DesktopBatch<'a> {
    target: FrameTarget,
    geometry: &'a FrameGeometry,
    requested: TargetedDelivery,
    source: CGEventSource,
    control: Arc<Control>,
    interval: Duration,
    point: Option<Pointer>,
    pointer_checked: bool,
}

impl DesktopInput {
    pub fn batch<T>(
        &mut self,
        target: FrameTarget,
        geometry: &FrameGeometry,
        delivery: TargetedDelivery,
        work: impl FnOnce(&mut DesktopBatch<'_>) -> Result<T>,
    ) -> Result<T> {
        let route = match target {
            FrameTarget::Window(id) => {
                Route::Background(window_server_description(id).context("window closed")?.pid)
            }
            FrameTarget::Display(_) => {
                ensure!(
                    delivery != TargetedDelivery::Background,
                    "a display needs Drive"
                );
                Route::Drive
            }
        };
        let mut batch = DesktopBatch {
            target,
            geometry,
            requested: delivery,
            source: CGEventSource::new(CGEventSourceStateID::Private)
                .map_err(|_| anyhow!("cannot create input source"))?,
            control: self.begin(route)?,
            interval: self.interval,
            point: None,
            pointer_checked: false,
        };
        if delivery == TargetedDelivery::Foreground {
            batch.drive()?;
        }
        let result = work(&mut batch)?;
        batch.check()?;
        Ok(result)
    }
}

impl Drop for DesktopBatch<'_> {
    fn drop(&mut self) {
        self.control.finish();
    }
}

impl DesktopBatch<'_> {
    pub fn route(&self) -> Result<Route> {
        Ok(self.control.lock()?.route)
    }

    pub fn check(&self) -> Result<()> {
        self.control.lock().map(drop)
    }

    pub fn wait(&self, duration: Duration) -> Result<()> {
        self.control.wait(duration)
    }

    pub fn pace(&self) -> Result<()> {
        self.wait(self.interval)
    }

    pub fn drive(&mut self) -> Result<()> {
        let (Route::Background(pid), FrameTarget::Window(id)) = (self.route()?, self.target) else {
            return Ok(());
        };
        ensure!(
            self.requested != TargetedDelivery::Background,
            "target requires foreground input"
        );
        {
            let mut state = self.control.lock()?;
            ensure!(state.len() == 0, "release inputs before switching delivery");
            state.route = Route::Drive;
        }
        self.activate(pid, id)
            .inspect_err(|_| self.cancellation().cancel())
    }

    fn activate(&mut self, pid: i32, id: u32) -> Result<()> {
        // SAFETY: NSRunningApplication's activation API is thread-safe.
        let app = unsafe { NSRunningApplication::runningApplicationWithProcessIdentifier(pid) }
            .context("application exited")?;
        if super::appkit_activation::ax_frontmost(pid) != Some(true) {
            ensure!(
                unsafe { app.activateWithOptions(NSApplicationActivationOptions::empty()) },
                "application activation refused"
            );
            self.pace()?;
        }
        self.check()?;
        if !ax::focused_window_id_of_pid(pid).is_some_and(|w| w.is(id)) {
            ensure!(
                ax::raise_exact_window_of_pid(pid, id),
                "cannot raise window {id}"
            );
        }
        ensure!(
            super::appkit_activation::ax_frontmost(pid) == Some(true)
                && ax::focused_window_id_of_pid(pid).is_some_and(|w| w.is(id)),
            "window {id} did not become active"
        );
        self.point = None;
        self.check()
    }

    fn keyboard_route(&mut self) -> Result<()> {
        if let (Route::Background(pid), FrameTarget::Window(id)) = (self.route()?, self.target) {
            if ax::focused_window_id_of_pid(pid).is_some_and(|w| !w.is(id)) {
                self.drive()?;
            }
        }
        Ok(())
    }

    fn down(&self, target: Target, count: u8) -> Result<()> {
        let pair = match target {
            Target::Key(code) | Target::Modifier(code, _) => {
                let (down, up) = keyboard::key_events(&self.source, code, None)?;
                if matches!(target, Target::Modifier(..)) {
                    down.set_type(CGEventType::FlagsChanged);
                    up.set_type(CGEventType::FlagsChanged);
                }
                (down, up)
            }
            Target::Mouse(button) => {
                let point = self
                    .point
                    .context("move to a point before holding a button")?;
                let make = |phase| -> Result<CGEvent> {
                    let (kind, native) = pointer_event_type(phase, button);
                    let event =
                        CGEvent::new_mouse_event(self.source.clone(), kind, point.screen, native)
                            .map_err(|_| anyhow!("cannot create mouse event"))?;
                    self.stamp_pointer(&event, point)?;
                    event
                        .set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, count.into());
                    Ok(event)
                };
                (make(PointerPhase::Down)?, make(PointerPhase::Up)?)
            }
        };
        self.control.lock()?.down(target, pair)
    }

    pub fn hold(&mut self, name: &str) -> Result<()> {
        self.hold_at(name, None)
    }

    pub fn hold_at(&mut self, name: &str, point: Option<[f64; 2]>) -> Result<()> {
        let target = Target::parse(name)?;
        if matches!(target, Target::Mouse(_)) {
            if matches!(self.route()?, Route::Background(_))
                && self.requested != TargetedDelivery::Background
                && self.control.lock()?.len() == 0
            {
                self.drive()?;
            }
            if let Some(p) = point {
                self.move_to(p)?;
            } else if self.point.is_none() {
                let p = CGEvent::new(self.source.clone())
                    .map_err(|_| anyhow!("cannot read pointer"))?
                    .location();
                let bounds = &self.geometry.bounds;
                self.move_to([p.x - bounds.x, p.y - bounds.y])?;
            } else if matches!(self.target, FrameTarget::Window(_)) {
                ensure!(
                    self.target.bounds()? == self.geometry.bounds,
                    "target geometry changed"
                );
            }
        } else {
            self.keyboard_route()?;
        }
        self.down(target, 1)
    }

    pub fn release(&mut self, name: &str) -> Result<()> {
        self.control.lock()?.release(Target::parse(name)?)
    }

    pub fn press(&mut self, keys: &str, duration_ms: Option<u64>) -> Result<()> {
        let keys = if keys == "+" { "plus" } else { keys.trim() };
        let (modifiers, key) = keys
            .strip_suffix("++")
            .map(|mods| (mods, "plus"))
            .or_else(|| keys.rsplit_once('+'))
            .unwrap_or(("", keys));
        let mut names = modifiers
            .split_terminator('+')
            .map(str::trim)
            .collect::<Vec<_>>();
        let key = if key.eq_ignore_ascii_case("plus") {
            names.push("shift");
            "="
        } else {
            key
        };
        let mut chord = names
            .iter()
            .map(|name| Target::modifier(name))
            .collect::<Result<Vec<_>>>()?;
        chord.push(match keyboard::modifier_key_code_and_flag(key) {
            Some((code, flag)) => Target::Modifier(code, flag),
            None => Target::Key(keyboard::layout_key_code(key, &names)?),
        });
        let has_command = names.iter().any(|m| {
            matches!(
                m.to_ascii_lowercase().as_str(),
                "cmd" | "command" | "super" | "meta" | "win"
            )
        });
        if has_command {
            if let Route::Background(pid) = self.route()? {
                if crate::apps::frontmost_pid() != Some(pid) {
                    let combo = if duration_ms.is_none() {
                        let mods = names.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
                        Combo::parse(&mods, key)
                    } else {
                        None
                    };
                    match background_command(
                        self.target,
                        ax::focused_window_id_of_pid(pid),
                        combo.as_ref(),
                        |combo| menu_equivalent::try_press_enabled(pid, combo),
                    )? {
                        CommandRoute::Pressed => return self.check(),
                        CommandRoute::Drive => self.drive()?,
                        CommandRoute::Keyboard => {
                            if self.requested != TargetedDelivery::Background
                                && self.control.lock()?.len() == 0
                            {
                                self.drive()?;
                            }
                        }
                    }
                }
            }
        }
        self.keyboard_route()?;
        let start = self.control.lock()?.len();
        let result = (|| {
            for target in chord {
                if !self.control.lock()?.contains(target) {
                    self.down(target, 1)?;
                }
            }
            self.wait(
                duration_ms
                    .map(Duration::from_millis)
                    .unwrap_or(self.interval),
            )
        })();
        self.control.lock()?.release_from(start);
        result
    }

    pub fn type_text(&mut self, text: &str) -> Result<()> {
        self.keyboard_route()?;
        for chunk in keyboard::plan_chunks(text) {
            let (down, up) = match chunk {
                keyboard::TypingChunk::Text(run) => {
                    keyboard::key_events(&self.source, 0, Some(run))?
                }
                keyboard::TypingChunk::Control(ch) => keyboard::char_key_events(&self.source, ch)?,
            };
            let state = self.control.lock()?;
            state.post(&down);
            state.post(&up);
        }
        Ok(())
    }

    fn stamp_pointer(&self, event: &CGEvent, point: Pointer) -> Result<()> {
        if let (FrameTarget::Window(id), Some(_)) = (self.target, point.local) {
            for field in [
                51,
                EventField::MOUSE_EVENT_WINDOW_UNDER_MOUSE_POINTER,
                EventField::MOUSE_EVENT_WINDOW_UNDER_MOUSE_POINTER_THAT_CAN_HANDLE_THIS_EVENT,
            ] {
                event.set_integer_value_field(field, i64::from(id));
            }
        }
        point.apply(event)
    }

    fn prepare_pointer(&mut self) -> Result<()> {
        if !self.pointer_checked {
            if let Route::Background(pid) = self.route()? {
                if pointer_toolkit::detect(pid).is_some() {
                    self.drive()?;
                }
            }
            self.pointer_checked = true;
        }
        Ok(())
    }

    pub fn move_to(&mut self, point: [f64; 2]) -> Result<()> {
        let [x, y] = self.geometry.screen_point(point)?;
        self.prepare_pointer()?;
        if let (Route::Background(pid), FrameTarget::Window(id)) = (self.route()?, self.target) {
            if self.requested != TargetedDelivery::Background
                && self.control.lock()?.len() == 0
                && crate::windows::same_app_surface_over(pid, id, x, y).is_some()
            {
                self.drive()?;
            }
        }
        ensure!(
            self.target.bounds()? == self.geometry.bounds,
            "target geometry changed"
        );
        self.move_screen(CGPoint::new(x, y), &self.geometry.bounds)
    }

    fn move_screen(
        &mut self,
        screen: CGPoint,
        bounds: &crate::windows::WindowBounds,
    ) -> Result<()> {
        let point = Pointer {
            screen,
            local: matches!(self.route()?, Route::Background(_))
                .then(|| CGPoint::new(screen.x - bounds.x, screen.y - bounds.y)),
        };
        let (kind, button) = self
            .control
            .lock()?
            .button()
            .map(|b| pointer_event_type(PointerPhase::Move, b))
            .unwrap_or((CGEventType::MouseMoved, CGMouseButton::Left));
        let event = CGEvent::new_mouse_event(self.source.clone(), kind, point.screen, button)
            .map_err(|_| anyhow!("cannot create mouse move"))?;
        self.stamp_pointer(&event, point)?;
        let state = self.control.lock()?;
        state.moved(point)?;
        state.post(&event);
        self.point = Some(point);
        Ok(())
    }

    pub fn click(&mut self, point: [f64; 2], button: Button, count: u8) -> Result<()> {
        ensure!((1..=3).contains(&count), "click count must be 1..=3");
        self.move_to(point)?;
        self.click_here(button, count)
    }

    fn click_here(&self, button: Button, count: u8) -> Result<()> {
        for n in 1..=count {
            self.down(Target::Mouse(button), n)?;
            self.control.lock()?.release(Target::Mouse(button))?;
        }
        Ok(())
    }

    pub fn drag(&mut self, from: [f64; 2], to: [f64; 2]) -> Result<()> {
        self.drag_path(&[from, to])
    }

    pub fn drag_path(&mut self, points: &[[f64; 2]]) -> Result<()> {
        ensure!(points.len() >= 2, "drag path requires at least two points");
        for &p in points {
            self.geometry.screen_point(p)?;
        }
        if matches!(self.route()?, Route::Background(_))
            && self.requested != TargetedDelivery::Background
            && self.control.lock()?.len() == 0
        {
            self.drive()?;
        }
        self.move_to(points[0])?;
        self.hold_at("mouse_left", Some(points[0]))?;
        let result = (|| -> Result<()> {
            self.wait(Duration::from_millis(8))?;
            let segments = points.len() - 1;
            let max_per_segment = (160usize / segments).clamp(2, 24);
            for pair in points.windows(2) {
                let [x0, y0] = pair[0];
                let [x1, y1] = pair[1];
                let dist = ((x1 - x0).powi(2) + (y1 - y0).powi(2)).sqrt();
                let steps = ((dist / 12.0).ceil() as usize).clamp(2, max_per_segment);
                for i in 1..=steps {
                    let t = i as f64 / steps as f64;
                    self.move_to([x0 + (x1 - x0) * t, y0 + (y1 - y0) * t])?;
                    self.wait(Duration::from_millis(4))?;
                }
            }
            self.wait(Duration::from_millis(8))?;
            Ok(())
        })();
        let release = self.release("mouse_left");
        result.and(release)
    }

    pub fn scroll(&mut self, point: [f64; 2], dx: i32, dy: i32) -> Result<()> {
        self.move_to(point)?;
        let event =
            CGEvent::new_scroll_event(self.source.clone(), ScrollEventUnit::PIXEL, 2, dy, dx, 0)
                .map_err(|_| anyhow!("cannot create scroll event"))?;
        self.stamp_pointer(&event, self.point.unwrap())?;
        self.control.lock()?.post(&event);
        Ok(())
    }
}

#[derive(Debug)]
pub enum ElementAction {
    Press,
    Focus,
    SetValue(String),
}

impl DesktopBatch<'_> {
    pub fn element(&mut self, element: &RetainedElement, action: ElementAction) -> Result<()> {
        let FrameTarget::Window(window) = self.target else {
            anyhow::bail!("AX needs a window target")
        };
        let pid = window_server_description(window)
            .context("window closed")?
            .pid;
        let element = element.clone();
        let control = Arc::clone(&self.control);
        let timeout = Duration::from_secs_f32(crate::ax::tree::AX_MESSAGING_TIMEOUT_SECONDS);
        let fallback = run_ax_mutation(pid, timeout, move || -> Result<_> {
            let ptr = element.as_ptr() as ax::AXUIElementRef;
            ensure!(!ptr.is_null(), "missing AX element");
            // SAFETY: element owns a +1 reference throughout the AX call.
            unsafe {
                ensure!(
                    exact_target::element_window_id(ptr).is_some_and(|w| w.is(window)),
                    "element no longer belongs to this window"
                );
                ensure!(
                    ax::copy_bool_attr(ptr, "AXEnabled") != Some(false),
                    "element disabled"
                );
                drop(control.lock()?);
                let result = match &action {
                    ElementAction::Press => ax::perform_action(ptr, "AXPress"),
                    ElementAction::Focus => ax::set_bool_attr_true(ptr, "AXFocused"),
                    ElementAction::SetValue(text) => ax::set_string_attr(ptr, "AXValue", text),
                };
                if result == ax::kAXErrorSuccess {
                    return Ok(None);
                }
                ensure!(
                    matches!(
                        result,
                        ax::kAXErrorActionUnsupported
                            | ax::kAXErrorAttributeUnsupported
                            | ax::kAXErrorNotImplemented
                    ),
                    "AX action failed: {}",
                    ax::ax_error_name(result)
                );
                let (x, y) = ax::element_screen_center(ptr).context("no element bounds")?;
                Ok(Some((CGPoint::new(x, y), action)))
            }
        })??;
        if let Some((point, action)) = fallback {
            self.prepare_pointer()?;
            self.move_screen(point, &self.target.bounds()?)?;
            self.click_here(Button::Left, 1)?;
            if let ElementAction::SetValue(text) = action {
                self.pace()?;
                self.press("cmd+a", None)?;
                if text.is_empty() {
                    self.press("backspace", None)?;
                } else {
                    self.type_text(&text)?;
                }
            }
        }
        self.check()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_close_drives_the_other_window_without_pressing_the_app_menu() {
        let close = Combo::parse(&["cmd".into()], "w").unwrap();
        for focused in [Some(exact_target::AxWindowId::window(11)), None] {
            assert_eq!(
                background_command(FrameTarget::Window(22), focused, Some(&close), |_| {
                    panic!("cmd+w would close the focused window")
                }),
                Ok(CommandRoute::Drive)
            );
        }
    }

    #[test]
    fn timed_out_menu_press_never_routes_to_the_keyboard() {
        let close = Combo::parse(&["cmd".into()], "w").unwrap();
        let route = |code| {
            background_command(
                FrameTarget::Window(11),
                Some(exact_target::AxWindowId::window(11)),
                Some(&close),
                |_| PressResult::from_ax(code),
            )
        };
        assert_eq!(
            route(ax::kAXErrorCannotComplete),
            Err(UnknownOutcome(-25204))
        );
        assert_eq!(
            route(ax::kAXErrorActionUnsupported),
            Ok(CommandRoute::Keyboard)
        );
        assert_eq!(route(ax::kAXErrorSuccess), Ok(CommandRoute::Pressed));
    }
}
