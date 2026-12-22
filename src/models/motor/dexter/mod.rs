mod wire;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use futures::{StreamExt, stream};
use image::{RgbImage, RgbaImage, buffer::ConvertBuffer, codecs::jpeg::JpegEncoder};
use tokio::{
    sync::{Mutex, mpsc},
    time::timeout,
};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, http::HeaderValue};
use url::Url;

use super::{
    Ctx, Input, ModelError, Motor, MotorEvent, MotorGoal, MotorStatus, Observation, Output,
    ProfileConfig, Target, cancellable, telemetry, valid_point,
};
use crate::desktop::{MouseButton, NormPoint, PointerState};
use crate::models::{TimedPointerState, brain::transport::dial_ws};
use wire::{Actions, Config, Reply, Request, Socket, Status, VERSION, View};

type Sender = mpsc::Sender<Result<MotorEvent, ModelError>>;

struct Warm {
    socket: Socket,
    config: Config,
    view: View,
}

#[derive(Clone)]
pub(super) struct Dexter {
    billing: super::Billing,
    endpoint: Url,
    auth: Option<HeaderValue>,
    warm: Arc<Mutex<Option<Warm>>>,
}

impl Dexter {
    pub fn new(
        profile: &ProfileConfig,
        key: Option<&str>,
        billing: super::Billing,
    ) -> Result<Self, ModelError> {
        let url = profile.endpoint_url()?;
        let mut endpoint = Url::parse(url)
            .ok()
            .filter(|url| matches!(url.scheme(), "ws" | "wss") && url.has_host())
            .ok_or_else(|| ModelError::Config("Invalid VLA endpoint".into()))?;
        if endpoint.path() == "/" {
            endpoint.set_path("/ws");
        }
        let auth = key
            .map(|key| {
                let mut auth = HeaderValue::from_str(&format!("Bearer {key}"))
                    .map_err(|_| ModelError::Config("Invalid VLA credential".into()))?;
                auth.set_sensitive(true);
                Ok(auth)
            })
            .transpose()?;
        Ok(Self {
            billing,
            endpoint,
            auth,
            warm: Arc::default(),
        })
    }

    async fn acquire(
        &self,
        view: View,
        jpeg: &[u8],
        sid: &str,
    ) -> Result<(Socket, Config), ModelError> {
        let cached = self.warm.lock().await.take();
        if let Some(mut warm) = cached {
            if warm.view == view {
                match begin_session(&mut warm.socket, sid).await {
                    Ok(()) => return Ok((warm.socket, warm.config)),
                    Err(ModelError::Transport(_)) => {}
                    Err(ModelError::Protocol(msg)) if retryable_close(&msg) => {}
                    Err(error) => return Err(error),
                }
            } else {
                let _ = timeout(Duration::from_millis(50), warm.socket.0.close(None)).await;
            }
        }
        self.open(view, jpeg, sid).await
    }

    async fn open(
        &self,
        view: View,
        jpeg: &[u8],
        sid: &str,
    ) -> Result<(Socket, Config), ModelError> {
        let mut request = self
            .endpoint
            .as_str()
            .into_client_request()
            .map_err(|_| ModelError::Config("Invalid VLA endpoint".into()))?;
        if let Some(auth) = &self.auth {
            request.headers_mut().insert("authorization", auth.clone());
        }
        let mut socket = Socket(dial_ws(request).await?);
        socket
            .send(Request::Config {
                protocol_version: VERSION,
                platform: std::env::consts::OS,
                package_version: env!("CARGO_PKG_VERSION"),
                features: [],
            })
            .await?;
        let Reply::ServerConfig(config) = socket.receive().await? else {
            return Err(ModelError::Protocol("Expected server_config".into()));
        };
        if config.protocol_version != VERSION
            || config.control_hz == 0
            || config.image_schedule.request_stride == 0
            || !config.image_schedule.image_on_every_capture
            || config.combine.name != "play_steps"
            || ![
                config.play.button_threshold,
                config.play.scroll_gain,
                config.play.scroll_threshold,
                config.play.cursor_deadzone,
            ]
            .iter()
            .all(|n| n.is_finite() && *n >= 0.)
        {
            return Err(ModelError::Protocol("Expected a v106 step model".into()));
        }
        socket
            .send(Request::View {
                display: view,
                wanted: view,
            })
            .await?;
        if !matches!(socket.receive().await?, Reply::ViewSet { capture } if capture == view) {
            return Err(ModelError::Protocol(
                "VLA capture does not match observation".into(),
            ));
        }
        socket.send(Request::Warmup { frame: jpeg }).await?;
        if !matches!(socket.receive().await?, Reply::WarmupDone) {
            return Err(ModelError::Protocol("Expected warmup_done".into()));
        }
        begin_session(&mut socket, sid).await?;
        Ok((socket, config))
    }

    async fn drive(
        self,
        ctx: &Ctx,
        goal: MotorGoal,
        mut observations: Input<Observation>,
        tx: &Sender,
    ) -> Result<MotorStatus, ModelError> {
        let sid = &ctx.session_id;
        if sid.is_empty()
            || sid.len() > 64
            || !sid
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(ModelError::Config("Invalid v106 session ID".into()));
        }
        let text = instruction(&goal)?;
        let start = async {
            let Some(first) = observations.next().await else {
                return Ok(None);
            };
            let view = View {
                x: first.bounds.x,
                y: first.bounds.y,
                w: first.frame.width(),
                h: first.frame.height(),
            };
            let jpeg = encode(first.frame.clone()).await?;
            let started = Instant::now();
            ctx.check_budget()?;
            self.billing.reserve()?;
            let (socket, config) = self.acquire(view, &jpeg, sid).await?;
            telemetry::record(|trace| {
                trace.model = config.model.clone();
                trace.handshake = Some(started.elapsed());
            });
            Ok(Some((socket, config, view, first, jpeg)))
        };
        let started = tokio::select! {
            biased;
            _ = tx.closed() => return Err(ModelError::Cancelled),
            result = cancellable(ctx, start) => result?,
        };
        let Some((mut socket, config, view, first, jpeg)) = started else {
            return Ok(MotorStatus::TargetNotFound);
        };
        let active = async {
            socket
                .send(Request::Instruction {
                    session_id: sid,
                    frame_id: 0,
                    text: &text,
                })
                .await?;
            play(
                &mut socket,
                &config,
                sid,
                (first, jpeg),
                observations,
                tx,
                goal,
            )
            .await
        };
        let result = tokio::select! {
            biased;
            _ = tx.closed() => Err(ModelError::Cancelled),
            result = cancellable(ctx, active) => result,
        };
        let end = async {
            socket.send(Request::SessionEnd { session_id: sid }).await?;
            loop {
                match socket.receive().await? {
                    Reply::SessionEnded { session_id } if session_id == *sid => return Ok(()),
                    Reply::Actions(_) | Reply::ObsAck { .. } => continue,
                    _ => {
                        return Err(ModelError::Protocol(
                            "Expected matching session_ended".into(),
                        ));
                    }
                }
            }
        };
        let result = match result {
            Ok(status) => cancellable(ctx, end).await.map(|()| status),
            Err(error) => {
                // A failed or cancelled step must not wait on the worker to finish inference.
                let _ = timeout(Duration::from_millis(100), end).await;
                Err(error)
            }
        };
        if result.is_ok() {
            let mut slot = self.warm.lock().await;
            if slot.is_none() && !tx.is_closed() && !ctx.cancellation_token.is_cancelled() {
                *slot = Some(Warm {
                    socket,
                    config,
                    view,
                });
                return result;
            }
        }
        let _ = timeout(Duration::from_millis(50), socket.0.close(None)).await;
        result
    }
}

impl Motor for Dexter {
    fn run(
        &self,
        ctx: Ctx,
        goal: MotorGoal,
        observations: Input<Observation>,
    ) -> Output<MotorEvent> {
        if matches!(
            goal,
            MotorGoal::Locate {
                query: Target::Point(_)
            }
        ) {
            return super::Grounder::Explicit.run(ctx, goal, observations);
        }
        let client = self.clone();
        stream::once(async move {
            let (tx, rx) = mpsc::channel(1);
            let worker = ctx.clone();
            telemetry::spawn(async move {
                let result = client.drive(&worker, goal, observations, &tx).await;
                let _ = tx
                    .send(result.map(|status| MotorEvent::Finished { status }))
                    .await;
            });
            stream::try_unfold(rx, move |mut rx| {
                let ctx = ctx.clone();
                async move {
                    let event = cancellable(&ctx, async { rx.recv().await.transpose() }).await?;
                    Ok(event.map(|event| (event, rx)))
                }
            })
        })
        .flatten()
        .boxed()
    }
}

fn retryable_close(message: &str) -> bool {
    message
        .strip_prefix("VLA closed with code ")
        .is_some_and(|code| matches!(code, "1000" | "1001" | "1011"))
}

async fn begin_session(socket: &mut Socket, sid: &str) -> Result<(), ModelError> {
    socket
        .send(Request::SessionBegin { session_id: sid })
        .await?;
    if !matches!(socket.receive().await?, Reply::SessionReady { session_id } if session_id == sid) {
        return Err(ModelError::Protocol(
            "Expected matching session_ready".into(),
        ));
    }
    Ok(())
}

fn instruction(goal: &MotorGoal) -> Result<String, ModelError> {
    fn target(t: &Target) -> Result<String, ModelError> {
        match t {
            Target::Query(s) if !s.trim().is_empty() => Ok(s.clone()),
            Target::Point(p) if valid_point(*p) => {
                Ok(format!("normalized point ({}, {})", p.x, p.y))
            }
            _ => Err(ModelError::Config("Invalid VLA target".into())),
        }
    }
    Ok(match goal {
        MotorGoal::Locate { query } => format!("Locate {}", target(query)?),
        MotorGoal::Move { query } => format!("Move the pointer to {}", target(query)?),
        MotorGoal::Click { count: 0, .. } => {
            return Err(ModelError::Config("Invalid VLA click count".into()));
        }
        MotorGoal::Click {
            query,
            button,
            count,
        } => format!(
            "Click {} with the {button:?} button {count} time(s)",
            target(query)?
        ),
        MotorGoal::Drag { from, to } => format!("Drag {} to {}", target(from)?, target(to)?),
        MotorGoal::Scroll { target: at, delta } => format!("Scroll by {delta} at {}", target(at)?),
    })
}

async fn encode(frame: Arc<RgbaImage>) -> Result<Vec<u8>, ModelError> {
    if frame.width() == 0 || frame.height() == 0 {
        return Err(ModelError::Config("Empty VLA image".into()));
    }
    tokio::task::spawn_blocking(move || {
        let rgb: RgbImage = frame.convert();
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg, 90)
            .encode_image(&rgb)
            .map_err(|_| ModelError::Config("Cannot encode VLA image".into()))?;
        Ok(jpeg)
    })
    .await
    .map_err(|_| ModelError::Unavailable("JPEG encoder stopped".into()))?
}

fn state(obs: &Observation) -> Result<[f64; 5], ModelError> {
    let Some(p) = obs.pointer else {
        return Ok([0.5, 0.5, 0., 0., 0.]);
    };
    if !valid_point(p.point) {
        return Err(ModelError::Config(
            "Invalid observed pointer position".into(),
        ));
    }
    Ok([
        p.point.x,
        p.point.y,
        f64::from(p.left),
        f64::from(p.right),
        f64::from(p.scroll),
    ])
}

async fn play(
    socket: &mut Socket,
    config: &Config,
    sid: &str,
    (first, jpeg): (Observation, Vec<u8>),
    observations: Input<Observation>,
    tx: &Sender,
    goal: MotorGoal,
) -> Result<MotorStatus, ModelError> {
    let locate = matches!(goal, MotorGoal::Locate { .. });
    let required = match goal {
        MotorGoal::Click { button, count, .. } => Some((button, count)),
        MotorGoal::Drag { .. } => Some((MouseButton::Left, 1)),
        _ => None,
    };
    let mut held = false;
    let mut releases = 0;
    let origin = first.captured_at;
    let mut last_capture = origin;
    let bounds = first.bounds;
    let size = first.frame.dimensions();
    let mut frames = stream::once(async move { Ok((first, jpeg)) })
        .chain(observations.then(|obs| async move {
            if obs.bounds != bounds || obs.frame.dimensions() != size {
                return Err(ModelError::Protocol(
                    "VLA view changed during session".into(),
                ));
            }
            let jpeg = encode(obs.frame.clone()).await?;
            Ok((obs, jpeg))
        }))
        .boxed();

    let mut pointer = Pointer::default();
    let mut frame_id = 0u64;
    let mut next_request = 0;
    let mut awaiting_ack = None;
    let mut pending = None;
    let mut eof = false;
    // Send the intermediate captures while the worker is computing a burst.
    // Bound the queue to one outstanding ack and one inference request.
    while !eof || awaiting_ack.is_some() || pending.is_some() {
        tokio::select! {
            biased;
            message = socket.receive() => {
                match message? {
                    Reply::ObsAck { session_id, frame_id, observation_id } => {
                        let Some((id, oid)) = awaiting_ack.take() else {
                            return Err(ModelError::Protocol("Unexpected obs_ack".into()));
                        };
                        if session_id != sid || id != frame_id || observation_id.is_some_and(|value| value != oid) {
                            return Err(ModelError::Protocol("Mismatched obs_ack".into()));
                        }
                    }
                    Reply::Actions(action) => {
                        let Some((id, oid, started)) = pending.take() else {
                            return Err(ModelError::Protocol("Unexpected actions".into()));
                        };
                        if action.session_id != sid || id != action.read_frame_id
                            || awaiting_ack == Some((id, oid))
                            || action.observation_id.is_some_and(|value| value != oid) {
                            return Err(ModelError::Protocol("Mismatched VLA actions".into()));
                        }
                        let states = pointer.burst(&action, config)?;
                        telemetry::record(|trace| trace.steps.push(telemetry::Step {
                            observation_id: oid, frame_id: id, elapsed: Instant::now() - started,
                            old_frame_id: action.old_frame_id, first_frame_id: action.first_frame_id,
                            inference_ms: action.inference_ms, cache: action.cache,
                            status: match action.step_status {
                                Some(Status::Complete) => "complete",
                                Some(Status::Impossible) => "impossible",
                                _ => "none",
                            },
                        }));
                        if matches!(action.step_status, Some(Status::Impossible)) {
                            return Ok(MotorStatus::TargetNotFound);
                        }
                        // Count proposed pairs across bursts. Control counts only applied releases.
                        if let Some((button, count)) = required {
                            for row in &states {
                                let down = match button {
                                    MouseButton::Left => row.state.left,
                                    MouseButton::Right => row.state.right,
                                    MouseButton::Middle => false,
                                };
                                if held && !down {
                                    releases += 1;
                                    if releases == count {
                                        break;
                                    }
                                }
                                held = down;
                            }
                        }
                        // Inspect is read-only. A completed step supplies its endpoint
                        // on the original frame, never button or wheel events.
                        let event = if locate {
                            if !matches!(action.step_status, Some(Status::Complete)) {
                                return Ok(MotorStatus::TargetNotFound);
                            }
                            MotorEvent::Target { observation_id: oid, point: states[3].state.point, bounds: None }
                        } else {
                            MotorEvent::Samples { observation_id: oid, timed_pointer_states: states }
                        };
                        tx.send(Ok(event))
                            .await.map_err(|_| ModelError::Cancelled)?;
                        if matches!(action.step_status, Some(Status::Complete))
                            || required.is_some_and(|(_, count)| releases == count)
                        {
                            break;
                        }
                    }
                    _ => return Err(ModelError::Protocol("Expected obs_ack or actions".into())),
                }
            }
            frame = frames.next(), if !eof && awaiting_ack.is_none() &&
                (pending.is_none() || frame_id < next_request) => {
                let Some(frame) = frame else {
                    eof = true;
                    continue;
                };
                let (obs, jpeg) = frame?;
                if obs.captured_at < last_capture {
                    return Err(ModelError::Protocol("Out-of-order capture".into()));
                }
                last_capture = obs.captured_at;
                let request = frame_id >= next_request;
                let observation_id = obs.observation_id;
                if request {
                    next_request = frame_id.saturating_add(config.image_schedule.request_stride);
                    pending = Some((frame_id, observation_id, Instant::now()));
                }
                socket.send(Request::Obs {
                    session_id: sid, frame_id, observation_id, frame: &jpeg, request,
                    state: state(&obs)?, t: (obs.captured_at - origin).as_secs_f64(),
                }).await?;
                awaiting_ack = Some((frame_id, observation_id));
                frame_id += 1;
                eof = locate;
            }
        }
    }
    if required.is_some_and(|(_, count)| releases != count) {
        return Err(ModelError::Protocol(
            "Incomplete VLA button trajectory".into(),
        ));
    }
    Ok(MotorStatus::Completed)
}

#[derive(Default)]
struct Pointer {
    held: Option<NormPoint>,
    scroll: f64,
}

impl Pointer {
    fn burst(
        &mut self,
        action: &Actions,
        config: &Config,
    ) -> Result<Vec<TimedPointerState>, ModelError> {
        if !action.inference_ms.is_finite()
            || action.inference_ms < 0.
            || action.first_frame_id <= action.read_frame_id
        {
            return Err(ModelError::Protocol("Invalid VLA action timing".into()));
        }
        let play = &config.play;
        let mut states = Vec::with_capacity(4);
        for (i, [x, y, l, r, s]) in action.rows.into_iter().enumerate() {
            let mut point = NormPoint { x, y };
            if !valid_point(point) || ![l, r, s].iter().all(|value| value.is_finite()) {
                return Err(ModelError::Protocol("Invalid VLA pointer state".into()));
            }
            if let Some(prev) = self.held
                && (x - prev.x).hypot(y - prev.y) < play.cursor_deadzone
            {
                point = prev;
            }
            self.held = Some(point);
            if s.abs() >= play.scroll_threshold {
                self.scroll += s * play.scroll_gain;
            }
            if self.scroll < f64::from(i32::MIN) || self.scroll > f64::from(i32::MAX) {
                return Err(ModelError::Protocol("Invalid VLA scroll delta".into()));
            }
            let scroll = self.scroll.trunc() as i32;
            self.scroll -= f64::from(scroll);
            // Round each absolute offset once. Repeatedly adding a rounded period drifts.
            let ticks = u128::from(action.first_frame_id - action.read_frame_id) + i as u128;
            let hz = u128::from(config.control_hz);
            let nanos = (ticks * 1_000_000_000 + hz / 2) / hz;
            let offset = Duration::from_nanos(
                nanos
                    .try_into()
                    .map_err(|_| ModelError::Protocol("Invalid VLA action offset".into()))?,
            );
            states.push(TimedPointerState {
                offset,
                state: PointerState {
                    point,
                    left: l > play.button_threshold,
                    right: r > play.button_threshold,
                    scroll,
                },
            });
        }
        Ok(states)
    }
}
