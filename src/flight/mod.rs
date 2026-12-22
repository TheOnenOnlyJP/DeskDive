//! Local, opt-in flight recorder. It writes down what an action saw, which
//! control it chose and what was really under the pointer, so that a missed
//! click can be explained and replayed later.
//!
//! This is separate from `telemetry`, whose records never contain names, text
//! or pixels. Recording never changes an action and never waits for the disk:
//! both lanes are bounded and drop data instead of blocking.
use std::{
    collections::VecDeque,
    fmt::Write as _,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, PoisonError,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, sync_channel},
    },
    time::{Duration, SystemTime},
};

use serde_json::{Map, Value, json};
use tokio::time::Instant;

use crate::{
    config::{AppConfig, FlightSettings},
    desktop::{CaptureRequest, DesktopBackend, MonitorInfo, Rect, WindowInfo},
};

mod attempt;
pub mod commands;
mod images;
pub(crate) mod privacy;
mod report;
mod store;

pub(crate) use attempt::{Attempt, PointerTruth, REDACTED, current, mark, scope};
pub(crate) use images::{FrameRef, WireImage};

/// Format of `events.jsonl`. Increase it when a field changes its meaning.
const VERSION: u32 = 1;
const EVENTS: &str = "events.jsonl";
const FRAMES: &str = "frames";
/// Marks a session that the user asked to keep.
const FLAGGED: &str = "flagged";
const EVENT_QUEUE: usize = 4096;
const IMAGE_QUEUE: usize = 2;
const PRUNE_STEP: u64 = 8 * 1024 * 1024;

static ACTIVE: OnceLock<Recorder> = OnceLock::new();

/// None unless `[flight] enabled` is set, so each hook costs one branch.
pub(crate) fn active() -> Option<&'static Recorder> {
    ACTIVE.get()
}

pub fn default_root() -> Option<PathBuf> {
    crate::config::default_config_dir().map(|dir| dir.join("flight"))
}

/// The displays, for the session header.
pub async fn monitors(desktop: &dyn DesktopBackend) -> Vec<MonitorInfo> {
    #[cfg(windows)]
    if let Ok(monitors) = crate::desktop::win32::enumerate_monitors() {
        return monitors;
    }
    let request = CaptureRequest {
        max_size: Some((1, 1)),
        ..Default::default()
    };
    desktop
        .observe_passive(request)
        .await
        .map_or_else(|_| Vec::new(), |frame| frame.monitors)
}

/// Start recording for the rest of this process. Returns the session directory,
/// or None if the recorder is disabled or already running.
pub fn install(
    app: &AppConfig,
    root: &Path,
    monitors: &[MonitorInfo],
) -> io::Result<Option<PathBuf>> {
    if !app.flight.enabled || active().is_some() {
        return Ok(None);
    }
    let recorder = Recorder::start(&app.flight, root, header(app, monitors))?;
    let dir = recorder.inner.dir.clone();
    Ok(ACTIVE.set(recorder).is_ok().then_some(dir))
}

/// Wait for queued records before the process exits.
pub fn flush(timeout: Duration) {
    if let Some(recorder) = active() {
        recorder.flush(timeout);
    }
}

/// Settings that explain a session. Endpoints and credential references stay out.
fn header(app: &AppConfig, monitors: &[MonitorInfo]) -> Value {
    let mut routes = Map::new();
    for (role, route) in app.routing.iter() {
        let provider = app.providers.get(route.provider());
        let model = match route {
            crate::config::RoleRoute::WithModel { model, .. } => Some(model.as_str()),
            crate::config::RoleRoute::Named(_) => provider.and_then(|p| p.model.as_deref()),
        };
        routes.insert(
            role.into(),
            json!({
                "provider": route.provider(),
                "kind": provider.map(|p| p.kind.as_str()),
                "model": model,
            }),
        );
    }
    let brain = app.providers.get(app.routing.brain.provider());
    let monitors: Vec<_> = monitors
        .iter()
        .map(|m| {
            json!({
                "id": m.id, "bounds": m.bounds, "scale": m.scale_factor,
                "dpi": (m.scale_factor * 96.).round(), "primary": m.primary,
            })
        })
        .collect();
    let mut config = Value::Object(routes);
    config["capture_scope"] = json!(app.control.capture_scope);
    config["pacing"] = json!(app.control.pacing);
    config["execution_mode"] = json!(app.control.execution_mode);
    config["vision_max_edge"] = json!(brain.and_then(|p| p.vision_max_edge));
    config["vision_detail"] = json!(brain.and_then(|p| p.vision_detail.as_deref()));
    json!({
        "version": VERSION,
        "deskdive": env!("CARGO_PKG_VERSION"),
        "git_sha": option_env!("DESKDIVE_GIT_SHA"),
        "git_dirty": option_env!("DESKDIVE_GIT_DIRTY").map(|dirty| dirty == "true"),
        "config": config,
        "save_images": app.flight.save_images,
        "monitors": monitors,
        "os_build": os_build(),
    })
}

#[cfg(windows)]
fn os_build() -> String {
    #[repr(C)]
    struct Version {
        size: u32,
        major: u32,
        minor: u32,
        build: u32,
        platform: u32,
        service_pack: [u16; 128],
    }
    // GetVersionEx reports the version in the manifest instead of the real one.
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn RtlGetVersion(version: *mut Version) -> i32;
    }
    let mut version: Version = unsafe { std::mem::zeroed() };
    version.size = size_of::<Version>() as u32;
    unsafe { RtlGetVersion(&mut version) };
    let Version {
        major,
        minor,
        build,
        ..
    } = version;
    format!("Windows {major}.{minor}.{build}")
}

#[cfg(not(windows))]
fn os_build() -> String {
    let release = fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
    format!("{} {}", std::env::consts::OS, release.trim())
        .trim()
        .into()
}

/// Recording must lose against every thread that serves the user.
fn lower_priority() {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentThread() -> *mut std::ffi::c_void;
            fn SetThreadPriority(thread: *mut std::ffi::c_void, priority: i32) -> i32;
        }
        const THREAD_PRIORITY_LOWEST: i32 = -2;
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_LOWEST) };
    }
}

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

fn round(ms: f64) -> f64 {
    (ms * 10.).round() / 10.
}

pub(crate) fn ms(duration: Duration) -> f64 {
    round(duration.as_secs_f64() * 1000.)
}

type Later = Box<dyn FnOnce() -> Value + Send>;

enum Body {
    Now(Value),
    /// Large records are ranked and serialized by the writer.
    Later(Later),
}

enum Line {
    Event {
        id: u64,
        at: Instant,
        time: SystemTime,
        kind: &'static str,
        body: Body,
    },
    Flag(SystemTime),
    Flush(SyncSender<()>),
}

/// One tool call as received, before any validation.
struct Call {
    id: String,
    turn: u64,
    received: Instant,
    speech: Option<Instant>,
}

#[derive(Default)]
struct Shared {
    calls: VecDeque<Call>,
    speech: Option<Instant>,
    /// Recent speech, to find a bookmark phrase split between packets.
    phrase: String,
    last_attempt: Option<u64>,
    wire: Option<images::Sent>,
}

struct Inner {
    dir: PathBuf,
    started: Instant,
    settings: FlightSettings,
    denylist: Vec<String>,
    ids: AtomicU64,
    attempts: AtomicU64,
    dropped_events: AtomicU64,
    dropped_images: AtomicU64,
    bytes: AtomicU64,
    pending_images: AtomicUsize,
    /// Nothing else can be pruned, so only small records are still written.
    full: AtomicBool,
    password: AtomicBool,
    flags: Mutex<Vec<SystemTime>>,
    redactions: Mutex<Vec<images::Redaction>>,
    shared: Mutex<Shared>,
}

#[derive(Clone)]
pub(crate) struct Recorder {
    inner: Arc<Inner>,
    lines: SyncSender<Line>,
    images: SyncSender<images::Job>,
}

impl Recorder {
    fn start(settings: &FlightSettings, root: &Path, header: Value) -> io::Result<Self> {
        let now = SystemTime::now();
        let id = store::session_id(now);
        let dir = root.join(&id);
        store::private_dir(&dir.join(FRAMES))?;
        let mut file = store::private_file(OpenOptions::new().append(true).create_new(true))
            .open(dir.join(EVENTS))?;
        let mut first = Map::new();
        first.insert("session_id".into(), json!(id));
        first.insert("started_at_utc".into(), json!(store::utc(now)));
        if let Value::Object(fields) = header {
            first.extend(fields);
        }
        let line = line(0, 0., now, "session", &Value::Object(first));
        file.write_all(line.as_bytes())?;
        let inner = Arc::new(Inner {
            dir,
            started: Instant::now(),
            denylist: settings
                .denylist
                .iter()
                .map(|entry| entry.trim().to_lowercase())
                .collect(),
            settings: settings.clone(),
            ids: AtomicU64::new(1),
            attempts: AtomicU64::new(1),
            dropped_events: AtomicU64::new(0),
            dropped_images: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            pending_images: AtomicUsize::new(0),
            full: AtomicBool::new(false),
            password: AtomicBool::new(false),
            flags: Mutex::default(),
            redactions: Mutex::default(),
            shared: Mutex::default(),
        });
        let (lines, line_rx) = sync_channel(EVENT_QUEUE);
        let (images, image_rx) = sync_channel(IMAGE_QUEUE);
        // Encoding a crop must not delay the line that someone is following.
        let writer = inner.clone();
        std::thread::Builder::new()
            .name("deskdive-flight".into())
            .spawn(move || write_events(&writer, file, &line_rx))?;
        let writer = inner.clone();
        std::thread::Builder::new()
            .name("deskdive-flight-img".into())
            .spawn(move || images::write(&writer, &image_rx))?;
        Ok(Self {
            inner,
            lines,
            images,
        })
    }

    fn next_id(&self) -> u64 {
        self.inner.ids.fetch_add(1, Ordering::Relaxed)
    }

    fn send(&self, line: Line) {
        if self.lines.try_send(line).is_err() {
            self.inner.dropped_events.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn push(&self, id: u64, kind: &'static str, body: Body) {
        self.send(Line::Event {
            id,
            at: Instant::now(),
            time: SystemTime::now(),
            kind,
            body,
        });
    }

    /// `body` is a JSON object without `id`, `t_ms`, `at` and `kind`.
    pub(crate) fn event(&self, kind: &'static str, body: Value) -> u64 {
        let id = self.next_id();
        self.push(id, kind, Body::Now(body));
        id
    }

    pub(crate) fn event_later(
        &self,
        kind: &'static str,
        body: impl FnOnce() -> Value + Send + 'static,
    ) -> u64 {
        let id = self.next_id();
        self.push(id, kind, Body::Later(Box::new(body)));
        id
    }

    fn since_start(&self, at: Instant) -> f64 {
        ms(at.saturating_duration_since(self.inner.started))
    }

    pub(crate) fn denies(&self, app: &str, title: &str) -> bool {
        privacy::denies(&self.inner.denylist, app, title)
    }

    pub(crate) fn denies_window(&self, window: Option<&WindowInfo>) -> bool {
        window.is_some_and(|w| self.denies(w.app.as_deref().unwrap_or_default(), &w.title))
    }

    /// An owned copy for records that are finished by the writer.
    pub(crate) fn denylist(&self) -> Vec<String> {
        self.inner.denylist.clone()
    }

    /// Keep the arrival time of a call for the waterfall of its action.
    pub(crate) fn tool_received(&self, id: &str, turn: u64) {
        let mut shared = lock(&self.inner.shared);
        if shared.calls.len() == 64 {
            shared.calls.pop_front();
        }
        let speech = shared.speech;
        shared.calls.push_back(Call {
            id: id.into(),
            turn,
            received: Instant::now(),
            speech,
        });
    }

    pub(crate) fn result_sent(&self, command_id: &str) {
        let received = lock(&self.inner.shared)
            .calls
            .iter()
            .rev()
            .find(|call| call.id == command_id)
            .map(|call| call.received);
        self.event(
            "result_sent",
            json!({
                "command_id": command_id,
                "result_sent_ms": self.since_start(Instant::now()),
                "ms_since_tool_rx": received.map(|at| ms(at.elapsed())),
            }),
        );
    }

    /// Record recognized speech. "Flag that" keeps the session and marks the
    /// action before it.
    pub(crate) fn transcript(&self, text: &str) {
        let suppressed =
            privacy::foreground_denied(&self.inner.denylist) || crate::config::looks_secret(text);
        self.event(
            "transcript",
            json!({
                "char_len": text.chars().count(),
                "text": (!suppressed).then_some(text),
                "suppressed": suppressed,
            }),
        );
        let mut shared = lock(&self.inner.shared);
        shared.speech = Some(Instant::now());
        shared.phrase.push_str(text);
        let Some(phrase) = privacy::bookmark(&mut shared.phrase) else {
            return;
        };
        let attempt = shared.last_attempt;
        drop(shared);
        self.send(Line::Flag(SystemTime::now()));
        self.event("flag", json!({"attempt_id": attempt, "phrase": phrase}));
    }

    /// Where a desktop rectangle appears in the last image sent to the Brain.
    pub(crate) fn in_brain_image(&self, rect: Rect) -> Option<Value> {
        lock(&self.inner.shared).wire.as_ref()?.locate(rect)
    }

    fn flush(&self, timeout: Duration) {
        let deadline = std::time::Instant::now() + timeout;
        let left = || deadline.saturating_duration_since(std::time::Instant::now());
        // The process is about to end, so an unsent request needs no cleanup.
        fn queue<T>(tx: &SyncSender<T>, mut item: T, left: impl Fn() -> Duration) {
            while let Err(TrySendError::Full(back)) = tx.try_send(item) {
                if left().is_zero() {
                    return;
                }
                item = back;
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        // An image can still add its result to the event lane.
        let (tx, rx) = sync_channel(1);
        self.inner.pending_images.fetch_add(1, Ordering::Relaxed);
        queue(&self.images, images::Job::Flush(tx), left);
        let _ = rx.recv_timeout(left());
        let (tx, rx) = sync_channel(1);
        queue(&self.lines, Line::Flush(tx), left);
        let _ = rx.recv_timeout(left());
    }
}

/// Identity first, so that a followed file stays readable.
fn line(id: u64, t_ms: f64, time: SystemTime, kind: &str, body: &Value) -> String {
    let mut line = format!(
        r#"{{"id":{id},"t_ms":{t_ms},"at":"{}","kind":"{kind}""#,
        store::utc(time)
    );
    let body = body.to_string();
    match body.strip_prefix('{') {
        Some("}") | None => line.push('}'),
        Some(fields) => {
            let _ = write!(line, ",{fields}");
        }
    }
    line.push('\n');
    line
}

fn write_events(inner: &Inner, mut file: File, lines: &Receiver<Line>) {
    lower_priority();
    let mut healthy = true;
    // One write per record makes each line visible to a reader immediately.
    let mut append = |text: String| {
        inner.bytes.fetch_add(text.len() as u64, Ordering::Relaxed);
        if let Err(error) = file.write_all(text.as_bytes())
            && std::mem::take(&mut healthy)
        {
            tracing::warn!(%error, "Flight recorder cannot write events");
        }
    };
    while let Ok(next) = lines.recv() {
        let dropped = (
            inner.dropped_events.swap(0, Ordering::Relaxed),
            inner.dropped_images.swap(0, Ordering::Relaxed),
        );
        if dropped != (0, 0) {
            let id = inner.ids.fetch_add(1, Ordering::Relaxed);
            let body = json!({"dropped_events": dropped.0, "dropped_images": dropped.1});
            let t = ms(inner.started.elapsed());
            append(line(id, t, SystemTime::now(), "gap", &body));
        }
        match next {
            Line::Event {
                id,
                at,
                time,
                kind,
                body,
            } => {
                let body = match body {
                    Body::Now(value) => value,
                    Body::Later(_) if inner.full.load(Ordering::Relaxed) => {
                        json!({"omitted": "disk_limit"})
                    }
                    Body::Later(make) => make(),
                };
                let t = ms(at.saturating_duration_since(inner.started));
                append(line(id, t, time, kind, &body));
            }
            Line::Flag(at) => {
                lock(&inner.flags).push(at);
                if let Err(error) = fs::write(inner.dir.join(FLAGGED), store::utc(at)) {
                    tracing::warn!(%error, "Cannot keep the flagged flight session");
                }
            }
            Line::Flush(done) => {
                let _ = done.try_send(());
            }
        }
    }
}

#[cfg(test)]
mod tests;
