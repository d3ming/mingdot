//! One idle Noise transport for the bridge's single Muse call slot.
//! It hands off ownership exactly once and never opens a voice stream on standby.
use super::*;

/// A spare the server closes sooner than this counts as a failed build.
const SHORT_LIVED_SPARE: Duration = Duration::from_secs(60);
/// Readiness deadline for a cold `/voice/realtime` admission.
const COLD_READY: Duration = Duration::from_secs(25);

/// Timing of the pre-warmed transport.
#[derive(Clone, Copy)]
pub(super) struct WarmTuning {
    /// WebSocket Ping interval on the idle spare.
    keepalive: Duration,
    /// Drop the spare when nothing arrived for this long.
    quiet_limit: Duration,
    /// Replace the spare after this age even if it looks healthy.
    max_age: Duration,
    /// Liveness probe deadline when no keepalive round trip was measured yet.
    probe_default: Duration,
    /// Readiness deadline after a spare passes its liveness probe.
    warm_ready: Duration,
    /// A spare or cold call uses a VM discovery younger than this.
    pub(super) discovery_max_age: Duration,
}

impl Default for WarmTuning {
    fn default() -> Self {
        Self {
            keepalive: Duration::from_secs(15),
            quiet_limit: Duration::from_secs(40),
            max_age: Duration::from_secs(10 * 60),
            probe_default: Duration::from_millis(500),
            warm_ready: Duration::from_secs(6),
            discovery_max_age: DISCOVERY_MAX_AGE,
        }
    }
}

impl WarmTuning {
    /// A live spare answers the probe Ping within a few round trips.
    fn probe(&self, rtt: Option<Duration>) -> Duration {
        rtt.map_or(self.probe_default, |rtt| {
            (rtt * 4).clamp(Duration::from_millis(150), Duration::from_secs(1))
        })
    }

    /// A spare must stay usable for its whole life, so it is built only on a
    /// discovery that will still be current when the spare reaches `max_age`.
    /// The margin (one minute by default) covers the handshake before `built_at`.
    fn spare_discovery_age(&self) -> Duration {
        self.discovery_max_age
            .saturating_sub(self.max_age + self.max_age / 10)
    }

    /// Short lifetimes for loopback tests.
    #[cfg(test)]
    pub(super) fn scaled(max_age: Duration, discovery_max_age: Duration) -> Self {
        Self {
            max_age,
            discovery_max_age,
            ..Self::default()
        }
    }
}

impl MuseCore {
    pub(super) async fn open_call(
        &self,
        guard: &CallEndedGuard,
        requested_thread: &str,
    ) -> Result<(Admitted, ConnectTiming), BackendError> {
        let requested_at = tokio::time::Instant::now();
        let Some(mut spare) = guard.take().await else {
            info!(reason = "no_spare", "Muse wake connecting cold");
            return self.connect_cold(requested_thread).await;
        };
        let started = Instant::now();
        let generation = spare.generation;
        let stale = if !self.spare_is_current(generation).await? {
            Some("discovery_outdated")
        } else if spare.built_at.elapsed() >= self.tuning.max_age {
            Some("spare_expired")
        } else {
            None
        };
        if let Some(reason) = stale {
            info!(
                reason,
                age_ms = spare.built_at.elapsed().as_millis() as u64,
                "Muse wake connecting cold"
            );
            drop(spare);
            return self.connect_cold(requested_thread).await;
        }
        // Only retry before the first voice request. An old keepalive pong does
        // not prove that this socket can still carry a new call.
        let deadline = self.tuning.probe(spare.rtt);
        if !matches!(
            tokio::time::timeout(deadline, spare.probe()).await,
            Ok(Ok(()))
        ) {
            warn!("Muse spare failed its wake probe; reconnecting");
            drop(spare);
            self.invalidate(generation).await;
            return self.connect_cold(requested_thread).await;
        }
        let probe_ms = ms(started);
        let admission = Instant::now();
        let warm_age_ms = Some(spare.built_at.elapsed().as_millis() as u64);
        let call = admit_voice_call(
            spare.ws,
            spare.noise,
            &spare.node_id,
            requested_thread,
            generation,
            self.tuning.warm_ready,
        )
        .await;
        match call {
            Ok(call) => Ok((
                call,
                ConnectTiming {
                    path: if spare.built_at <= requested_at {
                        "warm"
                    } else {
                        "warming"
                    },
                    cached_discovery: true,
                    discovery_ms: 0,
                    handshake_ms: 0,
                    probe_ms,
                    admission_ms: ms(admission),
                    warm_age_ms,
                },
            )),
            Err(failure) => {
                if failure.stale_vm {
                    self.invalidate(generation).await;
                }
                Err(failure.error)
            }
        }
    }

    /// Cold path: discovery (cached when possible), handshake and admission. A
    /// cached VM that fails to connect is rediscovered once.
    async fn connect_cold(
        &self,
        requested_thread: &str,
    ) -> Result<(Admitted, ConnectTiming), BackendError> {
        let mut retried = false;
        loop {
            let started = Instant::now();
            let (discovered, cached) = self.discover(self.tuning.discovery_max_age).await?;
            let discovery_ms = ms(started);
            let handshake = Instant::now();
            let (ws, noise) = match self.connect(&discovered).await {
                Ok(pair) => pair,
                Err(failure) => {
                    if failure.stale_vm {
                        self.invalidate(discovered.generation).await;
                    }
                    if cached && !retried {
                        warn!(
                            err = %failure.error,
                            rediscover = failure.stale_vm,
                            "Cached Muse VM did not connect; retrying once"
                        );
                        retried = true;
                        continue;
                    }
                    return Err(failure.error);
                }
            };
            let handshake_ms = ms(handshake);
            let admission = Instant::now();
            let call = admit_voice_call(
                ws,
                noise,
                &discovered.key.node_id,
                requested_thread,
                discovered.generation,
                COLD_READY,
            )
            .await;
            let call = match call {
                Ok(call) => call,
                Err(failure) => {
                    if failure.stale_vm {
                        self.invalidate(discovered.generation).await;
                    }
                    return Err(failure.error);
                }
            };
            let timing = ConnectTiming {
                path: "cold",
                cached_discovery: cached,
                discovery_ms,
                handshake_ms,
                probe_ms: 0,
                admission_ms: ms(admission),
                warm_age_ms: None,
            };
            return Ok((call, timing));
        }
    }

    async fn build_spare(
        &self,
        discovered: Arc<Discovered>,
        cached: bool,
        discovery_ms: u64,
    ) -> Result<WarmTransport, BackendError> {
        let handshake = Instant::now();
        let (ws, noise) = match self.connect(&discovered).await {
            Ok(pair) => pair,
            Err(failure) => {
                if failure.stale_vm {
                    self.invalidate(discovered.generation).await;
                }
                return Err(failure.error);
            }
        };
        info!(
            cached_discovery = cached,
            discovery_ms,
            handshake_ms = ms(handshake),
            "Muse warm transport ready"
        );
        let now = tokio::time::Instant::now();
        Ok(WarmTransport {
            ws,
            noise,
            generation: discovered.generation,
            node_id: discovered.key.node_id.clone(),
            built_at: now,
            last_inbound: now,
            next_ping: now,
            ping_sent: None,
            rtt: None,
        })
    }
}

/// One handshaken Noise connection with no stream opened yet. Each call gets a
/// fresh one, the same per-call sequence as a cold connect, only earlier.
struct WarmTransport {
    ws: MuseWs,
    noise: NoiseSession,
    generation: u64,
    node_id: String,
    built_at: tokio::time::Instant,
    last_inbound: tokio::time::Instant,
    next_ping: tokio::time::Instant,
    ping_sent: Option<tokio::time::Instant>,
    rtt: Option<Duration>,
}

impl WarmTransport {
    async fn probe(&mut self) -> Result<()> {
        let tag = Uuid::new_v4();
        self.ws
            .send(Message::Ping(tag.as_bytes().to_vec().into()))
            .await?;
        while let Some(message) = self.ws.next().await {
            match message? {
                Message::Pong(data) if data.as_ref() == tag.as_bytes() => return Ok(()),
                Message::Ping(data) => self.ws.send(Message::Pong(data)).await?,
                Message::Binary(bytes) => {
                    self.noise.decrypt_frame(&bytes)?;
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
        bail!("Muse spare closed")
    }
}

enum WarmCmd {
    /// A wake wants the spare (or None). The warmer pauses until `CallEnded`,
    /// so Muse never sees a spare beside a live call.
    Take(oneshot::Sender<Option<WarmTransport>>),
    CallEnded,
    Shutdown,
}

pub(super) struct WarmHandle {
    cmds: mpsc::UnboundedSender<WarmCmd>,
    task: JoinHandle<()>,
}

/// Resumes the warmer when the call attempt that paused it is over, on every path.
pub(super) struct CallEndedGuard(Option<mpsc::UnboundedSender<WarmCmd>>);

impl Drop for CallEndedGuard {
    fn drop(&mut self) {
        if let Some(cmds) = self.0.take() {
            let _ = cmds.send(WarmCmd::CallEnded);
        }
    }
}

impl WarmHandle {
    pub(super) fn start(core: Arc<MuseCore>, standby: watch::Receiver<bool>) -> Self {
        let (cmds, rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(run_warmer(core, rx, standby));
        Self { cmds, task }
    }

    pub(super) async fn shutdown(self) {
        let _ = self.cmds.send(WarmCmd::Shutdown);
        let _ = self.task.await;
    }
}

impl CallEndedGuard {
    pub(super) fn new(warm: Option<&WarmHandle>) -> Self {
        Self(warm.map(|handle| handle.cmds.clone()))
    }

    async fn take(&self) -> Option<WarmTransport> {
        let (reply, spare) = oneshot::channel();
        self.0.as_ref()?.send(WarmCmd::Take(reply)).ok()?;
        spare.await.ok().flatten()
    }
}

fn build_backoff(failures: u32) -> Duration {
    Duration::from_secs(1u64 << failures.clamp(1, 8)).min(Duration::from_secs(300))
}

async fn close_spare(spare: WarmTransport, reason: &'static str) {
    info!(
        reason,
        age_ms = spare.built_at.elapsed().as_millis() as u64,
        "Muse warm transport dropped"
    );
    let mut ws = spare.ws;
    let _ = tokio::time::timeout(Duration::from_secs(1), ws.close(None)).await;
}

async fn next_spare_message(
    spare: &mut Option<WarmTransport>,
) -> Option<Result<Message, tokio_tungstenite::tungstenite::Error>> {
    match spare {
        Some(spare) => spare.ws.next().await,
        None => std::future::pending().await,
    }
}

async fn sleep_until_some(at: Option<tokio::time::Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// Keeps at most one spare while a satellite is connected and no call is live.
async fn run_warmer(
    core: Arc<MuseCore>,
    mut cmds: mpsc::UnboundedReceiver<WarmCmd>,
    mut standby: watch::Receiver<bool>,
) {
    let tuning = core.tuning;
    let mut spare: Option<WarmTransport> = None;
    let mut in_call = false;
    // Credentials need a re-pair; wait for a wake instead of retrying.
    let mut parked = false;
    let mut failures = 0u32;
    let mut retry_at = tokio::time::Instant::now();
    'worker: loop {
        let wanted = *standby.borrow_and_update() && !in_call && !parked;
        if !wanted && let Some(old) = spare.take() {
            close_spare(old, if in_call { "unclaimed" } else { "no_satellite" }).await;
        }
        if wanted && spare.is_none() && tokio::time::Instant::now() >= retry_at {
            // Let discovery finish even during shutdown: an in-flight token
            // rotation needs to persist the new pair before releasing its lock.
            let started = Instant::now();
            let discovery = core.discover(tuning.spare_discovery_age()).await;
            if !*standby.borrow() {
                continue;
            }
            let mut taker = None;
            let built = match discovery {
                Err(err) => Err(err),
                Ok((discovered, cached)) => {
                    let build = core.build_spare(discovered, cached, ms(started));
                    tokio::pin!(build);
                    loop {
                        tokio::select! {
                            built = &mut build => break built,
                            cmd = cmds.recv() => match cmd {
                                Some(WarmCmd::Take(reply)) => taker = Some(reply),
                                Some(WarmCmd::CallEnded) => taker = None,
                                Some(WarmCmd::Shutdown) | None => return,
                            },
                            changed = standby.changed() => {
                                if changed.is_err() { return; }
                                if !*standby.borrow() && taker.is_none() {
                                    continue 'worker;
                                }
                            }
                        }
                    }
                }
            };
            match built {
                Ok(transport) => {
                    retry_at = tokio::time::Instant::now();
                    spare = Some(transport);
                }
                Err(err) => {
                    failures = failures.saturating_add(1);
                    parked = matches!(err, BackendError::Auth(_));
                    retry_at = tokio::time::Instant::now() + build_backoff(failures);
                    warn!(%err, failures, parked, "Muse warm transport build failed");
                }
            }
            if let Some(reply) = taker {
                in_call = true;
                failures = 0;
                parked = false;
                if let Err(unclaimed) = reply.send(spare.take()) {
                    spare = unclaimed;
                }
            }
            continue;
        }

        let ping_at = spare.as_ref().map(|spare| spare.next_ping);
        let expires_at = spare.as_ref().map(|spare| spare.built_at + tuning.max_age);
        let mut retire: Option<&'static str> = None;
        tokio::select! {
            cmd = cmds.recv() => match cmd {
                Some(WarmCmd::Take(reply)) => {
                    in_call = true;
                    failures = 0;
                    parked = false;
                    if let Err(unclaimed) = reply.send(spare.take()) {
                        spare = unclaimed;
                    }
                }
                Some(WarmCmd::CallEnded) => in_call = false,
                Some(WarmCmd::Shutdown) | None => {
                    if let Some(old) = spare.take() {
                        close_spare(old, "shutdown").await;
                    }
                    return;
                }
            },
            changed = standby.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            () = tokio::time::sleep_until(retry_at), if wanted && spare.is_none() => {}
            () = sleep_until_some(ping_at) => {
                let now = tokio::time::Instant::now();
                if let Some(warm) = spare.as_mut() {
                    if now.duration_since(warm.last_inbound) > tuning.quiet_limit {
                        retire = Some("keepalive_timeout");
                    } else if send_live_message(&mut warm.ws, Message::Ping(Vec::new().into()))
                        .await
                        .is_err()
                    {
                        retire = Some("ping_failed");
                    } else {
                        warm.ping_sent.get_or_insert(now);
                        warm.next_ping = now + tuning.keepalive;
                    }
                }
            }
            () = sleep_until_some(expires_at) => {
                if let Some(old) = spare.take() {
                    close_spare(old, "max_age").await;
                }
                retry_at = tokio::time::Instant::now();
            }
            incoming = next_spare_message(&mut spare) => {
                let now = tokio::time::Instant::now();
                match (incoming, spare.as_mut()) {
                    (Some(Ok(message)), Some(warm)) => {
                        warm.last_inbound = now;
                        match message {
                            Message::Pong(_) => {
                                if let Some(sent) = warm.ping_sent.take() {
                                    let rtt = now.duration_since(sent);
                                    if warm.rtt.is_none() {
                                        info!(rtt_ms = rtt.as_millis() as u64, "Muse warm transport answered keepalive");
                                    }
                                    warm.rtt = Some(rtt);
                                }
                            }
                            Message::Ping(payload) => {
                                if send_live_message(&mut warm.ws, Message::Pong(payload)).await.is_err() {
                                    retire = Some("pong_failed");
                                }
                            }
                            // Decrypt to keep the Noise nonce in step; no stream is open.
                            Message::Binary(bytes) => {
                                if warm.noise.decrypt_frame(&bytes).is_err() {
                                    retire = Some("decrypt_failed");
                                }
                            }
                            Message::Close(_) => retire = Some("closed_by_server"),
                            _ => {}
                        }
                    }
                    _ => retire = Some("closed_by_server"),
                }
            }
        }
        if let Some(reason) = retire
            && let Some(old) = spare.take()
        {
            core.invalidate(old.generation).await;
            let lived = old.built_at.elapsed();
            close_spare(old, reason).await;
            if lived < SHORT_LIVED_SPARE {
                failures = failures.saturating_add(1);
                retry_at = tokio::time::Instant::now() + build_backoff(failures);
            } else {
                failures = 0;
                retry_at = tokio::time::Instant::now();
            }
        }
    }
}
