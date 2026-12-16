use super::*;
use std::collections::VecDeque;
use tokio::sync::oneshot;
pub(super) mod device_control;
use crate::config::LocalDeviceKind;
use device_control::{EnrolledDevice, PendingVolume, VoiceOrigin};

pub(super) struct Satellite {
    pub(super) device_id: Option<String>,
    pub(super) accepts_downlink_24k: bool,
    // None preserves the legacy behavior of a trigger before Hello, but does
    // not authorize Gaoming capture before the satellite declares its mute state.
    pub(super) muted: Option<bool>,
    pub(super) tx: mpsc::Sender<Outbound>,
    pub(super) reply_interrupt: bool,
    pub(super) resume_interrupt: bool,
    pub(super) device_volume: bool,
    pub(super) enrollment: Option<EnrolledDevice>,
    pub(super) audio: AudioPolicy,
    // Ends this socket's connection task: a newer Hello superseded it, or it
    // could not take a terminal Idle.
    pub(super) close: Arc<Notify>,
}

// Outbound slots that bulk audio may not use, so control frames, and above all
// a terminal Idle, still fit when a slow satellite lets its queue fill.
pub(super) const CONTROL_RESERVE: usize = 32;

// Uplink buffered while the backend call is still starting: 5 s of 20 ms
// frames, above the slowest Muse admission seen (2.6 s) plus a spoken
// question. It stays under Muse's 256-frame uplink queue, which drops on
// full, so one flush cannot overflow it. Satellites stream continuously, so the
// buffer fills with time rather than speech; a slow connect keeps the newest
// audio (contiguous with live uplink) and logs how much it dropped.
pub(super) const PREROLL_MAX_FRAMES: usize = 250;
const _: () = assert!(PREROLL_MAX_FRAMES <= crate::backends::muse_gadget::MUSE_UPLINK_QUEUE_FRAMES);

/// Hello feature: the satellite levels its own uplink, so the bridge adds no gain.
pub(super) const UPLINK_LEVELED_V1: &str = "uplink_leveled_v1";
/// Hello feature: the satellite owns its audible/echo gate, so the bridge
/// forwards every downlink frame.
pub(super) const SHOW_AUDIBLE_GATE_V1: &str = "show_audible_gate_v1";
// +18 dB, matching TECHO5's +21 dB Assist leveling, for Show builds that do not level.
const LEGACY_SHOW_UPLINK_GAIN: f32 = 8.0;
const LEGACY_SHOW_SILENT_DOWNLINK_RMS: f64 = 15.0;

/// Audio handling the bridge owes one satellite. Device class comes only from
/// the authenticated enrollment, never from the device_id a client claims.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) struct AudioPolicy {
    /// Linear gain applied to this satellite's uplink before the backend.
    pub(super) uplink_gain: Option<f32>,
    /// Drop downlink frames quieter than `LEGACY_SHOW_SILENT_DOWNLINK_RMS`.
    pub(super) drop_silent_downlink: bool,
    // A playout preference only. It confers no identity or control rights.
    pub(super) reply_pause: bool,
}

impl AudioPolicy {
    /// The legacy Show compensations apply only to an enrolled Echo Show that
    /// has not declared it does the same job itself.
    pub(super) fn for_client(kind: Option<LocalDeviceKind>, features: &[String]) -> Self {
        let show = kind == Some(LocalDeviceKind::EchoShow);
        let declares = |name: &str| features.iter().any(|feature| feature == name);
        Self {
            uplink_gain: (show && !declares(UPLINK_LEVELED_V1)).then_some(LEGACY_SHOW_UPLINK_GAIN),
            drop_silent_downlink: show && !declares(SHOW_AUDIBLE_GATE_V1),
            reply_pause: declares("reply_pause_2s_v1")
                && declares(UPLINK_LEVELED_V1)
                && declares(SHOW_AUDIBLE_GATE_V1),
        }
    }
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

    /// Bulk frames leave `CONTROL_RESERVE` slots free; returns false when dropped.
    pub(super) fn audio(&self, frame: Outbound) -> bool {
        self.tx.capacity() > CONTROL_RESERVE && self.tx.try_send(frame).is_ok()
    }

    /// A satellite that cannot take its terminal Idle is closed instead, so it
    /// reconnects and learns the idle state from Welcome.
    pub(super) fn idle(&self, reason: Option<String>) -> bool {
        let sent = self
            .control(ControlMessage::State {
                state: SessionState::Idle,
                reason,
            })
            .is_ok();
        if !sent {
            warn!("Outbound queue cannot take terminal Idle; closing satellite");
            self.close.notify_one();
        }
        sent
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
    // V2 tracks only provider-confirmed speech boundaries. A timer, an
    // output gap or another Speaking state cannot release a stopped reply.
    reply_epoch: u64,
    awaiting_speech: bool,
    reply_cancelled: Option<Arc<AtomicBool>>,
    // Set by an owner's reply interrupt or stop: the call is ending, whatever its phase.
    interrupted: bool,
    // The owner already got its terminal Idle; teardown must not repeat it.
    idle_sent: bool,
    input_held: Option<bool>,
    origin: Option<VoiceOrigin>,
    muse_call_id: Option<String>,
    active: Arc<AtomicBool>,
    last_volume_request: Option<u64>,
    fenced_downlink_frames: u64,
    // Uplink received while Starting, flushed in order once the call is live.
    preroll: VecDeque<Vec<u8>>,
    preroll_dropped: u64,
}

impl Call {
    fn fenced(&self) -> bool {
        self.reply_cancelled
            .as_ref()
            .is_some_and(|fence| fence.load(Ordering::Acquire))
    }

    fn buffer_preroll(&mut self, pcm: Vec<u8>) {
        if self.preroll.len() == PREROLL_MAX_FRAMES {
            self.preroll.pop_front();
            self.preroll_dropped += 1;
        }
        self.preroll.push_back(pcm);
    }
}

#[derive(Clone, Copy)]
enum CallPhase {
    Starting { fallback: bool },
    Active { since: Instant },
    Stopping,
}

impl BridgeState {
    pub(super) fn display_idle(&self) -> bool {
        self.call.is_none() && self.preflight.is_none() && !self.shutting_down
    }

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
        if state == SessionState::Idle {
            if let Some(client) = self.clients.get(&id) {
                client.idle(reason);
            }
            return;
        }
        self.control(id, ControlMessage::State { state, reason });
    }

    pub(super) fn clear_preflight(&mut self) {
        if let Some(pending) = self.preflight.take() {
            pending.turn.cancelled.store(true, Ordering::Release);
        }
    }

    pub(super) fn cancel_preflight(&mut self, owner: u64) {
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
            // A direct call buffers uplink from the trigger on, so the speaker
            // can talk while the backend admits it: show Listening at once.
            // A fallback has already heard the turn and is waiting to replay it.
            state: if fallback {
                SessionState::Connecting
            } else {
                SessionState::Listening
            },
            last_activity: Instant::now(),
            reply_cancelled: self.clients[&owner]
                .reply_interrupt
                .then(|| Arc::new(AtomicBool::new(false))),
            interrupted: false,
            idle_sent: false,
            awaiting_speech: false,
            reply_epoch: FIRST_REPLY_EPOCH,
            input_held: None,
            muse_call_id: None,
            origin: self.clients[&owner]
                .enrollment
                .as_ref()
                .map(|profile| VoiceOrigin::bind(profile, id, owner, active.clone())),
            active,
            last_volume_request: None,
            fenced_downlink_frames: 0,
            preroll: VecDeque::new(),
            preroll_dropped: 0,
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

    /// V2 stops only the current reply. V1 clients permanently disable
    /// their mic on interrupt, so only that legacy protocol needs teardown.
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
        let mut listening = false;
        let status = match self.call.as_mut() {
            Some(call) if client.resume_interrupt => {
                if call.owner != owner
                    || call.id != call_id
                    || call.reply_epoch != reply_epoch
                    || call.kind != BackendKind::MuseGadgetCall
                    || !matches!(call.phase, CallPhase::Active { .. })
                    || call.state == SessionState::Idle
                    || call.fenced()
                {
                    ReplyInterruptStatus::Superseded
                } else if let Some(fence) = &call.reply_cancelled {
                    fence.store(true, Ordering::Release);
                    call.awaiting_speech = true;
                    call.state = SessionState::Listening;
                    call.last_activity = Instant::now();
                    listening = true;
                    info!("Reply interrupted; microphone still active");
                    ReplyInterruptStatus::LocalOnly
                } else {
                    ReplyInterruptStatus::Unsupported
                }
            }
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
        if listening {
            self.send_state(owner, SessionState::Listening, None);
        }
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
                if state == SessionState::Speaking {
                    call.last_activity = Instant::now();
                }
                // The satellite already shows Listening from the trigger; a
                // repeat would restart the Dot's ring animation.
                if state == call.state && reason.is_none() {
                    return None;
                }
                call.state = state;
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
                    if client.audio.drop_silent_downlink && rms < LEGACY_SHOW_SILENT_DOWNLINK_RMS {
                        return None;
                    }
                    let frame =
                        downlink_frame(pcm, native, client.accepts_downlink_24k, self.downlink_seq);
                    let message = Message::Binary(frame.encode().into());
                    let outbound = match &call.reply_cancelled {
                        Some(fence) => Outbound::Fenced(message, fence.clone()),
                        None => Outbound::Plain(message),
                    };
                    if !client.audio(outbound) {
                        debug!(
                            client_id = owner,
                            "Dropping downlink to slow or closed satellite"
                        );
                    }
                }
                self.downlink_seq = self.downlink_seq.wrapping_add(1);
            }
            BackendEvent::SpeechStarted => {
                if let Some(client) = self.clients.get(&owner)
                    && client.resume_interrupt
                    && (!cancelled || call.awaiting_speech)
                {
                    if call.awaiting_speech {
                        info!("Interrupted call accepted next speech");
                    }
                    advance_reply_epoch(client, call);
                }
            }
            // The Show may have fenced this answer locally when its uplink
            // opened. A tap interrupt is never undone: its fence stays set.
            BackendEvent::ReplyResumed => {
                if let Some(client) = self.clients.get(&owner)
                    && client.resume_interrupt
                    && !cancelled
                    && advance_reply_epoch(client, call)
                {
                    info!(
                        reply_epoch = call.reply_epoch,
                        "Held reply resumed under a new reply number"
                    );
                }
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

/// Move the call to its next reply number on the same ordered stream as PCM.
/// The old fence is retired so already-queued audio cannot cross the boundary.
fn advance_reply_epoch(client: &Satellite, call: &mut Call) -> bool {
    let Some(epoch) = call.reply_epoch.checked_add(1) else {
        return false;
    };
    if let Some(old) = &call.reply_cancelled {
        old.store(true, Ordering::Release);
    }
    if client
        .control(ControlMessage::ReplyContext {
            call_id: call.id,
            reply_epoch: epoch,
        })
        .is_err()
    {
        client.close.notify_one();
        return false;
    }
    call.reply_epoch = epoch;
    call.awaiting_speech = false;
    call.reply_cancelled = Some(Arc::new(AtomicBool::new(false)));
    true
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
        if let Some(call) = state.call.as_mut() {
            if call.owner == owner {
                let ending = call.interrupted
                    || call.state == SessionState::Idle
                    || matches!(
                        call.phase,
                        CallPhase::Stopping | CallPhase::Starting { fallback: true }
                    );
                if action == TriggerAction::Start {
                    // A live call ignores a repeat Start; an ending one cannot take it.
                    if ending {
                        state.send_state(owner, SessionState::Idle, Some("bridge_busy".into()));
                    }
                } else if !ending {
                    let id = call.id;
                    let verb = if action == TriggerAction::Stop {
                        "stop"
                    } else {
                        "toggle"
                    };
                    let reason = format!("trigger_{verb}:{source}");
                    if matches!(call.phase, CallPhase::Starting { fallback: false }) {
                        // The start holds the transition lock for the whole
                        // connect. End the call for the satellite now; stop_call
                        // hangs up whatever the start admits.
                        call.interrupted = true;
                        call.idle_sent = true;
                        call.state = SessionState::Idle;
                        call.active.store(false, Ordering::Release);
                        if let Some(fence) = &call.reply_cancelled {
                            fence.store(true, Ordering::Release);
                        }
                        call.preroll.clear();
                        state.send_state(owner, SessionState::Idle, Some(reason.clone()));
                    }
                    let shared = self.clone();
                    tokio::spawn(async move { shared.stop_call(id, reason).await });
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
        state.send_state(owner, SessionState::Listening, None);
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
        let (muted, reply_pause) = {
            let mut state = self.state.lock().await;
            if !state.call.as_ref().is_some_and(|call| call.id == id) {
                return;
            }
            let Some(client) = state.clients.get(&owner).filter(|_| !state.shutting_down) else {
                state.call = None;
                return;
            };
            (client.muted.unwrap_or(false), client.audio.reply_pause)
        };
        self.sync_mute(kind, muted).await;
        let backend = self.backend_for_kind(kind);
        match backend.start_scoped_call(reply_pause).await {
            Ok(muse_call_id) => {
                // Hold the uplink lane from going live until the pre-roll is
                // flushed, so live frames queue behind it in order.
                let _lane = self.uplink_lane.lock().await;
                let (preroll, dropped, muted) = {
                    let mut state = self.state.lock().await;
                    let muted = state
                        .clients
                        .get(&owner)
                        .is_none_or(|c| c.muted == Some(true));
                    let call = state.call.as_mut().expect("starting call stays reserved");
                    let preroll = std::mem::take(&mut call.preroll);
                    let dropped = std::mem::take(&mut call.preroll_dropped);
                    if call.state != SessionState::Idle {
                        let now = Instant::now();
                        call.phase = CallPhase::Active { since: now };
                        call.muse_call_id = muse_call_id;
                        call.last_activity = now;
                        if call.state == SessionState::Connecting {
                            call.state = SessionState::Listening;
                        }
                    }
                    let live = call.state != SessionState::Idle && !call.fenced() && !muted;
                    (if live { preroll } else { VecDeque::new() }, dropped, muted)
                };
                // A mute change during the connect is still queued behind this
                // transition; apply the current state before flushing, or a
                // device unmuted mid-connect would flush into a muted backend.
                self.sync_mute(kind, muted).await;
                info!(
                    source,
                    keyword,
                    backend = backend.name(),
                    preroll_frames = preroll.len(),
                    preroll_dropped = dropped,
                    "Voice call started"
                );
                if dropped > 0 {
                    warn!(
                        dropped,
                        "Connect outlasted the uplink pre-roll; oldest frames dropped"
                    );
                }
                for pcm in preroll {
                    if let Err(err) = backend.send_uplink_pcm(pcm).await {
                        debug!(%err, backend = backend.name(), "Failed flushing pre-roll PCM");
                    }
                }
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
                // A stop during the connect already ended it for the satellite.
                if !state.call.as_ref().is_some_and(|call| call.idle_sent) {
                    state.control(
                        owner,
                        ControlMessage::Error {
                            code: code.into(),
                            message: err.to_string(),
                        },
                    );
                    state.send_state(owner, SessionState::Idle, Some("start_failed".into()));
                }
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
        let (owner, reply_pause) = {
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
            (owner, state.clients[&owner].audio.reply_pause)
        };
        self.sync_mute(kind, false).await;
        let backend = self.backend_for_kind(kind);
        let muse_call_id = match backend.start_scoped_call(reply_pause).await {
            Ok(id) => id,
            Err(err) => {
                warn!(%err, backend = backend.name(), "Failed to start Gaoming fallback");
                self.fence_backend(kind).await;
                self.preflight_output(turn, PreflightOutput::Idle).await;
                self.state.lock().await.call = None;
                return ("admission_failed", Some(Instant::now()));
            }
        };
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
                    call.muse_call_id = muse_call_id;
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
            // Waits out an in-flight uplink send so none reaches a stopping call.
            let _lane = self.uplink_lane.lock().await;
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
        if !call.idle_sent {
            state.send_state(owner, SessionState::Idle, Some(reason.clone()));
        }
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

    pub(super) async fn set_client_muted(self: &Arc<Self>, owner: u64, muted: bool) {
        let call_id = {
            // Orders the mute against uplink like any frame: a pre-roll flush
            // finishes before it, and no buffered frame is forwarded after it.
            let _lane = self.uplink_lane.lock().await;
            let mut state = self.state.lock().await;
            if let Some(client) = state.clients.get_mut(&owner) {
                client.muted = Some(muted);
            }
            if muted {
                state.cancel_preflight(owner);
            }
            state.call.as_mut().filter(|c| c.owner == owner).map(|c| {
                if muted {
                    // Nothing captured before a mute is flushed after it.
                    c.preroll.clear();
                }
                c.id
            })
        };
        // The bridge already drops this owner's uplink. Mirror the mute into
        // the backend off the socket reader: a start in progress holds the
        // transition lock for the whole connect.
        if let Some(id) = call_id {
            let shared = self.clone();
            tokio::spawn(async move {
                let _transition = shared.call_mutex.lock().await;
                let target = {
                    let state = shared.state.lock().await;
                    let muted = state.clients.get(&owner).and_then(|c| c.muted);
                    state
                        .call
                        .as_ref()
                        .filter(|c| c.id == id)
                        .zip(muted)
                        .map(|(c, muted)| (c.kind, muted))
                };
                // Read the latest value so reordered tasks cannot leave a stale mute.
                if let Some((kind, muted)) = target {
                    shared.sync_mute(kind, muted).await;
                }
            });
        }
    }

    /// Never takes the transition lock: while the call is Starting, uplink
    /// goes to its bounded pre-roll; once Active it goes straight to the backend.
    pub(super) async fn uplink(&self, owner: u64, mut pcm: Vec<u8>) {
        let _lane = self.uplink_lane.lock().await;
        let kind = {
            let mut state = self.state.lock().await;
            let Some(client) = state.clients.get(&owner) else {
                return;
            };
            if client.muted == Some(true) {
                return;
            }
            if let Some(gain) = client.audio.uplink_gain {
                apply_pcm16_gain(&mut pcm, gain);
            }
            if let Some(pending) = state.preflight.as_mut() {
                if pending.client_id == owner {
                    pending.accept(pcm);
                }
                return;
            }
            let Some(call) = state.call.as_mut().filter(|c| {
                c.owner == owner
                    && !c.interrupted
                    && (!c.fenced() || (c.awaiting_speech && c.active.load(Ordering::Acquire)))
            }) else {
                return;
            };
            match call.phase {
                CallPhase::Starting { fallback: false } => {
                    call.buffer_preroll(pcm);
                    return;
                }
                CallPhase::Active { .. } => {}
                CallPhase::Starting { fallback: true } | CallPhase::Stopping => return,
            }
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
            self.publish_standby(&state);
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

    /// Backends may keep a connection ready only while a satellite is connected.
    pub(super) fn publish_standby(&self, state: &BridgeState) {
        let connected = state.clients.values().any(|c| c.device_id.is_some());
        for backend in self.backends.values() {
            backend.set_standby(connected);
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
mod audio_policy_tests {
    use super::*;
    use LocalDeviceKind::*;

    type Row<'a> = (Option<LocalDeviceKind>, &'a [&'a str], Option<f32>, bool);

    #[test]
    fn reply_pause_requires_opt_in_and_both_show_audio_features() {
        let mut features = vec![
            "reply_pause_2s_v1".to_string(),
            "uplink_leveled_v1".to_string(),
        ];
        assert!(!AudioPolicy::for_client(None, &features).reply_pause);
        features.push("show_audible_gate_v1".to_string());
        assert!(AudioPolicy::for_client(None, &features).reply_pause);
        assert!(AudioPolicy::for_client(Some(EchoShow), &features).reply_pause);
        features.remove(0);
        assert!(!AudioPolicy::for_client(Some(EchoShow), &features).reply_pause);
    }

    /// Every row of the A5 contract: legacy x8 gain only for an enrolled Echo
    /// Show without uplink_leveled_v1, the silent-downlink drop only for one
    /// without show_audible_gate_v1, nothing for anyone else.
    #[test]
    fn legacy_show_compensation_follows_enrollment_and_declared_features() {
        let none: &[&str] = &[];
        // The Hello wire strings, as the Show declares them.
        let leveled = &["uplink_leveled_v1"];
        let gated = &["show_audible_gate_v1"];
        let both = &["uplink_leveled_v1", "show_audible_gate_v1"];
        let rows: &[Row] = &[
            (Some(EchoShow), none, Some(8.0), true),
            (Some(EchoShow), leveled, None, true),
            (Some(EchoShow), gated, Some(8.0), false),
            (Some(EchoShow), both, None, false),
            (Some(Dot), none, None, false),
            (Some(Dot), both, None, false),
            (Some(TestClient), none, None, false),
            (Some(TestClient), both, None, false),
            // Unenrolled, whatever device_id it claims in Hello.
            (None, none, None, false),
            (None, both, None, false),
        ];
        for &(kind, features, gain, drop) in rows {
            let features: Vec<String> = features.iter().map(|f| (*f).into()).collect();
            assert_eq!(
                AudioPolicy::for_client(kind, &features),
                AudioPolicy {
                    uplink_gain: gain,
                    drop_silent_downlink: drop,
                    reply_pause: false,
                },
                "{kind:?} {features:?}"
            );
        }
    }
}

#[cfg(test)]
mod reply_tests {
    use super::*;
    use futures_util::FutureExt;

    fn client(tx: mpsc::Sender<Outbound>) -> Satellite {
        Satellite {
            device_id: None,
            accepts_downlink_24k: false,
            muted: Some(false),
            tx,
            reply_interrupt: true,
            resume_interrupt: false,
            device_volume: true,
            enrollment: None,
            audio: AudioPolicy::default(),
            close: Arc::default(),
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
    /// Audit S7: terminal Idle was try_sent into the queue downlink PCM fills,
    /// so a slow Show could miss it and sit in-call with its wake word off.
    fn terminal_idle_reaches_a_satellite_whose_queue_downlink_filled() {
        let (tx, mut rx) = mpsc::channel(CLIENT_OUTBOUND_CAPACITY);
        let mut state = BridgeState::default();
        let mut legacy = client(tx);
        legacy.reply_interrupt = false;
        let close = legacy.close.clone();
        state.clients.insert(5, legacy);
        let kind = BackendKind::MuseGadgetCall;
        state.reserve_call(5, kind, false);
        state.call.as_mut().unwrap().phase = CallPhase::Active {
            since: Instant::now(),
        };
        for _ in 0..CLIENT_OUTBOUND_CAPACITY {
            state.route_event(kind, BackendEvent::DownlinkPcm(vec![38; 640]));
        }
        state.send_state(5, SessionState::Idle, Some("idle_timeout".into()));
        let mut last = None;
        while let Ok(queued) = rx.try_recv() {
            last = queued.into_message();
        }
        assert_eq!(
            last,
            Some(Message::Text(
                r#"{"type":"state","state":"idle","reason":"idle_timeout"}"#.into()
            ))
        );
        assert!(close.notified().now_or_never().is_none());

        // A queue full even of control frames cannot take Idle: close instead.
        let (tx, _rx) = mpsc::channel(1);
        tx.try_send(Outbound::Plain(Message::Text("{}".into())))
            .ok()
            .unwrap();
        let stuck = client(tx);
        assert!(!stuck.idle(None));
        assert!(stuck.close.notified().now_or_never().is_some());
    }

    /// Audit S3: the bridge's RMS<15 drop disagreed with the Show's own gate.
    /// A Show that owns the gate gets every frame; a legacy enrolled Show
    /// keeps the drop.
    #[test]
    fn silent_downlink_reaches_a_show_that_owns_its_audible_gate() {
        let silent = vec![0u8; 640];
        let delivered = |audio: AudioPolicy| {
            let (tx, mut rx) = mpsc::channel(CLIENT_OUTBOUND_CAPACITY);
            let mut state = BridgeState::default();
            let mut show = client(tx);
            show.reply_interrupt = false;
            show.audio = audio;
            state.clients.insert(5, show);
            let kind = BackendKind::MuseGadgetCall;
            state.reserve_call(5, kind, false);
            state.call.as_mut().unwrap().phase = CallPhase::Active {
                since: Instant::now(),
            };
            state.route_event(kind, BackendEvent::DownlinkPcm(silent.clone()));
            rx.try_recv()
                .ok()
                .and_then(Outbound::into_message)
                .map(|message| AudioFrame::decode(&message.into_data()).unwrap().pcm)
        };
        let features = |names: &[&str]| names.iter().map(|n| (*n).into()).collect::<Vec<_>>();
        let show = Some(LocalDeviceKind::EchoShow);
        let gated = AudioPolicy::for_client(show, &features(&["show_audible_gate_v1"]));
        assert_eq!(delivered(gated), Some(silent.clone()));
        assert_eq!(
            delivered(AudioPolicy::for_client(None, &[])),
            Some(silent.clone())
        );
        assert_eq!(delivered(AudioPolicy::for_client(show, &[])), None);
    }

    #[test]
    fn cancellation_fences_audio_already_in_the_socket_writer_queue() {
        let (tx, mut rx) = mpsc::channel(CLIENT_OUTBOUND_CAPACITY);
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
