// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Live macOS desktop verification that real cursor overlay NSWindows (both
//! in-process via cursor::overlay and out-of-process via a dedicated helper
//! PID) are filtered out of WindowServer enumeration while normal layer-0
//! windows remain visible.

#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
fn main() {
    if std::env::args().any(|arg| arg == "--child-helper") {
        native::run_child_helper();
    } else {
        native::run_parent();
    }
}

#[cfg(target_os = "macos")]
mod native {
    use cursor_overlay::{CursorConfig, OverlayCommand};
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send};
    use objc2_foundation::{MainThreadMarker, NSPoint, NSRect, NSSize, NSString};
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    const CHILD_WINDOW_TITLE: &str = "cua-overlay-helper-live-test";
    const NORMAL_WINDOW_TITLE: &str = "cua-normal-window-live-test";

    fn init_background_app() {
        let _mtm = MainThreadMarker::new().expect("AppKit must run on the main thread");
        unsafe {
            let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
            // NSApplicationActivationPolicyProhibited = 2 (never steals focus or shows Dock icon)
            let _: bool = msg_send![app, setActivationPolicy: 2i64];
            let _: () = msg_send![app, finishLaunching];
        }
    }

    /// Create a real on-screen layer-0 NSWindow without activating the process.
    unsafe fn create_real_window(
        title: &str,
        borderless: bool,
        rect: NSRect,
    ) -> (*mut AnyObject, u32) {
        let style_mask: u64 = if borderless { 0 } else { 1 }; // Borderless or Titled
        let allocated: *mut AnyObject = msg_send![class!(NSWindow), alloc];
        let win: *mut AnyObject = msg_send![
            allocated,
            initWithContentRect: rect,
            styleMask: style_mask,
            backing: 2u64,
            defer: false
        ];
        assert!(!win.is_null(), "NSWindow creation failed");
        let ns_title = NSString::from_str(title);
        let _: () = msg_send![win, setTitle: &*ns_title];
        let _: () = msg_send![win, setLevel: 0i64];
        let _: () = msg_send![win, setReleasedWhenClosed: false];
        let _: () = msg_send![win, setHidesOnDeactivate: false];
        if borderless {
            let _: () = msg_send![win, setOpaque: false];
            let clear: *mut AnyObject = msg_send![class!(NSColor), clearColor];
            let _: () = msg_send![win, setBackgroundColor: clear];
            let _: () = msg_send![win, setIgnoresMouseEvents: true];
        }
        let _: () = msg_send![win, orderFrontRegardless];
        let num: isize = msg_send![win, windowNumber];
        let wid = u32::try_from(num).expect("valid CGWindowID");
        (win, wid)
    }

    /// Child process simulating an external cursor/overlay helper that owns a
    /// real borderless layer-0 overlay window ordered to front.
    pub fn run_child_helper() {
        init_background_app();
        let (_win, wid) = unsafe {
            create_real_window(
                CHILD_WINDOW_TITLE,
                true,
                NSRect::new(NSPoint::new(40.0, 40.0), NSSize::new(320.0, 240.0)),
            )
        };
        let mut stdout = std::io::stdout().lock();
        writeln!(stdout, "{wid}").expect("write child wid");
        stdout.flush().expect("flush child wid");

        // Keep running on the main run loop until the parent kills us.
        unsafe {
            let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
            let _: () = msg_send![app, run];
        }
    }

    struct ChildGuard(Child);

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn wait_for_window(wid: u32, expected_present: bool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            let present = platform_macos::windows::visible_windows()
                .iter()
                .any(|w| w.window_id == wid);
            if present == expected_present {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    pub fn run_parent() {
        if !platform_macos::session::has_graphic_access() {
            println!("overlay_window_filter: skipped (no interactive graphic session)");
            return;
        }

        init_background_app();

        // Create a real ordinary layer-0 window owned by this process so we can
        // confirm normal windows are preserved while overlays are filtered.
        let (_normal_win, normal_wid) = unsafe {
            create_real_window(
                NORMAL_WINDOW_TITLE,
                false,
                NSRect::new(NSPoint::new(120.0, 120.0), NSSize::new(280.0, 180.0)),
            )
        };

        // Spawn two overlapping external helper children (A and B) before
        // starting our own overlay loop.
        let exe = std::env::current_exe().expect("current_exe");
        let spawn_helper = || -> (ChildGuard, i32, u32) {
            let mut child = Command::new(&exe)
                .arg("--child-helper")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .expect("spawn child helper");
            let pid = i32::try_from(child.id()).expect("child pid fits i32");
            let stdout = child.stdout.take().expect("child stdout");
            let mut line = String::new();
            BufReader::new(stdout)
                .read_line(&mut line)
                .expect("read child window id");
            let wid: u32 = line.trim().parse().expect("parse child window id");
            (ChildGuard(child), pid, wid)
        };
        let (_child_a_guard, child_a_pid, child_a_wid) = spawn_helper();
        let (_child_b_guard, child_b_pid, child_b_wid) = spawn_helper();

        // Configure the real in-process cursor overlay.
        platform_macos::cursor::overlay::init(CursorConfig::default());

        // Drive assertions from a background thread while the main thread runs
        // AppKit and the real cursor overlay.
        let handle = std::thread::spawn(move || -> Result<(), String> {
            let own_pid = std::process::id() as i32;

            // 1. Wait for our normal window and both unregistered external helper windows
            //    to be visible in WindowServer.
            if !wait_for_window(normal_wid, true, Duration::from_secs(3)) {
                return Err(format!(
                    "normal window {normal_wid} never appeared in visible_windows"
                ));
            }
            if !wait_for_window(child_a_wid, true, Duration::from_secs(3)) {
                return Err(format!(
                    "external helper A window {child_a_wid} never appeared before PID registration"
                ));
            }
            if !wait_for_window(child_b_wid, true, Duration::from_secs(3)) {
                return Err(format!(
                    "external helper B window {child_b_wid} never appeared before PID registration"
                ));
            }

            // 2. Register helper A, then helper B: both windows must vanish from
            //    visible_windows and describe_window while normal_wid stays intact.
            platform_macos::cursor::overlay::register_external_overlay_pid(child_a_pid);
            platform_macos::cursor::overlay::register_external_overlay_pid(child_b_pid);
            let visible_filtered = platform_macos::windows::visible_windows();
            if visible_filtered.iter().any(|w| w.window_id == child_a_wid) {
                return Err(format!(
                    "external helper A window {child_a_wid} leaked after registering A and B"
                ));
            }
            if visible_filtered.iter().any(|w| w.window_id == child_b_wid) {
                return Err(format!(
                    "external helper B window {child_b_wid} leaked after registering A and B"
                ));
            }
            if platform_macos::windows::describe_window(child_a_wid).is_some()
                || platform_macos::windows::describe_window(child_b_wid).is_some()
            {
                return Err(
                    "external helper window leaked into describe_window after registering A and B"
                        .into(),
                );
            }
            if !visible_filtered.iter().any(|w| w.window_id == normal_wid) {
                return Err(format!(
                    "normal window {normal_wid} was unexpectedly dropped after external PID registration"
                ));
            }

            // 3. Unregister helper B: B reappears while helper A remains filtered.
            platform_macos::cursor::overlay::unregister_external_overlay_pid(child_b_pid);
            if !wait_for_window(child_b_wid, true, Duration::from_secs(2)) {
                return Err(format!(
                    "external helper B window {child_b_wid} did not reappear after unregistering B"
                ));
            }
            if platform_macos::windows::visible_windows()
                .iter()
                .any(|w| w.window_id == child_a_wid)
            {
                return Err(format!(
                    "external helper A window {child_a_wid} leaked after unregistering B"
                ));
            }

            // 4. Unregister helper A: A reappears too.
            platform_macos::cursor::overlay::unregister_external_overlay_pid(child_a_pid);
            if !wait_for_window(child_a_wid, true, Duration::from_secs(2)) {
                return Err(format!(
                    "external helper A window {child_a_wid} did not reappear after unregistering A"
                ));
            }
            // Re-register A and B for the remainder of the test.
            platform_macos::cursor::overlay::register_external_overlay_pid(child_a_pid);
            platform_macos::cursor::overlay::register_external_overlay_pid(child_b_pid);

            // 4. Show and order the real in-process fullscreen layer-0 cursor overlay to front
            //    (screen-target path without a pinned target window).
            let deadline = Instant::now() + Duration::from_secs(5);
            while !platform_macos::cursor::overlay::render_loop_running() {
                if Instant::now() >= deadline {
                    return Err("in-process cursor overlay render loop never started".into());
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let session = "live-overlay-filter-test".to_owned();
            platform_macos::cursor::overlay::send_command(
                session.clone(),
                OverlayCommand::SetEnabled(true),
            );
            platform_macos::cursor::overlay::send_command(
                session.clone(),
                OverlayCommand::SnapTo {
                    x: 240.0,
                    y: 240.0,
                    heading_radians: None,
                },
            );

            // Wait for the overlay surface to present and order front.
            let present_deadline = Instant::now() + Duration::from_secs(3);
            while !platform_macos::cursor::overlay::is_visible_for_session(&session) {
                if Instant::now() >= present_deadline {
                    return Err("in-process cursor overlay never became visible".into());
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            std::thread::sleep(Duration::from_millis(120));

            let visible_after_overlay = platform_macos::windows::visible_windows();
            let all_after_overlay = platform_macos::windows::all_windows();
            if !visible_after_overlay
                .iter()
                .any(|w| w.window_id == normal_wid)
            {
                return Err(format!(
                    "normal window {normal_wid} disappeared after showing in-process overlay"
                ));
            }
            // No other layer-0 window owned by own_pid (i.e. any fullscreen cursor overlay
            // surface created by cursor::overlay) may appear in visible_windows or all_windows.
            if let Some(leaked) = visible_after_overlay
                .iter()
                .find(|w| w.pid == own_pid && w.window_id != normal_wid)
            {
                return Err(format!(
                    "in-process cursor overlay window {} leaked into visible_windows: {:?}",
                    leaked.window_id, leaked
                ));
            }
            if let Some(leaked) = all_after_overlay
                .iter()
                .find(|w| w.pid == own_pid && w.window_id != normal_wid)
            {
                return Err(format!(
                    "in-process cursor overlay window {} leaked into all_windows: {:?}",
                    leaked.window_id, leaked
                ));
            }

            platform_macos::cursor::overlay::remove_cursor(session);
            platform_macos::cursor::overlay::unregister_external_overlay_pid(child_a_pid);
            platform_macos::cursor::overlay::unregister_external_overlay_pid(child_b_pid);
            Ok(())
        });

        // Stop NSApp.run() from a watcher thread once the assertions finish.
        std::thread::spawn(move || {
            let outcome = handle.join();
            // Ensure both child processes are torn down before exiting.
            drop(_child_a_guard);
            drop(_child_b_guard);
            match outcome {
                Ok(Ok(())) => {
                    println!("overlay_window_filter: ok (live macOS in-process + external helper verified)");
                    std::process::exit(0);
                }
                Ok(Err(msg)) => {
                    eprintln!("overlay_window_filter: FAILED: {msg}");
                    std::process::exit(1);
                }
                Err(_) => {
                    eprintln!("overlay_window_filter: FAILED: worker thread panicked");
                    std::process::exit(1);
                }
            }
        });

        platform_macos::cursor::overlay::run_on_main_thread();
    }
}
