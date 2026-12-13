use std::fmt;

use serde::Deserialize;
use serde_json::{Value, json};

pub(super) const VERSION: u8 = 1;
pub(super) const TARGET: &str = "Bedroom Home X";
const MAX_ANNOUNCEMENT_CHARS: usize = 200;
pub(super) const CLIPS: &[&str] = &[
    "bedroom_volume",
    "bedroom_playing",
    "bedroom_paused",
    "bedroom_idle",
    "bedroom_off",
    "bedroom_buffering",
    "bedroom_on",
    "bedroom_muted",
    "bedroom_unmuted",
    "bedroom_announcement_unavailable",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::bridge) enum Question {
    Playback,
    Volume,
}

#[derive(Debug, Eq, PartialEq)]
pub(in crate::bridge) enum Bedroom {
    Read(Question),
    SetVolume(u8),
    VolumeUp,
    VolumeDown,
    Pause,
    Play,
    Stop,
    SetMute(bool),
    Announce(Announcement),
}

#[derive(Eq, PartialEq)]
pub(in crate::bridge) struct Announcement(String);

impl fmt::Debug for Announcement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Announcement")
            .field("chars", &self.0.chars().count())
            .finish()
    }
}

impl Bedroom {
    pub(super) fn writes(&self) -> bool {
        !matches!(self, Self::Read(_))
    }

    pub(super) fn announcement_chars(&self) -> Option<usize> {
        match self {
            Self::Announce(text) => Some(text.0.chars().count()),
            _ => None,
        }
    }

    pub(super) fn wire(&self) -> (&'static str, Option<Value>) {
        match self {
            Self::Read(_) => ("read_state", None),
            Self::SetVolume(volume_pct) => ("set_volume", Some(json!({"volume_pct":volume_pct}))),
            Self::VolumeUp => ("volume_up", None),
            Self::VolumeDown => ("volume_down", None),
            Self::Pause => ("media_pause", None),
            Self::Play => ("media_play", None),
            Self::Stop => ("media_stop", None),
            Self::SetMute(muted) => ("set_mute", Some(json!({"muted":muted}))),
            Self::Announce(text) => ("announce", Some(json!({"text":text.0}))),
        }
    }
}

fn is_speaker(words: &str) -> bool {
    matches!(
        words.strip_prefix("the ").unwrap_or(words),
        "bedroom speaker" | "upstairs speaker" | "google home upstairs" | "bedroom home x"
    )
}

pub(super) fn parse(words: &str) -> Option<Bedroom> {
    if matches!(
        words,
        "what's playing upstairs" | "what is playing upstairs"
    ) {
        return Some(Bedroom::Read(Question::Playback));
    }
    for (prefix, action) in [
        ("pause ", Bedroom::Pause),
        ("resume ", Bedroom::Play),
        ("play ", Bedroom::Play),
        ("stop ", Bedroom::Stop),
        ("mute ", Bedroom::SetMute(true)),
        ("unmute ", Bedroom::SetMute(false)),
    ] {
        if words.strip_prefix(prefix).is_some_and(is_speaker) {
            return Some(action);
        }
    }
    if let Some(args) = words.strip_prefix("set ") {
        let (target, value) = args.split_once(" volume to ")?;
        if is_speaker(target) {
            return Some(Bedroom::SetVolume(super::intent::percent(value)?));
        }
    }
    for (suffix, action) in [
        (" volume up", Bedroom::VolumeUp),
        (" volume down", Bedroom::VolumeDown),
    ] {
        if words.strip_suffix(suffix).is_some_and(is_speaker) {
            return Some(action);
        }
    }
    if words
        .strip_prefix("is ")
        .and_then(|s| s.strip_suffix(" playing"))
        .is_some_and(is_speaker)
    {
        return Some(Bedroom::Read(Question::Playback));
    }
    if words
        .strip_prefix("what's ")
        .or_else(|| words.strip_prefix("what is "))
        .and_then(|s| s.strip_suffix(" volume"))
        .is_some_and(|target| is_speaker(target.strip_suffix("'s").unwrap_or(target)))
    {
        return Some(Bedroom::Read(Question::Volume));
    }
    None
}

pub(super) fn parse_announcement(raw: &str, wake: Option<&str>) -> Option<Bedroom> {
    if raw.len() > 1024 || raw.chars().any(char::is_control) {
        return None;
    }
    let raw = raw.trim();
    let lower = raw.to_ascii_lowercase();
    let offset = wake
        .and_then(|wake| {
            let wake = wake.replace('_', " ").to_ascii_lowercase();
            let rest = lower.strip_prefix(&wake)?;
            rest.starts_with([' ', ',']).then_some(wake.len())
        })
        .unwrap_or(0);
    let sentence = raw[offset..].trim_start_matches([',', ' ']);
    let lower = sentence.to_ascii_lowercase();
    let args = lower.strip_prefix("announce ")?;
    let args_original = &sentence["announce ".len()..];
    let trailing = args
        .trim_end_matches(['.', '!', '?'])
        .strip_suffix(" upstairs");
    let leading = args
        .strip_prefix("upstairs")
        .and_then(|s| s.strip_prefix([',', ' ']));
    let text = match (leading, trailing) {
        (Some(rest), None) => &args_original[args.len() - rest.len()..],
        (None, Some(prefix)) => &args_original[..prefix.len()],
        _ => return None,
    }
    .trim();
    if text.is_empty()
        || text.chars().count() > MAX_ANNOUNCEMENT_CHARS
        || text.contains([';', '|', '&', '`', '$', '<', '>', '\\'])
        || text
            .trim_end_matches(['.', '!', '?'])
            .contains(['.', '!', '?'])
    {
        return None;
    }
    let normalized = text.to_ascii_lowercase();
    let words: Vec<_> = normalized.split_whitespace().collect();
    const CHAIN: &[&str] = &["and", "then", "also"];
    const VERBS: &[&str] = &[
        "announce", "turn", "switch", "set", "pause", "play", "resume", "stop", "mute", "unmute",
        "lock", "open", "close", "start", "dim", "brighten",
    ];
    if words.windows(2).any(|pair| {
        CHAIN.contains(&pair[0].trim_matches(',')) && VERBS.contains(&pair[1].trim_matches(','))
    }) {
        return None;
    }
    Some(Bedroom::Announce(Announcement(text.to_owned())))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Done,
    Noop,
    Accepted,
    Failed,
    Unverified,
    Refused,
    WouldWrite,
    #[serde(other)]
    Other,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Playback {
    Playing,
    Paused,
    Idle,
    Off,
    Standby,
    Buffering,
    On,
    #[serde(other)]
    Unverified,
}

impl Playback {
    fn idle(self) -> bool {
        matches!(self, Self::Idle | Self::Off | Self::Standby)
    }
    fn clip(self) -> Option<&'static str> {
        Some(match self {
            Self::Playing => "bedroom_playing",
            Self::Paused => "bedroom_paused",
            Self::Idle | Self::Standby => "bedroom_idle",
            Self::Off => "bedroom_off",
            Self::Buffering => "bedroom_buffering",
            Self::On => "bedroom_on",
            Self::Unverified => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize)]
struct State {
    // Ignore optional title/app metadata. Confirmation only speaks fixed state.
    state: Option<Playback>,
    volume_pct: Option<u8>,
    muted: Option<bool>,
}

impl State {
    fn reply(self, intent: &Bedroom) -> Option<Reply> {
        match intent {
            Bedroom::Read(Question::Volume)
            | Bedroom::SetVolume(_)
            | Bedroom::VolumeUp
            | Bedroom::VolumeDown => self.volume_pct.filter(|&p| p <= 100).map(Reply::Volume),
            Bedroom::SetMute(_) => self.muted.map(|m| {
                Reply::Clip(if m {
                    "bedroom_muted"
                } else {
                    "bedroom_unmuted"
                })
            }),
            Bedroom::Announce(_) => None,
            _ => self.state.and_then(Playback::clip).map(Reply::Clip),
        }
    }

    fn expected(self, intent: &Bedroom, noop: bool) -> bool {
        match intent {
            Bedroom::Read(_) => true,
            Bedroom::SetVolume(n) => self.volume_pct == Some(*n),
            Bedroom::VolumeUp => noop && self.volume_pct == Some(100),
            Bedroom::VolumeDown => noop && self.volume_pct == Some(0),
            Bedroom::SetMute(muted) => self.muted == Some(*muted),
            Bedroom::Pause => self
                .state
                .is_some_and(|state| state == Playback::Paused || (noop && state.idle())),
            Bedroom::Stop => self.state.is_some_and(Playback::idle),
            Bedroom::Play => self.state == Some(Playback::Playing),
            Bedroom::Announce(_) => false,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::bridge) enum Reply {
    Clip(&'static str),
    Volume(u8),
}

impl Reply {
    pub(super) fn clips(self) -> Vec<String> {
        match self {
            Self::Clip(name) => vec![name.into()],
            Self::Volume(n) => vec!["bedroom_volume".into(), n.to_string(), "percent".into()],
        }
    }
}

#[derive(Deserialize)]
struct Entity {
    status: Status,
    before: Option<State>,
    after: Option<State>,
}

#[derive(Deserialize)]
pub(super) struct Response {
    api_version: u8,
    status: Status,
    #[serde(default)]
    entities: Vec<Entity>,
    code: Option<String>,
}

impl Response {
    fn consistent(&self) -> bool {
        self.api_version == VERSION
            && match self.entities.as_slice() {
                [] => true,
                [entity] => entity.status == self.status,
                _ => false,
            }
    }

    fn entity(&self) -> Option<&Entity> {
        let [entity] = self.entities.as_slice() else {
            return None;
        };
        (self.consistent()).then_some(entity)
    }

    fn verified_state(&self) -> Option<State> {
        if self.status == Status::Done {
            self.entity()?.after
        } else {
            None
        }
    }
}

impl Entity {
    fn step_matches(&self, intent: &Bedroom, noop: bool) -> bool {
        let Some(before) = self.before.and_then(|s| s.volume_pct).filter(|p| *p <= 100) else {
            return false;
        };
        let Some(after) = self.after.and_then(|s| s.volume_pct).filter(|p| *p <= 100) else {
            return false;
        };
        match (intent, noop) {
            (Bedroom::VolumeUp, false) => after > before,
            (Bedroom::VolumeDown, false) => after < before,
            (Bedroom::VolumeUp, true) => before == 100 && after == 100,
            (Bedroom::VolumeDown, true) => before == 0 && after == 0,
            _ => false,
        }
    }

    fn matches(&self, intent: &Bedroom, noop: bool) -> bool {
        match intent {
            Bedroom::VolumeUp | Bedroom::VolumeDown => self.step_matches(intent, noop),
            _ => self.after.is_some_and(|s| s.expected(intent, noop)),
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(super) enum Outcome {
    Confirmed(Reply),
    Uncertain(Option<Reply>),
    AnnouncementAccepted,
    AnnounceUnavailable,
    Failed,
}

pub(super) async fn result(
    intent: &Bedroom,
    response: Option<Response>,
    verify: impl AsyncFnOnce() -> Option<Response>,
) -> Outcome {
    let mut noop = false;
    if let Some(response) = response.filter(Response::consistent) {
        if matches!(intent, Bedroom::Announce(_)) {
            match response.status {
                Status::Accepted => return Outcome::AnnouncementAccepted,
                Status::Failed if response.code.as_deref() == Some("announce_unavailable") => {
                    return Outcome::AnnounceUnavailable;
                }
                _ => {}
            }
        }
        match response.status {
            Status::Done => {
                if let Some(reply) = response
                    .entity()
                    .filter(|row| row.matches(intent, false))
                    .and_then(|row| row.after?.reply(intent))
                {
                    return Outcome::Confirmed(reply);
                }
            }
            Status::Noop => {
                noop = response
                    .entity()
                    .is_some_and(|row| row.matches(intent, true));
            }
            Status::Failed | Status::Refused => return Outcome::Failed,
            _ => {}
        }
    }
    if !intent.writes() {
        return Outcome::Failed;
    }
    let state = verify().await.and_then(|r| r.verified_state());
    let reply = state.and_then(|s| s.reply(intent));
    if noop
        && let (Some(state), Some(reply)) = (state, reply)
        && state.expected(intent, true)
    {
        return Outcome::Confirmed(reply);
    }
    // A read describes the present state. It cannot prove a previous payload,
    // relative volume step or playback operation was applied.
    Outcome::Uncertain(reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::selene_api::intent::{Action, Intent, Phrase, Target};
    use std::cell::Cell;

    fn parse_voice(raw: &str) -> Option<Intent> {
        super::super::intent::parse(raw, Some("hello_meta"))
    }

    #[test]
    fn grammar_keeps_speaker_permissions_narrow() {
        for (raw, want) in [
            ("pause the bedroom speaker.", Bedroom::Pause),
            ("resume the upstairs speaker", Bedroom::Play),
            ("play Google Home upstairs", Bedroom::Play),
            ("stop Bedroom Home X", Bedroom::Stop),
            (
                "set the upstairs speaker volume to 0 percent",
                Bedroom::SetVolume(0),
            ),
            (
                "set bedroom speaker volume to 100%",
                Bedroom::SetVolume(100),
            ),
            ("bedroom speaker volume up", Bedroom::VolumeUp),
            ("upstairs speaker volume down", Bedroom::VolumeDown),
            ("mute the bedroom speaker", Bedroom::SetMute(true)),
            ("unmute upstairs speaker", Bedroom::SetMute(false)),
            (
                "what's playing upstairs?",
                Bedroom::Read(Question::Playback),
            ),
            (
                "Is the bedroom speaker playing?",
                Bedroom::Read(Question::Playback),
            ),
            (
                "What's the bedroom speaker's volume?",
                Bedroom::Read(Question::Volume),
            ),
        ] {
            assert_eq!(parse_voice(raw), Some(Intent::Bedroom(want)), "{raw}");
        }
        assert_eq!(
            parse_voice("turn off Baby Light"),
            Some(Intent::Ha(Target::Baby, Action::TurnOff, None))
        );
        for raw in [
            "turn on the bedroom light",
            "pause bedroom light",
            "pause the living room speaker",
            "play the brush-teeth song upstairs",
            "play music on the bedroom speaker",
            "pause the bedroom speaker and mute it",
            "turn off Baby Light then pause the upstairs speaker",
            "set bedroom speaker volume to 101 percent",
            "set bedroom speaker volume to -1 percent",
            "what's playing in the living room",
            "announce Dinner downstairs",
            "announce upstairs Dinner upstairs",
            "announce upstairs Dinner and turn off Baby Light",
            "announce upstairs Dinner. Pause the bedroom speaker.",
            "announce upstairs $(whoami)",
            "announce upstairs dinner; echo goodbye",
            "announce upstairs dinner\nstop the bedroom speaker",
        ] {
            assert_eq!(parse_voice(raw), None, "{raw}");
        }
    }

    #[test]
    fn announcement_payload_is_bounded_case_preserved_and_redacted_in_debug() {
        for raw in [
            "Hello Meta, announce Dinner at Seven upstairs.",
            "announce upstairs Dinner at Seven",
        ] {
            let Some(Intent::Bedroom(intent)) = parse_voice(raw) else {
                panic!("valid announcement did not match")
            };
            assert_eq!(
                intent.wire(),
                ("announce", Some(json!({"text":"Dinner at Seven"})))
            );
            assert_eq!(intent.announcement_chars(), Some(15));
            assert!(!format!("{intent:?}").contains("Dinner"));
        }
        let payload = "灯".repeat(200);
        let Some(Intent::Bedroom(intent)) = parse_voice(&format!("announce upstairs {payload}"))
        else {
            panic!("200 character announcement rejected")
        };
        assert_eq!(intent.announcement_chars(), Some(200));
        assert!(parse_voice(&format!("announce upstairs {payload}灯")).is_none());
        assert!(parse_voice("announce upstairs").is_none());
    }

    fn receipt(version: u8, status: &str, entity: Option<(&str, Value, Value)>) -> Response {
        let mut packet = json!({"api_version":version,"status":status,"before":"private summary","after":"private summary"});
        if let Some((status, before, after)) = entity {
            packet["entities"] =
                json!([{"entity_id":"mock.speaker","status":status,"before":before,"after":after}]);
        }
        serde_json::from_value(packet).unwrap()
    }

    fn receipt_state(status: &str, after: Value) -> Response {
        receipt(1, status, Some((status, after.clone(), after)))
    }

    #[tokio::test]
    async fn each_action_selects_a_verified_fixed_confirmation() {
        let no_read = async || panic!("verified result must not read again");
        for (intent, state, want) in [
            (
                Bedroom::Read(Question::Playback),
                json!({"state":"playing","media_title":"Private title","media_app":"Private app"}),
                Reply::Clip("bedroom_playing"),
            ),
            (
                Bedroom::Read(Question::Volume),
                json!({"state":"idle","volume_pct":30}),
                Reply::Volume(30),
            ),
            (
                Bedroom::SetVolume(100),
                json!({"volume_pct":100}),
                Reply::Volume(100),
            ),
            (
                Bedroom::Pause,
                json!({"state":"paused"}),
                Reply::Clip("bedroom_paused"),
            ),
            (
                Bedroom::Play,
                json!({"state":"playing"}),
                Reply::Clip("bedroom_playing"),
            ),
            (
                Bedroom::Stop,
                json!({"state":"idle"}),
                Reply::Clip("bedroom_idle"),
            ),
            (
                Bedroom::SetMute(true),
                json!({"muted":true}),
                Reply::Clip("bedroom_muted"),
            ),
            (
                Bedroom::SetMute(false),
                json!({"muted":false}),
                Reply::Clip("bedroom_unmuted"),
            ),
        ] {
            assert_eq!(
                result(&intent, Some(receipt_state("done", state)), no_read).await,
                Outcome::Confirmed(want)
            );
        }
        for (intent, percent) in [(Bedroom::VolumeUp, 35), (Bedroom::VolumeDown, 25)] {
            let receipt = receipt(
                1,
                "done",
                Some((
                    "done",
                    json!({"volume_pct":30}),
                    json!({"volume_pct":percent}),
                )),
            );
            assert_eq!(
                result(&intent, Some(receipt), no_read).await,
                Outcome::Confirmed(Reply::Volume(percent))
            );
        }
        let announcement = Bedroom::Announce(Announcement("Dinner".into()));
        for r in [
            receipt(1, "accepted", None),
            receipt(1, "accepted", Some(("accepted", json!(null), json!(null)))),
        ] {
            assert_eq!(
                result(&announcement, Some(r), no_read).await,
                Outcome::AnnouncementAccepted
            );
        }
        for volume in 0..=100 {
            assert_eq!(
                Phrase::Bedroom(Reply::Volume(volume)).clips(),
                [
                    "bedroom_volume".into(),
                    volume.to_string(),
                    "percent".into()
                ]
            );
        }
        assert!(Phrase::Silent.clips().is_empty());
    }

    #[tokio::test]
    async fn noop_requires_one_read_and_uncertain_reports_state_only() {
        for (intent, state, want) in [
            (
                Bedroom::Pause,
                json!({"state":"idle"}),
                Reply::Clip("bedroom_idle"),
            ),
            (
                Bedroom::Stop,
                json!({"state":"idle"}),
                Reply::Clip("bedroom_idle"),
            ),
            (
                Bedroom::VolumeUp,
                json!({"volume_pct":100}),
                Reply::Volume(100),
            ),
            (
                Bedroom::VolumeDown,
                json!({"volume_pct":0}),
                Reply::Volume(0),
            ),
            (
                Bedroom::SetMute(true),
                json!({"muted":true}),
                Reply::Clip("bedroom_muted"),
            ),
        ] {
            let reads = Cell::new(0);
            let result = result(
                &intent,
                Some(receipt_state("noop", state.clone())),
                async || {
                    reads.set(reads.get() + 1);
                    Some(receipt_state("done", state))
                },
            )
            .await;
            assert_eq!((result, reads.get()), (Outcome::Confirmed(want), 1));
        }
        for (intent, state, want) in [
            (
                Bedroom::VolumeUp,
                json!({"volume_pct":30}),
                Some(Reply::Volume(30)),
            ),
            (
                Bedroom::Play,
                json!({"state":"playing"}),
                Some(Reply::Clip("bedroom_playing")),
            ),
            (
                Bedroom::Announce(Announcement("Dinner".into())),
                json!({"state":"playing"}),
                None,
            ),
        ] {
            let reads = Cell::new(0);
            let result = result(&intent, Some(receipt(1, "unverified", None)), async || {
                reads.set(reads.get() + 1);
                Some(receipt_state("done", state))
            })
            .await;
            assert_eq!((result, reads.get()), (Outcome::Uncertain(want), 1));
        }
    }

    #[tokio::test]
    async fn inconsistent_receipts_and_step_direction_fail_closed() {
        for (version, before, status, after) in [
            (1, json!(null), "done", json!({"volume_pct":35})),
            (
                1,
                json!({"volume_pct":30}),
                "done",
                json!({"volume_pct":101}),
            ),
            (
                1,
                json!({"volume_pct":30}),
                "done",
                json!({"volume_pct":25}),
            ),
            (
                1,
                json!({"volume_pct":30}),
                "done",
                json!({"volume_pct":30}),
            ),
            (
                2,
                json!({"volume_pct":30}),
                "done",
                json!({"volume_pct":35}),
            ),
            (
                1,
                json!({"volume_pct":30}),
                "unverified",
                json!({"volume_pct":35}),
            ),
        ] {
            let r = receipt(version, "done", Some((status, before, after)));
            let reads = Cell::new(0);
            let outcome = result(&Bedroom::VolumeUp, Some(r), async || {
                reads.set(reads.get() + 1);
                None
            })
            .await;
            assert_eq!((outcome, reads.get()), (Outcome::Uncertain(None), 1));
        }
        assert!(serde_json::from_value::<Response>(json!({"status":"done"})).is_err());
        assert!(
            serde_json::from_value::<Response>(json!({"api_version":"1","status":"done"})).is_err()
        );
        assert_eq!(
            result(
                &Bedroom::Read(Question::Volume),
                Some(receipt_state(
                    "done",
                    json!({"state":"off","volume_pct":null,"muted":null})
                )),
                async || panic!("unavailable field must not retry")
            )
            .await,
            Outcome::Failed
        );
    }

    #[tokio::test]
    async fn accepted_announcement_rejects_contradictory_rows_and_unavailable_is_distinct() {
        let announcement = Bedroom::Announce(Announcement("Dinner".into()));
        for (version, top, status) in [
            (1, "accepted", "failed"),
            (1, "accepted", "unverified"),
            (1, "done", "done"),
            (2, "accepted", "accepted"),
        ] {
            let reads = Cell::new(0);
            let result = result(
                &announcement,
                Some(receipt(
                    version,
                    top,
                    Some((status, json!(null), json!(null))),
                )),
                async || {
                    reads.set(reads.get() + 1);
                    Some(receipt_state("done", json!({"state":"idle"})))
                },
            )
            .await;
            assert_eq!((result, reads.get()), (Outcome::Uncertain(None), 1));
        }
        let unavailable = serde_json::from_value(
            json!({"api_version":1,"status":"failed","code":"announce_unavailable"}),
        )
        .unwrap();
        assert_eq!(
            result(&announcement, Some(unavailable), async || panic!(
                "unavailable is terminal"
            ))
            .await,
            Outcome::AnnounceUnavailable
        );
        assert_eq!(
            result(
                &Bedroom::Play,
                Some(receipt_state("failed", json!({"state":"playing"}))),
                async || panic!("explicit failure is terminal")
            )
            .await,
            Outcome::Failed
        );
    }
}
