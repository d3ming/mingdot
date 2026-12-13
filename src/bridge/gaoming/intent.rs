//! Local, deterministic adapter for Gaoming Home vocabulary. The executor enforces grants.

use serde::Serialize;

use super::bedroom::{self, Bedroom, Reply};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::bridge) enum Target {
    Kitchen,
    Island,
    Office,
    Daisy,
    Baby,
    Garage,
    KitchenGroup,
}
impl Target {
    pub(in crate::bridge) fn from_words(words: &str) -> Option<Self> {
        Some(match words.trim_start_matches("the ") {
            "kitchen light" => Self::Kitchen,
            "island light" => Self::Island,
            "office light" => Self::Office,
            "daisy light" => Self::Daisy,
            "baby light" => Self::Baby,
            "garage light" => Self::Garage,
            "kitchen lights" => Self::KitchenGroup,
            _ => return None,
        })
    }
    pub(in crate::bridge) fn name(self) -> &'static str {
        match self {
            Self::Kitchen => "Kitchen Light",
            Self::Island => "Island Light",
            Self::Office => "Office Light",
            Self::Daisy => "Daisy Light",
            Self::Baby => "Baby Light",
            Self::Garage => "Garage Light",
            Self::KitchenGroup => "kitchen lights",
        }
    }
    pub(in crate::bridge) fn clip(self) -> &'static str {
        match self {
            Self::Kitchen => "kitchen",
            Self::Island => "island",
            Self::Office => "office",
            Self::Daisy => "daisy",
            Self::Baby => "baby",
            Self::Garage => "garage",
            Self::KitchenGroup => "group",
        }
    }
    pub(in crate::bridge) fn count(self) -> usize {
        if self == Self::KitchenGroup { 2 } else { 1 }
    }
    pub(in crate::bridge) const ALL: [Self; 7] = [
        Self::Kitchen,
        Self::Island,
        Self::Office,
        Self::Daisy,
        Self::Baby,
        Self::Garage,
        Self::KitchenGroup,
    ];
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::bridge) enum Action {
    ReadState,
    TurnOn,
    TurnOff,
    SetBrightness,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::bridge) enum Volume {
    Read,
    Set(u8),
    Step(i8),
}
#[derive(Debug, Eq, PartialEq)]
pub(in crate::bridge) enum Intent {
    Ha(Target, Action, Option<u8>),
    Volume(Volume),
    Bedroom(Bedroom),
}

impl Intent {
    pub(in crate::bridge) fn category(&self) -> &'static str {
        match self {
            Self::Ha(_, Action::ReadState, _) => "ha_read",
            Self::Ha(..) => "ha_write",
            Self::Volume(Volume::Read) => "volume_read",
            Self::Volume(_) => "volume_write",
            Self::Bedroom(Bedroom::Announce(_)) => "bedroom_announce",
            Self::Bedroom(Bedroom::Read(_)) => "bedroom_read",
            Self::Bedroom(_) => "bedroom_write",
        }
    }
    pub(in crate::bridge) fn writes(&self) -> bool {
        if let Self::Bedroom(intent) = self {
            return intent.writes();
        }
        matches!(
            self,
            Self::Ha(
                _,
                Action::TurnOn | Action::TurnOff | Action::SetBrightness,
                _
            ) | Self::Volume(Volume::Set(_) | Volume::Step(_))
        )
    }
    pub(in crate::bridge) fn announcement_chars(&self) -> Option<usize> {
        match self {
            Self::Bedroom(intent) => intent.announcement_chars(),
            _ => None,
        }
    }
}

pub(super) fn percent(words: &str) -> Option<u8> {
    let digits = words
        .strip_suffix(" percent")
        .or_else(|| words.strip_suffix('%'))?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u8>().ok().filter(|n| *n <= 100)
}

pub(in crate::bridge) fn parse(raw: &str, wake: Option<&str>) -> Option<Intent> {
    if let Some(intent) = bedroom::parse_announcement(raw, wake) {
        return Some(Intent::Bedroom(intent));
    }
    if !raw.is_ascii() || raw.len() > 160 {
        return None;
    }
    let normalized = raw
        .to_ascii_lowercase()
        .split_ascii_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let mut text = normalized.trim_end_matches(['.', '?', '!']);
    if let Some(wake) = wake {
        let wake = wake.replace('_', " ");
        if let Some(rest) = text
            .strip_prefix(&wake)
            .and_then(|s| s.strip_prefix([' ', ',']))
        {
            text = rest.trim_start();
        }
    }
    if let Some(intent) = bedroom::parse(text) {
        return Some(Intent::Bedroom(intent));
    }
    match text {
        "volume up" => return Some(Intent::Volume(Volume::Step(1))),
        "volume down" => return Some(Intent::Volume(Volume::Step(-1))),
        "what is the volume" | "what's the volume" => return Some(Intent::Volume(Volume::Read)),
        _ => {}
    }
    if let Some(value) = text
        .strip_prefix("set volume to ")
        .or_else(|| text.strip_prefix("set the volume to "))
    {
        return Some(Intent::Volume(Volume::Set(percent(value)?)));
    }
    if let Some(args) = text
        .strip_prefix("turn ")
        .or_else(|| text.strip_prefix("switch "))
    {
        for (word, action) in [("on", Action::TurnOn), ("off", Action::TurnOff)] {
            if let Some(target) = args
                .strip_prefix(word)
                .and_then(|s| s.strip_prefix(' '))
                .or_else(|| args.strip_suffix(word).and_then(|s| s.strip_suffix(' ')))
            {
                return Some(Intent::Ha(Target::from_words(target)?, action, None));
            }
        }
        return None;
    }
    if let Some(args) = text.strip_prefix("set ") {
        let (target, value) = args
            .split_once(" brightness ")
            .or_else(|| args.strip_prefix("brightness of ")?.split_once(" to "))?;
        let target = Target::from_words(target)?;
        if target == Target::Garage {
            return None;
        }
        return Some(Intent::Ha(
            target,
            Action::SetBrightness,
            Some(percent(value.strip_prefix("to ").unwrap_or(value))?),
        ));
    }
    let target = if let Some(args) = text
        .strip_prefix("is ")
        .or_else(|| text.strip_prefix("are "))
    {
        args.strip_suffix(" on")
            .or_else(|| args.strip_suffix(" off"))?
    } else {
        let args = text
            .strip_prefix("what's ")
            .or_else(|| text.strip_prefix("what is "))?;
        args.strip_suffix(" state")
            .or_else(|| args.strip_suffix(" status"))?
    };
    Some(Intent::Ha(
        Target::from_words(target)?,
        Action::ReadState,
        None,
    ))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::bridge) enum Phrase {
    Ha(Target, &'static str),
    Brightness(Target, u8),
    Volume(u8),
    Bedroom(Reply),
    BedroomUncertain(Reply),
    Silent,
    Failure,
    Partial,
}
impl Phrase {
    pub(in crate::bridge) fn clips(self) -> Vec<String> {
        match self {
            Self::Ha(target, state) => vec![target.clip().into(), state.into()],
            Self::Brightness(target, n) => vec![
                target.clip().into(),
                "brightness".into(),
                n.to_string(),
                "percent".into(),
            ],
            Self::Volume(n) => vec!["volume".into(), n.to_string(), "percent".into()],
            Self::Bedroom(reply) => reply.clips(),
            Self::BedroomUncertain(reply) => {
                let mut clips = vec!["failure".into()];
                clips.extend(reply.clips());
                clips
            }
            Self::Silent => Vec::new(),
            Self::Failure => vec!["failure".into()],
            Self::Partial => vec!["partial".into()],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_allowlist_rejects_compounds_and_non_control_speech() {
        for text in [
            "turn off Office Light",
            "switch the kitchen lights off",
            "turn Office Light on.",
            "Hello meta, switch on Baby Light!",
            "is Garage Light on?",
            "are the kitchen lights off?",
            "what's Daisy Light status?",
            "set Office Light brightness to 0 percent",
            "set brightness of the island light to 100%",
            "volume down",
            "volume up",
            "What is the volume?",
            "set volume to 21%",
        ] {
            assert!(parse(text, Some("hello_meta")).is_some(), "{text}");
        }
        for text in [
            "turn off Office Light; whoami",
            "turn on Office Light and turn off Baby Light",
            "turn off kitchen light. close the garage",
            "turn off Office Light && reboot",
            "turn off pantry light",
            "toggle Kitchen Light",
            "brighten office light",
            "set Garage Light brightness 30 percent",
            "set Office Light brightness 101 percent",
            "set Office Light brightness -1 percent",
            "set volume to 101%",
            "mute",
            "turn off all lights",
            "turn on heating",
            "turn on scene",
            "turn off music",
            "lock the door",
        ] {
            assert_eq!(parse(text, None), None, "{text}");
        }
    }
}
