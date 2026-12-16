# Question turn

A user wakes a satellite ("Hello Meta" or the action button), asks a question, and hears Meta's
spoken reply. The satellite should show Listening at once, and the reply should start soon after the
user stops speaking.

## Sub-features

- `turn-listening`: the bridge answers a start trigger with `state: listening` immediately, before
  Meta admits the call. Speech is buffered as pre-roll.
- `turn-admission`: Meta admits the call over the warm transport (`path="warm"`), and the bridge
  logs `admission_ms`.
- `turn-preroll`: speech sent before admission is forwarded (`preroll_frames` > 0,
  `preroll_dropped=0`).
- `turn-reply`: reply audio arrives as 16 kHz downlink frames, with `speaking`/`listening` states.

## How to get to it (user POV)

- Say "Hello Meta" near the Dot or the Show, then ask a question.
- Press the Dot's action button, then ask.
- Synthetic: any WebSocket satellite sending `trigger start` with `source: wake_word` and
  `keyword: hello_meta`. This is the path the helper drives.

## Driving it with drive.py

Preconditions:

- `doctor.py` prints `doctor: OK` and `busy ... idle`.
- `RUN` is a fresh folder from `mingdot_env.py new-run`.

- **Ask.** Run `uv run -q --with websockets --with pillow python -I "$S/drive.py" question --run "$RUN"`.
  It sends hello and trigger, waits for listening, streams "Please tell me one short fun fact about
  the moon." at real time plus 1 s of silence, and reads the reply until 1.5 s pass with no loud
  frame.
- **Read the timings.** The summary line has `trigger_to_listening_ms` (expect about 0),
  `speech_end_to_first_audio_ms` and `trigger_to_first_audio_ms`.
- **Read the bridge side.** `bridge.call_is_live.admission_ms` and `.path`,
  `bridge.call_started.preroll_frames` and `.preroll_dropped`.
- **Proof.** Exit 0 with `"verdict": "PASS"`. `$RUN/question-<HHMMSS>.json` holds the states timeline,
  and `$RUN/question-<HHMMSS>.bridge.log` holds the `call is live`, `Voice call started` and
  `Voice call stopped reason=satellite_disconnected` lines for the same call.
- **Compare.** For a speed change, run 3-5 turns before and after and compare medians. One run on
  2026-12-15 measured 4054 ms trigger to first audio, 1492 ms from speech end, admission 1066 ms
  (warm), and 56 pre-roll frames with none dropped.

## Gotchas

- The helper ends the turn by closing the socket, so the bridge's stop reason is
  `satellite_disconnected`. That is expected here, not a fault.
- `speech_end_to_first_audio_ms` is mostly Meta's think time and swings by several hundred ms between
  runs. Do not draw conclusions from one call.
- A `path` other than `warm` means the warm transport was not ready, and admission will be slower.
  Check doctor's `warm` row.
- The bridge allows one voice turn at a time. If the Dot or Show is mid-call, the helper gets
  `idle reason=bridge_busy` and exits 2.
- This measures the bridge and Meta, not a device's microphone, wake-word latency or speaker.
