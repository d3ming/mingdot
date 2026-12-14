use super::*;
use tokio::sync::oneshot;
pub(super) mod device_control;
use device_control::{EnrolledDevice, PendingVolume, VoiceOrigin};

pub(super) struct Satellite {
    pub(super) device_id: Option<String>,
    pub(super) accepts_downlink_24k: bool,
    // None preserves the legacy behavior of a trigger before Hello, but does
    // not authorize Gaoming capture before the satellite declares its mute state.
    pub(super) muted: Option<bool>,
    pub(super) tx: mpsc::Sender<Outbound>,
    pub(super) reply_interrupt: bool,
    pub(super) device_volume: bool,
    pub(super) enrollment: Option<EnrolledDevice>,
}

const ECHO_SHOW_UPLINK_GAIN: f32 = 8.0; // +18 dB to match TECHO5's +21 dB Assist leveling

fn is_echo_show(device_id: Option<&str>) -> bool {
    device_id.is_some_and(|id| id.starts_with("echo-show"))
}

fn apply_pcm16_gain(pcm: &mut [u8], factor: f32) {
    for chunk in pcm.as_chunks_mut::<2>().0 {
        let sample = i16::from_le_bytes(*chunk) as f32;
        let boosted = (sample * factor).clamp(i16::MIN as f32, i16::MAX as f32) as i16;
        *chunk = boosted.to_le_bytes();
    }
}

impl Satellite {
    pub(super) fn control(&self, message: ControlMessage) -> Result<()> {
        self.tx
            .try_send(Outbound::Plain(Message::Text(message.to_json()?.into())))?;
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct BridgeState {
    pub(super) clients: HashMap<u64, Satellite>,
    pub(super) preflight: Option<Preflight>,
    call: Option<Call>,
    next_call_id: u64,
    downlink_seq: u32,
    shutting_down: bool,
    pending_volume: Option<PendingVolume>,
    volume_serial: Arc<Mutex<()>>,
    dot_volume_worker: Arc<Mutex<Option<crate::bridge::gaoming::Worker>>>,
    next_volume_request: u64,
}

const FIRST_REPLY_EPOCH: u64 = 1;

struct Call {
    id: u64,
    owner: u64,
    kind: BackendKind,
    phase: CallPhase,
    state: SessionState,
    last_activity: Instant,
    // The current backends cannot identify a new reply after a local interruption,
    // so an owner's interrupt fences this epoch and ends the whole call.
    reply_cancelled: Option<Arc<AtomicBool>>,
    // Set by an owner's reply interrupt: the call is ending, whatever its phase.
    interrupted: bool,
    input_held: Option<bool>,
    origin: Option<VoiceOrigin>,
    active: Arc<AtomicBool>,
    last_volume_request: Option<u64>,
    fenced_downlink_frames: u64,
}

#[derive(Clone, Copy)]
enum CallPhase {
    Starting { fallback: bool },
    Active { since: Instant },
    Stopping,
}

impl BridgeState {
    pub(super) fn state_for(&self, client_id: u64) -> SessionState {
        if let Some(pending) = &self.preflight
            && pending.client_id == client_id
        {
            return if pending.keep_replay {
                SessionState::Connecting
            } else {
                SessionState::Speaking
            };
        }
        self.call
            .as_ref()
            .filter(|call| call.owner == client_id)
            .map_or(SessionState::Idle, |call| call.state)
    }

    fn control(&self, id: u64, msg: ControlMessage) {
        if let Some(client) = self.clients.get(&id)
            && let Err(err) = client.control(msg)
        {
            debug!(client_id = id, %err, "Dropping control frame to slow or closed satellite");
        }
    }

    fn send_state(&self, id: u64, state: SessionState, reason: Option<String>) {
        self.control(id, ControlMessage::State { state, reason });
    }

    pub(super) fn clear_preflight(&mut self) {
        if let Some(pending) = self.preflight.take() {
            pending.turn.cancelled.store(true, Ordering::Release);
        }
    }

    fn cancel_preflight(&mut self, owner: u64) {
        if self
            .preflight
            .as_ref()
            .is_some_and(|p| p.client_id == owner)
        {
            self.clear_preflight();
            self.send_state(owner, SessionState::Idle, None);
        }
    }

    fn reserve_call(&mut self, owner: u64, kind: BackendKind, fallback: bool) -> u64 {
        let id = self.next_call_id;
        self.next_call_id += 1;
        let active = Arc::new(AtomicBool::new(true));
        self.call = Some(Call {
            id,
            owner,
            kind,
            phase: CallPhase::Starting { fallback },
            state: SessionState::Connecting,
            last_activity: Instant::now(),
            reply_cancelled: self.clients[&owner]
                .reply_interrupt
                .then(|| Arc::new(AtomicBool::new(false))),
            interrupted: false,
            input_held: None,
            origin: self.clients[&owner]
                .enrollment
                .as_ref()
                .map(|profile| VoiceOrigin::bind(profile, id, owner, active.clone())),
            active,
            last_volume_request: None,
            fenced_downlink_frames: 0,
        });
        id
    }

    fn announce_reply_context(&self, owner: u64, call_id: u64) {
        if let Some(fence) = self
            .call
            .as_ref()
            .and_then(|call| call.reply_cancelled.as_ref())
            && self.clients[&owner]
                .control(ControlMessage::ReplyContext {
                    call_id,
                    reply_epoch: FIRST_REPLY_EPOCH,
                })
                .is_err()
        {
            // Never send opted-in audio without its context.
            fence.store(true, Ordering::Release);
        }
    }

    /// Returns the call to end. Until a backend can mark reply boundaries, an
    /// owner's interrupt fences reply audio and closes the call: keeping it
    /// open would drop all later uplink and state while the satellite waits.
    /// While Starting the same applies (the fence keeps uplink from reaching
    /// the backend, and the queued stop runs once admission settles).
    pub(super) fn interrupt_reply(
        &mut self,
        owner: u64,
        request_id: u64,
        call_id: u64,
        reply_epoch: u64,
    ) -> Option<u64> {
        let client = self.clients.get(&owner)?;
        if !client.reply_interrupt {
            return None;
        }
        let mut close = None;
        let status = match self.call.as_mut() {
            Some(call)
                if call.owner == owner
                    && call.id == call_id
                    && reply_epoch == FIRST_REPLY_EPOCH
                    && !call.interrupted
                    && !matches!(call.phase, CallPhase::Stopping) =>
            {
                if let Some(fence) = &call.reply_cancelled {
                    fence.store(true, Ordering::Release);
                    call.interrupted = true;
                    call.active.store(false, Ordering::Release);
                    info!(input_held = ?call.input_held, "Reply interrupted; closing call");
                    close = Some(call.id);
                    ReplyInterruptStatus::CallClosed
                } else {
                    ReplyInterruptStatus::Unsupported
                }
            }
            _ => ReplyInterruptStatus::Superseded,
        };
        self.control(
            owner,
            ControlMessage::ReplyInterruptResult {
                request_id,
                call_id,
                reply_epoch,
                status,
            },
        );
        close
    }

    fn route_event(&mut self, kind: BackendKind, event: BackendEvent) -> Option<(u64, String)> {
        let call = self
            .call
            .as_mut()
            .filter(|call| call.kind == kind && call.state != SessionState::Idle)?;
        let owner = call.owner;
        if matches!(call.phase, CallPhase::Stopping) {
            return None;
        }
        if let BackendEvent::State {
            state: SessionState::Idle,
            reason,
        } = &event
        {
            if let Some(fence) = &call.reply_cancelled {
                fence.store(true, Ordering::Release);
            }
            call.active.store(false, Ordering::Release);
            call.state = SessionState::Idle;
            if matches!(call.phase, CallPhase::Starting { fallback: true }) {
                // The fallback path owns terminal cleanup before its replay barrier.
                return None;
            }
            return Some((
                call.id,
                reason.clone().unwrap_or_else(|| "backend_idle".into()),
            ));
        }
        if matches!(call.phase, CallPhase::Starting { fallback: true }) {
            // Muse is opening during fallback. Until the recorded prefix has
            // been replayed, Gaoming still owns the satellite's wire state.
            return None;
        }
        if let BackendEvent::InputHold(held) = event {
            call.input_held = Some(held);
            return None;
        }
        let cancelled = call
            .reply_cancelled
            .as_ref()
            .is_some_and(|fence| fence.load(Ordering::Acquire));
        let native = matches!(&event, BackendEvent::DownlinkPcm24k(_));
        match event {
            BackendEvent::State { state, reason } => {
                if cancelled {
                    return None;
                }
                call.state = state;
                if state == SessionState::Speaking {
                    call.last_activity = Instant::now();
                }
                self.send_state(owner, state, reason);
            }
            BackendEvent::DownlinkPcm(pcm) | BackendEvent::DownlinkPcm24k(pcm) => {
                if cancelled {
                    call.fenced_downlink_frames += 1;
                    return None;
                }
                let rms = compute_pcm16_rms(&pcm);
                if rms >= ACTIVITY_RMS_THRESHOLD {
                    call.last_activity = Instant::now();
                }
                if let Some(client) = self.clients.get(&owner) {
                    if is_echo_show(client.device_id.as_deref()) && rms < 15.0 {
                        return None;
                    }
                    let frame =
                        downlink_frame(pcm, native, client.accepts_downlink_24k, self.downlink_seq);
                    let message = Message::Binary(frame.encode().into());
                    let outbound = match &call.reply_cancelled {
                        Some(fence) => Outbound::Fenced(message, fence.clone()),
                        None => Outbound::Plain(message),
                    };
                    if let Err(err) = client.tx.try_send(outbound) {
                        debug!(client_id = owner, %err, "Dropping downlink to slow or closed satellite");
                    }
                }
                self.downlink_seq = self.downlink_seq.wrapping_add(1);
            }
            BackendEvent::InputHold(_) => unreachable!(),
            BackendEvent::Earcon(name) if !cancelled => {
                self.control(owner, ControlMessage::Earcon { name })
            }
            BackendEvent::Earcon(_) => {}
            BackendEvent::Error { code, message } => {
                self.control(owner, ControlMessage::Error { code, message });
            }
        }
        None
    }
}

// Backends emit untagged events on a per-backend FIFO. Fence it after stop
// (or failed admission) before releasing the reservation to another satellite.
pub(super) type EventFence = mpsc::Sender<oneshot::Sender<()>>;

pub(super) async fn route_backend_events(
    shared: Arc<SharedState>,
    kind: BackendKind,
    mut events: mpsc::Receiver<BackendEvent>,
    mut fences: mpsc::Receiver<oneshot::Sender<()>>,
) {
    loop {
        tokio::select! {
            fence = fences.recv() => {
                let Some(fence) = fence else { break };
                let mut state = shared.state.lock().await;
                for _ in 0..events.len() {
                    if let Ok(event) = events.try_recv()
                        && let Some((id, reason)) = state.route_event(kind, event)
                    {
                        let shared = shared.clone();
                        tokio::spawn(async move { shared.stop_call(id, reason).await });
                    }
                }
                let _ = fence.send(());
            }
            event = events.recv() => {
                let Some(event) = event else { break };
                if let Some((id, reason)) = shared.state.lock().await.route_event(kind, event) {
                    let shared = shared.clone();
                    tokio::spawn(async move { shared.stop_call(id, reason).await });
                }
            }
        }
    }
}

impl SharedState {
    pub(super) async fn handle_trigger(
        self: &Arc<Self>,
        owner: u64,
        action: TriggerAction,
        source: String,
        keyword: Option<String>,
    ) {
        let mut state = self.state.lock().await;
        if state.shutting_down || !state.clients.contains_key(&owner) {
            return;
        }
        if let Some(pending) = &state.preflight {
            if pending.client_id == owner {
                if action != TriggerAction::Start {
                    state.cancel_preflight(owner);
                }
            } else if action != TriggerAction::Stop {
                state.send_state(owner, SessionState::Idle, Some("bridge_busy".into()));
            }
            return;
        }
        if let Some(call) = &state.call {
            if call.owner == owner {
                if action != TriggerAction::Start {
                    let id = call.id;
                    let verb = if action == TriggerAction::Stop {
                        "stop"
                    } else {
                        "toggle"
                    };
                    let shared = self.clone();
                    tokio::spawn(async move {
                        shared
                            .stop_call(id, format!("trigger_{verb}:{source}"))
                            .await;
                    });
                }
            } else if action != TriggerAction::Stop {
                state.send_state(owner, SessionState::Idle, Some("bridge_busy".into()));
            }
            return;
        }
        if action == TriggerAction::Stop {
            return;
        }
        if self.begin_preflight(&mut state, owner, keyword.as_deref()) {
            return;
        }
        let kind = self.resolve_backend(keyword.as_deref());
        let id = state.reserve_call(owner, kind, false);
        state.send_state(owner, SessionState::Connecting, None);
        state.announce_reply_context(owner, id);
        let shared = self.clone();
        tokio::spawn(async move {
            shared
                .start_direct(id, kind, owner, &source, keyword.as_deref())
                .await;
        });
    }

    fn resolve_backend(&self, keyword: Option<&str>) -> BackendKind {
        let kind = self.config.bridge.resolve_backend_for_keyword(keyword);
        if self.backends.contains_key(&kind) {
            kind
        } else if self.backends.contains_key(&self.default_backend_kind) {
            self.default_backend_kind
        } else {
            *self
                .backends
                .keys()
                .next()
                .expect("BridgeServer must have at least one backend")
        }
    }

    async fn fence_backend(&self, kind: BackendKind) {
        let (tx, rx) = oneshot::channel();
        if self.fences[&kind].send(tx).await.is_ok() {
            let _ = rx.await;
        }
    }

    async fn sync_mute(&self, kind: BackendKind, muted: bool) {
        let backend = self.backend_for_kind(kind);
        if let Err(err) = backend.set_muted(muted).await {
            warn!(%err, backend = backend.name(), "Failed to forward mute state");
        }
    }

    async fn start_direct(
        &self,
        id: u64,
        kind: BackendKind,
        owner: u64,
        source: &str,
        keyword: Option<&str>,
    ) {
        let _transition = self.call_mutex.lock().await;
        let muted = {
            let mut state = self.state.lock().await;
            if !state.call.as_ref().is_some_and(|call| call.id == id) {
                return;
            }
            let Some(client) = state.clients.get(&owner).filter(|_| !state.shutting_down) else {
                state.call = None;
                return;
            };
            client.muted.unwrap_or(false)
        };
        self.sync_mute(kind, muted).await;
        let backend = self.backend_for_kind(kind);
        match backend.start_call().await {
            Ok(()) => {
                let mut state = self.state.lock().await;
                let call = state.call.as_mut().expect("starting call stays reserved");
                if call.state != SessionState::Idle {
                    let now = Instant::now();
                    call.phase = CallPhase::Active { since: now };
                    call.last_activity = now;
                    if call.state == SessionState::Connecting {
                        call.state = SessionState::Listening;
                    }
                }
                info!(
                    source,
                    keyword,
                    backend = backend.name(),
                    "Voice call started"
                );
            }
            Err(err) => {
                warn!(%err, source, keyword, backend = backend.name(), "Failed to start call");
                let code = match &err {
                    BackendError::Auth(_) => "auth_required",
                    BackendError::Unavailable(_) => "backend_unavailable",
                    BackendError::Runtime(_) => "backend_error",
                };
                self.fence_backend(kind).await;
                let mut state = self.state.lock().await;
                state.control(
                    owner,
                    ControlMessage::Error {
                        code: code.into(),
                        message: err.to_string(),
                    },
                );
                state.send_state(owner, SessionState::Idle, Some("start_failed".into()));
                state.call = None;
            }
        }
    }

    pub(super) async fn start_fallback(
        &self,
        keyword: Option<&str>,
        turn: &Turn,
    ) -> (&'static str, Option<Instant>) {
        let _transition = self.call_mutex.lock().await;
        let kind = self.resolve_backend(keyword);
        let owner = {
            let mut state = self.state.lock().await;
            let Some(pending) = state.preflight.as_ref().filter(|p| p.is(turn)) else {
                return ("cancelled", None);
            };
            let owner = pending.client_id;
            if turn.incomplete.load(Ordering::Acquire) {
                state.clear_preflight();
                state.send_state(owner, SessionState::Idle, Some("capture_overflow".into()));
                return ("overflow", Some(Instant::now()));
            }
            let id = state.reserve_call(owner, kind, true);
            state.announce_reply_context(owner, id);
            owner
        };
        self.sync_mute(kind, false).await;
        let backend = self.backend_for_kind(kind);
        if let Err(err) = backend.start_call().await {
            warn!(%err, backend = backend.name(), "Failed to start Gaoming fallback");
            self.fence_backend(kind).await;
            self.preflight_output(turn, PreflightOutput::Idle).await;
            self.state.lock().await.call = None;
            return ("admission_failed", Some(Instant::now()));
        }
        // Ensure the initial backend state doesn't overtake the capture or
        // duplicate our Listening update when replay is handed off.
        self.fence_backend(kind).await;
        let (outcome, replay_at) = {
            let mut state = self.state.lock().await;
            let ready = state.preflight.as_ref().is_some_and(|p| p.is(turn));
            let ended = state
                .call
                .as_ref()
                .is_some_and(|c| c.state == SessionState::Idle || c.interrupted);
            if ready && !ended && !turn.incomplete.load(Ordering::Acquire) {
                let pcm = state.preflight.take().unwrap().replay;
                let replay_at = Instant::now();
                // Keep capture, replay, and live uplink ordered. Muse enqueues
                // this prefix without waiting for backend event delivery.
                if pcm.is_empty() || backend.send_uplink_pcm(pcm).await.is_ok() {
                    let call = state.call.as_mut().unwrap();
                    let now = Instant::now();
                    call.phase = CallPhase::Active { since: now };
                    call.state = SessionState::Listening;
                    call.last_activity = now;
                    state.send_state(owner, SessionState::Listening, None);
                    return ("replayed", Some(replay_at));
                }
                state.send_state(owner, SessionState::Idle, Some("replay_failed".into()));
                ("replay_failed", Some(replay_at))
            } else {
                if ready {
                    state.clear_preflight();
                    let reason = (!ended).then(|| "capture_overflow".into());
                    state.send_state(owner, SessionState::Idle, reason);
                }
                ("cancelled", None)
            }
        };
        let reason = if outcome == "replay_failed" {
            outcome
        } else {
            "preflight_cancelled"
        };
        self.stop_backend(kind, reason).await;
        self.state.lock().await.call = None;
        (outcome, replay_at)
    }

    async fn stop_backend(&self, kind: BackendKind, reason: &str) {
        let backend = self.backend_for_kind(kind);
        if let Err(err) = backend.stop_call(reason.into()).await {
            warn!(%err, %reason, backend = backend.name(), "Error stopping call");
        }
        self.fence_backend(kind).await;
    }

    async fn stop_current(&self, id: u64, reason: String) {
        // Publish Idle only after teardown and draining the old event queue.
        // A satellite can retry as soon as it receives Idle.
        let (kind, owner) = {
            let mut state = self.state.lock().await;
            let Some(call) = state.call.as_mut().filter(|call| call.id == id) else {
                return;
            };
            call.phase = CallPhase::Stopping;
            call.active.store(false, Ordering::Release);
            if let Some(fence) = &call.reply_cancelled {
                fence.store(true, Ordering::Release);
            }
            (call.kind, call.owner)
        };
        self.stop_backend(kind, &reason).await;
        let mut state = self.state.lock().await;
        let call = state.call.take().expect("stopping call stays reserved");
        state.pending_volume.take();
        if call.reply_cancelled.is_some() {
            info!(
                fenced_downlink_frames = call.fenced_downlink_frames,
                "Negotiated reply stream closed"
            );
        }
        state.send_state(owner, SessionState::Idle, Some(reason.clone()));
        info!(%reason, backend = self.backend_for_kind(kind).name(), "Voice call stopped");
    }

    async fn stop_call(&self, id: u64, reason: String) {
        let _transition = self.call_mutex.lock().await;
        self.stop_current(id, reason).await;
    }

    pub(super) async fn watchdog(&self, idle_timeout: Duration, max_duration: Duration) {
        let _transition = self.call_mutex.lock().await;
        let expired = self.state.lock().await.call.as_ref().and_then(|call| {
            let CallPhase::Active { since } = call.phase else {
                return None;
            };
            if since.elapsed() >= max_duration {
                Some((call.id, "max_call_duration"))
            } else if call.last_activity.elapsed() >= idle_timeout {
                Some((call.id, "idle_timeout"))
            } else {
                None
            }
        });
        if let Some((id, reason)) = expired {
            warn!(%reason, "Watchdog ending active call");
            self.stop_current(id, reason.into()).await;
        }
    }

    pub(super) async fn set_client_muted(&self, owner: u64, muted: bool) {
        let call_id = {
            let mut state = self.state.lock().await;
            if let Some(client) = state.clients.get_mut(&owner) {
                client.muted = Some(muted);
            }
            if muted {
                state.cancel_preflight(owner);
            }
            state
                .call
                .as_ref()
                .filter(|c| c.owner == owner)
                .map(|c| c.id)
        };
        if let Some(id) = call_id {
            let _transition = self.call_mutex.lock().await;
            let kind = self
                .state
                .lock()
                .await
                .call
                .as_ref()
                .filter(|c| c.id == id)
                .map(|c| c.kind);
            if let Some(kind) = kind {
                self.sync_mute(kind, muted).await;
            }
        }
    }

    pub(super) async fn uplink(&self, owner: u64, mut pcm: Vec<u8>) {
        let (call_id, boost_show) = {
            let mut state = self.state.lock().await;
            let Some(client) = state.clients.get(&owner) else {
                return;
            };
            if client.muted == Some(true) {
                return;
            }
            let boost_show = is_echo_show(client.device_id.as_deref());
            if boost_show {
                apply_pcm16_gain(&mut pcm, ECHO_SHOW_UPLINK_GAIN);
            }
            if let Some(pending) = state.preflight.as_mut() {
                if pending.client_id == owner {
                    pending.accept(pcm);
                }
                return;
            }
            let Some(call) = state.call.as_ref().filter(|c| c.owner == owner) else {
                return;
            };
            (call.id, boost_show)
        };
        let _ = boost_show;
        let _transition = self.call_mutex.lock().await;
        let kind = {
            let mut state = self.state.lock().await;
            let Some(call) = state.call.as_mut().filter(|c| {
                c.id == call_id
                    && matches!(c.phase, CallPhase::Active { .. })
                    && !c
                        .reply_cancelled
                        .as_ref()
                        .is_some_and(|fence| fence.load(Ordering::Acquire))
            }) else {
                return;
            };
            if compute_pcm16_rms(&pcm) >= ACTIVITY_RMS_THRESHOLD {
                call.last_activity = Instant::now();
            }
            call.kind
        };
        let backend = self.backend_for_kind(kind);
        if let Err(err) = backend.send_uplink_pcm(pcm).await {
            debug!(client_id = owner, %err, backend = backend.name(), "Failed forwarding uplink PCM");
        }
    }

    pub(super) async fn interrupt_reply(
        self: &Arc<Self>,
        owner: u64,
        request_id: u64,
        call_id: u64,
        reply_epoch: u64,
    ) {
        let close =
            self.state
                .lock()
                .await
                .interrupt_reply(owner, request_id, call_id, reply_epoch);
        if let Some(id) = close {
            // The socket reader must not wait on the transition lock.
            let shared = self.clone();
            tokio::spawn(async move { shared.stop_call(id, "reply_interrupted".into()).await });
        }
    }

    pub(super) async fn disconnect(&self, owner: u64) {
        let id = {
            let mut state = self.state.lock().await;
            state.clients.remove(&owner);
            state.cancel_preflight(owner);
            state
                .call
                .as_ref()
                .filter(|c| c.owner == owner)
                .map(|c| c.id)
        };
        if let Some(id) = id {
            self.stop_call(id, "satellite_disconnected".into()).await;
        }
    }

    pub(super) async fn shutdown_calls(&self) {
        {
            let mut state = self.state.lock().await;
            state.shutting_down = true;
            state.clear_preflight();
        }
        let _transition = self.call_mutex.lock().await;
        let id = self.state.lock().await.call.as_ref().map(|c| c.id);
        if let Some(id) = id {
            self.stop_current(id, "bridge_shutdown".into()).await;
        }
    }
}

#[cfg(test)]
mod reply_tests {
    use super::*;

    fn client(tx: mpsc::Sender<Outbound>) -> Satellite {
        Satellite {
            device_id: None,
            accepts_downlink_24k: false,
            muted: Some(false),
            tx,
            reply_interrupt: true,
            device_volume: true,
            enrollment: None,
        }
    }

    #[test]
    fn a_full_context_queue_closes_the_reply_epoch() {
        let (tx, mut rx) = mpsc::channel(1);
        tx.try_send(Outbound::Plain(Message::Ping(vec![1].into())))
            .ok()
            .unwrap();
        let mut state = BridgeState::default();
        state.clients.insert(5, client(tx));
        let id = state.reserve_call(5, BackendKind::MuseGadgetCall, false);
        state.announce_reply_context(5, id);
        assert!(
            state
                .call
                .as_ref()
                .unwrap()
                .reply_cancelled
                .as_ref()
                .unwrap()
                .load(Ordering::Acquire)
        );
        rx.try_recv().unwrap();
        state.route_event(
            BackendKind::MuseGadgetCall,
            BackendEvent::DownlinkPcm(vec![38; 640]),
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn cancellation_fences_audio_already_in_the_socket_writer_queue() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut state = BridgeState::default();
        state.clients.insert(5, client(tx));
        let kind = BackendKind::MuseGadgetCall;
        let id = state.reserve_call(5, kind, false);
        state.announce_reply_context(5, id);
        state.call.as_mut().unwrap().phase = CallPhase::Active {
            since: Instant::now(),
        };
        state.route_event(kind, BackendEvent::DownlinkPcm(vec![38; 640]));
        state.interrupt_reply(5, 7, id, FIRST_REPLY_EPOCH);
        assert!(matches!(
            rx.try_recv().unwrap().into_message(),
            Some(Message::Text(_))
        ));
        assert!(rx.try_recv().unwrap().into_message().is_none());
        assert!(matches!(
            rx.try_recv().unwrap().into_message(),
            Some(Message::Text(_))
        ));
    }
}
