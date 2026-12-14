mod bedroom;
mod intent;
mod runtime;

use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(test)]
pub(super) use bedroom::Reply as BedroomReply;
pub(super) use intent::Intent;
pub(super) use intent::Phrase;
pub(super) use intent::parse;
#[cfg(test)]
pub(super) use runtime::{AsrReply, Job};
pub(super) use runtime::{Execution, GaomingRuntime, Services, Worker};

pub(super) const FRAME_BYTES: usize = 640;
pub(super) const ENDPOINT_MS: u64 = 440;
pub(super) const CAPTURE_MS: u64 = 3_200;
pub(super) const REPLAY_MAX_BYTES: usize = 256_000;
pub(super) const SPEECH_RMS: f64 = 350.0;

#[derive(Default)]
pub(super) struct Turn {
    pub cancelled: AtomicBool,
    pub endpointed: AtomicBool,
    pub speech_resumed: AtomicBool,
    pub incomplete: AtomicBool,
    pub capture_gap: AtomicBool,
}

impl Turn {
    pub fn mark_endpoint(&self, audio: &mut tokio::sync::mpsc::Receiver<Vec<u8>>) {
        self.endpointed.store(true, Ordering::Release);
        audio.close();
        while let Ok(queued) = audio.try_recv() {
            if crate::protocol::compute_pcm16_rms(&queued) >= SPEECH_RMS {
                self.speech_resumed.store(true, Ordering::Release);
            }
        }
    }

    pub fn active(&self) -> bool {
        !self.cancelled.load(Ordering::Acquire)
    }

    pub fn may_dispatch(&self) -> bool {
        self.active()
            && !self.speech_resumed.load(Ordering::Acquire)
            && !self.incomplete.load(Ordering::Acquire)
            && !self.capture_gap.load(Ordering::Acquire)
    }
}

#[derive(serde::Serialize)]
pub(super) struct Timing {
    pub category: &'static str,
    pub outcome: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub announcement_chars: Option<usize>,
    pub endpoint_us: u64,
    pub asr_us: u64,
    pub parse_us: u64,
    pub reply_us: Option<u64>,
    pub verified_us: Option<u64>,
    pub confirmation_us: Option<u64>,
    pub end_to_queue_us: Option<u64>,
    pub end_to_replay_us: Option<u64>,
}
