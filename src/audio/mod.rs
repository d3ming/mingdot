//! Audio helpers shared by the live call path and the optional voice backends.

mod resample;
mod vad;

pub use resample::resample_pcm16_linear;
pub use vad::{UtteranceVad, VadState};
