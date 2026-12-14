//! Show-only delay before audible output. Muse still sees live microphone
//! audio and still decides when to generate a reply.
use std::time::{Duration, Instant};

use crate::protocol::compute_pcm16_rms;

const QUIET: Duration = Duration::from_secs(2);
const FRAME_BYTES: usize = 320 * 2; // 20 ms of mono 16 kHz s16le
const QUIET_BYTES: usize = 16000 * 2 * 2;

pub(super) struct ReplyPause {
    floor: f64,
    since: Instant,
    quiet_bytes: usize,
    previous: Option<Instant>,
    pub(super) waits: u64,
    discard_since: Option<Instant>,
    quiet_tail: usize,
}

impl ReplyPause {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            floor: 512.,
            since: now,
            quiet_bytes: 0,
            previous: None,
            waits: 0,
            discard_since: None,
            quiet_tail: 0,
        }
    }

    pub(super) fn speech_started(&mut self, now: Instant) {
        self.discard_since = None;
        self.restart(now);
    }

    fn restart(&mut self, now: Instant) {
        self.since = now;
        self.quiet_bytes = 0;
    }

    pub(super) fn discard_reply(&mut self, now: Instant) {
        self.discard_since = Some(now);
        self.quiet_tail = 0;
    }

    // A server speech_started clears the old reply. Without one there
    // is no reply ID, so allow a new reply after 400 ms of quiet output.
    // Both continuous PCM and sparse streams need a way out of discard.
    pub(super) fn stale(&mut self, speech: bool, now: Instant) -> bool {
        let Some(previous) = self.discard_since else {
            return false;
        };
        if now.duration_since(previous) >= Duration::from_millis(400) {
            self.discard_since = None;
            return false;
        }
        self.quiet_tail = if speech { 0 } else { self.quiet_tail + 1 };
        self.discard_since = (self.quiet_tail < 20).then_some(now);
        true
    }

    // Require both the duration in real mic frames and elapsed time. A
    // pre-roll burst, stalled source or scheduler pause cannot buy silence.
    pub(super) fn ready(&self, now: Instant) -> bool {
        self.quiet_bytes > QUIET_BYTES
            && now.duration_since(self.since) > QUIET
            && self
                .previous
                .is_some_and(|at| now.duration_since(at) <= Duration::from_millis(100))
    }

    /// True on resumed voice after a pause, so an old answer cannot play
    /// through it. Only the Show's post-AEC x8 path opts into these levels.
    pub(super) fn observe(&mut self, pcm: &[u8], now: Instant) -> bool {
        if self
            .previous
            .is_some_and(|at| now.duration_since(at) > Duration::from_millis(100))
        {
            self.restart(now);
        }
        self.previous = Some(now);
        let mut resumed = false;
        for frame in pcm.chunks(FRAME_BYTES) {
            let rms = compute_pcm16_rms(frame);
            // Same 10 dB margin and minimum room floor as the Show's
            // near-voice check, scaled for +18 dB. Ignore gated digital
            // silence when learning the room. Never learn loud speech.
            if rms > self.floor * 10f64.sqrt() {
                resumed |= self.quiet_bytes >= 3200; // 100 ms
                self.restart(now);
            } else {
                if rms > 0. {
                    self.floor = if rms < self.floor {
                        (0.75 * self.floor + 0.25 * rms).max(168.)
                    } else {
                        (self.floor * 1.002).min(rms).min(1024.)
                    };
                }
                self.quiet_bytes = self.quiet_bytes.saturating_add(frame.len());
            }
        }
        resumed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(value: i16) -> Vec<u8> {
        value.to_le_bytes().repeat(320)
    }

    #[test]
    fn requires_more_than_two_seconds_and_restarts_on_speech() {
        let start = Instant::now();
        let at = |i: u64| start + Duration::from_millis(i * 20);
        let mut p = ReplyPause::new(start);
        p.observe(&frame(4000), start);
        for i in 1..=100 {
            assert!(!p.observe(&frame(400), at(i)));
            assert!(!p.ready(at(i)));
        }
        assert!(p.observe(&frame(3000), at(101)));
        for i in 102..=202 {
            p.observe(&frame(400), at(i));
            assert_eq!(p.ready(at(i)), i == 202);
        }
        p.speech_started(at(202));
        assert!(!p.ready(at(202)));
    }

    #[test]
    fn stale_reply_needs_a_provider_event_or_a_quiet_boundary() {
        let now = Instant::now();
        let mut p = ReplyPause::new(now);
        p.discard_reply(now);
        for _ in 0..19 {
            assert!(p.stale(false, now));
        }
        assert!(p.stale(true, now));
        for _ in 0..20 {
            assert!(p.stale(false, now));
        }
        assert!(!p.stale(true, now));
        p.discard_reply(now);
        assert!(!p.stale(true, now + Duration::from_millis(400)));
        p.discard_reply(now);
        p.speech_started(now);
        assert!(!p.stale(true, now));
    }

    #[test]
    fn preroll_stall_and_speaker_mute_do_not_fake_a_pause_or_lower_the_floor() {
        let now = Instant::now();
        let mut p = ReplyPause::new(now);
        p.observe(&vec![0; FRAME_BYTES * 120], now);
        assert!(!p.ready(now));
        assert!(!p.ready(now + Duration::from_secs(3)));
        assert!(!p.observe(&frame(480), now + Duration::from_secs(3)));
        assert!(!p.ready(now + Duration::from_secs(3)));
        assert!(p.floor > 450.);
    }
}
