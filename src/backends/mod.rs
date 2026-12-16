pub mod browser_call;
pub mod chatgpt_dot;
pub mod modular;
pub mod muse_gadget;

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use thiserror::Error;
use tokio::sync::mpsc;

use crate::config::{AppConfig, BackendKind};
use crate::protocol::SessionState;

#[derive(Debug, Error)]
pub enum BackendError {
    #[error("authentication required: {0}")]
    Auth(String),
    #[error("backend unavailable: {0}")]
    Unavailable(String),
    #[error("backend error: {0}")]
    Runtime(String),
}

#[derive(Debug, Clone)]
pub enum BackendEvent {
    DownlinkPcm(Vec<u8>),
    DownlinkPcm24k(Vec<u8>),
    State {
        state: SessionState,
        reason: Option<String>,
    },
    Earcon(String),
    InputHold(bool),
    /// A real provider input boundary, after its unsent old output is drained.
    SpeechStarted,
    /// The bridge held the current answer after its uplink turned loud
    /// mid-answer, Muse reported no new turn, and the answer now continues.
    /// Not a provider boundary: the same answer resumes under a new reply number.
    ReplyResumed,
    Error {
        code: String,
        message: String,
    },
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait VoiceBackend: Send + Sync {
    fn name(&self) -> &'static str;
    /// Call events use one FIFO per backend. A terminal `State::Idle` must be
    /// the last event from a call that ends on its own.
    fn start(&self, events: mpsc::Sender<BackendEvent>) -> BoxFuture<'_, Result<(), BackendError>>;
    fn start_call(&self) -> BoxFuture<'_, Result<(), BackendError>>;
    /// Optional Show playout delay and the confirmed provider call ID, if
    /// available. Local control still requires a separately enrolled owner.
    fn start_scoped_call(
        &self,
        _reply_pause: bool,
    ) -> BoxFuture<'_, Result<Option<String>, BackendError>> {
        Box::pin(async move { self.start_call().await.map(|()| None) })
    }
    /// Quiesce the call's event producers before returning, including on error.
    fn stop_call(&self, reason: String) -> BoxFuture<'_, Result<(), BackendError>>;
    fn send_uplink_pcm(&self, pcm: Vec<u8>) -> BoxFuture<'_, Result<(), BackendError>>;
    fn set_muted(&self, muted: bool) -> BoxFuture<'_, Result<(), BackendError>>;
    /// Whether any satellite is connected. A backend may keep a connection
    /// ready only while one is. Must not block.
    fn set_standby(&self, _satellites_connected: bool) {}
    fn shutdown(&self) -> BoxFuture<'_, ()>;
}

pub fn create_backend_for_kind(
    kind: BackendKind,
    config: AppConfig,
    dotenv_path: Option<PathBuf>,
) -> Arc<dyn VoiceBackend> {
    match kind {
        BackendKind::ChatgptDotCall => Arc::new(chatgpt_dot::ChatGptDotBackend::new(config)),
        BackendKind::MuseGadgetCall => {
            Arc::new(muse_gadget::MuseGadgetBackend::new(config, dotenv_path))
        }
        BackendKind::ModularPipeline => {
            Arc::new(modular::ModularPipelineBackend::new(config, dotenv_path))
        }
    }
}

pub fn create_backend(config: AppConfig, dotenv_path: Option<PathBuf>) -> Arc<dyn VoiceBackend> {
    create_backend_for_kind(config.bridge.backend, config, dotenv_path)
}

/// Instantiate every unique backend referenced by `bridge.backend` and `bridge.routes`.
pub fn create_backends(
    config: &AppConfig,
    dotenv_path: Option<PathBuf>,
) -> HashMap<BackendKind, Arc<dyn VoiceBackend>> {
    let mut map = HashMap::new();
    for kind in config.bridge.active_backends() {
        map.insert(
            kind,
            create_backend_for_kind(kind, config.clone(), dotenv_path.clone()),
        );
    }
    map
}
