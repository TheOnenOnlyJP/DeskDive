//! The image lane. At most a few small crops or one encoded frame wait here.
//! A full capture is never queued, so a slow disk cannot retain 28 MB frames.
use std::collections::VecDeque;

use base64::{Engine, engine::general_purpose::STANDARD};
use image::{RgbImage, RgbaImage, codecs::jpeg::JpegEncoder};

use super::*;
use crate::desktop::Observation;

const CROP: (u32, u32) = (960, 640);
const CROP_QUALITY: u8 = 92;

/// The capture behind an encoded image.
#[derive(Clone, Copy)]
pub(crate) struct FrameRef {
    pub observation_id: u64,
    pub bounds: Rect,
    pub captured_at: Instant,
    pub denied: bool,
}

impl FrameRef {
    pub(crate) fn new(recorder: &Recorder, frame: &Observation) -> Self {
        Self {
            observation_id: frame.observation_id,
            bounds: frame.bounds,
            captured_at: frame.captured_at,
            denied: recorder.denies_window(frame.active_window.as_ref()),
        }
    }
}

/// An image exactly as it is sent to the Brain.
pub(crate) struct WireImage<'a> {
    pub base64: &'a str,
    pub size: (u32, u32),
    pub source: (u32, u32),
    pub resize_passes: u32,
    pub jpeg_bytes: usize,
    pub media_resolution: Option<&'a str>,
    pub view: &'static str,
    pub frame: Option<FrameRef>,
    pub generation: u64,
    pub turn: u64,
    /// Captures that were replaced by a newer one before their upload.
    pub superseded: u32,
}

/// The last image that the Brain received.
pub(super) struct Sent {
    pub id: u64,
    size: (u32, u32),
    frame: FrameRef,
}

impl Sent {
    pub fn locate(&self, rect: Rect) -> Option<Value> {
        let bounds = self.frame.bounds;
        let visible = rect.intersection(bounds)?;
        let axis = |start: i32, origin: i32, length: u32, size: u32, pixels: u32| {
            let scale = f64::from(pixels) / f64::from(size.max(1));
            (
                round(f64::from(start.abs_diff(origin)) * scale),
                round(f64::from(length) * scale),
            )
        };
        let (x, width) = axis(
            visible.x,
            bounds.x,
            visible.width,
            bounds.width,
            self.size.0,
        );
        let (y, height) = axis(
            visible.y,
            bounds.y,
            visible.height,
            bounds.height,
            self.size.1,
        );
        Some(json!({
            "x": x, "y": y, "width": width, "height": height, "wire_event": self.id,
        }))
    }
}

/// A password field was found on the screen that these frames show.
#[derive(Clone, Copy)]
pub(super) struct Redaction {
    /// Frames before this event.
    before: u64,
    /// The visible frame, which can come from an earlier turn.
    last: Option<u64>,
    turn: u64,
}

impl Redaction {
    fn covers(&self, id: u64, turn: u64) -> bool {
        id < self.before && (turn == self.turn || Some(id) == self.last)
    }
}

pub(super) enum Job {
    Wire {
        id: u64,
        turn: u64,
        area: Option<Rect>,
        base64: String,
    },
    Crops(Vec<(String, Rect, RgbaImage)>),
    /// Wake the writer to apply a redaction.
    Nudge,
    Flush(SyncSender<()>),
}

fn wire_name(id: u64) -> String {
    format!("{id:08}-wire.jpg")
}

/// A native crop around `center`, its desktop rectangle, and black boxes over
/// protected fields. The capture itself is not retained.
pub(super) fn crop(
    frame: &Observation,
    center: (i32, i32),
    protected: &[Rect],
) -> Option<(Rect, RgbaImage)> {
    let bounds = frame.bounds;
    let (width, height) = frame.frame.dimensions();
    if width == 0 || height == 0 || !bounds.contains(center.0, center.1) {
        return None;
    }
    let scale = (
        f64::from(width) / f64::from(bounds.width),
        f64::from(height) / f64::from(bounds.height),
    );
    let size = (CROP.0.min(width), CROP.1.min(height));
    let start = |at: i32, origin: i32, scale: f64, size: u32, whole: u32| {
        let middle = (f64::from(at.abs_diff(origin)) * scale) as u32;
        middle.saturating_sub(size / 2).min(whole - size)
    };
    let left = start(center.0, bounds.x, scale.0, size.0, width);
    let top = start(center.1, bounds.y, scale.1, size.1, height);
    let mut pixels = Vec::with_capacity(size.0 as usize * size.1 as usize * 4);
    let raw = frame.frame.as_raw();
    for row in top..top + size.1 {
        let from = (row as usize * width as usize + left as usize) * 4;
        pixels.extend_from_slice(&raw[from..from + size.0 as usize * 4]);
    }
    let mut image = RgbaImage::from_raw(size.0, size.1, pixels)?;
    for rect in protected {
        // Two extra pixels cover rounding and an antialiased edge.
        let edge = |at: i64, origin: i32, scale: f64, offset: u32, limit: u32, extra: f64| {
            let at = (at - i64::from(origin)) as f64 * scale + extra - f64::from(offset);
            at.clamp(0., f64::from(limit)) as u32
        };
        let (x, y) = (i64::from(rect.x), i64::from(rect.y));
        let (r, b) = (x + i64::from(rect.width), y + i64::from(rect.height));
        for py in edge(y, bounds.y, scale.1, top, size.1, -2.)
            ..edge(b, bounds.y, scale.1, top, size.1, 2.)
        {
            for px in edge(x, bounds.x, scale.0, left, size.0, -2.)
                ..edge(r, bounds.x, scale.0, left, size.0, 2.)
            {
                image.put_pixel(px, py, image::Rgba([0, 0, 0, 255]));
            }
        }
    }
    let area = Rect {
        x: bounds.x + (f64::from(left) / scale.0).round() as i32,
        y: bounds.y + (f64::from(top) / scale.1).round() as i32,
        width: ((f64::from(size.0) / scale.0).round() as u32).max(1),
        height: ((f64::from(size.1) / scale.1).round() as u32).max(1),
    };
    Some((area, image))
}

impl Recorder {
    /// Why no image may be saved right now.
    pub(super) fn images_off(&self) -> Option<&'static str> {
        let inner = &self.inner;
        if !inner.settings.save_images {
            Some("save_images_off")
        } else if inner.full.load(Ordering::Relaxed) {
            Some("disk_limit")
        } else {
            None
        }
    }

    pub(super) fn has_room(&self) -> bool {
        // The queue plus the image that is being written.
        self.inner.pending_images.load(Ordering::Relaxed) <= IMAGE_QUEUE
    }

    pub(super) fn send_image(&self, job: Job) -> bool {
        let inner = &self.inner;
        inner.pending_images.fetch_add(1, Ordering::Relaxed);
        if self.images.try_send(job).is_ok() {
            return true;
        }
        inner.pending_images.fetch_sub(1, Ordering::Relaxed);
        self.image_dropped();
        false
    }

    pub(super) fn image_dropped(&self) {
        self.inner.dropped_images.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn wire_image(&self, wire: &WireImage<'_>) {
        let id = self.next_id();
        let mut omitted = self.images_off();
        if omitted.is_none() {
            omitted = if self.inner.password.load(Ordering::Relaxed) {
                Some("password_field")
            } else if wire.frame.is_some_and(|frame| frame.denied) {
                Some("denylist")
            } else {
                None
            };
        }
        if omitted.is_none()
            && !(self.has_room()
                && self.send_image(Job::Wire {
                    id,
                    turn: wire.turn,
                    area: wire.frame.map(|frame| frame.bounds),
                    base64: wire.base64.into(),
                }))
        {
            omitted = Some("queue_full");
        }
        let bounds = wire.frame.map(|frame| frame.bounds);
        let body = json!({
            "observation_id": wire.frame.map(|frame| frame.observation_id),
            "view": wire.view,
            "width": wire.size.0,
            "height": wire.size.1,
            "source_width": wire.source.0,
            "source_height": wire.source.1,
            "source_bounds": bounds,
            "scale": bounds.map(|b| f64::from(wire.size.0) / f64::from(b.width.max(1))),
            "resize_passes": wire.resize_passes,
            "jpeg_bytes": wire.jpeg_bytes,
            "base64_bytes": wire.base64.len(),
            "media_resolution": wire.media_resolution,
            "frame_age_ms": wire.frame.map(|frame| ms(frame.captured_at.elapsed())),
            "superseded": wire.superseded,
            "generation": wire.generation,
            "turn": wire.turn,
            "file": omitted.is_none().then(|| wire_name(id)),
            "file_omitted": omitted,
        });
        if let Some(frame) = wire.frame {
            lock(&self.inner.shared).wire = Some(Sent {
                id,
                size: wire.size,
                frame,
            });
        }
        self.push(id, "wire_image", Body::Now(body));
    }

    /// How old the Brain's view is when it decides.
    pub(crate) fn wire_age(&self) -> Option<(u64, f64)> {
        let shared = lock(&self.inner.shared);
        let sent = shared.wire.as_ref()?;
        Some((sent.id, ms(sent.frame.captured_at.elapsed())))
    }

    /// Stop saving frames while a password field is visible, and withdraw the
    /// ones that the current turn already saved.
    pub(super) fn password_fields(&self, visible: bool, turn: Option<u64>) {
        self.inner.password.store(visible, Ordering::Relaxed);
        if !visible || !self.inner.settings.save_images {
            return;
        }
        let last = lock(&self.inner.shared).wire.as_ref().map(|sent| sent.id);
        let mut redactions = lock(&self.inner.redactions);
        if redactions.len() == 8 {
            redactions.remove(0);
        }
        redactions.push(Redaction {
            before: self.inner.ids.load(Ordering::Relaxed),
            last,
            // No turn is numbered 0.
            turn: turn.unwrap_or(0),
        });
        drop(redactions);
        // A full queue means that the writer is awake and will look again.
        self.inner.pending_images.fetch_add(1, Ordering::Relaxed);
        if self.images.try_send(Job::Nudge).is_err() {
            self.inner.pending_images.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

fn save(inner: &Inner, name: &str, bytes: &[u8]) -> io::Result<()> {
    let path = inner.dir.join(FRAMES).join(name);
    store::private_file(OpenOptions::new().write(true).create_new(true))
        .open(path)?
        .write_all(bytes)?;
    inner.bytes.fetch_add(bytes.len() as u64, Ordering::Relaxed);
    Ok(())
}

fn encode(image: &RgbaImage) -> Option<Vec<u8>> {
    let rgb = image
        .as_raw()
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|px| [px[0], px[1], px[2]])
        .collect();
    let rgb = RgbImage::from_raw(image.width(), image.height(), rgb)?;
    let mut bytes = Vec::new();
    JpegEncoder::new_with_quality(&mut bytes, CROP_QUALITY)
        .encode_image(&rgb)
        .ok()?;
    Some(bytes)
}

fn handle(inner: &Inner, job: Job, written: &mut VecDeque<(u64, u64)>) -> io::Result<()> {
    match job {
        Job::Wire {
            id,
            turn,
            area,
            base64,
        } => {
            let hidden = lock(&inner.redactions).iter().any(|r| r.covers(id, turn))
                || area.is_some_and(|area| privacy::visible_denied(&inner.denylist, area));
            if hidden {
                return Ok(());
            }
            let bytes = STANDARD.decode(base64).map_err(io::Error::other)?;
            save(inner, &wire_name(id), &bytes)?;
            if written.len() == 64 {
                written.pop_front();
            }
            written.push_back((id, turn));
        }
        Job::Crops(crops) => {
            for (name, area, image) in crops {
                if privacy::visible_denied(&inner.denylist, area) {
                    continue;
                }
                let bytes = encode(&image).ok_or_else(|| io::Error::other("Cannot encode crop"))?;
                save(inner, &name, &bytes)?;
            }
        }
        Job::Nudge => {}
        Job::Flush(done) => {
            let _ = done.try_send(());
        }
    }
    Ok(())
}

fn prune(inner: &Inner) {
    let limits = store::Limits {
        max_bytes: inner.settings.max_bytes,
        retention: Duration::from_secs(u64::from(inner.settings.retention_days) * 86_400),
    };
    let flags = lock(&inner.flags).clone();
    match store::prune(&inner.dir, &limits, &flags, SystemTime::now()) {
        Ok(bytes) => inner
            .full
            .store(bytes > limits.max_bytes, Ordering::Relaxed),
        Err(error) => tracing::warn!(%error, "Cannot prune flight sessions"),
    }
}

pub(super) fn write(inner: &Inner, jobs: &Receiver<Job>) {
    lower_priority();
    prune(inner);
    let mut pruned = inner.bytes.load(Ordering::Relaxed);
    let mut written = VecDeque::new();
    loop {
        // Events alone can also fill the disk.
        let job = match jobs.recv_timeout(Duration::from_secs(60)) {
            Ok(job) => Some(job),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        if let Some(job) = job {
            if let Err(error) = handle(inner, job, &mut written) {
                tracing::debug!(%error, "Flight image not saved");
            }
            inner.pending_images.fetch_sub(1, Ordering::Relaxed);
        }
        let redactions = lock(&inner.redactions).clone();
        written.retain(|&(id, turn)| {
            let hidden = redactions.iter().any(|r| r.covers(id, turn));
            if hidden {
                let _ = fs::remove_file(inner.dir.join(FRAMES).join(wire_name(id)));
            }
            !hidden
        });
        let bytes = inner.bytes.load(Ordering::Relaxed);
        if bytes - pruned >= PRUNE_STEP.min(inner.settings.max_bytes / 4) {
            prune(inner);
            pruned = bytes;
        }
    }
}
