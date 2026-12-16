// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::{rounded_pixel_dim, window_capture_config, RgbaFrame};
use crate::confirm_pill::{DisplayCapture, PillWindows};
use crate::windows::{window_bounds_by_id, WindowBounds};
use anyhow::{anyhow, ensure, Context, Result};
use core_graphics::display::CGDisplay;
use screencapturekit::{
    cm::{CMSampleBuffer, CMSampleBufferExt, CMSampleBufferSCExt},
    prelude::{SCContentFilter, SCShareableContent, SCStream, SCStreamOutputType},
    stream::StreamCallbacks,
};
use std::{
    sync::{Arc, Mutex, Weak},
    time::Instant,
};
use tokio::sync::watch;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum FrameTarget {
    Window(u32),
    Display(u32),
}

#[derive(Clone, Debug, PartialEq)]
pub struct FrameGeometry {
    pub bounds: WindowBounds,
    pub display_scale: f64,
}

impl FrameGeometry {
    pub fn screen_point(&self, [x, y]: [f64; 2]) -> Result<[f64; 2]> {
        ensure!(
            (0.0..self.bounds.width).contains(&x) && (0.0..self.bounds.height).contains(&y),
            "point outside target"
        );
        Ok([self.bounds.x + x, self.bounds.y + y])
    }
}

#[derive(Debug)]
pub struct Frame {
    pub seq: u64,
    pub timestamp: Instant,
    pub geometry: FrameGeometry,
    pub changed_rect: [u32; 4],
    pub image: RgbaFrame,
}

impl Frame {
    pub fn inspect(&self, [x, y, width, height]: [u32; 4]) -> Result<RgbaFrame> {
        let image = &self.image;
        ensure!(
            width > 0
                && height > 0
                && x.checked_add(width).is_some_and(|r| r <= image.width)
                && y.checked_add(height).is_some_and(|b| b <= image.height),
            "crop outside frame"
        );
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for row in y..y + height {
            let start = ((row * image.width + x) * 4) as usize;
            rgba.extend_from_slice(&image.rgba[start..start + width as usize * 4]);
        }
        Ok(RgbaFrame {
            width,
            height,
            rgba,
        })
    }
}

type Latest = Result<Option<Arc<Frame>>, Arc<str>>;

pub struct FrameSource {
    target: FrameTarget,
    active: Mutex<Weak<watch::Receiver<Latest>>>,
}

pub struct FrameSubscription {
    shared: Arc<watch::Receiver<Latest>>,
    cursor: watch::Receiver<Latest>,
}

impl FrameSource {
    pub fn new(target: FrameTarget) -> Self {
        Self {
            target,
            active: Mutex::default(),
        }
    }

    pub fn subscribe(&self) -> Result<FrameSubscription> {
        let mut active = self.active.lock().unwrap();
        let shared = match active.upgrade() {
            Some(rx) => rx,
            None => {
                let runtime = tokio::runtime::Handle::try_current()?;
                let target = self.target;
                let (frames, rx) = watch::channel(Ok(None));
                tokio::task::spawn_blocking(move || {
                    if let Err(error) = run(target, &frames, runtime) {
                        let _ = frames.send(Err(format!("{error:#}").into()));
                    }
                });
                let rx = Arc::new(rx);
                *active = Arc::downgrade(&rx);
                rx
            }
        };
        Ok(FrameSubscription {
            cursor: shared.as_ref().clone(),
            shared,
        })
    }
}

impl FrameSubscription {
    pub fn latest(&self) -> Result<Option<Arc<Frame>>> {
        self.shared.borrow().clone().map_err(|e| anyhow!("{e}"))
    }

    pub async fn next(&mut self) -> Result<Arc<Frame>> {
        self.cursor.changed().await.context("capture stopped")?;
        self.cursor
            .borrow_and_update()
            .clone()
            .map_err(|e| anyhow!("{e}"))?
            .context("no frame")
    }
}

struct DisplayStream {
    stream: Weak<SCStream>,
    display_id: u32,
    include_menu_bar: bool,
}

static DISPLAY_STREAMS: Mutex<Vec<DisplayStream>> = Mutex::new(Vec::new());

impl DisplayCapture {
    pub(crate) fn track(self, stream: &Arc<SCStream>, display_id: u32, include_menu_bar: bool) {
        let mut streams = DISPLAY_STREAMS.lock().unwrap();
        streams.retain(|entry| entry.stream.strong_count() > 0);
        streams.push(DisplayStream {
            stream: Arc::downgrade(stream),
            display_id,
            include_menu_bar,
        });
    }
}

pub(crate) fn refresh_display_filters(pills: PillWindows) -> Result<()> {
    let mut streams = DISPLAY_STREAMS.lock().unwrap();
    streams.retain(|entry| entry.stream.strong_count() > 0);
    if streams.is_empty() {
        return Ok(());
    }
    let content = SCShareableContent::get()?;
    for entry in streams.iter() {
        if let Some(stream) = entry.stream.upgrade() {
            let filter = stream_filter(&content, entry.display_id, pills, entry.include_menu_bar)?;
            stream.update_content_filter(&filter)?;
        }
    }
    Ok(())
}

fn stream_filter(
    content: &SCShareableContent,
    id: u32,
    pills: PillWindows,
    include_menu_bar: bool,
) -> Result<SCContentFilter> {
    let display = content
        .displays()
        .into_iter()
        .find(|d| d.display_id() == id)
        .with_context(|| format!("display {id} unavailable"))?;
    let mut filter = super::display_filter(content, &display, pills, None)?;
    filter.set_include_menu_bar(include_menu_bar);
    Ok(filter)
}

impl FrameTarget {
    fn filter(self) -> Result<(SCContentFilter, Option<DisplayCapture>)> {
        match self {
            Self::Window(id) => {
                ensure!(
                    !crate::confirm_pill::is_pill(id),
                    "private confirmation window"
                );
                let window = SCShareableContent::get()?
                    .windows()
                    .into_iter()
                    .find(|w| w.window_id() == id)
                    .with_context(|| format!("window {id} unavailable"))?;
                Ok((SCContentFilter::create().with_window(&window).build(), None))
            }
            Self::Display(id) => {
                let guard = DisplayCapture::begin();
                let filter = stream_filter(&SCShareableContent::get()?, id, guard.windows(), true)?;
                Ok((filter, Some(guard)))
            }
        }
    }

    pub fn bounds(self) -> Result<WindowBounds> {
        match self {
            Self::Window(id) => {
                window_bounds_by_id(id).with_context(|| format!("window {id} closed"))
            }
            Self::Display(id) => {
                let r = CGDisplay::new(id).bounds();
                Ok(WindowBounds {
                    x: r.origin.x,
                    y: r.origin.y,
                    width: r.size.width,
                    height: r.size.height,
                })
            }
        }
    }
}

fn dimensions(bounds: &WindowBounds) -> Result<(u32, u32)> {
    Ok((
        rounded_pixel_dim(bounds.width, "width")?,
        rounded_pixel_dim(bounds.height, "height")?,
    ))
}

fn run(
    target: FrameTarget,
    frames: &watch::Sender<Latest>,
    runtime: tokio::runtime::Handle,
) -> Result<()> {
    super::refuse_without_direct_capture_consent()?;
    let (filter, guard) = target.filter()?;
    let mut size = dimensions(&target.bounds()?)?;
    let config = |(w, h)| {
        window_capture_config(w, h, None)
            .with_includes_child_windows(false)
            .with_fps(10)
    };
    let (tx, mut samples) = watch::channel(None);
    let (stop, mut stopped) = watch::channel(None);
    let delegate = StreamCallbacks::new().on_error(move |error| {
        stop.send_replace(Some(error.to_string()));
    });
    let mut stream = SCStream::new_with_delegate(&filter, &config(size), delegate);
    stream
        .add_output_handler(
            move |sample: CMSampleBuffer, _| {
                // The Swift bridge can miss the status attachment on a valid BGRA sample.
                if sample.frame_status().is_some_and(|s| !s.has_content()) {
                    return;
                }
                if let Some(image) = sample.image_buffer() {
                    tx.send_replace(Some((Instant::now(), image, sample.scale_factor())));
                }
            },
            SCStreamOutputType::Screen,
        )
        .context("cannot attach screen output")?;
    stream.start_capture()?;
    let stream = Arc::new(stream);
    if let (Some(guard), FrameTarget::Display(id)) = (guard, target) {
        guard.track(&stream, id, filter.include_menu_bar());
    }
    let mut gate = FrameGate::default();
    let result = runtime.block_on(async {
        loop {
            tokio::select! {
                biased;
                _ = frames.closed() => return Ok(()),
                error = stopped.changed() => {
                    error?;
                    anyhow::bail!("SCStream stopped: {}", stopped.borrow().as_deref().unwrap())
                }
                ready = samples.changed() => ready?,
            }
            let (timestamp, image, scale) = samples.borrow_and_update().clone().unwrap();
            let bounds = target.bounds()?;
            let current = dimensions(&bounds)?;
            if size != current {
                size = current;
                stream.update_configuration(&config(size))?;
                continue;
            }
            let geometry = FrameGeometry {
                bounds,
                display_scale: scale.unwrap_or_else(|| f64::from(filter.point_pixel_scale())),
            };
            let pixels = image
                .lock_read_only()
                .map_err(|e| anyhow!("CVPixelBuffer lock: {e}"))?;
            if (pixels.width(), pixels.height()) != (size.0 as usize, size.1 as usize) {
                continue;
            }
            if let Some(frame) = gate.feed(
                geometry,
                timestamp,
                pixels.as_slice(),
                pixels.bytes_per_row(),
            ) {
                if frames.send(Ok(Some(Arc::new(frame)))).is_err() {
                    return Ok(());
                }
            }
        }
    });
    if let Err(error) = stream.stop_capture() {
        tracing::warn!(%error, "SCStream stop failed");
    }
    result
}

#[derive(Default)]
struct FrameGate {
    seq: u64,
    geometry: Option<FrameGeometry>,
    luma: Vec<u8>,
}

impl FrameGate {
    fn feed(
        &mut self,
        geometry: FrameGeometry,
        timestamp: Instant,
        bgra: &[u8],
        stride: usize,
    ) -> Option<Frame> {
        let width = geometry.bounds.width.round() as u32;
        let height = geometry.bounds.height.round() as u32;
        let (dx, dy) = (width.div_ceil(256), height.div_ceil(160));
        let reset = self.geometry.as_ref() != Some(&geometry);
        if reset {
            self.luma
                .resize((width.div_ceil(dx) * height.div_ceil(dy)) as usize, 0);
        }
        let (mut left, mut top, mut right, mut bottom) = (width, height, 0, 0);
        let mut cells = self.luma.iter_mut();
        for y in (0..height).step_by(dy as usize) {
            let row = (y + dy / 2).min(height - 1) as usize * stride;
            for x in (0..width).step_by(dx as usize) {
                let i = row + (x + dx / 2).min(width - 1) as usize * 4;
                let luma = ((29 * u16::from(bgra[i])
                    + 150 * u16::from(bgra[i + 1])
                    + 77 * u16::from(bgra[i + 2]))
                    >> 8) as u8;
                let cell = cells.next().unwrap();
                if reset || cell.abs_diff(luma) > 6 {
                    *cell = luma;
                    left = left.min(x);
                    top = top.min(y);
                    right = right.max(x + dx);
                    bottom = bottom.max(y + dy);
                }
            }
        }
        if right == 0 {
            return None;
        }
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for row in bgra.chunks_exact(stride).take(height as usize) {
            rgba.extend_from_slice(&row[..width as usize * 4]);
        }
        for pixel in rgba.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
        super::unpremultiply_rgba(&mut rgba);
        self.seq += 1;
        self.geometry = Some(geometry.clone());
        Some(Frame {
            seq: self.seq,
            timestamp,
            geometry,
            changed_rect: [left, top, right.min(width) - left, bottom.min(height) - top],
            image: RgbaFrame {
                width,
                height,
                rgba,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn geometry() -> FrameGeometry {
        FrameGeometry {
            bounds: WindowBounds {
                x: -800.0,
                y: 120.0,
                width: 3.0,
                height: 2.0,
            },
            display_scale: 2.0,
        }
    }

    #[test]
    fn changes_are_local_and_include_geometry_changes() {
        let mut gate = FrameGate::default();
        let mut pixels = [0u8; 32];
        let now = Instant::now();
        let first = gate.feed(geometry(), now, &pixels, 16).unwrap();
        assert_eq!((first.seq, first.changed_rect), (1, [0, 0, 3, 2]));
        pixels[12] = 255;
        pixels[25] = 4;
        assert!(gate.feed(geometry(), now, &pixels, 16).is_none());
        pixels[25] = 255;
        let next = gate.feed(geometry(), now, &pixels, 16).unwrap();
        assert_eq!((next.seq, next.changed_rect), (2, [2, 1, 1, 1]));
        assert!(gate.feed(geometry(), now, &pixels, 16).is_none());
        let mut moved = geometry();
        moved.bounds.x += 20.0;
        assert_eq!(
            gate.feed(moved, now, &pixels, 16).unwrap().changed_rect,
            [0, 0, 3, 2]
        );
    }

    #[test]
    fn retina_points_and_crops_ignore_padding_and_preserve_rgba() {
        let mut pixels = [0u8; 32];
        pixels[4..8].copy_from_slice(&[1, 2, 3, 255]);
        pixels[20..24].copy_from_slice(&[4, 5, 6, 255]);
        let frame = FrameGate::default()
            .feed(geometry(), Instant::now(), &pixels, 16)
            .unwrap();
        assert_eq!(
            frame.geometry.screen_point([1.0, 1.0]).unwrap(),
            [-799.0, 121.0]
        );
        assert!(frame.geometry.screen_point([3.0, 0.0]).is_err());
        let crop = frame.inspect([1, 0, 1, 2]).unwrap();
        assert_eq!((crop.width, crop.height), (1, 2));
        assert_eq!(crop.rgba, [3, 2, 1, 255, 6, 5, 4, 255]);
        assert!(frame.inspect([2, 1, 2, 1]).is_err());
        assert!(frame.inspect([u32::MAX, 0, 2, 1]).is_err());
    }
}
