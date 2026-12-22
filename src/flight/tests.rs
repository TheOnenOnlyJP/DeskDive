use image::{Rgba, RgbaImage};

use super::*;
use crate::{
    control::{Action, Update},
    desktop::Observation,
};

fn recorder(settings: FlightSettings) -> (tempfile::TempDir, Recorder) {
    let root = tempfile::tempdir().unwrap();
    let recorder = Recorder::start(&settings, root.path(), json!({"version": VERSION})).unwrap();
    (root, recorder)
}

const WAIT: Duration = Duration::from_secs(10);

fn events(recorder: &Recorder) -> Vec<Value> {
    recorder.flush(WAIT);
    fs::read_to_string(recorder.inner.dir.join(EVENTS))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn frames(recorder: &Recorder) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(recorder.inner.dir.join(FRAMES))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn rect(x: i32, y: i32, width: u32, height: u32) -> Rect {
    Rect {
        x,
        y,
        width,
        height,
    }
}

fn observation(id: u64, bounds: Rect, frame: RgbaImage) -> Observation {
    Observation {
        observation_id: id,
        captured_at: Instant::now(),
        bounds,
        frame: Arc::new(frame),
        monitors: vec![],
        active_window: None,
        pointer: None,
    }
}

#[test]
fn events_are_readable_at_once_and_lost_ones_are_counted() {
    let (_root, recorder) = recorder(FlightSettings::default());
    let id = recorder.event("first", json!({"value": "a\nb"}));
    recorder.event_later("second", || json!({}));
    recorder.inner.dropped_events.store(3, Ordering::Relaxed);
    recorder.event("third", json!({"x": 1}));
    let events = events(&recorder);
    assert_eq!(events[0]["kind"], "session");
    assert_eq!(events[0]["version"], 1);
    let session = events[0]["session_id"].as_str().unwrap();
    assert!(store::is_session(session), "{session}");
    let first = events.iter().find(|e| e["id"] == id).unwrap();
    assert_eq!(
        (&first["kind"], &first["value"]),
        (&json!("first"), &json!("a\nb"))
    );
    let kinds: Vec<_> = events.iter().map(|e| e["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds.iter().filter(|kind| **kind == "gap").count(), 1);
    assert_eq!(kinds.last(), Some(&"third"));
    let gap = events.iter().find(|e| e["kind"] == "gap").unwrap();
    assert_eq!(gap["dropped_events"], 3);
    // The identity comes first in the raw text too.
    let text = fs::read_to_string(recorder.inner.dir.join(EVENTS)).unwrap();
    assert!(text.lines().all(|line| line.starts_with(r#"{"id":"#)));
}

#[test]
fn a_header_names_the_route_but_no_endpoint_or_credential() {
    let app = AppConfig::from_toml_str(
        r#"
        version = 1
        [routing]
        brain = "live"
        [providers.live]
        kind = "gemini-live"
        endpoint = "wss://private.example/v1"
        api_key_env = "PRIVATE_KEY_NAME"
        vision_max_edge = 3840
        vision_detail = "high"
        "#,
    )
    .unwrap();
    let monitor = MonitorInfo {
        id: "G9".into(),
        bounds: rect(0, 0, 5120, 1440),
        scale_factor: 1.25,
        primary: true,
        work_area: None,
    };
    let header = header(&app, &[monitor]);
    assert_eq!(header["config"]["brain"]["kind"], "gemini-live");
    assert_eq!(header["config"]["vision_max_edge"], 3840);
    assert_eq!(header["config"]["pacing"], "standard");
    assert_eq!(header["monitors"][0]["dpi"], 120.);
    assert!(!header["os_build"].as_str().unwrap().is_empty());
    let text = header.to_string();
    assert!(!text.contains("private.example") && !text.contains("PRIVATE_KEY_NAME"));
}

#[test]
fn tool_arguments_keep_labels_and_numbers_but_never_typed_text() {
    let secret = "hunter2 correct horse";
    for (args, kept) in [
        (json!({"text": secret}), json!({"text": {"char_len": 21}})),
        // A model can also send a PIN as a number.
        (json!({"text": 98_765}), json!({"text": {"char_len": 5}})),
        (
            json!({"target": {"query": "Save in Notepad"}, "count": 2, "button": "left"}),
            json!({"target": {"query": "Save in Notepad"}, "count": 2, "button": "left"}),
        ),
        (json!({"target": "Save"}), json!({"target": "Save"})),
        (
            json!({"target": {"point": {"x": 0.5, "y": 743}}}),
            json!({"target": {"point": {"x": 0.5, "y": 743}}}),
        ),
        (
            json!({"steps": [{"type_text": {"text": secret}}, {"press_key": {"chord": ["Ctrl", "s"]}}]}),
            json!({"steps": [{"type_text": {"text": {"char_len": 21}}}, {"press_key": {"chord": "Ctrl+s"}}]}),
        ),
        (
            json!({"chord": ["h", "u", "n"]}),
            json!({"chord": {"keys": 3}}),
        ),
        (
            json!({"intent": "clipboard_paste", "target": secret, "expected_effect": secret}),
            json!({"intent": "clipboard_paste", "target": {"char_len": 21}, "expected_effect": {"char_len": 21}}),
        ),
        (
            json!({"intent": "open_url", "target": "https://u:p@example.com/a?token=hunter2#hunter2"}),
            json!({"intent": "open_url", "target": "https://example.com/a"}),
        ),
        (
            json!({"intent": "focus_window", "target": "Notepad"}),
            json!({"intent": "focus_window", "target": "Notepad"}),
        ),
        (json!({"hunter2": secret}), json!({"extra_fields": 1})),
        (json!({"x": secret}), json!({"x": {"char_len": 21}})),
        (
            json!({"target": {"query": "sk-hunter2"}}),
            json!({"target": {"query": {"char_len": 10}}}),
        ),
    ] {
        let recorded = privacy::args(&args);
        assert_eq!(recorded, kept);
        assert!(!recorded.to_string().contains("hunter2"));
    }
    let typed = attempt::describe(&Update::Ready(Action::Text(secret.into())));
    assert_eq!(typed, json!({"type": "text", "char_len": 21}));
}

#[test]
fn bookmarks_are_found_across_packets_and_only_as_whole_words() {
    let hear = |parts: &[&str]| {
        let mut heard = String::new();
        parts
            .iter()
            .filter_map(|part| {
                heard.push_str(part);
                privacy::bookmark(&mut heard)
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(hear(&["No, fl", "ag", " that", " one"]), ["flag that"]);
    assert_eq!(hear(&["Bookmark that!"]), ["bookmark that"]);
    assert!(hear(&["the red flag", " thatcher"]).is_empty());
    assert!(hear(&["unflag that"]).is_empty());
    assert!(hear(&["flag", " the row that"]).is_empty());
    let long = "word ".repeat(100);
    assert_eq!(hear(&[&long, "flag that"]), ["flag that"]);
}

#[test]
fn a_bookmark_marks_the_previous_action_and_keeps_the_session() {
    let (_root, recorder) = recorder(FlightSettings::default());
    recorder.tool_received("call-1", 7);
    let update = Update::Ready(Action::Key {
        chord: vec!["Enter".into()],
    });
    let attempt = recorder.begin(&update, Some("call-1"), 2, 99);
    attempt.finish(&Ok(crate::control::ResultMsg::Failed("private".into())));
    recorder.transcript("flag that");
    let events = events(&recorder);
    let action = events.iter().find(|e| e["kind"] == "action").unwrap();
    assert_eq!(action["command_id"], "call-1");
    // The Brain numbers its own turns. They belong to the call.
    assert_eq!(
        (&action["turn"], &action["generation"]),
        (&json!(7), &json!(2))
    );
    assert!(action["waterfall"]["tool_rx_ms"].is_number());
    assert!(!action.to_string().contains("private"));
    let flag = events.iter().find(|e| e["kind"] == "flag").unwrap();
    assert_eq!(flag["attempt_id"], action["attempt_id"]);
    assert!(recorder.inner.dir.join(FLAGGED).exists());
}

#[test]
fn crops_are_native_centered_and_black_over_protected_fields() {
    let frame = RgbaImage::from_fn(5120, 1440, |x, y| {
        Rgba([(x / 32) as u8, (y / 8) as u8, 200, 255])
    });
    let obs = observation(1, rect(-5120, 0, 5120, 1440), frame.clone());
    let (area, crop) = images::crop(&obs, (-2560, 720), &[rect(-2600, 700, 80, 30)]).unwrap();
    assert_eq!(area, rect(-3040, 400, 960, 640));
    assert_eq!(crop.dimensions(), (960, 640));
    assert_eq!(crop.get_pixel(0, 0), frame.get_pixel(2080, 400));
    let at = |x: i32, y: i32| *crop.get_pixel((x + 3040) as u32, (y - 400) as u32);
    for (x, y) in [(-2600, 700), (-2521, 729), (-2560, 715)] {
        assert_eq!(at(x, y), Rgba([0, 0, 0, 255]));
    }
    assert_ne!(at(-2610, 700), Rgba([0, 0, 0, 255]));
    // Edges move the crop instead of shrinking it.
    let (area, _) = images::crop(&obs, (-1, 1439), &[]).unwrap();
    assert_eq!(area, rect(-960, 800, 960, 640));
    assert!(images::crop(&obs, (10, 10), &[]).is_none());
    // A reduced capture still maps back to desktop pixels.
    let small = observation(2, rect(0, 0, 5120, 1440), RgbaImage::new(2560, 720));
    let (area, crop) = images::crop(&small, (2560, 720), &[]).unwrap();
    assert_eq!(crop.dimensions(), (960, 640));
    assert_eq!(area, rect(1600, 80, 1920, 1280));
}

fn wire(base64: &str, denied: bool, turn: u64) -> WireImage<'_> {
    WireImage {
        base64,
        size: (3840, 1080),
        source: (5120, 1440),
        resize_passes: 1,
        jpeg_bytes: 4,
        media_resolution: Some("MEDIA_RESOLUTION_HIGH"),
        view: "screen",
        frame: Some(FrameRef {
            observation_id: 9,
            // Far outside every real display, so no live window is on it.
            bounds: rect(100_000, 0, 5120, 1440),
            captured_at: Instant::now(),
            denied,
        }),
        generation: 1,
        turn,
        superseded: 2,
    }
}

#[test]
fn the_exact_upload_is_saved_unless_the_screen_shows_something_protected() {
    let (_root, recorder) = recorder(FlightSettings::default());
    // Arbitrary bytes prove that nothing is encoded again.
    let base64 = "/9j/4A==";
    recorder.wire_image(&wire(base64, false, 1));
    recorder.wire_image(&wire(base64, true, 1));
    recorder.flush(WAIT);
    let saved = frames(&recorder);
    assert_eq!(saved.len(), 1);
    let bytes = fs::read(recorder.inner.dir.join(FRAMES).join(&saved[0])).unwrap();
    assert_eq!(bytes, [0xff, 0xd8, 0xff, 0xe0]);
    let target = recorder.in_brain_image(rect(100_400, 100, 80, 20)).unwrap();
    assert_eq!(
        (&target["x"], &target["width"], &target["height"]),
        (&json!(300.), &json!(60.), &json!(15.))
    );
    assert!(recorder.in_brain_image(rect(0, 0, 10, 10)).is_none());

    // A later scan finds a password field on the screen that was uploaded.
    recorder.password_fields(true, Some(1));
    recorder.wire_image(&wire(base64, false, 1));
    recorder.flush(WAIT);
    assert!(frames(&recorder).is_empty());
    recorder.password_fields(false, Some(2));
    recorder.wire_image(&wire(base64, false, 2));
    recorder.flush(WAIT);
    assert_eq!(frames(&recorder).len(), 1);

    let events = events(&recorder);
    let images: Vec<_> = events
        .iter()
        .filter(|e| e["kind"] == "wire_image")
        .collect();
    assert_eq!(images[0]["scale"], 0.75);
    assert_eq!(images[0]["base64_bytes"], 8);
    assert_eq!(images[0]["media_resolution"], "MEDIA_RESOLUTION_HIGH");
    assert_eq!(images[0]["file"], saved[0]);
    let omitted: Vec<_> = images.iter().map(|e| &e["file_omitted"]).collect();
    assert_eq!(
        omitted,
        [
            &Value::Null,
            &json!("denylist"),
            &json!("password_field"),
            &Value::Null
        ]
    );
}

#[test]
fn disabled_images_leave_only_events() {
    let (_root, recorder) = recorder(FlightSettings {
        save_images: false,
        ..Default::default()
    });
    recorder.wire_image(&wire("/9j/4A==", false, 1));
    let events = events(&recorder);
    assert_eq!(events[1]["file_omitted"], "save_images_off");
    assert!(frames(&recorder).is_empty());
}

#[test]
fn a_busy_image_lane_drops_crops_without_waiting() {
    let (_root, recorder) = recorder(FlightSettings::default());
    recorder.inner.pending_images.store(9, Ordering::Relaxed);
    let update = Update::Ready(Action::Wait(Duration::ZERO));
    let attempt = recorder.begin(&update, None, 1, 1);
    attempt.target((50, 50), None);
    let bounds = rect(0, 0, 200, 200);
    attempt.screens(&observation(1, bounds, RgbaImage::new(200, 200)), None);
    recorder.inner.pending_images.store(0, Ordering::Relaxed);
    let events = events(&recorder);
    let crops = events.iter().find(|e| e["kind"] == "crops").unwrap();
    assert_eq!(crops["omitted"], "queue_full");
    assert!(events.iter().any(|e| e["dropped_images"] == 1));
}

fn session(root: &Path, name: &str, frames: &[(&str, usize)], flagged: bool) -> PathBuf {
    let dir = root.join(name);
    fs::create_dir_all(dir.join(FRAMES)).unwrap();
    fs::write(dir.join(EVENTS), [b'x'; 100]).unwrap();
    for (frame, bytes) in frames {
        fs::write(dir.join(FRAMES).join(frame), vec![0; *bytes]).unwrap();
    }
    if flagged {
        fs::write(dir.join(FLAGGED), "").unwrap();
    }
    dir
}

#[test]
fn pruning_removes_the_oldest_data_first_and_keeps_flagged_sessions() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let old = session(root, "20260101-000000-aaaaaaaa", &[("1.jpg", 1000)], false);
    let kept = session(root, "20260102-000000-bbbbbbbb", &[("1.jpg", 1000)], true);
    let newer = session(root, "20260103-000000-cccccccc", &[("1.jpg", 1000)], false);
    let current = session(
        root,
        "20260104-000000-dddddddd",
        &[("1.jpg", 1000), ("2.jpg", 1000)],
        false,
    );
    let foreign = session(root, "my notes", &[("1.jpg", 9000)], false);
    let limits = |max_bytes| store::Limits {
        max_bytes,
        retention: Duration::from_secs(86_400),
    };
    let now = SystemTime::now();
    let prune = |max, flags: &[_], now| store::prune(&current, &limits(max), flags, now).unwrap();
    // Three sessions with 1100 bytes and one with 2100.
    assert_eq!(prune(5400, &[], now), 5400);
    assert_eq!(prune(5399, &[], now), 4300);
    assert!(!old.exists() && newer.exists());
    // The current session loses its oldest frames last of all.
    assert_eq!(prune(2300, &[], now), 2200);
    assert!(!newer.exists() && kept.exists());
    assert_eq!(fs::read_dir(current.join(FRAMES)).unwrap().count(), 1);
    // Frames right before a bookmark stay even if the limit is exceeded.
    assert_eq!(prune(10, &[now], now), 2200);
    // Age removes a session whatever its size, but never a flagged one.
    let expired = session(root, "20260103-000000-eeeeeeee", &[], false);
    let later = now + Duration::from_secs(3 * 86_400);
    prune(u64::MAX, &[], later);
    assert!(!expired.exists() && kept.exists() && current.exists());
    assert!(foreign.join(FRAMES).join("1.jpg").exists());
    assert_eq!(store::find(root, None).unwrap(), current);
    assert_eq!(store::find(root, Some("bbbbbbbb")).unwrap(), kept);
    assert!(store::find(root, Some("2026")).is_err());
    assert!(store::find(root, Some("../my notes")).is_err());
}

#[test]
fn timestamps_and_session_names_are_utc() {
    let time = SystemTime::UNIX_EPOCH + Duration::from_millis(1_798_000_496_789);
    assert_eq!(store::utc(time), "2026-12-23T04:34:56.789Z");
    assert!(store::session_id(time).starts_with("20261223-043456-"));
    let leap = SystemTime::UNIX_EPOCH + Duration::from_secs(1_709_164_800);
    assert_eq!(store::utc(leap), "2024-02-29T00:00:00.000Z");
}

/// One attempt as the recorder writes it. `changes` override single records.
fn case(changes: &[(&str, Value)]) -> (String, String) {
    let window = json!({"hwnd": 5, "app_name": "notepad.exe", "elevated": false,
        "controls_admitted": 9, "not_started": false, "hit_deadline": false, "hit_cap": false});
    let mut records = vec![
        ("wire_image", json!({"scale": 0.75})),
        (
            "tool_call",
            json!({"command_id": "c", "tool": "click", "args": {"target": {"query": "Save"}}, "wire_event": 0}),
        ),
        (
            "uia_resolve",
            json!({"attempt_id": 1, "command_id": "c", "scan_event": 40, "outcome": "found",
                "windows": [window], "filtered_matches": [], "app_hint": null,
                "scans": [{"elapsed_ms": 90.0}, {"elapsed_ms": 60.5}],
                "candidates": [{"name": "Save", "score": {"total": 106}, "bounds": {"height": 30}}]}),
        ),
        (
            "click_probe",
            json!({"attempt_id": 1, "requested": [10, 10], "cursor": [10, 11], "hwnd": 5,
                "app": "notepad.exe", "matches_uia_hwnd": true, "target_was_foreground": true}),
        ),
        (
            "action",
            json!({"attempt_id": 1, "command_id": "c", "status": "verified", "verdict": "uncertain",
                "action": {"type": "click", "target": {"query": "Save"}},
                "unverified_cause": "verified_uncertain", "resolved_by": "local",
                "comparison": {"roi_result": "unchanged", "dirty_rect": null},
                "ms_from_button_up_to_after_capture": 400.0,
                "waterfall": {"tool_rx_ms": 1000.0, "down_ms": 1250.5}, "finished_ms": 1900.0}),
        ),
    ];
    for (kind, change) in changes {
        let Some((_, record)) = records.iter_mut().find(|(name, _)| name == kind) else {
            records.push((kind, change.clone()));
            continue;
        };
        for (key, value) in change.as_object().unwrap() {
            record[key] = value.clone();
        }
    }
    let text: String = records
        .iter()
        .enumerate()
        .map(|(id, (kind, body))| line(id as u64, 0., SystemTime::now(), kind, body))
        .collect();
    let report = report::build(&report::Events::parse(&text), None);
    let row = report["actions"].as_array().unwrap().last().unwrap();
    assert_eq!(row["action"], "click \"Save\"");
    (
        row["class"].as_str().unwrap().into(),
        row["note"].as_str().unwrap().into(),
    )
}

#[test]
fn each_failure_has_its_own_class() {
    let missing = (
        "action",
        json!({"status": "error", "error": "target_not_found"}),
    );
    let attempt = |value: Value| {
        let mut value = value;
        value["attempt_id"] = json!(1);
        value
    };
    let window = |changes: Value| {
        let mut window = json!({"hwnd": 5, "app_name": "regedit.exe"});
        for (key, value) in changes.as_object().unwrap() {
            window[key] = value.clone();
        }
        json!([window])
    };
    type Changes = Vec<(&'static str, Value)>;
    let cases: Vec<(&str, Changes, &str)> = vec![
        ("ok", vec![("action", json!({"verdict": "confirmed"}))], ""),
        (
            "ok",
            vec![("action", json!({"comparison": {"dirty_rect": {"x": 1}}}))],
            "outside",
        ),
        ("wrong_match", vec![], "no visible effect"),
        (
            "wrong_match",
            vec![
                ("action", json!({"verdict": "confirmed"})),
                ("flag", json!({"attempt_id": 1})),
            ],
            "voice",
        ),
        (
            "verified_too_early",
            vec![(
                "action",
                json!({"ms_from_button_up_to_after_capture": 71.0}),
            )],
            "71 ms",
        ),
        (
            "activation_only",
            vec![("click_probe", json!({"target_was_foreground": false}))],
            "background",
        ),
        (
            "missed_pixel",
            vec![("click_probe", json!({"cursor": [40, 10]}))],
            "30, 0 px",
        ),
        (
            "covered_at_click",
            vec![(
                "click_probe",
                json!({"matches_uia_hwnd": false, "app": "deskdive.exe"}),
            )],
            "deskdive.exe",
        ),
        (
            "elevated",
            vec![(
                "uia_resolve",
                json!({"windows": window(json!({"elevated": true}))}),
            )],
            "administrator",
        ),
        (
            "elevated",
            vec![
                missing.clone(),
                (
                    "uia_resolve",
                    json!({"windows": window(json!({"elevated": true, "controls_admitted": 0}))}),
                ),
            ],
            "regedit.exe",
        ),
        (
            "filtered_out",
            vec![
                missing.clone(),
                (
                    "uia_resolve",
                    json!({"filtered_matches": [{"name": "Save", "reason": "occluded", "covered_by": "deskdive.exe"}]}),
                ),
            ],
            "occluded by deskdive.exe",
        ),
        (
            "scan_incomplete",
            vec![
                missing.clone(),
                (
                    "uia_resolve",
                    json!({"windows": window(json!({"hit_deadline": true}))}),
                ),
            ],
            "hit_deadline",
        ),
        (
            "ambiguous",
            vec![("action", json!({"status": "error", "error": "ambiguous"}))],
            "106",
        ),
        (
            "image_illegible",
            vec![
                missing.clone(),
                (
                    "uia_resolve",
                    json!({"candidates": [{"name": "Safe", "score": {"total": 30}, "bounds": {"height": 9}}]}),
                ),
            ],
            "7 px",
        ),
        ("target_not_found", vec![missing], "best was"),
        (
            "taken_over",
            vec![(
                "pause",
                attempt(json!({"input": "mouse_deadband", "distance_px": 40.})),
            )],
            "40 px",
        ),
        (
            "awaiting_review",
            vec![
                ("action", json!({"status": "cancelled"})),
                ("pause", attempt(json!({"input": "awaiting_review"}))),
            ],
            "cancelled",
        ),
        (
            "call_rejected",
            vec![(
                "tool_rejected",
                json!({"command_id": "c", "code": "TARGET_MODE_MISMATCH", "stage": "validate"}),
            )],
            "TARGET_MODE_MISMATCH",
        ),
        (
            "other",
            vec![(
                "action",
                json!({"unverified_cause": "after_capture_failed"}),
            )],
            "after_capture_failed",
        ),
    ];
    for (class, changes, note) in cases {
        let (actual, explanation) = case(&changes);
        assert_eq!(actual, class, "{explanation}");
        assert!(explanation.contains(note), "{class}: {explanation}");
    }
}

#[test]
fn a_report_survives_a_half_written_record_and_finds_the_snapshot() {
    let mut text = line(
        0,
        0.,
        SystemTime::now(),
        "session",
        &json!({"session_id": "s"}),
    );
    let records = [
        (
            "uia_scan",
            json!({"attempt_id": 1, "query": "Save", "scan": {"windows": []}}),
        ),
        (
            "uia_resolve",
            json!({"attempt_id": 1, "scan_event": 1, "candidates": []}),
        ),
        (
            "action",
            json!({"attempt_id": 1, "status": "executed", "action": {"type": "text", "char_len": 4}}),
        ),
    ];
    for (id, (kind, body)) in records.iter().enumerate() {
        text += &line(id as u64 + 1, 0., SystemTime::now(), kind, body);
    }
    text += r#"{"id":9,"kind":"act"#;
    let events = report::Events::parse(&text);
    // The scan, its ranking and the action all lead to the same snapshot.
    for id in 1..=3 {
        assert_eq!(events.scan(id).unwrap().0, "Save");
    }
    assert!(events.scan(9).is_err());
    let report = report::build(&events, Some(5));
    assert_eq!(report["classes"], json!({"ok": 1}));
    let table = report::render(&report);
    assert!(
        table.contains("text (4 chars)") && table.contains("1  ok"),
        "{table}"
    );
}
