//! Walk Windows UI Automation trees with a hard time limit.
//!
//! Windows are walked in parallel on dedicated multithreaded-apartment threads.
//! Each walk visits one level at a time and streams what it finds, so a slow or
//! hung application only loses its own remaining controls.
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError, mpsc},
    time::Instant,
};

use windows::{
    Win32::{
        Foundation::{HWND, POINT as UiaPoint},
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        },
        UI::Accessibility::{
            CUIAutomation8, IUIAutomation, IUIAutomation2, IUIAutomationCacheRequest,
            IUIAutomationCondition, IUIAutomationElement, TreeScope_Children,
            UIA_AutomationIdPropertyId, UIA_BoundingRectanglePropertyId, UIA_ControlTypePropertyId,
            UIA_IsEnabledPropertyId, UIA_IsOffscreenPropertyId, UIA_IsPasswordPropertyId,
            UIA_NamePropertyId,
        },
    },
    core::Interface,
};
use windows_sys::Win32::{
    Foundation::{HWND as RawWindow, LPARAM, POINT, RECT},
    UI::WindowsAndMessaging::{
        EnumWindows, GA_ROOT, GWL_EXSTYLE, GetAncestor, GetForegroundWindow, GetWindowLongW,
        GetWindowRect, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic,
        IsWindowVisible, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WindowFromPoint,
    },
};

use super::{
    ModelError, Rect,
    uia::{
        Cover, DropReason, Element, Filtered, Kind, MAX_PER_WINDOW, Raw, Rejected, SCAN_BUDGET,
        Scan, ScanOptions, Window, WindowScan, admit,
    },
};
use crate::{
    desktop::win32::{self, gdi::PhysicalPixels},
    flight::ms,
};

const WORKERS: usize = 4;
const BORDER: u32 = 12;
const MAX_FILTERED: usize = 250;

/// Shared with the caller, which reads it at the deadline even if the walk is
/// still waiting for a hung application.
#[derive(Default)]
struct Progress {
    stats: WindowScan,
    started: Option<Instant>,
    done: bool,
    /// How many controls each window covers.
    covers: HashMap<usize, u32>,
    filtered: Vec<(Filtered, Option<usize>)>,
    password_rects: Vec<Rect>,
}

impl Progress {
    fn reject(&mut self, job: &Job, rejected: Rejected, cover: Option<usize>) {
        let Rejected { reason, raw } = rejected;
        self.stats.dropped(reason);
        if reason == DropReason::Password {
            if raw.bounds.width > 0 && raw.bounds.height > 0 {
                self.password_rects.push(raw.bounds);
            }
            return;
        }
        if let Some(cover) = cover {
            *self.covers.entry(cover).or_default() += 1;
        }
        let named = !raw.name.trim().is_empty() || !raw.automation_id.trim().is_empty();
        if job.detail
            && named
            && reason != DropReason::Unsupported
            && self.filtered.len() < MAX_FILTERED
        {
            self.filtered.push((
                Filtered {
                    name: raw.name,
                    automation_id: raw.automation_id,
                    kind: Kind::from_uia(raw.control_type),
                    window: job.window,
                    bounds: raw.bounds,
                    reason,
                    covered_by: None,
                },
                cover,
            ));
        }
    }
}

struct Job {
    window: usize,
    // HWNDs are process-independent identifiers, valid on every thread.
    handle: usize,
    visible: Rect,
    queued: Instant,
    deadline: Instant,
    detail: bool,
    progress: Arc<Mutex<Progress>>,
    reply: mpsc::Sender<Vec<Element>>,
}

impl Job {
    fn progress(&self) -> MutexGuard<'_, Progress> {
        self.progress.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Absent if no thread could start UI Automation.
static WALKERS: LazyLock<mpsc::Sender<Job>> = LazyLock::new(|| {
    let (tx, rx) = mpsc::channel::<Job>();
    let rx = Arc::new(Mutex::new(rx));
    for _ in 0..WORKERS {
        let rx = rx.clone();
        let started = std::thread::Builder::new()
            .name("deskdive-uia".into())
            .spawn(move || {
                let walker = match Walker::new() {
                    Ok(walker) => walker,
                    Err(error) => {
                        tracing::warn!(%error, "UI Automation unavailable");
                        return;
                    }
                };
                loop {
                    let job = rx.lock().unwrap_or_else(|e| e.into_inner()).recv();
                    let Ok(job) = job else { return };
                    // An unreadable window has no controls to offer.
                    let result = walker.walk(&job);
                    let mut progress = job.progress();
                    if let Err(error) = result {
                        progress.stats.read_errors += 1;
                        tracing::debug!(%error, "Window skipped");
                    }
                    if let Some(started) = progress.started {
                        progress.stats.scan_ms = ms(started.elapsed());
                    }
                    progress.done = true;
                }
            });
        if let Err(error) = started {
            tracing::warn!(%error, "UI Automation thread unavailable");
        }
    }
    tx
});

struct Walker {
    automation: IUIAutomation,
    controls: IUIAutomationCondition,
    cache: IUIAutomationCacheRequest,
    // Element rectangles are scaled for the calling thread.
    _pixels: PhysicalPixels,
}

impl Walker {
    fn new() -> windows::core::Result<Self> {
        let pixels = PhysicalPixels::enter()?;
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            let automation: IUIAutomation =
                CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)?;
            // The defaults wait several seconds for a hung application.
            if let Ok(limits) = automation.cast::<IUIAutomation2>() {
                let ms = SCAN_BUDGET.as_millis() as u32;
                let _ = limits.SetConnectionTimeout(ms);
                let _ = limits.SetTransactionTimeout(ms);
            }
            let cache = automation.CreateCacheRequest()?;
            for property in [
                UIA_NamePropertyId,
                UIA_AutomationIdPropertyId,
                UIA_ControlTypePropertyId,
                UIA_BoundingRectanglePropertyId,
                UIA_IsEnabledPropertyId,
                UIA_IsOffscreenPropertyId,
                UIA_IsPasswordPropertyId,
            ] {
                cache.AddProperty(property)?;
            }
            Ok(Self {
                controls: automation.ControlViewCondition()?,
                automation,
                cache,
                _pixels: pixels,
            })
        }
    }

    fn walk(&self, job: &Job) -> windows::core::Result<()> {
        let started = Instant::now();
        {
            let mut progress = job.progress();
            progress.stats.queue_ms = ms(started - job.queued);
            if started >= job.deadline {
                progress.stats.not_started = true;
                return Ok(());
            }
            progress.started = Some(started);
        }
        let root = unsafe {
            self.automation
                .ElementFromHandle(HWND(job.handle as *mut _))
        }?;
        let mut pending = VecDeque::from([root]);
        let (mut controls, mut content) = (0, 0);
        while let Some(parent) = pending.pop_front() {
            if Instant::now() >= job.deadline || controls >= MAX_PER_WINDOW {
                let mut progress = job.progress();
                progress.stats.hit_cap = controls >= MAX_PER_WINDOW;
                progress.stats.hit_deadline = !progress.stats.hit_cap;
                break;
            }
            // A subtree can disappear while it is being read.
            let Ok(children) = (unsafe {
                parent.FindAllBuildCache(TreeScope_Children, &self.controls, &self.cache)
            }) else {
                job.progress().stats.read_errors += 1;
                continue;
            };
            let mut found = Vec::new();
            let mut rejected = Vec::new();
            let mut errors = 0;
            for index in 0..unsafe { children.Length() }.unwrap_or_default() {
                let Ok((child, raw)) = (unsafe { children.GetElement(index) })
                    .and_then(|child| read(&child).map(|raw| (child, raw)))
                else {
                    errors += 1;
                    continue;
                };
                // Virtual lists report thousands of rows far outside the window.
                let empty = raw.bounds.width == 0 || raw.bounds.height == 0;
                if !empty && raw.bounds.intersection(job.visible).is_none() {
                    let reason = if raw.password {
                        DropReason::Password
                    } else {
                        DropReason::Offscreen
                    };
                    rejected.push((Rejected { reason, raw }, None));
                    continue;
                }
                let kind = Kind::from_uia(raw.control_type);
                if !raw.password && !kind.is_some_and(Kind::is_leaf) {
                    pending.push_back(child);
                }
                let element = match admit(raw, job.window, job.visible) {
                    Ok(element) => element,
                    Err(reason) => {
                        rejected.push((reason, None));
                        continue;
                    }
                };
                let top = window_at(center_of(element.bounds));
                let count = if element.kind.is_content() {
                    &mut content
                } else {
                    &mut controls
                };
                let (reason, cover) = if top != job.handle {
                    (DropReason::Occluded, Some(top))
                } else if *count < MAX_PER_WINDOW {
                    *count += 1;
                    found.push(element);
                    continue;
                } else {
                    (DropReason::Cap, None)
                };
                rejected.push((Rejected::element(reason, element), cover));
            }
            {
                let mut progress = job.progress();
                progress.stats.read_errors += errors;
                progress.stats.controls_admitted = controls as u32;
                progress.stats.content_admitted = content as u32;
                for (rejected, cover) in rejected {
                    progress.reject(job, rejected, cover);
                }
            }
            if !found.is_empty() && job.reply.send(found).is_err() {
                break;
            }
        }
        Ok(())
    }

    /// The control that UI Automation reports at a pixel.
    fn at(&self, x: i32, y: i32) -> windows::core::Result<IUIAutomationElement> {
        unsafe { self.automation.ElementFromPoint(UiaPoint { x, y }) }
    }

    /// Whether the hit element or an ancestor is this control, or another
    /// representation with the same rectangle such as the cells of one row.
    fn is_at(&self, element: &Element, x: i32, y: i32) -> bool {
        let area = |r: Rect| u64::from(r.width) * u64::from(r.height);
        unsafe {
            let Ok(tree) = self.automation.ControlViewWalker() else {
                return false;
            };
            let mut next = self.at(x, y);
            for _ in 0..32 {
                let Ok(hit) = next else { return false };
                let name = hit.CurrentName().unwrap_or_default().to_string();
                let r = hit.CurrentBoundingRectangle().unwrap_or_default();
                let r = rect(r.left, r.top, r.right, r.bottom);
                if name.split_whitespace().eq(element.name.split_whitespace())
                    || (r.intersection(element.bounds) == Some(element.bounds)
                        && area(r) <= area(element.bounds) * 5 / 4)
                {
                    return true;
                }
                next = tree.GetParentElement(&hit);
            }
        }
        false
    }
}

/// Ask Windows what is at a pixel, without moving the pointer.
pub(super) async fn hit_test(
    element: Element,
    (x, y): (i32, i32),
) -> Result<serde_json::Value, ModelError> {
    tokio::task::spawn_blocking(move || {
        let walker = Walker::new().map_err(|e| ModelError::Unavailable(e.to_string()))?;
        // Chromium answers from its previous hit test and refines it later.
        let matches = (0..4).any(|attempt| {
            std::thread::sleep(std::time::Duration::from_millis(15 * attempt));
            walker.is_at(&element, x, y)
        });
        let hit = walker.at(x, y).ok();
        let protected = |hit: &IUIAutomationElement| {
            unsafe { hit.CurrentIsPassword() }.map_or(true, |password| password.as_bool())
        };
        let top = window_at(POINT { x, y }) as RawWindow;
        Ok(serde_json::json!({
            "matches": matches,
            "element": hit.as_ref().filter(|hit| !protected(hit)).map(|hit| {
                unsafe { hit.CurrentName() }.unwrap_or_default().to_string()
            }),
            "kind": hit
                .as_ref()
                .and_then(|hit| unsafe { hit.CurrentControlType() }.ok())
                .and_then(|kind| Kind::from_uia(kind.0)),
            "window_app": win32::window_process_name(top),
            "window_title": title(top),
        }))
    })
    .await
    .map_err(|_| ModelError::Unavailable("UI Automation hit test stopped".into()))?
}

fn read(element: &IUIAutomationElement) -> windows::core::Result<Raw> {
    unsafe {
        let bounds = element.CachedBoundingRectangle()?;
        let password = element.CachedIsPassword()?.as_bool();
        Ok(Raw {
            // Never read the label of a protected field.
            name: if password {
                String::new()
            } else {
                element.CachedName()?.to_string()
            },
            automation_id: element.CachedAutomationId()?.to_string(),
            control_type: element.CachedControlType()?.0,
            enabled: element.CachedIsEnabled()?.as_bool(),
            offscreen: element.CachedIsOffscreen()?.as_bool(),
            password,
            bounds: rect(bounds.left, bounds.top, bounds.right, bounds.bottom),
        })
    }
}

fn rect(left: i32, top: i32, right: i32, bottom: i32) -> Rect {
    let size = |a: i32, b: i32| (i64::from(b) - i64::from(a)).clamp(0, i32::MAX.into()) as u32;
    Rect {
        x: left,
        y: top,
        width: size(left, right),
        height: size(top, bottom),
    }
}

fn center_of(bounds: Rect) -> POINT {
    POINT {
        x: bounds.x + (bounds.width / 2) as i32,
        y: bounds.y + (bounds.height / 2) as i32,
    }
}

/// A click lands on the topmost window. The tree also lists covered controls.
fn window_at(point: POINT) -> usize {
    unsafe { GetAncestor(WindowFromPoint(point), GA_ROOT) as usize }
}

/// The resident process and this command can be two processes. Neither may
/// offer the HUD as a target.
fn is_deskdive(app: &str) -> bool {
    app.eq_ignore_ascii_case("deskdive.exe")
}

unsafe extern "system" fn collect_window(handle: RawWindow, data: LPARAM) -> i32 {
    // EnumWindows invokes the callback synchronously, from top to bottom.
    unsafe { &mut *(data as *mut Vec<RawWindow>) }.push(handle);
    1
}

fn title(handle: RawWindow) -> String {
    unsafe {
        let mut text = vec![0; GetWindowTextLengthW(handle).max(0) as usize + 1];
        let length = GetWindowTextW(handle, text.as_mut_ptr(), text.len() as i32);
        String::from_utf16_lossy(&text[..length.max(0) as usize])
    }
}

/// Visible windows with the active one first, then in stacking order.
fn windows_in(visible: Rect) -> Vec<(usize, Rect, Window)> {
    let mut handles: Vec<RawWindow> = Vec::new();
    let active = unsafe {
        EnumWindows(Some(collect_window), (&raw mut handles) as LPARAM);
        GetAncestor(GetForegroundWindow(), GA_ROOT)
    };
    let mut windows = Vec::new();
    let mut covers: Vec<Rect> = Vec::new();
    let mut fallback = None;
    for handle in handles {
        let style = unsafe {
            if IsWindowVisible(handle) == 0 || IsIconic(handle) != 0 {
                continue;
            }
            GetWindowLongW(handle, GWL_EXSTYLE) as u32
        };
        let mut pid = 0;
        unsafe { GetWindowThreadProcessId(handle, &mut pid) };
        if style & WS_EX_TRANSPARENT != 0
            || pid == std::process::id()
            || win32::is_window_cloaked(handle)
        {
            continue;
        }
        let mut raw = RECT::default();
        if unsafe { GetWindowRect(handle, &mut raw) } == 0 {
            continue;
        }
        let bounds = rect(raw.left, raw.top, raw.right, raw.bottom);
        let Some(clip) = bounds
            .intersection(visible)
            .filter(|clip| clip.width >= 4 && clip.height >= 4)
        else {
            continue;
        };
        // Resize borders are invisible, so maximized neighbors differ by a few pixels.
        let inner = Rect {
            x: clip.x + BORDER.min(clip.width / 2) as i32,
            y: clip.y + BORDER.min(clip.height / 2) as i32,
            width: clip.width.saturating_sub(2 * BORDER).max(1),
            height: clip.height.saturating_sub(2 * BORDER).max(1),
        };
        if covers
            .iter()
            .any(|cover| cover.intersection(inner) == Some(inner))
        {
            continue;
        }
        let app = win32::window_process_name(handle).unwrap_or_default();
        if is_deskdive(&app) {
            continue;
        }
        if style & WS_EX_LAYERED == 0 {
            covers.push(bounds);
        }
        let title = match win32::window_class(handle).as_deref() {
            Some("Shell_TrayWnd" | "Shell_SecondaryTrayWnd") => "Taskbar".into(),
            Some("Progman" | "WorkerW") => "Desktop".into(),
            _ => title(handle),
        };
        if fallback.is_none() && !title.is_empty() && style & WS_EX_TOOLWINDOW == 0 {
            fallback = Some(windows.len());
        }
        windows.push((
            handle as usize,
            clip,
            Window {
                title,
                app,
                foreground: false,
                bounds,
            },
        ));
    }
    // DeskDive's own popover can be active while the user speaks.
    if let Some(at) = windows
        .iter()
        .position(|(handle, ..)| *handle == active as usize)
        .or(fallback)
    {
        let mut window = windows.remove(at);
        window.2.foreground = true;
        windows.insert(0, window);
    }
    windows
}

/// Titles and applications of the windows that a capture of `area` shows.
pub(crate) fn visible_windows(area: Rect) -> Vec<(String, String)> {
    let Ok(_pixels) = PhysicalPixels::enter() else {
        return Vec::new();
    };
    windows_in(area)
        .into_iter()
        .map(|(.., window)| (window.title, window.app))
        .collect()
}

pub(crate) fn foreground_window() -> Option<(String, String)> {
    let handle = unsafe { GetAncestor(GetForegroundWindow(), GA_ROOT) };
    (!handle.is_null()).then(|| {
        let app = win32::window_process_name(handle).unwrap_or_default();
        (title(handle), app)
    })
}

/// Move the window of `app` to the front of the ranking.
fn simulate_foreground(
    windows: &mut Vec<(usize, Rect, Window)>,
    app: &str,
) -> Result<(), ModelError> {
    let listed: Vec<_> = windows.iter().map(|(.., window)| window.clone()).collect();
    let at = super::uia::window_named(app, &listed)
        .ok_or_else(|| ModelError::Config(format!("No visible window belongs to {app:?}")))?;
    for (.., window) in windows.iter_mut() {
        window.foreground = false;
    }
    let mut window = windows.remove(at);
    window.2.foreground = true;
    windows.insert(0, window);
    Ok(())
}

fn collect(visible: Rect, options: &ScanOptions) -> Result<Scan, ModelError> {
    let queued = Instant::now();
    let deadline = queued + SCAN_BUDGET;
    let _pixels = PhysicalPixels::enter().map_err(|e| ModelError::Unavailable(e.to_string()))?;
    let mut scan = Scan::default();
    let (reply, found) = mpsc::channel();
    let mut windows = windows_in(visible);
    if let Some(app) = &options.foreground {
        simulate_foreground(&mut windows, app)?;
    }
    let mut walks = Vec::with_capacity(windows.len());
    for (index, (handle, clip, window)) in windows.into_iter().enumerate() {
        scan.windows.push(window);
        let progress = Arc::new(Mutex::new(Progress::default()));
        walks.push((handle, progress.clone()));
        WALKERS
            .send(Job {
                window: index,
                handle,
                visible: clip,
                queued,
                deadline,
                detail: options.detail,
                progress,
                reply: reply.clone(),
            })
            .map_err(|_| ModelError::Unavailable("UI Automation unavailable".into()))?;
    }
    drop(reply);
    // Ends early once every walk has dropped its sender.
    while let Ok(elements) = found.recv_timeout(deadline.saturating_duration_since(Instant::now()))
    {
        scan.elements.extend(elements);
    }
    // Parallel walks finish in any order. Ranking must not depend on it.
    scan.elements.sort_by_key(|element| element.window);
    summarize(&mut scan, walks, queued, options.detail);
    Ok(scan)
}

fn summarize(
    scan: &mut Scan,
    walks: Vec<(usize, Arc<Mutex<Progress>>)>,
    queued: Instant,
    detail: bool,
) {
    let mut names: HashMap<usize, (String, String)> = HashMap::new();
    let mut covering = |handle: usize| {
        names
            .entry(handle)
            .or_insert_with(|| {
                let handle = handle as RawWindow;
                let app = win32::window_process_name(handle).unwrap_or_default();
                (app, title(handle))
            })
            .clone()
    };
    for ((handle, progress), window) in walks.into_iter().zip(&scan.windows) {
        let mut progress = progress.lock().unwrap_or_else(PoisonError::into_inner);
        let mut stats = progress.stats.clone();
        if !progress.done {
            match progress.started {
                Some(started) => {
                    stats.hit_deadline = true;
                    stats.scan_ms = ms(started.elapsed());
                }
                None => {
                    stats.not_started = true;
                    stats.queue_ms = ms(queued.elapsed());
                }
            }
        }
        stats.hwnd = handle;
        stats.window_title.clone_from(&window.title);
        stats.app_name.clone_from(&window.app);
        stats.is_foreground = window.foreground;
        scan.password_rects.append(&mut progress.password_rects);
        if detail {
            stats.elevated = win32::window_elevated(handle as RawWindow);
            let most = progress
                .covers
                .iter()
                .max_by_key(|(_, controls)| **controls);
            stats.top_cover = most.map(|(&handle, &controls)| {
                let (app, title) = covering(handle);
                Cover {
                    app,
                    title,
                    controls,
                }
            });
            for (mut filtered, cover) in std::mem::take(&mut progress.filtered) {
                filtered.covered_by = cover.map(|handle| covering(handle).0);
                scan.filtered.push(filtered);
            }
        }
        scan.stats.push(stats);
    }
}

pub(super) async fn scan(visible: Rect, options: ScanOptions) -> Result<Scan, ModelError> {
    tokio::task::spawn_blocking(move || collect(visible, &options))
        .await
        .map_err(|_| ModelError::Unavailable("UI Automation scan stopped".into()))?
}

#[cfg(test)]
#[path = "uia_win32_tests.rs"]
mod tests;
