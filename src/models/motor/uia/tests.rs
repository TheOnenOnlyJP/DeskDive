use std::sync::Arc;

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    time::Instant,
};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::{desktop::MonitorInfo, models::Target};

/// A 49-inch 32:9 display.
const G9: Rect = Rect {
    x: 0,
    y: 0,
    width: 5120,
    height: 1440,
};

fn rect(x: i32, y: i32, width: u32, height: u32) -> Rect {
    Rect {
        x,
        y,
        width,
        height,
    }
}

fn element(window: usize, kind: Kind, name: &str, bounds: Rect) -> Element {
    Element {
        name: name.into(),
        automation_id: String::new(),
        kind,
        window,
        bounds,
    }
}

/// Chrome is active on the left half. Notepad is beside it on the right half.
fn side_by_side(elements: Vec<Element>) -> Scan {
    let window = |title: &str, app: &str, foreground, x| Window {
        title: title.into(),
        app: app.into(),
        foreground,
        bounds: rect(x, 0, 2560, 1380),
    };
    Scan {
        windows: vec![
            window("Issues - Google Chrome", "chrome.exe", true, 0),
            window("notes.txt - Notepad", "Notepad.exe", false, 2560),
        ],
        elements,
        ..Default::default()
    }
}

fn found<'a>(scan: &'a Scan, query: &str) -> Option<(&'a str, i32)> {
    let query = Query::parse(query, &scan.windows);
    match decide(&query.rank(scan)) {
        Match::Found(element) => Some((&element.name, element.bounds.x)),
        _ => None,
    }
}

fn ambiguous(scan: &Scan, query: &str) -> usize {
    match decide(&Query::parse(query, &scan.windows).rank(scan)) {
        Match::Ambiguous(close) => close.len(),
        other => panic!("{query}: {other:?}"),
    }
}

#[test]
fn window_hints_select_one_of_two_side_by_side_applications() {
    let scan = side_by_side(vec![
        element(0, Kind::Button, "Save", rect(100, 100, 80, 30)),
        element(1, Kind::Button, "Save", rect(2700, 100, 80, 30)),
        element(1, Kind::MenuItem, "Format", rect(2800, 40, 80, 30)),
    ]);
    assert_eq!(found(&scan, "Save"), Some(("Save", 100)), "active window");
    for query in [
        "Save in Notepad",
        "save button in the notepad window",
        "Save in notes.txt",
    ] {
        assert_eq!(found(&scan, query), Some(("Save", 2700)), "{query}");
    }
    assert_eq!(found(&scan, "Save in Google Chrome"), Some(("Save", 100)));
    // A better name wins over the active window.
    assert_eq!(found(&scan, "Format menu"), Some(("Format", 2800)));
    // A named application without a window never redirects the click.
    assert_eq!(found(&scan, "Save in Slack"), None);
    assert_eq!(found(&scan, "Format in Chrome"), None);
}

#[test]
fn words_that_do_not_name_a_window_stay_in_the_label() {
    let scan = side_by_side(vec![
        element(0, Kind::Hyperlink, "Sign in", rect(100, 100, 80, 30)),
        element(0, Kind::Button, "Check in online", rect(300, 100, 80, 30)),
        element(0, Kind::Button, "+", rect(500, 100, 30, 30)),
        element(0, Kind::Button, "New Tab", rect(600, 0, 30, 30)),
    ]);
    assert_eq!(found(&scan, "Sign in"), Some(("Sign in", 100)));
    assert_eq!(
        found(&scan, "check in online"),
        Some(("Check in online", 300))
    );
    assert_eq!(found(&scan, "+"), Some(("+", 500)));
    assert_eq!(found(&scan, "the new tab button"), Some(("New Tab", 600)));
    assert_eq!(found(&scan, "New Tab"), Some(("New Tab", 600)));
}

#[test]
fn role_hints_choose_between_controls_with_the_same_name() {
    let scan = side_by_side(vec![
        element(0, Kind::TabItem, "Issues", rect(100, 100, 80, 30)),
        element(0, Kind::Button, "Issues", rect(300, 100, 80, 30)),
        element(0, Kind::Edit, "Search", rect(500, 100, 400, 30)),
        element(0, Kind::Button, "Search", rect(950, 100, 80, 30)),
        element(0, Kind::CheckBox, "Remember me", rect(500, 300, 20, 20)),
    ]);
    for (query, x) in [
        ("Issues tab", 100),
        ("Issues button", 300),
        ("search box", 500),
        ("search input", 500),
        ("search button", 950),
        ("remember me checkbox", 500),
    ] {
        assert_eq!(found(&scan, query).map(|(_, x)| x), Some(x), "{query}");
    }
    assert_eq!(ambiguous(&scan, "Issues"), 2);
}

#[test]
fn partial_names_match_only_when_they_are_unique_and_complete() {
    let mut save = element(0, Kind::Button, "", rect(700, 100, 80, 30));
    save.automation_id = "ExportReportButton".into();
    let scan = side_by_side(vec![
        element(0, Kind::Button, "Settings and more", rect(100, 0, 40, 40)),
        element(0, Kind::Button, "Save all", rect(300, 100, 80, 30)),
        element(0, Kind::Button, "Save as", rect(400, 100, 80, 30)),
        element(0, Kind::Button, "Delete", rect(500, 100, 80, 30)),
        save,
    ]);
    assert_eq!(found(&scan, "Settings").map(|(_, x)| x), Some(100));
    assert_eq!(found(&scan, "export report").map(|(_, x)| x), None);
    assert_eq!(found(&scan, "export report button"), Some(("", 700)));
    assert_eq!(found(&scan, "ExportReportButton"), Some(("", 700)));
    assert_eq!(ambiguous(&scan, "Save"), 2);
    // One shared word is no evidence, even with the right role in the active window.
    for query in [
        "Delete my old saved account button",
        "Delete account now button",
        "Print",
    ] {
        assert_eq!(found(&scan, query), None, "{query}");
    }
}

#[test]
fn ties_are_bounded_and_nested_representations_are_one_target() {
    let row = |i| element(0, Kind::Button, "Reply", rect(100, 40 * i, 80, 30));
    let scan = side_by_side((2..30).map(row).collect());
    assert_eq!(ambiguous(&scan, "Reply"), MAX_CANDIDATES);

    let nested = side_by_side(vec![
        element(0, Kind::TabItem, "Code", rect(100, 100, 200, 40)),
        element(0, Kind::Hyperlink, "Code", rect(110, 105, 60, 30)),
        element(0, Kind::Text, "Code", rect(115, 110, 40, 20)),
    ]);
    assert_eq!(found(&nested, "Code"), Some(("Code", 100)));

    // Text is a fallback for a control without its own accessible role.
    let text = side_by_side(vec![element(
        1,
        Kind::Text,
        "Archive",
        rect(3000, 100, 80, 30),
    )]);
    assert_eq!(found(&text, "Archive"), Some(("Archive", 3000)));
    // Neither of two inactive windows is a better guess.
    let mut both = side_by_side(vec![
        element(0, Kind::Button, "OK", rect(100, 100, 80, 30)),
        element(1, Kind::Button, "OK", rect(2700, 100, 80, 30)),
    ]);
    both.windows[0].foreground = false;
    assert_eq!(ambiguous(&both, "OK"), 2);
}

#[test]
fn bare_close_means_the_caption_button_of_the_active_window() {
    let scan = side_by_side(vec![
        element(0, Kind::Button, "Close", rect(300, 10, 20, 20)),
        element(0, Kind::Button, "Close", rect(2503, 0, 57, 40)),
        element(1, Kind::Button, "Close", rect(5063, 0, 57, 40)),
    ]);
    assert_eq!(found(&scan, "close button"), Some(("Close", 2503)));
    assert_eq!(found(&scan, "close in notepad"), Some(("Close", 5063)));
}

fn raw(name: &str, control_type: i32, bounds: Rect) -> Raw {
    Raw {
        name: name.into(),
        automation_id: "id".into(),
        control_type,
        enabled: true,
        offscreen: false,
        password: false,
        bounds,
    }
}

#[test]
fn passwords_and_unusable_controls_are_never_candidates() {
    let area = rect(100, 100, 80, 30);
    let edit = raw("Email", 50004, area);
    assert!(admit(edit.clone(), 0, G9).is_ok());
    let reject = |reason: DropReason, change: fn(&mut Raw)| {
        let mut control = edit.clone();
        change(&mut control);
        let rejected = admit(control.clone(), 0, G9).unwrap_err();
        assert_eq!(rejected.reason, reason, "{control:?}");
        rejected.raw
    };
    // Not even the diagnostics may name a protected field.
    let protected = reject(DropReason::Password, |c| {
        c.name = "Password".into();
        c.password = true;
    });
    assert!(protected.name.is_empty() && protected.automation_id.is_empty());
    assert_eq!(protected.bounds, area);
    reject(DropReason::Disabled, |c| c.enabled = false);
    reject(DropReason::Offscreen, |c| c.offscreen = true);
    reject(DropReason::Unsupported, |c| c.control_type = 50033);
    reject(DropReason::Tiny, |c| c.bounds.width = 3);
    reject(DropReason::Tiny, |c| c.bounds.x = 5118);
    reject(DropReason::Offscreen, |c| c.bounds.x = 6000);
    reject(DropReason::Unnamed, |c| {
        c.name = " ".into();
        c.automation_id.clear();
    });
    // Unnamed static content cannot be requested.
    reject(DropReason::Unnamed, |c| {
        c.name.clear();
        c.control_type = 50020;
    });
    // Only the visible part can be clicked.
    let clipped = admit(raw("Row", 50007, rect(-50, 1420, 200, 100)), 0, G9).unwrap();
    assert_eq!(clipped.bounds, rect(0, 1420, 150, 20));
}

fn observation(bounds: Rect) -> Observation {
    Observation {
        observation_id: 7,
        captured_at: Instant::now(),
        bounds,
        frame: Arc::new(image::RgbaImage::new(1, 1)),
        monitors: vec![MonitorInfo {
            id: "G9".into(),
            bounds,
            scale_factor: 1.25,
            primary: true,
            work_area: None,
        }],
        active_window: None,
        pointer: None,
    }
}

#[test]
fn bounds_convert_to_the_exact_physical_center_across_an_ultrawide_display() {
    for screen in [G9, rect(-5120, -300, 5120, 1440), rect(2560, 0, 2560, 1380)] {
        for (dx, dy, width, height) in [
            (0, 0, 4, 4),
            (1283, 407, 31, 17),
            (2503, 0, 57, 41),
            (screen.width as i32 - 5, screen.height as i32 - 4, 5, 4),
        ] {
            let bounds = rect(screen.x + dx, screen.y + dy, width, height);
            let control = element(0, Kind::Button, "Save", bounds);
            let MotorEvent::Target {
                observation_id: 7,
                point,
                bounds: Some(reported),
            } = target(&observation(screen), &control).unwrap()
            else {
                panic!()
            };
            assert_eq!(reported, bounds);
            let (x, y) = point.to_pixel(screen).unwrap();
            assert!((2 * (x - bounds.x) - (width as i32 - 1)).abs() <= 1, "{x}");
            assert!((2 * (y - bounds.y) - (height as i32 - 1)).abs() <= 1, "{y}");
        }
    }
    // The coarse model output that this motor replaces was up to 25 pixels off.
    let step = NormStep(0.01).pixels(G9.width);
    assert!((51.0..51.3).contains(&step), "{step}");
}

struct NormStep(f64);

impl NormStep {
    fn pixels(self, width: u32) -> f64 {
        self.0 * f64::from(width - 1)
    }
}

fn ctx() -> Ctx {
    Ctx {
        budget: None,
        memory: Default::default(),
        execution_mode: Default::default(),
        command_origin: None,
        session_id: "session".into(),
        generation_id: 1,
        deadline: Instant::now() + Duration::from_secs(10),
        cancellation_token: CancellationToken::new(),
    }
}

/// Answer each connection once and return the request lines and bodies.
async fn serve(replies: Vec<(u16, Value)>) -> (String, tokio::task::JoinHandle<Vec<Value>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for (status, reply) in replies {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let (head, body) = loop {
                let mut chunk = [0; 4096];
                let read = socket.read(&mut chunk).await.unwrap();
                assert_ne!(read, 0);
                bytes.extend_from_slice(&chunk[..read]);
                let text = String::from_utf8_lossy(&bytes).into_owned();
                if let Some((head, body)) = text.split_once("\r\n\r\n")
                    && let Ok(body) = serde_json::from_str::<Value>(body)
                {
                    break (head.to_owned(), body);
                }
            };
            let mut lines = head.lines();
            requests.push(json!({
                "line": lines.next(),
                "authorization": lines.find_map(|line| {
                    let (name, value) = line.split_once(": ")?;
                    name.eq_ignore_ascii_case("authorization").then_some(value)
                }),
                "body": body,
            }));
            let reply = reply.to_string();
            let response = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
        requests
    });
    (url, server)
}

fn profile(endpoint: Option<String>) -> ProfileConfig {
    let mut profile: ProfileConfig = toml::from_str("adapter = 'uia-jev'").unwrap();
    profile.endpoint = endpoint;
    profile
}

fn answer(choice: &str, confidence: f64) -> (u16, Value) {
    (
        200,
        json!({"model":"jev-1.16.0","answers":{"target":{
            "type":"choice","choice":choice,"confidence":confidence,"probabilities":{choice:confidence}
        }},"usage":{"input_tokens":10,"output_tokens":1}}),
    )
}

fn twins() -> Scan {
    let mut scan = side_by_side(vec![
        element(0, Kind::Button, "Save", rect(100, 100, 80, 30)),
        element(0, Kind::Button, "Save", rect(900, 100, 80, 30)),
        element(0, Kind::Text, "Private message", rect(100, 500, 80, 30)),
    ]);
    scan.elements
        .push(element(1, Kind::Button, "Print", rect(2700, 100, 80, 30)));
    scan
}

#[tokio::test]
async fn jev_chooses_only_with_calibrated_confidence_and_degrades_to_local_candidates() {
    let mut gateway = answer("candidate_1", 0.9);
    gateway.1["answers"]["target"]
        .as_object_mut()
        .unwrap()
        .remove("confidence");
    let (url, server) = serve(vec![
        answer("candidate_1", 0.70),
        gateway,
        answer("candidate_1", 0.69),
        answer("none", 0.99),
        answer("candidate_99", 0.99),
        answer("candidate_1", 1.5),
        (
            200,
            json!({"answers":{"target":{"type":"refusal","confidence":1}}}),
        ),
        (401, json!({"detail":"denied"})),
    ])
    .await;
    let jev = Jev::new(&profile(Some(url)), Some("test-key"), Billing::default()).unwrap();
    let locator = Locator { jev: Some(jev) };
    let (scan, obs) = (twins(), observation(G9));
    for index in 0..8 {
        let mut note = Resolution::default();
        let event = locator
            .resolve(&ctx(), &obs, "Save", &scan, &mut note)
            .await
            .unwrap()
            .unwrap();
        match event {
            MotorEvent::Target { bounds, .. } if index < 2 => {
                assert_eq!(note.by, Some("jev"));
                assert!(note.jev_confidence >= Some(0.7));
                assert_eq!(bounds, Some(rect(900, 100, 80, 30)));
            }
            MotorEvent::Candidates { candidates, .. } if index >= 2 => {
                assert_eq!(candidates.len(), 2);
                assert_eq!(note.by, None);
            }
            other => panic!("{index}: {other:?}"),
        }
    }
    // An exact unique name needs no request. The server is already finished.
    let requests = server.await.unwrap();
    assert!(matches!(
        locator
            .resolve(&ctx(), &obs, "Print", &scan, &mut Resolution::default())
            .await,
        Ok(Some(MotorEvent::Target { .. }))
    ));
    let request = &requests[0];
    assert_eq!(request["line"], "POST /v1/systemone HTTP/1.1");
    assert_eq!(request["authorization"], "Bearer test-key");
    let body = &request["body"];
    assert_eq!(body["model"], "jev-1.16.0");
    assert_eq!(body["state"], json!({"request":"Save"}));
    let question = &body["questions"]["target"];
    assert_eq!(question["type"], "choice");
    let criteria = question["criteria"].as_object().unwrap();
    assert_eq!(criteria.len(), 4);
    let second = criteria["candidate_1"].as_str().unwrap();
    for part in ["button \"Save\"", "chrome.exe, active", "at (900, 100)"] {
        assert!(second.contains(part), "{second}");
    }
    assert!(!body.to_string().contains("Private message"));
}

#[tokio::test]
async fn jev_offers_at_most_255_options_and_reports_a_missing_control() {
    let elements = (0..400)
        .map(|i| element(0, Kind::ListItem, &format!("Row {i}"), rect(i * 4, 0, 4, 4)))
        .collect();
    let (url, server) = serve(vec![answer("none", 1.)]).await;
    let endpoint = format!("{url}/custom/decisions");
    let jev = Jev::new(&profile(Some(endpoint)), None, Billing::default()).unwrap();
    let outcome = Locator { jev: Some(jev) }
        .resolve(
            &ctx(),
            &observation(G9),
            "the blue thing",
            &side_by_side(elements),
            &mut Resolution::default(),
        )
        .await
        .unwrap();
    assert_eq!(outcome, None);
    let requests = server.await.unwrap();
    assert_eq!(requests[0]["line"], "POST /custom/decisions HTTP/1.1");
    assert_eq!(requests[0]["authorization"], Value::Null);
    let criteria = &requests[0]["body"]["questions"]["target"]["criteria"];
    assert_eq!(criteria.as_object().unwrap().len(), 255);
}

#[test]
fn jev_presets_match_each_host_and_never_send_a_default_key_elsewhere() {
    let resolve = |endpoint: Option<&str>| {
        let profile = profile(endpoint.map(str::to_owned));
        let jev = Jev::new(&profile, None, Billing::default()).unwrap();
        (
            jev.path,
            jev.model,
            profile.credential_env().map(str::to_owned),
        )
    };
    let typesafe = (
        "/systemone",
        "jev-1.16.0".to_owned(),
        Some("TYPESAFE_API_KEY".to_owned()),
    );
    for endpoint in [
        None,
        Some("https://api.typesafe.ai/v1"),
        Some("https://api.typesafe.ai/v1/decisions"),
        Some("https://api.us.typesafe.ai/v1/systemone"),
    ] {
        assert_eq!(resolve(endpoint), typesafe, "{endpoint:?}");
    }
    for endpoint in [
        "https://openrouter.ai/api/v1",
        "https://openrouter.ai/api/v1/decisions",
    ] {
        let expected = (
            "/decisions",
            "typesafe/jev-1.16".to_owned(),
            Some("OPENROUTER_API_KEY".to_owned()),
        );
        assert_eq!(resolve(Some(endpoint)), expected);
    }
    for endpoint in [
        "http://api.typesafe.ai/v1",
        "https://api.typesafe.ai.example.com/v1",
        "https://example.com/openrouter.ai",
    ] {
        assert_eq!(resolve(Some(endpoint)).2, None, "{endpoint}");
    }
}

#[tokio::test]
async fn explicit_points_and_bounds_bypass_the_accessibility_tree() {
    use crate::models::{Motor, MotorGoal};
    use futures::{StreamExt, TryStreamExt, stream};

    let motor = super::super::Grounder::Uia(Arc::new(Locator { jev: None }));
    let query = Target::Query(r#"{"bounds":{"x":2700,"y":100,"width":81,"height":31}}"#.into());
    let events: Vec<_> = motor
        .run(
            ctx(),
            MotorGoal::Locate { query },
            stream::iter([observation(G9)]).boxed(),
        )
        .try_collect()
        .await
        .unwrap();
    let MotorEvent::Target { point, .. } = events[0] else {
        panic!("{events:?}")
    };
    assert_eq!(point.to_pixel(G9).unwrap(), (2740, 115));
}

fn filtered(name: &str, reason: DropReason, covered_by: Option<&str>) -> Filtered {
    Filtered {
        name: name.into(),
        automation_id: String::new(),
        kind: Some(Kind::Button),
        window: 0,
        bounds: rect(700, 100, 80, 30),
        reason,
        covered_by: covered_by.map(str::to_owned),
    }
}

#[test]
fn an_explanation_adds_up_and_names_the_control_that_was_left_out() {
    let mut scan = side_by_side(vec![
        element(0, Kind::Button, "Save as", rect(100, 100, 80, 30)),
        element(1, Kind::Text, "Save", rect(2700, 100, 80, 30)),
        element(1, Kind::Button, "Print", rect(2800, 100, 80, 30)),
    ]);
    scan.filtered = vec![
        filtered("Save", DropReason::Occluded, Some("deskdive.exe")),
        filtered("Cancel", DropReason::Disabled, None),
    ];
    let report = explain("Save button", &scan, |_, _| false);
    assert_eq!(report["role"], "button");
    let candidates = report["candidates"].as_array().unwrap();
    // A control without any similarity is not a candidate.
    assert_eq!(candidates.len(), 2);
    let expected = json!({
        "text": 76, "automation_id": 0, "role": 12, "content": 0, "caption": 0,
        "foreground": 6, "total": 94,
    });
    assert_eq!(candidates[0]["score"], expected);
    assert_eq!(candidates[1]["score"]["role"], -10);
    assert_eq!(candidates[1]["score"]["content"], -15);
    assert_eq!(candidates[1]["score"]["total"], 75);
    let missed = report["filtered_matches"].as_array().unwrap();
    assert_eq!(missed.len(), 1);
    assert_eq!(missed[0]["reason"], "occluded");
    assert_eq!(missed[0]["covered_by"], "deskdive.exe");

    // The denylist hides names in both windows of the report, not the scores.
    let hidden = explain("Save button", &scan, |app, _| app != "Notepad.exe");
    assert_eq!(hidden["candidates"][0]["name"], flight::REDACTED);
    assert_eq!(hidden["candidates"][0]["score"], expected);
    assert_eq!(hidden["candidates"][1]["name"], "Save");
    assert_eq!(
        hidden["filtered_matches"][0]["covered_by"],
        flight::REDACTED
    );
}

#[test]
fn a_redacted_scan_contains_no_name_of_a_denied_window() {
    let mut scan = side_by_side(vec![
        element(0, Kind::Button, "Copy master key", rect(100, 100, 80, 30)),
        element(1, Kind::Button, "Print", rect(2700, 100, 80, 30)),
    ]);
    scan.windows[0].title = "Vault - Bitwarden".into();
    scan.elements[0].automation_id = "copyMasterKey".into();
    scan.filtered = vec![filtered("Reveal", DropReason::Disabled, None)];
    scan.stats = vec![
        WindowScan {
            window_title: "Vault - Bitwarden".into(),
            app_name: "chrome.exe".into(),
            ..Default::default()
        },
        WindowScan {
            window_title: "notes.txt".into(),
            top_cover: Some(Cover {
                app: "chrome.exe".into(),
                title: "Vault - Bitwarden".into(),
                controls: 2,
            }),
            ..Default::default()
        },
    ];
    let denylist = ["bitwarden".to_owned()];
    scan.redact(|app, title| flight::privacy::denies(&denylist, app, title));
    let text = serde_json::to_string(&scan).unwrap();
    for name in ["Vault", "master", "Master", "Reveal", "chrome.exe"] {
        assert!(!text.contains(name), "{name}: {text}");
    }
    assert!(text.contains("Print") && text.contains("notes.txt"));
    // A snapshot can be read again by a later version.
    let read: Scan = serde_json::from_str(&text).unwrap();
    assert_eq!(read.elements, scan.elements);
    assert_eq!(read.stats, scan.stats);
}

#[test]
fn window_names_select_an_application_with_or_without_its_extension() {
    let scan = side_by_side(vec![]);
    for (name, index) in [
        ("notepad", Some(1)),
        ("Notepad.exe", Some(1)),
        ("Google Chrome", Some(0)),
        ("notes.txt", Some(1)),
        ("slack", None),
        ("no such application", None),
    ] {
        assert_eq!(window_named(name, &scan.windows), index, "{name}");
    }
}

/// Real cases exported by `deskdive flight fixture`, and synthetic examples.
#[test]
fn recorded_fixtures_choose_the_expected_control() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/src/models/motor/uia/fixtures");
    let mut cases = 0;
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let case: fixture::Fixture =
            serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        assert_eq!(case.passes(), Ok(true), "{}", path.display());
        cases += 1;
    }
    assert!(cases >= 2);
}

/// A busy screen with private names in every place that a scan can hold one.
fn private_desktop() -> Scan {
    let mut scan = side_by_side(vec![
        element(
            0,
            Kind::TabItem,
            "Payroll 2026 - Acme",
            rect(10, 5, 200, 30),
        ),
        element(0, Kind::Button, "Settings", rect(300, 100, 80, 30)),
        element(
            0,
            Kind::Button,
            "Set aside for Marguerite",
            rect(400, 100, 80, 30),
        ),
        element(0, Kind::Button, "+", rect(500, 100, 30, 30)),
        element(0, Kind::Text, "Marguerite Okonkwo", rect(100, 500, 200, 20)),
        element(
            0,
            Kind::ListItem,
            "marguerite okonkwo",
            rect(90, 495, 220, 30),
        ),
        element(1, Kind::Button, "Send to Okonkwo", rect(2700, 100, 80, 30)),
        element(1, Kind::Button, "", rect(2800, 100, 80, 30)),
        element(1, Kind::Button, "Close", rect(5063, 0, 57, 40)),
    ]);
    for (index, id) in [
        (1, "SettingsButton"),
        (2, "acme_payrollRow"),
        (6, "sendButton"),
        (7, "NewTab"),
    ] {
        scan.elements[index].automation_id = id.into();
    }
    scan.windows[0].title = "Payroll 2026 - Acme - Google Chrome".into();
    scan.windows[1].app = "AcmeLedger.exe".into();
    scan.windows[1].title = "Okonkwo ledger".into();
    scan
}

#[test]
fn exported_fixtures_rank_like_the_original_without_its_names() {
    let scan = private_desktop();
    for (query, expect, passes) in [
        ("Settings button", "Settings", true),
        ("Set button", "Settings", false),
        ("new tab button", "NewTab", true),
        ("+", "+", true),
        ("close in ledger", "Close", true),
        ("send in the ledger window", "Send to Okonkwo", true),
        ("Print", "none", true),
        // Short words must not make the search for made-up names endless.
        ("a b c d e s settings", "Settings", false),
    ] {
        let exported = fixture::export(query, &scan, expect).unwrap();
        assert_eq!(exported.passes, passes, "{query}");
        let json = exported.fixture.to_json();
        let read: fixture::Fixture = serde_json::from_str(&json).unwrap();
        assert_eq!(read.passes(), Ok(passes), "{query}");
        let lower = json.to_lowercase();
        for private in ["payroll", "acme", "marguerite", "okonkwo", "2026", "aside"] {
            assert!(!lower.contains(private), "{query}: {private} in {json}");
        }
        if !query.contains("ledger") {
            assert!(!lower.contains("ledger"), "{query}: {json}");
        }
    }
    let error = fixture::export("Save", &scan, "Save").err().unwrap();
    assert!(error.contains("--expect none"), "{error}");
    let mut covered = scan;
    covered.filtered = vec![filtered("Save", DropReason::Occluded, None)];
    let error = fixture::export("Save", &covered, "Save").err().unwrap();
    assert!(error.contains("occluded"), "{error}");
}
