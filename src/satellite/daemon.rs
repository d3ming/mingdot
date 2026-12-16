use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use futures_util::{SinkExt, StreamExt};
use rand::Rng;
use tokio::io::AsyncReadExt;
use tokio::net::UnixStream;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tracing::{debug, info, warn};

use crate::config::AppConfig;
use crate::protocol::{
    AudioFormat, AudioFrame, AudioFrameKind, ControlMessage, DEFAULT_FRAME_BYTES,
    NATIVE_MUSE_SAMPLE_RATE, PROTOCOL_VERSION, SessionState, TriggerAction, TriggerSource,
};
use crate::satellite::hardware::{
    ActionButtonWatcher, CodecCallHold, EarconPlayer, MuteWatcher, RingController, SpeakerPlayback,
};
use crate::satellite::jitter::{AudioJitterBuffer, DEFAULT_MAX_FRAMES, DEFAULT_PREFILL_FRAMES};
use crate::satellite::wakeword::start_wake_word_worker;

const BACKOFF_INITIAL_MS: u64 = 1_000;
const BACKOFF_MAX_MS: u64 = 30_000;
const HEALTHY_SESSION_RESET: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const PING_INTERVAL: Duration = Duration::from_secs(20);
const READ_LIVENESS_TIMEOUT: Duration = Duration::from_secs(55);
/// Window after a local button/wake-word trigger during which the satellite permits opening `call.sock`.
const LOCAL_TRIGGER_ARM_WINDOW: Duration = Duration::from_secs(30);
/// How long the call mic stays open after a wake word without any bridge state.
/// The bridge answers a trigger at once and buffers 5 s of uplink while it admits the call.
const WAKE_ACK_TIMEOUT: Duration = Duration::from_secs(5);
/// Local safety cap on continuous uplink capture independent of bridge watchdogs.
const LOCAL_MAX_CALL_DURATION: Duration = Duration::from_secs(1800);

enum PlaybackCommand {
    Pcm(Vec<u8>, u32),
    Stop,
}

pub struct SatelliteDaemon {
    config: AppConfig,
    token: String,
}

impl SatelliteDaemon {
    pub fn new(config: AppConfig, token: String) -> Self {
        Self { config, token }
    }

    pub async fn run(self, mut shutdown: watch::Receiver<bool>) -> Result<()> {
        let sat = &self.config.satellite;
        let ring = RingController::new(&sat.ring_control_fifo);
        let earcon = EarconPlayer::new(&sat.pipewire_runtime_dir, sat.play_earcons);
        let mute_watcher = MuteWatcher::new(&sat.mute_state_file);

        let initial_muted = mute_watcher.read_muted();
        let is_muted = Arc::new(AtomicBool::new(initial_muted));
        let is_call_active = Arc::new(AtomicBool::new(false));

        let (mute_tx, mut mute_rx) = watch::channel(initial_muted);
        let mute_task = mute_watcher.spawn(is_muted.clone(), mute_tx, shutdown.clone());

        let (button_tx, mut button_rx) = mpsc::channel::<()>(16);
        let button_task = if sat.enable_action_button {
            Some(
                ActionButtonWatcher::new(&sat.action_button_device_name, sat.action_button_keycode)
                    .spawn(button_tx, shutdown.clone()),
            )
        } else {
            None
        };

        let (wake_tx, mut wake_rx) = mpsc::channel::<String>(16);
        let wake_handle = if sat.enable_wake_word {
            start_wake_word_worker(sat, is_muted.clone(), is_call_active.clone(), wake_tx)
        } else {
            None
        };

        // PipeWire paces speaker playback after the initial jitter buffer fills.
        let (playback_tx, playback_rx) = mpsc::channel::<PlaybackCommand>(32);
        let playback_task = spawn_playback_task(
            sat.pipewire_runtime_dir.clone(),
            self.config.pipewire.sample_rate,
            self.config.pipewire.channels,
            playback_rx,
            shutdown.clone(),
        );

        let mut backoff_ms = BACKOFF_INITIAL_MS;

        loop {
            if *shutdown.borrow() {
                break;
            }

            let session_started = Instant::now();
            let connect_res = self
                .run_connection(
                    &ring,
                    &earcon,
                    &playback_tx,
                    &is_muted,
                    &is_call_active,
                    &mut mute_rx,
                    &mut button_rx,
                    &mut wake_rx,
                    &mut shutdown,
                )
                .await;

            // Always drop active-call state, stop playback, and clear ring on disconnect.
            is_call_active.store(false, Ordering::Release);
            let _ = playback_tx.try_send(PlaybackCommand::Stop);
            if !is_muted.load(Ordering::Acquire) {
                let _ = ring.clear();
            }

            if *shutdown.borrow() {
                break;
            }

            if session_started.elapsed() >= HEALTHY_SESSION_RESET {
                backoff_ms = BACKOFF_INITIAL_MS;
            }

            match connect_res {
                Ok(()) => {
                    backoff_ms = BACKOFF_INITIAL_MS;
                }
                Err(err) => {
                    warn!(%err, "Bridge connection lost");
                }
            }

            let jitter: u64 = rand::rng().random_range(0..=500);
            let sleep_for = Duration::from_millis(backoff_ms + jitter);
            info!(
                delay_ms = sleep_for.as_millis() as u64,
                "Reconnecting to bridge"
            );
            tokio::select! {
                _ = tokio::time::sleep(sleep_for) => {}
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        break;
                    }
                }
            }
            backoff_ms = (backoff_ms * 2).min(BACKOFF_MAX_MS);
        }

        if let Some(handle) = wake_handle {
            handle.stop();
        }
        mute_task.abort();
        if let Some(t) = button_task {
            t.abort();
        }
        let _ = playback_tx.try_send(PlaybackCommand::Stop);
        playback_task.abort();
        if !is_muted.load(Ordering::Acquire) {
            let _ = ring.clear();
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_connection(
        &self,
        ring: &RingController,
        earcon: &EarconPlayer,
        playback_tx: &mpsc::Sender<PlaybackCommand>,
        is_muted: &Arc<AtomicBool>,
        is_call_active: &Arc<AtomicBool>,
        mute_rx: &mut watch::Receiver<bool>,
        button_rx: &mut mpsc::Receiver<()>,
        wake_rx: &mut mpsc::Receiver<String>,
        shutdown: &mut watch::Receiver<bool>,
    ) -> Result<()> {
        let sat = &self.config.satellite;
        let mut request = sat.bridge_url.as_str().into_client_request()?;
        request.headers_mut().insert(
            http::header::AUTHORIZATION,
            format!("Bearer {}", self.token).parse()?,
        );

        let (ws_stream, _) = tokio::time::timeout(CONNECT_TIMEOUT, connect_async(request))
            .await
            .map_err(|_| anyhow::anyhow!("timed out connecting to {}", sat.bridge_url))??;

        // Discard any wake-word or button presses queued while disconnected so stale triggers
        // can never silently open the microphone upon reconnect.
        while button_rx.try_recv().is_ok() {}
        while wake_rx.try_recv().is_ok() {}
        // Sync mute watch receiver to current value before entering select loop.
        let _ = mute_rx.borrow_and_update();

        let (mut ws_sink, mut ws_source) = ws_stream.split();

        let hello = ControlMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            device_id: sat.device_id.clone(),
            muted: is_muted.load(Ordering::Acquire),
            accepts_downlink_24k: true,
            features: Vec::new(),
            audio_format: AudioFormat {
                encoding: "pcm_s16le".to_string(),
                sample_rate: self.config.pipewire.sample_rate,
                channels: self.config.pipewire.channels,
                frame_ms: self.config.pipewire.frame_ms,
            },
        };
        ws_sink.send(Message::Text(hello.to_json()?.into())).await?;

        let mut session_state = SessionState::Idle;
        // Welcome resets the session, so a call started before it would lose
        // its mic and then refuse the bridge's Listening as unsolicited.
        let mut welcomed = false;
        let mut local_trigger_armed_until: Option<Instant> = None;
        let mut local_call_started_at: Option<Instant> = None;
        // Set while a wake-word call streams uplink before the bridge's first state.
        let mut wake_ack_deadline: Option<Instant> = None;
        let mut codec_hold = CodecCallHold::default();
        let mut codec_refresh = tokio::time::interval(Duration::from_secs(5));
        codec_refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut uplink_task: Option<JoinHandle<()>> = None;
        let (uplink_tx, mut uplink_rx) = mpsc::channel::<Vec<u8>>(64);
        let mut uplink_seq: u32 = 0;
        let mut last_rx_at = Instant::now();
        let mut ping_ticker = tokio::time::interval(PING_INTERVAL);
        ping_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ping_ticker.tick().await;

        let frame_bytes = self.config.pipewire.frame_bytes().max(DEFAULT_FRAME_BYTES);
        let call_sock_path = sat.call_mic_sock.clone();

        let result: Result<()> = loop {
            tokio::select! {
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        break Ok(());
                    }
                }
                _ = codec_refresh.tick() => codec_hold.refresh(),
                _ = ping_ticker.tick() => {
                    if last_rx_at.elapsed() >= READ_LIVENESS_TIMEOUT {
                        bail!("bridge connection timed out (no frames received for {}s)", READ_LIVENESS_TIMEOUT.as_secs());
                    }
                    if let Some(started) = local_call_started_at
                        && started.elapsed() >= LOCAL_MAX_CALL_DURATION
                    {
                        warn!("Local maximum call duration reached; stopping uplink and sending stop trigger");
                        local_call_started_at = None;
                        local_trigger_armed_until = None;
                        wake_ack_deadline = None;
                        codec_hold.set_active(false);
                        stop_uplink_capture(&mut uplink_task);
                        let stop = ControlMessage::Trigger {
                            action: TriggerAction::Stop,
                            source: TriggerSource::CallLimit,
                            keyword: None,
                        };
                        let _ = ws_sink.send(Message::Text(stop.to_json()?.into())).await;
                    }
                    let ts = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs_f64())
                        .unwrap_or(0.0);
                    let ping = ControlMessage::Ping { ts };
                    if let Err(err) = ws_sink.send(Message::Text(ping.to_json()?.into())).await {
                        break Err(err.into());
                    }
                }
                Ok(()) = mute_rx.changed() => {
                    let muted = *mute_rx.borrow_and_update();
                    info!(muted, "Hardware mute changed");
                    if muted {
                        stop_uplink_capture(&mut uplink_task);
                    } else if (session_state.is_active() || wake_ack_deadline.is_some())
                        && local_call_started_at.is_some()
                        && uplink_task.is_none()
                    {
                        uplink_task = Some(spawn_uplink_capture(
                            call_sock_path.clone(),
                            frame_bytes,
                            is_muted.clone(),
                            uplink_tx.clone(),
                        ));
                    }
                    let msg = ControlMessage::Mute { muted };
                    if let Err(err) = ws_sink.send(Message::Text(msg.to_json()?.into())).await {
                        break Err(err.into());
                    }
                }
                Some(()) = button_rx.recv() => {
                    if !welcomed {
                        info!("Ignoring Action button before the bridge's Welcome");
                        continue;
                    }
                    info!("Action button pressed; sending toggle trigger");
                    if !session_state.is_active() {
                        local_trigger_armed_until = Some(Instant::now() + LOCAL_TRIGGER_ARM_WINDOW);
                    }
                    let msg = ControlMessage::Trigger {
                        action: TriggerAction::Toggle,
                        source: TriggerSource::Button,
                        keyword: None,
                    };
                    if let Err(err) = ws_sink.send(Message::Text(msg.to_json()?.into())).await {
                        break Err(err.into());
                    }
                }
                Some(keyword) = wake_rx.recv() => {
                    if is_muted.load(Ordering::Acquire) {
                        debug!(%keyword, "Ignoring wake word while hardware muted");
                        continue;
                    }
                    if session_state.is_active() || local_call_started_at.is_some() {
                        debug!(%keyword, "Ignoring wake word during active call");
                        continue;
                    }
                    if !welcomed {
                        info!(%keyword, "Ignoring wake word before the bridge's Welcome");
                        continue;
                    }
                    info!(%keyword, "Wake word detected; sending start trigger");
                    local_trigger_armed_until = Some(Instant::now() + LOCAL_TRIGGER_ARM_WINDOW);
                    let msg = ControlMessage::Trigger {
                        action: TriggerAction::Start,
                        source: TriggerSource::WakeWord,
                        keyword: Some(keyword),
                    };
                    if let Err(err) = ws_sink.send(Message::Text(msg.to_json()?.into())).await {
                        break Err(err.into());
                    }
                    // The bridge buffers uplink from the trigger on, so open the call mic
                    // now instead of after the state round trip; speech right after the
                    // wake word would otherwise be lost. A bridge Idle closes it again.
                    local_call_started_at = Some(Instant::now());
                    wake_ack_deadline = Some(Instant::now() + WAKE_ACK_TIMEOUT);
                    is_call_active.store(true, Ordering::Release);
                    codec_hold.set_active(true);
                    if !is_muted.load(Ordering::Acquire) && uplink_task.is_none() {
                        uplink_task = Some(spawn_uplink_capture(
                            call_sock_path.clone(),
                            frame_bytes,
                            is_muted.clone(),
                            uplink_tx.clone(),
                        ));
                    }
                }
                _ = tokio::time::sleep_until(tokio::time::Instant::from_std(
                    wake_ack_deadline.unwrap_or_else(Instant::now),
                )), if wake_ack_deadline.is_some() => {
                    warn!("Bridge did not answer the wake-word trigger; closing the call mic");
                    wake_ack_deadline = None;
                    local_call_started_at = None;
                    local_trigger_armed_until = None;
                    is_call_active.store(false, Ordering::Release);
                    codec_hold.set_active(false);
                    stop_uplink_capture(&mut uplink_task);
                    let stop = ControlMessage::Trigger {
                        action: TriggerAction::Stop,
                        source: TriggerSource::WakeWord,
                        keyword: None,
                    };
                    if let Err(err) = ws_sink.send(Message::Text(stop.to_json()?.into())).await {
                        break Err(err.into());
                    }
                }
                Some(pcm) = uplink_rx.recv() => {
                    if !(session_state.is_active() || wake_ack_deadline.is_some())
                        || local_call_started_at.is_none()
                        || is_muted.load(Ordering::Acquire)
                    {
                        continue;
                    }
                    uplink_seq = uplink_seq.wrapping_add(1);
                    let frame = AudioFrame {
                        kind: AudioFrameKind::Uplink,
                        seq: uplink_seq,
                        pcm,
                    };
                    if let Err(err) = ws_sink.send(Message::Binary(frame.encode().into())).await {
                        break Err(err.into());
                    }
                }
                maybe_msg = ws_source.next() => {
                    let Some(msg_res) = maybe_msg else {
                        break Ok(());
                    };
                    let msg = match msg_res {
                        Ok(m) => m,
                        Err(err) => break Err(err.into()),
                    };
                    last_rx_at = Instant::now();
                    match msg {
                        Message::Text(text) => {
                            match ControlMessage::from_json(&text) {
                                Ok(ControlMessage::Welcome { backend, session_state: st, .. }) => {
                                    welcomed = true;
                                    wake_ack_deadline = None;
                                    info!(
                                        url = %sat.bridge_url,
                                        %backend,
                                        state = st.as_str(),
                                        muted = is_muted.load(Ordering::Acquire),
                                        "Connected to bridge"
                                    );
                                    update_session_state(
                                        &mut session_state,
                                        st,
                                        None,
                                        &mut local_trigger_armed_until,
                                        &mut local_call_started_at,
                                        is_muted,
                                        is_call_active,
                                        ring,
                                        playback_tx,
                                        &mut uplink_task,
                                        &call_sock_path,
                                        frame_bytes,
                                        &uplink_tx,
                                    );
                                    codec_hold.set_active(local_call_started_at.is_some());
                                }
                                Ok(ControlMessage::State { state, reason }) => {
                                    wake_ack_deadline = None;
                                    update_session_state(
                                        &mut session_state,
                                        state,
                                        reason.as_deref(),
                                        &mut local_trigger_armed_until,
                                        &mut local_call_started_at,
                                        is_muted,
                                        is_call_active,
                                        ring,
                                        playback_tx,
                                        &mut uplink_task,
                                        &call_sock_path,
                                        frame_bytes,
                                        &uplink_tx,
                                    );
                                    codec_hold.set_active(local_call_started_at.is_some());
                                }
                                Ok(ControlMessage::Earcon { name }) => {
                                    earcon.play(&name);
                                }
                                Ok(ControlMessage::Ping { ts }) => {
                                    let pong = ControlMessage::Pong { ts };
                                    if let Err(err) = ws_sink.send(Message::Text(pong.to_json()?.into())).await {
                                        break Err(err.into());
                                    }
                                }
                                Ok(ControlMessage::Pong { .. }) => {}
                                Ok(ControlMessage::Error { code, message }) => {
                                    warn!(%code, %message, "Bridge reported error");
                                    if !is_muted.load(Ordering::Acquire) {
                                        let _ = ring.set_state(SessionState::Error);
                                    }
                                }
                                Ok(_) => {}
                                Err(err) => {
                                    warn!(%err, "Malformed JSON control message from bridge");
                                }
                            }
                        }
                        Message::Binary(bytes) => {
                            if !session_state.is_active() {
                                continue;
                            }
                            match AudioFrame::decode(&bytes) {
                                Ok(frame) => {
                                    let rate = match frame.kind {
                                        AudioFrameKind::Downlink => self.config.pipewire.sample_rate,
                                        AudioFrameKind::Downlink24k => NATIVE_MUSE_SAMPLE_RATE,
                                        AudioFrameKind::Uplink => continue,
                                    };
                                    let _ = playback_tx.try_send(PlaybackCommand::Pcm(frame.pcm, rate));
                                }
                                Err(err) => {
                                    debug!(%err, "Ignoring invalid binary frame");
                                }
                            }
                        }
                        Message::Close(_) => break Ok(()),
                        _ => {}
                    }
                }
            }
        };

        stop_uplink_capture(&mut uplink_task);
        let _ = playback_tx.try_send(PlaybackCommand::Stop);
        result
    }
}

#[allow(clippy::too_many_arguments)]
fn update_session_state(
    current: &mut SessionState,
    next: SessionState,
    reason: Option<&str>,
    local_trigger_armed_until: &mut Option<Instant>,
    local_call_started_at: &mut Option<Instant>,
    is_muted: &Arc<AtomicBool>,
    is_call_active: &Arc<AtomicBool>,
    ring: &RingController,
    playback_tx: &mpsc::Sender<PlaybackCommand>,
    uplink_task: &mut Option<JoinHandle<()>>,
    call_sock_path: &str,
    frame_bytes: usize,
    uplink_tx: &mpsc::Sender<Vec<u8>>,
) {
    if *current != next {
        info!(
            from = current.as_str(),
            to = next.as_str(),
            reason = reason.unwrap_or(""),
            "Session state transition"
        );
    }
    *current = next;
    let active = next.is_active();
    is_call_active.store(active, Ordering::Release);

    // Do not overwrite Nura's hardware red mute LED while muted.
    if !is_muted.load(Ordering::Acquire) {
        let _ = ring.set_state(next);
    }

    if active {
        // Privacy invariant: only permit opening `call.sock` if a local Action button or
        // on-device wake word armed this call (or the call is already locally authorized).
        let locally_authorized = local_call_started_at.is_some()
            || local_trigger_armed_until.is_some_and(|until| Instant::now() <= until);
        if locally_authorized {
            if local_call_started_at.is_none() {
                *local_call_started_at = Some(Instant::now());
            }
            if !is_muted.load(Ordering::Acquire) && uplink_task.is_none() {
                *uplink_task = Some(spawn_uplink_capture(
                    call_sock_path.to_string(),
                    frame_bytes,
                    is_muted.clone(),
                    uplink_tx.clone(),
                ));
            }
        } else {
            warn!(
                state = next.as_str(),
                "Ignoring unsolicited active bridge state without local trigger; keeping mic closed"
            );
        }
    } else {
        *local_call_started_at = None;
        *local_trigger_armed_until = None;
        stop_uplink_capture(uplink_task);
        let _ = playback_tx.try_send(PlaybackCommand::Stop);
    }
}

fn spawn_playback_task(
    pipewire_runtime_dir: String,
    sample_rate: u32,
    channels: u16,
    mut rx: mpsc::Receiver<PlaybackCommand>,
    mut shutdown: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut current_rate = sample_rate;
        let mut speaker = SpeakerPlayback::new(&pipewire_runtime_dir, sample_rate, channels);
        let mut jitter = AudioJitterBuffer::new(DEFAULT_PREFILL_FRAMES, DEFAULT_MAX_FRAMES);
        // After prefilling on stream start (or after an idle gap > 250ms), drain
        // frames directly into pw-cat so PipeWire's own hardware clock paces
        // playback smoothly without fighting a second 20ms software timer.
        const PREFILL_TIMEOUT: Duration = Duration::from_millis(80);
        const IDLE_REARM_GAP: Duration = Duration::from_millis(250);
        let mut streaming = false;
        let mut last_write = Instant::now();

        loop {
            let cmd = if !streaming && !jitter.is_empty() {
                tokio::select! {
                    _ = shutdown.changed() => {
                        if *shutdown.borrow() {
                            break;
                        }
                        continue;
                    }
                    maybe_cmd = rx.recv() => {
                        match maybe_cmd {
                            Some(c) => Some(c),
                            None => break,
                        }
                    }
                    _ = tokio::time::sleep(PREFILL_TIMEOUT) => {
                        // Release short bursts (e.g. tail of an utterance) without stalling.
                        streaming = true;
                        None
                    }
                }
            } else {
                tokio::select! {
                    _ = shutdown.changed() => {
                        if *shutdown.borrow() {
                            break;
                        }
                        continue;
                    }
                    maybe_cmd = rx.recv() => {
                        match maybe_cmd {
                            Some(c) => Some(c),
                            None => break,
                        }
                    }
                }
            };

            if let Some(cmd) = cmd {
                match cmd {
                    PlaybackCommand::Pcm(pcm, rate) => {
                        if current_rate != rate {
                            speaker.stop().await;
                            speaker = SpeakerPlayback::new(&pipewire_runtime_dir, rate, channels);
                            current_rate = rate;
                            streaming = false;
                            jitter.clear();
                        }
                        if streaming && last_write.elapsed() >= IDLE_REARM_GAP {
                            streaming = false;
                            jitter.clear();
                        }
                        jitter.push(pcm);
                        if jitter.is_primed() {
                            streaming = true;
                        }
                    }
                    PlaybackCommand::Stop => {
                        streaming = false;
                        jitter.clear();
                        speaker.stop().await;
                        continue;
                    }
                }
            }

            if streaming {
                while let Some(pcm) = jitter.pop_immediate() {
                    if !speaker.is_running()
                        && let Err(err) = speaker.start().await
                    {
                        warn!(%err, "Failed to start speaker playback");
                        streaming = false;
                        jitter.clear();
                        break;
                    }
                    if let Err(err) = speaker.write_pcm(&pcm).await {
                        warn!(%err, "Speaker write failed; restarting playback");
                        speaker.stop().await;
                        streaming = false;
                        jitter.clear();
                        break;
                    }
                    last_write = Instant::now();
                }
            }
        }
        speaker.stop().await;
    })
}

fn stop_uplink_capture(task: &mut Option<JoinHandle<()>>) {
    if let Some(handle) = task.take() {
        handle.abort();
    }
}

fn spawn_uplink_capture(
    sock_path: String,
    frame_bytes: usize,
    is_muted: Arc<AtomicBool>,
    tx: mpsc::Sender<Vec<u8>>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            if is_muted.load(Ordering::Acquire) {
                break;
            }
            match UnixStream::connect(&sock_path).await {
                Ok(mut stream) => {
                    debug!(path = %sock_path, "Opened call.sock uplink capture");
                    let mut buf = vec![0u8; frame_bytes];
                    loop {
                        if is_muted.load(Ordering::Acquire) {
                            return;
                        }
                        match stream.read_exact(&mut buf).await {
                            Ok(_) => {
                                if is_muted.load(Ordering::Acquire) {
                                    return;
                                }
                                if tx.send(buf.clone()).await.is_err() {
                                    return;
                                }
                            }
                            Err(err) => {
                                warn!(%err, path = %sock_path, "call.sock read ended");
                                break;
                            }
                        }
                    }
                }
                Err(err) => {
                    warn!(%err, path = %sock_path, "Failed to connect to call.sock; retrying");
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use std::future::Future;

    use tokio::io::AsyncWriteExt;
    use tokio::net::{TcpListener, TcpStream, UnixListener};
    use tokio_tungstenite::{WebSocketStream, accept_async};

    use super::*;

    const DEADLINE: Duration = Duration::from_secs(5);
    const MIC_BYTE: u8 = 0x11;

    /// Fake Nura `call.sock`: streams one frame every 5 ms to each client and
    /// reports when a client connects and when it goes away.
    struct Mic {
        opened: mpsc::UnboundedReceiver<()>,
        closed: mpsc::UnboundedReceiver<()>,
    }

    fn fake_call_sock(path: &std::path::Path, frame_bytes: usize) -> Mic {
        let listener = UnixListener::bind(path).unwrap();
        let (opened_tx, opened) = mpsc::unbounded_channel();
        let (closed_tx, closed) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let _ = opened_tx.send(());
                let closed_tx = closed_tx.clone();
                tokio::spawn(async move {
                    let frame = vec![MIC_BYTE; frame_bytes];
                    while stream.write_all(&frame).await.is_ok() {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    let _ = closed_tx.send(());
                });
            }
        });
        Mic { opened, closed }
    }

    struct Bridge(WebSocketStream<TcpStream>);

    impl Bridge {
        async fn recv(&mut self) -> Message {
            tokio::time::timeout(DEADLINE, self.0.next())
                .await
                .expect("satellite sent nothing before the deadline")
                .expect("satellite closed the socket")
                .unwrap()
        }

        async fn recv_control(&mut self) -> ControlMessage {
            loop {
                if let Message::Text(text) = self.recv().await {
                    return ControlMessage::from_json(&text).unwrap();
                }
            }
        }

        async fn send(&mut self, msg: ControlMessage) {
            self.0
                .send(Message::Text(msg.to_json().unwrap().into()))
                .await
                .unwrap();
        }

        async fn welcome(&mut self) {
            self.send(ControlMessage::Welcome {
                protocol_version: PROTOCOL_VERSION,
                backend: "test".into(),
                session_state: SessionState::Idle,
                audio_format: AudioFormat::default(),
            })
            .await;
        }

        async fn state(&mut self, state: SessionState, reason: Option<&str>) {
            self.send(ControlMessage::State {
                state,
                reason: reason.map(str::to_owned),
            })
            .await;
        }

        /// Pings and returns every uplink frame the satellite sent before its pong.
        async fn uplink_until_pong(&mut self) -> Vec<AudioFrame> {
            self.send(ControlMessage::Ping { ts: 7.0 }).await;
            let mut frames = Vec::new();
            loop {
                match self.recv().await {
                    Message::Binary(bytes) => frames.push(AudioFrame::decode(&bytes).unwrap()),
                    Message::Text(text) => match ControlMessage::from_json(&text).unwrap() {
                        ControlMessage::Pong { .. } => return frames,
                        other => panic!("unexpected control message {other:?}"),
                    },
                    _ => {}
                }
            }
        }

        async fn uplink_frame(&mut self) -> AudioFrame {
            loop {
                if let Message::Binary(bytes) = self.recv().await {
                    return AudioFrame::decode(&bytes).unwrap();
                }
            }
        }

        async fn expect_wake_trigger(&mut self) {
            assert_eq!(
                self.recv_control().await,
                ControlMessage::Trigger {
                    action: TriggerAction::Start,
                    source: TriggerSource::WakeWord,
                    keyword: Some("alexa".into()),
                }
            );
        }
    }

    /// Runs the real satellite connection loop against a scripted bridge and a
    /// fake call microphone, then shuts it down.
    async fn with_satellite<F, Fut>(muted: bool, script: F)
    where
        F: FnOnce(Bridge, Mic, mpsc::Sender<String>) -> Fut,
        Fut: Future<Output = Bridge>,
    {
        run_satellite(muted, true, script).await;
    }

    async fn run_satellite<F, Fut>(muted: bool, welcome: bool, script: F)
    where
        F: FnOnce(Bridge, Mic, mpsc::Sender<String>) -> Fut,
        Fut: Future<Output = Bridge>,
    {
        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = AppConfig::default();
        config.satellite.bridge_url = format!("ws://{}", listener.local_addr().unwrap());
        config.satellite.call_mic_sock = dir.path().join("call.sock").display().to_string();
        let mic = fake_call_sock(
            std::path::Path::new(&config.satellite.call_mic_sock),
            config.pipewire.frame_bytes().max(DEFAULT_FRAME_BYTES),
        );
        let daemon = SatelliteDaemon::new(config, "token".into());

        let ring = RingController::new(dir.path().join("ring"));
        let earcon = EarconPlayer::new(dir.path().display().to_string(), false);
        let (playback_tx, _playback_rx) = mpsc::channel(32);
        let is_muted = Arc::new(AtomicBool::new(muted));
        let is_call_active = Arc::new(AtomicBool::new(false));
        let (_mute_tx, mut mute_rx) = watch::channel(muted);
        let (_button_tx, mut button_rx) = mpsc::channel(4);
        let (wake_tx, mut wake_rx) = mpsc::channel(4);
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let satellite = daemon.run_connection(
            &ring,
            &earcon,
            &playback_tx,
            &is_muted,
            &is_call_active,
            &mut mute_rx,
            &mut button_rx,
            &mut wake_rx,
            &mut shutdown_rx,
        );
        let bridge = async {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut bridge = Bridge(accept_async(tcp).await.unwrap());
            assert!(matches!(
                bridge.recv_control().await,
                ControlMessage::Hello { .. }
            ));
            if welcome {
                bridge.welcome().await;
                // Wake only once the satellite has taken in the Welcome.
                bridge.uplink_until_pong().await;
            }
            // Keep the bridge socket open until the satellite has seen shutdown.
            let bridge = script(bridge, mic, wake_tx).await;
            shutdown_tx.send(true).unwrap();
            bridge
        };
        let (result, _bridge) = tokio::time::timeout(Duration::from_secs(30), async {
            tokio::join!(satellite, bridge)
        })
        .await
        .expect("satellite test hung");
        result.unwrap();
    }

    /// failure-seen: the Dot held its call mic shut until the bridge's first
    /// state, so speech right after the wake word never reached the bridge.
    #[tokio::test]
    async fn wake_word_streams_uplink_before_the_first_bridge_state() {
        with_satellite(false, |mut bridge, mut mic, wake| async move {
            wake.send("alexa".into()).await.unwrap();
            bridge.expect_wake_trigger().await;

            let frame = bridge.uplink_frame().await;
            assert_eq!(frame.kind, AudioFrameKind::Uplink);
            assert!(frame.pcm.iter().all(|&b| b == MIC_BYTE));

            // The bridge's Listening confirms the call without reopening the mic.
            bridge.state(SessionState::Listening, None).await;
            bridge.uplink_until_pong().await;
            let frame = bridge.uplink_frame().await;
            assert!(frame.pcm.iter().all(|&b| b == MIC_BYTE));
            mic.opened.recv().await.unwrap();
            assert!(mic.opened.try_recv().is_err(), "call mic opened twice");
            bridge
        })
        .await;
    }

    /// stated-rule: a hardware-muted Dot never opens its call mic or triggers.
    #[tokio::test]
    async fn muted_wake_word_sends_nothing_and_keeps_the_mic_closed() {
        with_satellite(true, |mut bridge, mut mic, wake| async move {
            wake.send("alexa".into()).await.unwrap();
            assert!(bridge.uplink_until_pong().await.is_empty());
            assert!(bridge.uplink_until_pong().await.is_empty());
            assert!(
                mic.opened.try_recv().is_err(),
                "call mic opened while muted"
            );
            bridge
        })
        .await;
    }

    /// stated-rule: when the bridge refuses the call (`bridge_busy`), the Dot
    /// closes its mic, stops sending, and answers the next wake word.
    #[tokio::test]
    async fn bridge_busy_closes_the_mic_and_returns_to_idle() {
        with_satellite(false, |mut bridge, mut mic, wake| async move {
            wake.send("alexa".into()).await.unwrap();
            bridge.expect_wake_trigger().await;
            bridge.uplink_frame().await;

            bridge.state(SessionState::Idle, Some("bridge_busy")).await;
            tokio::time::timeout(DEADLINE, mic.closed.recv())
                .await
                .expect("call mic still open after bridge_busy")
                .unwrap();
            bridge.uplink_until_pong().await;
            assert!(bridge.uplink_until_pong().await.is_empty());

            wake.send("alexa".into()).await.unwrap();
            bridge.expect_wake_trigger().await;
            bridge
        })
        .await;
    }

    /// failure-seen (audit S3): a wake between Hello and Welcome sent a Start,
    /// then Welcome(Idle) closed the mic and the bridge's Listening was refused
    /// as unsolicited, so the Dot sat in a call it could not hear or end by voice.
    #[tokio::test]
    async fn wake_before_welcome_never_leaves_the_dot_deaf() {
        run_satellite(false, false, |mut bridge, _mic, wake| async move {
            wake.send("alexa".into()).await.unwrap();
            // The satellite has taken the wake before the Welcome is on the wire.
            while wake.capacity() < wake.max_capacity() {
                tokio::task::yield_now().await;
            }
            bridge.welcome().await;
            bridge.send(ControlMessage::Ping { ts: 1.0 }).await;
            let mut triggered = false;
            loop {
                if let Message::Text(text) = bridge.recv().await {
                    match ControlMessage::from_json(&text).unwrap() {
                        ControlMessage::Pong { .. } => break,
                        ControlMessage::Trigger {
                            action: TriggerAction::Start,
                            ..
                        } => triggered = true,
                        other => panic!("unexpected control message {other:?}"),
                    }
                }
            }
            // Like the real bridge, answer a Start read after Hello with
            // Listening; a wake the Dot ignored is simply said again.
            if !triggered {
                wake.send("alexa".into()).await.unwrap();
                bridge.expect_wake_trigger().await;
            }
            bridge.state(SessionState::Listening, None).await;
            bridge.uplink_until_pong().await;
            let frame = tokio::time::timeout(DEADLINE, bridge.uplink_frame())
                .await
                .expect("Dot in a call with its mic closed");
            assert!(frame.pcm.iter().all(|&b| b == MIC_BYTE));
            bridge
        })
        .await;
    }
}
