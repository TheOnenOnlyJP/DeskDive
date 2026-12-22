//! Follow a command from the Gemini socket to the button and back, and read the
//! recording as `deskdive flight report` does. The recorder belongs to the
//! process, so this file has a single test.
#[path = "control_support.rs"]
pub mod support;

use std::{fs, path::Path, sync::Arc, time::Duration};

use base64::{Engine, engine::general_purpose::STANDARD};
use deskdive::{
    config::AppConfig,
    control::{SessionState, start_control},
    desktop::{DesktopBackend, FakeDesktop, InputKind},
    flight,
    models::routing::{RoutingConfig, build_models},
};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::{
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tokio_tungstenite::{WebSocketStream, accept_async, tungstenite::Message};

type Socket = WebSocketStream<TcpStream>;

const SECRET: &str = "correct horse battery";

async fn receive(socket: &mut Socket) -> Value {
    loop {
        let message = timeout(Duration::from_secs(10), socket.next())
            .await
            .expect("no message from DeskDive")
            .unwrap()
            .unwrap();
        if !message.is_ping() {
            return serde_json::from_slice(&message.into_data()).unwrap();
        }
    }
}

async fn send(socket: &mut Socket, value: Value) {
    socket.send(Message::text(value.to_string())).await.unwrap();
}

/// Send calls and return their response, along with any image before it.
async fn call(socket: &mut Socket, calls: Value) -> Value {
    send(socket, json!({"toolCall": {"functionCalls": calls}})).await;
    loop {
        let message = receive(socket).await;
        if message.get("toolResponse").is_some() {
            return message["toolResponse"]["functionResponses"].clone();
        }
    }
}

/// A call is stale until the Brain has the capture that followed the last
/// action. Uploads are limited to one per second.
async fn frames_offered(dir: &Path, count: usize) {
    timeout(Duration::from_secs(10), async {
        loop {
            let text = fs::read_to_string(dir.join("events.jsonl")).unwrap();
            let offered = text.matches(r#""kind":"wire_image""#).count()
                + text.matches(r#""kind":"frame_skipped""#).count();
            if offered >= count {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    // The owner reads the acknowledgement from its own queue.
    tokio::time::sleep(Duration::from_millis(100)).await;
}

#[tokio::test]
async fn a_session_explains_its_calls_clicks_and_interruptions_without_typed_text() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", listener.local_addr().unwrap());
    let routes = RoutingConfig::from_toml_str(&format!(
        r#"
        [routing]
        speech = "passthrough"
        brain = "live"
        motor = "direct"
        verify = "os"
        [profiles.live]
        adapter = "gemini-live"
        model = "fixture"
        api_key_env = "CARGO_PKG_NAME"
        endpoint = "{endpoint}"
        "#
    ))
    .unwrap();
    let app = AppConfig::from_toml_str("[flight]\nenabled = true").unwrap();
    let root = tempfile::tempdir().unwrap();
    let desktop = Arc::new(FakeDesktop::new());
    let monitors = flight::monitors(desktop.as_ref()).await;
    let off = AppConfig::from_toml_str("version = 1").unwrap();
    assert_eq!(flight::install(&off, root.path(), &monitors).unwrap(), None);
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
    let dir = flight::install(&app, root.path(), &monitors)
        .unwrap()
        .unwrap();

    let io = Arc::new(support::Harness::default());
    let backend: Arc<dyn DesktopBackend> = desktop.clone();
    let control = start_control(
        support::config(),
        backend,
        io.clone(),
        None,
        build_models(&routes).unwrap(),
    )
    .await
    .unwrap();
    control.command("click the button".into()).await.unwrap();
    let (stream, _) = listener.accept().await.unwrap();
    let mut socket = accept_async(stream).await.unwrap();
    assert!(receive(&mut socket).await["setup"].is_object());
    send(&mut socket, json!({"setupComplete": {}})).await;
    let image = loop {
        let message = receive(&mut socket).await;
        if let Some(data) = message["realtimeInput"]["video"]["data"].as_str() {
            break STANDARD.decode(data).unwrap();
        }
    };

    for text in [" click", " the button"] {
        send(
            &mut socket,
            json!({"serverContent": {"inputTranscription": {"text": text}}}),
        )
        .await;
    }
    // The invalid call takes its valid sibling down with it.
    let rejected = call(
        &mut socket,
        json!([
            {"id": "bad", "name": "click", "args": {"target": {"point": {"x": 4736, "y": 29}}}},
            {"id": "sibling", "name": "text", "args": {"text": SECRET}},
        ]),
    )
    .await;
    assert_eq!(rejected[0]["response"]["status"], "failed");
    let clicked = call(
        &mut socket,
        json!([{"id": "good", "name": "click", "args": {"target": {"point": {"x": 0.5, "y": 0.5}}}}]),
    )
    .await;
    assert_eq!(clicked[0]["response"]["result"]["status"], "verified");
    send(
        &mut socket,
        json!({"serverContent": {"inputTranscription": {"text": "No. Flag that."}}}),
    )
    .await;
    frames_offered(&dir, 2).await;
    let typed = call(
        &mut socket,
        json!([{"id": "typed", "name": "text", "args": {"text": SECRET}}]),
    )
    .await;
    assert_eq!(typed[0]["response"]["result"]["status"], "executed");

    frames_offered(&dir, 3).await;
    // The user takes the mouse while the last action runs.
    send(
        &mut socket,
        json!({"toolCall": {"functionCalls": [{"id": "slow", "name": "wait", "args": {"ms": 20000}}]}}),
    )
    .await;
    timeout(Duration::from_secs(10), async {
        while !fs::read_to_string(dir.join("events.jsonl"))
            .unwrap()
            .contains(r#""command_id":"slow""#)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        desktop.inject_physical(InputKind::Motion { dx: 40., dy: 0. });
        while control.status().await.unwrap().state != SessionState::Paused {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    control.stop().await.unwrap();
    flight::flush(Duration::from_secs(10));

    let text = fs::read_to_string(dir.join("events.jsonl")).unwrap();
    assert!(!text.contains("horse"), "{text}");
    assert!(!text.contains("CARGO_PKG_NAME") && !text.contains(&endpoint));
    let events: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let find = |kind: &str, command: &str| {
        events
            .iter()
            .find(|e| e["kind"] == kind && e["command_id"] == command)
            .unwrap_or_else(|| panic!("no {kind} for {command} in {text}"))
    };
    let header = &events[0];
    // On Windows the header describes the real displays instead of this one.
    if !cfg!(windows) {
        assert_eq!(header["monitors"][0]["bounds"]["width"], 1280);
    }
    assert_eq!(header["config"]["pacing"], "standard");

    // The saved frame is the upload, byte for byte.
    let wire = events.iter().find(|e| e["kind"] == "wire_image").unwrap();
    let saved = dir.join("frames").join(wire["file"].as_str().unwrap());
    assert_eq!(fs::read(saved).unwrap(), image);
    let decoded = image::load_from_memory(&image).unwrap();
    assert_eq!(wire["width"], decoded.width());
    assert_eq!(wire["jpeg_bytes"], image.len());

    let bad = find("tool_rejected", "bad");
    assert_eq!(bad["code"], "INVALID_TOOL_ARGUMENTS");
    assert_eq!(bad["stage"], "validate");
    let batch = events
        .iter()
        .find(|e| e["kind"] == "tool_batch_rejected")
        .unwrap();
    assert_eq!(batch["skipped_siblings"], 1);
    assert_eq!(batch["correction_sent"], true);
    let received = find("tool_call", "bad");
    assert_eq!(received["args"]["target"]["point"]["x"], 4736);
    assert_eq!(received["wire_event"], wire["id"]);

    // One attempt connects the call, the pointer and the verdict.
    let action = find("action", "good");
    let attempt = &action["attempt_id"];
    assert_eq!(find("click_probe", "good")["attempt_id"], *attempt);
    assert_eq!(find("click_probe", "good")["requested"], json!([640, 360]));
    assert_eq!(action["target_point"], json!([640, 360]));
    assert_eq!(action["comparison"]["roi_result"], "unchanged");
    assert_eq!(action["unverified_cause"], "verified_uncertain");
    let waterfall = &action["waterfall"];
    let stage = |name: &str| waterfall[name].as_f64().unwrap_or_else(|| panic!("{name}"));
    let stages = [
        "speech_ms",
        "tool_rx_ms",
        "admitted_ms",
        "travel_ms",
        "down_ms",
        "down_up_ms",
        "after_capture_ms",
        "verify_ms",
    ];
    assert!(
        stages
            .windows(2)
            .all(|pair| stage(pair[0]) <= stage(pair[1])),
        "{waterfall}"
    );
    let settle = action["ms_from_button_up_to_after_capture"].as_f64();
    assert!(settle.is_some_and(|ms| ms >= 0.));
    assert!(find("result_sent", "good")["ms_since_tool_rx"].is_number());
    let crops = find("crops", "good");
    for side in ["before", "after"] {
        let file = dir
            .join("frames")
            .join(crops[side]["file"].as_str().unwrap());
        let crop = image::open(file).unwrap();
        assert_eq!((crop.width(), crop.height()), (960, 640));
    }

    let flag = events.iter().find(|e| e["kind"] == "flag").unwrap();
    assert_eq!(flag["attempt_id"], *attempt);
    assert!(dir.join("flagged").exists());
    let typed = find("action", "typed");
    assert_eq!(typed["action"], json!({"type": "text", "char_len": 21}));
    let pause = find("pause", "slow");
    assert_eq!(pause["input"], "mouse_deadband");
    assert_eq!(pause["distance_px"], 40.);
    assert_eq!(
        find("action", "slow")["pause_causes"],
        json!(["mouse_deadband"])
    );
}
