use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use base64::Engine;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{Mutex, mpsc};
use tokio::time::{sleep, timeout};

use super::Turn;
use super::bedroom::{self, Bedroom, Outcome, Reply};
use super::intent::{Action, Intent, Phrase, Target, Volume};
use crate::bridge::volume::{VolumeCommand, native_percent, volume_stream_command};
use crate::config::{AppConfig, GaomingConfig};

const READ_MS: u64 = 650;
const WRITE_MS: u64 = 1_250;
const MAX_LINE: u64 = 512 * 1024;
const HA_EXECUTOR_COMMAND: &str = r#""$HOME/Projects/mars/omarchy/scripts/ha-executor" stream"#;

pub(in crate::bridge) type Job<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Deserialize)]
pub(in crate::bridge) struct AsrReply {
    pub text: String,
    pub logprob: Option<f64>,
    pub no_speech: Option<f64>,
}

impl AsrReply {
    pub fn confident(&self) -> bool {
        self.logprob.is_none_or(|p| p >= -0.65) && self.no_speech.is_none_or(|p| p <= 0.5)
    }
}

pub(in crate::bridge) struct Execution {
    pub phrase: Phrase,
    pub result: &'static str,
    pub reply: Duration,
    pub verified: Duration,
}

impl Execution {
    fn new(start: Instant, reply: Duration, phrase: Phrase, result: &'static str) -> Self {
        Self {
            phrase,
            result,
            reply,
            verified: start.elapsed(),
        }
    }
}

pub(in crate::bridge) trait Services: Send + Sync {
    fn armed(&self) -> bool;
    fn asr_ready(&self) -> bool;
    fn decode(&self, pcm: Vec<u8>) -> Job<'_, Option<AsrReply>>;
    fn execute(&self, intent: Intent, turn: Arc<Turn>) -> Job<'_, Execution>;
    fn confirmation(&self, phrase: Phrase) -> Vec<u8>;
    fn record(&self, _timing: super::Timing) {}
}

pub(in crate::bridge) struct Worker {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Worker {
    pub(in crate::bridge) fn spawn(mut command: Command) -> Result<Self> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let input = child.stdin.take().context("worker stdin")?;
        let output = BufReader::new(child.stdout.take().context("worker stdout")?);
        Ok(Self {
            child,
            input,
            output,
        })
    }

    async fn reply(&mut self) -> Result<Value> {
        let mut line = Vec::new();
        (&mut self.output)
            .take(MAX_LINE)
            .read_until(b'\n', &mut line)
            .await?;
        ensure!(line.last() == Some(&b'\n'), "missing worker response");
        Ok(serde_json::from_slice(&line)?)
    }

    pub(in crate::bridge) async fn exchange(&mut self, request: Value) -> Result<Value> {
        let mut data = serde_json::to_vec(&request)?;
        ensure!(data.len() < MAX_LINE as usize, "worker request too large");
        data.push(b'\n');
        self.input.write_all(&data).await?;
        self.input.flush().await?;
        self.reply().await
    }
}

pub(in crate::bridge) struct GaomingRuntime {
    cfg: GaomingConfig,
    dot_host: String,
    asr: Mutex<Option<Worker>>,
    ha: Mutex<Option<Worker>>,
    volume: Mutex<Option<Worker>>,
    last_write: Mutex<Option<Instant>>,
    clips: HashMap<String, Vec<u8>>,
    timings: Option<mpsc::Sender<super::Timing>>,
}

impl GaomingRuntime {
    pub(in crate::bridge) fn start(config: &AppConfig) -> Option<Arc<dyn Services>> {
        let cfg = &config.gaoming;
        if !cfg.enabled {
            return None;
        }
        let clips = match load_clips(&cfg.runtime_dir) {
            Ok(clips) => clips,
            Err(_) => {
                tracing::warn!("Gaoming API disabled: confirmation PCM cache unavailable");
                return None;
            }
        };
        let mut runtime = Self::new(cfg, &config.deploy.ssh_host, clips);
        let (tx, rx) = mpsc::channel(32);
        runtime.timings = Some(tx);
        tokio::spawn(log_timings(cfg.runtime_dir.clone(), rx));
        let runtime = Arc::new(runtime);
        tokio::spawn(supervise_asr(Arc::downgrade(&runtime)));
        tokio::spawn(supervise_controls(Arc::downgrade(&runtime)));
        Some(runtime)
    }

    fn new(cfg: &GaomingConfig, dot_host: &str, clips: HashMap<String, Vec<u8>>) -> Self {
        Self {
            cfg: cfg.clone(),
            dot_host: dot_host.to_owned(),
            asr: Mutex::new(None),
            ha: Mutex::new(None),
            volume: Mutex::new(None),
            last_write: Mutex::new(None),
            clips,
            timings: None,
        }
    }

    #[cfg(test)]
    pub(in crate::bridge) async fn test_asr_and_pcm(
        cfg: &GaomingConfig,
    ) -> (Self, tempfile::TempDir) {
        const MOCK: &str = r#"
import json
import sys

for line in sys.stdin:
    frame = json.loads(line)
    if "request" in frame:
        req = frame["request"]
        assert req["requested_by"] == "mingdot-bridge"
        if req["target"] == "Bedroom Home X":
            assert "api_version" not in req
            assert req["action"] in ("read_state", "media_pause")
            assert bool(frame.get("write")) == (req["action"] == "media_pause")
            after = {"state":"paused","volume_pct":30,"media_title":"private test metadata"}
        else:
            assert req["target"] == "Office Light"
            assert bool(frame.get("write")) == (req["action"] == "turn_off")
            after = {"state":"off"}
        response = {"request_id":req["request_id"],"target":req["target"],"status":"done",
                    "entities":[{"entity_id":"mock.device","status":"done","after":after}]}
        if req["target"] == "Bedroom Home X":
            response.update(api_version=1, before="playing", after="paused")
    else:
        assert frame in ({"action":"read"}, {"action":"set","value":21})
        response = {"percent":20}
    print(json.dumps(response), flush=True)
"#;
        let dir = tempfile::tempdir().unwrap();
        let mut test_cfg = cfg.clone();
        test_cfg.runtime_dir = dir.path().into();
        std::fs::write(dir.path().join("enabled"), []).unwrap();
        let runtime = Self::new(&test_cfg, "", load_clips(&cfg.runtime_dir).unwrap());
        runtime.warm_asr().await;
        assert!(runtime.asr_ready(), "offline worker did not prewarm");
        for slot in [&runtime.ha, &runtime.volume] {
            let mut command = Command::new(&cfg.python);
            command.args(["-I", "-u", "-c", MOCK]);
            *slot.lock().await = Some(Worker::spawn(command).unwrap());
        }
        (runtime, dir)
    }

    async fn request_ha(&self, intent: Intent, turn: Option<&Turn>) -> Option<HaResponse> {
        let writing = intent.writes();
        let Intent::Ha(target, action, brightness) = intent else {
            return None;
        };
        self.request_executor(
            target.name(),
            action,
            brightness.map(|n| json!({"brightness_pct":n})),
            writing,
            turn,
        )
        .await
    }

    async fn request_bedroom(
        &self,
        intent: &Bedroom,
        turn: Option<&Turn>,
    ) -> Option<bedroom::Response> {
        let (action, params) = intent.wire();
        self.request_executor(bedroom::TARGET, action, params, intent.writes(), turn)
            .await
    }

    async fn request_executor<R: DeserializeOwned>(
        &self,
        target: &str,
        action: impl Serialize,
        params: Option<Value>,
        writing: bool,
        turn: Option<&Turn>,
    ) -> Option<R> {
        let id = uuid::Uuid::new_v4().to_string();
        let mut req = json!({"request_id":id,"target":target,"action":action,"requested_by":"mingdot-bridge"});
        if let Some(params) = params {
            req["params"] = params;
        }
        let mut frame = json!({"request":req});
        if writing {
            frame["write"] = json!(true);
        }
        let mut slot = self.ha.try_lock().ok()?;
        if writing && (!self.armed() || !turn.is_some_and(Turn::may_dispatch)) {
            return None;
        }
        if !writing && slot.is_none() && turn.is_none() {
            *slot = self.spawn_ha();
        }
        let stream = slot.as_mut()?;
        let budget = Duration::from_millis(if writing { WRITE_MS } else { READ_MS });
        let response = timeout(budget, stream.exchange(frame)).await;
        let parsed = response
            .ok()
            .and_then(Result::ok)
            .filter(|response| response["request_id"] == id && response["target"] == target)
            .and_then(|response| serde_json::from_value(response).ok());
        if parsed.is_none() {
            slot.take();
        }
        parsed
    }

    fn spawn_ha(&self) -> Option<Worker> {
        if self.cfg.ha_ssh_host.is_empty() {
            return None;
        }
        Worker::spawn(ha_ssh_command(&self.cfg.ha_ssh_host)).ok()
    }

    async fn warm_ha(&self) {
        let Ok(mut slot) = self.ha.try_lock() else {
            return;
        };
        if slot
            .as_mut()
            .is_some_and(|w| matches!(w.child.try_wait(), Ok(None)))
        {
            return;
        }
        slot.take();
        let Some(mut worker) = self.spawn_ha() else {
            return;
        };
        let id = uuid::Uuid::new_v4().to_string();
        let frame = json!({"request":{"request_id":id,"action":"read_state","target":"Office Light","requested_by":"mingdot-bridge"}});
        if let Ok(Ok(result)) = timeout(Duration::from_secs(3), worker.exchange(frame)).await
            && result["request_id"] == id
            && result["status"] == "done"
        {
            *slot = Some(worker);
        }
    }

    async fn warm_asr(&self) {
        {
            let Ok(mut slot) = self.asr.try_lock() else {
                return;
            };
            if slot
                .as_mut()
                .is_some_and(|w| matches!(w.child.try_wait(), Ok(None)))
            {
                return;
            }
            slot.take();
        }
        let mut command = Command::new(&self.cfg.python);
        command
            .args(["-I", "-u", "-c", include_str!("asr.py")])
            .arg(&self.cfg.model_dir)
            .env("HF_HUB_OFFLINE", "1")
            .env("TRANSFORMERS_OFFLINE", "1");
        let Ok(mut worker) = Worker::spawn(command) else {
            return;
        };
        if let Ok(Ok(reply)) = timeout(Duration::from_secs(20), worker.reply()).await
            && reply["ready"] == true
        {
            *self.asr.lock().await = Some(worker);
            tracing::info!("Gaoming API offline ASR warmed");
        }
    }

    async fn warm_volume(&self) {
        let Ok(mut slot) = self.volume.try_lock() else {
            return;
        };
        if slot
            .as_mut()
            .is_some_and(|w| matches!(w.child.try_wait(), Ok(None)))
        {
            return;
        }
        slot.take();
        if self.dot_host.is_empty() {
            return;
        }
        if let Ok(mut worker) = Worker::spawn(volume_stream_command(&self.dot_host))
            && let Ok(Ok(reply)) = timeout(
                Duration::from_secs(3),
                worker.exchange(json!({"action":"read"})),
            )
            .await
            && reply["percent"].as_u64().is_some_and(|value| value <= 100)
        {
            *slot = Some(worker);
        }
    }

    async fn request_volume(&self, command: VolumeCommand, turn: Option<&Turn>) -> Option<u8> {
        let mut slot = self.volume.try_lock().ok()?;
        let (message, writing) = match command {
            VolumeCommand::Read => (json!({"action":"read"}), false),
            VolumeCommand::Set(value) => (json!({"action":"set", "value":value}), true),
            VolumeCommand::Step(value) => (json!({"action":"step", "value":value}), true),
        };
        if writing && (!self.armed() || !turn.is_some_and(Turn::may_dispatch)) {
            return None;
        }
        if slot.is_none() && turn.is_none() {
            *slot = Worker::spawn(volume_stream_command(&self.dot_host)).ok();
        }
        let worker = slot.as_mut()?;
        let budget = Duration::from_millis(if writing { WRITE_MS } else { READ_MS });
        let number = timeout(budget, worker.exchange(message))
            .await
            .ok()
            .and_then(Result::ok)
            .and_then(|reply| reply["percent"].as_u64())
            .filter(|value| *value <= 100)
            .map(|n| n as u8);
        if number.is_none() {
            slot.take();
        }
        number.filter(|&n| match command {
            VolumeCommand::Set(requested) => native_percent(requested) == n,
            _ => native_percent(n) == n,
        })
    }

    async fn bedroom_execution(&self, intent: &Bedroom, turn: &Turn, start: Instant) -> Execution {
        let response = self.request_bedroom(intent, Some(turn)).await;
        let replied = start.elapsed();
        let outcome = bedroom::result(intent, response, || async {
            self.request_bedroom(&Bedroom::Read(bedroom::Question::Playback), None)
                .await
        })
        .await;
        let (phrase, result) = match outcome {
            Outcome::Confirmed(reply) => (Phrase::Bedroom(reply), "verified"),
            Outcome::Uncertain(Some(reply)) => {
                (Phrase::BedroomUncertain(reply), "uncertain_state_reported")
            }
            Outcome::Uncertain(None) => (Phrase::Failure, "uncertain"),
            Outcome::AnnouncementAccepted => (Phrase::Silent, "announcement_accepted"),
            Outcome::AnnounceUnavailable => (
                Phrase::Bedroom(Reply::Clip("bedroom_announcement_unavailable")),
                "announcement_unavailable",
            ),
            Outcome::Failed => (Phrase::Failure, "failed"),
        };
        Execution::new(start, replied, phrase, result)
    }

    async fn ha_execution(
        &self,
        target: Target,
        action: Action,
        brightness: Option<u8>,
        turn: &Turn,
        start: Instant,
    ) -> Execution {
        let intent = Intent::Ha(target, action, brightness);
        let response = self.request_ha(intent, Some(turn)).await;
        let reply_at = start.elapsed();
        ha_result(
            target,
            action,
            brightness,
            response,
            || async {
                self.request_ha(Intent::Ha(target, Action::ReadState, None), None)
                    .await
            },
            start,
            reply_at,
        )
        .await
    }
}

fn ha_ssh_command(host: &str) -> Command {
    let mut command = Command::new("ssh");
    command.args([
        "-T",
        "-o",
        "BatchMode=yes",
        "-o",
        "StrictHostKeyChecking=yes",
        "-o",
        "ConnectTimeout=2",
        "-o",
        "ClearAllForwardings=yes",
        "-o",
        "ServerAliveInterval=5",
        "-o",
        "ServerAliveCountMax=2",
        "--",
        host,
        HA_EXECUTOR_COMMAND,
    ]);
    command
}

async fn supervise_asr(weak: Weak<GaomingRuntime>) {
    while let Some(runtime) = weak.upgrade() {
        runtime.warm_asr().await;
        drop(runtime);
        sleep(Duration::from_secs(3)).await;
    }
}

async fn supervise_controls(weak: Weak<GaomingRuntime>) {
    while let Some(runtime) = weak.upgrade() {
        runtime.warm_ha().await;
        runtime.warm_volume().await;
        drop(runtime);
        sleep(Duration::from_secs(3)).await;
    }
}

impl Services for GaomingRuntime {
    fn armed(&self) -> bool {
        self.cfg.runtime_dir.join("enabled").is_file()
    }

    fn asr_ready(&self) -> bool {
        self.asr.try_lock().is_ok_and(|slot| slot.is_some())
    }

    fn decode(&self, pcm: Vec<u8>) -> Job<'_, Option<AsrReply>> {
        Box::pin(async move {
            let mut slot = self.asr.try_lock().ok()?;
            let worker = slot.as_mut()?;
            let frame = json!({"pcm":base64::engine::general_purpose::STANDARD.encode(pcm)});
            let parsed = timeout(Duration::from_millis(450), worker.exchange(frame))
                .await
                .ok()
                .and_then(Result::ok)
                .and_then(|r| serde_json::from_value(r).ok());
            if parsed.is_none() {
                slot.take();
            }
            parsed
        })
    }

    fn execute(&self, intent: Intent, turn: Arc<Turn>) -> Job<'_, Execution> {
        Box::pin(async move {
            let start = Instant::now();
            if !self.armed() || !turn.may_dispatch() {
                return Execution::new(start, Duration::ZERO, Phrase::Failure, "cancelled");
            }
            if intent.writes() {
                let mut last = self.last_write.lock().await;
                if last.is_some_and(|at| at.elapsed() < Duration::from_secs(1)) {
                    return Execution::new(start, Duration::ZERO, Phrase::Failure, "rate_limited");
                }
                *last = Some(Instant::now());
            }
            match intent {
                Intent::Ha(target, action, n) => {
                    self.ha_execution(target, action, n, &turn, start).await
                }
                Intent::Bedroom(intent) => self.bedroom_execution(&intent, &turn, start).await,
                Intent::Volume(action) => {
                    if !self.armed() || !turn.may_dispatch() {
                        return Execution::new(start, Duration::ZERO, Phrase::Failure, "cancelled");
                    }
                    let command = match action {
                        Volume::Read => VolumeCommand::Read,
                        Volume::Set(n) => VolumeCommand::Set(n),
                        Volume::Step(n) => VolumeCommand::Step(n),
                    };
                    let result = self.request_volume(command, Some(&turn)).await;
                    let replied = start.elapsed();
                    if let Some(n) = result {
                        return Execution::new(start, replied, Phrase::Volume(n), "verified");
                    }
                    if intent.writes() {
                        let verify = self.request_volume(VolumeCommand::Read, None).await;
                        if let (Volume::Set(requested), Some(actual)) = (action, verify)
                            && actual == native_percent(requested)
                        {
                            return Execution::new(
                                start,
                                replied,
                                Phrase::Volume(actual),
                                "read_verified",
                            );
                        }
                        return Execution::new(start, replied, Phrase::Failure, "uncertain");
                    }
                    Execution::new(start, replied, Phrase::Failure, "failed")
                }
            }
        })
    }

    fn confirmation(&self, phrase: Phrase) -> Vec<u8> {
        phrase
            .clips()
            .iter()
            .flat_map(|name| self.clips[name].iter().copied())
            .collect()
    }
    fn record(&self, timing: super::Timing) {
        if let Some(tx) = &self.timings {
            let _ = tx.try_send(timing);
        }
    }
}

async fn log_timings(directory: PathBuf, mut rx: mpsc::Receiver<super::Timing>) {
    let path = directory.join("timings.jsonl");
    let previous = directory.join("timings.previous.jsonl");
    while let Some(timing) = rx.recv().await {
        if tokio::fs::metadata(&path)
            .await
            .is_ok_and(|meta| meta.len() >= 256 * 1024)
            && tokio::fs::rename(&path, &previous).await.is_err()
        {
            continue;
        }
        let Ok(mut data) = serde_json::to_vec(&timing) else {
            continue;
        };
        data.push(b'\n');
        let mut options = tokio::fs::OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        options.mode(0o600);
        if let Ok(mut file) = options.open(&path).await {
            let _ = file.write_all(&data).await;
        }
    }
}

fn load_clips(root: &Path) -> Result<HashMap<String, Vec<u8>>> {
    let root: PathBuf = root.join("pcm-v2");
    let names = Target::ALL
        .map(Target::clip)
        .into_iter()
        .chain([
            "on",
            "off",
            "mixed",
            "brightness",
            "volume",
            "percent",
            "failure",
            "partial",
        ])
        .chain(bedroom::CLIPS.iter().copied())
        .map(str::to_owned)
        .chain((0..=100).map(|n| n.to_string()));
    names
        .map(|name| {
            let file = root.join(format!("{name}.pcm"));
            let bytes = std::fs::read(file)?;
            ensure!(
                !bytes.is_empty() && bytes.len().is_multiple_of(2) && bytes.len() <= 96_000,
                "invalid confirmation clip"
            );
            Ok((name, bytes))
        })
        .collect()
}

#[derive(Deserialize)]
struct HaResponse {
    status: String,
    #[serde(default)]
    entities: Vec<HaEntity>,
}

#[derive(Deserialize)]
struct HaEntity {
    entity_id: String,
    status: String,
    after: Option<EntityState>,
}

#[derive(Deserialize)]
struct EntityState {
    state: String,
    brightness_pct: Option<u8>,
}

fn complete(response: &HaResponse, target: Target) -> bool {
    response.status == "done"
        && response.entities.len() == target.count()
        && (target.count() == 1 || response.entities[0].entity_id != response.entities[1].entity_id)
        && response.entities.iter().all(|entity| {
            entity.status == "done"
                && entity
                    .after
                    .as_ref()
                    .is_some_and(|after| matches!(after.state.as_str(), "on" | "off"))
        })
}

fn requested(after: &EntityState, action: Action, n: Option<u8>) -> bool {
    match action {
        Action::ReadState => true,
        Action::TurnOn => after.state == "on",
        Action::TurnOff => after.state == "off",
        Action::SetBrightness if n == Some(0) => after.state == "off",
        Action::SetBrightness => {
            after.state == "on"
                && after
                    .brightness_pct
                    .zip(n)
                    .is_some_and(|(a, b)| a.abs_diff(b) <= 1)
        }
    }
}

async fn ha_result(
    target: Target,
    action: Action,
    n: Option<u8>,
    response: Option<HaResponse>,
    verify: impl AsyncFnOnce() -> Option<HaResponse>,
    start: Instant,
    reply: Duration,
) -> Execution {
    let settled = |response: &HaResponse| {
        complete(response, target)
            && response
                .entities
                .iter()
                .all(|entity| requested(entity.after.as_ref().unwrap(), action, n))
    };
    let write = action != Action::ReadState;
    let known_partial = target.count() > 1
        && response.as_ref().is_some_and(|r| {
            let count = r
                .entities
                .iter()
                .filter(|entity| {
                    entity.status == "done"
                        && entity
                            .after
                            .as_ref()
                            .is_some_and(|state| requested(state, action, n))
                })
                .count();
            count > 0 && count < target.count()
        });
    let direct = response.filter(settled);
    let (result, verified) = match direct {
        Some(response) => ("verified", Some(response)),
        None if write => (
            "read_verified",
            verify().await.filter(|r| complete(r, target)),
        ),
        None => return Execution::new(start, reply, Phrase::Failure, "failed"),
    };
    if let Some(response) = verified {
        let mut states = response
            .entities
            .iter()
            .map(|entity| entity.after.as_ref().unwrap());
        let first = states.next().unwrap();
        let rest: Vec<_> = states.collect();
        if write
            && (!requested(first, action, n)
                || rest.iter().any(|state| !requested(state, action, n)))
        {
            let partial = target.count() > 1
                && (requested(first, action, n)
                    || rest.iter().any(|state| requested(state, action, n)));
            return Execution::new(
                start,
                reply,
                if partial {
                    Phrase::Partial
                } else {
                    Phrase::Failure
                },
                if partial { "partial" } else { "uncertain" },
            );
        }
        let spoken = if !rest.iter().all(|state| state.state == first.state) {
            Phrase::Ha(target, "mixed")
        } else if action == Action::SetBrightness && first.state == "on" {
            let Some(pct) = first.brightness_pct else {
                return Execution::new(start, reply, Phrase::Failure, "uncertain");
            };
            if rest.iter().any(|state| state.brightness_pct != Some(pct)) {
                Phrase::Partial
            } else {
                Phrase::Brightness(target, pct)
            }
        } else {
            Phrase::Ha(target, if first.state == "on" { "on" } else { "off" })
        };
        return Execution::new(start, reply, spoken, result);
    }
    if known_partial {
        return Execution::new(start, reply, Phrase::Partial, "partial");
    }
    Execution::new(start, reply, Phrase::Failure, "uncertain")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Exercise the production parser and receipt validation with an
    /// in-memory state. No worker is constructed and no command is sent.
    #[tokio::test]
    async fn show_ha_read_and_dry_run_write() {
        for (utterance, write, expected) in [
            ("is office light on", false, "off"),
            ("turn on office light", true, "on"),
        ] {
            let parsed = super::super::intent::parse(utterance, None).unwrap();
            assert_eq!(parsed.writes(), write);
            let Intent::Ha(target, action, value) = parsed else {
                panic!("not HA")
            };
            let fixture = HaResponse {
                status: "done".into(),
                entities: vec![HaEntity {
                    status: "done".into(),
                    entity_id: "fixture".into(),
                    after: Some(EntityState {
                        state: expected.into(),
                        brightness_pct: None,
                    }),
                }],
            };
            let result = ha_result(
                target,
                action,
                value,
                Some(fixture),
                async || panic!("unexpected readback"),
                Instant::now(),
                Duration::ZERO,
            )
            .await;
            assert_eq!(result.result, "verified");
            assert_eq!(result.phrase, Phrase::Ha(target, expected));
        }
    }

    #[test]
    fn ha_ssh_uses_only_the_canonical_mars_stream() {
        let command = ha_ssh_command("executor-test");
        let command = command.as_std();
        assert_eq!(command.get_program(), "ssh");
        let args: Vec<_> = command.get_args().collect();
        assert!(args.ends_with(&[
            std::ffi::OsStr::new("--"),
            std::ffi::OsStr::new("executor-test"),
            std::ffi::OsStr::new(r#""$HOME/Projects/mars/omarchy/scripts/ha-executor" stream"#),
        ]));
        assert_eq!(
            args.iter()
                .filter(|arg| arg.to_string_lossy().contains("ha-executor"))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn bedroom_requests_use_the_v1_executor_contract_without_reissuing() {
        const MOCK: &str = r#"
import json
import sys
from itertools import zip_longest

expected = [
    ("read_state",None), ("set_volume",{"volume_pct":30}),
    ("volume_up",None), ("volume_down",None),
    ("media_pause",None), ("media_play",None), ("media_stop",None),
    ("set_mute",{"muted":True}), ("set_mute",{"muted":False}),
    ("announce",{"text":"Dinner at Seven"}), ("media_play",None), ("read_state",None),
    ("read_state",None),
]
for i, (line, want) in enumerate(zip_longest(sys.stdin, expected)):
    assert line and want, "unexpected number of requests"
    frame = json.loads(line)
    req = frame["request"]
    action, params = want
    writing = action != "read_state"
    assert req["target"] == "Bedroom Home X" and req["requested_by"] == "mingdot-bridge"
    assert req["action"] == action and req.get("params") == params and "api_version" not in req
    assert bool(frame.get("write")) == writing
    if params is None:
        assert "params" not in req
    status = "accepted" if action == "announce" else "unverified" if i == 10 else "done"
    answer = {"api_version":1,"request_id":req["request_id"],"target":req["target"],"status":status,
              "before":"summary","after":"summary",
              "entities":[{"entity_id":"mock.bedroom","status":status,"after":{"state":"playing","volume_pct":30}}]}
    if i == 12:
        answer["request_id"] = "mismatched-id"
    print(json.dumps(answer), flush=True)
"#;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("enabled"), []).unwrap();
        let config = GaomingConfig {
            runtime_dir: dir.path().to_owned(),
            ..Default::default()
        };
        let runtime = GaomingRuntime::new(&config, "", HashMap::new());
        let mut cmd = Command::new("python3");
        cmd.args(["-I", "-u", "-c", MOCK]);
        *runtime.ha.lock().await = Worker::spawn(cmd).ok();
        let parse = |words| match super::super::parse(words, None) {
            Some(Intent::Bedroom(intent)) => intent,
            _ => panic!("invalid fixture"),
        };
        let turn = Turn::default();
        for words in [
            "what is the bedroom speaker volume",
            "set bedroom speaker volume to 30%",
            "bedroom speaker volume up",
            "bedroom speaker volume down",
            "pause bedroom speaker",
            "play bedroom speaker",
            "stop bedroom speaker",
            "mute bedroom speaker",
            "unmute bedroom speaker",
            "announce upstairs Dinner at Seven",
        ] {
            assert!(
                runtime
                    .request_bedroom(&parse(words), Some(&turn))
                    .await
                    .is_some()
            );
        }
        let result = runtime
            .bedroom_execution(&parse("play bedroom speaker"), &turn, Instant::now())
            .await;
        assert_eq!(result.result, "uncertain_state_reported");
        assert_eq!(
            result.phrase,
            Phrase::BedroomUncertain(Reply::Clip("bedroom_playing"))
        );
        assert!(
            runtime
                .request_bedroom(&parse("what's playing upstairs"), Some(&turn))
                .await
                .is_none()
        );
    }

    fn group(status: &str, rows: [(&str, &str); 2]) -> HaResponse {
        serde_json::from_value(json!({
            "request_id":"test","target":"kitchen lights","status":status,
            "entities":[
                {"entity_id":"first","status":rows[0].0,"after":{"state":rows[0].1}},
                {"entity_id":"second","status":rows[1].0,"after":{"state":rows[1].1}},
            ]
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn partial_noop_mixed_and_uncertain_have_one_read_and_no_retry() {
        use std::cell::Cell;
        for (response, after, expected, label, reads) in [
            (
                Some(group("done", [("done", "off"), ("done", "off")])),
                None,
                Phrase::Ha(Target::KitchenGroup, "off"),
                "verified",
                0,
            ),
            (
                Some(group("unverified", [("done", "off"), ("unverified", "on")])),
                Some(group("done", [("done", "off"), ("done", "on")])),
                Phrase::Partial,
                "partial",
                1,
            ),
            (
                Some(group("noop", [("noop", "off"), ("noop", "off")])),
                Some(group("done", [("done", "off"), ("done", "off")])),
                Phrase::Ha(Target::KitchenGroup, "off"),
                "read_verified",
                1,
            ),
            (
                Some(group("done", [("noop", "off"), ("done", "off")])),
                Some(group("done", [("done", "off"), ("done", "off")])),
                Phrase::Ha(Target::KitchenGroup, "off"),
                "read_verified",
                1,
            ),
            (None, None, Phrase::Failure, "uncertain", 1),
            (
                Some(group("refused", [("skipped", "on"), ("skipped", "on")])),
                Some(group("done", [("done", "on"), ("done", "on")])),
                Phrase::Failure,
                "uncertain",
                1,
            ),
        ] {
            let count = Cell::new(0);
            let result = ha_result(
                Target::KitchenGroup,
                Action::TurnOff,
                None,
                response,
                async || {
                    count.set(count.get() + 1);
                    after
                },
                Instant::now(),
                Duration::ZERO,
            )
            .await;
            assert_eq!(
                (result.phrase, result.result, count.get()),
                (expected, label, reads)
            );
        }
    }

    #[tokio::test]
    async fn removed_arming_file_refuses_write() {
        let dir = tempfile::tempdir().unwrap();
        let config = GaomingConfig {
            runtime_dir: dir.path().to_owned(),
            ..Default::default()
        };
        let runtime = GaomingRuntime::new(&config, "unused", HashMap::new());
        let path = dir.path().join("enabled");
        std::fs::write(&path, []).unwrap();
        assert!(runtime.armed());
        std::fs::remove_file(path).unwrap();
        let result = runtime
            .execute(
                Intent::Ha(Target::Office, Action::TurnOff, None),
                Arc::new(Turn::default()),
            )
            .await;
        assert_eq!(result.result, "cancelled");
    }
}
