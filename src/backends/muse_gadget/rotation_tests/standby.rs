use super::*;

fn backend(store: &Path, api: &FixtureProvider, noise_url: String) -> MuseGadgetBackend {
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
        WarmTuning::default(),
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
        let mut transport = hs.into_transport_mode().unwrap();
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
                        let delta = base64::engine::general_purpose::STANDARD
                            .encode(sample.to_le_bytes().repeat(480));
                        let mut data =
                            b"{\"type\":\"input_audio_buffer.speech_started\"}\n".to_vec();
                        data.extend(
                            serde_json::to_vec(
                                &json!({"type":"response.audio.delta","delta":delta}),
                            )
                            .unwrap(),
                        );
                        data.push(b'\n');
                        let audio = encode_service_frame(&ServiceFrame {
                            stream_id: 1,
                            payload: ServiceFramePayload::BodyChunk(BodyChunk {
                                data,
                                end_body: false,
                            }),
                        });
                        let mut service = Vec::new();
                        encode_bytes_field(1, &audio, &mut service);
                        let n = transport
                            .write_message(&encode_noise_frames(&service)[0], &mut buf)
                            .unwrap();
                        ws.send(Message::Binary(buf[..n].to_vec().into()))
                            .await
                            .unwrap();
                    }
                    if requests != 2 {
                        continue;
                    }
                    let start = b"hatch.voice.call.start";
                    assert!(frame.windows(start.len()).any(|w| w == start));
                    tx.send(Seen::Start).unwrap();
                    let mut response = Vec::new();
                    encode_varint_field(1, status, &mut response);
                    encode_bytes_field(3, b"{\"type\":\"hatch.voice.session\"}\n", &mut response);
                    let mut frame = Vec::new();
                    encode_varint_field(1, 1, &mut frame);
                    encode_bytes_field(3, &response, &mut frame);
                    let mut service = Vec::new();
                    encode_bytes_field(1, &frame, &mut service);
                    let n = transport
                        .write_message(&encode_noise_frames(&service)[0], &mut buf)
                        .unwrap();
                    ws.send(Message::Binary(buf[..n].to_vec().into()))
                        .await
                        .unwrap();
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
        tx.send(Seen::Closed).unwrap();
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
