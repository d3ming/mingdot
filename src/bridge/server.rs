use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::markets;
use anyhow::{Context, Result};
use futures_util::{FutureExt, SinkExt, StreamExt};
use subtle::ConstantTimeEq;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, Notify, mpsc};
use tokio::task::JoinSet;
use tokio_tungstenite::accept_hdr_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tracing::{debug, info, warn};

use crate::backends::muse_gadget::resample_pcm16_linear;
use crate::backends::{BackendError, BackendEvent, VoiceBackend};
use crate::config::{AppConfig, BackendKind};
use crate::protocol::{
    AudioFormat, AudioFrame, AudioFrameKind, ControlMessage, DEFAULT_SAMPLE_RATE,
    NATIVE_MUSE_SAMPLE_RATE, PROTOCOL_VERSION, ReplyInterruptStatus, SessionState, TriggerAction,
    compute_pcm16_rms,
};

use super::gaoming::{FRAME_BYTES, GaomingRuntime, REPLAY_MAX_BYTES, SPEECH_RMS, Services, Turn};

mod calls;
mod preflight;

use calls::device_control::EnrolledDevice;
pub use calls::device_control::{DeviceControl, DeviceVolumeReceipt, VoiceOrigin};
use calls::{BridgeState, EventFence, Satellite, route_backend_events};

#[cfg(test)]
mod gaoming_tests;

const ACTIVITY_RMS_THRESHOLD: f64 = 150.0;
const CLIENT_OUTBOUND_CAPACITY: usize = 256;
const BACKEND_EVENT_CAPACITY: usize = 256;
/// A satellite silent this long is treated as gone and its call released.
/// The Echo Show pings every 12 s and the Dot every 20 s; the bridge also
/// sends a WebSocket ping every third of this, which any reading client answers.
const CLIENT_READ_DEADLINE: Duration = Duration::from_secs(30);

/// Constant-time check of `Authorization: Bearer <token>`. Never logs token bytes.
pub fn verify_bearer_header(header_value: Option<&str>, expected_token: &str) -> bool {
    let Some(raw) = header_value else {
        return false;
    };
    let Some(provided) = raw.strip_prefix("Bearer ") else {
        return false;
    };
    let a = provided.as_bytes();
    let b = expected_token.as_bytes();
    if a.is_empty() || b.is_empty() {
        return false;
    }
    bool::from(a.ct_eq(b))
}

struct Preflight {
    client_id: u64,
    turn: Arc<Turn>,
    audio: Option<mpsc::Sender<Vec<u8>>>,
    replay: Vec<u8>,
    keep_replay: bool,
}

impl Preflight {
    fn is(&self, turn: &Turn) -> bool {
        std::ptr::eq(self.turn.as_ref(), turn) && turn.active()
    }

    fn accept(&mut self, pcm: Vec<u8>) {
        if !self.keep_replay {
            return;
        }
        if pcm.len() != FRAME_BYTES || self.replay.len() + pcm.len() > REPLAY_MAX_BYTES {
            self.turn.incomplete.store(true, Ordering::Release);
            self.audio.take();
            return;
        }
        if self.turn.endpointed.load(Ordering::Acquire) && compute_pcm16_rms(&pcm) >= SPEECH_RMS {
            self.turn.speech_resumed.store(true, Ordering::Release);
        }
        self.replay.extend_from_slice(&pcm);
        if let Some(tx) = &self.audio {
            match tx.try_send(pcm) {
                Err(mpsc::error::TrySendError::Full(_)) => {
                    self.turn.capture_gap.store(true, Ordering::Release);
                    self.audio.take();
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    self.audio.take();
                }
                Ok(()) => {}
            }
        }
    }
}

enum PreflightOutput {
    Speaking,
    Frame(Vec<u8>, u32),
    Idle,
}

enum Outbound {
    Plain(Message),
    Fenced(Message, Arc<AtomicBool>),
}

impl Outbound {
    fn into_message(self) -> Option<Message> {
        match self {
            Self::Plain(message) => Some(message),
            Self::Fenced(message, cancelled) => {
                (!cancelled.load(Ordering::Acquire)).then_some(message)
            }
        }
    }
}

struct SharedState {
    markets: Option<markets::Feed>,
    config: AppConfig,
    default_backend_kind: BackendKind,
    backends: HashMap<BackendKind, Arc<dyn VoiceBackend>>,
    /// Single-call mutex serializing start_call / stop_call transitions.
    call_mutex: Mutex<()>,
    /// Orders uplink forwarding against the pre-roll flush and call stop.
    /// Held only for one backend send, never across a backend start.
    uplink_lane: Mutex<()>,
    read_deadline: Duration,
    state: Arc<Mutex<BridgeState>>,
    fences: HashMap<BackendKind, EventFence>,
    next_client_id: AtomicU64,
    gaoming: Option<Arc<dyn Services>>,
}

impl SharedState {
    fn audio_format(&self) -> AudioFormat {
        AudioFormat {
            encoding: "pcm_s16le".to_string(),
            sample_rate: self.config.pipewire.sample_rate,
            channels: self.config.pipewire.channels,
            frame_ms: self.config.pipewire.frame_ms,
        }
    }

    fn backend_for_kind(&self, kind: BackendKind) -> Arc<dyn VoiceBackend> {
        self.backends
            .get(&kind)
            .or_else(|| self.backends.get(&self.default_backend_kind))
            .or_else(|| self.backends.values().next())
            .expect("BridgeServer must have at least one backend")
            .clone()
    }

    fn default_backend_name(&self) -> &'static str {
        self.backend_for_kind(self.default_backend_kind).name()
    }
}

fn downlink_frame(pcm: Vec<u8>, native_muse: bool, supports_24k: bool, seq: u32) -> AudioFrame {
    let (kind, pcm) = match (native_muse, supports_24k) {
        (true, true) => (AudioFrameKind::Downlink24k, pcm),
        (true, false) => (
            AudioFrameKind::Downlink,
            resample_pcm16_linear(&pcm, NATIVE_MUSE_SAMPLE_RATE, DEFAULT_SAMPLE_RATE),
        ),
        (false, _) => (AudioFrameKind::Downlink, pcm),
    };
    AudioFrame { kind, pcm, seq }
}

pub struct BridgeServer {
    markets: Option<markets::Feed>,
    state: Arc<Mutex<BridgeState>>,
    enrolled_devices: Arc<Vec<EnrolledDevice>>,
    config: AppConfig,
    token: String,
    backends: HashMap<BackendKind, Arc<dyn VoiceBackend>>,
    read_deadline: Duration,
    #[cfg(test)]
    gaoming_override: Option<Arc<dyn Services>>,
}

impl BridgeServer {
    pub fn new(config: AppConfig, token: String, backend: Arc<dyn VoiceBackend>) -> Self {
        let mut backends = HashMap::new();
        backends.insert(config.bridge.backend, backend);
        Self {
            markets: None,
            state: Arc::default(),
            enrolled_devices: Arc::default(),
            config,
            token,
            backends,
            read_deadline: CLIENT_READ_DEADLINE,
            #[cfg(test)]
            gaoming_override: None,
        }
    }

    pub fn new_routed(
        config: AppConfig,
        token: String,
        backends: HashMap<BackendKind, Arc<dyn VoiceBackend>>,
    ) -> Self {
        Self {
            markets: None,
            state: Arc::default(),
            enrolled_devices: Arc::default(),
            config,
            token,
            backends,
            read_deadline: CLIENT_READ_DEADLINE,
            #[cfg(test)]
            gaoming_override: None,
        }
    }

    /// The worker owns its network runtime and keeps only the newest display state.
    pub fn with_markets(mut self, dotenv: Option<&std::path::Path>) -> Self {
        self.markets = markets::spawn(&self.config.markets, dotenv);
        self
    }

    /// Load optional per-device credentials without affecting the shared voice bearer.
    pub fn enroll_local_devices(mut self, dotenv: Option<&std::path::Path>) -> Result<Self> {
        self.enrolled_devices = Arc::new(EnrolledDevice::load(&self.config, &self.token, dotenv)?);
        Ok(self)
    }

    /// In-process adapter. A transport must supply its own authenticated, call-correlated ingress.
    pub fn device_control(&self) -> DeviceControl {
        DeviceControl::new(self.state.clone(), self.config.deploy.ssh_host.clone())
    }

    pub async fn bind(&self) -> Result<TcpListener> {
        let addr = format!("{}:{}", self.config.bridge.host, self.config.bridge.port);
        TcpListener::bind(&addr)
            .await
            .with_context(|| format!("failed to bind bridge listener on {addr}"))
    }

    pub async fn run(self) -> Result<()> {
        let listener = self.bind().await?;
        let shutdown = async {
            let ctrl_c = tokio::signal::ctrl_c();
            #[cfg(unix)]
            {
                let mut sigterm =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                        .expect("install SIGTERM handler");
                tokio::select! {
                    _ = ctrl_c => info!("Received SIGINT; stopping bridge"),
                    _ = sigterm.recv() => info!("Received SIGTERM; stopping bridge"),
                }
            }
            #[cfg(not(unix))]
            {
                let _ = ctrl_c.await;
                info!("Received shutdown signal; stopping bridge");
            }
        };
        self.run_with_listener(listener, shutdown).await
    }

    pub async fn run_with_listener(
        self,
        listener: TcpListener,
        shutdown: impl Future<Output = ()> + Send,
    ) -> Result<()> {
        let local_addr = listener.local_addr()?;
        let mut fences = HashMap::new();
        let mut event_receivers = Vec::new();
        let mut started_names = Vec::new();
        for (&kind, backend) in &self.backends {
            let (tx, rx) = mpsc::channel(BACKEND_EVENT_CAPACITY);
            backend
                .start(tx)
                .await
                .with_context(|| format!("failed to start voice backend `{}`", backend.name()))?;
            started_names.push(backend.name());
            let (fence_tx, fence_rx) = mpsc::channel(1);
            fences.insert(kind, fence_tx);
            event_receivers.push((kind, rx, fence_rx));
        }
        started_names.sort_unstable();

        info!(
            addr = %local_addr,
            default_backend = self.config.bridge.backend.as_str(),
            backends = ?started_names,
            routes = ?self.config.bridge.routes,
            "dotdot bridge listening for satellite WebSocket connections"
        );

        let default_backend_kind = self.config.bridge.backend;
        let gaoming = if self.config.gaoming.enabled {
            #[cfg(test)]
            let override_runtime = self.gaoming_override;
            #[cfg(not(test))]
            let override_runtime: Option<Arc<dyn Services>> = None;
            override_runtime.or_else(|| GaomingRuntime::start(&self.config))
        } else {
            None
        };
        let shared = Arc::new(SharedState {
            markets: self.markets,
            config: self.config.clone(),
            default_backend_kind,
            backends: self.backends.clone(),
            call_mutex: Mutex::new(()),
            uplink_lane: Mutex::new(()),
            read_deadline: self.read_deadline,
            state: self.state,
            fences,
            next_client_id: AtomicU64::new(1),
            gaoming,
        });

        let mut event_tasks = JoinSet::new();
        for (kind, events, fences) in event_receivers {
            event_tasks.spawn(route_backend_events(shared.clone(), kind, events, fences));
        }

        // Idle silence and hard max call duration watchdog.
        let watchdog_shared = Arc::clone(&shared);
        let idle_timeout = Duration::from_secs(self.config.bridge.idle_timeout_sec);
        let max_call_duration = Duration::from_secs(self.config.bridge.max_call_duration_sec);
        let watchdog_task = tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            loop {
                tick.tick().await;
                watchdog_shared
                    .watchdog(idle_timeout, max_call_duration)
                    .await;
            }
        });

        let expected_token = Arc::new(self.token);
        let mut connections = JoinSet::new();
        tokio::pin!(shutdown);

        loop {
            tokio::select! {
                _ = &mut shutdown => {
                    break;
                }
                _ = connections.join_next(), if !connections.is_empty() => {}
                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, peer_addr)) => {
                            let conn_shared = Arc::clone(&shared);
                            let token = Arc::clone(&expected_token);
                            let enrollments = self.enrolled_devices.clone();
                            connections.spawn(handle_connection(stream, peer_addr, token, enrollments, conn_shared));
                        }
                        Err(err) => {
                            warn!(%err, "TCP accept error");
                        }
                    }
                }
            }
        }

        // Do not abort a watchdog stop mid-transition.
        shared.shutdown_calls().await;
        watchdog_task.abort();
        connections.shutdown().await;
        for backend in self.backends.values() {
            backend.shutdown().await;
        }
        event_tasks.shutdown().await;
        Ok(())
    }
}

async fn handle_connection(
    stream: TcpStream,
    peer_addr: SocketAddr,
    expected_token: Arc<String>,
    enrollments: Arc<Vec<EnrolledDevice>>,
    shared: Arc<SharedState>,
) {
    let mut enrollment = None;
    let ws_stream = match accept_hdr_async(stream, |req: &Request, resp: Response| {
        let auth = req
            .headers()
            .get(http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok());
        enrollment = enrollments
            .iter()
            .find(|profile| profile.authenticates(auth))
            .cloned();
        if enrollment.is_none() && !verify_bearer_header(auth, &expected_token) {
            warn!(%peer_addr, "Rejected WebSocket connection with missing or invalid Bearer token");
            let err_resp: ErrorResponse = http::Response::builder()
                .status(http::StatusCode::UNAUTHORIZED)
                .body(Some("unauthorized".to_string()))
                .expect("valid 401 response");
            return Err(err_resp);
        }
        Ok(resp)
    })
    .await
    {
        Ok(ws) => ws,
        Err(err) => {
            debug!(%peer_addr, %err, "WebSocket handshake failed");
            return;
        }
    };

    let client_id = shared.next_client_id.fetch_add(1, Ordering::Relaxed);
    info!(%peer_addr, client_id, "Authenticated satellite WebSocket connected");

    let (mut ws_sink, mut ws_read) = ws_stream.split();
    let (out_tx, mut out_rx) = mpsc::channel::<Outbound>(CLIENT_OUTBOUND_CAPACITY);

    let close = Arc::new(Notify::new());
    shared.state.lock().await.clients.insert(
        client_id,
        Satellite {
            device_id: None,
            tx: out_tx.clone(),
            muted: None,
            accepts_downlink_24k: false,
            reply_interrupt: false,
            resume_interrupt: false,
            device_volume: false,
            enrollment: None,
            audio: calls::AudioPolicy::default(),
            close: close.clone(),
        },
    );
    let read_deadline = shared.read_deadline;
    // Any inbound frame resets the read deadline. WebSocket pings make a
    // client that still reads answer even between its own pings.
    let keepalive = async {
        let mut tick = tokio::time::interval(read_deadline / 3);
        tick.tick().await;
        loop {
            tick.tick().await;
            if out_tx.capacity() > calls::CONTROL_RESERVE {
                let _ = out_tx.try_send(Outbound::Plain(Message::Ping(Vec::new().into())));
            }
        }
    };

    let display_enabled = AtomicBool::new(false);
    let writer = async {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last = None;
        loop {
            tokio::select! {
                biased;
                msg = out_rx.recv() => {
                    let Some(msg) = msg else { break };
                    if let Some(message) = msg.into_message()
                        && ws_sink.send(message).await.is_err() { break; }
                }
                _ = tick.tick(), if shared.markets.is_some() => {
                    // Never enqueue display traffic on the audio/control lane. Skip
                    // contention, call setup and active calls. One nonwaiting poll
                    // only: a pending socket flush can ride the next normal write.
                    if display_enabled.load(Ordering::Relaxed)
                        && let Some(feed) = &shared.markets
                        && let Some(frame) = feed.newer_than(last.as_ref())
                        && shared.state.try_lock().is_ok_and(|s| s.display_idle())
                        && out_rx.is_empty()
                    {
                        let message = Message::Text(frame.as_ref().into());
                        if matches!(ws_sink.send(message).now_or_never(), Some(Err(_))) { break; }
                        last = Some(frame);
                    }
                }
            }
        }
        let _ = ws_sink.close().await;
    };
    let reader = async {
        loop {
            let incoming = match tokio::time::timeout(read_deadline, ws_read.next()).await {
                Ok(Some(incoming)) => incoming,
                Ok(None) => break,
                Err(_) => {
                    warn!(%peer_addr, client_id, deadline_s = read_deadline.as_secs_f32(),
                        "Satellite read deadline expired; releasing its session");
                    break;
                }
            };
            match incoming {
                Ok(Message::Text(raw)) => match ControlMessage::from_json(&raw) {
                    Ok(ControlMessage::Hello {
                        protocol_version,
                        device_id,
                        muted,
                        accepts_downlink_24k,
                        features,
                        ..
                    }) => {
                        let device_class = enrollment.as_ref().map(EnrolledDevice::kind);
                        let audio = calls::AudioPolicy::for_client(device_class, &features);
                        let superseded = {
                            let mut state = shared.state.lock().await;
                            if let Some(profile) = enrollment.as_ref()
                                && !profile.matches(&device_id)
                            {
                                break;
                            }
                            match state.clients.get(&client_id) {
                                None => break,
                                Some(client) if client.device_id.is_some() => continue,
                                Some(_) => {}
                            }
                            // An enrolled device, proven by its own token, replaces
                            // its half-open predecessor. Shared-bearer clients may
                            // legitimately repeat a device_id (one config deployed
                            // to several Dots), so they coexist; the read deadline
                            // frees a half-open one.
                            let superseded: Vec<(u64, Arc<Notify>)> = state
                                .clients
                                .iter()
                                .filter(|&(&id, other)| {
                                    id != client_id
                                        && enrollment.is_some()
                                        && other
                                            .enrollment
                                            .as_ref()
                                            .is_some_and(|other| other.matches(&device_id))
                                })
                                .map(|(&id, other)| (id, other.close.clone()))
                                .collect();
                            for (old, _) in &superseded {
                                // Inert from here on: its messages find no client,
                                // and a trigger from this socket gets bridge_busy
                                // until the old call's stop completes.
                                state.clients.remove(old);
                                state.cancel_preflight(*old);
                            }
                            let client = state.clients.get_mut(&client_id).expect("checked above");
                            client.device_id = Some(device_id.clone());
                            client.enrollment = enrollment.clone();
                            client.audio = audio;
                            client.accepts_downlink_24k = accepts_downlink_24k;
                            // V2 peers advertise only v2. On an older bridge they
                            // never get a context for a destructive v1 request.
                            client.resume_interrupt = protocol_version == PROTOCOL_VERSION
                                && audio.reply_pause
                                && features.iter().any(|f| f == "reply_interrupt_v2");
                            client.reply_interrupt = client.resume_interrupt
                                || (protocol_version == PROTOCOL_VERSION
                                    && features.iter().any(|f| f == "reply_interrupt_v1"));
                            client.device_volume = client.reply_interrupt
                                && features.iter().any(|feature| feature == "device_volume_v1");
                            shared.publish_standby(&state);
                            superseded
                        };
                        info!(%peer_addr, client_id, %device_id, protocol_version, muted, ?device_class,
                            uplink_gain = ?audio.uplink_gain,
                            drop_silent_downlink = audio.drop_silent_downlink,
                            "Satellite Hello received");
                        for (old, old_close) in superseded {
                            info!(
                                client_id,
                                old_client_id = old,
                                "Hello supersedes this device's older connection"
                            );
                            old_close.notify_one();
                            // Stopping its call can wait out a whole backend start;
                            // never hold this reader (Welcome, Pong) behind it.
                            let shared = shared.clone();
                            tokio::spawn(async move { shared.disconnect(old).await });
                        }
                        shared.set_client_muted(client_id, muted).await;
                        let session_state = shared.state.lock().await.state_for(client_id);
                        let welcome = ControlMessage::Welcome {
                            protocol_version: PROTOCOL_VERSION,
                            backend: shared.default_backend_name().to_string(),
                            session_state,
                            audio_format: shared.audio_format(),
                        };
                        if let Ok(json) = welcome.to_json() {
                            let _ = out_tx
                                .send(Outbound::Plain(Message::Text(json.into())))
                                .await;
                            display_enabled.store(
                                protocol_version == PROTOCOL_VERSION
                                    && features.iter().any(|f| f == "desk_markets_v1"),
                                Ordering::Relaxed,
                            );
                        }
                    }
                    Ok(ControlMessage::ReplyInterrupt {
                        request_id,
                        call_id,
                        reply_epoch,
                    }) => {
                        shared
                            .interrupt_reply(client_id, request_id, call_id, reply_epoch)
                            .await;
                    }
                    Ok(ControlMessage::DeviceVolumeResult {
                        call_id,
                        request_id,
                        status,
                        before,
                        after,
                    }) => {
                        shared.state.lock().await.accept_device_volume(
                            client_id,
                            call_id,
                            request_id,
                            DeviceVolumeReceipt {
                                status,
                                before,
                                after,
                            },
                        );
                    }
                    Ok(ControlMessage::Trigger {
                        action,
                        source,
                        keyword,
                    }) => {
                        let source_label = format!("{source:?}").to_ascii_lowercase();
                        shared
                            .handle_trigger(client_id, action, source_label, keyword)
                            .await;
                    }
                    Ok(ControlMessage::Mute { muted }) => {
                        shared.set_client_muted(client_id, muted).await;
                    }
                    Ok(ControlMessage::Ping { ts }) => {
                        if let Ok(json) = (ControlMessage::Pong { ts }).to_json() {
                            let _ = out_tx
                                .send(Outbound::Plain(Message::Text(json.into())))
                                .await;
                        }
                    }
                    Ok(other) => {
                        debug!(
                            client_id,
                            ?other,
                            "Ignoring unexpected client control message"
                        );
                    }
                    Err(err) => {
                        warn!(client_id, %err, "Invalid JSON control frame from satellite");
                        if let Ok(json) = (ControlMessage::Error {
                            code: "invalid_message".to_string(),
                            message: err.to_string(),
                        })
                        .to_json()
                        {
                            let _ = out_tx
                                .send(Outbound::Plain(Message::Text(json.into())))
                                .await;
                        }
                    }
                },
                Ok(Message::Binary(bytes)) => match AudioFrame::decode(&bytes) {
                    Ok(frame) if frame.kind == AudioFrameKind::Uplink => {
                        shared.uplink(client_id, frame.pcm).await;
                    }
                    Ok(frame) => {
                        debug!(client_id, kind = ?frame.kind, "Ignoring non-uplink binary audio frame");
                    }
                    Err(err) => {
                        warn!(client_id, %err, "Malformed binary audio frame");
                    }
                },
                Ok(Message::Ping(payload)) => {
                    let _ = out_tx.send(Outbound::Plain(Message::Pong(payload))).await;
                }
                Ok(Message::Close(_)) => {
                    info!(%peer_addr, client_id, "Satellite sent WebSocket close");
                    break;
                }
                Ok(_) => {}
                Err(err) => {
                    debug!(%peer_addr, client_id, %err, "WebSocket read error");
                    break;
                }
            }
        }
    };
    tokio::select! {
        _ = writer => {}
        _ = reader => {}
        _ = keepalive => {}
        _ = close.notified() => {
            info!(%peer_addr, client_id, "Closing superseded or unreachable satellite");
        }
    }
    // Close the socket now; stopping its call may wait out a backend start.
    drop((ws_sink, ws_read));
    shared.disconnect(client_id).await;
    info!(%peer_addr, client_id, "Satellite disconnected");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
    use tokio::sync::oneshot;
    use tokio_tungstenite::connect_async;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    use crate::backends::BoxFuture;
    use crate::protocol::TriggerSource;

    struct FakeBackend {
        events: Mutex<Option<mpsc::Sender<BackendEvent>>>,
        call_active: AtomicBool,
        standby: AtomicBool,
        muted: AtomicBool,
    }

    impl FakeBackend {
        fn new() -> Self {
            Self {
                events: Mutex::new(None),
                call_active: AtomicBool::new(false),
                standby: AtomicBool::new(false),
                muted: AtomicBool::new(false),
            }
        }
    }

    impl VoiceBackend for FakeBackend {
        fn name(&self) -> &'static str {
            "fake-backend"
        }

        fn start(
            &self,
            events: mpsc::Sender<BackendEvent>,
        ) -> BoxFuture<'_, Result<(), BackendError>> {
            Box::pin(async move {
                *self.events.lock().await = Some(events);
                Ok(())
            })
        }

        fn start_call(&self) -> BoxFuture<'_, Result<(), BackendError>> {
            Box::pin(async move {
                self.call_active.store(true, AtomicOrdering::SeqCst);
                if let Some(tx) = self.events.lock().await.as_ref() {
                    let _ = tx
                        .send(BackendEvent::State {
                            state: SessionState::Listening,
                            reason: None,
                        })
                        .await;
                }
                Ok(())
            })
        }

        fn stop_call(&self, reason: String) -> BoxFuture<'_, Result<(), BackendError>> {
            Box::pin(async move {
                self.call_active.store(false, AtomicOrdering::SeqCst);
                if let Some(tx) = self.events.lock().await.as_ref() {
                    let _ = tx
                        .send(BackendEvent::State {
                            state: SessionState::Idle,
                            reason: Some(reason),
                        })
                        .await;
                }
                Ok(())
            })
        }

        fn send_uplink_pcm(&self, pcm: Vec<u8>) -> BoxFuture<'_, Result<(), BackendError>> {
            Box::pin(async move {
                if self.call_active.load(AtomicOrdering::SeqCst)
                    && !self.muted.load(AtomicOrdering::SeqCst)
                    && let Some(tx) = self.events.lock().await.as_ref()
                {
                    let _ = tx.send(BackendEvent::DownlinkPcm(pcm)).await;
                }
                Ok(())
            })
        }

        fn set_muted(&self, muted: bool) -> BoxFuture<'_, Result<(), BackendError>> {
            Box::pin(async move {
                self.muted.store(muted, AtomicOrdering::SeqCst);
                Ok(())
            })
        }

        fn set_standby(&self, connected: bool) {
            self.standby.store(connected, AtomicOrdering::SeqCst);
        }

        fn shutdown(&self) -> BoxFuture<'_, ()> {
            Box::pin(async move {
                self.call_active.store(false, AtomicOrdering::SeqCst);
            })
        }
    }

    #[test]
    fn muse_downlink_preserves_24k_pcm_when_supported_and_falls_back_to_16k() {
        let native = (0..480i16).flat_map(i16::to_le_bytes).collect::<Vec<_>>();
        let native_frame = downlink_frame(native.clone(), true, true, 12);
        assert_eq!(native_frame.kind, AudioFrameKind::Downlink24k);
        assert_eq!(native_frame.pcm, native);
        assert_eq!(
            AudioFrame::decode(&native_frame.encode()).unwrap(),
            native_frame
        );

        let legacy = downlink_frame(native, true, false, 13);
        assert_eq!(legacy.kind, AudioFrameKind::Downlink);
        assert_eq!(legacy.pcm.len(), 640);

        let non_muse = downlink_frame(vec![0; 640], false, true, 14);
        assert_eq!(non_muse.kind, AudioFrameKind::Downlink);
        assert_eq!(non_muse.pcm.len(), 640);
    }

    #[test]
    fn bearer_verification_handles_valid_and_invalid_tokens() {
        assert!(verify_bearer_header(
            Some("Bearer super-secret"),
            "super-secret"
        ));
        assert!(!verify_bearer_header(Some("Bearer wrong"), "super-secret"));
        assert!(!verify_bearer_header(
            Some("Basic super-secret"),
            "super-secret"
        ));
        assert!(!verify_bearer_header(None, "super-secret"));
        assert!(!verify_bearer_header(Some("Bearer "), ""));
    }

    #[tokio::test]
    async fn bridge_server_auth_handshake_trigger_and_audio_roundtrip() {
        let mut cfg = AppConfig::default();
        cfg.bridge.host = "127.0.0.1".to_string();
        cfg.bridge.port = 0;

        let token = "test-secret-token-12345".to_string();
        let backend = Arc::new(FakeBackend::new());
        let server = BridgeServer::new(
            cfg,
            token.clone(),
            Arc::clone(&backend) as Arc<dyn VoiceBackend>,
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("ws://{addr}/ws");

        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let server_task = tokio::spawn(async move {
            server
                .run_with_listener(listener, async {
                    let _ = shutdown_rx.await;
                })
                .await
                .unwrap();
        });

        // 1. Missing Authorization header -> HTTP 401.
        let unauth_err = connect_async(&url)
            .await
            .expect_err("missing auth must fail");
        match unauth_err {
            tokio_tungstenite::tungstenite::Error::Http(resp) => {
                assert_eq!(resp.status(), http::StatusCode::UNAUTHORIZED);
            }
            other => panic!("expected HTTP 401 error, got {other:?}"),
        }

        // 2. Wrong Bearer token -> HTTP 401.
        let mut bad_req = url.as_str().into_client_request().unwrap();
        bad_req.headers_mut().insert(
            http::header::AUTHORIZATION,
            http::HeaderValue::from_static("Bearer wrong-token"),
        );
        let bad_err = connect_async(bad_req)
            .await
            .expect_err("wrong auth must fail");
        match bad_err {
            tokio_tungstenite::tungstenite::Error::Http(resp) => {
                assert_eq!(resp.status(), http::StatusCode::UNAUTHORIZED);
            }
            other => panic!("expected HTTP 401 error, got {other:?}"),
        }

        // 3. Valid Bearer token handshake.
        let mut req = url.as_str().into_client_request().unwrap();
        req.headers_mut().insert(
            http::header::AUTHORIZATION,
            http::HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
        );
        let (mut ws, _) = connect_async(req).await.expect("valid token must connect");

        assert!(!backend.standby.load(AtomicOrdering::SeqCst));
        let hello = ControlMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            device_id: "echo-test".to_string(),
            muted: false,
            accepts_downlink_24k: false,
            features: Vec::new(),
            audio_format: AudioFormat::default(),
        };
        ws.send(Message::Text(hello.to_json().unwrap().into()))
            .await
            .unwrap();

        let welcome_raw = match ws.next().await.unwrap().unwrap() {
            Message::Text(t) => t,
            other => panic!("expected Welcome text frame, got {other:?}"),
        };
        match ControlMessage::from_json(&welcome_raw).unwrap() {
            ControlMessage::Welcome {
                protocol_version,
                backend: bname,
                session_state,
                ..
            } => {
                assert_eq!(protocol_version, PROTOCOL_VERSION);
                assert_eq!(bname, "fake-backend");
                assert_eq!(session_state, SessionState::Idle);
            }
            other => panic!("expected Welcome, got {other:?}"),
        }

        assert!(backend.standby.load(AtomicOrdering::SeqCst));
        // 4. Ping -> Pong.
        ws.send(Message::Text(
            ControlMessage::Ping { ts: 42.5 }.to_json().unwrap().into(),
        ))
        .await
        .unwrap();
        let pong_raw = match ws.next().await.unwrap().unwrap() {
            Message::Text(t) => t,
            other => panic!("expected Pong text frame, got {other:?}"),
        };
        assert_eq!(
            ControlMessage::from_json(&pong_raw).unwrap(),
            ControlMessage::Pong { ts: 42.5 }
        );

        // 5. Trigger Start -> Connecting + Listening.
        ws.send(Message::Text(
            ControlMessage::Trigger {
                action: TriggerAction::Start,
                source: TriggerSource::Button,
                keyword: None,
            }
            .to_json()
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();

        let mut saw_listening = false;
        for _ in 0..4 {
            let msg = tokio::time::timeout(Duration::from_secs(2), ws.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            if let Message::Text(t) = msg
                && let Ok(ControlMessage::State { state, .. }) = ControlMessage::from_json(&t)
                && state == SessionState::Listening
            {
                saw_listening = true;
                break;
            }
        }
        assert!(
            saw_listening,
            "expected Listening state after Trigger Start"
        );

        // 6. Binary uplink PCM -> echoed back as Downlink PCM frame.
        let payload = vec![0x11u8, 0x22, 0x33, 0x44, 0x55, 0x66];
        let uplink = AudioFrame {
            kind: AudioFrameKind::Uplink,
            seq: 7,
            pcm: payload.clone(),
        };
        ws.send(Message::Binary(uplink.encode().into()))
            .await
            .unwrap();

        let downlink_bytes = match tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
        {
            Message::Binary(b) => b,
            other => panic!("expected binary downlink PCM, got {other:?}"),
        };
        let decoded = AudioFrame::decode(&downlink_bytes).unwrap();
        assert_eq!(decoded.kind, AudioFrameKind::Downlink);
        assert_eq!(decoded.pcm, payload);

        // 7. Trigger Stop -> Idle.
        ws.send(Message::Text(
            ControlMessage::Trigger {
                action: TriggerAction::Stop,
                source: TriggerSource::Button,
                keyword: None,
            }
            .to_json()
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();

        let stop_msg = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        match stop_msg {
            Message::Text(t) => match ControlMessage::from_json(&t).unwrap() {
                ControlMessage::State { state, .. } => assert_eq!(state, SessionState::Idle),
                other => panic!("expected Idle state, got {other:?}"),
            },
            other => panic!("expected text State frame, got {other:?}"),
        }

        let _ = ws.close(None).await;
        tokio::time::timeout(Duration::from_secs(2), async {
            while backend.standby.load(AtomicOrdering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("last disconnect should leave standby");
        let _ = shutdown_tx.send(());
        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn bridge_routes_triggers_by_wake_word_keyword() {
        let mut cfg = AppConfig::default();
        cfg.bridge.host = "127.0.0.1".to_string();
        cfg.bridge.port = 0;
        cfg.bridge.backend = BackendKind::ChatgptDotCall;
        cfg.bridge
            .routes
            .insert("hey_dot".to_string(), BackendKind::ChatgptDotCall);
        cfg.bridge
            .routes
            .insert("hey_muse".to_string(), BackendKind::MuseGadgetCall);

        let dot_backend = Arc::new(FakeBackend::new());
        let muse_backend = Arc::new(FakeBackend::new());
        let mut backends: HashMap<BackendKind, Arc<dyn VoiceBackend>> = HashMap::new();
        backends.insert(BackendKind::ChatgptDotCall, dot_backend.clone());
        backends.insert(BackendKind::MuseGadgetCall, muse_backend.clone());

        let token = "route-test-token".to_string();
        let server = BridgeServer::new_routed(cfg, token.clone(), backends);
        let listener = server.bind().await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let server_task = tokio::spawn(async move {
            server
                .run_with_listener(listener, async move {
                    let _ = shutdown_rx.await;
                })
                .await
                .unwrap();
        });

        let mut req = format!("ws://{addr}/ws").into_client_request().unwrap();
        req.headers_mut().insert(
            http::header::AUTHORIZATION,
            http::HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
        );
        let (mut ws, _) = connect_async(req).await.unwrap();

        // Trigger with keyword "hey_muse" -> activates Muse backend only.
        ws.send(Message::Text(
            ControlMessage::Trigger {
                action: TriggerAction::Start,
                source: TriggerSource::WakeWord,
                keyword: Some("hey_muse".to_string()),
            }
            .to_json()
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();

        for _ in 0..4 {
            let msg = tokio::time::timeout(Duration::from_secs(2), ws.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            if let Message::Text(t) = msg
                && let Ok(ControlMessage::State { state, .. }) = ControlMessage::from_json(&t)
                && state == SessionState::Listening
            {
                break;
            }
        }
        assert!(muse_backend.call_active.load(AtomicOrdering::SeqCst));
        assert!(!dot_backend.call_active.load(AtomicOrdering::SeqCst));

        // Action button Toggle stops the active Muse call.
        ws.send(Message::Text(
            ControlMessage::Trigger {
                action: TriggerAction::Toggle,
                source: TriggerSource::Button,
                keyword: None,
            }
            .to_json()
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .unwrap();
        assert!(!muse_backend.call_active.load(AtomicOrdering::SeqCst));

        let _ = ws.close(None).await;
        let _ = shutdown_tx.send(());
        server_task.await.unwrap();
    }
}
