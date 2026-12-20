// SPDX-License-Identifier: MIT

//! Windows native input-interruption resource. No model or serialized authority.
//!
//! The owner supplies an actual bound producer. It must keep this resource in
//! the existing desktop actor, start it only inside admitted input, and await
//! `close` on a blocking worker before confirming turn/epoch cleanup.

pub use cua_driver_core::windows_interruption::{InterruptionSink, PhysicalInput};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyboardDecision {
    Forward,
    Activity,
    Escape,
}

fn keyboard_decision(code: i32, message: usize, vk: u32, flags: u32) -> KeyboardDecision {
    if code != 0 || !matches!(message, 0x100 | 0x104) || flags & 0x10 != 0 {
        return KeyboardDecision::Forward;
    }
    if vk == 0x1b {
        KeyboardDecision::Escape
    } else {
        KeyboardDecision::Activity
    }
}

fn mouse_activity(code: i32, message: usize, flags: u32) -> bool {
    code == 0
        && flags & 1 == 0
        && message
            .checked_sub(0x201)
            .is_some_and(|offset| offset <= 9 && (0x249_u32 & (1_u32 << offset)) != 0)
}

// A panic may be held only while independent physical cleanup is attempted.
// It is resumed at the ordinary Rust boundary, never converted into a resource
// error or permission to continue. Native Result::Err keeps its existing debt.
#[cfg(target_os = "windows")]
#[derive(Default)]
struct Cleanup {
    failures: Vec<String>,
    panic: Option<Box<dyn std::any::Any + Send>>,
}
#[cfg(target_os = "windows")]
impl Cleanup {
    fn attempt(&mut self, cleanup: impl FnOnce() -> Result<(), String>) {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(cleanup)) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => self.failures.push(error),
            Err(payload) if self.panic.is_none() => self.panic = Some(payload),
            // Dropping an arbitrary second payload can itself panic and skip
            // the remaining cleanup. Preserve the first on this terminal path.
            Err(secondary) => std::mem::forget(secondary),
        }
    }
    fn finish(self) -> Vec<String> {
        if let Some(payload) = self.panic {
            std::panic::resume_unwind(payload);
        }
        self.failures
    }
}

#[cfg(target_os = "windows")]
mod native {
    use super::{
        keyboard_decision, mouse_activity, InterruptionSink, KeyboardDecision, PhysicalInput,
    };
    use std::{
        cell::Cell,
        panic::{catch_unwind, resume_unwind, AssertUnwindSafe},
        rc::Rc,
        sync::{
            atomic::{AtomicBool, Ordering},
            mpsc, Arc,
        },
        thread::{self, JoinHandle},
    };
    use tokio::sync::watch;
    use windows::Win32::{
        Foundation::{
            CloseHandle, HANDLE, HINSTANCE, LPARAM, LRESULT, WAIT_FAILED, WAIT_OBJECT_0, WPARAM,
        },
        System::{
            LibraryLoader::GetModuleHandleW,
            Threading::{CreateEventW, SetEvent},
        },
        UI::WindowsAndMessaging::{
            CallNextHookEx, DispatchMessageW, MsgWaitForMultipleObjectsEx, PeekMessageW,
            SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, HHOOK, KBDLLHOOKSTRUCT, MSG,
            MSLLHOOKSTRUCT, MWMO_INPUTAVAILABLE, PM_NOREMOVE, PM_REMOVE, QS_ALLINPUT,
            WH_KEYBOARD_LL, WH_MOUSE_LL, WM_APP, WM_QUIT,
        },
    };

    /// An owned event HANDLE stored as an address so the wrapper can cross
    /// threads without asserting Send/Sync for unrelated Win32 handle types.
    struct StopEvent(usize);
    impl StopEvent {
        fn new() -> Result<Self, String> {
            // SAFETY: no security/name pointers; the returned handle is owned.
            unsafe { CreateEventW(None, true, false, None) }
                .map(|event| Self(event.0 as usize))
                .map_err(|error| format!("create native interruption stop event: {error}"))
        }
        fn handle(&self) -> HANDLE {
            HANDLE(self.0 as *mut _)
        }
        fn signal(&self) -> Result<(), String> {
            // SAFETY: Arc ownership keeps this event open through every wait.
            unsafe { SetEvent(self.handle()) }
                .map_err(|error| format!("signal native interruption stop: {error}"))
        }
    }
    impl Drop for StopEvent {
        fn drop(&mut self) {
            // SAFETY: the last Arc owns the single event handle.
            let _ = unsafe { CloseHandle(self.handle()) };
        }
    }

    struct CallbackState {
        sink: Arc<dyn InterruptionSink>,
        escape_sent: AtomicBool,
        stop: Arc<StopEvent>,
    }
    enum CallbackFailure {
        Native(String),
        Panicked(Box<dyn std::any::Any + Send>),
        Transferred,
    }
    struct CallbackContext {
        state: Arc<CallbackState>,
        // Low-level callbacks and this slot belong to the installing thread.
        // Cell avoids poisoning or a RefCell borrow panic inside the ABI guard.
        failure: Cell<Option<CallbackFailure>>,
    }
    impl CallbackContext {
        fn fail(&self, failure: CallbackFailure) {
            let previous = self.failure.take();
            // An earlier native error must never hide a later original panic.
            let failure = match (previous, failure) {
                (
                    Some(previous @ CallbackFailure::Panicked(_)),
                    CallbackFailure::Panicked(secondary),
                ) => {
                    std::mem::forget(secondary);
                    previous
                }
                (Some(previous @ CallbackFailure::Panicked(_)), CallbackFailure::Native(_)) => {
                    previous
                }
                (_, failure @ CallbackFailure::Panicked(_)) | (None, failure) => failure,
                (Some(previous), _) => previous,
            };
            self.failure.set(Some(failure));
            // SAFETY: this exact owned event remains open through callbacks.
            // Signalling is a stop request, never physical cleanup proof.
            let _ = unsafe { SetEvent(self.state.stop.handle()) };
        }
        fn failed(&self) -> bool {
            let failure = self.failure.take();
            let failed = failure.is_some();
            self.failure.set(failure);
            failed
        }
        fn emit(&self, input: PhysicalInput) {
            if self.failed()
                || (input == PhysicalInput::Escape
                    && self.state.escape_sent.swap(true, Ordering::AcqRel))
            {
                return;
            }
            if let Err(reason) = self.state.sink.notify(input) {
                self.fail(CallbackFailure::Native(reason));
            }
            if input == PhysicalInput::Escape {
                // Stop only this physical native resource, never another Run.
                if let Err(reason) = self.state.stop.signal() {
                    self.fail(CallbackFailure::Native(reason));
                }
            }
        }
        fn guard<T>(&self, call: impl FnOnce() -> T) -> Option<T> {
            // This is the real OS callback boundary. Hold the original payload
            // on this thread, return through the ABI, then unhook before unwind.
            match catch_unwind(AssertUnwindSafe(call)) {
                Ok(value) => Some(value),
                Err(payload) => {
                    self.fail(CallbackFailure::Panicked(payload));
                    None
                }
            }
        }
    }

    thread_local! {
        // Physical hook custody, not a permission registry. Never hold a TLS
        // borrow across sink.notify: it can synchronously reenter a callback.
        static CALLBACK: Cell<Option<Rc<CallbackContext>>> = const { Cell::new(None) };
    }
    fn callback_context() -> Option<Rc<CallbackContext>> {
        CALLBACK
            .try_with(|slot| {
                let current = slot.take();
                slot.set(current.clone());
                current
            })
            .ok()
            .flatten()
    }

    unsafe extern "system" fn keyboard(code: i32, message: WPARAM, data: LPARAM) -> LRESULT {
        if let Some(context) = callback_context().filter(|_| code == 0 && data.0 != 0) {
            let consumed = Cell::new(false);
            let _ = context.guard(|| {
                // SAFETY: HC_ACTION supplies this struct for this callback only.
                let key = unsafe { &*(data.0 as *const KBDLLHOOKSTRUCT) };
                match keyboard_decision(code, message.0, key.vkCode, key.flags.0) {
                    KeyboardDecision::Escape => {
                        // Preserve physical Esc routing even if notify panics.
                        consumed.set(true);
                        context.emit(PhysicalInput::Escape);
                    }
                    KeyboardDecision::Activity => {
                        context.emit(PhysicalInput::Activity);
                    }
                    KeyboardDecision::Forward => {}
                }
            });
            if consumed.get() {
                return LRESULT(1);
            }
        }
        // SAFETY: forward the original hook arguments without retaining them.
        unsafe { CallNextHookEx(None, code, message, data) }
    }

    unsafe extern "system" fn mouse(code: i32, message: WPARAM, data: LPARAM) -> LRESULT {
        if let Some(context) = callback_context().filter(|_| code == 0 && data.0 != 0) {
            let _ = context.guard(|| {
                // SAFETY: same callback-lifetime OS contract as keyboard.
                let pointer = unsafe { &*(data.0 as *const MSLLHOOKSTRUCT) };
                if mouse_activity(code, message.0, pointer.flags) {
                    context.emit(PhysicalInput::Activity);
                }
            });
        }
        // Activity observation never swallows a mouse event.
        unsafe { CallNextHookEx(None, code, message, data) }
    }

    fn unhook(hook: HHOOK, label: &str) -> Result<(), String> {
        // SAFETY: only the installing thread owns and releases this hook.
        unsafe { UnhookWindowsHookEx(hook) }
            .map_err(|error| format!("unhook native {label} interruption monitor: {error}"))
    }

    fn run(
        state: Arc<CallbackState>,
        ready: mpsc::SyncSender<Result<(), String>>,
    ) -> Result<(), String> {
        let mut key = None;
        let mut pointer = None;
        let mut cleanup = super::Cleanup::default();
        cleanup.attempt(|| {
            // SAFETY: current module and callback ABI are valid for these hooks.
            let module = unsafe { GetModuleHandleW(None) }
                .map_err(|error| format!("resolve native interruption module: {error}"))?;
            key = Some(
                unsafe {
                    SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard), Some(HINSTANCE(module.0)), 0)
                }
                .map_err(|error| {
                    format!("install native keyboard interruption monitor: {error}")
                })?,
            );
            pointer = Some(
                unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse), Some(HINSTANCE(module.0)), 0) }
                    .map_err(|error| {
                        format!("install native mouse interruption monitor: {error}")
                    })?,
            );
            let mut message = MSG::default();
            // SAFETY: establish the installing thread's message queue before ready.
            let _ = unsafe { PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE) };
            CALLBACK.with(|slot| {
                slot.set(Some(Rc::new(CallbackContext {
                    state: state.clone(),
                    failure: Cell::new(None),
                })))
            });
            if ready.send(Ok(())).is_err() {
                Err("native interruption startup observer disappeared".into())
            } else {
                'messages: loop {
                    // SAFETY: the owned event remains open and messages are pumped
                    // on the installing thread. A stop wake is not completion proof;
                    // the actual unhook and thread result below provide that proof.
                    let event = unsafe {
                        MsgWaitForMultipleObjectsEx(
                            Some(&[state.stop.handle()]),
                            u32::MAX,
                            QS_ALLINPUT,
                            MWMO_INPUTAVAILABLE,
                        )
                    };
                    if event == WAIT_OBJECT_0 {
                        break Ok(());
                    }
                    if event == WAIT_FAILED {
                        break Err(format!(
                            "native interruption message wait: {}",
                            windows::core::Error::from_win32()
                        ));
                    }
                    if event.0 != WAIT_OBJECT_0.0 + 1 {
                        break Err(format!(
                            "unexpected native interruption wait result: {}",
                            event.0
                        ));
                    }
                    while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
                        if message.message == WM_QUIT || message.message == WM_APP + 1 {
                            break 'messages Ok(());
                        }
                        unsafe {
                            let _ = TranslateMessage(&message);
                            DispatchMessageW(&message);
                        }
                    }
                }
            }
        });
        // A callback panic happened before any teardown. Preserve it as the
        // original even if an independent unhook also panics. Keep the TLS
        // terminal marker until clear so teardown cannot call the sink again.
        if let Some(context) = callback_context() {
            let failure = context.failure.replace(Some(CallbackFailure::Transferred));
            match failure {
                Some(CallbackFailure::Panicked(payload)) => {
                    if let Some(secondary) = cleanup.panic.replace(payload) {
                        std::mem::forget(secondary);
                    }
                }
                Some(CallbackFailure::Native(reason)) => cleanup.failures.push(reason),
                Some(CallbackFailure::Transferred) | None => {}
            }
        }
        // Attempt every independent cleanup before rethrowing the original
        // panic. Native unhook failures remain unconfirmed, never fake ACKs.
        cleanup.attempt(|| pointer.take().map_or(Ok(()), |hook| unhook(hook, "mouse")));
        cleanup.attempt(|| key.take().map_or(Ok(()), |hook| unhook(hook, "keyboard")));
        cleanup.attempt(|| {
            let context = CALLBACK.with(Cell::take);
            match context.and_then(|context| context.failure.take()) {
                Some(CallbackFailure::Native(reason)) => Err(reason),
                Some(CallbackFailure::Panicked(payload)) => resume_unwind(payload),
                Some(CallbackFailure::Transferred) | None => Ok(()),
            }
        });
        let failures = cleanup.finish();
        if failures.is_empty() {
            Ok(())
        } else {
            Err(failures.join("; "))
        }
    }

    #[derive(Clone, Copy)]
    enum MonitorCompletion {
        Running,
        Returned,
        Panicked,
    }

    fn monitor_worker(
        call: impl FnOnce() -> Result<(), String>,
        finished: watch::Sender<MonitorCompletion>,
    ) -> Result<(), String> {
        match catch_unwind(AssertUnwindSafe(call)) {
            Ok(result) => {
                finished.send_replace(MonitorCompletion::Returned);
                result
            }
            Err(payload) => {
                finished.send_replace(MonitorCompletion::Panicked);
                resume_unwind(payload)
            }
        }
    }

    fn monitor_finished(completion: &watch::Receiver<MonitorCompletion>) -> bool {
        !matches!(*completion.borrow(), MonitorCompletion::Running)
            || completion.has_changed().is_err()
    }

    pub struct WindowsInterruptionMonitor {
        stop: Arc<StopEvent>,
        thread: Option<JoinHandle<Result<(), String>>>,
        completion: watch::Receiver<MonitorCompletion>,
    }
    impl WindowsInterruptionMonitor {
        /// Blocking native startup. Run on the existing blocking worker.
        pub fn start(sink: Arc<dyn InterruptionSink>) -> Result<Self, String> {
            let stop = Arc::new(StopEvent::new()?);
            let state = Arc::new(CallbackState {
                sink,
                escape_sent: AtomicBool::new(false),
                stop: stop.clone(),
            });
            let (ready, readiness) = mpsc::sync_channel(1);
            let (finished, completion) = watch::channel(MonitorCompletion::Running);
            let worker = thread::Builder::new()
                .name("cua-windows-interruption".into())
                .spawn(move || monitor_worker(|| run(state, ready), finished))
                .map_err(|error| format!("start native interruption thread: {error}"))?;
            let mut monitor = Self {
                stop,
                thread: Some(worker),
                completion,
            };
            match readiness.recv() {
                Ok(Ok(())) => Ok(monitor),
                Ok(Err(reason)) => {
                    let cleanup = monitor.join();
                    Err(match cleanup {
                        Ok(()) => reason,
                        Err(cleanup) => format!("{reason}; {cleanup}"),
                    })
                }
                Err(_) => {
                    let cleanup = monitor.join();
                    Err(cleanup
                        .err()
                        .unwrap_or_else(|| "native interruption thread ended before ready".into()))
                }
            }
        }
        pub(super) fn has_finished(&self) -> bool {
            // Sender disappearance can never silently authorize another input.
            monitor_finished(&self.completion)
        }
        fn join(&mut self) -> Result<(), String> {
            self.thread
                .take()
                .map_or(Ok(()), |worker| match worker.join() {
                    Ok(result) => result,
                    Err(payload) => resume_unwind(payload),
                })
        }
        /// Blocking exact native settlement, including failure. The actor must
        /// retain this call even if the original observation is cancelled.
        pub fn close(mut self) -> Result<(), String> {
            let wake = self.stop.signal();
            let result = self.join();
            match (wake, result) {
                (Ok(()), result) => result,
                (Err(wake), Ok(())) => Err(wake),
                (Err(wake), Err(result)) => Err(format!("{wake}; {result}")),
            }
        }
    }
    impl Drop for WindowsInterruptionMonitor {
        fn drop(&mut self) {
            if self.thread.is_some() {
                // Fallback requests stop only. It does not claim cleanup; the
                // desktop actor must own close/join and the completion receiver.
                let _ = self.stop.signal();
            }
        }
    }
    #[cfg(test)]
    pub(super) async fn test_monitor(
        call: impl FnOnce() -> Result<(), String> + Send + 'static,
    ) -> Result<WindowsInterruptionMonitor, String> {
        let stop = Arc::new(StopEvent::new()?);
        let (finished, mut completion) = watch::channel(MonitorCompletion::Running);
        let thread = thread::spawn(move || monitor_worker(call, finished));
        while matches!(*completion.borrow(), MonitorCompletion::Running) {
            completion
                .changed()
                .await
                .map_err(|_| "fixture monitor lost its terminal notice")?;
        }
        Ok(WindowsInterruptionMonitor {
            stop,
            thread: Some(thread),
            completion,
        })
    }

    #[cfg(test)]
    mod boundary_tests {
        use super::*;
        struct Panics;
        impl InterruptionSink for Panics {
            fn notify(&self, _: PhysicalInput) -> Result<(), String> {
                std::panic::panic_any(73_u64)
            }
        }
        #[test]
        fn callback_guard_returns_through_abi_then_original_payload_reaches_join() {
            let worker = std::thread::spawn(|| {
                let context = CallbackContext {
                    state: Arc::new(CallbackState {
                        sink: Arc::new(Panics),
                        escape_sent: AtomicBool::new(false),
                        stop: Arc::new(StopEvent::new().unwrap()),
                    }),
                    failure: Cell::new(Some(CallbackFailure::Native(
                        "earlier native failure".into(),
                    ))),
                };
                // A previous native error must not mask a genuine later panic.
                let returned = context.guard(|| context.state.sink.notify(PhysicalInput::Activity));
                assert!(returned.is_none());
                let mut cleanup = super::super::Cleanup::default();
                let mut trace = Vec::new();
                cleanup.attempt(|| {
                    trace.push("unhook mouse");
                    Ok(())
                });
                cleanup.attempt(|| {
                    trace.push("unhook keyboard");
                    Ok(())
                });
                assert_eq!(trace, ["unhook mouse", "unhook keyboard"]);
                cleanup.attempt(|| match context.failure.take() {
                    Some(CallbackFailure::Panicked(payload)) => resume_unwind(payload),
                    _ => panic!("callback original panic was lost"),
                });
                cleanup.finish();
            });
            let original = worker.join().unwrap_err();
            assert_eq!(original.downcast_ref::<u64>(), Some(&73));
        }
        #[test]
        fn physical_escape_is_consumed_even_when_sink_panics() {
            let context = Rc::new(CallbackContext {
                state: Arc::new(CallbackState {
                    sink: Arc::new(Panics),
                    escape_sent: AtomicBool::new(false),
                    stop: Arc::new(StopEvent::new().unwrap()),
                }),
                failure: Cell::new(None),
            });
            CALLBACK.with(|slot| slot.set(Some(context.clone())));
            let key = KBDLLHOOKSTRUCT {
                vkCode: 0x1b,
                ..Default::default()
            };
            // Real callback ABI with a valid stack-lifetime OS struct; no hook,
            // input injection, desktop, or cleanup acknowledgement is claimed.
            let result = unsafe {
                keyboard(
                    0,
                    WPARAM(0x100),
                    LPARAM((&key as *const KBDLLHOOKSTRUCT) as isize),
                )
            };
            assert_eq!(result.0, 1);
            let held = CALLBACK.with(Cell::take).unwrap();
            assert!(Rc::ptr_eq(&held, &context));
            match context.failure.take() {
                Some(CallbackFailure::Panicked(payload)) => {
                    assert_eq!(payload.downcast_ref::<u64>(), Some(&73))
                }
                _ => panic!("physical escape lost original callback panic"),
            }
        }
        #[test]
        fn callback_primary_is_not_replaced_by_unhook_panic() {
            let mut cleanup = super::super::Cleanup {
                panic: Some(Box::new(73_u64)),
                ..Default::default()
            };
            cleanup.attempt(|| std::panic::panic_any(99_u64));
            let original =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cleanup.finish()))
                    .unwrap_err();
            assert_eq!(original.downcast_ref::<u64>(), Some(&73));
        }
        #[test]
        fn terminal_or_disconnected_monitor_watch_is_never_running() {
            for terminal in [MonitorCompletion::Returned, MonitorCompletion::Panicked] {
                let (sender, receiver) = watch::channel(MonitorCompletion::Running);
                assert!(!monitor_finished(&receiver));
                sender.send_replace(terminal);
                assert!(monitor_finished(&receiver));
            }
            let (sender, receiver) = watch::channel(MonitorCompletion::Running);
            drop(sender);
            assert!(monitor_finished(&receiver));
        }
    }
}

#[cfg(target_os = "windows")]
pub use native::WindowsInterruptionMonitor;

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "windows")]
    #[test]
    fn cleanup_finally_preserves_first_payload_and_attempts_every_step() {
        let mut trace = Vec::new();
        let original = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut cleanup = Cleanup::default();
            cleanup.attempt(|| {
                trace.push("resume");
                std::panic::panic_any(37_u64)
            });
            cleanup.attempt(|| {
                trace.push("up");
                Err("native release debt".into())
            });
            cleanup.attempt(|| {
                trace.push("restore");
                Ok(())
            });
            cleanup.attempt(|| {
                trace.push("mouse hook");
                Ok(())
            });
            cleanup.attempt(|| {
                trace.push("keyboard hook");
                Ok(())
            });
            cleanup.attempt(|| {
                trace.push("tls");
                Ok(())
            });
            cleanup.finish();
        }))
        .unwrap_err();
        assert_eq!(original.downcast_ref::<u64>(), Some(&37));
        assert_eq!(
            trace,
            [
                "resume",
                "up",
                "restore",
                "mouse hook",
                "keyboard hook",
                "tls"
            ]
        );
    }
    #[cfg(target_os = "windows")]
    #[test]
    fn ordinary_native_cleanup_error_is_not_a_panic() {
        let mut cleanup = Cleanup::default();
        cleanup.attempt(|| Err("native release debt".into()));
        cleanup.attempt(|| Ok(()));
        assert_eq!(cleanup.finish(), ["native release debt"]);
    }
    #[test]
    fn physical_escape_keydown_is_the_only_consumed_keyboard_decision() {
        for message in [0x100, 0x104] {
            assert_eq!(
                keyboard_decision(0, message, 0x1b, 0),
                KeyboardDecision::Escape
            );
        }
        for (code, message, vk, flags) in [
            (-1, 0x100, 0x1b, 0),
            (1, 0x100, 0x1b, 0),
            (0, 0x101, 0x1b, 0),
            (0, 0x105, 0x1b, 0),
            (0, 0x100, 0x1b, 0x10),
            (0, 0x104, 0x1b, 0x12),
        ] {
            assert_eq!(
                keyboard_decision(code, message, vk, flags),
                KeyboardDecision::Forward
            );
        }
        assert_eq!(
            keyboard_decision(0, 0x100, 0x41, 0),
            KeyboardDecision::Activity
        );
    }
    #[test]
    fn physical_mouse_activity_filters_injected_and_other_messages() {
        for offset in 0..=12 {
            let expected = offset <= 9 && 0x249 & (1 << offset) != 0;
            assert_eq!(mouse_activity(0, 0x201 + offset, 0), expected);
            assert!(!mouse_activity(0, 0x201 + offset, 1));
        }
        assert!(!mouse_activity(-1, 0x201, 0));
        assert!(!mouse_activity(0, 0x200, 0));
    }
}
