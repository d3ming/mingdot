use super::*;

fn backend(store: &Path, api: &FixtureProvider, noise_url: String) -> MuseGadgetBackend {
    tuned_backend(store, api, noise_url, WarmTuning::default())
}

fn tuned_backend(
    store: &Path,
    api: &FixtureProvider,
    noise_url: String,
    tuning: WarmTuning,
) -> MuseGadgetBackend {
    let mut config = AppConfig::default();
    let cfg = &mut config.backends.muse_gadget_call;
    cfg.state_dir = store.to_str().unwrap().into();
    cfg.sdk_token_env.clear();
    let mut sdk = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(store.join("sdk_token"))
        .unwrap();
    std::io::Write::write_all(&mut sdk, b"fixture-sdk").unwrap();
    MuseGadgetBackend::with_endpoints(
        config,
        None,
        MuseEndpoints {
            api_root: Some(api.origin.clone()),
            noise_url,
        },
        tuning,
    )
}

#[tokio::test]
async fn dead_refresh_skips_both_requests_until_repaired() {
    let store = fixture_store();
    let api = FixtureProvider::start(store.path().into(), RefreshReply::Unauthorized).await;
    let b = backend(store.path(), &api, String::new());
    for _ in 0..3 {
        assert!(matches!(b.start_call().await, Err(BackendError::Auth(_))));
    }
    assert_eq!(api.gets.load(Ordering::Relaxed), 1);
    assert_eq!(api.refreshes.load(Ordering::Relaxed), 1);
    let (_, mut repaired) = load_pairing_state(store.path()).unwrap();
    repaired.access_token = "fixture-new".into();
    repaired.refresh_token = "fixture-next".into();
    PairingWrite::prepare(store.path())
        .unwrap()
        .persist(&repaired)
        .unwrap();
    assert!(!b.core.discover(DISCOVERY_MAX_AGE).await.unwrap().1);
    assert_eq!(api.gets.load(Ordering::Relaxed), 2);
    assert_eq!(api.refreshes.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn discovery_single_flight_rotation_expiry_and_generation_fence() {
    let store = fixture_store();
    let api = FixtureProvider::start(store.path().into(), RefreshReply::Rotated).await;
    let b = backend(store.path(), &api, String::new());
    let (a, c) = tokio::join!(
        b.core.discover(DISCOVERY_MAX_AGE),
        b.core.discover(DISCOVERY_MAX_AGE)
    );
    let (a, hit) = a.unwrap();
    let (c, other) = c.unwrap();
    assert_ne!(hit, other);
    assert!(Arc::ptr_eq(&a, &c));
    assert_eq!(api.gets.load(Ordering::Relaxed), 2);
    let (fresh, hit) = b.core.discover(Duration::ZERO).await.unwrap();
    assert!(!hit);
    b.core.invalidate(a.generation).await;
    assert!(b.core.spare_is_current(fresh.generation).await.unwrap());
    let (_, mut changed) = load_pairing_state(store.path()).unwrap();
    changed.preferred_vm_id = "changed".into();
    PairingWrite::prepare(store.path())
        .unwrap()
        .persist(&changed)
        .unwrap();
    assert!(!b.core.spare_is_current(fresh.generation).await.unwrap());
    assert!(!b.core.discover(DISCOVERY_MAX_AGE).await.unwrap().1);
    assert_eq!(api.gets.load(Ordering::Relaxed), 4);
}

#[derive(Debug, PartialEq)]
enum Seen {
    Handshake,
    Probe,
    Start,
    Closed,
}

// Loopback WebSocket + real Noise XX responder. Report events after decryption
// so a pre-emptive voice request cannot masquerade as an idle handshake.
async fn responder(listener: TcpListener, tx: mpsc::UnboundedSender<Seen>, replies: Vec<u64>) {
    respond(listener, tx, replies, false).await
}

async fn respond(
    listener: TcpListener,
    tx: mpsc::UnboundedSender<Seen>,
    replies: Vec<u64>,
    play: bool,
) {
    for status in replies {
        let (mut ws, mut transport) = accept_noise(&listener).await;
        let mut buf = vec![0; MAX_NOISE_MSG];
        let mut decoder = NoiseFrameDecoder::new();
        tx.send(Seen::Handshake).unwrap();
        let mut requests = 0;
        while let Some(Ok(msg)) = ws.next().await {
            match msg {
                Message::Ping(data) if !data.is_empty() => {
                    tx.send(Seen::Probe).unwrap();
                    if status == 0 {
                        break;
                    }
                    ws.flush().await.unwrap();
                }
                Message::Binary(bytes) => {
                    let n = transport.read_message(&bytes, &mut buf).unwrap();
                    let Some(frame) = decoder.decode(&buf[..n]).unwrap() else {
                        continue;
                    };
                    requests += 1;
                    if requests == 1 {
                        let path = b"/voice/realtime?call_id=";
                        assert!(frame.windows(path.len()).any(|w| w == path));
                    }
                    // In the playout test Muse answers twice, as soon as
                    // the first 40 ms and then 440 ms of input arrive.
                    if play && matches!(requests, 3 | 13) {
                        let sample = if requests == 3 { 4000i16 } else { 6000i16 };
                        let data = muse_events(true, sample, 1);
                        send_all(&mut ws, service_body(&mut transport, data)).await;
                    }
                    if requests != 2 {
                        continue;
                    }
                    let start = b"hatch.voice.call.start";
                    assert!(frame.windows(start.len()).any(|w| w == start));
                    tx.send(Seen::Start).unwrap();
                    send_all(&mut ws, call_started(&mut transport, status)).await;
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
        tx.send(Seen::Closed).unwrap();
    }
}

type NoiseSocket = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

async fn accept_noise(listener: &TcpListener) -> (NoiseSocket, snow::TransportState) {
    let (socket, _) = listener.accept().await.unwrap();
    socket.set_nodelay(true).unwrap();
    let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
    let builder = snow::Builder::new(NOISE_PARAMS.parse().unwrap());
    let pair = builder.generate_keypair().unwrap();
    let mut hs = builder
        .local_private_key(&pair.private)
        .build_responder()
        .unwrap();
    let mut buf = vec![0; MAX_NOISE_MSG];
    let one = ws.next().await.unwrap().unwrap().into_data();
    hs.read_message(&one, &mut buf).unwrap();
    let n = hs.write_message(&[], &mut buf).unwrap();
    ws.send(Message::Binary(buf[..n].to_vec().into()))
        .await
        .unwrap();
    let three = ws.next().await.unwrap().unwrap().into_data();
    hs.read_message(&three, &mut buf).unwrap();
    (ws, hs.into_transport_mode().unwrap())
}

/// Muse realtime events: an optional speech start, then `frames` 20 ms
/// audio deltas of a constant 24 kHz sample.
fn muse_events(speech_started: bool, sample: i16, frames: usize) -> Vec<u8> {
    let mut data = Vec::new();
    if speech_started {
        data.extend_from_slice(b"{\"type\":\"input_audio_buffer.speech_started\"}\n");
    }
    if frames > 0 {
        let delta = base64::engine::general_purpose::STANDARD
            .encode(sample.to_le_bytes().repeat(480 * frames));
        data.extend(
            serde_json::to_vec(&json!({"type":"response.audio.delta","delta":delta})).unwrap(),
        );
        data.push(b'\n');
    }
    data
}

fn service_body(transport: &mut snow::TransportState, data: Vec<u8>) -> Vec<Message> {
    let audio = encode_service_frame(&ServiceFrame {
        stream_id: 1,
        payload: ServiceFramePayload::BodyChunk(BodyChunk {
            data,
            end_body: false,
        }),
    });
    let mut service = Vec::new();
    encode_bytes_field(1, &audio, &mut service);
    seal(transport, &service)
}

fn call_started(transport: &mut snow::TransportState, status: u64) -> Vec<Message> {
    let mut response = Vec::new();
    encode_varint_field(1, status, &mut response);
    encode_bytes_field(3, b"{\"type\":\"hatch.voice.session\"}\n", &mut response);
    let mut frame = Vec::new();
    encode_varint_field(1, 1, &mut frame);
    encode_bytes_field(3, &response, &mut frame);
    let mut service = Vec::new();
    encode_bytes_field(1, &frame, &mut service);
    seal(transport, &service)
}

fn seal(transport: &mut snow::TransportState, service: &[u8]) -> Vec<Message> {
    encode_noise_frames(service)
        .iter()
        .map(|chunk| {
            let mut buf = vec![0; MAX_NOISE_MSG];
            let n = transport.write_message(chunk, &mut buf).unwrap();
            Message::Binary(buf[..n].to_vec().into())
        })
        .collect()
}

async fn send_all(ws: &mut NoiseSocket, messages: Vec<Message>) {
    for message in messages {
        ws.send(message).await.unwrap();
    }
}

async fn expect(rx: &mut mpsc::UnboundedReceiver<Seen>, event: Seen) {
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .unwrap(),
        Some(event)
    );
}

#[tokio::test]
async fn warm_wakes_only_open_voice_replenish_on_idle_and_stop_on_disconnect() {
    let store = fixture_store();
    let api = FixtureProvider::start(store.path().into(), RefreshReply::Rotated).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let b = backend(
        store.path(),
        &api,
        format!("ws://{}/", listener.local_addr().unwrap()),
    );
    let (tx, mut seen) = mpsc::unbounded_channel();
    let server = tokio::spawn(responder(listener, tx, vec![200; 6]));
    let (events, mut rx) = mpsc::channel(8);
    b.start(events).await.unwrap();
    assert_eq!(api.gets.load(Ordering::Relaxed), 0);
    b.set_standby(true);
    for wake in 1..=5 {
        expect(&mut seen, Seen::Handshake).await;
        let before = api.gets.load(Ordering::Relaxed);
        assert_eq!(before, 2);
        let started = Instant::now();
        tokio::time::timeout(Duration::from_secs(3), b.start_call())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            rx.try_recv(),
            Ok(BackendEvent::State {
                state: SessionState::Listening,
                ..
            })
        ));
        let elapsed = ms(started);
        expect(&mut seen, Seen::Probe).await;
        expect(&mut seen, Seen::Start).await;
        let extra = api.gets.load(Ordering::Relaxed) - before;
        println!(
            "loopback wake={wake} backend_start_to_listening_ms={elapsed} discovery_calls={extra}"
        );
        assert_eq!(extra, 0);
        assert!(seen.try_recv().is_err());
        b.stop_call("test".into()).await.unwrap();
        assert!(matches!(
            rx.try_recv(),
            Ok(BackendEvent::State {
                state: SessionState::Idle,
                ..
            })
        ));
        expect(&mut seen, Seen::Closed).await;
    }
    expect(&mut seen, Seen::Handshake).await;
    b.set_standby(false);
    expect(&mut seen, Seen::Closed).await;
    b.shutdown().await;
    server.await.unwrap();
    assert_eq!(api.gets.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn stale_probe_reconnects_before_post_and_admission_errors_never_replay() {
    let store = fixture_store();
    let api = FixtureProvider::start(store.path().into(), RefreshReply::Rotated).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let b = backend(
        store.path(),
        &api,
        format!("ws://{}/", listener.local_addr().unwrap()),
    );
    let (tx, mut seen) = mpsc::unbounded_channel();
    let server = tokio::spawn(responder(listener, tx, vec![0, 200, 401, 503, 200]));
    let (events, _rx) = mpsc::channel(8);
    b.start(events).await.unwrap();
    b.set_standby(true);
    expect(&mut seen, Seen::Handshake).await;
    b.start_call().await.unwrap();
    for event in [Seen::Probe, Seen::Closed, Seen::Handshake, Seen::Start] {
        expect(&mut seen, event).await;
    }
    assert_eq!(api.gets.load(Ordering::Relaxed), 3);
    b.stop_call("test".into()).await.unwrap();
    expect(&mut seen, Seen::Closed).await;
    for (expected, status) in [(3, 401), (4, 503)] {
        expect(&mut seen, Seen::Handshake).await;
        assert_eq!(api.gets.load(Ordering::Relaxed), expected);
        assert!(
            b.start_call()
                .await
                .unwrap_err()
                .to_string()
                .contains(&format!("HTTP {status}"))
        );
        for event in [Seen::Probe, Seen::Start, Seen::Closed] {
            expect(&mut seen, event).await;
        }
    }
    expect(&mut seen, Seen::Handshake).await;
    assert_eq!(api.gets.load(Ordering::Relaxed), 5);
    b.shutdown().await;
    expect(&mut seen, Seen::Closed).await;
    server.await.unwrap();
}

#[tokio::test]
async fn disabled_standby_keeps_discovery_cache_but_never_opens_an_idle_socket() {
    let store = fixture_store();
    let api = FixtureProvider::start(store.path().into(), RefreshReply::Rotated).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut b = backend(
        store.path(),
        &api,
        format!("ws://{}/", listener.local_addr().unwrap()),
    );
    Arc::get_mut(&mut b.core)
        .unwrap()
        .config
        .backends
        .muse_gadget_call
        .warm_transport = false;
    let (tx, mut seen) = mpsc::unbounded_channel();
    let server = tokio::spawn(responder(listener, tx, vec![200; 2]));
    let (events, _rx) = mpsc::channel(8);
    b.start(events).await.unwrap();
    b.set_standby(true);
    assert!(b.inner.lock().await.warm.is_none());
    for _ in 0..2 {
        b.start_call().await.unwrap();
        expect(&mut seen, Seen::Handshake).await;
        expect(&mut seen, Seen::Start).await;
        b.stop_call("test".into()).await.unwrap();
        expect(&mut seen, Seen::Closed).await;
    }
    assert_eq!(api.gets.load(Ordering::Relaxed), 2);
    b.shutdown().await;
    server.await.unwrap();
}

#[tokio::test]
async fn show_pause_holds_speaking_and_pcm_discards_old_answer_and_keeps_uplink() {
    let store = fixture_store();
    let api = FixtureProvider::start(store.path().into(), RefreshReply::Rotated).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let b = backend(
        store.path(),
        &api,
        format!("ws://{}/", listener.local_addr().unwrap()),
    );
    let (tx, mut seen) = mpsc::unbounded_channel();
    let server = tokio::spawn(respond(listener, tx, vec![200], true));
    let (events, mut rx) = mpsc::channel(8);
    b.start(events).await.unwrap();
    // This fixture has no thread and cannot establish a remote origin.
    assert_eq!(b.start_scoped_call(true).await.unwrap(), None);
    expect(&mut seen, Seen::Handshake).await;
    expect(&mut seen, Seen::Start).await;
    assert!(matches!(
        rx.recv().await,
        Some(BackendEvent::State {
            state: SessionState::Listening,
            ..
        })
    ));
    let mut boundaries = 0;
    let mut resumed = Instant::now();
    let mut clock = tokio::time::interval(Duration::from_millis(20));
    for i in 0..=155 {
        clock.tick().await;
        let sample = if i == 0 || i == 20 { 5000i16 } else { 380i16 };
        if i == 20 {
            resumed = Instant::now();
        }
        b.send_uplink_pcm(sample.to_le_bytes().repeat(320))
            .await
            .unwrap();
        if let Ok(event) = rx.try_recv() {
            if matches!(event, BackendEvent::SpeechStarted) {
                boundaries += 1;
                continue;
            }
            assert_eq!(boundaries, 2);
            assert!(matches!(
                event,
                BackendEvent::State {
                    state: SessionState::Speaking,
                    ..
                }
            ));
            assert!(i > 120 && resumed.elapsed() > Duration::from_secs(2));
            println!(
                "fixture resumed_to_speaking_ms={} mic_frame={i}",
                resumed.elapsed().as_millis()
            );
            let pcm = tokio::time::timeout(Duration::from_millis(250), rx.recv())
                .await
                .unwrap();
            assert!(
                matches!(pcm,Some(BackendEvent::DownlinkPcm24k(frame)) if frame == 6000i16.to_le_bytes().repeat(480))
            );
            b.stop_call("test".into()).await.unwrap();
            server.await.unwrap();
            return;
        }
    }
    panic!("reply did not arrive after quiet");
}

/// One call whose Muse side sends each scripted body when the test asks.
async fn scripted(listener: TcpListener, mut script: mpsc::UnboundedReceiver<Vec<u8>>) {
    let (mut ws, mut transport) = accept_noise(&listener).await;
    let mut buf = vec![0; MAX_NOISE_MSG];
    let mut decoder = NoiseFrameDecoder::new();
    let mut requests = 0;
    loop {
        tokio::select! {
            msg = ws.next() => match msg {
                Some(Ok(Message::Binary(bytes))) => {
                    let n = transport.read_message(&bytes, &mut buf).unwrap();
                    if decoder.decode(&buf[..n]).unwrap().is_some() {
                        requests += 1;
                        if requests == 2 {
                            send_all(&mut ws, call_started(&mut transport, 200)).await;
                        }
                    }
                }
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                _ => {}
            },
            Some(data) = script.recv() => send_all(&mut ws, service_body(&mut transport, data)).await,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Heard {
    Speaking,
    Listening(Option<String>),
    Pcm(i16),
    SpeechStarted,
    Resumed,
}

const QUIET_MIC: i16 = 380;
const LOUD_MIC: i16 = 5000;

/// Drive one Show call with reply pause on, 20 ms per tick. `mic(i)` is the
/// uplink frame for tick i (None sends nothing), `muse(i)` what Muse sends
/// then. Returns what the backend emitted, by the tick it was seen.
async fn paused_call(
    ticks: usize,
    mic: impl Fn(usize) -> Option<i16>,
    muse: impl Fn(usize) -> Option<Vec<u8>>,
) -> Vec<(usize, Heard)> {
    let store = fixture_store();
    let api = FixtureProvider::start(store.path().into(), RefreshReply::Rotated).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let b = backend(
        store.path(),
        &api,
        format!("ws://{}/", listener.local_addr().unwrap()),
    );
    let (script, script_rx) = mpsc::unbounded_channel();
    let server = tokio::spawn(scripted(listener, script_rx));
    let (events, mut rx) = mpsc::channel(4096);
    b.start(events).await.unwrap();
    assert_eq!(b.start_scoped_call(true).await.unwrap(), None);
    let mut heard = Vec::new();
    let mut clock = tokio::time::interval(Duration::from_millis(20));
    for i in 0..ticks {
        clock.tick().await;
        if let Some(body) = muse(i) {
            script.send(body).unwrap();
        }
        if let Some(sample) = mic(i) {
            b.send_uplink_pcm(sample.to_le_bytes().repeat(320))
                .await
                .unwrap();
        }
        while let Ok(event) = rx.try_recv() {
            let event = match event {
                BackendEvent::State {
                    state: SessionState::Speaking,
                    ..
                } => Heard::Speaking,
                BackendEvent::State {
                    state: SessionState::Listening,
                    reason,
                } => Heard::Listening(reason),
                BackendEvent::DownlinkPcm24k(pcm) => {
                    Heard::Pcm(i16::from_le_bytes([pcm[0], pcm[1]]))
                }
                BackendEvent::SpeechStarted => Heard::SpeechStarted,
                BackendEvent::ReplyResumed => Heard::Resumed,
                other => panic!("unexpected {other:?}"),
            };
            heard.push((i, event));
        }
    }
    b.stop_call("test".into()).await.unwrap();
    drop(script);
    server.await.unwrap();
    heard
}

fn first(heard: &[(usize, Heard)], event: &Heard) -> Option<usize> {
    heard.iter().find(|(_, e)| e == event).map(|(i, _)| *i)
}

fn pcm(heard: &[(usize, Heard)], sample: i16, ticks: std::ops::Range<usize>) -> usize {
    heard
        .iter()
        .filter(|(i, e)| ticks.contains(i) && *e == Heard::Pcm(sample))
        .count()
}

/// Wake word, then a quiet room. Muse answers at tick 5 with `frames` of 4000.
fn answer_at_5(frames: usize) -> impl Fn(usize) -> Option<Vec<u8>> {
    move |i| (i == 5).then(|| muse_events(false, 4000, frames))
}

#[tokio::test]
async fn show_pause_resumes_a_held_answer_when_muse_reports_no_new_turn() {
    // Loud uplink mid-answer (ticks 150-159, e.g. speaker echo) and no
    // provider speech start: the rest of the answer plays after quiet.
    let mic = |i: usize| {
        Some(if i == 0 || (150..160).contains(&i) {
            LOUD_MIC
        } else {
            QUIET_MIC
        })
    };
    let heard = paused_call(420, mic, answer_at_5(150)).await;
    let spoke = first(&heard, &Heard::Speaking).expect("answer played");
    let held = first(&heard, &Heard::Listening(Some("user_resumed".into()))).expect("held");
    let resumed = first(&heard, &Heard::Resumed).expect("resumed");
    assert!((100..=115).contains(&spoke), "{spoke}");
    assert!((150..=153).contains(&held), "{held}");
    assert!(
        (255..=275).contains(&resumed),
        "two seconds after the last loud frame: {resumed}"
    );
    assert_eq!(
        pcm(&heard, 4000, held + 2..resumed),
        0,
        "nothing plays while held"
    );
    assert_eq!(pcm(&heard, 4000, 0..420), 150, "no answer audio is lost");
    assert_eq!(first(&heard, &Heard::SpeechStarted), None);
    println!("fixture spoke={spoke} held={held} resumed={resumed}");
}

#[tokio::test]
async fn show_pause_discards_a_held_answer_on_a_provider_speech_start() {
    let mic = |i: usize| {
        Some(if i == 0 || (150..160).contains(&i) {
            LOUD_MIC
        } else {
            QUIET_MIC
        })
    };
    let muse = |i: usize| match i {
        5 => Some(muse_events(false, 4000, 150)),
        155 => Some(muse_events(true, 0, 0)),
        170 => Some(muse_events(false, 6000, 50)),
        _ => None,
    };
    let heard = paused_call(380, mic, muse).await;
    let boundary = first(&heard, &Heard::SpeechStarted).expect("speech start");
    assert_eq!(first(&heard, &Heard::Resumed), None);
    assert_eq!(
        pcm(&heard, 4000, boundary..380),
        0,
        "old answer never resumes"
    );
    assert!(pcm(&heard, 4000, 0..380) < 150);
    assert_eq!(
        pcm(&heard, 6000, 0..380),
        50,
        "the new answer plays in full"
    );
    assert!(
        first(&heard, &Heard::Pcm(6000)).unwrap() >= 255,
        "after quiet"
    );
}

#[tokio::test]
async fn show_pause_plays_a_held_answer_at_the_cap_when_the_room_never_quiets() {
    let heard = paused_call(300, |_| Some(LOUD_MIC), answer_at_5(60)).await;
    let spoke = first(&heard, &Heard::Speaking).expect("answer played at the cap");
    // HOLD_CAP is 3.5 s: 175 ticks after the first hold tick.
    assert!((178..=195).contains(&spoke), "{spoke}");
    assert_eq!(first(&heard, &Heard::Resumed), None, "no mid-answer resume");
    assert_eq!(pcm(&heard, 4000, 0..300), 60, "the whole answer plays");
}

#[tokio::test]
async fn show_pause_tolerates_short_uplink_gaps_and_restarts_on_long_ones() {
    // One gap in the quiet stretch: 280 ms keeps the quiet timer running,
    // 400 ms restarts it. Either way two seconds of real frames are needed.
    let gap = |len: usize| {
        move |i: usize| match i {
            0 => Some(LOUD_MIC),
            i if (40..40 + len).contains(&i) => None,
            _ => Some(QUIET_MIC),
        }
    };
    let short = paused_call(200, gap(14), answer_at_5(20)).await;
    let long = paused_call(200, gap(20), answer_at_5(20)).await;
    let short = first(&short, &Heard::Speaking).expect("played");
    let long = first(&long, &Heard::Speaking).expect("played");
    // Without tolerance a 280 ms gap restarted the timer: about tick 155.
    assert!((114..=130).contains(&short), "short gap tolerated: {short}");
    assert!(
        (160..=175).contains(&long),
        "long gap restarts quiet: {long}"
    );
    println!("fixture short_gap_speaking={short} long_gap_speaking={long}");
}

/// The 19:16 demo retake on a compressed clock: spares live 2 s and a VM
/// discovery 3 s. The warmer used to rebuild a spare on a cached discovery,
/// so a wake 3.5 s after that discovery found a fresh spare on an outdated
/// discovery, dropped it and connected cold.
#[tokio::test]
async fn a_wake_after_a_spare_rebuild_stays_warm_when_discovery_would_age_out() {
    let store = fixture_store();
    let api = FixtureProvider::start(store.path().into(), RefreshReply::Rotated).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let b = tuned_backend(
        store.path(),
        &api,
        format!("ws://{}/", listener.local_addr().unwrap()),
        WarmTuning::scaled(Duration::from_secs(2), Duration::from_secs(3)),
    );
    let (tx, mut seen) = mpsc::unbounded_channel();
    let server = tokio::spawn(responder(listener, tx, vec![200; 4]));
    let (events, _rx) = mpsc::channel(8);
    b.start(events).await.unwrap();
    b.set_standby(true);
    expect(&mut seen, Seen::Handshake).await;
    let first = Instant::now();
    tokio::time::sleep(Duration::from_millis(3500)).await;
    let mut before_wake = Vec::new();
    while let Ok(event) = seen.try_recv() {
        before_wake.push(event);
    }
    assert_eq!(
        before_wake,
        [Seen::Closed, Seen::Handshake],
        "spare rebuilt at max age"
    );
    let gets = api.gets.load(Ordering::Relaxed);
    let started = Instant::now();
    tokio::time::timeout(Duration::from_secs(3), b.start_call())
        .await
        .unwrap()
        .unwrap();
    let elapsed = ms(started);
    let mut wake = Vec::new();
    while wake.last() != Some(&Seen::Start) {
        wake.push(
            tokio::time::timeout(Duration::from_secs(3), seen.recv())
                .await
                .unwrap()
                .unwrap(),
        );
    }
    let discoveries_at_wake = api.gets.load(Ordering::Relaxed) - gets;
    println!(
        "loopback wake_after_ms={} events={wake:?} discovery_gets_at_wake={discoveries_at_wake} backend_start_ms={elapsed}",
        first.elapsed().as_millis() - elapsed as u128
    );
    assert_eq!(wake, [Seen::Probe, Seen::Start], "warm path");
    assert_eq!(discoveries_at_wake, 0);
    b.stop_call("test".into()).await.unwrap();
    b.shutdown().await;
    server.abort();
}

/// One plain (no reply pause) call with `frames` of queued reply audio.
/// Returns the backend, its event stream and the server's script channel.
async fn call_with_reply(
    frames: usize,
) -> (
    MuseGadgetBackend,
    mpsc::Receiver<BackendEvent>,
    mpsc::UnboundedSender<Vec<u8>>,
    tokio::task::JoinHandle<()>,
    (tempfile::TempDir, FixtureProvider),
) {
    let store = fixture_store();
    let api = FixtureProvider::start(store.path().into(), RefreshReply::Rotated).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let b = backend(
        store.path(),
        &api,
        format!("ws://{}/", listener.local_addr().unwrap()),
    );
    let (script, script_rx) = mpsc::unbounded_channel();
    let server = tokio::spawn(scripted(listener, script_rx));
    let (events, rx) = mpsc::channel(4096);
    b.start(events).await.unwrap();
    b.start_call().await.unwrap();
    script.send(muse_events(false, 4000, frames)).unwrap();
    (b, rx, script, server, (store, api))
}

fn remote_stop_line() -> Vec<u8> {
    b"{\"type\":\"conversation.item.added\",\"item\":{\"type\":\"session_control\",\"name\":\"stop\"}}\n"
        .to_vec()
}

// failure-seen: the bridge log shows Meta's last reply cut off at remote
// hang-ups (about 3 in 56 calls); before the fix the queue was dropped at once.
#[tokio::test]
async fn a_remote_stop_still_plays_the_reply_already_queued() {
    let (b, mut rx, script, server, _keep) = call_with_reply(100).await;
    script.send(remote_stop_line()).unwrap();
    let mut heard = Vec::new();
    let finished = tokio::time::timeout(Duration::from_secs(8), async {
        while let Some(event) = rx.recv().await {
            let idle = matches!(
                event,
                BackendEvent::State {
                    state: SessionState::Idle,
                    ..
                }
            );
            heard.push(event);
            if idle {
                return;
            }
        }
    })
    .await;
    assert!(finished.is_ok(), "call never reached Idle");
    let frames = heard
        .iter()
        .filter(|e| matches!(e, BackendEvent::DownlinkPcm24k(_)))
        .count();
    assert_eq!(
        frames, 100,
        "every queued reply frame reaches the satellite"
    );
    let states: Vec<_> = heard
        .iter()
        .filter_map(|e| match e {
            BackendEvent::State { state, reason } => Some((*state, reason.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        states,
        vec![
            (SessionState::Listening, None),
            (SessionState::Speaking, None),
            (SessionState::Listening, None),
            (SessionState::Idle, Some("remote_stop".into())),
        ]
    );
    assert!(matches!(
        heard.iter().rposition(|e| matches!(e, BackendEvent::DownlinkPcm24k(_))),
        Some(last) if last + 3 >= heard.len()
    ));
    b.stop_call("test".into()).await.unwrap();
    drop(script);
    server.await.unwrap();
}

// stated-rule (brief): a local stop during a reply drops the queue at once.
#[tokio::test]
async fn a_local_stop_during_a_reply_drops_the_queue_at_once() {
    let (b, mut rx, script, server, _keep) = call_with_reply(100).await;
    loop {
        let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("reply never started")
            .unwrap();
        if matches!(event, BackendEvent::DownlinkPcm24k(_)) {
            break;
        }
    }
    b.stop_call("manual_stop".into()).await.unwrap();
    let mut frames = 1;
    let mut reason = None;
    while let Ok(event) = rx.try_recv() {
        match event {
            BackendEvent::DownlinkPcm24k(_) => frames += 1,
            BackendEvent::State {
                state: SessionState::Idle,
                reason: r,
            } => reason = r,
            _ => {}
        }
    }
    assert!(
        frames < 10,
        "queue kept playing after a local stop: {frames}"
    );
    assert_eq!(reason.as_deref(), Some("manual_stop"));
    drop(script);
    server.await.unwrap();
}
