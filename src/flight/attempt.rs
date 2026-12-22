//! One action from its tool call to its result. Hooks along the way find the
//! attempt in the task that runs the action, and add what they know.
use super::{images::Job, *};
use crate::{
    control::{Action, ControlError, ResultMsg, Update},
    desktop::{DesktopError, Observation},
    models::{ModelError, Target, Verdict},
};

tokio::task_local! {
    static CURRENT: Option<Attempt>;
}

/// The attempt of the calling task. Threads without a task must be handed one.
pub(crate) fn current() -> Option<Attempt> {
    active()?;
    CURRENT.try_with(Clone::clone).ok().flatten()
}

pub(crate) async fn scope<T>(attempt: Option<Attempt>, work: impl Future<Output = T>) -> T {
    CURRENT.scope(attempt, work).await
}

/// Record that a stage of the current action has just finished.
pub(crate) fn mark(stage: &'static str) {
    if let Some(attempt) = current() {
        attempt.mark_at(stage, Instant::now());
    }
}

/// What Windows reports under the pointer right before a press.
pub(crate) struct PointerTruth {
    pub cursor: (i32, i32),
    /// Root window that receives the press.
    pub hwnd: usize,
    pub app: Option<String>,
    pub title: String,
    pub foreground: usize,
}

#[derive(Default)]
struct State {
    marks: Vec<(&'static str, f64)>,
    target: Option<((i32, i32), Option<Rect>)>,
    /// The window that UI Automation chose, and when it was scanned.
    window: Option<(Option<usize>, Instant)>,
    scanned: bool,
    resolved_by: Option<&'static str>,
    failure: Option<&'static str>,
    unverified: Option<&'static str>,
    pauses: Vec<&'static str>,
    comparison: Option<Value>,
    released: Option<Instant>,
    password_rects: Vec<Rect>,
    pressed: bool,
}

struct Identity {
    recorder: Recorder,
    id: u64,
    command_id: Option<String>,
    generation: u64,
    turn: u64,
    action: Value,
    state: Mutex<State>,
}

#[derive(Clone)]
pub(crate) struct Attempt(Arc<Identity>);

fn target(target: &Target) -> Value {
    match target {
        Target::Point(point) => json!({"point": point}),
        Target::Query(query) => privacy::args(&json!({"query": query})),
    }
}

/// The requested action without any typed text.
pub(crate) fn describe(update: &Update) -> Value {
    let length = |text: &str| text.chars().count();
    match update {
        Update::Ready(action) => match action {
            Action::Move { target: at } => json!({"type": "move", "target": target(at)}),
            Action::Click {
                target: at,
                button,
                count,
            } => json!({"type": "click", "target": target(at), "button": button, "count": count}),
            Action::Drag { from, to } => {
                json!({"type": "drag", "from": target(from), "to": target(to)})
            }
            Action::Scroll { target: at, delta } => {
                json!({"type": "scroll", "target": target(at), "delta": delta})
            }
            Action::Key { chord } => json!({"type": "key", "chord": privacy::chord(chord)}),
            Action::Text(text) => json!({"type": "text", "char_len": length(text)}),
            Action::Inspect { target: at } => {
                json!({"type": "inspect", "target": at.as_ref().map(target)})
            }
            Action::Wait(delay) => json!({"type": "wait", "ms": delay.as_millis() as u64}),
            _ => json!({"type": "annotation"}),
        },
        Update::SemanticAction {
            intent,
            target,
            expected_effect,
        } => {
            let mut body = privacy::args(&json!({
                "intent": intent, "target": target, "expected_effect": expected_effect,
            }));
            body["type"] = json!("semantic_action");
            body
        }
        Update::Block(_) => json!({"type": "action_block"}),
        Update::StillExport => json!({"type": "save_screenshot"}),
        _ => json!({"type": "other"}),
    }
}

/// A stable name for a failure. Messages can contain window titles.
fn code(error: &ControlError) -> &'static str {
    match error {
        ControlError::ReviewRejected(_) => "review_rejected",
        ControlError::Unavailable => "unavailable",
        ControlError::Blocked(_) => "blocked",
        ControlError::Busy(_) => "busy",
        ControlError::InvalidRequest(_) => "invalid_request",
        ControlError::InvalidRoi { .. } => "invalid_roi",
        ControlError::Desktop(DesktopError::Cancelled) => "cancelled",
        ControlError::Desktop(DesktopError::StaleObservation(_)) => "stale_observation",
        ControlError::Desktop(_) => "desktop_error",
        ControlError::Overlay(_) => "overlay_error",
        ControlError::Audio(_) => "audio_error",
        ControlError::Model(ModelError::Cancelled) => "cancelled",
        ControlError::Model(ModelError::DeadlineExceeded) => "deadline_exceeded",
        ControlError::Model(_) => "model_error",
    }
}

fn outcome(result: &Result<ResultMsg, ControlError>) -> (&'static str, Option<&'static str>) {
    match result {
        Ok(ResultMsg::Executed { .. }) => ("executed", None),
        Ok(ResultMsg::Verified(evidence)) => (
            "verified",
            Some(match evidence.verdict {
                Verdict::Confirmed { .. } => "confirmed",
                Verdict::Contradicted { .. } => "contradicted",
                Verdict::Uncertain { .. } => "uncertain",
            }),
        ),
        Ok(ResultMsg::AppliedUnverified { .. }) => ("applied_unverified", None),
        Ok(ResultMsg::StillExported { .. }) => ("still_exported", None),
        Ok(ResultMsg::Planned { .. }) => ("planned", None),
        Ok(ResultMsg::Block(_)) => ("block", None),
        Ok(ResultMsg::Failed(_)) => ("failed", None),
        Ok(ResultMsg::Nack { .. }) => ("nack", None),
        Err(_) => ("error", None),
    }
}

impl Recorder {
    /// Begin an attempt for an admitted update. Its call, if any, supplies the
    /// Brain's turn and the time at which the request arrived.
    pub(crate) fn begin(
        &self,
        update: &Update,
        command_id: Option<&str>,
        generation: u64,
        turn: u64,
    ) -> Attempt {
        let id = self.inner.attempts.fetch_add(1, Ordering::Relaxed);
        let mut state = State::default();
        let mut shared = lock(&self.inner.shared);
        shared.last_attempt = Some(id);
        let call = command_id.and_then(|id| shared.calls.iter().rev().find(|call| call.id == id));
        let turn = call.map_or(turn, |call| call.turn);
        if let Some(call) = call {
            if let Some(speech) = call.speech {
                state.marks.push(("speech_ms", self.since_start(speech)));
            }
            state
                .marks
                .push(("tool_rx_ms", self.since_start(call.received)));
        }
        drop(shared);
        Attempt(Arc::new(Identity {
            recorder: self.clone(),
            id,
            command_id: command_id.map(str::to_owned),
            generation,
            turn,
            action: describe(update),
            state: Mutex::new(state),
        }))
    }
}

impl Attempt {
    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.0.state)
    }

    pub(crate) fn recorder(&self) -> &Recorder {
        &self.0.recorder
    }

    /// Fields that correlate every record of this attempt.
    pub(crate) fn identify(&self, mut body: Value) -> Value {
        body["attempt_id"] = json!(self.0.id);
        body["command_id"] = json!(self.0.command_id);
        body["generation"] = json!(self.0.generation);
        body["turn"] = json!(self.0.turn);
        body
    }

    pub(crate) fn event(&self, kind: &'static str, body: Value) -> u64 {
        self.0.recorder.event(kind, self.identify(body))
    }

    /// Stages are milliseconds since the session started. A repeated stage,
    /// such as the second endpoint of a drag, keeps its last time.
    pub(crate) fn mark_at(&self, stage: &'static str, at: Instant) {
        let at = self.0.recorder.since_start(at);
        let mut state = self.state();
        state.marks.retain(|(name, _)| *name != stage);
        state.marks.push((stage, at));
    }

    pub(crate) fn target(&self, point: (i32, i32), bounds: Option<Rect>) {
        self.state().target = Some((point, bounds));
    }

    /// A finished scan. Protected fields are hidden from every image that
    /// belongs to this attempt and to its turn.
    pub(crate) fn scanned(&self, password_rects: &[Rect]) {
        self.mark_at("scan_ms", Instant::now());
        let mut state = self.state();
        state.scanned = true;
        state.password_rects.extend_from_slice(password_rects);
        drop(state);
        self.0
            .recorder
            .password_fields(!password_rects.is_empty(), Some(self.0.turn));
    }

    pub(crate) fn resolved(&self, by: &'static str, window: Option<usize>, scanned_at: Instant) {
        self.mark_at("resolve_ms", Instant::now());
        let mut state = self.state();
        state.resolved_by = Some(by);
        state.window = Some((window, scanned_at));
    }

    /// The second resolver only knows a rectangle, so no window is claimed.
    pub(crate) fn reranked(&self) {
        self.mark_at("resolve_ms", Instant::now());
        self.state().resolved_by = Some("rerank");
    }

    pub(crate) fn fail(&self, reason: &'static str) {
        self.state().failure = Some(reason);
    }

    pub(crate) fn unverified(&self, cause: &'static str) {
        self.state().unverified = Some(cause);
    }

    pub(crate) fn paused(&self, cause: &'static str) {
        self.state().pauses.push(cause);
    }

    pub(crate) fn compared(&self, comparison: Value) {
        self.state().comparison = Some(comparison);
    }

    /// Ground truth right before a press. Only the first press of a double
    /// click is recorded.
    pub(crate) fn before_press(&self, requested: Option<(i32, i32)>, truth: Option<PointerTruth>) {
        let mut state = self.state();
        if std::mem::replace(&mut state.pressed, true) {
            return;
        }
        let requested = requested.or(state.target.map(|(point, _)| point));
        let window = state.window;
        drop(state);
        let recorder = self.recorder();
        let chosen = window.and_then(|(hwnd, _)| hwnd);
        let body = match truth {
            None => json!({"requested": requested, "available": false}),
            Some(truth) => {
                let app = truth.app.unwrap_or_default();
                let denied = recorder.denies(&app, &truth.title);
                json!({
                    "requested": requested,
                    "cursor": truth.cursor,
                    "hwnd": truth.hwnd,
                    "app": if denied { REDACTED } else { app.as_str() },
                    "uia_hwnd": chosen,
                    "matches_uia_hwnd": chosen.map(|hwnd| hwnd == truth.hwnd),
                    "foreground_hwnd": truth.foreground,
                    "target_was_foreground": truth.hwnd == truth.foreground,
                    "ms_since_scan": window.map(|(_, at)| ms(at.elapsed())),
                })
            }
        };
        self.event("click_probe", body);
    }

    pub(crate) fn pressed(&self) {
        let again = self
            .state()
            .marks
            .iter()
            .any(|(name, _)| *name == "down_ms");
        if !again {
            self.mark_at("down_ms", Instant::now());
        }
    }

    pub(crate) fn released(&self) {
        let now = Instant::now();
        self.mark_at("down_up_ms", now);
        self.state().released = Some(now);
    }

    /// Save native crops around the target. They are copied out of the
    /// captures here, so neither full frame is retained.
    pub(crate) fn screens(&self, before: &Observation, after: Option<&Observation>) {
        let state = self.state();
        let Some((point, bounds)) = state.target else {
            return;
        };
        let protected = state.password_rects.clone();
        drop(state);
        let recorder = self.recorder();
        let after = after.filter(|after| after.observation_id != before.observation_id);
        let id = recorder.next_id();
        let mut omitted = recorder.images_off();
        if omitted.is_none()
            && [Some(before), after]
                .into_iter()
                .flatten()
                .any(|frame| recorder.denies_window(frame.active_window.as_ref()))
        {
            omitted = Some("denylist");
        }
        if omitted.is_none() && !recorder.has_room() {
            recorder.image_dropped();
            omitted = Some("queue_full");
        }
        let mut saved = Map::new();
        if omitted.is_none() {
            let mut crops = Vec::new();
            for (name, frame) in [("before", Some(before)), ("after", after)] {
                if let Some((area, image)) =
                    frame.and_then(|frame| images::crop(frame, point, &protected))
                {
                    let file = format!("{id:08}-{name}.jpg");
                    saved.insert(name.into(), json!({"file": file, "bounds": area}));
                    crops.push((file, area, image));
                }
            }
            if crops.is_empty() {
                return;
            }
            if !recorder.send_image(Job::Crops(crops)) {
                saved.clear();
                omitted = Some("queue_full");
            }
        }
        let mut body = Value::Object(saved);
        body["target_point"] = json!(point);
        body["target_bounds"] = json!(bounds);
        body["blacked_out"] = json!(protected.len());
        body["omitted"] = json!(omitted);
        recorder.push(id, "crops", Body::Now(self.identify(body)));
    }

    /// The frame that verification compares, relative to the button release.
    pub(crate) fn after_captured(&self, at: Instant) {
        self.mark_at("after_capture_ms", at);
    }

    pub(crate) fn finish(&self, result: &Result<ResultMsg, ControlError>) {
        let (status, verdict) = outcome(result);
        self.close(status, verdict, result.as_ref().err().map(code));
    }

    /// The session moved on without a result for this attempt.
    pub(crate) fn abandon(&self) {
        self.close("cancelled", None, None);
    }

    fn close(
        &self,
        status: &'static str,
        verdict: Option<&'static str>,
        error: Option<&'static str>,
    ) {
        let mut state = self.state();
        let state = std::mem::take(&mut *state);
        let recorder = self.recorder();
        let captured = state
            .marks
            .iter()
            .find(|(name, _)| *name == "after_capture_ms")
            .map(|(_, at)| *at);
        let settle = state
            .released
            .zip(captured)
            .map(|(up, after)| round(after - recorder.since_start(up)));
        let mut marks = state.marks;
        marks.sort_by(|a, b| a.1.total_cmp(&b.1));
        let waterfall: Map<_, _> = marks
            .into_iter()
            .map(|(name, at)| (name.to_owned(), json!(at)))
            .collect();
        self.event(
            "action",
            json!({
                "action": self.0.action,
                "status": status,
                "verdict": verdict,
                "error": state.failure.or(error),
                "resolved_by": state.resolved_by,
                "scanned": state.scanned,
                "target_point": state.target.map(|(point, _)| point),
                "target_bounds": state.target.and_then(|(_, bounds)| bounds),
                "comparison": state.comparison,
                "ms_from_button_up_to_after_capture": settle,
                "unverified_cause": state.unverified,
                "pause_causes": state.pauses,
                "waterfall": waterfall,
                "finished_ms": recorder.since_start(Instant::now()),
            }),
        );
    }
}

/// Replaces names that belong to a window on the denylist.
pub(crate) const REDACTED: &str = "[redacted]";
