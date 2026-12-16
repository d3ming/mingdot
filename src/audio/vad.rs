use std::collections::VecDeque;

use crate::protocol::compute_pcm16_rms;

const PREROLL_MS: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VadState {
    WaitingForSpeech,
    Collecting,
}

/// Energy-based VAD utterance framer over s16le PCM frames.
#[derive(Debug)]
pub struct UtteranceVad {
    rms_threshold: f64,
    silence_bytes_limit: usize,
    max_utterance_bytes: usize,
    preroll_max_bytes: usize,
    state: VadState,
    preroll: VecDeque<Vec<u8>>,
    preroll_bytes: usize,
    buffer: Vec<u8>,
    trailing_silence_bytes: usize,
}

impl UtteranceVad {
    pub fn new(
        rms_threshold: f64,
        silence_ms: u64,
        max_utterance_sec: f64,
        sample_rate: u32,
        channels: u16,
    ) -> Self {
        let bytes_per_sec = (sample_rate as usize) * (channels as usize) * 2;
        let silence_bytes_limit =
            (((silence_ms as f64) / 1000.0) * (bytes_per_sec as f64)).round() as usize;
        let max_utterance_bytes =
            (max_utterance_sec.max(0.1) * (bytes_per_sec as f64)).round() as usize;
        let preroll_max_bytes = (bytes_per_sec * PREROLL_MS) / 1000;
        Self {
            rms_threshold,
            silence_bytes_limit: silence_bytes_limit.max(2),
            max_utterance_bytes: max_utterance_bytes.max(2),
            preroll_max_bytes,
            state: VadState::WaitingForSpeech,
            preroll: VecDeque::new(),
            preroll_bytes: 0,
            buffer: Vec::new(),
            trailing_silence_bytes: 0,
        }
    }

    pub fn state(&self) -> VadState {
        self.state
    }

    pub fn reset(&mut self) {
        self.state = VadState::WaitingForSpeech;
        self.preroll.clear();
        self.preroll_bytes = 0;
        self.buffer.clear();
        self.trailing_silence_bytes = 0;
    }

    /// Feed a PCM frame. Returns `Some(utterance_pcm)` once an utterance completes
    /// (either via trailing silence or reaching `max_utterance_sec`).
    pub fn push_frame(&mut self, pcm: &[u8]) -> Option<Vec<u8>> {
        if pcm.is_empty() {
            return None;
        }
        let rms = compute_pcm16_rms(pcm);
        let is_speech = rms >= self.rms_threshold;

        match self.state {
            VadState::WaitingForSpeech => {
                if is_speech {
                    self.state = VadState::Collecting;
                    self.buffer.clear();
                    for pre in self.preroll.drain(..) {
                        self.buffer.extend_from_slice(&pre);
                    }
                    self.preroll_bytes = 0;
                    self.buffer.extend_from_slice(pcm);
                    self.trailing_silence_bytes = 0;
                    if self.buffer.len() >= self.max_utterance_bytes {
                        return Some(self.finish_utterance());
                    }
                } else {
                    self.preroll_bytes += pcm.len();
                    self.preroll.push_back(pcm.to_vec());
                    while self.preroll_bytes > self.preroll_max_bytes {
                        if let Some(old) = self.preroll.pop_front() {
                            self.preroll_bytes = self.preroll_bytes.saturating_sub(old.len());
                        } else {
                            break;
                        }
                    }
                }
                None
            }
            VadState::Collecting => {
                self.buffer.extend_from_slice(pcm);
                if is_speech {
                    self.trailing_silence_bytes = 0;
                } else {
                    self.trailing_silence_bytes += pcm.len();
                }

                if self.trailing_silence_bytes >= self.silence_bytes_limit
                    || self.buffer.len() >= self.max_utterance_bytes
                {
                    return Some(self.finish_utterance());
                }
                None
            }
        }
    }

    fn finish_utterance(&mut self) -> Vec<u8> {
        self.state = VadState::WaitingForSpeech;
        self.trailing_silence_bytes = 0;
        self.preroll.clear();
        self.preroll_bytes = 0;
        std::mem::take(&mut self.buffer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_frame(sample_val: i16, samples: usize) -> Vec<u8> {
        let mut buf = Vec::with_capacity(samples * 2);
        for _ in 0..samples {
            buf.extend_from_slice(&sample_val.to_le_bytes());
        }
        buf
    }

    #[test]
    fn vad_collects_utterance_and_flushes_after_trailing_silence() {
        // 16 kHz mono: 20 ms frame = 320 samples = 640 bytes; 60 ms silence = 3 frames.
        let mut vad = UtteranceVad::new(400.0, 60, 5.0, 16_000, 1);
        let quiet = make_frame(10, 320);
        let loud = make_frame(1000, 320);

        assert_eq!(vad.state(), VadState::WaitingForSpeech);
        // Pre-roll quiet frame does not start collecting.
        assert!(vad.push_frame(&quiet).is_none());
        assert_eq!(vad.state(), VadState::WaitingForSpeech);

        // Speech starts collecting and includes the pre-roll frame.
        assert!(vad.push_frame(&loud).is_none());
        assert_eq!(vad.state(), VadState::Collecting);
        assert!(vad.push_frame(&loud).is_none());

        // Trailing silence frames: 1st and 2nd keep collecting, 3rd (60 ms) flushes.
        assert!(vad.push_frame(&quiet).is_none());
        assert!(vad.push_frame(&quiet).is_none());
        let utterance = vad
            .push_frame(&quiet)
            .expect("utterance should flush after 60 ms silence");
        // 1 pre-roll + 2 loud + 3 trailing quiet = 6 frames * 640 bytes
        assert_eq!(utterance.len(), 6 * 640);
        assert_eq!(vad.state(), VadState::WaitingForSpeech);
    }

    #[test]
    fn vad_flushes_at_max_utterance_duration() {
        // 0.1s max utterance = 5 frames of 20 ms.
        let mut vad = UtteranceVad::new(400.0, 500, 0.1, 16_000, 1);
        let loud = make_frame(1200, 320);

        for _ in 0..4 {
            assert!(vad.push_frame(&loud).is_none());
        }
        let utterance = vad
            .push_frame(&loud)
            .expect("utterance should flush at max duration");
        assert_eq!(utterance.len(), 5 * 640);
        assert_eq!(vad.state(), VadState::WaitingForSpeech);
    }
}
