use super::*;
use crate::backends::modular::UtteranceVad;
use crate::bridge::selene_api::{CAPTURE_MS, ENDPOINT_MS, Timing, parse};

impl SharedState {
    pub(super) async fn begin_preflight(
        self: &Arc<Self>,
        client_id: u64,
        action: TriggerAction,
        source: &str,
        keyword: Option<&str>,
    ) -> bool {
        let Some(services) = self.selene_api.as_ref() else {
            return false;
        };
        if action == TriggerAction::Stop {
            return self.cancel_preflight(client_id).await;
        }
        let active = self.active_client.lock().await;
        let Some(client) = active.as_ref().filter(|client| client.id == client_id) else {
            return true;
        };
        let mut tracking = self.tracking.lock().await;
        if tracking.preflight.is_some() {
            drop(tracking);
            drop(active);
            if action == TriggerAction::Toggle {
                self.cancel_preflight(client_id).await;
            }
            return true;
        }
        if tracking.session_state != SessionState::Idle
            || client.muted
            || !services.armed()
            || !services.asr_ready()
            || self.config.bridge.resolve_backend_for_keyword(keyword)
                != BackendKind::MuseGadgetCall
            || self
                .config
                .backends
                .muse_gadget_call
                .thread_id
                .trim()
                .is_empty()
        {
            return false;
        }
        let (tx, rx) = mpsc::channel(32);
        let turn = Arc::new(Turn::default());
        tracking.preflight = Some(Preflight {
            client_id,
            turn: turn.clone(),
            audio: Some(tx),
            replay: Vec::new(),
            keep_replay: true,
        });
        tracking.session_state = SessionState::Connecting;
        if client
            .control(ControlMessage::State {
                state: SessionState::Connecting,
                reason: None,
            })
            .is_err()
        {
            tracking.clear_preflight();
            return true;
        }
        let session = self.clone();
        let keyword = keyword.map(str::to_owned);
        let source = source.to_owned();
        tokio::spawn(async move {
            session
                .run_preflight(turn, rx, &source, keyword.as_deref())
                .await;
        });
        true
    }

    pub(super) async fn cancel_preflight(&self, client_id: u64) -> bool {
        let active = self.active_client.lock().await;
        let mut tracking = self.tracking.lock().await;
        if !tracking
            .preflight
            .as_ref()
            .is_some_and(|pending| pending.client_id == client_id)
        {
            return false;
        }
        tracking.clear_preflight();
        if let Some(client) = active.as_ref().filter(|client| client.id == client_id) {
            let _ = client.control(ControlMessage::State {
                state: SessionState::Idle,
                reason: None,
            });
        }
        true
    }

    pub(super) async fn preflight_output(&self, turn: &Turn, output: PreflightOutput) -> bool {
        let active = self.active_client.lock().await;
        let mut tracking = self.tracking.lock().await;
        let Some(pending) = tracking
            .preflight
            .as_mut()
            .filter(|pending| pending.is(turn))
        else {
            return false;
        };
        let Some(client) = active
            .as_ref()
            .filter(|client| client.id == pending.client_id && !client.muted)
        else {
            return false;
        };
        match output {
            PreflightOutput::Speaking => {
                pending.audio = None;
                pending.replay.clear();
                pending.keep_replay = false;
                tracking.session_state = SessionState::Speaking;
                client
                    .control(ControlMessage::State {
                        state: SessionState::Speaking,
                        reason: None,
                    })
                    .is_ok()
            }
            PreflightOutput::Frame(pcm, seq) => client
                .tx
                .try_send(Message::Binary(
                    AudioFrame {
                        kind: AudioFrameKind::Downlink,
                        seq,
                        pcm,
                    }
                    .encode()
                    .into(),
                ))
                .is_ok(),
            PreflightOutput::Idle => {
                tracking.clear_preflight();
                client
                    .control(ControlMessage::State {
                        state: SessionState::Idle,
                        reason: None,
                    })
                    .is_ok()
            }
        }
    }

    async fn run_preflight(
        &self,
        turn: Arc<Turn>,
        mut audio: mpsc::Receiver<Vec<u8>>,
        source: &str,
        keyword: Option<&str>,
    ) {
        let services = self.selene_api.as_ref().expect("preflight service");
        let started = Instant::now();
        let mut last_speech = started;
        let mut vad = UtteranceVad::new(SPEECH_RMS, ENDPOINT_MS, 8.0, 16_000, 1);
        let utterance = tokio::time::timeout(Duration::from_millis(CAPTURE_MS), async {
            while let Some(frame) = audio.recv().await {
                if !turn.may_dispatch() {
                    break;
                }
                if compute_pcm16_rms(&frame) >= SPEECH_RMS {
                    last_speech = Instant::now();
                }
                if let Some(pcm) = vad.push_frame(&frame) {
                    // Publish the boundary and drain queued frames while the producer is fenced.
                    let _tracking = self.tracking.lock().await;
                    turn.mark_endpoint(&mut audio);
                    return Some(pcm);
                }
            }
            None
        })
        .await
        .ok()
        .flatten();
        drop(audio);
        if !turn.active() {
            return;
        }

        let endpoint = last_speech.elapsed();
        let asr_start = Instant::now();
        let transcript =
            if let Some(pcm) = utterance.filter(|_| turn.may_dispatch() && services.armed()) {
                services.decode(pcm).await
            } else {
                None
            };
        let asr = asr_start.elapsed();
        if !turn.active() {
            return;
        }
        let parse_start = Instant::now();
        let intent = transcript.and_then(|reply| {
            parse(&reply.text, keyword).filter(|intent| !intent.writes() || reply.confident())
        });
        let parsed = parse_start.elapsed();
        if let Some(intent) = intent.filter(|_| services.armed() && turn.may_dispatch()) {
            let category = intent.category();
            let announcement_chars = intent.announcement_chars();
            let execution = services.execute(intent, turn.clone()).await;
            if !turn.active() {
                return;
            }
            let compose = Instant::now();
            let pcm = services.confirmation(execution.phrase);
            if pcm.is_empty() {
                if self.preflight_output(&turn, PreflightOutput::Idle).await {
                    Self::record_timing(
                        services,
                        Timing {
                            category,
                            outcome: execution.result,
                            announcement_chars,
                            endpoint_us: endpoint.as_micros() as u64,
                            asr_us: asr.as_micros() as u64,
                            parse_us: parsed.as_micros() as u64,
                            reply_us: Some(execution.reply.as_micros() as u64),
                            verified_us: Some(execution.verified.as_micros() as u64),
                            confirmation_us: None,
                            end_to_queue_us: None,
                            end_to_replay_us: None,
                        },
                    );
                }
                return;
            }
            if !self
                .preflight_output(&turn, PreflightOutput::Speaking)
                .await
            {
                self.preflight_output(&turn, PreflightOutput::Idle).await;
                return;
            }
            let mut pace = tokio::time::interval(Duration::from_millis(20));
            pace.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            for (seq, bytes) in pcm.chunks(FRAME_BYTES).enumerate() {
                pace.tick().await;
                if !self
                    .preflight_output(&turn, PreflightOutput::Frame(bytes.to_vec(), seq as u32))
                    .await
                {
                    break;
                }
                if seq == 0 {
                    Self::record_timing(
                        services,
                        Timing {
                            category,
                            announcement_chars,
                            outcome: execution.result,
                            endpoint_us: endpoint.as_micros() as u64,
                            asr_us: asr.as_micros() as u64,
                            parse_us: parsed.as_micros() as u64,
                            reply_us: Some(execution.reply.as_micros() as u64),
                            verified_us: Some(execution.verified.as_micros() as u64),
                            confirmation_us: Some(compose.elapsed().as_micros() as u64),
                            end_to_queue_us: Some(last_speech.elapsed().as_micros() as u64),
                            end_to_replay_us: None,
                        },
                    );
                }
            }
            // Idle stops the Dot's player and clears its jitter queue.
            tokio::time::sleep(Duration::from_millis(300)).await;
            self.preflight_output(&turn, PreflightOutput::Idle).await;
        } else {
            let (fallback, replay) = self.start_call_locked(source, keyword, Some(&turn)).await;
            if let Some(replay) = replay {
                Self::record_timing(
                    services,
                    Timing {
                        category: "fallback",
                        outcome: fallback,
                        announcement_chars: None,
                        endpoint_us: endpoint.as_micros() as u64,
                        asr_us: asr.as_micros() as u64,
                        parse_us: parsed.as_micros() as u64,
                        reply_us: None,
                        verified_us: None,
                        confirmation_us: None,
                        end_to_queue_us: None,
                        end_to_replay_us: Some(
                            replay.duration_since(last_speech).as_micros() as u64
                        ),
                    },
                );
            }
        }
    }
    fn record_timing(services: &Arc<dyn Services>, timing: Timing) {
        if let Ok(json) = serde_json::to_string(&timing) {
            info!(timing = %json, "Selene API timing");
        }
        services.record(timing);
    }
}
