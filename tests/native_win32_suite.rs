use deskdive::{i18n, overlay, tray};
#[path = "control_support.rs"]
pub mod support;
#[path = "../src/tray/win32.rs"]
pub mod win32;
use tray::TrayAvailability::{Available, Unavailable};

use deskdive::desktop::{
    Rect,
    win32_plan::{self, Keys},
};

// Windows builds run the same tests in the library against windows-sys.
// Supply only the WinUser.h constants needed by the portable hook decoder here.
#[cfg(not(windows))]
mod input {
    use deskdive::desktop::{F8Edge, InputEvent, InputKind, InputSource, Rect};

    const VK_ESCAPE: u16 = 0x1b;
    const VK_F8: u16 = 0x77;
    const LLKHF_INJECTED: u32 = 0x10;
    const LLKHF_LOWER_IL_INJECTED: u32 = 0x02;
    const LLKHF_UP: u32 = 0x80;
    const LLMHF_INJECTED: u32 = 0x01;
    const LLMHF_LOWER_IL_INJECTED: u32 = 0x02;

    include!("../src/desktop/win32/input.rs");

    #[test]
    fn trusted_card_wheel_requires_a_fresh_matching_hook_hit_in_the_viewport() {
        let wheel = |presentation_id, time, delta| ReviewWheel {
            hit: ReviewScrollHit {
                window: 5,
                presentation_id,
                desktop_review: true,
                viewport: Rect {
                    x: 10,
                    y: 20,
                    width: 100,
                    height: 50,
                },
            },
            time,
            screen: (-300, 400),
            delta,
        };
        let mut queue = VecDeque::new();
        let valid = || wheel(1, 42, 120);
        assert!(!valid().take(&mut queue, 5, (10, 20)));
        queue.push_back(valid());
        assert!(!valid().take(&mut queue, 5, (10, 70)));
        assert!(!valid().take(&mut queue, 6, (10, 20)));
        assert!(!wheel(2, 42, 120).take(&mut queue, 5, (10, 20)));
        assert!(!wheel(1, 41, 120).take(&mut queue, 5, (10, 20)));
        assert!(!wheel(1, 42, -120).take(&mut queue, 5, (10, 20)));
        assert!(valid().take(&mut queue, 5, (10, 20)));
        assert!(!valid().take(&mut queue, 5, (10, 20)));
    }
}

#[test]
fn failed_modifier_rollback_retries_only_outstanding_strokes() {
    let mut keys = Keys::default();
    let mut attempts = Vec::new();
    let result = keys.press("@", [0x11, 0xa5, 0x10, 0x51], |vk, down| {
        attempts.push((vk, down));
        match (vk, down) {
            (0x51, true) => Err("press"),
            (0xa5 | 0x11, false) => Err("rollback"),
            _ => Ok(()),
        }
    });
    assert_eq!(result, Err("press"));
    assert_eq!(
        &attempts[4..],
        &[(0x10, false), (0xa5, false), (0x11, false)]
    );
    assert!(keys.held("@"));
    let mut retry = Vec::new();
    assert_eq!(
        keys.release("@", |vk| {
            retry.push(vk);
            if vk == 0x11 { Err("busy") } else { Ok(()) }
        }),
        Err("busy")
    );
    assert_eq!(retry, [0xa5, 0x11]);
    assert!(keys.held("@"));
    keys.release("@", |vk| {
        assert_eq!(vk, 0x11);
        Ok::<_, &str>(())
    })
    .unwrap();
    assert!(!keys.held("@"));
}

fn rect(x: i32, y: i32, width: u32, height: u32) -> Rect {
    Rect {
        x,
        y,
        width,
        height,
    }
}

#[tokio::test(start_paused = true)]
async fn cropped_mixed_dpi_actions_land_on_the_observed_monitor_after_sendinput_scaling() {
    use deskdive::desktop::{
        CaptureRequest, DesktopBackend, FakeDesktop, InputKind, MonitorInfo, MouseButton,
        NormPoint, Primitive,
    };
    use futures::{StreamExt, poll};
    use tokio_util::sync::CancellationToken;

    let d = FakeDesktop::with_monitors(vec![
        MonitorInfo {
            id: "main".into(),
            bounds: rect(0, 0, 192, 108),
            scale_factor: 1.0,
            primary: true,
            work_area: None,
        },
        MonitorInfo {
            id: "left".into(),
            bounds: rect(-256, -36, 256, 144),
            scale_factor: 1.5,
            primary: false,
            work_area: None,
        },
    ])
    .unwrap();
    let desk = d.observe(Default::default()).await.unwrap().bounds;
    assert_eq!(desk, rect(-256, -36, 448, 144));
    let decode = |v, origin, extent| {
        let absolute = win32_plan::absolute(v, origin, extent).unwrap();
        origin + ((absolute as u32 * extent) >> 16) as i32
    };
    let mut cursor = (desk.x, desk.y);
    let mut events = d.events();
    let start = NormPoint { x: 0., y: 0. };
    let center = NormPoint { x: 0.5, y: 0.5 };
    let end = NormPoint { x: 1., y: 1. };
    let button = MouseButton::Left;
    for (id, first, mid, last) in [
        ("left", (-256, -36), (-128, 36), (-1, 107)),
        ("main", (0, 0), (96, 54), (191, 107)),
    ] {
        let crop = d
            .observe(CaptureRequest {
                monitor_id: Some(id.into()),
                max_size: Some((48, 27)),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(crop.frame.dimensions(), (48, 27));
        // Replay the shared driver's physical motions through the Win32 16-bit
        // virtual desktop axis. Check the pointer at each press, release and wheel.
        for (action, expected) in [
            (Primitive::Move { point: center }, vec![mid]),
            (
                Primitive::Click {
                    point: end,
                    button,
                    count: 1,
                },
                vec![last, last],
            ),
            (
                Primitive::Drag {
                    from: start,
                    to: center,
                    button,
                },
                vec![first, mid],
            ),
            (
                Primitive::Scroll {
                    target: end,
                    delta: 1,
                },
                vec![last],
            ),
        ] {
            let moving = matches!(action, Primitive::Move { .. });
            d.apply(crop.observation_id, action, CancellationToken::new())
                .await
                .unwrap();
            let mut actual = Vec::new();
            while let std::task::Poll::Ready(Some(event)) = poll!(events.next()) {
                match event.unwrap().kind {
                    InputKind::Motion { dx, dy } => {
                        cursor.0 = decode(cursor.0 + dx as i32, desk.x, desk.width);
                        cursor.1 = decode(cursor.1 + dy as i32, desk.y, desk.height);
                    }
                    InputKind::Button { .. } | InputKind::Scroll { .. } => actual.push(cursor),
                    _ => unreachable!(),
                }
            }
            if moving {
                actual.push(cursor);
            }
            assert_eq!(actual, expected, "{id}");
        }
    }
}

#[test]
fn dirty_union_clips_before_merging_and_upload_skips_gaps() {
    let damage = [
        rect(-1, -2, 3, 3),
        rect(3, 2, 9, 4),
        rect(1, 1, 0, 1),
        rect(8, 1, 1, 1),
    ];
    let mut dst = [0xaa; 48];
    let src = [1, 2, 3, 4].repeat(12);
    let union = win32_plan::dirty_union(4, 3, &damage, |r| {
        win32_plan::copy_bgra(&mut dst, &src, 4, r);
    });
    assert_eq!(union, Some(rect(0, 0, 4, 3)));
    assert_eq!(&dst[..8], &[3, 2, 1, 4, 3, 2, 1, 4]);
    assert_eq!(&dst[8..44], &[0xaa; 36]);
    assert_eq!(&dst[44..], &[3, 2, 1, 4]);
    assert_eq!(
        win32_plan::dirty_union(4, 3, &damage[2..], |_| panic!()),
        None
    );
    assert_eq!(
        win32_plan::dirty_union(4, 3, &[rect(2, 1, 1, 1)], |_| {}),
        Some(rect(2, 1, 1, 1))
    );
}

#[test]
fn pill_hits_only_the_local_interactive_region() {
    let region = Some(rect(7, 5, 20, 12));
    for (x, y) in [(7, 5), (26, 16), (12, 10)] {
        assert!(win32_plan::pill_hit(region, x, y));
        assert!(!win32_plan::pill_hit(None, x, y));
    }
    for (x, y) in [(-1, 5), (6, 5), (7, 4), (27, 5), (7, 17)] {
        assert!(!win32_plan::pill_hit(region, x, y));
    }
}

#[test]
fn explorer_restart_republishes_registration_and_menu_uses_latest_locale() {
    let (status, rx) = tokio::sync::watch::channel(Unavailable);
    let mut registrations = 0;
    for (ok, expected) in [(true, Available), (false, Unavailable), (true, Available)] {
        win32::taskbar_created(&status, || {
            registrations += 1;
            ok
        });
        assert_eq!(*rx.borrow(), expected);
    }
    assert_eq!(registrations, 3);
    let mut panel = overlay::panel::QuickPanel::default();
    panel.settings.locale = i18n::Locale::En;
    assert_eq!(
        win32::labels(&panel),
        ["Quick controls", "Open console", "Quit"]
    );
    panel.settings.locale = i18n::Locale::ZhCn;
    assert_eq!(win32::labels(&panel), ["快捷控制", "打开控制台", "退出"]);
    assert!(win32::replay_label(&panel).is_none());
    let id = uuid::Uuid::new_v4();
    panel.last_trace = Some((id, 42));
    assert_eq!(win32::replay_label(&panel), Some(("回放上次轨迹", id, 42)));
    panel.permission_pending = true;
    assert!(win32::replay_label(&panel).is_none());
}

#[test]
fn tray_recording_entry_tracks_the_acknowledged_snapshot() {
    use deskdive::recording::RecordingState::*;
    use overlay::PanelAction::*;
    let mut panel = overlay::panel::QuickPanel::default();
    panel.settings.locale = i18n::Locale::Ru;
    let catalog = i18n::I18nCatalog::new(panel.settings.locale);
    for (state, label, action) in [
        (Idle, i18n::MsgKey::RecStart, StartRecording),
        (Failed, i18n::MsgKey::RecStart, StartRecording),
        (Recording, i18n::MsgKey::RecStop, StopRecording),
        (ProtectedPaused, i18n::MsgKey::RecStop, StopRecording),
    ] {
        panel.recording.state = state;
        let items = win32::menu_items(&panel);
        assert_eq!(items.last(), Some(&(catalog.text(label), action)));
        assert_eq!(items.len(), 4);
    }
    panel.recording.state = Unavailable;
    assert_eq!(win32::menu_items(&panel).len(), 3);
}

#[test]
fn helmet_has_a_vermilion_shell_dark_port_and_matching_msb_first_mask() {
    for size in [16, 24, 32, 48] {
        let (pixels, mask) = win32::helmet(size);
        let stride = size.div_ceil(16) * 2;
        assert_eq!(pixels.len(), size * size);
        assert_eq!(mask.len(), stride * size);
        assert_eq!(pixels[0], [0; 4]);
        assert_eq!(
            pixels[(size * 3 / 16) * size + size / 2],
            [40, 78, 217, 255]
        );
        assert_eq!(pixels[(size / 2) * size + size / 2], [24, 21, 20, 255]);
        assert!(pixels.iter().any(|p| (1..255).contains(&p[3])));
        for (i, pixel) in pixels.iter().enumerate() {
            let x = i % size;
            let transparent = mask[(i / size) * stride + x / 8] & (0x80 >> (x % 8)) != 0;
            assert_eq!(transparent, pixel[3] == 0);
            assert!(pixel[..3].iter().all(|c| *c <= pixel[3]));
        }
    }
}

#[test]
fn successful_rollback_leaves_the_surrounding_chord_intact() {
    let mut keys = Keys::default();
    keys.press("Ctrl", [0x11], |_, _| Ok::<_, ()>(())).unwrap();
    assert_eq!(
        keys.press("!", [0x10, 0x31], |vk, down| {
            if down && vk == 0x31 {
                Err("failed")
            } else {
                Ok(())
            }
        }),
        Err("failed")
    );
    assert!(!keys.held("!"));
    assert!(keys.held("Ctrl"));
    assert_eq!(keys.strokes().copied().collect::<Vec<_>>(), [0x11]);
}

#[test]
fn partial_rows_use_full_source_stride_and_preserve_alpha() {
    let mut dst = [0; 64];
    let src: Vec<u8> = (0..64).collect();
    let union = win32_plan::dirty_union(4, 4, &[rect(1, 1, 1, 2), rect(3, 2, 8, 1)], |r| {
        win32_plan::copy_bgra(&mut dst, &src, 4, r);
    });
    assert_eq!(union, Some(rect(1, 1, 3, 2)));
    assert_eq!(&dst[20..24], &[22, 21, 20, 23]);
    assert_eq!(&dst[36..48], &[38, 37, 36, 39, 0, 0, 0, 0, 46, 45, 44, 47]);
    assert_eq!(&dst[48..], &[0; 16]);
}

#[test]
fn known_folder_start_id_only_matches_the_registered_id() {
    use win32_plan::{AppTarget, StartApp, app_target, executable, start_app};
    let id = r"{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\notepad.exe";
    assert_eq!(app_target(id).unwrap(), AppTarget::Name(id));
    assert_eq!(executable(id, &[], |_| panic!("not an App Path")), None);
    let mut apps = vec![StartApp {
        name: id.into(),
        id: "Other!App".into(),
    }];
    assert_eq!(start_app(id, &apps), None);
    apps.push(StartApp {
        name: "Notepad".into(),
        id: id.into(),
    });
    assert_eq!(start_app(&id.to_lowercase(), &apps), Some(id));
    for invalid in [r"{bad}\notepad.exe", &format!(r"{id}\..\other.exe")] {
        assert!(app_target(invalid).is_err());
    }
}

#[test]
fn layered_window_swaps_red_blue_once_and_preserves_coverage() {
    let mut dst = [0xff; 8];
    win32_plan::copy_bgra(&mut dst, &[128, 0, 0, 128, 0, 0, 0, 0], 2, rect(0, 0, 2, 1));
    assert_eq!(dst, [0, 0, 128, 128, 0, 0, 0, 0]);
}

mod capture {
    use super::{overlay, rect, support::Harness};
    use deskdive::{
        bench::BenchSession,
        daemon::{LocalIpcClient, watch::Watcher},
        desktop::{CaptureRequest, DesktopBackend, FakeDesktop, MonitorInfo},
        host::{Host, IpcHost, LocalHost},
        models::{DecisionPlan, NoopDecider, SessionMeter},
        overlay::{FakeOverlay, Overlay, hud_snapshot::Exclusion},
    };
    use std::sync::{Arc, atomic::Ordering};
    use tokio_util::sync::CancellationToken;

    fn watcher(desktop: Arc<dyn DesktopBackend>, hud: Arc<dyn Overlay>) -> Watcher {
        Watcher::new(
            &Default::default(),
            DecisionPlan::Local,
            SessionMeter::new(None),
            Arc::new(NoopDecider),
            desktop,
            hud,
        )
    }

    #[test]
    fn sharing_requires_opt_in_and_effective_exclusion_on_all_three_windows() {
        assert!(!overlay::HudOptions::default().share_annotations);
        assert_eq!(Exclusion::verify([true; 3], || true), Exclusion::All);
        assert_eq!(Exclusion::verify([true; 3], || false), Exclusion::Mixed);
        for missing in 0..3 {
            let mut readback = [true; 3];
            readback[missing] = false;
            assert_eq!(
                Exclusion::verify(readback, || unreachable!()),
                Exclusion::Mixed
            );
        }
        assert_eq!(
            Exclusion::verify([false; 3], || unreachable!()),
            Exclusion::None
        );
        #[cfg(not(windows))]
        assert!(matches!(
            overlay::platform_overlay_with_options(overlay::HudOptions {
                share_annotations: true,
                ..Default::default()
            }),
            Err(overlay::OverlayError::Unavailable(_))
        ));
    }

    #[tokio::test]
    async fn watcher_nests_with_foreground_capture_without_replacing_its_pin() {
        let desktop = Arc::new(
            FakeDesktop::with_monitors(vec![MonitorInfo {
                id: "main".into(),
                bounds: rect(-12, 0, 64, 48),
                scale_factor: 1.0,
                primary: true,
                work_area: None,
            }])
            .unwrap(),
        );
        let hud = Arc::new(FakeOverlay::new());
        let watch = watcher(desktop.clone(), hud.clone());
        let first = desktop.observe(Default::default()).await.unwrap();
        let pins = desktop.observation_metadata();
        hud.hide_for_capture().await.unwrap();
        let cancel = CancellationToken::new();
        let (a, b) = tokio::join!(watch.capture(&cancel), watch.capture(&cancel));
        for frame in [a.unwrap(), b.unwrap()] {
            assert_eq!(frame.observation_id, 0);
            assert_eq!(frame.frame, first.frame);
        }
        assert!(hud.is_hidden());
        hud.restore_after_capture().await.unwrap();
        assert!(!hud.is_hidden());
        assert_eq!(desktop.observation_metadata(), pins);
        let next = desktop.observe(Default::default()).await.unwrap();
        assert_eq!(next.observation_id, first.observation_id + 1);
    }

    #[tokio::test(start_paused = true)]
    async fn watcher_balances_failure_timeout_and_cancel_and_refuses_published_ids() {
        let io = Arc::new(Harness::default());
        let watch = watcher(io.clone(), io.clone());
        let cancel = CancellationToken::new();
        // Harness deliberately uses the publishing trait default.
        assert!(watch.capture(&cancel).await.is_none());
        io.fail_capture.store(true, Ordering::Relaxed);
        assert!(watch.capture(&cancel).await.is_none());
        io.fail_capture.store(false, Ordering::Relaxed);
        io.stall_capture.store(true, Ordering::Relaxed);
        assert!(watch.capture(&cancel).await.is_none());
        let mut sample = std::pin::pin!(watch.capture(&cancel));
        assert!(futures::poll!(&mut sample).is_pending());
        cancel.cancel();
        assert!(sample.await.is_none());
        assert!(watch.capture(&cancel).await.is_none());
        assert_eq!(
            *io.trace.lock().unwrap(),
            [
                "hide",
                "observe",
                "restore",
                "hide",
                "observe",
                "restore",
                "hide",
                "observe",
                "capturing",
                "restore",
                "hide",
                "observe",
                "capturing",
                "restore",
            ]
        );
    }

    #[tokio::test]
    async fn local_bench_and_mcp_wait_for_restore_on_success_and_error() {
        let io = Arc::new(Harness::default());
        let host = LocalHost::new(io.start().await);
        let session = BenchSession::Local(&host);
        session.capture(&*io).await.unwrap();
        host.observe(Default::default(), None).await.unwrap();
        io.fail_capture.store(true, Ordering::Relaxed);
        assert!(session.capture(&*io).await.is_err());
        assert!(host.observe(Default::default(), None).await.is_err());
        assert!(
            io.trace
                .lock()
                .unwrap()
                .ends_with(&["hide", "observe", "restore"].repeat(4))
        );
    }

    #[tokio::test]
    async fn observe_only_and_attached_bench_propagate_native_capture_unavailability() {
        let io = Harness::default();
        let remote = IpcHost::new(Arc::new(LocalIpcClient::new("unused")));
        let desktop: &dyn DesktopBackend = &io;
        #[cfg(windows)]
        let external = std::env::var_os("DESKDIVE_TEST_FOREIGN_HUD")
            .map(|_| deskdive::desktop::Win32Desktop::new().unwrap());
        #[cfg(windows)]
        let desktop = external
            .as_ref()
            .map_or(desktop, |d| d as &dyn DesktopBackend);
        for session in [
            BenchSession::Observe(CaptureRequest::default()),
            BenchSession::Attached(&remote, CaptureRequest::default()),
        ] {
            io.fail_capture.store(false, Ordering::Relaxed);
            session.capture(&io).await.unwrap();
            io.fail_capture.store(true, Ordering::Relaxed);
            assert!(matches!(
                session.capture(desktop).await,
                Err(deskdive::bench::BenchError::Desktop(
                    deskdive::desktop::DesktopError::Unavailable(_)
                ))
            ));
        }
    }

    #[cfg(windows)]
    mod native {
        use super::*;
        use deskdive::{
            desktop::{Observation, Win32Desktop},
            overlay::{
                CaptureStrategy, ConfirmPreview, HudContext, HudOptions, HudPresentation,
                NativeOverlay, OverlayShape, PillState, ReviewDetails, ReviewPrompt, Scene,
                TrustedPresentation, hud_snapshot, panel::QuickPanel,
            },
            recording::RecordingState,
        };
        use std::{
            ptr::{null, null_mut},
            time::Duration,
        };
        use windows_sys::{
            Win32::{
                Graphics::{
                    Dwm::DwmFlush,
                    Gdi::{
                        BitBlt, CAPTUREBLT, CLR_INVALID, CreateCompatibleBitmap,
                        CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetPixel, ReleaseDC,
                        SRCCOPY, SelectObject,
                    },
                },
                UI::{HiDpi::*, WindowsAndMessaging::*},
            },
            core::w,
        };

        // Independent screen reader. Deliberately bypass the DeskDive capture
        // guard so this can see the same layered pixels as an external client.
        fn external(x: i32, y: i32) -> [u8; 3] {
            unsafe {
                let previous =
                    SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
                assert!(!previous.is_null());
                assert!(DwmFlush() >= 0);
                let screen = GetDC(null_mut());
                let dc = CreateCompatibleDC(screen);
                let bitmap = CreateCompatibleBitmap(screen, 1, 1);
                let old = SelectObject(dc, bitmap);
                let ok = BitBlt(dc, 0, 0, 1, 1, screen, x, y, SRCCOPY | CAPTUREBLT);
                let color = GetPixel(dc, 0, 0);
                SelectObject(dc, old);
                DeleteObject(bitmap);
                DeleteDC(dc);
                ReleaseDC(null_mut(), screen);
                SetThreadDpiAwarenessContext(previous);
                assert_ne!(ok, 0);
                assert_ne!(color, CLR_INVALID);
                let [r, g, b, _] = color.to_le_bytes();
                [r, g, b]
            }
        }

        fn rgb(frame: &Observation, x: i32, y: i32) -> [u8; 3] {
            let [r, g, b, _] = frame
                .frame
                .get_pixel(x.abs_diff(frame.bounds.x), y.abs_diff(frame.bounds.y))
                .0;
            [r, g, b]
        }

        fn check_windows(passive: bool) {
            let (mut private, mut exposed) = (0, 0);
            unsafe {
                let mut hwnd = null_mut();
                loop {
                    hwnd = FindWindowExW(null_mut(), hwnd, w!("DeskDive.Layer"), null());
                    if hwnd.is_null() {
                        break;
                    }
                    let mut pid = 0;
                    GetWindowThreadProcessId(hwnd, &mut pid);
                    if pid != std::process::id() {
                        continue;
                    }
                    let mut affinity = WDA_NONE;
                    assert_ne!(GetWindowDisplayAffinity(hwnd, &mut affinity), 0);
                    if affinity == WDA_EXCLUDEFROMCAPTURE {
                        private += 1;
                    } else {
                        exposed += 1;
                        assert_eq!(affinity, WDA_NONE);
                        assert!(GetPropW(hwnd, w!("DeskDive.Pill")).is_null());
                        let style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
                        assert_ne!(style & WS_EX_TRANSPARENT, 0);
                        assert_ne!(style & WS_EX_NOACTIVATE, 0);
                        assert_ne!(GetWindowLongW(hwnd, GWL_STYLE) as u32 & WS_DISABLED, 0);
                        assert_ne!(IsWindowVisible(hwnd), 0);
                    }
                }
            }
            assert_eq!((private, exposed), (3, i32::from(passive)));
        }

        async fn exercise(share: bool) {
            let desktop = Arc::new(Win32Desktop::new().unwrap());
            let clean = desktop.observe(Default::default()).await.unwrap();
            let options = HudOptions {
                share_annotations: true,
                ..Default::default()
            };
            let hud = if share {
                NativeOverlay::with_options(options).expect("effective WDA required")
            } else {
                assert!(matches!(
                    NativeOverlay::with_options(options),
                    Err(overlay::OverlayError::Unavailable(_))
                ));
                NativeOverlay::new().unwrap()
            };
            let hud = Arc::new(hud);
            let _recording = hud_snapshot::begin_recording(true);
            let mut panel = QuickPanel::default();
            panel.recording.state = RecordingState::Recording;
            hud.set_quick_panel(panel);
            let mut scene = Scene {
                revision: 1,
                bounds: clean.bounds,
                shapes: vec![],
                pill: PillState::Running,
            };
            hud.present(scene.clone()).await.unwrap();
            if share {
                check_windows(false);
                hud.toggle_quick_panel();
            }
            let (x, y) = (96, 320);
            scene.shapes.push(OverlayShape::Box {
                bounds: rect(x, y - 32, 64, 64),
            });
            hud.present(scene.clone()).await.unwrap();
            let baseline = rgb(&clean, x, y);
            let marked = external(x, y);
            assert_ne!(marked, baseline);
            // The child has neither the visibility callback nor a HUD snapshot.
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "capture::observe_only_and_attached_bench_propagate_native_capture_unavailability"])
                .env("DESKDIVE_TEST_FOREIGN_HUD", "1")
                .output().unwrap();
            assert!(
                child.status.success()
                    && String::from_utf8_lossy(&child.stdout).contains("1 passed"),
                "{child:?}"
            );
            if share {
                check_windows(true);
                let snapshot = hud_snapshot::for_recording(true).unwrap().unwrap();
                for layer in [&snapshot.pill, &snapshot.panel] {
                    let (bounds, _) = layer.as_ref().unwrap();
                    let cx = bounds.x + (bounds.width / 2) as i32;
                    let cy = bounds.y + (bounds.height / 2) as i32;
                    assert_eq!(external(cx, cy), rgb(&clean, cx, cy));
                }
            }
            assert!(hud_snapshot::for_recording(false).is_err());
            hud.hide_for_capture().await.unwrap();
            hud.hide_for_capture().await.unwrap();
            assert_eq!(hud.hud_diagnostics().unwrap().1, CaptureStrategy::Hide);
            hud.restore_after_capture().await.unwrap();
            assert_eq!(external(x, y), baseline);
            assert!(hud_snapshot::for_recording(false).is_err());
            hud.restore_after_capture().await.unwrap();
            assert_eq!(external(x, y), marked);

            let failed = Arc::new(Harness::default());
            failed.fail_capture.store(true, Ordering::Relaxed);
            let watch = watcher(failed.clone(), hud.clone());
            let cancel = CancellationToken::new();
            assert!(watch.capture(&cancel).await.is_none());
            assert_eq!(external(x, y), marked);
            failed.fail_capture.store(false, Ordering::Relaxed);
            failed.stall_capture.store(true, Ordering::Relaxed);
            let mut sample = std::pin::pin!(watch.capture(&cancel));
            assert!(futures::poll!(&mut sample).is_pending());
            cancel.cancel();
            assert!(sample.await.is_none());
            assert_eq!(external(x, y), marked);

            let remote = IpcHost::new(Arc::new(LocalIpcClient::new("unused")));
            let watch = watcher(desktop.clone(), hud.clone());
            let cancel = CancellationToken::new();
            let (sample, foreground) =
                tokio::join!(watch.capture(&cancel), desktop.observe(Default::default()));
            let sample = sample.unwrap();
            assert_eq!(sample.observation_id, 0);
            for frame in [
                sample,
                foreground.unwrap(),
                BenchSession::Observe(Default::default())
                    .capture(&*desktop)
                    .await
                    .unwrap(),
                BenchSession::Attached(&remote, Default::default())
                    .capture(&*desktop)
                    .await
                    .unwrap(),
            ] {
                assert_eq!(rgb(&frame, x, y), baseline);
            }
            assert_eq!(external(x, y), marked);

            if share {
                let prompt = ReviewPrompt {
                    review_id: 1,
                    presentation_id: 9,
                    details: ReviewDetails::from_summary("review ".repeat(200)),
                    deadline: tokio::time::Instant::now() + Duration::from_secs(30),
                };
                scene.pill = PillState::Reviewing(prompt.clone());
                let context = HudContext {
                    presentation: HudPresentation::Trusted(TrustedPresentation::DesktopReview {
                        prompt,
                        preview: Some(ConfirmPreview::drag((x, y), (x + 100, y))),
                    }),
                    ..Default::default()
                };
                hud.present_hud(scene, context).await.unwrap();
                check_windows(false);
                assert_eq!(external(x, y), baseline);
                assert_eq!(external(x + 50, y), rgb(&clean, x + 50, y));
                hud.hide_for_capture().await.unwrap();
                hud.restore_after_capture().await.unwrap();
                check_windows(false);
            }
        }

        #[tokio::test]
        #[ignore = "requires a static interactive Windows desktop with effective WDA"]
        async fn effective_wda_exposes_only_passive_pixels_to_layered_gdi() {
            exercise(true).await;
        }

        #[tokio::test]
        #[ignore = "requires a static interactive Windows desktop without effective WDA"]
        async fn ineffective_wda_refuses_sharing_and_hides_every_layer_for_gdi() {
            exercise(false).await;
        }
    }
}
