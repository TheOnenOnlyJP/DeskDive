use std::sync::Arc;

use futures::{StreamExt, TryStreamExt, stream};

use super::*;
use crate::desktop::{DesktopBackend, NormPoint, Win32Desktop};
use crate::models::{Motor, MotorEvent, MotorGoal, Target};

/// Read-only: it lists controls and moves no input.
/// `cargo test --lib live_desktop_controls -- --ignored --nocapture`
#[tokio::test]
#[ignore = "requires an interactive Windows desktop with open applications"]
async fn live_desktop_controls_map_to_physical_pixels() {
    let desktop = Win32Desktop::new().unwrap();
    let obs = desktop.observe(Default::default()).await.unwrap();
    let screen = obs.bounds;
    println!("Desktop {screen:?}");
    for m in &obs.monitors {
        println!("  {} {:?} at {}x", m.id, m.bounds, m.scale_factor);
    }
    // Let applications build their trees, then measure a warm scan.
    scan(screen, ScanOptions::default()).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let started = Instant::now();
    let scan = scan(screen, ScanOptions::default()).await.unwrap();
    let elapsed = started.elapsed();
    println!(
        "{} controls and labels in {} windows, {elapsed:?}",
        scan.elements.len(),
        scan.windows.len()
    );
    for (index, window) in scan.windows.iter().enumerate() {
        let all = scan.elements.iter().filter(|e| e.window == index);
        let controls = all.clone().filter(|e| !e.kind.is_content()).count();
        println!(
            "  {controls:3} controls + {:3} labels  {}{}",
            all.count() - controls,
            window.app,
            if window.foreground { " (active)" } else { "" }
        );
    }
    assert!(!scan.elements.is_empty());
    assert!(elapsed < SCAN_BUDGET + std::time::Duration::from_millis(100));
    let mut worst = 0;
    for element in &scan.elements {
        let b = element.bounds;
        assert_eq!(b.intersection(screen), Some(b), "{element:?}");
        let point = crate::models::motor::center(b, screen).unwrap();
        let NormPoint { x, y } = point;
        assert!((0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y));
        let (px, py) = point.to_pixel(screen).unwrap();
        assert!(b.contains(px, py), "{element:?} -> ({px}, {py})");
        worst = worst
            .max((2 * (px - b.x) - (b.width as i32 - 1)).abs())
            .max((2 * (py - b.y) - (b.height as i32 - 1)).abs());
    }
    println!(
        "Largest distance from a true center: {} px",
        f64::from(worst) / 2.
    );
    assert!(worst <= 1);

    // Ask Windows independently what is under each target pixel.
    let targets: Vec<_> = scan
        .elements
        .iter()
        .filter(|e| !e.kind.is_content() && !e.name.is_empty())
        .cloned()
        .collect();
    let total = targets.len();
    let hits = tokio::task::spawn_blocking(move || {
        let walker = Walker::new().unwrap();
        targets
            .iter()
            .filter(|element| {
                let point = crate::models::motor::center(element.bounds, screen).unwrap();
                let (x, y) = point.to_pixel(screen).unwrap();
                // Chromium answers from its previous hit test and refines it later.
                (0..4).any(|attempt| {
                    std::thread::sleep(std::time::Duration::from_millis(15 * attempt));
                    walker.is_at(element, x, y)
                })
            })
            .count()
    })
    .await
    .unwrap();
    println!("Hit test: {hits} of {total} named controls are at their target pixel");
    assert!(hits * 10 >= total * 9);

    let motor = crate::models::motor::build(&toml::from_str("adapter='uia'").unwrap(), None);
    let motor: Arc<dyn Motor> = motor.unwrap();
    for query in [
        "Start button",
        "Start in taskbar",
        "Search in taskbar",
        "no such control",
    ] {
        let started = Instant::now();
        let goal = MotorGoal::Locate {
            query: Target::Query(query.into()),
        };
        let ctx = crate::models::Ctx {
            budget: None,
            memory: Default::default(),
            execution_mode: Default::default(),
            command_origin: None,
            session_id: "live".into(),
            generation_id: 1,
            deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(5),
            cancellation_token: Default::default(),
        };
        let events: Vec<_> = motor
            .run(ctx, goal, stream::iter([obs.clone()]).boxed())
            .try_collect()
            .await
            .unwrap();
        let elapsed = started.elapsed();
        match &events[0] {
            MotorEvent::Target { point, bounds, .. } => println!(
                "  {query:?} -> pixel {:?}, NormPoint ({:.5}, {:.5}), {:?}, {elapsed:?}",
                point.to_pixel(screen).unwrap(),
                point.x,
                point.y,
                bounds.unwrap()
            ),
            other => println!("  {query:?} -> {other:?}, {elapsed:?}"),
        }
    }
}
