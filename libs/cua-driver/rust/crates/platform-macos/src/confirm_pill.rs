// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use core_graphics::event::EventField;
use dispatch2::DispatchQueue;
use objc2::{declare_class, msg_send_id, mutability, rc::Retained, ClassType, DeclaredClass};
use objc2_app_kit::{
    NSAccessibility, NSBackingStoreType, NSBezelStyle, NSButton, NSColor, NSEvent, NSFont,
    NSLineBreakMode, NSPanel, NSScreen, NSStatusWindowLevel, NSTextField, NSView,
    NSWindowCollectionBehavior, NSWindowSharingType, NSWindowStyleMask,
};
use objc2_foundation::{MainThreadMarker, NSPoint, NSRect, NSSize, NSString};
use std::{
    cell::{Cell, OnceCell, RefCell},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, RwLock, RwLockReadGuard,
    },
};
use tokio::sync::oneshot;

pub struct ConfirmPrompt {
    pub title: String,
    pub detail: Option<String>,
    pub allow_label: String,
    pub cancel_label: String,
    /// Global Quartz points, measured from the primary display's top left.
    pub anchor: Option<[f64; 2]>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConfirmOutcome {
    Allowed,
    Cancelled,
    Dismissed,
}

#[must_use = "dropping the handle dismisses the prompt"]
pub struct ConfirmPill {
    finished: Arc<AtomicBool>,
}

struct Visible {
    panel: Retained<NSPanel>,
    finished: Arc<AtomicBool>,
    reply: oneshot::Sender<ConfirmOutcome>,
}

thread_local! {
    static PANEL: OnceCell<Retained<NSPanel>> = const { OnceCell::new() };
    static VISIBLE: RefCell<Option<Visible>> = const { RefCell::new(None) };
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) struct PillWindows {
    local: Option<u32>,
    external: Option<u32>,
}

impl PillWindows {
    pub(crate) fn excluded_window_ids(self) -> impl Iterator<Item = u32> {
        self.local
            .into_iter()
            .chain(self.external.filter(|id| Some(*id) != self.local))
    }

    pub(crate) fn is_empty(self) -> bool {
        self.local.is_none() && self.external.is_none()
    }

    fn replace(&mut self, next: Self) -> anyhow::Result<()> {
        if *self != next {
            crate::capture::stream::refresh_display_filters(next)?;
            *self = next;
        }
        Ok(())
    }
}

// ScreenCaptureKit can capture sharingNone windows. Hold a read guard through
// one-shot capture or until the new stream is registered for filter updates.
static WINDOWS: RwLock<PillWindows> = RwLock::new(PillWindows {
    local: None,
    external: None,
});

/// Waits for active display filters to update. Register before showing the helper panel.
pub fn set_external_excluded_window(id: Option<u32>) -> anyhow::Result<()> {
    let mut windows = WINDOWS.write().unwrap();
    let next = PillWindows {
        external: id,
        ..*windows
    };
    windows.replace(next)
}

pub(crate) fn is_pill(id: u32) -> bool {
    WINDOWS
        .read()
        .unwrap()
        .excluded_window_ids()
        .any(|w| w == id)
}

pub(crate) struct DisplayCapture(RwLockReadGuard<'static, PillWindows>);

impl DisplayCapture {
    pub(crate) fn begin() -> Self {
        Self(WINDOWS.read().unwrap())
    }

    pub(crate) fn windows(&self) -> PillWindows {
        *self.0
    }
}

fn on_main(work: impl FnOnce(MainThreadMarker) + Send + 'static) {
    if let Some(mtm) = MainThreadMarker::new() {
        work(mtm);
    } else {
        DispatchQueue::main().exec_async(move || work(MainThreadMarker::new().unwrap()));
    }
}

impl ConfirmPill {
    pub fn window_id() -> Option<u32> {
        WINDOWS.read().unwrap().local
    }

    /// Call on the AppKit main thread.
    pub fn prepare() -> anyhow::Result<()> {
        let mtm = MainThreadMarker::new()
            .ok_or_else(|| anyhow::anyhow!("AppKit main thread required"))?;
        PANEL.with(|cell| {
            if cell.get().is_some() {
                return Ok(());
            }
            let panel = new_panel(mtm);
            // SAFETY: a non-deferred NSPanel has a WindowServer number before ordering.
            let id = u32::try_from(unsafe { panel.windowNumber() })?;
            let mut windows = WINDOWS
                .try_write()
                .map_err(|_| anyhow::anyhow!("display capture in progress"))?;
            let next = PillWindows {
                local: Some(id),
                ..*windows
            };
            windows.replace(next)?;
            cell.set(panel).unwrap();
            Ok(())
        })
    }

    /// Requires a running AppKit event loop. A concurrent second prompt is dismissed.
    pub fn show(prompt: ConfirmPrompt) -> (Self, oneshot::Receiver<ConfirmOutcome>) {
        let (reply, rx) = oneshot::channel();
        let finished = Arc::new(AtomicBool::new(false));
        let handle = Self {
            finished: finished.clone(),
        };
        on_main(move |mtm| {
            if finished.load(Ordering::Acquire) || VISIBLE.with_borrow(Option::is_some) {
                let _ = reply.send(ConfirmOutcome::Dismissed);
                return;
            }
            if let Err(error) = Self::prepare() {
                tracing::warn!(%error, "cannot present confirmation");
                let _ = reply.send(ConfirmOutcome::Dismissed);
                return;
            }
            let panel = PANEL.with(|cell| cell.get().unwrap().clone());
            let Some((frame, card)) = make_card(mtm, prompt, &finished) else {
                let _ = reply.send(ConfirmOutcome::Dismissed);
                return;
            };
            panel.setFrame_display(frame, false);
            panel.setContentView(Some(&card));
            // SAFETY: order on main without making the panel key or activating NSApp.
            unsafe { panel.orderFrontRegardless() };
            VISIBLE.set(Some(Visible {
                panel,
                finished,
                reply,
            }));
        });
        (handle, rx)
    }

    pub fn dismiss(&self) {
        if !self.finished.swap(true, Ordering::AcqRel) {
            let finished = self.finished.clone();
            on_main(move |_| finish(&finished, ConfirmOutcome::Dismissed));
        }
    }
}

impl Drop for ConfirmPill {
    fn drop(&mut self) {
        self.dismiss();
    }
}

fn finish(ticket: &Arc<AtomicBool>, outcome: ConfirmOutcome) {
    let Some(visible) =
        VISIBLE.with_borrow_mut(|slot| slot.take_if(|v| Arc::ptr_eq(&v.finished, ticket)))
    else {
        return;
    };
    let outcome = if ticket.swap(true, Ordering::AcqRel) {
        ConfirmOutcome::Dismissed
    } else {
        outcome
    };
    visible.panel.orderOut(None);
    visible.panel.setContentView(None);
    let _ = visible.reply.send(outcome);
}

fn placement(
    screens: &[(NSRect, NSRect)],
    anchor: Option<[f64; 2]>,
    size: NSSize,
) -> Option<NSRect> {
    let &(primary, mut visible) = screens.first()?;
    let (x, y) = if let Some([x, y]) = anchor {
        // Quartz and AppKit use opposite Y axes with the primary display as origin.
        let y = primary.max().y - y;
        if !x.is_finite() || !y.is_finite() {
            return None;
        }
        let distance = |(frame, _): &(NSRect, NSRect)| {
            (x - x.clamp(frame.min().x, frame.max().x)).abs()
                + (y - y.clamp(frame.min().y, frame.max().y)).abs()
        };
        visible = screens
            .iter()
            .find(|(frame, _)| {
                x >= frame.min().x && x < frame.max().x && y > frame.min().y && y <= frame.max().y
            })
            .or_else(|| {
                screens
                    .iter()
                    .min_by(|a, b| distance(a).total_cmp(&distance(b)))
            })?
            .1;
        let below = y - 16. - size.height;
        (
            x,
            if below < visible.min().y {
                y + 16.
            } else {
                below
            },
        )
    } else {
        (visible.mid().x, visible.max().y - size.height - 32.)
    };
    if size.height > visible.size.height || size.width > visible.size.width {
        return None;
    }
    Some(NSRect::new(
        NSPoint::new(
            (x - size.width / 2.)
                .round()
                .clamp(visible.min().x, visible.max().x - size.width),
            y.round()
                .clamp(visible.min().y, visible.max().y - size.height),
        ),
        size,
    ))
}

struct ButtonState {
    outcome: ConfirmOutcome,
    ticket: Arc<AtomicBool>,
    pressed: Cell<bool>,
}

impl ButtonState {
    fn press(&self, user: bool) {
        self.pressed.set(user);
    }

    fn release(&self, user: bool, inside: bool) -> Option<ConfirmOutcome> {
        (self.pressed.replace(false) && user && inside).then_some(self.outcome)
    }
}

declare_class!(
    struct PillButton;

    // SAFETY: NSButton and all its ivars are confined to the AppKit main thread.
    unsafe impl ClassType for PillButton {
        type Super = NSButton;
        type Mutability = mutability::MainThreadOnly;
        const NAME: &'static str = "MakaConfirmPillButton";
    }

    impl DeclaredClass for PillButton {
        type Ivars = ButtonState;
    }

    // SAFETY: signatures match NSView/NSResponder. No target/action is installed:
    // AXPress and performClick: must not settle an approval.
    unsafe impl PillButton {
        #[method(acceptsFirstMouse:)]
        fn accepts_first_mouse(&self, _: Option<&NSEvent>) -> bool { true }

        #[method(mouseDown:)]
        fn mouse_down(&self, event: &NSEvent) {
            let pressed = user_mouse(event);
            self.ivars().press(pressed);
            // SAFETY: AppKit dispatches mouse events on main.
            unsafe { self.highlight(pressed) };
        }

        #[method(mouseUp:)]
        fn mouse_up(&self, event: &NSEvent) {
            let state = self.ivars();
            // SAFETY: the event belongs to this button's window on main.
            let inside = unsafe {
                self.highlight(false);
                self.mouse_inRect(self.convertPoint_fromView(event.locationInWindow(), None), self.bounds())
            };
            if let Some(outcome) = state.release(user_mouse(event), inside) {
                finish(&state.ticket, outcome);
            }
        }
    }
);

fn user_mouse(event: &NSEvent) -> bool {
    crate::input::native_move::retained_cg_event(event).is_some_and(|cg| {
        is_user_source(
            cg.get_integer_value_field(EventField::EVENT_SOURCE_UNIX_PROCESS_ID),
            cg.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA),
        )
    })
}

fn is_user_source(pid: i64, tag: i64) -> bool {
    pid == 0 && tag != crate::input::desktop::EVENT_TAG
}

fn new_panel(mtm: MainThreadMarker) -> Retained<NSPanel> {
    // SAFETY: AppKit setup on main. Keep one window number across orderOut
    // and orderFront so existing SCContentFilters continue to exclude it.
    unsafe {
        let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
            mtm.alloc(),
            NSRect::new(NSPoint::ZERO, NSSize::new(1., 1.)),
            NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
            NSBackingStoreType::NSBackingStoreBuffered,
            false,
        );
        panel.setReleasedWhenClosed(false);
        panel.setSharingType(NSWindowSharingType::NSWindowSharingNone);
        panel.setFloatingPanel(true);
        panel.setBecomesKeyOnlyIfNeeded(true);
        panel.setHidesOnDeactivate(false);
        panel.setMovable(false);
        panel.setExcludedFromWindowsMenu(true);
        panel.setAccessibilityHidden(true);
        panel.setLevel(NSStatusWindowLevel);
        panel.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::IgnoresCycle,
        );
        panel.setOpaque(false);
        panel.setBackgroundColor(Some(&NSColor::clearColor()));
        panel.setHasShadow(false);
        panel
    }
}

impl ConfirmPrompt {
    fn actions(&self) -> [(&str, ConfirmOutcome); 2] {
        [
            (&self.cancel_label, ConfirmOutcome::Cancelled),
            (&self.allow_label, ConfirmOutcome::Allowed),
        ]
    }
}

#[repr(C)]
struct CGColor {
    _private: [u8; 0],
}
// SAFETY: CoreGraphics CGColorRef has Objective-C type encoding `^{CGColor=}`.
unsafe impl objc2::RefEncode for CGColor {
    const ENCODING_REF: objc2::Encoding =
        objc2::Encoding::Pointer(&objc2::Encoding::Struct("CGColor", &[]));
}

fn make_card(
    mtm: MainThreadMarker,
    prompt: ConfirmPrompt,
    ticket: &Arc<AtomicBool>,
) -> Option<(NSRect, Retained<NSView>)> {
    let screens: Vec<_> = NSScreen::screens(mtm)
        .iter()
        .map(|s| (s.frame(), s.visibleFrame()))
        .collect();
    let height = if prompt.detail.is_some() { 62. } else { 50. };
    // SAFETY: mtm witnesses AppKit main-thread affinity. The view retains its children.
    unsafe {
        let [cancel, allow] = prompt.actions().map(|(label, outcome)| {
            let this = mtm.alloc::<PillButton>().set_ivars(ButtonState {
                outcome,
                ticket: ticket.clone(),
                pressed: Cell::new(false),
            });
            let b: Retained<PillButton> = msg_send_id![super(this), initWithFrame: NSRect::ZERO];
            b.setBezelStyle(NSBezelStyle::Push);
            b.setTitle(&NSString::from_str(label));
            b.sizeToFit();
            b
        });
        allow.setBezelColor(Some(&NSColor::controlAccentColor()));
        let mut x = 260.;
        for b in [&cancel, &allow] {
            let width = b.frame().size.width.max(72.);
            b.setFrame(NSRect::new(
                NSPoint::new(x, (height - 32.) / 2.),
                NSSize::new(width, 32.),
            ));
            x += width + 6.;
        }
        let width = x + 6.;
        let size = NSSize::new(width, height);
        let pad = 16.;
        let pill_frame = placement(&screens, prompt.anchor, size)?;
        let panel_size = NSSize::new(width + pad * 2., height + pad * 2.);
        let panel_frame = NSRect::new(
            NSPoint::new(pill_frame.origin.x - pad, pill_frame.origin.y - pad),
            panel_size,
        );

        let root = NSView::initWithFrame(mtm.alloc(), NSRect::new(NSPoint::ZERO, panel_size));
        root.setWantsLayer(true);

        // Draw rounded surface & soft drop shadow on a child CALayer inside transparent padding
        // so macOS WindowServer never paints opaque rectangular corners around the pill.
        let shadow_host =
            NSView::initWithFrame(mtm.alloc(), NSRect::new(NSPoint::new(pad, pad), size));
        shadow_host.setWantsLayer(true);
        let shadow_layer = shadow_host.layer()?;
        let surface = NSColor::colorWithSRGBRed_green_blue_alpha(0.14, 0.14, 0.17, 0.96);
        let border = NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.16);
        let shadow_color = NSColor::colorWithSRGBRed_green_blue_alpha(0.0, 0.0, 0.0, 1.0);
        let surface_cg: *const CGColor = objc2::msg_send![&*surface, CGColor];
        let border_cg: *const CGColor = objc2::msg_send![&*border, CGColor];
        let shadow_cg: *const CGColor = objc2::msg_send![&*shadow_color, CGColor];
        let _: () = objc2::msg_send![&*shadow_layer, setBackgroundColor: surface_cg];
        let _: () = objc2::msg_send![&*shadow_layer, setBorderColor: border_cg];
        shadow_layer.setBorderWidth(1.0);
        shadow_layer.setCornerRadius(17.);
        let _: () = objc2::msg_send![&*shadow_layer, setShadowColor: shadow_cg];
        shadow_layer.setShadowOpacity(0.28);
        shadow_layer.setShadowRadius(10.0);
        shadow_layer.setShadowOffset(NSSize::new(0., -3.));

        let card = NSView::initWithFrame(mtm.alloc(), NSRect::new(NSPoint::ZERO, size));
        card.setWantsLayer(true);
        let layer = card.layer()?;
        layer.setCornerRadius(17.);
        layer.setMasksToBounds(true);
        card.addSubview(&allow);
        card.addSubview(&cancel);
        let label = |text: &str, y, font: &NSFont| {
            let field = NSTextField::labelWithString(&NSString::from_str(text), mtm);
            field.setUsesSingleLineMode(true);
            field.setLineBreakMode(NSLineBreakMode::NSLineBreakByTruncatingTail);
            field.setFont(Some(font));
            field.setFrame(NSRect::new(NSPoint::new(16., y), NSSize::new(234., 18.)));
            card.addSubview(&field);
            field
        };
        let primary_fg = NSColor::colorWithSRGBRed_green_blue_alpha(0.96, 0.96, 0.98, 1.0);
        let secondary_fg = NSColor::colorWithSRGBRed_green_blue_alpha(0.72, 0.72, 0.76, 1.0);
        let title_y = if let Some(detail) = prompt.detail {
            label(&detail, 12., &NSFont::systemFontOfSize(12.)).setTextColor(Some(&secondary_fg));
            31.
        } else {
            16.
        };
        label(&prompt.title, title_y, &NSFont::boldSystemFontOfSize(13.))
            .setTextColor(Some(&primary_fg));
        shadow_host.addSubview(&card);
        root.addSubview(&shadow_host);
        Some((panel_frame, root))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_panel_is_excluded_until_unregistered() {
        let ids = || {
            DisplayCapture::begin()
                .windows()
                .excluded_window_ids()
                .collect::<Vec<_>>()
        };
        set_external_excluded_window(Some(81234)).unwrap();
        assert_eq!(ids(), [81234]);
        assert!(is_pill(81234));
        assert_eq!(ConfirmPill::window_id(), None);
        set_external_excluded_window(None).unwrap();
        assert!(ids().is_empty());
        assert!(!is_pill(81234));
    }

    #[test]
    fn anchors_use_quartz_points_and_respect_each_visible_frame() {
        let rect = |x, y, w, h| NSRect::new(NSPoint::new(x, y), NSSize::new(w, h));
        let screens = [
            (rect(0., 0., 1200., 800.), rect(0., 60., 1200., 716.)),
            (
                rect(-1000., -200., 1000., 800.),
                rect(-950., -200., 950., 776.),
            ),
            (rect(0., 800., 900., 700.), rect(0., 800., 900., 676.)),
        ];
        let place = |p| {
            placement(&screens, p, NSSize::new(400., 50.))
                .unwrap()
                .origin
        };
        assert_eq!(place(None), NSPoint::new(400., 694.));
        assert_eq!(place(Some([1199., 790.])), NSPoint::new(800., 60.));
        assert_eq!(place(Some([600., 690.])), NSPoint::new(400., 126.));
        assert_eq!(place(Some([-999., 200.])), NSPoint::new(-950., 526.));
        assert_eq!(place(Some([-1., 999.])), NSPoint::new(-400., -183.));
        assert_eq!(place(Some([500., -500.])), NSPoint::new(300., 1234.));
        assert_eq!(place(Some([0., 0.])), NSPoint::new(0., 726.));
        assert_eq!(placement(&screens, None, NSSize::new(1300., 50.)), None);
    }

    #[test]
    fn only_a_complete_user_click_settles_the_labeled_action() {
        let prompt = ConfirmPrompt {
            title: "Send".into(),
            detail: None,
            anchor: None,
            allow_label: "允许".into(),
            cancel_label: "取消".into(),
        };
        let user = is_user_source(0, 0);
        let drive = is_user_source(0, i64::from_be_bytes(*b"maka-cua"));
        let app = is_user_source(i64::from(std::process::id()), 0);
        let actions = prompt.actions().map(|(label, outcome)| {
            let button = ButtonState {
                outcome,
                ticket: Arc::new(AtomicBool::new(false)),
                pressed: Cell::new(false),
            };
            for (down, up, inside) in [
                (user, user, false),
                (drive, user, true),
                (user, drive, true),
                (app, app, true),
            ] {
                button.press(down);
                assert_eq!(button.release(up, inside), None);
            }
            button.press(user);
            let result = button.release(user, true);
            assert_eq!(button.release(user, true), None);
            (label, result)
        });
        assert_eq!(
            actions,
            [
                ("取消", Some(ConfirmOutcome::Cancelled)),
                ("允许", Some(ConfirmOutcome::Allowed))
            ]
        );
    }
}
