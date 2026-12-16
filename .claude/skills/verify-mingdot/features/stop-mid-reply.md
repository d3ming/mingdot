# Stop mid-reply

While Meta is talking, the user presses the action button or says the wake word again to end the
call. The reply should stop and the satellite should go idle at once.

## Sub-features

- `stop-trigger`: a `trigger stop` from the satellite that owns the call ends it. The bridge logs
  `Voice call stopped reason=trigger_stop:<source>`.
- `stop-fence`: no reply audio reaches the satellite after the stop.
- `stop-foreign`: a stop from a satellite that does not own the call is ignored. This one is not
  driven live; it is covered by the bridge's unit tests.

## How to get to it (user POV)

- Press the Dot's action button while Meta is speaking.
- Synthetic: the helper sends `{"type":"trigger","action":"stop","source":"wake_word","keyword":"hello_meta"}`.

## Driving it with drive.py

Preconditions:

- `doctor.py` prints `doctor: OK` and `busy ... idle`.

- **Ask for a long answer, then stop.** Run
  `uv run -q --with websockets --with pillow python -I "$S/drive.py" stop --run "$RUN" --stop-after-ms 1000`.
  It asks "Please tell me a long story about the moon, at least eight sentences.", waits for the
  first loud reply frame plus 1000 ms, and sends trigger stop.
- **Stop proof.** `stop_to_idle_ms` is 3000 or less. `socket_idle_reason` and
  `bridge.call_stopped_reason` both start with `trigger_stop`.
- **Fence proof.** `loud_after_stop_300ms` is 0 (the helper fails otherwise); `frames_after_stop` is 0 or close to it. In one run
  on 2026-12-15: idle 1 ms after the stop, 0 frames after the stop, reason `trigger_stop:wakeword`.
- **Proof.** Exit 0 with `"verdict": "PASS"`, plus `$RUN/stop-<HHMMSS>.bridge.log`.

## Gotchas

- The bridge spells the source as `wakeword` in the reason (`trigger_stop:wakeword`), while the
  protocol field is `wake_word`.
- If Meta answers in under a second, the stop can land after the reply ends. Keep the long-answer
  phrase, or lower `--stop-after-ms`.
- Frames already in flight may land within 300 ms of the stop. The helper fails only on loud frames
  later than that (`loud_after_stop_300ms`).
