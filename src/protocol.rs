use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const PROTOCOL_VERSION: u32 = 1;
pub const DEFAULT_SAMPLE_RATE: u32 = 16_000;
pub const NATIVE_MUSE_SAMPLE_RATE: u32 = 24_000;
pub const DEFAULT_CHANNELS: u16 = 1;
pub const DEFAULT_FRAME_MS: u32 = 20;
pub const DEFAULT_FRAME_BYTES: usize = 640; // 320 samples * 2 bytes (s16le)
pub const AUDIO_HEADER_BYTES: usize = 5;

pub const FRAME_TYPE_UPLINK_PCM: u8 = 0x01;
pub const FRAME_TYPE_DOWNLINK_PCM: u8 = 0x02;
pub const FRAME_TYPE_DOWNLINK_PCM_24K: u8 = 0x03;

/// Feature names a satellite lists in `Hello.features`. Satellites in the field
/// send these exact strings; never rename one.
pub mod feature {
    /// The satellite levels its own uplink, so the bridge adds no gain.
    pub const UPLINK_LEVELED_V1: &str = "uplink_leveled_v1";
    /// The satellite owns its audible/echo gate, so the bridge forwards every downlink frame.
    pub const SHOW_AUDIBLE_GATE_V1: &str = "show_audible_gate_v1";
    /// The satellite plays replies with the 2 s reply pause.
    pub const REPLY_PAUSE_2S_V1: &str = "reply_pause_2s_v1";
    pub const REPLY_INTERRUPT_V1: &str = "reply_interrupt_v1";
    pub const REPLY_INTERRUPT_V2: &str = "reply_interrupt_v2";
    pub const DEVICE_VOLUME_V1: &str = "device_volume_v1";
    pub const DESK_MARKETS_V1: &str = "desk_markets_v1";
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ProtocolError {
    #[error("audio frame too short ({0} bytes; need at least {AUDIO_HEADER_BYTES})")]
    FrameTooShort(usize),
    #[error("unknown audio frame type 0x{0:02x}")]
    UnknownFrameType(u8),
    #[error("invalid JSON control message: {0}")]
    InvalidJson(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioFrameKind {
    Uplink,
    Downlink,
    Downlink24k,
}

impl AudioFrameKind {
    pub fn as_byte(self) -> u8 {
        match self {
            Self::Uplink => FRAME_TYPE_UPLINK_PCM,
            Self::Downlink => FRAME_TYPE_DOWNLINK_PCM,
            Self::Downlink24k => FRAME_TYPE_DOWNLINK_PCM_24K,
        }
    }

    pub fn from_byte(b: u8) -> Result<Self, ProtocolError> {
        match b {
            FRAME_TYPE_UPLINK_PCM => Ok(Self::Uplink),
            FRAME_TYPE_DOWNLINK_PCM => Ok(Self::Downlink),
            FRAME_TYPE_DOWNLINK_PCM_24K => Ok(Self::Downlink24k),
            other => Err(ProtocolError::UnknownFrameType(other)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioFrame {
    pub kind: AudioFrameKind,
    pub seq: u32,
    pub pcm: Vec<u8>,
}

impl AudioFrame {
    pub fn encode(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(AUDIO_HEADER_BYTES + self.pcm.len());
        buf.push(self.kind.as_byte());
        buf.extend_from_slice(&self.seq.to_be_bytes());
        buf.extend_from_slice(&self.pcm);
        buf
    }

    pub fn decode(data: &[u8]) -> Result<Self, ProtocolError> {
        if data.len() < AUDIO_HEADER_BYTES {
            return Err(ProtocolError::FrameTooShort(data.len()));
        }
        let kind = AudioFrameKind::from_byte(data[0])?;
        let seq = u32::from_be_bytes([data[1], data[2], data[3], data[4]]);
        Ok(Self {
            kind,
            seq,
            pcm: data[AUDIO_HEADER_BYTES..].to_vec(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioFormat {
    pub encoding: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub frame_ms: u32,
}

impl Default for AudioFormat {
    fn default() -> Self {
        Self {
            encoding: "pcm_s16le".to_string(),
            sample_rate: DEFAULT_SAMPLE_RATE,
            channels: DEFAULT_CHANNELS,
            frame_ms: DEFAULT_FRAME_MS,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    #[default]
    Idle,
    Connecting,
    Listening,
    Speaking,
    Error,
}

impl SessionState {
    pub fn is_active(self) -> bool {
        matches!(self, Self::Connecting | Self::Listening | Self::Speaking)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Connecting => "connecting",
            Self::Listening => "listening",
            Self::Speaking => "speaking",
            Self::Error => "error",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerAction {
    Start,
    Stop,
    Toggle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerSource {
    Button,
    WakeWord,
    /// The satellite's own call-length cap fired; no one pressed anything.
    CallLimit,
}

impl TriggerSource {
    /// Label used in bridge logs and stop reasons (`trigger_stop:<label>`).
    pub fn label(self) -> &'static str {
        match self {
            Self::Button => "button",
            Self::WakeWord => "wakeword",
            Self::CallLimit => "call_limit",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplyInterruptStatus {
    /// Output for this epoch was discarded. The microphone and call stay live.
    /// This does not claim cancellation of provider-side work.
    LocalOnly,
    Superseded,
    Unsupported,
    /// The bridge fenced reply audio and is ending the backend call. A
    /// terminal `state: idle` follows on the same socket.
    CallClosed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceVolumeAction {
    Read,
    Set,
    Step,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceVolumeStatus {
    Done,
    Noop,
    Failed,
    Uncertain,
    Superseded,
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeVolume {
    pub step: u8,
    pub steps: u8,
    pub output_muted: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlMessage {
    Hello {
        protocol_version: u32,
        device_id: String,
        muted: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        accepts_downlink_24k: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        features: Vec<String>,
        #[serde(default)]
        audio_format: AudioFormat,
    },
    Welcome {
        protocol_version: u32,
        backend: String,
        session_state: SessionState,
        #[serde(default)]
        audio_format: AudioFormat,
    },
    ReplyContext {
        call_id: u64,
        reply_epoch: u64,
    },
    ReplyInterrupt {
        request_id: u64,
        call_id: u64,
        reply_epoch: u64,
    },
    ReplyInterruptResult {
        request_id: u64,
        call_id: u64,
        reply_epoch: u64,
        status: ReplyInterruptStatus,
    },
    DeviceVolumeRequest {
        call_id: u64,
        request_id: u64,
        action: DeviceVolumeAction,
        #[serde(skip_serializing_if = "Option::is_none")]
        value: Option<i16>,
    },
    DeviceVolumeResult {
        call_id: u64,
        request_id: u64,
        status: DeviceVolumeStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<NativeVolume>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<NativeVolume>,
    },
    Trigger {
        action: TriggerAction,
        source: TriggerSource,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        keyword: Option<String>,
    },
    Mute {
        muted: bool,
    },
    State {
        state: SessionState,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    Earcon {
        name: String,
    },
    Ping {
        ts: f64,
    },
    Pong {
        ts: f64,
    },
    Error {
        code: String,
        message: String,
    },
}

impl ControlMessage {
    pub fn to_json(&self) -> Result<String, ProtocolError> {
        serde_json::to_string(self).map_err(|e| ProtocolError::InvalidJson(e.to_string()))
    }

    pub fn from_json(raw: &str) -> Result<Self, ProtocolError> {
        serde_json::from_str(raw).map_err(|e| ProtocolError::InvalidJson(e.to_string()))
    }
}

pub fn compute_pcm16_rms(pcm: &[u8]) -> f64 {
    let sample_count = pcm.len() / 2;
    if sample_count == 0 {
        return 0.0;
    }
    let mut sum_sq = 0.0_f64;
    for chunk in pcm.as_chunks::<2>().0 {
        let sample = i16::from_le_bytes(*chunk) as f64;
        sum_sq += sample * sample;
    }
    (sum_sq / sample_count as f64).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_binary_audio_frames() {
        let frame = AudioFrame {
            kind: AudioFrameKind::Uplink,
            seq: 42,
            pcm: vec![1, 2, 3, 4],
        };
        let encoded = frame.encode();
        assert_eq!(encoded.len(), 9);
        assert_eq!(encoded[0], FRAME_TYPE_UPLINK_PCM);
        assert_eq!(AudioFrame::decode(&encoded).unwrap(), frame);
    }

    #[test]
    fn roundtrips_control_messages() {
        let msg = ControlMessage::Trigger {
            action: TriggerAction::Start,
            source: TriggerSource::WakeWord,
            keyword: Some("hey_muse".to_string()),
        };
        let raw = msg.to_json().unwrap();
        assert!(raw.contains("\"type\":\"trigger\""));
        assert!(raw.contains("\"keyword\":\"hey_muse\""));
        assert_eq!(ControlMessage::from_json(&raw).unwrap(), msg);

        // The satellite's call-length cap has its own wire value and log label.
        let cap = ControlMessage::Trigger {
            action: TriggerAction::Stop,
            source: TriggerSource::CallLimit,
            keyword: None,
        };
        assert_eq!(
            cap.to_json().unwrap(),
            r#"{"type":"trigger","action":"stop","source":"call_limit"}"#
        );
        assert_eq!(TriggerSource::CallLimit.label(), "call_limit");
        assert_eq!(TriggerSource::Button.label(), "button");
        assert_eq!(TriggerSource::WakeWord.label(), "wakeword");

        // Legacy Trigger without keyword field still deserializes cleanly.
        let legacy = r#"{"type":"trigger","action":"toggle","source":"button"}"#;
        assert_eq!(
            ControlMessage::from_json(legacy).unwrap(),
            ControlMessage::Trigger {
                action: TriggerAction::Toggle,
                source: TriggerSource::Button,
                keyword: None,
            }
        );
    }

    /// outside-value: the Hello a deployed Echo Show sends and the Welcome the
    /// bridge answers with, written out by hand. Field satellites match on these
    /// exact bytes, so a rename or reorder must fail here.
    #[test]
    fn hello_and_welcome_wire_format_is_pinned() {
        let hello = r#"{"type":"hello","protocol_version":1,"device_id":"echo-show-test","muted":false,"accepts_downlink_24k":true,"features":["uplink_leveled_v1","show_audible_gate_v1","reply_pause_2s_v1","reply_interrupt_v1","reply_interrupt_v2","device_volume_v1","desk_markets_v1"],"audio_format":{"encoding":"pcm_s16le","sample_rate":16000,"channels":1,"frame_ms":20}}"#;
        let ControlMessage::Hello { features, .. } = ControlMessage::from_json(hello).unwrap()
        else {
            panic!("not a hello");
        };
        let named = [
            feature::UPLINK_LEVELED_V1,
            feature::SHOW_AUDIBLE_GATE_V1,
            feature::REPLY_PAUSE_2S_V1,
            feature::REPLY_INTERRUPT_V1,
            feature::REPLY_INTERRUPT_V2,
            feature::DEVICE_VOLUME_V1,
            feature::DESK_MARKETS_V1,
        ];
        assert_eq!(features, named);
        let rebuilt = ControlMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            device_id: "echo-show-test".into(),
            muted: false,
            accepts_downlink_24k: true,
            features: named.iter().map(|f| (*f).into()).collect(),
            audio_format: AudioFormat::default(),
        };
        assert_eq!(rebuilt.to_json().unwrap(), hello);

        let welcome = ControlMessage::Welcome {
            protocol_version: PROTOCOL_VERSION,
            backend: "muse-gadget-call".into(),
            session_state: SessionState::Idle,
            audio_format: AudioFormat::default(),
        };
        assert_eq!(
            welcome.to_json().unwrap(),
            r#"{"type":"welcome","protocol_version":1,"backend":"muse-gadget-call","session_state":"idle","audio_format":{"encoding":"pcm_s16le","sample_rate":16000,"channels":1,"frame_ms":20}}"#
        );
    }

    #[test]
    fn computes_rms_for_silence_and_tone() {
        assert_eq!(compute_pcm16_rms(&[0u8; 640]), 0.0);
        let mut loud = Vec::with_capacity(640);
        for _ in 0..320 {
            loud.extend_from_slice(&1000i16.to_le_bytes());
        }
        assert!((compute_pcm16_rms(&loud) - 1000.0).abs() < 1e-6);
    }
}
