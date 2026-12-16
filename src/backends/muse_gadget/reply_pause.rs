//! Show-only delay before audible output. Muse still sees live microphone
//! audio and still decides when to generate a reply.
//!
//! A queued answer is held, never dropped by this module: it plays after two
//! seconds of quiet uplink, or after `HOLD_CAP` at most, or as soon as the
//! queue is full. Only a provider speech start (Muse heard a new turn) discards
//! it, and the backend does that by clearing its queue.
use std::time::{Duration, Instant};

use tracing::info;

use crate::protocol::compute_pcm16_rms;

const QUIET: Duration = Duration::from_secs(2);
const FRAME_BYTES: usize = 320 * 2; // 20 ms of mono 16 kHz s16le
const QUIET_BYTES: usize = 16000 * 2 * 2;
/// The longest a queued answer waits for quiet before it plays anyway.
pub(super) const HOLD_CAP: Duration = Duration::from_millis(3500);
/// Missing uplink audio up to this long neither restarts nor credits the
/// quiet timer. Longer gaps restart it: a stalled source cannot buy silence.
const GAP_TOLERANCE: Duration = Duration::from_millis(300);
/// Arrival interval of the frame that ends a tolerated gap.
const MAX_ARRIVAL_GAP: Duration = GAP_TOLERANCE.saturating_add(Duration::from_millis(20));

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HoldReason {
    /// The answer arrived before two seconds of quiet followed the user.
    AwaitingQuiet,
    /// The uplink turned loud mid-answer with no interrupt or provider speech start.
    UserResumed,
}

impl HoldReason {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::AwaitingQuiet => "awaiting_quiet",
            Self::UserResumed => "user_resumed",
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Hold {
    since: Instant,
    reason: HoldReason,
}

/// What the playout tick does with queued answer audio.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Gate {
    Play,
    Wait,
    /// A hold began on this tick; keep the answer queued.
    HoldStarted,
    /// A hold ended on this tick; play from here.
    Released {
        reason: &'static str,
        held: Duration,
        after_resume: bool,
    },
}

pub(super) struct ReplyPause {
    floor: f64,
    since: Instant,
    quiet_bytes: usize,
    previous: Option<Instant>,
    pub(super) waits: u64,
    hold: Option<Hold>,
    playing: bool,
}

impl ReplyPause {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            floor: 512.,
            since: now,
            quiet_bytes: 0,
            previous: None,
            waits: 0,
            hold: None,
            playing: false,
        }
    }

    /// Muse heard a new turn: the backend clears the old answer. Returns how
    /// long that answer had been held, if it was.
    pub(super) fn speech_started(&mut self, now: Instant) -> Option<Duration> {
        self.restart(now);
        self.playing = false;
        self.hold.take().map(|h| now.duration_since(h.since))
    }

    fn restart(&mut self, now: Instant) {
        self.since = now;
        self.quiet_bytes = 0;
    }

    /// The uplink turned loud mid-answer. Hold what is queued instead of
    /// clearing it. True when this starts a hold.
    pub(super) fn user_resumed(&mut self, now: Instant) -> bool {
        self.playing = false;
        if self.hold.is_some() {
            return false;
        }
        self.hold = Some(Hold {
            since: now,
            reason: HoldReason::UserResumed,
        });
        true
    }

    /// The current answer finished playing; the next one is gated again.
    pub(super) fn reply_finished(&mut self) {
        self.playing = false;
    }

    #[cfg(test)]
    fn holding(&self) -> Option<HoldReason> {
        self.hold.map(|h| h.reason)
    }

    pub(super) fn playing(&self) -> bool {
        self.playing
    }

    /// A hold with no answer audio queued behind it ends at the cap, so a
    /// later answer waits for quiet afresh instead of playing at once.
    pub(super) fn expire_empty(&mut self, now: Instant) -> Option<(HoldReason, Duration)> {
        let hold = self.hold?;
        let held = now.duration_since(hold.since);
        if held < HOLD_CAP {
            return None;
        }
        self.hold = None;
        Some((hold.reason, held))
    }

    /// Decide one playout tick while answer audio is queued.
    pub(super) fn gate(&mut self, now: Instant, queue_full: bool) -> Gate {
        if self.playing {
            return Gate::Play;
        }
        let ready = self.ready(now);
        let Some(hold) = self.hold else {
            if ready {
                self.playing = true;
                return Gate::Play;
            }
            self.hold = Some(Hold {
                since: now,
                reason: HoldReason::AwaitingQuiet,
            });
            return Gate::HoldStarted;
        };
        let held = now.duration_since(hold.since);
        let reason = if ready {
            "quiet"
        } else if held >= HOLD_CAP {
            "cap"
        } else if queue_full {
            "queue_full"
        } else {
            return Gate::Wait;
        };
        self.hold = None;
        self.playing = true;
        Gate::Released {
            reason,
            held,
            after_resume: hold.reason == HoldReason::UserResumed,
        }
    }

    // Require both the duration in real mic frames and elapsed time. A
    // pre-roll burst, stalled source or scheduler pause cannot buy silence.
    pub(super) fn ready(&self, now: Instant) -> bool {
        self.quiet_bytes > QUIET_BYTES
            && now.duration_since(self.since) > QUIET
            && self
                .previous
                .is_some_and(|at| now.duration_since(at) <= MAX_ARRIVAL_GAP)
    }

    /// True on resumed voice after a pause, so an old answer cannot play
    /// through it. Only the Show's post-AEC x8 path opts into these levels.
    pub(super) fn observe(&mut self, pcm: &[u8], now: Instant) -> bool {
        if let Some(gap) = self.previous.map(|at| now.duration_since(at))
            && gap > MAX_ARRIVAL_GAP
        {
            if let Some(hold) = self.hold {
                info!(
                    reason = hold.reason.as_str(),
                    gap_ms = gap.as_millis() as u64,
                    "Reply hold quiet timer restarted after an uplink gap"
                );
            }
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

    /// Loud uplink every 20 ms keeps the quiet timer from ever completing.
    fn loud(p: &mut ReplyPause, start: Instant, ms: u64) {
        for i in 0..=ms / 20 {
            p.observe(&frame(4000), start + Duration::from_millis(i * 20));
        }
    }

    #[test]
    fn a_held_answer_plays_at_the_cap_when_quiet_never_comes() {
        let start = Instant::now();
        let mut p = ReplyPause::new(start);
        loud(&mut p, start, 5000);
        assert_eq!(p.gate(start, false), Gate::HoldStarted);
        assert_eq!(p.holding(), Some(HoldReason::AwaitingQuiet));
        assert_eq!(
            p.gate(start + HOLD_CAP - Duration::from_millis(20), false),
            Gate::Wait
        );
        assert_eq!(
            p.gate(start + HOLD_CAP, false),
            Gate::Released {
                reason: "cap",
                held: HOLD_CAP,
                after_resume: false
            }
        );
        assert_eq!(
            p.gate(start + HOLD_CAP + Duration::from_millis(20), false),
            Gate::Play
        );
        p.reply_finished();
        assert_eq!(
            p.gate(start + HOLD_CAP + Duration::from_millis(40), false),
            Gate::HoldStarted
        );
    }

    #[test]
    fn an_empty_hold_ends_at_the_cap_and_the_next_answer_waits_for_quiet() {
        let start = Instant::now();
        let mut p = ReplyPause::new(start);
        loud(&mut p, start, 1000);
        assert!(p.user_resumed(start));
        assert_eq!(
            p.expire_empty(start + HOLD_CAP - Duration::from_millis(1)),
            None
        );
        assert_eq!(
            p.expire_empty(start + HOLD_CAP),
            Some((HoldReason::UserResumed, HOLD_CAP))
        );
        assert_eq!(p.gate(start + HOLD_CAP, false), Gate::HoldStarted);
        assert_eq!(p.holding(), Some(HoldReason::AwaitingQuiet));
    }

    #[test]
    fn a_held_answer_plays_on_quiet_or_a_full_queue() {
        let start = Instant::now();
        let at = |i: u64| start + Duration::from_millis(i * 20);
        let mut p = ReplyPause::new(start);
        p.observe(&frame(4000), start);
        assert_eq!(p.gate(at(1), false), Gate::HoldStarted);
        for i in 1..=102 {
            p.observe(&frame(400), at(i));
        }
        assert_eq!(
            p.gate(at(102), false),
            Gate::Released {
                reason: "quiet",
                held: Duration::from_millis(2020),
                after_resume: false
            }
        );

        let mut p = ReplyPause::new(start);
        p.observe(&frame(4000), start);
        assert_eq!(p.gate(start, false), Gate::HoldStarted);
        assert!(matches!(
            p.gate(at(1), true),
            Gate::Released {
                reason: "queue_full",
                ..
            }
        ));
    }

    #[test]
    fn a_mid_answer_resume_is_held_and_flagged_for_a_new_reply_number() {
        let start = Instant::now();
        let at = |i: u64| start + Duration::from_millis(i * 20);
        let mut p = ReplyPause::new(start);
        for i in 0..=110 {
            p.observe(&frame(0), at(i));
        }
        assert_eq!(p.gate(at(110), false), Gate::Play);
        assert!(p.observe(&frame(4000), at(111)));
        assert!(p.user_resumed(at(111)));
        assert!(!p.user_resumed(at(112)), "one hold per resume");
        assert_eq!(p.gate(at(112), false), Gate::Wait);
        for i in 112..=215 {
            p.observe(&frame(400), at(i));
        }
        assert_eq!(
            p.gate(at(215), false),
            Gate::Released {
                reason: "quiet",
                held: Duration::from_millis(2080),
                after_resume: true
            }
        );
    }

    #[test]
    fn a_provider_speech_start_ends_the_hold_and_reports_its_length() {
        let start = Instant::now();
        let mut p = ReplyPause::new(start);
        loud(&mut p, start, 1000);
        assert!(p.user_resumed(start));
        assert_eq!(
            p.speech_started(start + Duration::from_millis(700)),
            Some(Duration::from_millis(700))
        );
        assert_eq!(p.holding(), None);
        assert!(!p.playing());
        assert_eq!(p.speech_started(start + Duration::from_millis(800)), None);
    }

    #[test]
    fn uplink_gaps_up_to_the_tolerance_neither_restart_nor_credit_quiet() {
        let start = Instant::now();
        let mut p = ReplyPause::new(start);
        p.observe(&frame(4000), start);
        // A 300 ms gap ahead of each 20 ms frame: the timer keeps running,
        // but two seconds of real frames are still needed.
        let mut t = start;
        for _ in 0..12 {
            t += GAP_TOLERANCE + Duration::from_millis(20);
            p.observe(&frame(400).repeat(16), t);
        }
        assert!(t.duration_since(start) > QUIET);
        assert!(p.ready(t), "gaps of 300 ms are tolerated");

        let mut p = ReplyPause::new(start);
        p.observe(&frame(4000), start);
        let mut t = start;
        for _ in 0..12 {
            t += GAP_TOLERANCE + Duration::from_millis(40);
            p.observe(&frame(400).repeat(17), t);
        }
        assert!(!p.ready(t), "a gap over the tolerance restarts the timer");
        assert!(
            !p.ready(t + MAX_ARRIVAL_GAP + Duration::from_millis(1)),
            "a stalled uplink is not quiet"
        );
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
