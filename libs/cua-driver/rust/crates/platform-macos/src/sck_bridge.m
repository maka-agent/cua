// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

#import <AVFoundation/AVFoundation.h>
#import <CoreFoundation/CoreFoundation.h>
#import <CoreGraphics/CoreGraphics.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <Foundation/Foundation.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>

#include <dispatch/dispatch.h>
#include <os/lock.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

// Default timeout for synchronous waits on ScreenCaptureKit async completion
// handlers so a stalled WindowServer IPC never deadlocks a Rust worker thread.
static const int64_t kDefaultWaitTimeoutMs = 30000;

static char *cua_sc_dup_nsstring(NSString *str) {
    if (!str) {
        return NULL;
    }
    const char *utf8 = [str UTF8String];
    if (!utf8) {
        return NULL;
    }
    return strdup(utf8);
}

static void cua_sc_set_error(char **out_err, NSString *message) {
    if (!out_err) {
        return;
    }
    *out_err = cua_sc_dup_nsstring(message ?: @"unknown ScreenCaptureKit error");
}

static void cua_sc_set_nserror(char **out_err, NSError *error, NSString *fallback) {
    if (!out_err) {
        return;
    }
    if (error) {
        NSString *desc = [NSString stringWithFormat:@"%@ (domain=%@, code=%ld)",
                                                    error.localizedDescription ?: fallback,
                                                    error.domain ?: @"unknown",
                                                    (long)error.code];
        *out_err = cua_sc_dup_nsstring(desc);
    } else {
        *out_err = cua_sc_dup_nsstring(fallback);
    }
}

void cua_sc_free_string(char *str) {
    free(str);
}

void cua_sc_free_rects(CGRect *rects) {
    free(rects);
}

void *cua_sc_retain(void *obj) {
    if (!obj) {
        return NULL;
    }
    return (void *)CFRetain((CFTypeRef)obj);
}

void cua_sc_release(void *obj) {
    if (obj) {
        CFRelease((CFTypeRef)obj);
    }
}

void cua_sc_cgimage_release(CGImageRef image) {
    if (image) {
        CGImageRelease(image);
    }
}

size_t cua_sc_cgimage_width(CGImageRef image) {
    return image ? CGImageGetWidth(image) : 0;
}

size_t cua_sc_cgimage_height(CGImageRef image) {
    return image ? CGImageGetHeight(image) : 0;
}

CVImageBufferRef cua_sc_cvbuffer_retain(CVImageBufferRef buffer) {
    if (!buffer) {
        return NULL;
    }
    return CVBufferRetain(buffer);
}

void cua_sc_cvbuffer_release(CVImageBufferRef buffer) {
    if (buffer) {
        CVBufferRelease(buffer);
    }
}

int32_t cua_sc_cvpixelbuffer_lock_readonly(
    CVPixelBufferRef buffer,
    const uint8_t **out_base,
    size_t *out_width,
    size_t *out_height,
    size_t *out_bytes_per_row
) {
    if (!buffer || !out_base || !out_width || !out_height || !out_bytes_per_row) {
        return kCVReturnInvalidArgument;
    }
    CVReturn status = CVPixelBufferLockBaseAddress(buffer, kCVPixelBufferLock_ReadOnly);
    if (status != kCVReturnSuccess) {
        return status;
    }
    const uint8_t *base = (const uint8_t *)CVPixelBufferGetBaseAddress(buffer);
    if (!base) {
        CVPixelBufferUnlockBaseAddress(buffer, kCVPixelBufferLock_ReadOnly);
        return kCVReturnInvalidPixelBufferAttributes;
    }
    *out_base = base;
    *out_width = CVPixelBufferGetWidth(buffer);
    *out_height = CVPixelBufferGetHeight(buffer);
    *out_bytes_per_row = CVPixelBufferGetBytesPerRow(buffer);
    return kCVReturnSuccess;
}

void cua_sc_cvpixelbuffer_unlock_readonly(CVPixelBufferRef buffer) {
    if (buffer) {
        CVPixelBufferUnlockBaseAddress(buffer, kCVPixelBufferLock_ReadOnly);
    }
}

CFStringRef cua_sc_frame_info_status_key(void) {
    if (@available(macOS 12.3, *)) {
        return (__bridge CFStringRef)SCStreamFrameInfoStatus;
    }
    return NULL;
}

// One-shot synchronized box for bridging async ScreenCaptureKit completion
// handlers to blocking C calls without leaking late results after a timeout.
@interface CuaSCAsyncBox : NSObject {
    os_unfair_lock _lock;
    BOOL _completed;
    BOOL _timedOut;
    id _result;
    CGImageRef _cgImage;
    NSError *_error;
    dispatch_semaphore_t _sem;
}
- (instancetype)init;
- (void)completeWithObject:(id _Nullable)obj error:(NSError * _Nullable)err;
- (void)completeWithCGImage:(CGImageRef _Nullable)img error:(NSError * _Nullable)err;
- (BOOL)waitTimeoutMs:(int64_t)timeoutMs
            outObject:(id _Nullable __autoreleasing * _Nullable)outObj
           outCGImage:(CGImageRef _Nullable * _Nullable)outImg
             outError:(NSError * _Nullable __autoreleasing * _Nullable)outErr;
@end

@implementation CuaSCAsyncBox

- (instancetype)init {
    self = [super init];
    if (self) {
        _lock = OS_UNFAIR_LOCK_INIT;
        _completed = NO;
        _timedOut = NO;
        _result = nil;
        _cgImage = NULL;
        _error = nil;
        _sem = dispatch_semaphore_create(0);
    }
    return self;
}

- (void)dealloc {
    if (_cgImage) {
        CGImageRelease(_cgImage);
        _cgImage = NULL;
    }
}

- (void)completeWithObject:(id _Nullable)obj error:(NSError * _Nullable)err {
    os_unfair_lock_lock(&_lock);
    if (_timedOut || _completed) {
        os_unfair_lock_unlock(&_lock);
        return;
    }
    _completed = YES;
    _result = obj;
    _error = err;
    os_unfair_lock_unlock(&_lock);
    dispatch_semaphore_signal(_sem);
}

- (void)completeWithCGImage:(CGImageRef _Nullable)img error:(NSError * _Nullable)err {
    os_unfair_lock_lock(&_lock);
    if (_timedOut || _completed) {
        os_unfair_lock_unlock(&_lock);
        return;
    }
    _completed = YES;
    _cgImage = img ? CGImageRetain(img) : NULL;
    _error = err;
    os_unfair_lock_unlock(&_lock);
    dispatch_semaphore_signal(_sem);
}

- (BOOL)waitTimeoutMs:(int64_t)timeoutMs
            outObject:(id _Nullable __autoreleasing * _Nullable)outObj
           outCGImage:(CGImageRef _Nullable * _Nullable)outImg
             outError:(NSError * _Nullable __autoreleasing * _Nullable)outErr {
    dispatch_time_t deadline = dispatch_time(DISPATCH_TIME_NOW, timeoutMs * NSEC_PER_MSEC);
    (void)dispatch_semaphore_wait(_sem, deadline);

    os_unfair_lock_lock(&_lock);
    if (!_completed) {
        _timedOut = YES;
        os_unfair_lock_unlock(&_lock);
        return NO;
    }
    if (outObj) {
        *outObj = _result;
    }
    if (outImg) {
        *outImg = _cgImage;
        _cgImage = NULL;
    }
    if (outErr) {
        *outErr = _error;
    }
    os_unfair_lock_unlock(&_lock);
    return YES;
}

@end

// --- SCShareableContent ---

void *cua_sc_shareable_content_get(char **out_err) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            CuaSCAsyncBox *box = [[CuaSCAsyncBox alloc] init];
            [SCShareableContent getShareableContentWithCompletionHandler:^(
                SCShareableContent * _Nullable content,
                NSError * _Nullable error
            ) {
                [box completeWithObject:content error:error];
            }];
            id result = nil;
            NSError *error = nil;
            if (![box waitTimeoutMs:kDefaultWaitTimeoutMs
                          outObject:&result
                         outCGImage:NULL
                           outError:&error]) {
                cua_sc_set_error(out_err, @"SCShareableContent query timed out");
                return NULL;
            }
            if (!result) {
                cua_sc_set_nserror(out_err, error, @"SCShareableContent returned nil");
                return NULL;
            }
            return (void *)CFBridgingRetain(result);
        }
        cua_sc_set_error(out_err, @"ScreenCaptureKit requires macOS 12.3 or newer");
        return NULL;
    }
}

size_t cua_sc_shareable_content_display_count(void *content_ptr) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            if (!content_ptr) {
                return 0;
            }
            SCShareableContent *content = (__bridge SCShareableContent *)content_ptr;
            return content.displays.count;
        }
        return 0;
    }
}

void *cua_sc_shareable_content_display_at(void *content_ptr, size_t index) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            if (!content_ptr) {
                return NULL;
            }
            SCShareableContent *content = (__bridge SCShareableContent *)content_ptr;
            NSArray<SCDisplay *> *displays = content.displays;
            if (index >= displays.count) {
                return NULL;
            }
            return (void *)CFBridgingRetain(displays[index]);
        }
        return NULL;
    }
}

size_t cua_sc_shareable_content_window_count(void *content_ptr) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            if (!content_ptr) {
                return 0;
            }
            SCShareableContent *content = (__bridge SCShareableContent *)content_ptr;
            return content.windows.count;
        }
        return 0;
    }
}

void *cua_sc_shareable_content_window_at(void *content_ptr, size_t index) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            if (!content_ptr) {
                return NULL;
            }
            SCShareableContent *content = (__bridge SCShareableContent *)content_ptr;
            NSArray<SCWindow *> *windows = content.windows;
            if (index >= windows.count) {
                return NULL;
            }
            return (void *)CFBridgingRetain(windows[index]);
        }
        return NULL;
    }
}

size_t cua_sc_shareable_content_application_count(void *content_ptr) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            if (!content_ptr) {
                return 0;
            }
            SCShareableContent *content = (__bridge SCShareableContent *)content_ptr;
            return content.applications.count;
        }
        return 0;
    }
}

void *cua_sc_shareable_content_application_at(void *content_ptr, size_t index) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            if (!content_ptr) {
                return NULL;
            }
            SCShareableContent *content = (__bridge SCShareableContent *)content_ptr;
            NSArray<SCRunningApplication *> *apps = content.applications;
            if (index >= apps.count) {
                return NULL;
            }
            return (void *)CFBridgingRetain(apps[index]);
        }
        return NULL;
    }
}

// --- SCDisplay / SCWindow / SCRunningApplication ---

uint32_t cua_sc_display_id(void *display_ptr) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            if (!display_ptr) {
                return 0;
            }
            SCDisplay *display = (__bridge SCDisplay *)display_ptr;
            return display.displayID;
        }
        return 0;
    }
}

uint32_t cua_sc_display_width(void *display_ptr) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            if (!display_ptr) {
                return 0;
            }
            SCDisplay *display = (__bridge SCDisplay *)display_ptr;
            NSInteger w = display.width;
            return w > 0 ? (uint32_t)w : 0;
        }
        return 0;
    }
}

uint32_t cua_sc_display_height(void *display_ptr) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            if (!display_ptr) {
                return 0;
            }
            SCDisplay *display = (__bridge SCDisplay *)display_ptr;
            NSInteger h = display.height;
            return h > 0 ? (uint32_t)h : 0;
        }
        return 0;
    }
}

CGRect cua_sc_display_frame(void *display_ptr) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            if (!display_ptr) {
                return CGRectZero;
            }
            SCDisplay *display = (__bridge SCDisplay *)display_ptr;
            return display.frame;
        }
        return CGRectZero;
    }
}

uint32_t cua_sc_window_id(void *window_ptr) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            if (!window_ptr) {
                return 0;
            }
            SCWindow *window = (__bridge SCWindow *)window_ptr;
            return window.windowID;
        }
        return 0;
    }
}

int32_t cua_sc_window_layer(void *window_ptr) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            if (!window_ptr) {
                return 0;
            }
            SCWindow *window = (__bridge SCWindow *)window_ptr;
            return (int32_t)window.windowLayer;
        }
        return 0;
    }
}

CGRect cua_sc_window_frame(void *window_ptr) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            if (!window_ptr) {
                return CGRectZero;
            }
            SCWindow *window = (__bridge SCWindow *)window_ptr;
            return window.frame;
        }
        return CGRectZero;
    }
}

void *cua_sc_window_owning_application(void *window_ptr) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            if (!window_ptr) {
                return NULL;
            }
            SCWindow *window = (__bridge SCWindow *)window_ptr;
            SCRunningApplication *app = window.owningApplication;
            return app ? (void *)CFBridgingRetain(app) : NULL;
        }
        return NULL;
    }
}

int32_t cua_sc_application_pid(void *app_ptr) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            if (!app_ptr) {
                return 0;
            }
            SCRunningApplication *app = (__bridge SCRunningApplication *)app_ptr;
            return (int32_t)app.processID;
        }
        return 0;
    }
}

// --- SCContentFilter ---

static NSArray *cua_sc_array_from_ptrs(void * const *ptrs, size_t count) {
    if (!ptrs || count == 0) {
        return @[];
    }
    NSMutableArray *array = [NSMutableArray arrayWithCapacity:count];
    for (size_t i = 0; i < count; i++) {
        if (ptrs[i]) {
            [array addObject:(__bridge id)ptrs[i]];
        }
    }
    return array;
}

void *cua_sc_filter_with_window(void *window_ptr) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            if (!window_ptr) {
                return NULL;
            }
            SCWindow *window = (__bridge SCWindow *)window_ptr;
            SCContentFilter *filter =
                [[SCContentFilter alloc] initWithDesktopIndependentWindow:window];
            return filter ? (void *)CFBridgingRetain(filter) : NULL;
        }
        return NULL;
    }
}

void *cua_sc_filter_with_display_including_windows(
    void *display_ptr,
    void * const *windows,
    size_t window_count
) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            if (!display_ptr) {
                return NULL;
            }
            SCDisplay *display = (__bridge SCDisplay *)display_ptr;
            NSArray<SCWindow *> *list =
                (NSArray<SCWindow *> *)cua_sc_array_from_ptrs(windows, window_count);
            SCContentFilter *filter =
                [[SCContentFilter alloc] initWithDisplay:display includingWindows:list];
            return filter ? (void *)CFBridgingRetain(filter) : NULL;
        }
        return NULL;
    }
}

void *cua_sc_filter_with_display_excluding_windows(
    void *display_ptr,
    void * const *windows,
    size_t window_count
) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            if (!display_ptr) {
                return NULL;
            }
            SCDisplay *display = (__bridge SCDisplay *)display_ptr;
            NSArray<SCWindow *> *list =
                (NSArray<SCWindow *> *)cua_sc_array_from_ptrs(windows, window_count);
            SCContentFilter *filter =
                [[SCContentFilter alloc] initWithDisplay:display excludingWindows:list];
            return filter ? (void *)CFBridgingRetain(filter) : NULL;
        }
        return NULL;
    }
}

void *cua_sc_filter_with_display_excluding_applications(
    void *display_ptr,
    void * const *apps,
    size_t app_count,
    void * const *excepting_windows,
    size_t window_count
) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            if (!display_ptr) {
                return NULL;
            }
            SCDisplay *display = (__bridge SCDisplay *)display_ptr;
            NSArray<SCRunningApplication *> *appList =
                (NSArray<SCRunningApplication *> *)cua_sc_array_from_ptrs(apps, app_count);
            NSArray<SCWindow *> *winList =
                (NSArray<SCWindow *> *)cua_sc_array_from_ptrs(excepting_windows, window_count);
            SCContentFilter *filter =
                [[SCContentFilter alloc] initWithDisplay:display
                                   excludingApplications:appList
                                        exceptingWindows:winList];
            return filter ? (void *)CFBridgingRetain(filter) : NULL;
        }
        return NULL;
    }
}

bool cua_sc_filter_get_include_menu_bar(void *filter_ptr) {
    @autoreleasepool {
        if (@available(macOS 14.2, *)) {
            if (!filter_ptr) {
                return false;
            }
            SCContentFilter *filter = (__bridge SCContentFilter *)filter_ptr;
            return filter.includeMenuBar ? true : false;
        }
        return false;
    }
}

void cua_sc_filter_set_include_menu_bar(void *filter_ptr, bool include) {
    @autoreleasepool {
        if (@available(macOS 14.2, *)) {
            if (!filter_ptr) {
                return;
            }
            SCContentFilter *filter = (__bridge SCContentFilter *)filter_ptr;
            filter.includeMenuBar = include ? YES : NO;
        }
    }
}

float cua_sc_filter_point_pixel_scale(void *filter_ptr) {
    @autoreleasepool {
        if (@available(macOS 14.0, *)) {
            if (!filter_ptr) {
                return 1.0f;
            }
            SCContentFilter *filter = (__bridge SCContentFilter *)filter_ptr;
            return filter.pointPixelScale;
        }
        return 1.0f;
    }
}

CGRect cua_sc_filter_content_rect(void *filter_ptr) {
    @autoreleasepool {
        if (@available(macOS 14.0, *)) {
            if (!filter_ptr) {
                return CGRectZero;
            }
            SCContentFilter *filter = (__bridge SCContentFilter *)filter_ptr;
            return filter.contentRect;
        }
        return CGRectZero;
    }
}

// --- SCStreamConfiguration ---

void *cua_sc_config_new(void) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            SCStreamConfiguration *cfg = [[SCStreamConfiguration alloc] init];
            if (!cfg) {
                return NULL;
            }
            cfg.pixelFormat = kCVPixelFormatType_32BGRA;
            return (void *)CFBridgingRetain(cfg);
        }
        return NULL;
    }
}

void cua_sc_config_set_width(void *cfg_ptr, uint32_t width) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            if (!cfg_ptr) {
                return;
            }
            SCStreamConfiguration *cfg = (__bridge SCStreamConfiguration *)cfg_ptr;
            cfg.width = (size_t)width;
        }
    }
}

void cua_sc_config_set_height(void *cfg_ptr, uint32_t height) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            if (!cfg_ptr) {
                return;
            }
            SCStreamConfiguration *cfg = (__bridge SCStreamConfiguration *)cfg_ptr;
            cfg.height = (size_t)height;
        }
    }
}

uint32_t cua_sc_config_get_width(void *cfg_ptr) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            if (!cfg_ptr) {
                return 0;
            }
            SCStreamConfiguration *cfg = (__bridge SCStreamConfiguration *)cfg_ptr;
            return (uint32_t)cfg.width;
        }
        return 0;
    }
}

uint32_t cua_sc_config_get_height(void *cfg_ptr) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            if (!cfg_ptr) {
                return 0;
            }
            SCStreamConfiguration *cfg = (__bridge SCStreamConfiguration *)cfg_ptr;
            return (uint32_t)cfg.height;
        }
        return 0;
    }
}

bool cua_sc_config_get_shows_cursor(void *cfg_ptr) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            if (!cfg_ptr) {
                return false;
            }
            SCStreamConfiguration *cfg = (__bridge SCStreamConfiguration *)cfg_ptr;
            return cfg.showsCursor ? true : false;
        }
        return false;
    }
}

void cua_sc_config_set_shows_cursor(void *cfg_ptr, bool shows) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            if (!cfg_ptr) {
                return;
            }
            SCStreamConfiguration *cfg = (__bridge SCStreamConfiguration *)cfg_ptr;
            cfg.showsCursor = shows ? YES : NO;
        }
    }
}

void cua_sc_config_set_queue_depth(void *cfg_ptr, uint32_t depth) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            if (!cfg_ptr) {
                return;
            }
            SCStreamConfiguration *cfg = (__bridge SCStreamConfiguration *)cfg_ptr;
            cfg.queueDepth = (NSInteger)depth;
        }
    }
}

void cua_sc_config_set_minimum_frame_interval(void *cfg_ptr, int64_t value, int32_t timescale) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            if (!cfg_ptr) {
                return;
            }
            SCStreamConfiguration *cfg = (__bridge SCStreamConfiguration *)cfg_ptr;
            cfg.minimumFrameInterval = CMTimeMake(value, timescale);
        }
    }
}

void cua_sc_config_set_source_rect(void *cfg_ptr, CGRect rect) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            if (!cfg_ptr) {
                return;
            }
            SCStreamConfiguration *cfg = (__bridge SCStreamConfiguration *)cfg_ptr;
            cfg.sourceRect = rect;
        }
    }
}

void cua_sc_config_set_captures_audio(void *cfg_ptr, bool captures) {
    @autoreleasepool {
        if (@available(macOS 13.0, *)) {
            if (!cfg_ptr) {
                return;
            }
            SCStreamConfiguration *cfg = (__bridge SCStreamConfiguration *)cfg_ptr;
            cfg.capturesAudio = captures ? YES : NO;
        }
    }
}

void cua_sc_config_set_captures_microphone(void *cfg_ptr, bool captures) {
    @autoreleasepool {
        if (@available(macOS 15.0, *)) {
            if (!cfg_ptr) {
                return;
            }
            SCStreamConfiguration *cfg = (__bridge SCStreamConfiguration *)cfg_ptr;
            cfg.captureMicrophone = captures ? YES : NO;
        }
    }
}

void cua_sc_config_set_ignores_shadows_single_window(void *cfg_ptr, bool ignores) {
    @autoreleasepool {
        if (@available(macOS 14.0, *)) {
            if (!cfg_ptr) {
                return;
            }
            SCStreamConfiguration *cfg = (__bridge SCStreamConfiguration *)cfg_ptr;
            cfg.ignoreShadowsSingleWindow = ignores ? YES : NO;
        }
    }
}

void cua_sc_config_set_ignores_shadows_display(void *cfg_ptr, bool ignores) {
    @autoreleasepool {
        if (@available(macOS 14.0, *)) {
            if (!cfg_ptr) {
                return;
            }
            SCStreamConfiguration *cfg = (__bridge SCStreamConfiguration *)cfg_ptr;
            cfg.ignoreShadowsDisplay = ignores ? YES : NO;
        }
    }
}

void cua_sc_config_set_includes_child_windows(void *cfg_ptr, bool includes) {
    @autoreleasepool {
        if (@available(macOS 14.2, *)) {
            if (!cfg_ptr) {
                return;
            }
            SCStreamConfiguration *cfg = (__bridge SCStreamConfiguration *)cfg_ptr;
            cfg.includeChildWindows = includes ? YES : NO;
        }
    }
}

// --- SCScreenshotManager ---

CGImageRef cua_sc_screenshot_capture_image(void *filter_ptr, void *cfg_ptr, char **out_err) {
    @autoreleasepool {
        if (@available(macOS 14.0, *)) {
            if (!filter_ptr || !cfg_ptr) {
                cua_sc_set_error(out_err, @"SCScreenshotManager requires non-null filter and config");
                return NULL;
            }
            SCContentFilter *filter = (__bridge SCContentFilter *)filter_ptr;
            SCStreamConfiguration *cfg = (__bridge SCStreamConfiguration *)cfg_ptr;
            CuaSCAsyncBox *box = [[CuaSCAsyncBox alloc] init];
            [SCScreenshotManager
                captureImageWithFilter:filter
                         configuration:cfg
                     completionHandler:^(CGImageRef _Nullable image, NSError * _Nullable error) {
                         [box completeWithCGImage:image error:error];
                     }];
            CGImageRef image = NULL;
            NSError *error = nil;
            if (![box waitTimeoutMs:kDefaultWaitTimeoutMs
                          outObject:NULL
                         outCGImage:&image
                           outError:&error]) {
                cua_sc_set_error(out_err, @"SCScreenshotManager capture timed out");
                return NULL;
            }
            if (!image) {
                cua_sc_set_nserror(out_err, error, @"SCScreenshotManager returned nil CGImage");
                return NULL;
            }
            return image;
        }
        cua_sc_set_error(out_err, @"SCScreenshotManager requires macOS 14.0 or newer");
        return NULL;
    }
}

// --- CMSampleBuffer inspection ---

bool cua_sc_sample_is_data_ready(CMSampleBufferRef sample) {
    return sample ? (CMSampleBufferDataIsReady(sample) ? true : false) : false;
}

CVImageBufferRef cua_sc_sample_copy_image_buffer(CMSampleBufferRef sample) {
    if (!sample) {
        return NULL;
    }
    CVImageBufferRef img = CMSampleBufferGetImageBuffer(sample);
    return img ? CVBufferRetain(img) : NULL;
}

bool cua_sc_sample_get_scale_factor(CMSampleBufferRef sample, double *out_scale) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            if (!sample || !out_scale) {
                return false;
            }
            CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sample, false);
            if (!attachments || CFArrayGetCount(attachments) == 0) {
                return false;
            }
            NSDictionary *dict = (__bridge NSDictionary *)CFArrayGetValueAtIndex(attachments, 0);
            if (![dict isKindOfClass:[NSDictionary class]]) {
                return false;
            }
            id value = dict[SCStreamFrameInfoScaleFactor];
            if (![value isKindOfClass:[NSNumber class]]) {
                return false;
            }
            *out_scale = [(NSNumber *)value doubleValue];
            return true;
        }
        return false;
    }
}

bool cua_sc_sample_copy_dirty_rects(
    CMSampleBufferRef sample,
    CGRect **out_rects,
    size_t *out_count
) {
    @autoreleasepool {
        if (!out_rects || !out_count) {
            return false;
        }
        *out_rects = NULL;
        *out_count = 0;
        if (@available(macOS 12.3, *)) {
            if (!sample) {
                return false;
            }
            CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sample, false);
            if (!attachments || CFArrayGetCount(attachments) == 0) {
                return false;
            }
            NSDictionary *dict = (__bridge NSDictionary *)CFArrayGetValueAtIndex(attachments, 0);
            if (![dict isKindOfClass:[NSDictionary class]]) {
                return false;
            }
            id rawRects = dict[SCStreamFrameInfoDirtyRects];
            if (![rawRects isKindOfClass:[NSArray class]]) {
                return false;
            }
            NSArray *items = (NSArray *)rawRects;
            NSUInteger cap = items.count;
            if (cap == 0) {
                return true;
            }
            CGRect *buf = (CGRect *)malloc(sizeof(CGRect) * cap);
            if (!buf) {
                return false;
            }
            size_t written = 0;
            for (id item in items) {
                CGRect r = CGRectZero;
                if ([item isKindOfClass:[NSDictionary class]]) {
                    if (CGRectMakeWithDictionaryRepresentation((__bridge CFDictionaryRef)item, &r)) {
                        buf[written++] = r;
                    }
                } else if ([item isKindOfClass:[NSValue class]]) {
                    NSValue *val = (NSValue *)item;
                    if (strcmp(val.objCType, @encode(CGRect)) == 0) {
                        [val getValue:&r size:sizeof(r)];
                        buf[written++] = r;
                    }
                }
            }
            if (written == 0) {
                free(buf);
                return true;
            }
            *out_rects = buf;
            *out_count = written;
            return true;
        }
        return false;
    }
}

// --- SCStream + Delegate + Output ---

typedef void (*CuaSCErrorCallback)(void *ctx, const char *message);
typedef void (*CuaSCSampleCallback)(void *ctx, CMSampleBufferRef sample);
typedef void (*CuaSCDropCallback)(void *ctx);

API_AVAILABLE(macos(12.3))
@interface CuaSCStreamDelegate : NSObject <SCStreamDelegate, SCStreamOutput> {
    os_unfair_lock _lock;
    BOOL _stopped;
    CuaSCErrorCallback _errorFn;
    void *_errorCtx;
    CuaSCDropCallback _errorDrop;
    CuaSCSampleCallback _sampleFn;
    void *_sampleCtx;
    CuaSCDropCallback _sampleDrop;
}
- (instancetype)initWithErrorFn:(CuaSCErrorCallback)errorFn
                       errorCtx:(void *)errorCtx
                      errorDrop:(CuaSCDropCallback)errorDrop;
- (void)setSampleFn:(CuaSCSampleCallback)sampleFn
          sampleCtx:(void *)sampleCtx
         sampleDrop:(CuaSCDropCallback)sampleDrop;
- (void)invalidate;
@end

@implementation CuaSCStreamDelegate

- (instancetype)initWithErrorFn:(CuaSCErrorCallback)errorFn
                       errorCtx:(void *)errorCtx
                      errorDrop:(CuaSCDropCallback)errorDrop {
    self = [super init];
    if (self) {
        _lock = OS_UNFAIR_LOCK_INIT;
        _stopped = NO;
        _errorFn = errorFn;
        _errorCtx = errorCtx;
        _errorDrop = errorDrop;
        _sampleFn = NULL;
        _sampleCtx = NULL;
        _sampleDrop = NULL;
    }
    return self;
}

- (void)setSampleFn:(CuaSCSampleCallback)sampleFn
          sampleCtx:(void *)sampleCtx
         sampleDrop:(CuaSCDropCallback)sampleDrop {
    CuaSCDropCallback oldDrop = NULL;
    void *oldCtx = NULL;
    os_unfair_lock_lock(&_lock);
    if (_stopped) {
        oldDrop = sampleDrop;
        oldCtx = sampleCtx;
    } else {
        oldDrop = _sampleDrop;
        oldCtx = _sampleCtx;
        _sampleFn = sampleFn;
        _sampleCtx = sampleCtx;
        _sampleDrop = sampleDrop;
    }
    os_unfair_lock_unlock(&_lock);
    if (oldDrop && oldCtx) {
        oldDrop(oldCtx);
    }
}

- (void)invalidate {
    CuaSCDropCallback errDrop = NULL;
    void *errCtx = NULL;
    CuaSCDropCallback smpDrop = NULL;
    void *smpCtx = NULL;

    os_unfair_lock_lock(&_lock);
    _stopped = YES;
    errDrop = _errorDrop;
    errCtx = _errorCtx;
    _errorFn = NULL;
    _errorCtx = NULL;
    _errorDrop = NULL;
    smpDrop = _sampleDrop;
    smpCtx = _sampleCtx;
    _sampleFn = NULL;
    _sampleCtx = NULL;
    _sampleDrop = NULL;
    os_unfair_lock_unlock(&_lock);

    if (errDrop && errCtx) {
        errDrop(errCtx);
    }
    if (smpDrop && smpCtx) {
        smpDrop(smpCtx);
    }
}

- (void)dealloc {
    [self invalidate];
}

- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    (void)stream;
    @autoreleasepool {
        os_unfair_lock_lock(&_lock);
        if (!_stopped && _errorFn) {
            NSString *desc = error
                ? [NSString stringWithFormat:@"%@ (domain=%@, code=%ld)",
                                             error.localizedDescription ?: @"SCStream error",
                                             error.domain ?: @"unknown",
                                             (long)error.code]
                : @"SCStream stopped";
            const char *utf8 = [desc UTF8String];
            _errorFn(_errorCtx, utf8 ? utf8 : "SCStream stopped");
        }
        os_unfair_lock_unlock(&_lock);
    }
}

- (void)stream:(SCStream *)stream
    didOutputSampleBuffer:(CMSampleBufferRef)sampleBuffer
                   ofType:(SCStreamOutputType)type {
    (void)stream;
    if (type != SCStreamOutputTypeScreen || !sampleBuffer) {
        return;
    }
    @autoreleasepool {
        os_unfair_lock_lock(&_lock);
        if (!_stopped && _sampleFn) {
            _sampleFn(_sampleCtx, sampleBuffer);
        }
        os_unfair_lock_unlock(&_lock);
    }
}

@end

API_AVAILABLE(macos(12.3))
@interface CuaSCStreamHandle : NSObject
@property (nonatomic, strong) SCStream *stream;
@property (nonatomic, strong) CuaSCStreamDelegate *delegate;
@property (nonatomic, strong) dispatch_queue_t queue;
@end

@implementation CuaSCStreamHandle
@end

void *cua_sc_stream_new(
    void *filter_ptr,
    void *cfg_ptr,
    CuaSCErrorCallback error_fn,
    void *error_ctx,
    CuaSCDropCallback error_drop
) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            if (!filter_ptr || !cfg_ptr) {
                if (error_drop && error_ctx) {
                    error_drop(error_ctx);
                }
                return NULL;
            }
            SCContentFilter *filter = (__bridge SCContentFilter *)filter_ptr;
            SCStreamConfiguration *cfg = (__bridge SCStreamConfiguration *)cfg_ptr;
            CuaSCStreamDelegate *delegate =
                [[CuaSCStreamDelegate alloc] initWithErrorFn:error_fn
                                                    errorCtx:error_ctx
                                                   errorDrop:error_drop];
            SCStream *stream =
                [[SCStream alloc] initWithFilter:filter configuration:cfg delegate:delegate];
            if (!stream) {
                [delegate invalidate];
                return NULL;
            }
            CuaSCStreamHandle *handle = [[CuaSCStreamHandle alloc] init];
            handle.stream = stream;
            handle.delegate = delegate;
            handle.queue = dispatch_queue_create("ai.cua.sck.output", DISPATCH_QUEUE_SERIAL);
            return (void *)CFBridgingRetain(handle);
        }
        if (error_drop && error_ctx) {
            error_drop(error_ctx);
        }
        return NULL;
    }
}

void cua_sc_stream_release(void *handle_ptr) {
    @autoreleasepool {
        if (!handle_ptr) {
            return;
        }
        if (@available(macOS 12.3, *)) {
            CuaSCStreamHandle *handle = CFBridgingRelease(handle_ptr);
            [handle.delegate invalidate];
            handle.stream = nil;
        } else {
            CFRelease((CFTypeRef)handle_ptr);
        }
    }
}

bool cua_sc_stream_add_screen_output(
    void *handle_ptr,
    CuaSCSampleCallback sample_fn,
    void *sample_ctx,
    CuaSCDropCallback sample_drop,
    char **out_err
) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            if (!handle_ptr || !sample_fn) {
                if (sample_drop && sample_ctx) {
                    sample_drop(sample_ctx);
                }
                cua_sc_set_error(out_err, @"invalid stream handle or output callback");
                return false;
            }
            CuaSCStreamHandle *handle = (__bridge CuaSCStreamHandle *)handle_ptr;
            [handle.delegate setSampleFn:sample_fn sampleCtx:sample_ctx sampleDrop:sample_drop];
            NSError *error = nil;
            BOOL ok = [handle.stream addStreamOutput:handle.delegate
                                                type:SCStreamOutputTypeScreen
                                  sampleHandlerQueue:handle.queue
                                               error:&error];
            if (!ok) {
                [handle.delegate setSampleFn:NULL sampleCtx:NULL sampleDrop:NULL];
                cua_sc_set_nserror(out_err, error, @"SCStream addStreamOutput failed");
                return false;
            }
            return true;
        }
        if (sample_drop && sample_ctx) {
            sample_drop(sample_ctx);
        }
        cua_sc_set_error(out_err, @"ScreenCaptureKit requires macOS 12.3 or newer");
        return false;
    }
}

bool cua_sc_stream_start(void *handle_ptr, char **out_err) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            if (!handle_ptr) {
                cua_sc_set_error(out_err, @"null SCStream handle");
                return false;
            }
            CuaSCStreamHandle *handle = (__bridge CuaSCStreamHandle *)handle_ptr;
            CuaSCAsyncBox *box = [[CuaSCAsyncBox alloc] init];
            [handle.stream startCaptureWithCompletionHandler:^(NSError * _Nullable error) {
                [box completeWithObject:nil error:error];
            }];
            NSError *error = nil;
            if (![box waitTimeoutMs:kDefaultWaitTimeoutMs
                          outObject:NULL
                         outCGImage:NULL
                           outError:&error]) {
                cua_sc_set_error(out_err, @"SCStream startCapture timed out");
                return false;
            }
            if (error) {
                cua_sc_set_nserror(out_err, error, @"SCStream startCapture failed");
                return false;
            }
            return true;
        }
        cua_sc_set_error(out_err, @"ScreenCaptureKit requires macOS 12.3 or newer");
        return false;
    }
}

bool cua_sc_stream_stop(void *handle_ptr, char **out_err) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            if (!handle_ptr) {
                cua_sc_set_error(out_err, @"null SCStream handle");
                return false;
            }
            CuaSCStreamHandle *handle = (__bridge CuaSCStreamHandle *)handle_ptr;
            CuaSCAsyncBox *box = [[CuaSCAsyncBox alloc] init];
            [handle.stream stopCaptureWithCompletionHandler:^(NSError * _Nullable error) {
                [box completeWithObject:nil error:error];
            }];
            NSError *error = nil;
            if (![box waitTimeoutMs:kDefaultWaitTimeoutMs
                          outObject:NULL
                         outCGImage:NULL
                           outError:&error]) {
                cua_sc_set_error(out_err, @"SCStream stopCapture timed out");
                return false;
            }
            if (error) {
                cua_sc_set_nserror(out_err, error, @"SCStream stopCapture failed");
                return false;
            }
            return true;
        }
        cua_sc_set_error(out_err, @"ScreenCaptureKit requires macOS 12.3 or newer");
        return false;
    }
}

bool cua_sc_stream_update_filter(void *handle_ptr, void *filter_ptr, char **out_err) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            if (!handle_ptr || !filter_ptr) {
                cua_sc_set_error(out_err, @"null SCStream or SCContentFilter handle");
                return false;
            }
            CuaSCStreamHandle *handle = (__bridge CuaSCStreamHandle *)handle_ptr;
            SCContentFilter *filter = (__bridge SCContentFilter *)filter_ptr;
            CuaSCAsyncBox *box = [[CuaSCAsyncBox alloc] init];
            [handle.stream updateContentFilter:filter
                             completionHandler:^(NSError * _Nullable error) {
                                 [box completeWithObject:nil error:error];
                             }];
            NSError *error = nil;
            if (![box waitTimeoutMs:kDefaultWaitTimeoutMs
                          outObject:NULL
                         outCGImage:NULL
                           outError:&error]) {
                cua_sc_set_error(out_err, @"SCStream updateContentFilter timed out");
                return false;
            }
            if (error) {
                cua_sc_set_nserror(out_err, error, @"SCStream updateContentFilter failed");
                return false;
            }
            return true;
        }
        cua_sc_set_error(out_err, @"ScreenCaptureKit requires macOS 12.3 or newer");
        return false;
    }
}

bool cua_sc_stream_update_config(void *handle_ptr, void *cfg_ptr, char **out_err) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            if (!handle_ptr || !cfg_ptr) {
                cua_sc_set_error(out_err, @"null SCStream or SCStreamConfiguration handle");
                return false;
            }
            CuaSCStreamHandle *handle = (__bridge CuaSCStreamHandle *)handle_ptr;
            SCStreamConfiguration *cfg = (__bridge SCStreamConfiguration *)cfg_ptr;
            CuaSCAsyncBox *box = [[CuaSCAsyncBox alloc] init];
            [handle.stream updateConfiguration:cfg
                             completionHandler:^(NSError * _Nullable error) {
                                 [box completeWithObject:nil error:error];
                             }];
            NSError *error = nil;
            if (![box waitTimeoutMs:kDefaultWaitTimeoutMs
                          outObject:NULL
                         outCGImage:NULL
                           outError:&error]) {
                cua_sc_set_error(out_err, @"SCStream updateConfiguration timed out");
                return false;
            }
            if (error) {
                cua_sc_set_nserror(out_err, error, @"SCStream updateConfiguration failed");
                return false;
            }
            return true;
        }
        cua_sc_set_error(out_err, @"ScreenCaptureKit requires macOS 12.3 or newer");
        return false;
    }
}

// --- SCRecordingOutput (macOS 15.0+) ---

typedef void (*CuaSCRecordingFinishCallback)(void *ctx);
typedef void (*CuaSCRecordingFailCallback)(void *ctx, const char *message);

API_AVAILABLE(macos(15.0))
@interface CuaSCRecordingDelegate : NSObject <SCRecordingOutputDelegate> {
    os_unfair_lock _lock;
    BOOL _stopped;
    CuaSCRecordingFinishCallback _finishFn;
    CuaSCRecordingFailCallback _failFn;
    void *_ctx;
    CuaSCDropCallback _dropFn;
}
- (instancetype)initWithFinishFn:(CuaSCRecordingFinishCallback)finishFn
                          failFn:(CuaSCRecordingFailCallback)failFn
                             ctx:(void *)ctx
                          dropFn:(CuaSCDropCallback)dropFn;
- (void)invalidate;
@end

@implementation CuaSCRecordingDelegate

- (instancetype)initWithFinishFn:(CuaSCRecordingFinishCallback)finishFn
                          failFn:(CuaSCRecordingFailCallback)failFn
                             ctx:(void *)ctx
                          dropFn:(CuaSCDropCallback)dropFn {
    self = [super init];
    if (self) {
        _lock = OS_UNFAIR_LOCK_INIT;
        _stopped = NO;
        _finishFn = finishFn;
        _failFn = failFn;
        _ctx = ctx;
        _dropFn = dropFn;
    }
    return self;
}

- (void)invalidate {
    CuaSCDropCallback dropFn = NULL;
    void *ctx = NULL;
    os_unfair_lock_lock(&_lock);
    _stopped = YES;
    dropFn = _dropFn;
    ctx = _ctx;
    _finishFn = NULL;
    _failFn = NULL;
    _ctx = NULL;
    _dropFn = NULL;
    os_unfair_lock_unlock(&_lock);
    if (dropFn && ctx) {
        dropFn(ctx);
    }
}

- (void)dealloc {
    [self invalidate];
}

- (void)recordingOutputDidFinishRecording:(SCRecordingOutput *)recordingOutput {
    (void)recordingOutput;
    @autoreleasepool {
        os_unfair_lock_lock(&_lock);
        if (!_stopped && _finishFn) {
            _finishFn(_ctx);
        }
        os_unfair_lock_unlock(&_lock);
    }
}

- (void)recordingOutput:(SCRecordingOutput *)recordingOutput didFailWithError:(NSError *)error {
    (void)recordingOutput;
    @autoreleasepool {
        os_unfair_lock_lock(&_lock);
        if (!_stopped && _failFn) {
            NSString *desc = error
                ? [NSString stringWithFormat:@"%@ (domain=%@, code=%ld)",
                                             error.localizedDescription ?: @"recording failed",
                                             error.domain ?: @"unknown",
                                             (long)error.code]
                : @"SCRecordingOutput failed";
            const char *utf8 = [desc UTF8String];
            _failFn(_ctx, utf8 ? utf8 : "SCRecordingOutput failed");
        }
        os_unfair_lock_unlock(&_lock);
    }
}

@end

API_AVAILABLE(macos(15.0))
@interface CuaSCRecordingHandle : NSObject
@property (nonatomic, strong) SCRecordingOutput *output;
@property (nonatomic, strong) CuaSCRecordingDelegate *delegate;
@end

@implementation CuaSCRecordingHandle
@end

void *cua_sc_recording_new(
    const char *output_path_utf8,
    CuaSCRecordingFinishCallback finish_fn,
    CuaSCRecordingFailCallback fail_fn,
    void *ctx,
    CuaSCDropCallback drop_fn
) {
    @autoreleasepool {
        if (@available(macOS 15.0, *)) {
            if (!output_path_utf8 || output_path_utf8[0] == '\0') {
                if (drop_fn && ctx) {
                    drop_fn(ctx);
                }
                return NULL;
            }
            NSString *path = [NSString stringWithUTF8String:output_path_utf8];
            if (!path) {
                if (drop_fn && ctx) {
                    drop_fn(ctx);
                }
                return NULL;
            }
            NSURL *url = [NSURL fileURLWithPath:path];
            SCRecordingOutputConfiguration *cfg = [[SCRecordingOutputConfiguration alloc] init];
            cfg.outputURL = url;
            cfg.videoCodecType = AVVideoCodecTypeH264;
            cfg.outputFileType = AVFileTypeMPEG4;

            CuaSCRecordingDelegate *delegate =
                [[CuaSCRecordingDelegate alloc] initWithFinishFn:finish_fn
                                                          failFn:fail_fn
                                                             ctx:ctx
                                                          dropFn:drop_fn];
            SCRecordingOutput *output =
                [[SCRecordingOutput alloc] initWithConfiguration:cfg delegate:delegate];
            if (!output) {
                [delegate invalidate];
                return NULL;
            }
            CuaSCRecordingHandle *handle = [[CuaSCRecordingHandle alloc] init];
            handle.output = output;
            handle.delegate = delegate;
            return (void *)CFBridgingRetain(handle);
        }
        if (drop_fn && ctx) {
            drop_fn(ctx);
        }
        return NULL;
    }
}

void cua_sc_recording_release(void *handle_ptr) {
    @autoreleasepool {
        if (!handle_ptr) {
            return;
        }
        if (@available(macOS 15.0, *)) {
            CuaSCRecordingHandle *handle = CFBridgingRelease(handle_ptr);
            [handle.delegate invalidate];
            handle.output = nil;
        } else {
            CFRelease((CFTypeRef)handle_ptr);
        }
    }
}

bool cua_sc_stream_add_recording_output(
    void *stream_handle_ptr,
    void *recording_handle_ptr,
    char **out_err
) {
    @autoreleasepool {
        if (@available(macOS 15.0, *)) {
            if (!stream_handle_ptr || !recording_handle_ptr) {
                cua_sc_set_error(out_err, @"null SCStream or SCRecordingOutput handle");
                return false;
            }
            CuaSCStreamHandle *streamHandle = (__bridge CuaSCStreamHandle *)stream_handle_ptr;
            CuaSCRecordingHandle *recHandle = (__bridge CuaSCRecordingHandle *)recording_handle_ptr;
            NSError *error = nil;
            BOOL ok = [streamHandle.stream addRecordingOutput:recHandle.output error:&error];
            if (!ok) {
                cua_sc_set_nserror(out_err, error, @"SCStream addRecordingOutput failed");
                return false;
            }
            return true;
        }
        cua_sc_set_error(out_err, @"SCRecordingOutput requires macOS 15.0 or newer");
        return false;
    }
}
