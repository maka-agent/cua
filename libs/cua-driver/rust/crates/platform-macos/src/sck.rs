// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Minimal ARC Objective-C FFI bindings for macOS ScreenCaptureKit.
//!
//! Replaces the Swift-bridged `screencapturekit` crate so `platform-macos`
//! compiles with zero Swift toolchain dependencies and weak-links
//! `ScreenCaptureKit` cleanly at `MACOSX_DEPLOYMENT_TARGET=11.0`.

use std::ffi::{c_char, c_void, CStr, CString};
use std::path::Path;
use std::ptr::{self, NonNull};
use std::slice;

use anyhow::{anyhow, Result};

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CGPoint {
    pub x: f64,
    pub y: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CGSize {
    pub width: f64,
    pub height: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CGRect {
    pub origin: CGPoint,
    pub size: CGSize,
}

impl CGRect {
    pub const fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            origin: CGPoint { x, y },
            size: CGSize { width, height },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CMTime {
    pub value: i64,
    pub timescale: i32,
}

impl CMTime {
    pub const fn new(value: i64, timescale: i32) -> Self {
        Self { value, timescale }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum SCFrameStatus {
    Complete = 0,
    Idle = 1,
    Blank = 2,
    Suspended = 3,
    Started = 4,
    Stopped = 5,
}

impl SCFrameStatus {
    pub const fn from_raw(raw: i32) -> Option<Self> {
        match raw {
            0 => Some(Self::Complete),
            1 => Some(Self::Idle),
            2 => Some(Self::Blank),
            3 => Some(Self::Suspended),
            4 => Some(Self::Started),
            5 => Some(Self::Stopped),
            _ => None,
        }
    }

    pub const fn has_content(self) -> bool {
        matches!(self, Self::Complete | Self::Started)
    }
}

type ErrorCallback = extern "C" fn(*mut c_void, *const c_char);
type SampleCallback = extern "C" fn(*mut c_void, *mut c_void);
type DropCallback = extern "C" fn(*mut c_void);
type RecordingFinishCallback = extern "C" fn(*mut c_void);
type RecordingFailCallback = extern "C" fn(*mut c_void, *const c_char);

extern "C" {
    fn cua_sc_free_string(str_ptr: *mut c_char);
    fn cua_sc_free_rects(rects: *mut CGRect);
    fn cua_sc_retain(obj: *mut c_void) -> *mut c_void;
    fn cua_sc_release(obj: *mut c_void);

    fn cua_sc_cgimage_release(image: *mut c_void);
    fn cua_sc_cgimage_width(image: *mut c_void) -> usize;
    fn cua_sc_cgimage_height(image: *mut c_void) -> usize;

    fn cua_sc_cvbuffer_retain(buffer: *mut c_void) -> *mut c_void;
    fn cua_sc_cvbuffer_release(buffer: *mut c_void);
    fn cua_sc_cvpixelbuffer_lock_readonly(
        buffer: *mut c_void,
        out_base: *mut *const u8,
        out_width: *mut usize,
        out_height: *mut usize,
        out_bytes_per_row: *mut usize,
    ) -> i32;
    fn cua_sc_cvpixelbuffer_unlock_readonly(buffer: *mut c_void);

    pub(crate) fn cua_sc_frame_info_status_key() -> core_foundation::string::CFStringRef;

    fn cua_sc_shareable_content_get(out_err: *mut *mut c_char) -> *mut c_void;
    fn cua_sc_shareable_content_display_count(content: *mut c_void) -> usize;
    fn cua_sc_shareable_content_display_at(content: *mut c_void, index: usize) -> *mut c_void;
    fn cua_sc_shareable_content_window_count(content: *mut c_void) -> usize;
    fn cua_sc_shareable_content_window_at(content: *mut c_void, index: usize) -> *mut c_void;
    fn cua_sc_shareable_content_application_count(content: *mut c_void) -> usize;
    fn cua_sc_shareable_content_application_at(content: *mut c_void, index: usize) -> *mut c_void;

    fn cua_sc_display_id(display: *mut c_void) -> u32;
    fn cua_sc_display_width(display: *mut c_void) -> u32;
    fn cua_sc_display_height(display: *mut c_void) -> u32;
    fn cua_sc_display_frame(display: *mut c_void) -> CGRect;

    fn cua_sc_window_id(window: *mut c_void) -> u32;
    fn cua_sc_window_layer(window: *mut c_void) -> i32;
    fn cua_sc_window_frame(window: *mut c_void) -> CGRect;
    fn cua_sc_window_owning_application(window: *mut c_void) -> *mut c_void;

    fn cua_sc_application_pid(app: *mut c_void) -> i32;

    fn cua_sc_filter_with_window(window: *mut c_void) -> *mut c_void;
    fn cua_sc_filter_with_display_including_windows(
        display: *mut c_void,
        windows: *const *mut c_void,
        window_count: usize,
    ) -> *mut c_void;
    fn cua_sc_filter_with_display_excluding_windows(
        display: *mut c_void,
        windows: *const *mut c_void,
        window_count: usize,
    ) -> *mut c_void;
    fn cua_sc_filter_with_display_excluding_applications(
        display: *mut c_void,
        apps: *const *mut c_void,
        app_count: usize,
        excepting_windows: *const *mut c_void,
        window_count: usize,
    ) -> *mut c_void;
    fn cua_sc_filter_get_include_menu_bar(filter: *mut c_void) -> bool;
    fn cua_sc_filter_set_include_menu_bar(filter: *mut c_void, include: bool);
    fn cua_sc_filter_point_pixel_scale(filter: *mut c_void) -> f32;
    fn cua_sc_filter_content_rect(filter: *mut c_void) -> CGRect;

    fn cua_sc_config_new() -> *mut c_void;
    #[cfg(test)]
    fn cua_sc_config_get_width(cfg: *mut c_void) -> u32;
    #[cfg(test)]
    fn cua_sc_config_get_height(cfg: *mut c_void) -> u32;
    #[cfg(test)]
    fn cua_sc_config_get_shows_cursor(cfg: *mut c_void) -> bool;
    fn cua_sc_config_set_width(cfg: *mut c_void, width: u32);
    fn cua_sc_config_set_height(cfg: *mut c_void, height: u32);
    fn cua_sc_config_set_shows_cursor(cfg: *mut c_void, shows: bool);
    fn cua_sc_config_set_queue_depth(cfg: *mut c_void, depth: u32);
    fn cua_sc_config_set_minimum_frame_interval(cfg: *mut c_void, value: i64, timescale: i32);
    fn cua_sc_config_set_source_rect(cfg: *mut c_void, rect: CGRect);
    fn cua_sc_config_set_captures_audio(cfg: *mut c_void, captures: bool);
    fn cua_sc_config_set_captures_microphone(cfg: *mut c_void, captures: bool);
    fn cua_sc_config_set_ignores_shadows_single_window(cfg: *mut c_void, ignores: bool);
    fn cua_sc_config_set_ignores_shadows_display(cfg: *mut c_void, ignores: bool);
    fn cua_sc_config_set_includes_child_windows(cfg: *mut c_void, includes: bool);

    fn cua_sc_screenshot_capture_image(
        filter: *mut c_void,
        cfg: *mut c_void,
        out_err: *mut *mut c_char,
    ) -> *mut c_void;

    fn cua_sc_sample_is_data_ready(sample: *mut c_void) -> bool;
    fn cua_sc_sample_copy_image_buffer(sample: *mut c_void) -> *mut c_void;
    fn cua_sc_sample_get_scale_factor(sample: *mut c_void, out_scale: *mut f64) -> bool;
    fn cua_sc_sample_copy_dirty_rects(
        sample: *mut c_void,
        out_rects: *mut *mut CGRect,
        out_count: *mut usize,
    ) -> bool;

    fn cua_sc_stream_new(
        filter: *mut c_void,
        cfg: *mut c_void,
        error_fn: Option<ErrorCallback>,
        error_ctx: *mut c_void,
        error_drop: Option<DropCallback>,
    ) -> *mut c_void;
    fn cua_sc_stream_release(handle: *mut c_void);
    fn cua_sc_stream_add_screen_output(
        handle: *mut c_void,
        sample_fn: SampleCallback,
        sample_ctx: *mut c_void,
        sample_drop: DropCallback,
        out_err: *mut *mut c_char,
    ) -> bool;
    fn cua_sc_stream_start(handle: *mut c_void, out_err: *mut *mut c_char) -> bool;
    fn cua_sc_stream_stop(handle: *mut c_void, out_err: *mut *mut c_char) -> bool;
    fn cua_sc_stream_update_filter(
        handle: *mut c_void,
        filter: *mut c_void,
        out_err: *mut *mut c_char,
    ) -> bool;
    fn cua_sc_stream_update_config(
        handle: *mut c_void,
        cfg: *mut c_void,
        out_err: *mut *mut c_char,
    ) -> bool;

    fn cua_sc_recording_new(
        output_path_utf8: *const c_char,
        finish_fn: RecordingFinishCallback,
        fail_fn: RecordingFailCallback,
        ctx: *mut c_void,
        drop_fn: DropCallback,
    ) -> *mut c_void;
    fn cua_sc_recording_release(handle: *mut c_void);
    fn cua_sc_stream_add_recording_output(
        stream_handle: *mut c_void,
        recording_handle: *mut c_void,
        out_err: *mut *mut c_char,
    ) -> bool;
}

unsafe fn take_error_string(ptr: *mut c_char, fallback: &str) -> String {
    if ptr.is_null() {
        return fallback.to_owned();
    }
    let msg = CStr::from_ptr(ptr).to_string_lossy().into_owned();
    cua_sc_free_string(ptr);
    msg
}

struct OwnedObj(NonNull<c_void>);

// SAFETY: ScreenCaptureKit objects retained across threads are immutable value
// snapshots (SCShareableContent/SCDisplay/SCWindow/SCRunningApplication) or
// thread-safe configuration/filter objects; mutable setters take &mut self.
unsafe impl Send for OwnedObj {}
unsafe impl Sync for OwnedObj {}

impl OwnedObj {
    fn from_retained(ptr: *mut c_void) -> Option<Self> {
        NonNull::new(ptr).map(Self)
    }

    fn as_ptr(&self) -> *mut c_void {
        self.0.as_ptr()
    }
}

impl Clone for OwnedObj {
    fn clone(&self) -> Self {
        let retained = unsafe { cua_sc_retain(self.0.as_ptr()) };
        Self(NonNull::new(retained).expect("CFRetain returned null"))
    }
}

impl Drop for OwnedObj {
    fn drop(&mut self) {
        unsafe { cua_sc_release(self.0.as_ptr()) };
    }
}

pub struct SCShareableContent(OwnedObj);

impl SCShareableContent {
    pub fn get() -> Result<Self> {
        let mut err: *mut c_char = ptr::null_mut();
        let ptr = unsafe { cua_sc_shareable_content_get(&mut err) };
        match OwnedObj::from_retained(ptr) {
            Some(obj) => Ok(Self(obj)),
            None => Err(anyhow!("{}", unsafe {
                take_error_string(err, "SCShareableContent::get failed")
            })),
        }
    }

    pub fn displays(&self) -> Vec<SCDisplay> {
        let count = unsafe { cua_sc_shareable_content_display_count(self.0.as_ptr()) };
        (0..count)
            .filter_map(|i| {
                let ptr = unsafe { cua_sc_shareable_content_display_at(self.0.as_ptr(), i) };
                OwnedObj::from_retained(ptr).map(SCDisplay)
            })
            .collect()
    }

    pub fn windows(&self) -> Vec<SCWindow> {
        let count = unsafe { cua_sc_shareable_content_window_count(self.0.as_ptr()) };
        (0..count)
            .filter_map(|i| {
                let ptr = unsafe { cua_sc_shareable_content_window_at(self.0.as_ptr(), i) };
                OwnedObj::from_retained(ptr).map(SCWindow)
            })
            .collect()
    }

    pub fn applications(&self) -> Vec<SCRunningApplication> {
        let count = unsafe { cua_sc_shareable_content_application_count(self.0.as_ptr()) };
        (0..count)
            .filter_map(|i| {
                let ptr = unsafe { cua_sc_shareable_content_application_at(self.0.as_ptr(), i) };
                OwnedObj::from_retained(ptr).map(SCRunningApplication)
            })
            .collect()
    }
}

#[derive(Clone)]
pub struct SCDisplay(OwnedObj);

impl SCDisplay {
    pub fn display_id(&self) -> u32 {
        unsafe { cua_sc_display_id(self.0.as_ptr()) }
    }

    pub fn width(&self) -> u32 {
        unsafe { cua_sc_display_width(self.0.as_ptr()) }
    }

    pub fn height(&self) -> u32 {
        unsafe { cua_sc_display_height(self.0.as_ptr()) }
    }

    pub fn frame(&self) -> CGRect {
        unsafe { cua_sc_display_frame(self.0.as_ptr()) }
    }
}

#[derive(Clone)]
pub struct SCWindow(OwnedObj);

impl SCWindow {
    pub fn window_id(&self) -> u32 {
        unsafe { cua_sc_window_id(self.0.as_ptr()) }
    }

    pub fn window_layer(&self) -> i32 {
        unsafe { cua_sc_window_layer(self.0.as_ptr()) }
    }

    pub fn frame(&self) -> CGRect {
        unsafe { cua_sc_window_frame(self.0.as_ptr()) }
    }

    pub fn owning_application(&self) -> Option<SCRunningApplication> {
        let ptr = unsafe { cua_sc_window_owning_application(self.0.as_ptr()) };
        OwnedObj::from_retained(ptr).map(SCRunningApplication)
    }
}

#[derive(Clone)]
pub struct SCRunningApplication(OwnedObj);

impl SCRunningApplication {
    pub fn process_id(&self) -> i32 {
        unsafe { cua_sc_application_pid(self.0.as_ptr()) }
    }
}

#[derive(Clone)]
pub struct SCContentFilter(OwnedObj);

impl SCContentFilter {
    pub fn with_window(window: &SCWindow) -> Result<Self> {
        let ptr = unsafe { cua_sc_filter_with_window(window.0.as_ptr()) };
        OwnedObj::from_retained(ptr)
            .map(Self)
            .ok_or_else(|| anyhow!("SCContentFilter::with_window requires macOS 12.3+"))
    }

    pub fn with_display_including_windows(
        display: &SCDisplay,
        windows: &[&SCWindow],
    ) -> Result<Self> {
        let raw: Vec<*mut c_void> = windows.iter().map(|w| w.0.as_ptr()).collect();
        let ptr = unsafe {
            cua_sc_filter_with_display_including_windows(
                display.0.as_ptr(),
                if raw.is_empty() {
                    ptr::null()
                } else {
                    raw.as_ptr()
                },
                raw.len(),
            )
        };
        OwnedObj::from_retained(ptr)
            .map(Self)
            .ok_or_else(|| anyhow!("SCContentFilter::with_display_including_windows failed"))
    }

    pub fn with_display_excluding_windows(
        display: &SCDisplay,
        windows: &[&SCWindow],
    ) -> Result<Self> {
        let raw: Vec<*mut c_void> = windows.iter().map(|w| w.0.as_ptr()).collect();
        let ptr = unsafe {
            cua_sc_filter_with_display_excluding_windows(
                display.0.as_ptr(),
                if raw.is_empty() {
                    ptr::null()
                } else {
                    raw.as_ptr()
                },
                raw.len(),
            )
        };
        OwnedObj::from_retained(ptr)
            .map(Self)
            .ok_or_else(|| anyhow!("SCContentFilter::with_display_excluding_windows failed"))
    }

    pub fn with_display_excluding_applications(
        display: &SCDisplay,
        apps: &[&SCRunningApplication],
        excepting_windows: &[&SCWindow],
    ) -> Result<Self> {
        let raw_apps: Vec<*mut c_void> = apps.iter().map(|a| a.0.as_ptr()).collect();
        let raw_wins: Vec<*mut c_void> = excepting_windows.iter().map(|w| w.0.as_ptr()).collect();
        let ptr = unsafe {
            cua_sc_filter_with_display_excluding_applications(
                display.0.as_ptr(),
                if raw_apps.is_empty() {
                    ptr::null()
                } else {
                    raw_apps.as_ptr()
                },
                raw_apps.len(),
                if raw_wins.is_empty() {
                    ptr::null()
                } else {
                    raw_wins.as_ptr()
                },
                raw_wins.len(),
            )
        };
        OwnedObj::from_retained(ptr)
            .map(Self)
            .ok_or_else(|| anyhow!("SCContentFilter::with_display_excluding_applications failed"))
    }

    pub fn include_menu_bar(&self) -> bool {
        unsafe { cua_sc_filter_get_include_menu_bar(self.0.as_ptr()) }
    }

    pub fn set_include_menu_bar(&mut self, include: bool) {
        unsafe { cua_sc_filter_set_include_menu_bar(self.0.as_ptr(), include) };
    }

    pub fn point_pixel_scale(&self) -> f32 {
        unsafe { cua_sc_filter_point_pixel_scale(self.0.as_ptr()) }
    }

    pub fn content_rect(&self) -> CGRect {
        unsafe { cua_sc_filter_content_rect(self.0.as_ptr()) }
    }
}

#[derive(Clone)]
pub struct SCStreamConfiguration(OwnedObj);

impl SCStreamConfiguration {
    pub fn try_new() -> Result<Self> {
        let ptr = unsafe { cua_sc_config_new() };
        OwnedObj::from_retained(ptr)
            .map(Self)
            .ok_or_else(|| anyhow!("SCStreamConfiguration requires macOS 12.3+"))
    }

    #[cfg(test)]
    pub fn width(&self) -> u32 {
        unsafe { cua_sc_config_get_width(self.0.as_ptr()) }
    }

    #[cfg(test)]
    pub fn height(&self) -> u32 {
        unsafe { cua_sc_config_get_height(self.0.as_ptr()) }
    }

    #[cfg(test)]
    pub fn shows_cursor(&self) -> bool {
        unsafe { cua_sc_config_get_shows_cursor(self.0.as_ptr()) }
    }

    pub fn with_width(self, width: u32) -> Self {
        unsafe { cua_sc_config_set_width(self.0.as_ptr(), width) };
        self
    }

    pub fn with_height(self, height: u32) -> Self {
        unsafe { cua_sc_config_set_height(self.0.as_ptr(), height) };
        self
    }

    pub fn with_shows_cursor(self, shows: bool) -> Self {
        unsafe { cua_sc_config_set_shows_cursor(self.0.as_ptr(), shows) };
        self
    }

    pub fn with_queue_depth(self, depth: u32) -> Self {
        unsafe { cua_sc_config_set_queue_depth(self.0.as_ptr(), depth) };
        self
    }

    pub fn with_minimum_frame_interval(self, interval: &CMTime) -> Self {
        unsafe {
            cua_sc_config_set_minimum_frame_interval(
                self.0.as_ptr(),
                interval.value,
                interval.timescale,
            )
        };
        self
    }

    pub fn with_fps(self, fps: u32) -> Self {
        let clamped = i32::try_from(fps.max(1)).unwrap_or(i32::MAX);
        self.with_minimum_frame_interval(&CMTime::new(1, clamped))
    }

    pub fn with_source_rect(self, rect: CGRect) -> Self {
        unsafe { cua_sc_config_set_source_rect(self.0.as_ptr(), rect) };
        self
    }

    pub fn with_captures_audio(self, captures: bool) -> Self {
        unsafe { cua_sc_config_set_captures_audio(self.0.as_ptr(), captures) };
        self
    }

    pub fn with_captures_microphone(self, captures: bool) -> Self {
        unsafe { cua_sc_config_set_captures_microphone(self.0.as_ptr(), captures) };
        self
    }

    pub fn with_ignores_shadows_single_window(self, ignores: bool) -> Self {
        unsafe { cua_sc_config_set_ignores_shadows_single_window(self.0.as_ptr(), ignores) };
        self
    }

    pub fn with_ignores_shadows_display(self, ignores: bool) -> Self {
        unsafe { cua_sc_config_set_ignores_shadows_display(self.0.as_ptr(), ignores) };
        self
    }

    pub fn with_includes_child_windows(self, includes: bool) -> Self {
        unsafe { cua_sc_config_set_includes_child_windows(self.0.as_ptr(), includes) };
        self
    }
}

pub struct OwnedCGImage(NonNull<c_void>);

// SAFETY: CGImage is immutable and thread-safe to read and release from any thread.
unsafe impl Send for OwnedCGImage {}
unsafe impl Sync for OwnedCGImage {}

impl OwnedCGImage {
    pub fn width(&self) -> usize {
        unsafe { cua_sc_cgimage_width(self.0.as_ptr()) }
    }

    pub fn height(&self) -> usize {
        unsafe { cua_sc_cgimage_height(self.0.as_ptr()) }
    }

    pub fn as_ptr(&self) -> *const c_void {
        self.0.as_ptr() as *const c_void
    }
}

impl Drop for OwnedCGImage {
    fn drop(&mut self) {
        unsafe { cua_sc_cgimage_release(self.0.as_ptr()) };
    }
}

pub fn capture_image(
    filter: &SCContentFilter,
    config: &SCStreamConfiguration,
) -> Result<OwnedCGImage> {
    let mut err: *mut c_char = ptr::null_mut();
    let ptr =
        unsafe { cua_sc_screenshot_capture_image(filter.0.as_ptr(), config.0.as_ptr(), &mut err) };
    match NonNull::new(ptr) {
        Some(nn) => Ok(OwnedCGImage(nn)),
        None => Err(anyhow!("{}", unsafe {
            take_error_string(err, "SCScreenshotManager::capture_image failed")
        })),
    }
}

pub struct SampleBufferRef(*mut c_void);

impl SampleBufferRef {
    pub(crate) fn as_ptr(&self) -> *mut c_void {
        self.0
    }

    pub fn is_data_ready(&self) -> bool {
        unsafe { cua_sc_sample_is_data_ready(self.0) }
    }

    pub fn image_buffer(&self) -> Option<PixelBuffer> {
        let ptr = unsafe { cua_sc_sample_copy_image_buffer(self.0) };
        NonNull::new(ptr).map(PixelBuffer)
    }

    pub fn scale_factor(&self) -> Option<f64> {
        let mut scale = 0.0f64;
        if unsafe { cua_sc_sample_get_scale_factor(self.0, &mut scale) } {
            Some(scale)
        } else {
            None
        }
    }

    pub fn dirty_rects(&self) -> Option<Vec<CGRect>> {
        let mut rects: *mut CGRect = ptr::null_mut();
        let mut count: usize = 0;
        let ok = unsafe { cua_sc_sample_copy_dirty_rects(self.0, &mut rects, &mut count) };
        if !ok || rects.is_null() || count == 0 {
            return None;
        }
        // SAFETY: cua_sc_sample_copy_dirty_rects allocated `count` contiguous CGRects.
        let result = unsafe { slice::from_raw_parts(rects, count).to_vec() };
        unsafe { cua_sc_free_rects(rects) };
        Some(result)
    }
}

pub struct PixelBuffer(NonNull<c_void>);

// SAFETY: CVPixelBuffer is reference-counted and read-only locked via CoreVideo.
unsafe impl Send for PixelBuffer {}
unsafe impl Sync for PixelBuffer {}

impl Clone for PixelBuffer {
    fn clone(&self) -> Self {
        let retained = unsafe { cua_sc_cvbuffer_retain(self.0.as_ptr()) };
        Self(NonNull::new(retained).expect("CVBufferRetain returned null"))
    }
}

impl Drop for PixelBuffer {
    fn drop(&mut self) {
        unsafe { cua_sc_cvbuffer_release(self.0.as_ptr()) };
    }
}

pub struct LockedPixelBuffer<'a> {
    buffer: &'a PixelBuffer,
    base: *const u8,
    width: usize,
    height: usize,
    bytes_per_row: usize,
    byte_len: usize,
}

impl PixelBuffer {
    pub fn lock_read_only(&self) -> Result<LockedPixelBuffer<'_>> {
        let mut base: *const u8 = ptr::null();
        let mut width: usize = 0;
        let mut height: usize = 0;
        let mut bytes_per_row: usize = 0;
        let status = unsafe {
            cua_sc_cvpixelbuffer_lock_readonly(
                self.0.as_ptr(),
                &mut base,
                &mut width,
                &mut height,
                &mut bytes_per_row,
            )
        };
        if status != 0 {
            return Err(anyhow!("CVPixelBufferLockBaseAddress failed: {status}"));
        }
        let Some(byte_len) = bytes_per_row.checked_mul(height) else {
            unsafe { cua_sc_cvpixelbuffer_unlock_readonly(self.0.as_ptr()) };
            return Err(anyhow!("CVPixelBuffer dimensions overflow"));
        };
        if base.is_null() || width.checked_mul(4).is_none_or(|row| row > bytes_per_row) {
            unsafe { cua_sc_cvpixelbuffer_unlock_readonly(self.0.as_ptr()) };
            return Err(anyhow!("CVPixelBuffer stride smaller than BGRA row"));
        }
        Ok(LockedPixelBuffer {
            buffer: self,
            base,
            width,
            height,
            bytes_per_row,
            byte_len,
        })
    }
}

impl LockedPixelBuffer<'_> {
    pub fn width(&self) -> usize {
        self.width
    }

    pub fn height(&self) -> usize {
        self.height
    }

    pub fn bytes_per_row(&self) -> usize {
        self.bytes_per_row
    }

    pub fn as_slice(&self) -> &[u8] {
        if self.byte_len == 0 {
            return &[];
        }
        // SAFETY: locked read-only for the lifetime of `self`, non-null, and
        // `byte_len == bytes_per_row * height`.
        unsafe { slice::from_raw_parts(self.base, self.byte_len) }
    }
}

impl Drop for LockedPixelBuffer<'_> {
    fn drop(&mut self) {
        unsafe { cua_sc_cvpixelbuffer_unlock_readonly(self.buffer.0.as_ptr()) };
    }
}

type BoxedErrorFn = Box<dyn Fn(String) + Send + Sync + 'static>;
type BoxedSampleFn = Box<dyn Fn(&SampleBufferRef) + Send + Sync + 'static>;

extern "C" fn trampoline_error(ctx: *mut c_void, message: *const c_char) {
    if ctx.is_null() {
        return;
    }
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let cb = unsafe { &*(ctx as *const BoxedErrorFn) };
        let msg = if message.is_null() {
            "SCStream error".to_owned()
        } else {
            unsafe { CStr::from_ptr(message) }
                .to_string_lossy()
                .into_owned()
        };
        cb(msg);
    }));
}

extern "C" fn drop_error_box(ctx: *mut c_void) {
    if !ctx.is_null() {
        unsafe { drop(Box::from_raw(ctx as *mut BoxedErrorFn)) };
    }
}

extern "C" fn trampoline_sample(ctx: *mut c_void, sample: *mut c_void) {
    if ctx.is_null() || sample.is_null() {
        return;
    }
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let cb = unsafe { &*(ctx as *const BoxedSampleFn) };
        let sample_ref = SampleBufferRef(sample);
        cb(&sample_ref);
    }));
}

extern "C" fn drop_sample_box(ctx: *mut c_void) {
    if !ctx.is_null() {
        unsafe { drop(Box::from_raw(ctx as *mut BoxedSampleFn)) };
    }
}

pub struct SCStream(NonNull<c_void>);

// SAFETY: SCStream calls and delegate teardown are synchronized in sck_bridge.m.
unsafe impl Send for SCStream {}
unsafe impl Sync for SCStream {}

impl SCStream {
    pub fn new(filter: &SCContentFilter, config: &SCStreamConfiguration) -> Result<Self> {
        let ptr = unsafe {
            cua_sc_stream_new(
                filter.0.as_ptr(),
                config.0.as_ptr(),
                None,
                ptr::null_mut(),
                None,
            )
        };
        NonNull::new(ptr)
            .map(Self)
            .ok_or_else(|| anyhow!("SCStream::new failed (requires macOS 12.3+)"))
    }

    pub fn new_with_error_handler<F>(
        filter: &SCContentFilter,
        config: &SCStreamConfiguration,
        on_error: F,
    ) -> Result<Self>
    where
        F: Fn(String) + Send + Sync + 'static,
    {
        let boxed: Box<BoxedErrorFn> = Box::new(Box::new(on_error));
        let ctx = Box::into_raw(boxed) as *mut c_void;
        let ptr = unsafe {
            cua_sc_stream_new(
                filter.0.as_ptr(),
                config.0.as_ptr(),
                Some(trampoline_error),
                ctx,
                Some(drop_error_box),
            )
        };
        NonNull::new(ptr)
            .map(Self)
            .ok_or_else(|| anyhow!("SCStream::new_with_error_handler failed"))
    }

    pub fn add_screen_output_handler<F>(&self, on_sample: F) -> Result<()>
    where
        F: Fn(&SampleBufferRef) + Send + Sync + 'static,
    {
        let boxed: Box<BoxedSampleFn> = Box::new(Box::new(on_sample));
        let ctx = Box::into_raw(boxed) as *mut c_void;
        let mut err: *mut c_char = ptr::null_mut();
        let ok = unsafe {
            cua_sc_stream_add_screen_output(
                self.0.as_ptr(),
                trampoline_sample,
                ctx,
                drop_sample_box,
                &mut err,
            )
        };
        if ok {
            Ok(())
        } else {
            Err(anyhow!("{}", unsafe {
                take_error_string(err, "SCStream addStreamOutput failed")
            }))
        }
    }

    pub fn add_recording_output(&self, recording: &SCRecordingOutput) -> Result<()> {
        let mut err: *mut c_char = ptr::null_mut();
        let ok = unsafe {
            cua_sc_stream_add_recording_output(self.0.as_ptr(), recording.0.as_ptr(), &mut err)
        };
        if ok {
            Ok(())
        } else {
            Err(anyhow!("{}", unsafe {
                take_error_string(err, "SCStream addRecordingOutput failed")
            }))
        }
    }

    pub fn start_capture(&self) -> Result<()> {
        let mut err: *mut c_char = ptr::null_mut();
        let ok = unsafe { cua_sc_stream_start(self.0.as_ptr(), &mut err) };
        if ok {
            Ok(())
        } else {
            Err(anyhow!("{}", unsafe {
                take_error_string(err, "SCStream startCapture failed")
            }))
        }
    }

    pub fn stop_capture(&self) -> Result<()> {
        let mut err: *mut c_char = ptr::null_mut();
        let ok = unsafe { cua_sc_stream_stop(self.0.as_ptr(), &mut err) };
        if ok {
            Ok(())
        } else {
            Err(anyhow!("{}", unsafe {
                take_error_string(err, "SCStream stopCapture failed")
            }))
        }
    }

    pub fn update_content_filter(&self, filter: &SCContentFilter) -> Result<()> {
        let mut err: *mut c_char = ptr::null_mut();
        let ok =
            unsafe { cua_sc_stream_update_filter(self.0.as_ptr(), filter.0.as_ptr(), &mut err) };
        if ok {
            Ok(())
        } else {
            Err(anyhow!("{}", unsafe {
                take_error_string(err, "SCStream updateContentFilter failed")
            }))
        }
    }

    pub fn update_configuration(&self, config: &SCStreamConfiguration) -> Result<()> {
        let mut err: *mut c_char = ptr::null_mut();
        let ok =
            unsafe { cua_sc_stream_update_config(self.0.as_ptr(), config.0.as_ptr(), &mut err) };
        if ok {
            Ok(())
        } else {
            Err(anyhow!("{}", unsafe {
                take_error_string(err, "SCStream updateConfiguration failed")
            }))
        }
    }
}

impl Drop for SCStream {
    fn drop(&mut self) {
        unsafe { cua_sc_stream_release(self.0.as_ptr()) };
    }
}

pub trait SCRecordingOutputDelegate: Send + Sync + 'static {
    fn recording_did_finish(&self);
    fn recording_did_fail(&self, error: String);
}

type BoxedRecordingDelegate = Box<dyn SCRecordingOutputDelegate>;

extern "C" fn trampoline_recording_finish(ctx: *mut c_void) {
    if ctx.is_null() {
        return;
    }
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let delegate = unsafe { &*(ctx as *const BoxedRecordingDelegate) };
        delegate.recording_did_finish();
    }));
}

extern "C" fn trampoline_recording_fail(ctx: *mut c_void, message: *const c_char) {
    if ctx.is_null() {
        return;
    }
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let delegate = unsafe { &*(ctx as *const BoxedRecordingDelegate) };
        let msg = if message.is_null() {
            "SCRecordingOutput failed".to_owned()
        } else {
            unsafe { CStr::from_ptr(message) }
                .to_string_lossy()
                .into_owned()
        };
        delegate.recording_did_fail(msg);
    }));
}

extern "C" fn drop_recording_delegate(ctx: *mut c_void) {
    if !ctx.is_null() {
        unsafe { drop(Box::from_raw(ctx as *mut BoxedRecordingDelegate)) };
    }
}

pub struct SCRecordingOutput(NonNull<c_void>);

// SAFETY: Recording handle and delegate callbacks are synchronized in sck_bridge.m.
unsafe impl Send for SCRecordingOutput {}
unsafe impl Sync for SCRecordingOutput {}

impl SCRecordingOutput {
    pub fn new_mp4_h264<D: SCRecordingOutputDelegate>(
        output_path: &Path,
        delegate: D,
    ) -> Option<Self> {
        let path_str = output_path.to_str()?;
        let c_path = CString::new(path_str).ok()?;
        let boxed: Box<BoxedRecordingDelegate> = Box::new(Box::new(delegate));
        let ctx = Box::into_raw(boxed) as *mut c_void;
        let ptr = unsafe {
            cua_sc_recording_new(
                c_path.as_ptr(),
                trampoline_recording_finish,
                trampoline_recording_fail,
                ctx,
                drop_recording_delegate,
            )
        };
        NonNull::new(ptr).map(Self)
    }
}

impl Drop for SCRecordingOutput {
    fn drop(&mut self) {
        unsafe { cua_sc_recording_release(self.0.as_ptr()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_status_raw_mapping_matches_apple_enum() {
        assert_eq!(SCFrameStatus::from_raw(0), Some(SCFrameStatus::Complete));
        assert_eq!(SCFrameStatus::from_raw(1), Some(SCFrameStatus::Idle));
        assert_eq!(SCFrameStatus::from_raw(2), Some(SCFrameStatus::Blank));
        assert_eq!(SCFrameStatus::from_raw(3), Some(SCFrameStatus::Suspended));
        assert_eq!(SCFrameStatus::from_raw(4), Some(SCFrameStatus::Started));
        assert_eq!(SCFrameStatus::from_raw(5), Some(SCFrameStatus::Stopped));
        assert_eq!(SCFrameStatus::from_raw(-1), None);
        assert_eq!(SCFrameStatus::from_raw(6), None);

        assert!(SCFrameStatus::Complete.has_content());
        assert!(SCFrameStatus::Started.has_content());
        assert!(!SCFrameStatus::Idle.has_content());
        assert!(!SCFrameStatus::Blank.has_content());
        assert!(!SCFrameStatus::Suspended.has_content());
        assert!(!SCFrameStatus::Stopped.has_content());
    }

    #[test]
    fn stream_configuration_roundtrip_and_clone() {
        let cfg = SCStreamConfiguration::try_new()
            .expect("SCStreamConfiguration::try_new should succeed on macOS 12.3+")
            .with_width(1920)
            .with_height(1080)
            .with_shows_cursor(false)
            .with_queue_depth(3)
            .with_minimum_frame_interval(&CMTime::new(1, 30))
            .with_source_rect(CGRect::new(10.0, 20.0, 640.0, 480.0))
            .with_captures_audio(false)
            .with_captures_microphone(false)
            .with_ignores_shadows_single_window(true)
            .with_ignores_shadows_display(true)
            .with_includes_child_windows(false);

        assert_eq!(cfg.width(), 1920);
        assert_eq!(cfg.height(), 1080);
        assert!(!cfg.shows_cursor());

        let cloned = cfg.clone();
        assert_eq!(cloned.width(), 1920);
        assert_eq!(cloned.height(), 1080);
        assert!(!cloned.shows_cursor());
    }

    #[test]
    fn frame_info_status_key_is_non_null_on_macos_12_3_plus() {
        assert!(!unsafe { cua_sc_frame_info_status_key() }.is_null());
    }

    #[test]
    fn empty_or_missing_dirty_rects_returns_none() {
        let null_sample = SampleBufferRef(ptr::null_mut());
        assert_eq!(null_sample.dirty_rects(), None);
    }
}
