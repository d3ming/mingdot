use super::*;
use crate::bridge::gaoming::Worker;
use crate::bridge::volume::{VolumeCommand, native_percent, volume_stream_command};
use crate::config::{LocalDeviceKind, resolve_secret};
use crate::protocol::{DeviceVolumeAction, DeviceVolumeStatus as Status, NativeVolume};
use serde_json::json;
use std::path::Path;

const SHOW_BUDGET: Duration = Duration::from_millis(750);
const DOT_BUDGET: Duration = Duration::from_millis(1_300);
const NATIVE_STEPS: u8 = 30;

#[derive(Clone)]
pub(in crate::bridge::server) struct EnrolledDevice {
    id: String,
    label: String,
    kind: LocalDeviceKind,
    token: String,
}

impl EnrolledDevice {
    pub(in crate::bridge::server) fn load(
        config: &AppConfig,
        shared_token: &str,
        dotenv: Option<&Path>,
    ) -> Result<Vec<Self>> {
        let mut enrolled: Vec<Self> = Vec::new();
        for (id, profile) in &config.bridge.local_devices {
            anyhow::ensure!(
                !id.is_empty() && !profile.label.trim().is_empty(),
                "local device enrollment needs an ID and label"
            );
            anyhow::ensure!(
                profile.kind != LocalDeviceKind::Dot
                    || (!config.deploy.ssh_host.trim().is_empty()
                        && !enrolled
                            .iter()
                            .any(|item| item.kind == LocalDeviceKind::Dot)),
                "only one local Dot can use the configured deployment destination"
            );
            let token = resolve_secret(&profile.auth_token_env, dotenv)?;
            anyhow::ensure!(
                token != shared_token && !enrolled.iter().any(|item| item.token == token),
                "local device bearer must be distinct"
            );
            enrolled.push(Self {
                id: id.clone(),
                label: profile.label.clone(),
                kind: profile.kind,
                token,
            });
        }
        Ok(enrolled)
    }

    pub(in crate::bridge::server) fn authenticates(&self, auth: Option<&str>) -> bool {
        verify_bearer_header(auth, &self.token)
    }

    pub(in crate::bridge::server) fn matches(&self, id: &str) -> bool {
        self.id == id
    }

    pub(in crate::bridge::server) fn kind(&self) -> LocalDeviceKind {
        self.kind
    }
}

/// In-process proof of origin, issued solely for a currently admitted call.
#[derive(Clone)]
pub struct VoiceOrigin {
    device_id: String,
    label: String,
    kind: LocalDeviceKind,
    turn_id: u64,
    connection_generation: u64,
    active: Arc<AtomicBool>,
    volume_supported: bool,
}

impl VoiceOrigin {
    pub(super) fn bind(
        profile: &EnrolledDevice,
        turn_id: u64,
        connection_generation: u64,
        active: Arc<AtomicBool>,
    ) -> Self {
        Self {
            device_id: profile.id.clone(),
            label: profile.label.clone(),
            kind: profile.kind,
            turn_id,
            connection_generation,
            active,
            volume_supported: false,
        }
    }

    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn turn_id(&self) -> u64 {
        self.turn_id
    }

    pub fn connection_generation(&self) -> u64 {
        self.connection_generation
    }

    pub fn volume_supported(&self) -> bool {
        self.volume_supported
    }

    /// No enrolled device has established acoustic and upstream barge-in.
    pub fn terse_responses(&self) -> bool {
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceVolumeReceipt {
    pub status: Status,
    pub before: Option<NativeVolume>,
    pub after: Option<NativeVolume>,
}

impl DeviceVolumeReceipt {
    fn status(status: Status) -> Self {
        Self {
            status,
            before: None,
            after: None,
        }
    }
}

pub(super) struct PendingVolume {
    owner: u64,
    call_id: u64,
    request_id: u64,
    response: Option<oneshot::Sender<DeviceVolumeReceipt>>,
}

#[derive(Clone)]
pub struct DeviceControl {
    state: Arc<Mutex<BridgeState>>,
    dot_host: String,
}

impl DeviceControl {
    pub(in crate::bridge::server) fn new(state: Arc<Mutex<BridgeState>>, dot_host: String) -> Self {
        Self { state, dot_host }
    }

    /// The caller must already have the locally admitted call ID, never infer it from recency.
    pub async fn origin(&self, call_id: u64) -> Option<VoiceOrigin> {
        let state = self.state.lock().await;
        let call = state.call.as_ref().filter(|call| call.id == call_id)?;
        Self::active_origin(&state, call)
    }

    /// Only for authenticated in-process tool dispatch. A remote call ID
    /// is correlation, never authorization. Never fall back to the last call.
    pub async fn origin_for_muse_call(&self, id: &str) -> Option<VoiceOrigin> {
        let state = self.state.lock().await;
        let call = state.call.as_ref().filter(|call| {
            !id.trim().is_empty()
                && call.kind == crate::config::BackendKind::MuseGadgetCall
                && call.muse_call_id.as_deref() == Some(id)
        })?;
        Self::active_origin(&state, call)
    }

    fn active_origin(state: &BridgeState, call: &Call) -> Option<VoiceOrigin> {
        if !call.active.load(Ordering::Acquire) || !matches!(call.phase, CallPhase::Active { .. }) {
            return None;
        }
        let mut origin = call.origin.clone()?;
        let client = state.clients.get(&call.owner)?;
        origin.volume_supported = match origin.kind {
            LocalDeviceKind::Dot => true,
            // A synthetic verifier owns no hardware.
            LocalDeviceKind::TestClient => false,
            LocalDeviceKind::EchoShow => {
                client.device_volume
                    && call
                        .reply_cancelled
                        .as_ref()
                        .is_some_and(|fence| !fence.load(Ordering::Acquire))
            }
        };
        Some(origin)
    }

    /// Dispatch only to the current call's source device. Request IDs must increase within a call.
    pub async fn volume(
        &self,
        origin: &VoiceOrigin,
        request_id: u64,
        action: DeviceVolumeAction,
        value: Option<i16>,
    ) -> DeviceVolumeReceipt {
        let Some(command) = TypedVolume::from_wire(action, value) else {
            return DeviceVolumeReceipt::status(Status::Failed);
        };
        let mut state = self.state.lock().await;
        let Ok(_serial) = state.volume_serial.clone().try_lock_owned() else {
            return DeviceVolumeReceipt::status(Status::Failed);
        };
        let Some(call) = state
            .call
            .as_mut()
            .filter(|call| call.matches_origin(origin))
        else {
            return DeviceVolumeReceipt::status(Status::Superseded);
        };
        if call
            .last_volume_request
            .is_some_and(|previous| request_id <= previous)
        {
            return DeviceVolumeReceipt::status(Status::Superseded);
        }
        call.last_volume_request = Some(request_id);
        drop(state);
        let dispatched_at = Instant::now();
        let receipt = match origin.kind {
            LocalDeviceKind::TestClient => DeviceVolumeReceipt::status(Status::Unsupported),
            LocalDeviceKind::EchoShow => self.show_volume(origin, command).await,
            LocalDeviceKind::Dot => {
                let worker = self.state.lock().await.dot_volume_worker.clone();
                let active = origin.active.clone();
                let host = Arc::<str>::from(self.dot_host.as_str());
                dot_volume(&origin.active, command, move |action| {
                    let worker = worker.clone();
                    let active = active.clone();
                    let host = host.clone();
                    async move {
                        let mut slot = worker.lock().await;
                        dot_exchange(&mut slot, &host, action, &active).await
                    }
                })
                .await
            }
        };
        let mut state = self.state.lock().await;
        if state
            .pending_volume
            .as_ref()
            .is_some_and(|pending| pending.call_id == origin.turn_id)
        {
            state.pending_volume.take();
        }
        // A native receipt for work already dispatched remains truthful if a call ends afterward.
        info!(device_class = ?origin.kind, action = ?action, status = ?receipt.status,
            elapsed_us = dispatched_at.elapsed().as_micros(), "Call-bound native volume");
        receipt
    }

    async fn show_volume(&self, origin: &VoiceOrigin, command: TypedVolume) -> DeviceVolumeReceipt {
        let reply = self.show_exchange(origin, command).await;
        let receipt = verify_show(command, reply);
        if receipt.status != Status::Uncertain || command == TypedVolume::Read {
            return receipt;
        }
        let read = verify_show(
            TypedVolume::Read,
            self.show_exchange(origin, TypedVolume::Read).await,
        );
        DeviceVolumeReceipt {
            after: read.after,
            ..receipt
        }
    }

    async fn show_exchange(
        &self,
        origin: &VoiceOrigin,
        command: TypedVolume,
    ) -> DeviceVolumeReceipt {
        let mut state = self.state.lock().await;
        let Some(call) = state
            .call
            .as_ref()
            .filter(|call| call.matches_origin(origin))
        else {
            return DeviceVolumeReceipt::status(Status::Superseded);
        };
        if !state
            .clients
            .get(&call.owner)
            .is_some_and(|client| client.device_volume)
        {
            return DeviceVolumeReceipt::status(Status::Unsupported);
        };
        let Some(fence) = call.reply_cancelled.clone() else {
            return DeviceVolumeReceipt::status(Status::Unsupported);
        };
        if fence.load(Ordering::Acquire) {
            return DeviceVolumeReceipt::status(Status::Superseded);
        }
        state.next_volume_request += 1;
        let request_id = state.next_volume_request;
        let (action, value) = command.wire();
        let message = ControlMessage::DeviceVolumeRequest {
            call_id: origin.turn_id,
            request_id,
            action,
            value,
        };
        let client = &state.clients[&origin.connection_generation];
        let Ok(json) = message.to_json() else {
            return DeviceVolumeReceipt::status(Status::Failed);
        };
        if client
            .tx
            .try_send(Outbound::Fenced(Message::Text(json.into()), fence))
            .is_err()
        {
            return DeviceVolumeReceipt::status(Status::Failed);
        }
        let (response, rx) = oneshot::channel();
        state.pending_volume = Some(PendingVolume {
            owner: origin.connection_generation,
            call_id: origin.turn_id,
            request_id,
            response: Some(response),
        });
        drop(state);
        tokio::time::timeout(SHOW_BUDGET, rx)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_else(|| {
                DeviceVolumeReceipt::status(if command == TypedVolume::Read {
                    Status::Failed
                } else {
                    Status::Uncertain
                })
            })
    }
}

async fn dot_exchange(
    slot: &mut Option<Worker>,
    host: &str,
    action: VolumeCommand,
    active: &AtomicBool,
) -> Option<NativeVolume> {
    let message = match action {
        VolumeCommand::Read => json!({"action": "read"}),
        VolumeCommand::Set(percent) => json!({"action": "set", "value": percent}),
        VolumeCommand::Step(delta) => json!({"action": "step", "value": delta}),
    };
    if !matches!(action, VolumeCommand::Read) && !active.load(Ordering::Acquire) {
        return None;
    }
    if slot.is_none() {
        *slot = Worker::spawn(volume_stream_command(host)).ok();
    }
    let reply = tokio::time::timeout(DOT_BUDGET, slot.as_mut()?.exchange(message))
        .await
        .ok()
        .and_then(Result::ok);
    let snapshot = reply
        .and_then(|reply| reply["percent"].as_u64())
        .and_then(|percent| u8::try_from(percent).ok())
        .and_then(dot_snapshot);
    if snapshot.is_none() {
        slot.take();
    }
    snapshot
}

async fn dot_volume<F: Future<Output = Option<NativeVolume>>>(
    active: &AtomicBool,
    command: TypedVolume,
    mut exchange: impl FnMut(VolumeCommand) -> F,
) -> DeviceVolumeReceipt {
    let Some(before) = exchange(VolumeCommand::Read).await else {
        return DeviceVolumeReceipt::status(Status::Failed);
    };
    if command == TypedVolume::Read {
        return DeviceVolumeReceipt {
            status: Status::Done,
            before: None,
            after: Some(before),
        };
    }
    if !active.load(Ordering::Acquire) {
        return DeviceVolumeReceipt::status(Status::Superseded);
    }
    let expected = match command {
        TypedVolume::Set(percent) => dot_snapshot(native_percent(percent)).unwrap().step,
        _ => command.expected_step(before),
    };
    if expected == before.step {
        let after = exchange(VolumeCommand::Read).await;
        return DeviceVolumeReceipt {
            status: if after == Some(before) {
                Status::Noop
            } else {
                Status::Uncertain
            },
            before: Some(before),
            after,
        };
    }
    let native_action = match command {
        TypedVolume::Set(percent) => VolumeCommand::Set(percent),
        TypedVolume::Step(delta) => VolumeCommand::Step(delta),
        TypedVolume::Read => unreachable!(),
    };
    let reply = exchange(native_action).await;
    if let Some(after) = reply.filter(|after| after.step == expected) {
        return DeviceVolumeReceipt {
            status: Status::Done,
            before: Some(before),
            after: Some(after),
        };
    }
    DeviceVolumeReceipt {
        status: Status::Uncertain,
        before: Some(before),
        after: exchange(VolumeCommand::Read).await,
    }
}

impl Call {
    fn matches_origin(&self, origin: &VoiceOrigin) -> bool {
        Arc::ptr_eq(&self.active, &origin.active)
            && self.id == origin.turn_id
            && self.owner == origin.connection_generation
            && matches!(self.phase, CallPhase::Active { .. })
            && self.active.load(Ordering::Acquire)
            && self
                .origin
                .as_ref()
                .is_some_and(|bound| bound.device_id == origin.device_id)
    }
}

impl BridgeState {
    pub(in crate::bridge::server) fn accept_device_volume(
        &mut self,
        owner: u64,
        call_id: u64,
        request_id: u64,
        reply: DeviceVolumeReceipt,
    ) {
        if let Some(pending) = self.pending_volume.as_mut().filter(|item| {
            (item.owner, item.call_id, item.request_id) == (owner, call_id, request_id)
        }) && let Some(response) = pending.response.take()
        {
            let _ = response.send(reply);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TypedVolume {
    Read,
    Set(u8),
    Step(i8),
}

impl TypedVolume {
    fn from_wire(action: DeviceVolumeAction, value: Option<i16>) -> Option<Self> {
        match (action, value) {
            (DeviceVolumeAction::Read, None) => Some(Self::Read),
            (DeviceVolumeAction::Set, Some(percent @ 0..=100)) => Some(Self::Set(percent as u8)),
            (DeviceVolumeAction::Step, Some(delta @ (-1 | 1))) => Some(Self::Step(delta as i8)),
            _ => None,
        }
    }

    fn wire(self) -> (DeviceVolumeAction, Option<i16>) {
        match self {
            Self::Read => (DeviceVolumeAction::Read, None),
            Self::Set(percent) => (DeviceVolumeAction::Set, Some(percent.into())),
            Self::Step(delta) => (DeviceVolumeAction::Step, Some(delta.into())),
        }
    }

    fn expected_step(self, before: NativeVolume) -> u8 {
        match self {
            Self::Read => before.step,
            Self::Set(percent) => ((u16::from(percent) * u16::from(before.steps) + 50) / 100) as u8,
            Self::Step(delta) => before.step.saturating_add_signed(delta).min(before.steps),
        }
    }
}

fn verify_show(command: TypedVolume, reply: DeviceVolumeReceipt) -> DeviceVolumeReceipt {
    if !matches!(reply.status, Status::Done | Status::Noop) {
        return DeviceVolumeReceipt::status(reply.status);
    }
    let valid = |state: NativeVolume| {
        state.steps > 0 && state.step <= state.steps && state.output_muted.is_some()
    };
    if let Some(after) = reply.after.filter(|after| valid(*after)) {
        if command == TypedVolume::Read
            && reply.status == Status::Done
            && reply.before.is_none_or(|before| before == after)
        {
            return DeviceVolumeReceipt {
                before: None,
                ..reply
            };
        }
        if let Some(before) = reply.before.filter(|before| valid(*before))
            && command != TypedVolume::Read
            && before.steps == after.steps
            && before.output_muted == after.output_muted
            && command.expected_step(before) == after.step
            && (before.step == after.step) == (reply.status == Status::Noop)
        {
            return reply;
        }
    }
    DeviceVolumeReceipt::status(if command == TypedVolume::Read {
        Status::Failed
    } else {
        Status::Uncertain
    })
}

fn dot_snapshot(percent: u8) -> Option<NativeVolume> {
    (percent <= 100 && native_percent(percent) == percent).then_some(NativeVolume {
        step: ((u16::from(percent) * u16::from(NATIVE_STEPS) + 50) / 100) as u8,
        steps: NATIVE_STEPS,
        output_muted: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    #[tokio::test]
    async fn dot_native_noop_and_uncertain_step_use_readback_without_retry() {
        let active = AtomicBool::new(true);
        let mut endpoint = VecDeque::from([dot_snapshot(100), dot_snapshot(100)]);
        let noop = dot_volume(&active, TypedVolume::Step(1), |action| {
            assert!(matches!(action, VolumeCommand::Read));
            std::future::ready(endpoint.pop_front().unwrap())
        })
        .await;
        assert_eq!(noop.status, Status::Noop);
        assert_eq!(noop.before.unwrap().step, 30);
        assert_eq!(noop.after, noop.before);
        assert!(endpoint.is_empty());

        let mut samples = VecDeque::from([dot_snapshot(23), None, dot_snapshot(27)]);
        let mut writes = 0;
        let uncertain = dot_volume(&active, TypedVolume::Step(1), |action| {
            if !matches!(action, VolumeCommand::Read) {
                assert!(matches!(action, VolumeCommand::Step(1)));
                writes += 1;
            }
            std::future::ready(samples.pop_front().unwrap())
        })
        .await;
        assert_eq!(uncertain.status, Status::Uncertain);
        assert_eq!(uncertain.before.unwrap().step, 7);
        assert_eq!(uncertain.after.unwrap().step, 8);
        assert_eq!(uncertain.after.unwrap().output_muted, None);
        assert_eq!(writes, 1);
        assert!(samples.is_empty());
    }

    #[tokio::test]
    async fn dot_native_quantization_verifies_and_cancelled_binding_cannot_write() {
        let active = AtomicBool::new(true);
        let mut values = VecDeque::from([dot_snapshot(23), dot_snapshot(13)]);
        let mut writes = 0;
        let applied = dot_volume(&active, TypedVolume::Set(15), |action| {
            if !matches!(action, VolumeCommand::Read) {
                assert!(matches!(action, VolumeCommand::Set(15)));
                writes += 1;
            }
            std::future::ready(values.pop_front().unwrap())
        })
        .await;
        assert_eq!(writes, 1);
        assert_eq!(applied.status, Status::Done);
        assert_eq!(applied.after.unwrap().step, 4);

        let superseded = dot_volume(&active, TypedVolume::Set(40), |action| {
            assert!(matches!(action, VolumeCommand::Read));
            active.store(false, Ordering::Release);
            std::future::ready(dot_snapshot(23))
        })
        .await;
        assert_eq!(superseded.status, Status::Superseded);
    }

    #[test]
    fn show_success_requires_native_steps_after_state_and_preserved_mute() {
        let state = |step, steps, muted| NativeVolume {
            step,
            steps,
            output_muted: Some(muted),
        };
        let receipt = |before, after, status| DeviceVolumeReceipt {
            before: Some(before),
            after: Some(after),
            status,
        };
        let before = state(10, 30, true);
        let after = state(5, 30, true);
        let set = TypedVolume::Set(15);
        assert_eq!(
            verify_show(set, receipt(before, after, Status::Done)).after,
            Some(after)
        );
        for wrong in [
            state(5, 30, false),
            state(5, 29, true),
            state(31, 30, true),
            state(4, 30, true),
        ] {
            let result = verify_show(set, receipt(before, wrong, Status::Done));
            assert_eq!(result.status, Status::Uncertain);
            assert!(result.after.is_none());
        }
        let alternative = receipt(state(12, 20, true), state(10, 20, true), Status::Done);
        assert_eq!(verify_show(TypedVolume::Set(50), alternative), alternative);
        let top = state(30, 30, true);
        let noop = receipt(top, top, Status::Noop);
        assert_eq!(verify_show(TypedVolume::Step(1), noop).status, Status::Noop);
        assert_eq!(
            verify_show(
                TypedVolume::Step(1),
                DeviceVolumeReceipt {
                    after: None,
                    ..noop
                }
            )
            .status,
            Status::Uncertain
        );
    }
}
