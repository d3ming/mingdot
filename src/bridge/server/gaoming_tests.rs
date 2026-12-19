use super::*;
use crate::bridge::gaoming::{AsrReply, BedroomReply, Execution, Intent, Job, Phrase};
use crate::config::GaomingConfig;
use crate::protocol::TriggerSource;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use tokio::sync::oneshot;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct MockServices {
    text: Option<&'static str>,
    applies: AtomicUsize,
    checks: AtomicUsize,
    runtime: Option<GaomingRuntime>,
}

impl MockServices {
    fn new(text: Option<&'static str>) -> Self {
        Self {
            text,
            applies: AtomicUsize::new(0),
            checks: AtomicUsize::new(0),
            runtime: None,
        }
    }
}

impl Services for MockServices {
    fn armed(&self) -> bool {
        self.checks.fetch_add(1, Ordering::Relaxed);
        true
    }
    fn asr_ready(&self) -> bool {
        true
    }
    fn decode(&self, pcm: Vec<u8>) -> Job<'_, Option<AsrReply>> {
        Box::pin(async move {
            if let Some(runtime) = &self.runtime {
                return runtime.decode(pcm).await;
            }
            self.text.map(|text| AsrReply {
                text: text.into(),
                logprob: Some(-0.1),
                no_speech: Some(0.01),
            })
        })
    }
    fn execute(&self, intent: Intent, turn: Arc<Turn>) -> Job<'_, Execution> {
        Box::pin(async move {
            assert!(turn.may_dispatch());
            self.applies.fetch_add(1, Ordering::Relaxed);
            if let Some(runtime) = &self.runtime {
                return runtime.execute(intent, turn).await;
            }
            let phrase = if intent.category() == "bedroom_announce" {
                Phrase::Silent
            } else if intent.category().starts_with("ha_") {
                use crate::bridge::gaoming::parse;
                let Some(Intent::Ha(target, ..)) = parse("turn off office light", None) else {
                    unreachable!()
                };
                Phrase::Ha(target, "off")
            } else {
                Phrase::Volume(20)
            };
            Execution {
                phrase,
                result: "mock_verified",
                reply: Duration::ZERO,
                verified: Duration::ZERO,
            }
        })
    }
    fn confirmation(&self, phrase: Phrase) -> Vec<u8> {
        if phrase == Phrase::Silent {
            return Vec::new();
        }
        self.runtime.as_ref().map_or_else(
            || vec![17; FRAME_BYTES * 8],
            |runtime| runtime.confirmation(phrase),
        )
    }
}

#[derive(Default)]
struct MockMuse {
    legacy_events: bool,
    events: Mutex<Option<mpsc::Sender<BackendEvent>>>,
    starts: AtomicUsize,
    stops: AtomicUsize,
    stop_gate: Mutex<Option<StopGate>>,
    start_gate: Mutex<Option<oneshot::Receiver<()>>>,
    muted: AtomicBool,
    heard_while_muted: AtomicUsize,
    replay: Mutex<Vec<Vec<u8>>>,
}

struct StopGate {
    entered: oneshot::Sender<()>,
    finish: oneshot::Receiver<()>,
}

impl VoiceBackend for MockMuse {
    fn name(&self) -> &'static str {
        "mock-muse"
    }
    fn start(
        &self,
        events: mpsc::Sender<BackendEvent>,
    ) -> crate::backends::BoxFuture<'_, Result<(), BackendError>> {
        Box::pin(async move {
            *self.events.lock().await = Some(events);
            Ok(())
        })
    }
    fn start_call(&self) -> crate::backends::BoxFuture<'_, Result<(), BackendError>> {
        Box::pin(async move {
            self.starts.fetch_add(1, Ordering::Relaxed);
            let gate = self.start_gate.lock().await.take();
            if let Some(gate) = gate {
                let _ = gate.await;
            }
            if self.legacy_events
                && let Some(tx) = self.events.lock().await.as_ref()
            {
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
    fn start_scoped_call(
        &self,
        _: bool,
    ) -> crate::backends::BoxFuture<'_, Result<Option<String>, BackendError>> {
        Box::pin(async move {
            self.start_call().await?;
            Ok(Some(format!(
                "fixture-call-{}",
                self.starts.load(Ordering::Relaxed)
            )))
        })
    }
    fn stop_call(
        &self,
        reason: String,
    ) -> crate::backends::BoxFuture<'_, Result<(), BackendError>> {
        Box::pin(async move {
            self.stops.fetch_add(1, Ordering::Relaxed);
            if let Some(tx) = self.events.lock().await.as_ref() {
                let _ = tx
                    .send(BackendEvent::State {
                        state: SessionState::Idle,
                        reason: Some(reason),
                    })
                    .await;
            }
            if let Some(gate) = self.stop_gate.lock().await.take() {
                let _ = gate.entered.send(());
                let _ = gate.finish.await;
            }
            Ok(())
        })
    }
    fn send_uplink_pcm(
        &self,
        pcm: Vec<u8>,
    ) -> crate::backends::BoxFuture<'_, Result<(), BackendError>> {
        Box::pin(async move {
            if self.muted.load(Ordering::Relaxed) {
                // Muse and the browser backends drop these.
                self.heard_while_muted.fetch_add(1, Ordering::Relaxed);
            }
            if self.legacy_events
                && !self.muted.load(Ordering::Relaxed)
                && let Some(tx) = self.events.lock().await.as_ref()
            {
                let _ = tx.send(BackendEvent::DownlinkPcm(pcm.clone())).await;
            }
            self.replay.lock().await.push(pcm);
            Ok(())
        })
    }
    fn set_muted(&self, muted: bool) -> crate::backends::BoxFuture<'_, Result<(), BackendError>> {
        Box::pin(async move {
            self.muted.store(muted, Ordering::Relaxed);
            Ok(())
        })
    }
    fn shutdown(&self) -> crate::backends::BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

async fn launch(services: Arc<MockServices>) -> (Arc<MockMuse>, SocketAddr, oneshot::Sender<()>) {
    let mut config = AppConfig::default();
    config.gaoming.enabled = true;
    launch_config(config, services, false).await
}
async fn launch_config(
    config: AppConfig,
    services: Arc<MockServices>,
    legacy_events: bool,
) -> (Arc<MockMuse>, SocketAddr, oneshot::Sender<()>) {
    launch_with_deadline(config, services, legacy_events, CLIENT_READ_DEADLINE).await
}
async fn launch_with_deadline(
    config: AppConfig,
    services: Arc<MockServices>,
    legacy_events: bool,
    read_deadline: Duration,
) -> (Arc<MockMuse>, SocketAddr, oneshot::Sender<()>) {
    launch_with_feed(config, services, legacy_events, read_deadline, None).await
}

async fn launch_with_feed(
    config: AppConfig,
    services: Arc<MockServices>,
    legacy_events: bool,
    read_deadline: Duration,
    feed: Option<markets::Feed>,
) -> (Arc<MockMuse>, SocketAddr, oneshot::Sender<()>) {
    let (mut bridge, muse) = mock_bridge(config, services, legacy_events);
    bridge.markets = feed;
    bridge.read_deadline = read_deadline;
    let (address, stop) = serve(bridge).await;
    (muse, address, stop)
}

fn mock_bridge(
    mut config: AppConfig,
    services: Arc<MockServices>,
    legacy_events: bool,
) -> (BridgeServer, Arc<MockMuse>) {
    config.bridge.backend = BackendKind::MuseGadgetCall;
    config.backends.muse_gadget_call.thread_id = "mock-side-thread".into();
    let muse = Arc::new(MockMuse {
        legacy_events,
        ..Default::default()
    });
    let mut bridge = BridgeServer::new(config, "local-test".into(), muse.clone());
    bridge.gaoming_override = Some(services);
    (bridge, muse)
}

async fn serve(bridge: BridgeServer) -> (SocketAddr, oneshot::Sender<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel();
    tokio::spawn(async move {
        bridge
            .run_with_listener(listener, async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
    });
    (address, stop)
}

async fn client(address: SocketAddr) -> Socket {
    connect_satellite(address, "mock-dot", false, true).await
}

async fn connect_satellite(address: SocketAddr, name: &str, muted: bool, native: bool) -> Socket {
    connect_with_features(address, name, muted, native, "local-test", &[]).await
}

async fn connect_with_features(
    address: SocketAddr,
    name: &str,
    muted: bool,
    native: bool,
    bearer: &str,
    features: &[&str],
) -> Socket {
    let mut req = format!("ws://{address}/ws").into_client_request().unwrap();
    req.headers_mut()
        .insert("Authorization", format!("Bearer {bearer}").parse().unwrap());
    let (mut client, _) = connect_async(req).await.unwrap();
    send(
        &mut client,
        ControlMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            device_id: name.into(),
            muted,
            accepts_downlink_24k: native,
            features: features.iter().map(|feature| (*feature).into()).collect(),
            audio_format: AudioFormat::default(),
        },
    )
    .await;
    assert!(
        matches!(receive(&mut client).await, Message::Text(msg) if matches!(
        ControlMessage::from_json(&msg).unwrap(), ControlMessage::Welcome {session_state:SessionState::Idle,..}))
    );
    client
}

async fn send(client: &mut Socket, msg: ControlMessage) {
    client
        .send(Message::Text(msg.to_json().unwrap().into()))
        .await
        .unwrap();
}

async fn receive(client: &mut Socket) -> Message {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match client.next().await.unwrap().unwrap() {
                // Bridge keepalive; the client library answers it.
                Message::Ping(_) => continue,
                other => break other,
            }
        }
    })
    .await
    .unwrap()
}

async fn state(client: &mut Socket, wanted: SessionState) {
    let Message::Text(msg) = receive(client).await else {
        panic!("state must precede binary audio")
    };
    assert!(
        matches!(ControlMessage::from_json(&msg).unwrap(), ControlMessage::State {state,..} if state==wanted),
        "expected {wanted:?}, got {msg}"
    );
}

async fn trigger(client: &mut Socket, action: TriggerAction) {
    send(
        client,
        ControlMessage::Trigger {
            action,
            source: TriggerSource::WakeWord,
            keyword: Some("hello_meta".into()),
        },
    )
    .await;
}

async fn frame(client: &mut Socket, chunk: &[u8]) {
    client
        .send(Message::Binary(
            AudioFrame {
                kind: AudioFrameKind::Uplink,
                seq: 0,
                pcm: chunk.to_vec(),
            }
            .encode()
            .into(),
        ))
        .await
        .unwrap();
}

async fn ping(satellite: &mut Socket, ts: f64) {
    send(satellite, ControlMessage::Ping { ts }).await;
    let Message::Text(msg) = receive(satellite).await else {
        panic!("idle satellite received someone else's audio instead of Pong");
    };
    assert_eq!(
        ControlMessage::from_json(&msg).unwrap(),
        ControlMessage::Pong { ts }
    );
}

async fn busy(satellite: &mut Socket, action: TriggerAction) {
    trigger(satellite, action).await;
    let Message::Text(msg) = receive(satellite).await else {
        panic!("busy satellite received another turn's audio");
    };
    assert_eq!(
        ControlMessage::from_json(&msg).unwrap(),
        ControlMessage::State {
            state: SessionState::Idle,
            reason: Some("bridge_busy".into()),
        }
    );
}

async fn expect_audio(satellite: &mut Socket, kind: AudioFrameKind, pcm: &[u8]) {
    let Message::Binary(packet) = receive(satellite).await else {
        panic!("turn owner did not receive audio");
    };
    let frame = AudioFrame::decode(&packet).unwrap();
    assert_eq!(frame.kind, kind);
    assert_eq!(frame.pcm, pcm);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_satellites_share_muse_without_sharing_audio_or_controls() {
    let services = Arc::new(MockServices::new(None));
    let (muse, address, stop) = launch_config(AppConfig::default(), services, true).await;
    let mut dot = connect_satellite(address, "echo-dot", false, false).await;
    let mut show = connect_satellite(address, "echo-show", true, true).await;
    ping(&mut dot, 1.0).await;
    ping(&mut show, 2.0).await;
    trigger(&mut dot, TriggerAction::Start).await;
    state(&mut dot, SessionState::Listening).await;

    send(&mut show, ControlMessage::Mute { muted: true }).await;
    trigger(&mut show, TriggerAction::Stop).await;
    ping(&mut show, 2.5).await;
    assert!(!muse.muted.load(Ordering::Relaxed));
    // An unmuted second satellite still cannot send microphone audio into
    // the first satellite's turn.
    send(&mut show, ControlMessage::Mute { muted: false }).await;
    frame(&mut show, &[52; FRAME_BYTES]).await;
    busy(&mut show, TriggerAction::Toggle).await;
    ping(&mut show, 3.0).await;
    frame(&mut dot, &[41; FRAME_BYTES]).await;
    expect_audio(&mut dot, AudioFrameKind::Downlink, &[41; FRAME_BYTES]).await;
    ping(&mut show, 4.0).await;
    assert_eq!(*muse.replay.lock().await, vec![vec![41; FRAME_BYTES]]);
    assert_eq!(muse.starts.load(Ordering::Relaxed), 1);
    assert_eq!(muse.stops.load(Ordering::Relaxed), 0);

    let (entered, in_stop) = oneshot::channel();
    let (finish, teardown) = oneshot::channel();
    *muse.stop_gate.lock().await = Some(StopGate {
        entered,
        finish: teardown,
    });
    trigger(&mut dot, TriggerAction::Stop).await;
    tokio::time::timeout(Duration::from_secs(2), in_stop)
        .await
        .unwrap()
        .unwrap();
    // The backend already emitted Idle but still owns the pairing until it
    // finishes. Even a late frame from that call cannot go to the next owner.
    busy(&mut show, TriggerAction::Start).await;
    muse.events
        .lock()
        .await
        .as_ref()
        .unwrap()
        .send(BackendEvent::DownlinkPcm24k(vec![99; 960]))
        .await
        .unwrap();
    finish.send(()).unwrap();
    state(&mut dot, SessionState::Idle).await;
    trigger(&mut show, TriggerAction::Start).await;
    state(&mut show, SessionState::Listening).await;
    muse.events
        .lock()
        .await
        .as_ref()
        .unwrap()
        .send(BackendEvent::DownlinkPcm24k(vec![63; 960]))
        .await
        .unwrap();
    expect_audio(&mut show, AudioFrameKind::Downlink24k, &[63; 960]).await;
    ping(&mut dot, 5.0).await;
    assert_eq!(muse.starts.load(Ordering::Relaxed), 2);
    assert_eq!(muse.stops.load(Ordering::Relaxed), 1);
    stop.send(()).unwrap();
}

#[tokio::test]
async fn gaoming_capture_survives_another_satellite_joining_and_mutes_locally() {
    let services = Arc::new(MockServices::new(Some("volume up")));
    let (muse, address, stop) = launch(services.clone()).await;
    let mut dot = client(address).await;
    trigger(&mut dot, TriggerAction::Start).await;
    state(&mut dot, SessionState::Connecting).await;
    let mut show = connect_satellite(address, "echo-show", true, true).await;
    busy(&mut show, TriggerAction::Start).await;
    send(&mut show, ControlMessage::Mute { muted: true }).await;
    trigger(&mut show, TriggerAction::Stop).await;
    frame(&mut show, &[52; FRAME_BYTES]).await;
    ping(&mut show, 1.0).await;
    paced_pcm(&mut dot, &2000i16.to_le_bytes().repeat(320)).await;
    verify_confirmation(&mut dot, &vec![17; FRAME_BYTES * 8]).await;
    ping(&mut show, 2.0).await;
    assert_eq!(services.applies.load(Ordering::Relaxed), 1);
    assert_eq!(muse.starts.load(Ordering::Relaxed), 0);
    stop.send(()).unwrap();
}

#[tokio::test]
async fn immediate_stop_mute_and_disconnect_invalidate_only_the_owners_capture() {
    let services = Arc::new(MockServices::new(Some("volume up")));
    let (muse, address, stop) = launch(services.clone()).await;
    let mut dot = client(address).await;
    trigger(&mut dot, TriggerAction::Start).await;
    trigger(&mut dot, TriggerAction::Stop).await;
    state(&mut dot, SessionState::Connecting).await;
    state(&mut dot, SessionState::Idle).await;
    trigger(&mut dot, TriggerAction::Start).await;
    state(&mut dot, SessionState::Connecting).await;
    send(&mut dot, ControlMessage::Mute { muted: true }).await;
    state(&mut dot, SessionState::Idle).await;
    send(&mut dot, ControlMessage::Mute { muted: false }).await;
    trigger(&mut dot, TriggerAction::Start).await;
    state(&mut dot, SessionState::Connecting).await;
    let mut show = connect_satellite(address, "echo-show", false, true).await;
    drop(dot);
    // Wait for the close on the other socket, then acquire without reconnecting.
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            trigger(&mut show, TriggerAction::Start).await;
            let Message::Text(msg) = receive(&mut show).await else {
                panic!("expected State")
            };
            match ControlMessage::from_json(&msg).unwrap() {
                ControlMessage::State {
                    state: SessionState::Connecting,
                    ..
                } => break,
                ControlMessage::State {
                    state: SessionState::Idle,
                    reason: Some(reason),
                } if reason == "bridge_busy" => tokio::task::yield_now().await,
                other => panic!("unexpected state: {other:?}"),
            }
        }
    })
    .await
    .unwrap();
    ping(&mut show, 1.0).await;
    assert_eq!(services.applies.load(Ordering::Relaxed), 0);
    assert_eq!(muse.starts.load(Ordering::Relaxed), 0);
    stop.send(()).unwrap();
}

#[test]
fn queued_second_clause_and_ingress_full_block_dispatch_but_keep_replay() {
    let make = |buffer| {
        let (tx, rx) = mpsc::channel(buffer);
        let turn = Arc::new(Turn::default());
        (
            Preflight {
                client_id: 1,
                turn,
                audio: Some(tx),
                replay: Vec::new(),
                keep_replay: true,
            },
            rx,
        )
    };
    let (mut pending, mut rx) = make(2);
    pending.accept(vec![0; FRAME_BYTES]); // already queued trailing silence
    pending.accept(2000i16.to_le_bytes().repeat(FRAME_BYTES / 2)); // already queued next clause
    pending.turn.mark_endpoint(&mut rx);
    assert!(pending.turn.speech_resumed.load(Ordering::Acquire));
    assert!(!pending.turn.may_dispatch());
    assert_eq!(pending.replay.len(), 2 * FRAME_BYTES);
    let (mut pending, _rx) = make(1);
    pending.accept(vec![0; FRAME_BYTES]);
    pending.accept(vec![1; FRAME_BYTES]);
    assert!(!pending.turn.may_dispatch());
    assert!(!pending.turn.incomplete.load(Ordering::Acquire));
    assert_eq!(pending.replay.len(), 2 * FRAME_BYTES);
    for _ in 0..=(REPLAY_MAX_BYTES / FRAME_BYTES) {
        pending.accept(vec![1; FRAME_BYTES]);
    }
    assert!(pending.turn.incomplete.load(Ordering::Acquire));
    assert!(pending.replay.len() <= REPLAY_MAX_BYTES);
}

async fn paced_pcm(dot: &mut Socket, input: &[u8]) -> Vec<u8> {
    let mut all = input.to_vec();
    all.resize(
        input.len().next_multiple_of(FRAME_BYTES) + 24 * FRAME_BYTES,
        0,
    );
    let mut period = tokio::time::interval(Duration::from_millis(20));
    period.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    for chunk in all.chunks(FRAME_BYTES) {
        period.tick().await;
        frame(dot, chunk).await;
    }
    all
}

async fn verify_confirmation(dot: &mut Socket, expected: &[u8]) {
    state(dot, SessionState::Speaking).await;
    let mut actual = Vec::new();
    loop {
        match receive(dot).await {
            Message::Binary(packet) => {
                let frame = AudioFrame::decode(&packet).unwrap();
                assert_eq!(frame.kind, AudioFrameKind::Downlink);
                actual.extend(frame.pcm);
            }
            Message::Text(msg) => {
                assert!(matches!(
                    ControlMessage::from_json(&msg).unwrap(),
                    ControlMessage::State {
                        state: SessionState::Idle,
                        ..
                    }
                ));
                break;
            }
            other => panic!("unexpected Gaoming API output {other:?}"),
        }
    }
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn matched_path_plays_full_confirmation_without_muse() {
    let services = Arc::new(MockServices::new(Some("what is the volume")));
    let (muse, address, stop) = launch(services.clone()).await;
    let mut dot = client(address).await;
    trigger(&mut dot, TriggerAction::Start).await;
    state(&mut dot, SessionState::Connecting).await;
    paced_pcm(&mut dot, &2000i16.to_le_bytes().repeat(320)).await;
    verify_confirmation(&mut dot, &vec![17; FRAME_BYTES * 8]).await;
    assert_eq!(services.applies.load(Ordering::Relaxed), 1);
    assert_eq!(muse.starts.load(Ordering::Relaxed), 0);
    stop.send(()).unwrap();
}

#[tokio::test]
async fn asr_worker_loss_replays_prefix_once_before_first_live_frame() {
    let services = Arc::new(MockServices::new(None));
    let (muse, address, stop) = launch(services.clone()).await;
    let mut dot = client(address).await;
    trigger(&mut dot, TriggerAction::Start).await;
    state(&mut dot, SessionState::Connecting).await;
    let sent = paced_pcm(&mut dot, &2000i16.to_le_bytes().repeat(320)).await;
    state(&mut dot, SessionState::Listening).await;
    frame(&mut dot, &[77; FRAME_BYTES]).await;
    send(&mut dot, ControlMessage::Ping { ts: 2.0 }).await;
    let _ = receive(&mut dot).await;
    let replay = muse.replay.lock().await;
    assert_eq!(replay.concat(), [sent, vec![77; FRAME_BYTES]].concat());
    assert_eq!(muse.starts.load(Ordering::Relaxed), 1);
    assert_eq!(services.applies.load(Ordering::Relaxed), 0);
    stop.send(()).unwrap();
}

#[tokio::test]
#[ignore = "requires private local MLX installation, generated PCM and confirmation cache"]
async fn synthetic_pcm_bridge_with_real_warm_asr() {
    tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .with_writer(std::io::stdout)
        .try_init()
        .ok();
    let runtime_dir = PathBuf::from(
        std::env::var_os("GAOMING_TEST_RUNTIME")
            .or_else(|| std::env::var_os("SELENE_API_TEST_RUNTIME"))
            .unwrap(),
    );
    let config = GaomingConfig {
        python: std::env::var_os("GAOMING_TEST_PYTHON")
            .or_else(|| std::env::var_os("SELENE_API_TEST_PYTHON"))
            .unwrap()
            .into(),
        model_dir: std::env::var_os("GAOMING_TEST_MODEL")
            .or_else(|| std::env::var_os("SELENE_API_TEST_MODEL"))
            .unwrap()
            .into(),
        runtime_dir: runtime_dir.clone(),
        ..Default::default()
    };
    let start = Instant::now();
    let (runtime, _arming_dir) = GaomingRuntime::test_asr_and_pcm(&config).await;
    println!("worker prewarm_ms={}", start.elapsed().as_millis());
    let mut services = MockServices::new(None);
    services.runtime = Some(runtime);
    let services = Arc::new(services);
    let (muse, address, stop) = launch(services.clone()).await;
    let mut dot = client(address).await;
    for i in 0..28 {
        let kind = i % 7;
        let input = std::fs::read(runtime_dir.join(format!("sample-{kind}.pcm"))).unwrap();
        trigger(&mut dot, TriggerAction::Start).await;
        state(&mut dot, SessionState::Connecting).await;
        let sent = paced_pcm(&mut dot, &input).await;
        if kind == 2 {
            state(&mut dot, SessionState::Listening).await;
            send(&mut dot, ControlMessage::Ping { ts: 3.0 }).await;
            let _ = receive(&mut dot).await;
            let expected_frames = muse.replay.lock().await.concat();
            assert!(expected_frames.ends_with(&sent));
            trigger(&mut dot, TriggerAction::Stop).await;
            state(&mut dot, SessionState::Idle).await;
        } else {
            let phrase = if kind == 5 {
                Phrase::Bedroom(BedroomReply::Volume(30))
            } else if kind == 6 {
                Phrase::Bedroom(BedroomReply::Clip("bedroom_paused"))
            } else if matches!(kind, 0 | 3) {
                let Some(Intent::Ha(target, ..)) =
                    crate::bridge::gaoming::parse("turn off office light", None)
                else {
                    unreachable!()
                };
                Phrase::Ha(target, "off")
            } else {
                Phrase::Volume(20)
            };
            verify_confirmation(&mut dot, &services.confirmation(phrase)).await;
        }
    }
    assert_eq!(muse.starts.load(Ordering::Relaxed), 4);
    assert_eq!(services.applies.load(Ordering::Relaxed), 24);
    stop.send(()).unwrap();
}

#[tokio::test]
async fn absent_and_disabled_gaoming_match_legacy_wire_bytes_without_asr() {
    async fn trace(config: AppConfig) -> Vec<Message> {
        let services = Arc::new(MockServices::new(Some("volume up")));
        let (muse, address, stop) = launch_config(config, services.clone(), true).await;
        let mut dot = client(address).await;
        trigger(&mut dot, TriggerAction::Start).await;
        let listening = receive(&mut dot).await;
        frame(&mut dot, &[41; FRAME_BYTES]).await;
        let pcm = receive(&mut dot).await;
        trigger(&mut dot, TriggerAction::Stop).await;
        let idle = receive(&mut dot).await;
        assert_eq!(muse.starts.load(Ordering::Relaxed), 1);
        assert_eq!(services.checks.load(Ordering::Relaxed), 0);
        assert_eq!(services.applies.load(Ordering::Relaxed), 0);
        stop.send(()).unwrap();
        vec![listening, pcm, idle]
    }
    let absent = trace(toml::from_str("").unwrap()).await;
    let disabled = trace(toml::from_str("[gaoming]\nenabled=false\n").unwrap()).await;
    let expected = vec![
        Message::Text(r#"{"type":"state","state":"listening"}"#.into()),
        Message::Binary(
            AudioFrame {
                kind: AudioFrameKind::Downlink,
                seq: 0,
                pcm: vec![41; FRAME_BYTES],
            }
            .encode()
            .into(),
        ),
        Message::Text(r#"{"type":"state","state":"idle","reason":"trigger_stop:wakeword"}"#.into()),
    ];
    assert_eq!(disabled, expected);
    assert_eq!(absent, expected);
}

#[tokio::test]
async fn accepted_bedroom_announcement_emits_idle_without_speaking_or_muse() {
    let services = Arc::new(MockServices::new(Some("announce upstairs Dinner is ready")));
    let (muse, address, stop) = launch(services.clone()).await;
    let mut dot = client(address).await;
    trigger(&mut dot, TriggerAction::Start).await;
    state(&mut dot, SessionState::Connecting).await;
    paced_pcm(&mut dot, &2000i16.to_le_bytes().repeat(320)).await;
    state(&mut dot, SessionState::Idle).await;
    assert_eq!(services.applies.load(Ordering::Relaxed), 1);
    assert_eq!(muse.starts.load(Ordering::Relaxed), 0);
    stop.send(()).unwrap();
}

async fn read_control(socket: &mut Socket) -> ControlMessage {
    let Message::Text(msg) = receive(socket).await else {
        panic!("expected control frame");
    };
    ControlMessage::from_json(&msg).unwrap()
}

#[tokio::test]
/// Audit P1-1: an interrupt used to fence the whole call and leave it deaf.
async fn reply_interrupt_closes_the_call_and_a_new_wake_starts_fresh() {
    let (muse, address, shutdown) = launch_config(
        AppConfig::default(),
        Arc::new(MockServices::new(None)),
        true,
    )
    .await;
    let mut show = connect_with_features(
        address,
        "mock-show",
        false,
        false,
        "local-test",
        &["reply_interrupt_v1"],
    )
    .await;
    let mut other = connect_with_features(
        address,
        "other",
        false,
        false,
        "local-test",
        &["reply_interrupt_v1"],
    )
    .await;
    trigger(&mut show, TriggerAction::Start).await;
    state(&mut show, SessionState::Listening).await;
    let context = read_control(&mut show).await;
    assert_eq!(
        context,
        ControlMessage::ReplyContext {
            call_id: 0,
            reply_epoch: 1
        }
    );
    let interrupt = ControlMessage::ReplyInterrupt {
        request_id: 7,
        call_id: 0,
        reply_epoch: 1,
    };
    send(&mut other, interrupt.clone()).await;
    let result = |status| ControlMessage::ReplyInterruptResult {
        request_id: 7,
        call_id: 0,
        reply_epoch: 1,
        status,
    };
    assert_eq!(
        read_control(&mut other).await,
        result(ReplyInterruptStatus::Superseded)
    );
    frame(&mut show, &[41; FRAME_BYTES]).await;
    expect_audio(&mut show, AudioFrameKind::Downlink, &[41; FRAME_BYTES]).await;
    // The owner's interrupt closes the call; uplink sent after it is dropped
    // and the call ends instead of staying open but deaf.
    send(&mut show, interrupt.clone()).await;
    frame(&mut show, &[63; FRAME_BYTES]).await;
    assert_eq!(
        read_control(&mut show).await,
        result(ReplyInterruptStatus::CallClosed)
    );
    assert_eq!(read_control(&mut show).await, interrupted_idle());
    assert_eq!(*muse.replay.lock().await, vec![vec![41; FRAME_BYTES]]);
    assert_eq!(muse.stops.load(Ordering::Relaxed), 1);
    send(&mut show, interrupt).await;
    assert_eq!(
        read_control(&mut show).await,
        result(ReplyInterruptStatus::Superseded)
    );
    // A second wake starts a fresh call whose uplink reaches the backend.
    trigger(&mut show, TriggerAction::Start).await;
    state(&mut show, SessionState::Listening).await;
    assert_eq!(
        read_control(&mut show).await,
        ControlMessage::ReplyContext {
            call_id: 1,
            reply_epoch: 1
        }
    );
    frame(&mut show, &[66; FRAME_BYTES]).await;
    expect_audio(&mut show, AudioFrameKind::Downlink, &[66; FRAME_BYTES]).await;
    assert_eq!(muse.starts.load(Ordering::Relaxed), 2);
    trigger(&mut show, TriggerAction::Stop).await;
    state(&mut show, SessionState::Idle).await;
    assert_eq!(muse.stops.load(Ordering::Relaxed), 2);
    shutdown.send(()).unwrap();
}

fn interrupted_idle() -> ControlMessage {
    ControlMessage::State {
        state: SessionState::Idle,
        reason: Some("reply_interrupted".into()),
    }
}

/// Audit S2: an interrupt while Muse is still connecting must not leave the
/// backend hearing a user whose satellite is already fenced.
#[tokio::test]
async fn reply_interrupt_while_connecting_closes_the_call_before_any_uplink() {
    let (muse, address, shutdown) = launch_config(
        AppConfig::default(),
        Arc::new(MockServices::new(None)),
        true,
    )
    .await;
    let (admit, admission) = oneshot::channel();
    *muse.start_gate.lock().await = Some(admission);
    let mut show = connect_with_features(
        address,
        "mock-show",
        false,
        false,
        "local-test",
        &["reply_interrupt_v1"],
    )
    .await;
    trigger(&mut show, TriggerAction::Start).await;
    state(&mut show, SessionState::Listening).await;
    assert!(matches!(
        read_control(&mut show).await,
        ControlMessage::ReplyContext { call_id: 0, .. }
    ));
    send(
        &mut show,
        ControlMessage::ReplyInterrupt {
            request_id: 3,
            call_id: 0,
            reply_epoch: 1,
        },
    )
    .await;
    assert_eq!(
        read_control(&mut show).await,
        ControlMessage::ReplyInterruptResult {
            request_id: 3,
            call_id: 0,
            reply_epoch: 1,
            status: ReplyInterruptStatus::CallClosed,
        }
    );
    frame(&mut show, &[52; FRAME_BYTES]).await;
    admit.send(()).unwrap();
    // No Listening from the admitted backend leaks between result and Idle.
    assert_eq!(read_control(&mut show).await, interrupted_idle());
    assert!(muse.replay.lock().await.is_empty());
    assert_eq!(muse.starts.load(Ordering::Relaxed), 1);
    assert_eq!(muse.stops.load(Ordering::Relaxed), 1);
    shutdown.send(()).unwrap();
}

/// Audit S1/S2 (failure-seen in the audit probe): a Stop while Muse was still
/// admitting waited out the whole connect, then flushed the pre-roll to Meta;
/// a retried Start in that window was dropped without any answer.
#[tokio::test]
async fn stop_while_connecting_idles_at_once_and_hangs_up_the_admitted_call() {
    let (muse, address, shutdown) = launch_config(
        AppConfig::default(),
        Arc::new(MockServices::new(None)),
        true,
    )
    .await;
    let (admit, admission) = oneshot::channel();
    *muse.start_gate.lock().await = Some(admission);
    let mut dot = client(address).await;
    trigger(&mut dot, TriggerAction::Start).await;
    state(&mut dot, SessionState::Listening).await;
    frame(&mut dot, &[41; FRAME_BYTES]).await;
    // The start gate stays shut: an Idle held behind the connect times out.
    trigger(&mut dot, TriggerAction::Stop).await;
    assert_eq!(
        read_control(&mut dot).await,
        ControlMessage::State {
            state: SessionState::Idle,
            reason: Some("trigger_stop:wakeword".into()),
        }
    );
    frame(&mut dot, &[42; FRAME_BYTES]).await;
    // The stopped call still holds the slot until Muse is hung up.
    busy(&mut dot, TriggerAction::Start).await;
    admit.send(()).unwrap();
    // No second Idle and no echoed pre-roll before the next call starts.
    start_when_free(&mut dot).await;
    assert!(muse.replay.lock().await.is_empty());
    assert_eq!(muse.starts.load(Ordering::Relaxed), 2);
    assert_eq!(muse.stops.load(Ordering::Relaxed), 1);
    shutdown.send(()).unwrap();
}

#[tokio::test]
async fn natural_idle_fences_old_events_before_a_second_owner_can_start() {
    let (muse, address, shutdown) = launch_config(
        AppConfig::default(),
        Arc::new(MockServices::new(None)),
        true,
    )
    .await;
    let mut first = client(address).await;
    let mut second = connect_satellite(address, "mock-dot-2", false, true).await;
    trigger(&mut first, TriggerAction::Start).await;
    state(&mut first, SessionState::Listening).await;
    let (entered, in_stop) = oneshot::channel();
    let (finish, teardown) = oneshot::channel();
    *muse.stop_gate.lock().await = Some(StopGate {
        entered,
        finish: teardown,
    });
    let events = muse.events.lock().await.as_ref().unwrap().clone();
    events
        .send(BackendEvent::State {
            state: SessionState::Idle,
            reason: Some("remote_stop".into()),
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), in_stop)
        .await
        .unwrap()
        .unwrap();
    busy(&mut second, TriggerAction::Start).await;
    events
        .send(BackendEvent::DownlinkPcm(vec![99; FRAME_BYTES]))
        .await
        .unwrap();
    events
        .send(BackendEvent::State {
            state: SessionState::Idle,
            reason: Some("late_old_idle".into()),
        })
        .await
        .unwrap();
    finish.send(()).unwrap();
    assert_eq!(
        read_control(&mut first).await,
        ControlMessage::State {
            state: SessionState::Idle,
            reason: Some("remote_stop".into())
        }
    );
    trigger(&mut second, TriggerAction::Start).await;
    state(&mut second, SessionState::Listening).await;
    frame(&mut second, &[66; FRAME_BYTES]).await;
    expect_audio(&mut second, AudioFrameKind::Downlink, &[66; FRAME_BYTES]).await;
    ping(&mut first, 1.0).await;
    shutdown.send(()).unwrap();
}

#[tokio::test]
async fn this_device_volume_uses_the_enrolled_show_and_correlates_native_reply() {
    use crate::config::{LocalDeviceConfig, LocalDeviceKind};
    use crate::protocol::{DeviceVolumeAction::*, DeviceVolumeStatus as Status, NativeVolume};

    let fixture = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(fixture.path(), "TEST_SHOW_BEARER=fixture-show-local\n").unwrap();
    let mut config = AppConfig::default();
    config.bridge.backend = BackendKind::MuseGadgetCall;
    config.bridge.local_devices.insert(
        "fixture-show".into(),
        LocalDeviceConfig {
            auth_token_env: "TEST_SHOW_BEARER".into(),
            label: "Fixture Show".into(),
            kind: LocalDeviceKind::EchoShow,
        },
    );
    let muse = Arc::new(MockMuse {
        legacy_events: true,
        ..Default::default()
    });
    let bridge = BridgeServer::new(config, "local-test".into(), muse)
        .enroll_local_devices(Some(fixture.path()))
        .unwrap();
    let controls = bridge.device_control();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel();
    tokio::spawn(bridge.run_with_listener(listener, async {
        let _ = stopped.await;
    }));
    let features = &["reply_interrupt_v1", "device_volume_v1"];
    let mut foreign = connect_with_features(
        address,
        "fixture-show",
        false,
        false,
        "local-test",
        features,
    )
    .await;
    trigger(&mut foreign, TriggerAction::Start).await;
    state(&mut foreign, SessionState::Listening).await;
    assert!(matches!(
        read_control(&mut foreign).await,
        ControlMessage::ReplyContext { call_id: 0, .. }
    ));
    assert!(controls.origin(0).await.is_none());
    assert!(
        controls
            .origin_for_muse_call("fixture-call-1")
            .await
            .is_none()
    );
    trigger(&mut foreign, TriggerAction::Stop).await;
    state(&mut foreign, SessionState::Idle).await;

    let mut show = connect_with_features(
        address,
        "fixture-show",
        false,
        false,
        "fixture-show-local",
        features,
    )
    .await;
    trigger(&mut show, TriggerAction::Start).await;
    state(&mut show, SessionState::Listening).await;
    assert_eq!(
        read_control(&mut show).await,
        ControlMessage::ReplyContext {
            call_id: 1,
            reply_epoch: 1
        }
    );
    let origin = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(origin) = controls.origin(1).await {
                break origin;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(controls.origin_for_muse_call("").await.is_none());
    assert!(
        controls
            .origin_for_muse_call("fixture-call-1")
            .await
            .is_none()
    );
    let correlated = controls
        .origin_for_muse_call("fixture-call-2")
        .await
        .unwrap();
    assert_eq!(
        origin.connection_generation(),
        correlated.connection_generation()
    );
    assert_eq!(origin.turn_id(), correlated.turn_id());
    assert_eq!(origin.label(), "Fixture Show");
    assert!(origin.terse_responses());
    assert!(origin.volume_supported());
    let at = |step| NativeVolume {
        step,
        steps: 30,
        output_muted: Some(true),
    };

    let control = controls.clone();
    let bound = correlated;
    let set = tokio::spawn(async move { control.volume(&bound, 41, Set, Some(50)).await });
    let ControlMessage::DeviceVolumeRequest {
        call_id,
        request_id,
        action: Set,
        value: Some(50),
    } = read_control(&mut show).await
    else {
        panic!("expected signed Show's volume request");
    };
    send(
        &mut foreign,
        ControlMessage::DeviceVolumeResult {
            call_id,
            request_id,
            status: Status::Done,
            before: Some(at(7)),
            after: Some(at(15)),
        },
    )
    .await;
    ping(&mut foreign, 2.0).await;
    assert!(
        !set.is_finished(),
        "another socket cannot attest this device's state"
    );
    send(
        &mut show,
        ControlMessage::DeviceVolumeResult {
            call_id,
            request_id,
            status: Status::Done,
            before: Some(at(7)),
            after: Some(at(15)),
        },
    )
    .await;
    assert_eq!(set.await.unwrap().after, Some(at(15)));
    assert_eq!(
        controls.volume(&origin, 41, Step, Some(1)).await.status,
        Status::Superseded
    );

    let control = controls.clone();
    let bound = origin.clone();
    let step = tokio::spawn(async move { control.volume(&bound, 42, Step, Some(1)).await });
    let ControlMessage::DeviceVolumeRequest {
        call_id,
        request_id,
        action: Step,
        value: Some(1),
    } = read_control(&mut show).await
    else {
        panic!("expected one step");
    };
    send(
        &mut show,
        ControlMessage::DeviceVolumeResult {
            call_id,
            request_id,
            status: Status::Done,
            before: Some(at(15)),
            after: Some(at(17)),
        },
    )
    .await;
    let ControlMessage::DeviceVolumeRequest {
        call_id,
        request_id,
        action: Read,
        value: None,
    } = read_control(&mut show).await
    else {
        panic!("invalid write readback warrants one read, no replay");
    };
    send(
        &mut show,
        ControlMessage::DeviceVolumeResult {
            call_id,
            request_id,
            status: Status::Done,
            before: None,
            after: Some(at(16)),
        },
    )
    .await;
    let receipt = step.await.unwrap();
    assert_eq!(receipt.status, Status::Uncertain);
    assert_eq!(receipt.after, Some(at(16)));

    let control = controls.clone();
    let bound = origin.clone();
    let timeout = tokio::spawn(async move { control.volume(&bound, 43, Set, Some(20)).await });
    let ControlMessage::DeviceVolumeRequest {
        action: Set,
        value: Some(20),
        ..
    } = read_control(&mut show).await
    else {
        panic!("expected absolute write");
    };
    let ControlMessage::DeviceVolumeRequest {
        call_id,
        request_id,
        action: Read,
        value: None,
    } = read_control(&mut show).await
    else {
        panic!("timeout warrants one read, no replay");
    };
    send(
        &mut show,
        ControlMessage::DeviceVolumeResult {
            call_id,
            request_id,
            status: Status::Done,
            before: None,
            after: Some(at(6)),
        },
    )
    .await;
    let receipt = timeout.await.unwrap();
    assert_eq!(receipt.status, Status::Uncertain);
    assert_eq!(receipt.after, Some(at(6)));

    trigger(&mut show, TriggerAction::Stop).await;
    state(&mut show, SessionState::Idle).await;
    assert!(
        controls
            .origin_for_muse_call("fixture-call-2")
            .await
            .is_none()
    );
    assert_eq!(
        controls.volume(&origin, 44, Read, None).await.status,
        Status::Superseded
    );
    stop.send(()).unwrap();
}

/// Audit P1-2 probe: with a 1500 ms connect, a Ping sent at 569 ms was
/// answered at 1505 ms and uplink reached Muse as one burst after admission.
#[tokio::test]
async fn ping_and_uplink_flow_while_the_backend_is_still_connecting() {
    use super::calls::PREROLL_MAX_FRAMES;
    let (muse, address, shutdown) = launch_config(
        AppConfig::default(),
        Arc::new(MockServices::new(None)),
        true,
    )
    .await;
    let (admit, admission) = oneshot::channel();
    *muse.start_gate.lock().await = Some(admission);
    let mut dot = client(address).await;
    trigger(&mut dot, TriggerAction::Start).await;
    // Listening at the trigger: speech is buffered while Muse admits the call.
    state(&mut dot, SessionState::Listening).await;
    let frames: Vec<Vec<u8>> = (0..PREROLL_MAX_FRAMES as i16 + 5)
        .map(|i| i.to_le_bytes().repeat(FRAME_BYTES / 2))
        .collect();
    for pcm in &frames {
        frame(&mut dot, pcm).await;
    }
    // The start gate stays shut until after this Pong, so a Pong held behind
    // the connect would time out in `receive`.
    send(&mut dot, ControlMessage::Ping { ts: 9.0 }).await;
    assert_eq!(
        read_control(&mut dot).await,
        ControlMessage::Pong { ts: 9.0 }
    );
    assert!(
        muse.replay.lock().await.is_empty(),
        "uplink before admission"
    );

    admit.send(()).unwrap();
    // No second Listening after admission: the next frames are the echoed pre-roll.
    // The mock echoes each forwarded frame; wait for the last pre-roll frame.
    let last = frames.last().unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match receive(&mut dot).await {
                Message::Binary(packet) if AudioFrame::decode(&packet).unwrap().pcm == *last => {
                    break;
                }
                Message::Text(msg) => assert!(
                    !matches!(
                        ControlMessage::from_json(&msg).unwrap(),
                        ControlMessage::State { .. }
                    ),
                    "repeated state after admission: {msg}"
                ),
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    frame(&mut dot, &[77; FRAME_BYTES]).await;
    expect_audio(&mut dot, AudioFrameKind::Downlink, &[77; FRAME_BYTES]).await;
    // Bounded drop-oldest: the newest frames, in order, then live uplink.
    let mut expected = frames[frames.len() - PREROLL_MAX_FRAMES..].to_vec();
    expected.push(vec![77; FRAME_BYTES]);
    assert_eq!(*muse.replay.lock().await, expected);
    shutdown.send(()).unwrap();
}

/// Audit S1: with no read deadline, a satellite that vanished mid-call kept
/// the call, and every other device got bridge_busy, for 20-90 s.
#[tokio::test]
async fn a_silent_satellite_releases_its_call_at_the_read_deadline() {
    let deadline = Duration::from_millis(300);
    let (muse, address, shutdown) = launch_with_deadline(
        AppConfig::default(),
        Arc::new(MockServices::new(None)),
        true,
        deadline,
    )
    .await;
    let mut gone = client(address).await;
    trigger(&mut gone, TriggerAction::Start).await;
    state(&mut gone, SessionState::Listening).await;
    let (entered, in_stop) = oneshot::channel();
    let (finish, teardown) = oneshot::channel();
    *muse.stop_gate.lock().await = Some(StopGate {
        entered,
        finish: teardown,
    });
    // The socket stays open but the client neither reads nor sends.
    let silent_since = Instant::now();
    tokio::time::timeout(Duration::from_secs(2), in_stop)
        .await
        .unwrap()
        .unwrap();
    assert!(silent_since.elapsed() >= deadline / 2);
    finish.send(()).unwrap();
    let mut next = connect_satellite(address, "mock-dot-2", false, true).await;
    trigger(&mut next, TriggerAction::Start).await;
    state(&mut next, SessionState::Listening).await;
    assert_eq!(muse.stops.load(Ordering::Relaxed), 1);
    drop(gone);
    shutdown.send(()).unwrap();
}

/// Before a bearer is proven, a connection may hold the bridge only briefly.
/// It used to keep its socket and task until the peer hung up.
#[tokio::test]
async fn a_silent_connection_is_dropped_at_the_handshake_deadline() {
    let deadline = Duration::from_millis(300);
    let (mut bridge, _muse) = mock_bridge(
        AppConfig::default(),
        Arc::new(MockServices::new(None)),
        true,
    );
    bridge.handshake_deadline = deadline;
    let (address, shutdown) = serve(bridge).await;
    let mut silent = TcpStream::connect(address).await.unwrap();
    let since = Instant::now();
    assert!(dropped_within(&mut silent, Duration::from_secs(5)).await);
    assert!(since.elapsed() >= deadline / 2);
    let mut satellite = client(address).await;
    ping(&mut satellite, 1.0).await;
    shutdown.send(()).unwrap();
}

/// A flood of idle sockets evicts only its own oldest members: an
/// authenticated session keeps working and a new satellite still gets in.
#[tokio::test]
async fn idle_socket_flood_spares_sessions_and_new_satellites() {
    let (muse, address, shutdown) = launch_config(
        AppConfig::default(),
        Arc::new(MockServices::new(None)),
        true,
    )
    .await;
    let mut established = client(address).await;
    let mut flood = Vec::new();
    for _ in 0..2 * MAX_PENDING_HANDSHAKES {
        flood.push(TcpStream::connect(address).await.unwrap());
    }
    let (evicted, held) = flood.split_at_mut(MAX_PENDING_HANDSHAKES);
    for socket in evicted {
        assert!(dropped_within(socket, Duration::from_secs(5)).await);
    }
    for socket in held.iter_mut() {
        assert!(!dropped_within(socket, Duration::from_millis(20)).await);
    }
    let mut newcomer = connect_satellite(address, "mock-dot-2", false, true).await;
    ping(&mut newcomer, 2.0).await;
    ping(&mut established, 3.0).await;
    trigger(&mut established, TriggerAction::Start).await;
    state(&mut established, SessionState::Listening).await;
    assert_eq!(muse.starts.load(Ordering::Relaxed), 1);
    shutdown.send(()).unwrap();
}

/// Whether the bridge closes `socket` (end of stream or reset) within `wait`.
async fn dropped_within(socket: &mut TcpStream, wait: Duration) -> bool {
    use tokio::io::AsyncReadExt;
    let mut byte = [0u8; 1];
    match tokio::time::timeout(wait, socket.read(&mut byte)).await {
        Ok(Ok(0) | Err(_)) => true,
        Ok(Ok(_)) => panic!("the bridge sent bytes to a client that never asked"),
        Err(_) => false,
    }
}

/// Review of baded6c: two Dots deployed from one config share the default
/// device_id and must not evict each other in a reconnect loop.
#[tokio::test]
async fn unenrolled_satellites_sharing_a_device_id_both_stay_connected() {
    let (muse, address, shutdown) = launch_config(
        AppConfig::default(),
        Arc::new(MockServices::new(None)),
        true,
    )
    .await;
    let mut first = client(address).await;
    trigger(&mut first, TriggerAction::Start).await;
    state(&mut first, SessionState::Listening).await;
    let mut second = client(address).await;
    ping(&mut second, 1.0).await;
    busy(&mut second, TriggerAction::Start).await;
    frame(&mut first, &[41; FRAME_BYTES]).await;
    expect_audio(&mut first, AudioFrameKind::Downlink, &[41; FRAME_BYTES]).await;
    assert_eq!(muse.stops.load(Ordering::Relaxed), 0);
    shutdown.send(()).unwrap();
}

async fn launch_enrolled_show() -> (
    Arc<MockMuse>,
    SocketAddr,
    oneshot::Sender<()>,
    tempfile::NamedTempFile,
) {
    use crate::config::{LocalDeviceConfig, LocalDeviceKind};
    let fixture = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(fixture.path(), "TEST_SHOW_BEARER=fixture-show-local\n").unwrap();
    let mut config = AppConfig::default();
    config.bridge.backend = BackendKind::MuseGadgetCall;
    config.bridge.local_devices.insert(
        "fixture-show".into(),
        LocalDeviceConfig {
            auth_token_env: "TEST_SHOW_BEARER".into(),
            label: "Fixture Show".into(),
            kind: LocalDeviceKind::EchoShow,
        },
    );
    let muse = Arc::new(MockMuse {
        legacy_events: true,
        ..Default::default()
    });
    let bridge = BridgeServer::new(config, "local-test".into(), muse.clone())
        .enroll_local_devices(Some(fixture.path()))
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel();
    tokio::spawn(bridge.run_with_listener(listener, async {
        let _ = stopped.await;
    }));
    (muse, address, stop, fixture)
}

/// A5 level gate: a legacy enrolled Show's uplink reaches the backend at x8
/// (+18 dB), as before; one declaring uplink_leveled_v1, and an unenrolled
/// client claiming an echo-show id, reach it unchanged. Hand values: 1000 x 8
/// = 8000; 5000 x 8 = 40000 clamps to i16::MAX 32767.
#[tokio::test]
async fn uplink_gain_follows_show_enrollment_and_its_leveling_declaration() {
    let (muse, address, shutdown, _fixture) = launch_enrolled_show().await;
    let pcm = |samples: [i16; 2]| -> Vec<u8> {
        samples
            .repeat(160)
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect()
    };
    let input = pcm([1000, 5000]);
    let turn = async |features: &[&str], device: &str, bearer: &str| {
        let mut satellite =
            connect_with_features(address, device, false, false, bearer, features).await;
        start_when_free(&mut satellite).await;
        frame(&mut satellite, &input).await;
        // MockMuse echoes the PCM it received as downlink.
        let Message::Binary(packet) = receive(&mut satellite).await else {
            panic!("expected the echoed uplink");
        };
        trigger(&mut satellite, TriggerAction::Stop).await;
        state(&mut satellite, SessionState::Idle).await;
        AudioFrame::decode(&packet).unwrap().pcm
    };
    let legacy = turn(&[], "fixture-show", "fixture-show-local").await;
    assert_eq!(legacy, pcm([8000, i16::MAX]));
    let leveled = turn(&["uplink_leveled_v1"], "fixture-show", "fixture-show-local").await;
    assert_eq!(leveled, input);
    let claimed = turn(&[], "echo-show-5", "local-test").await;
    assert_eq!(claimed, input);
    assert_eq!(
        *muse.replay.lock().await,
        vec![pcm([8000, i16::MAX]), input.clone(), input.clone()]
    );
    shutdown.send(()).unwrap();
}

/// Retries a start until the previous call has released the slot.
async fn start_when_free(satellite: &mut Socket) {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            trigger(satellite, TriggerAction::Start).await;
            match read_control(satellite).await {
                ControlMessage::State {
                    state: SessionState::Listening,
                    ..
                } => break,
                ControlMessage::State {
                    state: SessionState::Idle,
                    reason: Some(reason),
                } if reason == "bridge_busy" => tokio::task::yield_now().await,
                other => panic!("unexpected state: {other:?}"),
            }
        }
    })
    .await
    .unwrap();
}

/// Audit S1 and review of baded6c: a reconnecting enrolled device got
/// bridge_busy while its stale socket owned the call, and superseding it
/// must not hold the new socket's Welcome and Pong behind a slow start.
#[tokio::test]
async fn an_enrolled_reconnect_supersedes_its_stale_connection_without_waiting() {
    let (muse, address, shutdown, _fixture) = launch_enrolled_show().await;
    let (admit, admission) = oneshot::channel();
    *muse.start_gate.lock().await = Some(admission);
    // Leveled, so the echoed uplink below comes back without the legacy x8.
    let show = |address| {
        connect_with_features(
            address,
            "fixture-show",
            false,
            false,
            "fixture-show-local",
            &["uplink_leveled_v1"],
        )
    };
    let mut stale = show(address).await;
    trigger(&mut stale, TriggerAction::Start).await;
    state(&mut stale, SessionState::Listening).await;

    // The start gate stays shut, so a Welcome or Pong held behind the slow
    // start would time out in `receive`.
    let mut fresh = show(address).await; // asserts Welcome { session_state: idle }
    ping(&mut fresh, 1.0).await;
    // The old call is still starting: a deterministic busy, not a wait.
    busy(&mut fresh, TriggerAction::Start).await;
    tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(Ok(message)) = stale.next().await {
            if matches!(message, Message::Close(_)) {
                break;
            }
        }
    })
    .await
    .unwrap();

    let (entered, in_stop) = oneshot::channel();
    let (finish, teardown) = oneshot::channel();
    *muse.stop_gate.lock().await = Some(StopGate {
        entered,
        finish: teardown,
    });
    admit.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), in_stop)
        .await
        .unwrap()
        .unwrap();
    finish.send(()).unwrap();
    start_when_free(&mut fresh).await;
    frame(&mut fresh, &[66; FRAME_BYTES]).await;
    expect_audio(&mut fresh, AudioFrameKind::Downlink, &[66; FRAME_BYTES]).await;
    assert_eq!(muse.starts.load(Ordering::Relaxed), 2);
    assert_eq!(muse.stops.load(Ordering::Relaxed), 1);
    shutdown.send(()).unwrap();
}

/// Review of baded6c: a device muted at trigger time and unmuted while the
/// backend connects had its pre-roll flushed into a still-muted backend.
#[tokio::test]
async fn preroll_after_an_unmute_during_connect_reaches_an_unmuted_backend() {
    let (muse, address, shutdown) = launch_config(
        AppConfig::default(),
        Arc::new(MockServices::new(None)),
        true,
    )
    .await;
    let (admit, admission) = oneshot::channel();
    *muse.start_gate.lock().await = Some(admission);
    let mut dot = connect_satellite(address, "mock-dot", true, true).await;
    trigger(&mut dot, TriggerAction::Start).await;
    state(&mut dot, SessionState::Listening).await;
    send(&mut dot, ControlMessage::Mute { muted: false }).await;
    let frames: Vec<Vec<u8>> = (1..=3i16)
        .map(|i| i.to_le_bytes().repeat(FRAME_BYTES / 2))
        .collect();
    for pcm in &frames {
        frame(&mut dot, pcm).await;
    }
    ping(&mut dot, 1.0).await;
    admit.send(()).unwrap();
    for pcm in &frames {
        expect_audio(&mut dot, AudioFrameKind::Downlink, pcm).await;
    }
    assert_eq!(*muse.replay.lock().await, frames);
    assert_eq!(muse.heard_while_muted.load(Ordering::Relaxed), 0);
    shutdown.send(()).unwrap();
}

/// A satellite that leaves while its call is still connecting frees the slot.
#[tokio::test]
async fn disconnect_while_connecting_frees_the_call_slot() {
    let (muse, address, shutdown) = launch_config(
        AppConfig::default(),
        Arc::new(MockServices::new(None)),
        true,
    )
    .await;
    let (admit, admission) = oneshot::channel();
    *muse.start_gate.lock().await = Some(admission);
    let mut leaving = client(address).await;
    trigger(&mut leaving, TriggerAction::Start).await;
    state(&mut leaving, SessionState::Listening).await;
    let mut next = connect_satellite(address, "mock-dot-2", false, true).await;
    drop(leaving);
    admit.send(()).unwrap();
    start_when_free(&mut next).await;
    assert_eq!(muse.stops.load(Ordering::Relaxed), 1);
    shutdown.send(()).unwrap();
}

/// A verifier batch contains a keyword-worker byte and 400 ms of 16 kHz
/// post-trigger microphone PCM per hit. No listener outside loopback,
/// credentials, provider, or household services are involved.
#[tokio::test]
async fn show_pcm_regression() {
    const RECORD: usize = 1 + 20 * FRAME_BYTES;
    let mut sample = vec![3];
    sample.extend(1600_i16.to_le_bytes().repeat(320 * 20));
    let bytes = match std::env::var_os("DOTDOT_TEST_SHOW_PCM") {
        None => sample,
        Some(path) => {
            let file = std::fs::File::open(path).unwrap();
            let mut input = Vec::new();
            use std::io::Read;
            file.take(8 * 1024 * 1024).read_to_end(&mut input).unwrap();
            input
        }
    };
    assert!(!bytes.is_empty() && bytes.len().is_multiple_of(RECORD));
    let (muse, address, shutdown) = launch_config(
        AppConfig::default(),
        Arc::new(MockServices::new(None)),
        true,
    )
    .await;
    let mut show = connect_with_features(
        address,
        "fixture-show",
        false,
        false,
        "local-test",
        &[
            "reply_interrupt_v1",
            "device_volume_v1",
            "show_audible_gate_v1",
            "uplink_leveled_v1",
            "reply_pause_2s_v1",
        ],
    )
    .await;
    let mut results = Vec::new();
    for (turn, row) in bytes.as_chunks::<RECORD>().0.iter().enumerate() {
        let keyword = match row[0] {
            2 => "hello_meta",
            3 => "hey_meta",
            _ => panic!("unknown wake"),
        };
        let pcm = &row[1..];
        assert!(crate::protocol::compute_pcm16_rms(pcm) >= 300.);
        let at = Instant::now();
        send(
            &mut show,
            ControlMessage::Trigger {
                action: TriggerAction::Start,
                source: TriggerSource::WakeWord,
                keyword: Some(keyword.into()),
            },
        )
        .await;
        state(&mut show, SessionState::Listening).await;
        assert!(
            matches!(read_control(&mut show).await,ControlMessage::ReplyContext{call_id,reply_epoch:1} if call_id==turn as u64)
        );
        frame(&mut show, &pcm[..FRAME_BYTES]).await;
        let listening = at.elapsed().as_micros();
        expect_audio(&mut show, AudioFrameKind::Downlink, &pcm[..FRAME_BYTES]).await;
        let audio = at.elapsed().as_micros();
        for chunk in pcm[FRAME_BYTES..].as_chunks::<FRAME_BYTES>().0 {
            frame(&mut show, chunk).await;
            expect_audio(&mut show, AudioFrameKind::Downlink, chunk).await;
        }
        trigger(&mut show, TriggerAction::Stop).await;
        state(&mut show, SessionState::Idle).await;
        results.push((listening, audio));
    }
    let n = results.len();
    assert_eq!(muse.starts.load(Ordering::Relaxed), n);
    assert_eq!(muse.stops.load(Ordering::Relaxed), n);
    assert_eq!(muse.replay.lock().await.len(), n * 20);
    shutdown.send(()).unwrap();
    println!("SHOW_LOOP={}", serde_json::to_string(&results).unwrap());
}

/// A tap must not require another wake or even a second provider admission.
#[tokio::test]
async fn show_interrupt_mid_reply_accepts_next_turn_on_same_call() {
    let (muse, address, shutdown) = launch_config(
        AppConfig::default(),
        Arc::new(MockServices::new(None)),
        true,
    )
    .await;
    let features = &[
        "reply_interrupt_v2",
        "reply_pause_2s_v1",
        "show_audible_gate_v1",
        "uplink_leveled_v1",
    ];
    let mut show =
        connect_with_features(address, "mock-show", false, false, "local-test", features).await;
    let mut other =
        connect_with_features(address, "other", false, false, "local-test", features).await;
    trigger(&mut show, TriggerAction::Start).await;
    state(&mut show, SessionState::Listening).await;
    let context = |reply_epoch| ControlMessage::ReplyContext {
        call_id: 0,
        reply_epoch,
    };
    assert_eq!(read_control(&mut show).await, context(1));
    let tx = muse.events.lock().await.as_ref().unwrap().clone();
    let speaking = BackendEvent::State {
        state: SessionState::Speaking,
        reason: None,
    };
    let tap = |reply_epoch| ControlMessage::ReplyInterrupt {
        request_id: 7,
        call_id: 0,
        reply_epoch,
    };
    let result = |reply_epoch, status| ControlMessage::ReplyInterruptResult {
        request_id: 7,
        call_id: 0,
        reply_epoch,
        status,
    };
    tx.send(BackendEvent::SpeechStarted).await.unwrap();
    assert_eq!(read_control(&mut show).await, context(2));
    tx.send(speaking.clone()).await.unwrap();
    state(&mut show, SessionState::Speaking).await;
    send(&mut other, tap(2)).await;
    assert_eq!(
        read_control(&mut other).await,
        result(2, ReplyInterruptStatus::Superseded)
    );
    tx.send(BackendEvent::DownlinkPcm(vec![41; FRAME_BYTES]))
        .await
        .unwrap();
    expect_audio(&mut show, AudioFrameKind::Downlink, &[41; FRAME_BYTES]).await;
    // Interrupt twice on the same live call. Even a late state and a loud
    // stale frame cannot reopen playback. The next utterance reaches Muse.
    for epoch in 2..=3 {
        send(&mut show, tap(epoch)).await;
        assert_eq!(
            read_control(&mut show).await,
            result(epoch, ReplyInterruptStatus::LocalOnly)
        );
        state(&mut show, SessionState::Listening).await;
        tx.send(speaking.clone()).await.unwrap();
        tx.send(BackendEvent::DownlinkPcm(vec![55; FRAME_BYTES]))
            .await
            .unwrap();
        frame(&mut show, &[63; FRAME_BYTES]).await;
        ping(&mut show, epoch as f64).await;
        assert_eq!(
            *muse.replay.lock().await,
            vec![vec![63; FRAME_BYTES]; epoch as usize - 1]
        );
        tx.send(BackendEvent::SpeechStarted).await.unwrap();
        assert_eq!(read_control(&mut show).await, context(epoch + 1));
        send(&mut show, tap(epoch)).await;
        assert_eq!(
            read_control(&mut show).await,
            result(epoch, ReplyInterruptStatus::Superseded)
        );
        tx.send(speaking.clone()).await.unwrap();
        state(&mut show, SessionState::Speaking).await;
        tx.send(BackendEvent::DownlinkPcm(vec![66; FRAME_BYTES]))
            .await
            .unwrap();
        expect_audio(&mut show, AudioFrameKind::Downlink, &[66; FRAME_BYTES]).await;
        assert_eq!(muse.starts.load(Ordering::Relaxed), 1);
        assert_eq!(muse.stops.load(Ordering::Relaxed), 0);
    }
    trigger(&mut show, TriggerAction::Stop).await;
    state(&mut show, SessionState::Idle).await;
    assert_eq!(muse.stops.load(Ordering::Relaxed), 1);
    shutdown.send(()).unwrap();
}

/// A bridge-held answer resumes under a new reply number so a Show that
/// fenced its own playback accepts the rest. A tap interrupt stays final.
#[tokio::test]
async fn show_held_reply_resumes_under_a_new_epoch_but_never_after_a_tap() {
    let (muse, address, shutdown) = launch_config(
        AppConfig::default(),
        Arc::new(MockServices::new(None)),
        true,
    )
    .await;
    let features = &[
        "reply_interrupt_v2",
        "reply_pause_2s_v1",
        "show_audible_gate_v1",
        "uplink_leveled_v1",
    ];
    let mut show =
        connect_with_features(address, "mock-show", false, false, "local-test", features).await;
    trigger(&mut show, TriggerAction::Start).await;
    state(&mut show, SessionState::Listening).await;
    let context = |reply_epoch| ControlMessage::ReplyContext {
        call_id: 0,
        reply_epoch,
    };
    assert_eq!(read_control(&mut show).await, context(1));
    let tx = muse.events.lock().await.as_ref().unwrap().clone();
    let speaking = BackendEvent::State {
        state: SessionState::Speaking,
        reason: None,
    };
    tx.send(BackendEvent::SpeechStarted).await.unwrap();
    assert_eq!(read_control(&mut show).await, context(2));
    tx.send(speaking.clone()).await.unwrap();
    state(&mut show, SessionState::Speaking).await;
    tx.send(BackendEvent::DownlinkPcm(vec![41; FRAME_BYTES]))
        .await
        .unwrap();
    expect_audio(&mut show, AudioFrameKind::Downlink, &[41; FRAME_BYTES]).await;

    tx.send(BackendEvent::ReplyResumed).await.unwrap();
    assert_eq!(read_control(&mut show).await, context(3));
    tx.send(BackendEvent::DownlinkPcm(vec![42; FRAME_BYTES]))
        .await
        .unwrap();
    expect_audio(&mut show, AudioFrameKind::Downlink, &[42; FRAME_BYTES]).await;

    send(
        &mut show,
        ControlMessage::ReplyInterrupt {
            request_id: 7,
            call_id: 0,
            reply_epoch: 3,
        },
    )
    .await;
    assert_eq!(
        read_control(&mut show).await,
        ControlMessage::ReplyInterruptResult {
            request_id: 7,
            call_id: 0,
            reply_epoch: 3,
            status: ReplyInterruptStatus::LocalOnly,
        }
    );
    state(&mut show, SessionState::Listening).await;
    // A late resume after the tap neither reopens playback nor moves the
    // reply number. Events are one FIFO: had it leaked, epoch 4 and frame
    // 55 would arrive ahead of the real next turn below.
    tx.send(BackendEvent::ReplyResumed).await.unwrap();
    tx.send(speaking.clone()).await.unwrap();
    tx.send(BackendEvent::DownlinkPcm(vec![55; FRAME_BYTES]))
        .await
        .unwrap();
    tx.send(BackendEvent::SpeechStarted).await.unwrap();
    assert_eq!(read_control(&mut show).await, context(4));
    tx.send(speaking.clone()).await.unwrap();
    state(&mut show, SessionState::Speaking).await;
    tx.send(BackendEvent::DownlinkPcm(vec![66; FRAME_BYTES]))
        .await
        .unwrap();
    expect_audio(&mut show, AudioFrameKind::Downlink, &[66; FRAME_BYTES]).await;
    assert_eq!(muse.starts.load(Ordering::Relaxed), 1);
    trigger(&mut show, TriggerAction::Stop).await;
    state(&mut show, SessionState::Idle).await;
    shutdown.send(()).unwrap();
}

#[tokio::test]
async fn desk_frames_are_opt_in_latest_only_and_deferred_through_calls() {
    let feed = markets::Feed::default();
    let (_, address, stop) = launch_with_feed(
        AppConfig::default(),
        Arc::new(MockServices::new(None)),
        true,
        CLIENT_READ_DEADLINE,
        Some(feed.clone()),
    )
    .await;
    let mut legacy = client(address).await;
    let mut show = connect_with_features(
        address,
        "screen",
        false,
        false,
        "local-test",
        &["desk_markets_v1"],
    )
    .await;
    let first = r#"{"type":"desk_markets","session":"PRE"}"#;
    feed.publish(first.into());
    assert!(matches!(receive(&mut show).await,Message::Text(msg) if msg.as_str()==first));
    ping(&mut legacy, 1.0).await;
    trigger(&mut show, TriggerAction::Start).await;
    state(&mut show, SessionState::Listening).await;
    let last = r#"{"type":"desk_markets","session":"AH"}"#;
    feed.publish("obsolete".into());
    feed.publish(last.into());
    tokio::time::sleep(Duration::from_millis(1100)).await;
    frame(&mut show, &[41; FRAME_BYTES]).await;
    expect_audio(&mut show, AudioFrameKind::Downlink, &[41; FRAME_BYTES]).await;
    ping(&mut show, 2.0).await;
    trigger(&mut show, TriggerAction::Stop).await;
    state(&mut show, SessionState::Idle).await;
    assert!(matches!(receive(&mut show).await,Message::Text(msg) if msg.as_str()==last));
    ping(&mut legacy, 3.0).await;
    stop.send(()).unwrap();
}
