// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! ScreenCaptureKit supplies SCStreamFrameInfoStatus as an NSNumber.
//! Decode the numeric value directly as in Apple's "Capturing screen
//! content in macOS" example.

use crate::sck::{cua_sc_frame_info_status_key, SCFrameStatus, SampleBufferRef};
use core_foundation::{
    array::{CFArray, CFArrayRef},
    base::{CFType, TCFType},
    dictionary::CFDictionary,
    number::CFNumber,
    string::CFString,
};
use std::ffi::c_void;

#[link(name = "CoreMedia", kind = "framework")]
extern "C" {
    fn CMSampleBufferGetSampleAttachmentsArray(sample: *mut c_void, create: u8) -> CFArrayRef;
}

type Attachments = CFArray<CFDictionary<CFString, CFType>>;

pub(crate) fn frame_status(sample: &SampleBufferRef) -> Option<SCFrameStatus> {
    // SAFETY: the sample owns the array throughout this call. CoreMedia
    // returns null or one attachment dictionary per sample, under Get
    // ownership. Never create or mutate attachments on the callback thread.
    let attachments = unsafe {
        let raw = CMSampleBufferGetSampleAttachmentsArray(sample.as_ptr(), 0);
        if raw.is_null() {
            return None;
        }
        Attachments::wrap_under_get_rule(raw)
    };
    status(&attachments)
}

fn status(attachments: &Attachments) -> Option<SCFrameStatus> {
    let first = attachments.get(0)?;
    // SAFETY: cua_sc_frame_info_status_key returns SCStreamFrameInfoStatus on
    // macOS 12.3+ (immutable framework constant) or NULL on older macOS.
    let key = unsafe { cua_sc_frame_info_status_key() };
    if key.is_null() {
        return None;
    }
    let value = first.find(key)?;
    SCFrameStatus::from_raw(value.downcast::<CFNumber>()?.to_i32()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_numeric_screen_frame_attachments_without_guessing_unknown_status() {
        let raw_key = unsafe { cua_sc_frame_info_status_key() };
        assert!(!raw_key.is_null(), "ScreenCaptureKit requires macOS 12.3+");
        let key = unsafe { CFString::wrap_under_get_rule(raw_key) };
        let decode = |value| {
            let frame = CFDictionary::from_CFType_pairs(&[(key.clone(), value)]);
            status(&CFArray::from_CFTypes(&[frame]))
        };
        assert_eq!(status(&CFArray::from_CFTypes(&[])), None);
        assert_eq!(decode(CFString::new("0").as_CFType()), None);
        assert_eq!(decode(CFNumber::from(99).as_CFType()), None);
        for (raw, expected) in [
            (0, SCFrameStatus::Complete),
            (1, SCFrameStatus::Idle),
            (2, SCFrameStatus::Blank),
            (3, SCFrameStatus::Suspended),
            (4, SCFrameStatus::Started),
            (5, SCFrameStatus::Stopped),
        ] {
            assert_eq!(decode(CFNumber::from(raw).as_CFType()), Some(expected));
        }
    }
}
