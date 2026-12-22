//! Native drivers speak physical pixels. This module owns observation identity,
//! serialization of primitives, and the lifetime of synthetic inputs.

use std::{
    collections::VecDeque,
    sync::{
        Mutex,
        atomic::{AtomicI32, AtomicU64, Ordering},
    },
    time::Duration,
};

use super::*;
use crate::{control::ActionPacing, flight};

// Scope the observer to this action future, including its intermediate glide samples.
tokio::task_local! {
    // Trajectory rows already carry their own deadlines and interpolation.
    static SAMPLED: ();
    static MOTION: Box<dyn Fn((i32, i32)) + Send + Sync>;
}

impl dyn DesktopBackend {
    pub(crate) async fn with_sample_timing<T>(playback: impl Future<Output = T>) -> T {
        SAMPLED.scope((), playback).await
    }

    pub(crate) async fn with_motion_feedback<T>(
        send: impl Fn((i32, i32)) + Send + Sync + 'static,
        action: impl Future<Output = T>,
    ) -> T {
        MOTION.scope(Box::new(send), action).await
    }
}

const HISTORY_LEN: usize = 16;
/// A smaller active window is a tooltip or a helper, not the application.
const MIN_WINDOW: u32 = 64;
/// Maximum RGBA allocation retained by one backend, excluding caller-owned frames.
pub const FRAME_HISTORY_BYTES: usize = 64 * 1024 * 1024;

struct Slot {
    meta: ObservationMeta,
    frame: Option<Arc<RgbaImage>>,
    active_window: Option<WindowInfo>,
    pointer: Option<PointerState>,
}

pub(super) trait Driver: Clone + Send + Sync + 'static {
    fn core(&self) -> &DesktopCore;
    fn monitors(&self) -> Result<Vec<MonitorInfo>, DesktopError>;
    fn capture(&self, bounds: Rect) -> Result<RgbaImage, DesktopError>;
    fn active_window(&self) -> Result<Option<WindowInfo>, DesktopError>;
    fn pointer(&self) -> Result<Option<(i32, i32, bool, bool)>, DesktopError>;
    fn move_to(&self, x: i32, y: i32) -> Result<(), DesktopError>;
    fn button(&self, button: MouseButton, pressed: bool) -> Result<(), DesktopError>;
    fn button_at(
        &self,
        button: MouseButton,
        pressed: bool,
        _point: (i32, i32),
    ) -> Result<(), DesktopError> {
        self.button(button, pressed)
    }
    fn click_count(&self, _count: u8) {}
    /// What a press would hit right now. Diagnostics only.
    fn under_pointer(&self) -> Option<flight::PointerTruth> {
        None
    }
    fn wheel(&self, delta: i32) -> Result<(), DesktopError>;
    fn before_key_down(
        &self,
        _key: &str,
        _held: &[String],
        _token: &CancellationToken,
        _interrupted: &CancellationToken,
    ) -> impl Future<Output = Result<(), DesktopError>> + Send {
        async { Ok(()) }
    }
    fn key(&self, key: &str, pressed: bool) -> Result<(), DesktopError>;
    fn paste_chord(&self) -> Vec<String> {
        ctrl_v()
    }
    /// A layout-dependent key can leave modifiers down if rollback also fails.
    fn key_needs_release(&self, _key: &str) -> bool {
        false
    }
    fn type_text(&self, text: &str) -> impl Future<Output = Result<(), DesktopError>> + Send;
    fn input_events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>>;
    fn review_scroll_owner(&self, _event: &InputEvent) -> Option<u64> {
        None
    }
    fn text_entry_evidence(
        &self,
    ) -> impl Future<Output = Result<TextEntryEvidence, DesktopError>> + Send {
        async { Ok(TextEntryEvidence::Unavailable) }
    }
    fn caps(&self) -> Capabilities;
    fn capture_backend(&self) -> Option<&'static str> {
        None
    }
    fn list_windows(
        &self,
    ) -> impl Future<Output = Result<Option<Vec<FocusCandidate>>, DesktopError>> + Send {
        async { Ok(None) }
    }
    fn focus_window_by_id(
        &self,
        _id: &str,
    ) -> impl Future<Output = Result<bool, DesktopError>> + Send {
        async { Ok(false) }
    }
    fn record(&self, _primitive: Primitive) {}
}

pub(super) async fn type_chars(
    text: &str,
    mut send: impl FnMut(char) -> Result<(), DesktopError>,
) -> Result<(), DesktopError> {
    for ch in text.chars() {
        send(ch)?;
        tokio::task::yield_now().await;
    }
    Ok(())
}

#[derive(Default)]
pub(super) struct DesktopCore {
    history: Mutex<VecDeque<Slot>>,
    sequence: AtomicU64,
    actions: tokio::sync::Mutex<()>,
    interrupt: Mutex<CancellationToken>,
    held: Mutex<Vec<Held>>,
    scroll: AtomicI32,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Held {
    Button(MouseButton),
    Key(String),
}

impl Held {
    fn send(&self, driver: &impl Driver, down: bool) -> Result<(), DesktopError> {
        match self {
            Self::Button(b) => driver.button(*b, down),
            Self::Key(k) => driver.key(k, down),
        }
    }
}

impl DesktopCore {
    pub(super) fn wheel(&self, delta: i32) {
        self.scroll.fetch_add(delta, Ordering::Relaxed);
    }

    pub(super) fn observations(&self) -> Vec<Observation> {
        self.history
            .lock()
            .unwrap()
            .iter()
            .filter_map(|slot| {
                Some(Observation {
                    observation_id: slot.meta.observation_id,
                    captured_at: slot.meta.captured_at,
                    bounds: slot.meta.bounds,
                    frame: slot.frame.clone()?,
                    monitors: slot.meta.monitors.clone(),
                    active_window: slot.active_window.clone(),
                    pointer: slot.pointer,
                })
            })
            .collect()
    }

    pub(super) fn metadata(&self) -> Vec<ObservationMeta> {
        self.history
            .lock()
            .unwrap()
            .iter()
            .map(|slot| slot.meta.clone())
            .collect()
    }

    pub(super) fn held(&self) -> Vec<Held> {
        self.held.lock().unwrap().clone()
    }

    fn release(&self, driver: &impl Driver) -> Result<(), DesktopError> {
        let mut held = self.held.lock().unwrap();
        let mut error = None;
        // Release in reverse press order. A failed release must not strand the
        // other inputs, and stays tracked for a subsequent release attempt.
        for i in (0..held.len()).rev() {
            match held[i].send(driver, false) {
                Ok(()) => {
                    held.remove(i);
                }
                Err(e) => error = Some(e),
            }
        }
        driver.click_count(0);
        error.map_or(Ok(()), Err)
    }

    fn resolve(&self, id: u64, monitors: &[MonitorInfo]) -> Result<Rect, DesktopError> {
        let mut history = self.history.lock().unwrap();
        history.retain(|o| o.meta.monitors == monitors);
        history
            .iter()
            .find(|o| o.meta.observation_id == id)
            .map(|o| o.meta.bounds)
            .ok_or(DesktopError::StaleObservation(id))
    }
}

fn observe(driver: &impl Driver, request: CaptureRequest) -> Result<Observation, DesktopError> {
    observe_inner(driver, request, true)
}

fn observe_inner(
    driver: &impl Driver,
    request: CaptureRequest,
    publish: bool,
) -> Result<Observation, DesktopError> {
    let monitors = driver.monitors()?;
    let mut bounds =
        CoordinateMapper::new(monitors.clone())?.bounds(request.monitor_id.as_deref())?;
    if request.active_window_only
        && let Some(window) = driver.active_window()?.and_then(|window| window.bounds)
        && let Some(visible) = window.intersection(bounds)
        && visible.width >= MIN_WINDOW
        && visible.height >= MIN_WINDOW
    {
        bounds = visible;
    }
    let (w, h) = request.max_size.unwrap_or((bounds.width, bounds.height));
    if w == 0 || h == 0 {
        return Err(DesktopError::InvalidInput(format!("max_size {w}x{h}")));
    }

    let frame = driver.capture(bounds)?;
    let captured_at = Instant::now();
    let active_window = driver.active_window()?;
    if frame.dimensions() != (bounds.width, bounds.height) || monitors != driver.monitors()? {
        return Err(DesktopError::Backend("capture geometry".into()));
    }
    let pointer = driver.pointer()?.and_then(|(x, y, left, right)| {
        Some(PointerState {
            point: NormPoint::from_pixel(bounds, x, y).ok()?,
            left,
            right,
            scroll: if publish {
                driver.core().scroll.swap(0, Ordering::Relaxed)
            } else {
                driver.core().scroll.load(Ordering::Relaxed)
            },
        })
    });
    let frame = if frame.width() > w || frame.height() > h {
        let scale =
            (f64::from(w) / f64::from(frame.width())).min(f64::from(h) / f64::from(frame.height()));
        let scaled = |n| (f64::from(n) * scale).round().max(1.0) as u32;
        image::imageops::resize(
            &frame,
            scaled(frame.width()),
            scaled(frame.height()),
            image::imageops::FilterType::Triangle,
        )
    } else {
        frame
    };
    if !publish {
        return Ok(Observation {
            observation_id: 0,
            captured_at,
            bounds,
            frame: Arc::new(frame),
            monitors,
            active_window,
            pointer,
        });
    }
    let core = driver.core();
    let mut history = core.history.lock().unwrap();
    let obs = Observation {
        observation_id: core.sequence.fetch_add(1, Ordering::Relaxed) + 1,
        captured_at,
        bounds,
        frame: Arc::new(frame),
        monitors,
        active_window,
        pointer,
    };
    history.retain(|o| o.meta.monitors == obs.monitors);
    if history.len() == HISTORY_LEN {
        history.pop_front();
    }
    // Reserve the new allocation first. Count Vec capacity, including any
    // unused space in native buffers, and drop old Arcs before insertion.
    let bytes = obs.frame.as_raw().capacity();
    let cache = bytes <= FRAME_HISTORY_BYTES;
    let mut free = if cache {
        FRAME_HISTORY_BYTES - bytes
    } else {
        FRAME_HISTORY_BYTES
    };
    for slot in history.iter_mut().rev() {
        if let Some(frame) = &slot.frame {
            if let Some(left) = free.checked_sub(frame.as_raw().capacity()) {
                free = left;
            } else {
                slot.frame = None;
                free = 0;
            }
        }
    }
    history.push_back(Slot {
        meta: ObservationMeta {
            observation_id: obs.observation_id,
            captured_at,
            bounds,
            frame_size: obs.frame.dimensions(),
            monitor_id: request.monitor_id,
            monitors: obs.monitors.clone(),
        },
        frame: cache.then(|| obs.frame.clone()),
        active_window: obs.active_window.clone(),
        pointer: obs.pointer,
    });
    Ok(obs)
}

/// Drop runs on task abort too, including while a drag is asleep between samples.
struct Action<'a, D: Driver> {
    driver: &'a D,
    token: CancellationToken,
    interrupted: CancellationToken,
    armed: bool,
    pacing: ActionPacing,
}

impl<D: Driver> Drop for Action<'_, D> {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.driver.core().release(self.driver);
        }
    }
}

impl<D: Driver> Action<'_, D> {
    fn check(&self) -> Result<(), DesktopError> {
        if self.token.is_cancelled() || self.interrupted.is_cancelled() {
            Err(DesktopError::Cancelled)
        } else {
            Ok(())
        }
    }

    fn set(&self, input: Held, pressed: bool) -> Result<(), DesktopError> {
        self.set_at(input, pressed, None)
    }

    fn set_at(
        &self,
        input: Held,
        pressed: bool,
        point: Option<(i32, i32)>,
    ) -> Result<(), DesktopError> {
        let send = || match (&input, point) {
            (Held::Button(button), Some(point)) => self.driver.button_at(*button, pressed, point),
            _ => input.send(self.driver, pressed),
        };
        let mut held = self.driver.core().held.lock().unwrap();
        self.check()?;
        if pressed {
            if held.contains(&input) {
                return Err(DesktopError::InvalidInput(format!("duplicate {input:?}")));
            }
            let result = send();
            if result.is_ok()
                || matches!(&input, Held::Key(key) if self.driver.key_needs_release(key))
            {
                held.push(input);
            }
            result?;
        } else {
            send()?;
            held.retain(|v| v != &input);
        }
        Ok(())
    }

    /// Compare the intended pixel with the real one. This never changes a click.
    fn verify_aim(&self, requested: Option<(i32, i32)>) {
        if let Some(attempt) = flight::current() {
            attempt.before_press(requested, self.driver.under_pointer());
        }
    }

    fn resolve_current(&self, id: u64) -> Result<Rect, DesktopError> {
        self.driver.core().resolve(id, &self.driver.monitors()?)
    }

    fn motion(&self, point: (i32, i32)) -> Result<(), DesktopError> {
        self.check()?;
        self.driver.move_to(point.0, point.1)?;
        crate::models::motor::telemetry::record_first_motion();
        let _ = MOTION.try_with(|send| send(point));
        Ok(())
    }

    async fn wait_until(&self, deadline: Instant) -> Result<(), DesktopError> {
        tokio::select! {
            biased;
            _ = self.token.cancelled() => Err(DesktopError::Cancelled),
            _ = self.interrupted.cancelled() => Err(DesktopError::Cancelled),
            _ = tokio::time::sleep_until(deadline) => Ok(()),
        }
    }

    async fn glide_to(
        &self,
        id: u64,
        target: (i32, i32),
        monitors: &[MonitorInfo],
    ) -> Result<(), DesktopError> {
        let Some((x, y, ..)) = self.driver.pointer()? else {
            return self.motion(target);
        };
        if (x, y) == target {
            return Ok(());
        }
        let dx = f64::from(target.0) - f64::from(x);
        let dy = f64::from(target.1) - f64::from(y);
        if dx.hypot(dy) <= 3.0 {
            return self.motion(target);
        }
        self.travel(id, (x, y), target, monitors).await
    }

    async fn travel(
        &self,
        id: u64,
        from: (i32, i32),
        to: (i32, i32),
        monitors: &[MonitorInfo],
    ) -> Result<(), DesktopError> {
        if from == to {
            return Ok(());
        }
        let dx = f64::from(to.0) - f64::from(from.0);
        let dy = f64::from(to.1) - f64::from(from.1);
        let duration_ms = (90.0 + 0.20 * dx.hypot(dy)).clamp(90.0, 220.0).round() as u64;
        let duration_ms = match self.pacing {
            ActionPacing::Calm => duration_ms * 3 / 2,
            ActionPacing::Standard => duration_ms,
            ActionPacing::Fast => duration_ms / 3,
        };
        let steps = (duration_ms * 60).div_ceil(1000).max(1);
        let started = Instant::now();
        let mut last = from;
        for i in 1..=steps {
            // Anchor every sample to the start so a slow backend never accumulates delay.
            let nanos = u128::from(duration_ms) * 1_000_000 * u128::from(i) / u128::from(steps);
            let deadline = started + Duration::from_nanos(nanos as u64);
            if i < steps && Instant::now() > deadline {
                continue;
            }
            self.wait_until(deadline).await?;
            if i == steps {
                break;
            }

            let t = i as f64 / steps as f64;
            let eased = match self.pacing {
                ActionPacing::Calm => t * t * (3.0 - 2.0 * t),
                ActionPacing::Standard | ActionPacing::Fast => 1.0 - (1.0 - t).powi(2),
            };
            let point = (
                (f64::from(from.0) + dx * eased).round() as i32,
                (f64::from(from.1) + dy * eased).round() as i32,
            );
            if point == last || point == to {
                continue;
            }
            if !monitors.is_empty() && !monitors.iter().any(|m| m.bounds.contains(point.0, point.1))
            {
                continue;
            }
            self.motion(point)?;
            last = point;
        }
        // The display layout may have changed while this action was asleep.
        self.resolve_current(id)?;
        self.motion(to)
    }

    async fn run(&self, id: u64, p: &Primitive) -> Result<(), DesktopError> {
        self.check()?;
        let monitors = self.driver.monitors()?;
        let bounds = self.driver.core().resolve(id, &monitors)?;
        let target_pixel = |point: NormPoint| {
            let (x, y) = point.to_pixel(bounds)?;
            if !monitors.iter().any(|monitor| monitor.bounds.contains(x, y)) {
                return Err(DesktopError::InvalidInput(
                    "Target outside active displays".into(),
                ));
            }
            Ok((x, y))
        };
        let sampled = SAMPLED.try_with(|_| ()).is_ok();
        match p {
            Primitive::Move { point } => {
                let target = target_pixel(*point)?;
                if sampled {
                    self.motion(target)?;
                } else {
                    self.glide_to(id, target, &monitors).await?;
                }
            }
            Primitive::Press { button } => {
                self.verify_aim(None);
                self.set(Held::Button(*button), true)?;
                flight::mark("down_ms");
            }
            Primitive::Release { button } => {
                self.set(Held::Button(*button), false)?;
                if let Some(attempt) = flight::current() {
                    attempt.released();
                }
            }
            Primitive::Click {
                point,
                button,
                count,
            } => {
                if *count == 0 {
                    return Err(DesktopError::InvalidInput("count=0".into()));
                }
                let target = target_pixel(*point)?;
                self.glide_to(id, target, &monitors).await?;
                flight::mark("travel_ms");
                tokio::task::yield_now().await;
                let (hover, hold) = match self.pacing {
                    ActionPacing::Calm => (300, 32),
                    ActionPacing::Standard => (24, 16),
                    ActionPacing::Fast => (4, 4),
                };
                let mut next_press = Instant::now() + Duration::from_millis(hover);
                for i in 1..=*count {
                    self.wait_until(next_press).await?;
                    self.resolve_current(id)?;
                    if self.pacing == ActionPacing::Calm
                        && !self.driver.pointer()?.is_some_and(|(x, y, ..)| {
                            f64::from(x.abs_diff(target.0)).hypot(f64::from(y.abs_diff(target.1)))
                                < 3.0
                        })
                    {
                        return Err(DesktopError::Cancelled);
                    }
                    self.verify_aim(Some(target));
                    self.driver.click_count(i);
                    self.set(Held::Button(*button), true)?;
                    let pressed = Instant::now();
                    if let Some(attempt) = flight::current() {
                        attempt.pressed();
                    }
                    next_press = pressed + Duration::from_millis(50);
                    self.wait_until(pressed + Duration::from_millis(hold))
                        .await?;
                    self.set(Held::Button(*button), false)?;
                    if let Some(attempt) = flight::current() {
                        attempt.released();
                    }
                }
                self.driver.click_count(0);
            }
            Primitive::Drag { from, to, button } => {
                let from = target_pixel(*from)?;
                let to = target_pixel(*to)?;
                self.glide_to(id, from, &monitors).await?;
                flight::mark("travel_ms");
                self.verify_aim(Some(from));
                self.set_at(Held::Button(*button), true, Some(from))?;
                flight::mark("down_ms");
                self.travel(id, from, to, &monitors).await?;
                self.set_at(Held::Button(*button), false, Some(to))?;
                if let Some(attempt) = flight::current() {
                    attempt.released();
                }
            }
            Primitive::Scroll { target, delta } => {
                let target = target_pixel(*target)?;
                if !sampled {
                    self.glide_to(id, target, &monitors).await?;
                }
                tokio::task::yield_now().await;
                self.check()?;
                self.resolve_current(id)?;
                for i in 0..delta.unsigned_abs() {
                    if i > 0 {
                        self.wait_until(Instant::now() + Duration::from_millis(12))
                            .await?;
                        self.resolve_current(id)?;
                    }
                    self.check()?;
                    self.driver.wheel(delta.signum())?;
                    self.driver.core().wheel(delta.signum());
                }
            }
            Primitive::Key { chord } => {
                if chord.is_empty() || chord.iter().any(String::is_empty) {
                    return Err(DesktopError::InvalidInput("chord".into()));
                }
                for (index, key) in chord.iter().enumerate() {
                    // Earlier keys can move focus. Probe outside the held-input lock.
                    self.driver
                        .before_key_down(key, &chord[..index], &self.token, &self.interrupted)
                        .await?;
                    self.set(Held::Key(key.clone()), true)?;
                    tokio::task::yield_now().await;
                }
                for key in chord.iter().rev() {
                    self.set(Held::Key(key.clone()), false)?;
                }
            }
            Primitive::Text(text) => {
                tokio::select! {
                    biased;
                    _ = self.token.cancelled() => return Err(DesktopError::Cancelled),
                    _ = self.interrupted.cancelled() => return Err(DesktopError::Cancelled),
                    result = self.driver.type_text(text) => result?,
                }
            }
        }
        self.check()
    }
}

impl<D: Driver> DesktopBackend for D {
    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        let driver = self.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || observe(&driver, request))
                .await
                .map_err(|e| DesktopError::Backend(e.to_string()))?
        })
    }

    fn observe_passive(
        &self,
        request: CaptureRequest,
    ) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        let driver = self.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || observe_inner(&driver, request, false))
                .await
                .map_err(|e| DesktopError::Backend(e.to_string()))?
        })
    }

    fn apply(
        &self,
        observation_id: u64,
        primitive: Primitive,
        token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        self.apply_paced(observation_id, primitive, ActionPacing::Standard, token)
    }

    fn apply_paced(
        &self,
        observation_id: u64,
        primitive: Primitive,
        pacing: ActionPacing,
        token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        let core = self.core();
        let interrupted = core.interrupt.lock().unwrap().clone();
        Box::pin(async move {
            let _serial = core.actions.lock().await;
            let started_at = Instant::now();
            let mut action = Action {
                driver: self,
                token,
                interrupted,
                armed: true,
                pacing,
            };
            let result = action.run(observation_id, &primitive).await;
            action.armed = false;
            if let Err(e) = result {
                core.release(self)?;
                return Err(e);
            }
            self.record(primitive);
            Ok(Receipt {
                observation_id,
                started_at,
                completed_at: Instant::now(),
            })
        })
    }

    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        self.input_events()
    }

    fn review_scroll_owner(&self, event: &InputEvent) -> Option<u64> {
        Driver::review_scroll_owner(self, event)
    }

    fn text_entry_evidence(&self) -> BoxFuture<'_, Result<TextEntryEvidence, DesktopError>> {
        Box::pin(Driver::text_entry_evidence(self))
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        Box::pin(async move {
            std::mem::take(&mut *self.core().interrupt.lock().unwrap()).cancel();
            self.core().release(self)
        })
    }

    fn capabilities(&self) -> Capabilities {
        self.caps()
    }

    fn paste_chord(&self) -> Vec<String> {
        Driver::paste_chord(self)
    }

    fn capture_backend(&self) -> Option<&'static str> {
        Driver::capture_backend(self)
    }

    fn list_windows(&self) -> BoxFuture<'_, Result<Option<Vec<FocusCandidate>>, DesktopError>> {
        Box::pin(Driver::list_windows(self))
    }

    fn focus_window_by_id(&self, id: &str) -> BoxFuture<'_, Result<bool, DesktopError>> {
        let id = id.to_owned();
        Box::pin(async move { Driver::focus_window_by_id(self, &id).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[derive(Clone, Default)]
    struct PartialPress {
        desktop: FakeDesktop,
        modifier_down: Arc<AtomicBool>,
        can_release: Arc<AtomicBool>,
    }

    impl Driver for PartialPress {
        fn core(&self) -> &DesktopCore {
            self.desktop.core()
        }
        fn monitors(&self) -> Result<Vec<MonitorInfo>, DesktopError> {
            self.desktop.monitors()
        }
        fn capture(&self, bounds: Rect) -> Result<RgbaImage, DesktopError> {
            self.desktop.capture(bounds)
        }
        fn active_window(&self) -> Result<Option<WindowInfo>, DesktopError> {
            Ok(None)
        }
        fn pointer(&self) -> Result<Option<(i32, i32, bool, bool)>, DesktopError> {
            Ok(None)
        }
        fn move_to(&self, _: i32, _: i32) -> Result<(), DesktopError> {
            unreachable!()
        }
        fn button(&self, _: MouseButton, _: bool) -> Result<(), DesktopError> {
            unreachable!()
        }
        fn wheel(&self, _: i32) -> Result<(), DesktopError> {
            unreachable!()
        }
        fn key(&self, key: &str, pressed: bool) -> Result<(), DesktopError> {
            assert_eq!(key, "!");
            if pressed {
                // Shift succeeded, then the symbol and the rollback both failed.
                self.modifier_down.store(true, Ordering::Relaxed);
            } else if self.can_release.load(Ordering::Relaxed) {
                assert!(
                    self.modifier_down.swap(false, Ordering::Relaxed),
                    "released twice"
                );
                return Ok(());
            }
            Err(DesktopError::Backend("partial chord".into()))
        }
        fn key_needs_release(&self, _: &str) -> bool {
            self.modifier_down.load(Ordering::Relaxed)
        }
        async fn type_text(&self, _: &str) -> Result<(), DesktopError> {
            unreachable!()
        }
        fn input_events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
            unreachable!()
        }
        fn caps(&self) -> Capabilities {
            self.desktop.caps()
        }
    }

    #[tokio::test]
    async fn release_all_retries_residual_strokes_after_a_failed_press_and_rollback() {
        let driver = PartialPress::default();
        let frame = driver.observe(CaptureRequest::default()).await.unwrap();
        let chord = Primitive::Key {
            chord: vec!["!".into()],
        };
        assert!(
            driver
                .apply(frame.observation_id, chord, CancellationToken::new())
                .await
                .is_err()
        );
        assert!(driver.modifier_down.load(Ordering::Relaxed));
        assert!(driver.release_all_inputs().await.is_err());
        driver.can_release.store(true, Ordering::Relaxed);
        driver.release_all_inputs().await.unwrap();
        assert!(!driver.modifier_down.load(Ordering::Relaxed));
        driver.release_all_inputs().await.unwrap();
    }

    type ButtonEvent = (&'static str, MouseButton, bool, Option<(i32, i32)>);

    #[derive(Clone, Default)]
    struct RecordedDrag {
        desktop: FakeDesktop,
        events: Arc<Mutex<Vec<ButtonEvent>>>,
    }

    impl Driver for RecordedDrag {
        fn core(&self) -> &DesktopCore {
            self.desktop.core()
        }
        fn monitors(&self) -> Result<Vec<MonitorInfo>, DesktopError> {
            self.desktop.monitors()
        }
        fn capture(&self, bounds: Rect) -> Result<RgbaImage, DesktopError> {
            self.desktop.capture(bounds)
        }
        fn active_window(&self) -> Result<Option<WindowInfo>, DesktopError> {
            Ok(None)
        }
        fn pointer(&self) -> Result<Option<(i32, i32, bool, bool)>, DesktopError> {
            Ok(None)
        }
        fn move_to(&self, _: i32, _: i32) -> Result<(), DesktopError> {
            Ok(())
        }
        fn button(&self, button: MouseButton, pressed: bool) -> Result<(), DesktopError> {
            self.events
                .lock()
                .unwrap()
                .push(("button", button, pressed, None));
            Ok(())
        }
        fn button_at(
            &self,
            button: MouseButton,
            pressed: bool,
            point: (i32, i32),
        ) -> Result<(), DesktopError> {
            self.events
                .lock()
                .unwrap()
                .push(("button_at", button, pressed, Some(point)));
            Ok(())
        }
        fn wheel(&self, _: i32) -> Result<(), DesktopError> {
            unreachable!()
        }
        fn key(&self, _: &str, _: bool) -> Result<(), DesktopError> {
            unreachable!()
        }
        async fn type_text(&self, _: &str) -> Result<(), DesktopError> {
            unreachable!()
        }
        fn input_events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
            unreachable!()
        }
        fn caps(&self) -> Capabilities {
            self.desktop.caps()
        }
    }

    #[tokio::test]
    async fn drag_posts_button_down_and_up_at_the_resolved_endpoints() {
        let driver = RecordedDrag::default();
        let frame = driver.observe(CaptureRequest::default()).await.unwrap();
        let from = (120, 80);
        let to = (420, 260);
        let drag = Primitive::Drag {
            from: NormPoint {
                x: from.0 as f64 / frame.bounds.width as f64,
                y: from.1 as f64 / frame.bounds.height as f64,
            },
            to: NormPoint {
                x: to.0 as f64 / frame.bounds.width as f64,
                y: to.1 as f64 / frame.bounds.height as f64,
            },
            button: MouseButton::Left,
        };
        driver
            .apply(frame.observation_id, drag, CancellationToken::new())
            .await
            .unwrap();
        let events = driver.events.lock().unwrap().clone();
        assert_eq!(
            events,
            vec![
                ("button_at", MouseButton::Left, true, Some(from)),
                ("button_at", MouseButton::Left, false, Some(to)),
            ]
        );
    }
}
