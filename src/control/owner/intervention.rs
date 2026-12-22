//! Only the owner may turn a physical hold into a conversational cue.
use super::*;
use crate::desktop::F8Edge;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum InputUse {
    Free,
    Pointing(PointingCue),
    Actuating,
}

impl Owner {
    fn cue(&mut self, cue: PointingCue) {
        if let Some(brain) = &mut self.dialogue
            && let Some(epoch) = brain.epoch
            && let Some(frame) = &self.last
            && cue.observation_id == frame.observation_id
        {
            brain.enqueue(
                BrainInput::Pointing {
                    epoch,
                    observation: frame.clone(),
                    scene_revision: self.status.scene_revision,
                    cue,
                },
                None,
                self.status.scene_revision,
            );
        }
    }

    pub(super) fn retire_pointing(&mut self) {
        if let InputUse::Pointing(cue) = self.input_use {
            self.input_use = InputUse::Free;
            self.cue(PointingCue { point: None, ..cue });
        }
    }

    // This runs on the input loop. Bound both drawing and clearing the ring.
    pub(super) async fn paint_pointing(&mut self) -> Result<(), OverlayError> {
        tokio::time::timeout(Duration::from_millis(80), self.present())
            .await
            .map_err(|_| OverlayError::Unavailable("Pointing display timed out".into()))?
    }

    async fn pointing_input(&mut self, event: &InputEvent) -> bool {
        let edge = event.f8_edge(self.config.conversational_pointing);
        // A configured pointing key has no function on a trusted review card.
        if self.status.state == Reviewing {
            return edge.is_some();
        }
        if edge == Some(F8Edge::Up) && matches!(self.input_use, InputUse::Pointing(_)) {
            self.retire_pointing();
            if let Err(error) = self.paint_pointing().await {
                self.report_error(error);
            }
            return true;
        }
        let Some(frame) = &self.last else {
            return false;
        };
        let point = match (self.input_use, edge, &event.kind) {
            (InputUse::Free, Some(F8Edge::Down), _) => {
                let Some(pointer) = frame.pointer else {
                    return false;
                };
                pointer.point
            }
            (InputUse::Pointing(_), Some(F8Edge::Down), _) => return true,
            (InputUse::Pointing(cue), _, InputKind::Motion { dx, dy })
                if frame.observation_id == cue.observation_id =>
            {
                let Some(mut point) = cue.point else {
                    return false;
                };
                let shift = |p: f64, delta: f64, extent: u32| {
                    if extent <= 1 {
                        0.
                    } else {
                        (p + delta / f64::from(extent - 1)).clamp(0., 1.)
                    }
                };
                point.x = shift(point.x, *dx, frame.bounds.width);
                point.y = shift(point.y, *dy, frame.bounds.height);
                if Some(point) == cue.point {
                    return true;
                }
                point
            }
            _ => return false,
        };
        if self.status.state != Running
            || self.job.is_some()
            || self.pending.is_some()
            || self.overlay.active_trusted().is_some()
            || self.monitor != MonitorState::Healthy
            || !self.intervention_available()
            || !self.models.brain.supports_pointing()
            || !self
                .dialogue
                .as_ref()
                .is_some_and(|d| d.can_point(frame.observation_id, self.status.scene_revision))
        {
            self.retire_pointing();
            return false;
        }
        let cue = PointingCue {
            observation_id: frame.observation_id,
            point: Some(point),
        };
        self.input_use = InputUse::Pointing(cue);
        if let Err(error) = self.paint_pointing().await {
            self.retire_pointing();
            self.report_error(error);
            // The original request may already be queued on the native thread.
            let _ = self.paint_pointing().await;
        } else {
            self.cue(cue);
        }
        true
    }

    pub(super) async fn input(&mut self, event: InputEvent) {
        if !event
            .source
            .may_interrupt(self.config.interrupt_on_external_input)
        {
            return;
        }
        let physical = event.source == InputSource::Physical;
        if physical && self.input_use != InputUse::Actuating && self.pointing_input(&event).await {
            return;
        }
        let cause = if physical {
            PauseCause::PhysicalTakeover
        } else {
            PauseCause::ExternalInput
        };
        // Physical events can queue while a local speech interruption drains.
        let running = self.input_use == InputUse::Actuating
            || self.status.state == Running
            || (matches!(self.status.state, Ready | Listening)
                && (self.authority.current_owner().is_some() || self.browser_check.is_some()))
            || self.job.is_some() && self.pending.is_none()
            || (self.status.state == Listening
                && self.takeover_until.is_some_and(|until| event.at <= until));
        let (input, distance) = match &event.kind {
            InputKind::Motion { dx, dy } => ("mouse_deadband", Some(dx.hypot(*dy).round())),
            InputKind::Key { .. } => ("key_interrupt", None),
            InputKind::Button { .. } => ("mouse_button", None),
            InputKind::Scroll { .. } => ("mouse_wheel", None),
        };
        let takeover = match event.kind {
            _ if event.is_interrupting_escape(self.config.interrupt_on_external_input) => {
                if self
                    .last_escape
                    .as_ref()
                    .and_then(|last| event.interval_since(last))
                    .is_some_and(|gap| gap <= DOUBLE_ESCAPE_WINDOW)
                {
                    self.last_escape = None;
                    let _ = self.interrupt(Terminated).await;
                    return;
                }
                self.last_escape = Some(event);
                if !matches!(self.status.state, Paused | Terminated) {
                    self.flight_pause("escape", serde_json::json!({"cause": cause}));
                    let _ = self.pause_for(cause).await;
                }
                return;
            }
            InputKind::Key { key, pressed } if physical && self.status.state == Reviewing => {
                match key.to_ascii_lowercase().as_str() {
                    "ctrl" | "control" | "control_l" | "control_r" => {
                        self.review_ctrl = pressed && self.job.is_none();
                        return;
                    }
                    "enter" | "return" | "ctrl+enter"
                        if pressed
                            && (self.review_ctrl || key.eq_ignore_ascii_case("ctrl+enter")) =>
                    {
                        self.review_ctrl = false;
                        self.activate_review(
                            self.status.review_id.unwrap(),
                            ReviewOrigin::PhysicalShortcut,
                        )
                        .await;
                        return;
                    }
                    _ => pressed,
                }
            }
            InputKind::Key { pressed, .. } => pressed,
            // The user must be able to move the pointer to a trusted decision.
            InputKind::Motion { dx, dy } => {
                running
                    && dx.hypot(dy) > self.config.deadband_px
                    && self.overlay.active_trusted().is_none()
            }
            InputKind::Button {
                pressed,
                on_overlay,
                ..
            } => pressed && !(physical && on_overlay),
            InputKind::Scroll { delta } => {
                let owned = physical
                    && self.status.state == Reviewing
                    && self.pending.as_ref().is_some_and(|pending| {
                        !pending.withdrawn
                            && pending.pin.is_some()
                            && self.desktop.review_scroll_owner(&event)
                                == Some(pending.prompt.presentation_id)
                    });
                delta != 0 && !owned
            }
        };
        if takeover && (running || self.status.state == Reviewing) {
            self.flight_pause(
                input,
                serde_json::json!({"cause": cause, "distance_px": distance}),
            );
            let _ = self.pause_for(cause).await;
        }
    }
}
