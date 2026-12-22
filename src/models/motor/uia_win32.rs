//! Walk Windows UI Automation trees with a hard time limit.
//!
//! Windows are walked in parallel on dedicated multithreaded-apartment threads.
//! Each walk visits one level at a time and streams what it finds, so a slow or
//! hung application only loses its own remaining controls.
use std::{
    collections::VecDeque,
    sync::{Arc, LazyLock, Mutex, mpsc},
    time::Instant,
};

use windows::{
    Win32::{
        Foundation::HWND,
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
    uia::{Element, Kind, MAX_PER_WINDOW, Raw, SCAN_BUDGET, Scan, Window, admit},
};
use crate::desktop::win32::{self, gdi::PhysicalPixels};

const WORKERS: usize = 4;
const BORDER: u32 = 12;

struct Job {
    window: usize,
    // HWNDs are process-independent identifiers, valid on every thread.
    handle: usize,
    visible: Rect,
    deadline: Instant,
    reply: mpsc::Sender<Vec<Element>>,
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
                    if let Err(error) = walker.walk(&job) {
                        tracing::debug!(%error, "Window skipped");
                    }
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
        if Instant::now() >= job.deadline {
            return Ok(());
        }
        let root = unsafe {
            self.automation
                .ElementFromHandle(HWND(job.handle as *mut _))
        }?;
        let mut pending = VecDeque::from([root]);
        let (mut controls, mut content) = (0, 0);
        while let Some(parent) = pending.pop_front() {
            if Instant::now() >= job.deadline || controls >= MAX_PER_WINDOW {
                break;
            }
            // A subtree can disappear while it is being read.
            let Ok(children) = (unsafe {
                parent.FindAllBuildCache(TreeScope_Children, &self.controls, &self.cache)
            }) else {
                continue;
            };
            let mut found = Vec::new();
            for index in 0..unsafe { children.Length() }.unwrap_or_default() {
                let Ok(child) = (unsafe { children.GetElement(index) }) else {
                    continue;
                };
                let Ok(raw) = read(&child) else { continue };
                // Virtual lists report thousands of rows far outside the window.
                let empty = raw.bounds.width == 0 || raw.bounds.height == 0;
                if !empty && raw.bounds.intersection(job.visible).is_none() {
                    continue;
                }
                let kind = Kind::from_uia(raw.control_type);
                if !raw.password && !kind.is_some_and(Kind::is_leaf) {
                    pending.push_back(child);
                }
                let Some(element) = admit(raw, job.window, job.visible)
                    .filter(|element| reachable(job.handle, element.bounds))
                else {
                    continue;
                };
                let count = if element.kind.is_content() {
                    &mut content
                } else {
                    &mut controls
                };
                if *count < MAX_PER_WINDOW {
                    *count += 1;
                    found.push(element);
                }
            }
            if !found.is_empty() && job.reply.send(found).is_err() {
                break;
            }
        }
        Ok(())
    }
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

/// A click lands on the topmost window. The tree also lists covered controls.
fn reachable(handle: usize, bounds: Rect) -> bool {
    let center = POINT {
        x: bounds.x + (bounds.width / 2) as i32,
        y: bounds.y + (bounds.height / 2) as i32,
    };
    unsafe { GetAncestor(WindowFromPoint(center), GA_ROOT) as usize == handle }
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
                app: win32::window_process_name(handle).unwrap_or_default(),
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

fn collect(visible: Rect) -> Result<Scan, ModelError> {
    let deadline = Instant::now() + SCAN_BUDGET;
    let _pixels = PhysicalPixels::enter().map_err(|e| ModelError::Unavailable(e.to_string()))?;
    let mut scan = Scan::default();
    let (reply, found) = mpsc::channel();
    for (index, (handle, clip, window)) in windows_in(visible).into_iter().enumerate() {
        scan.windows.push(window);
        WALKERS
            .send(Job {
                window: index,
                handle,
                visible: clip,
                deadline,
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
    Ok(scan)
}

pub(super) async fn scan(visible: Rect) -> Result<Scan, ModelError> {
    tokio::task::spawn_blocking(move || collect(visible))
        .await
        .map_err(|_| ModelError::Unavailable("UI Automation scan stopped".into()))?
}

#[cfg(test)]
#[path = "uia_win32_tests.rs"]
mod tests;
