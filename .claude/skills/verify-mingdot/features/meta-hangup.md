# Meta hang-up

When the user says goodbye, Meta says a farewell and ends the call itself. The user should hear the
whole farewell before the satellite goes idle. The bridge drains the reply already in flight instead
of cutting it off at the hang-up.

## Sub-features

- `hangup-remote`: Meta ends the call. The bridge sends `state: idle` with reason `remote_stop` (or
  `remote_end`) and logs `Voice call stopped reason=remote_stop`.
- `hangup-drain`: the farewell's audio frames reach the satellite before idle. The last downlink frame
  arrives at or just before the idle state.

## How to get to it (user POV)

- During a call, say "Thank you, that is all for now. Goodbye!" or similar.
- Synthetic: the helper speaks that phrase as the call's only utterance.

## Driving it with drive.py

Preconditions:

- `doctor.py` prints `doctor: OK` and `busy ... idle`.

- **Say goodbye.** Run `uv run -q --with websockets --with pillow python -I "$S/drive.py" goodbye --run "$RUN"`.
  It keeps the socket open for up to 45 s, waiting for the bridge to send idle.
- **Hang-up proof.** The summary has `"socket_idle_reason": "remote_stop"` and
  `bridge.call_stopped_reason` `remote_stop`.
- **Drain proof.** `loud_frames` is 20 or more. `last_loud_ms` is before `idle_ms`.
  `$RUN/goodbye-<HHMMSS>.json` shows `speaking` before the final `idle`. In one run on 2026-12-15:
  94 loud frames, last loud at 6668 ms, idle at 7379 ms.
- **Proof.** Exit 0 with `"verdict": "PASS"`, plus the bridge log slice with the `Voice call stopped`
  line.

## Gotchas

- Meta decides whether to hang up. Some phrasings get a reply but no hang-up, and the helper then
  fails with `Meta did not hang up: idle reason None` after 45 s. Retry once with `--phrase
  "Goodbye, please end the call."` before calling it a regression.
- The idle reason on the socket and the bridge's stop reason should agree. If the socket says
  `idle_timeout`, the bridge timed out rather than Meta hanging up.
- Too few loud frames with `remote_stop` means the farewell was cut off: the drain broke.
