# Dot satellite readiness

The Echo Dot should always be connected to the bridge with its on-device wake-word detector loaded,
so that "Hello Meta" in the room starts a call. This file checks readiness read-only. A real spoken
wake on the Dot needs a person in the room.

## Sub-features

- `dot-process`: `dotdot satellite run` is running on the Dot.
- `dot-connected`: the satellite's latest `Connected to bridge` is newer than its latest
  `Bridge connection lost`, and the bridge shows its Hello as connected.
- `dot-kws`: the latest `On-device sherpa-onnx wake-word detector ready` is newer than any
  `Wake-word engine unavailable`.
- `dot-wake`: a spoken "Hello Meta" logs `Wake word triggered keyword=hello_meta` on the Dot, then a
  `Voice call started source="wakeword"` line on the bridge. This needs a person and is not automated.

## How to get to it (user POV)

- Stand near the Dot and say "Hello Meta". The ring lights up and the Dot listens.
- Operator view: the Dot's log `/tmp/dotdot-satellite.log`, readable with `sudo -n` over SSH to
  `[deploy].ssh_host`.

## Driving it with dot_check.py

Preconditions:

- SSH to `[deploy].ssh_host` works with keys (BatchMode), and `sudo -n` can read the log.

- **Satellite side.** Run `python3 -I "$S/dot_check.py" --run "$RUN"`. Expect three PASS rows
  (`process`, `connected`, `kws_ready`) and `dot: OK`. The `info last wake` row shows the latest
  real wake.
- **Bridge side.** Run `python3 -I "$S/doctor.py"`. The `satellites` row lists `dot:<device_id> ...
  connected`. The device_id comes from `[satellite].device_id`.
- **Spoken wake (person needed).** Ask the person to say "Hello Meta" and a short question. Then
  rerun `dot_check.py` (the `last wake` time moves) and read the bridge log for
  `Voice call started source="wakeword"` followed by `call is live`.
- **Proof.** `$RUN/dot.json` and `$RUN/doctor.json`, both from the same run.

## Gotchas

- Never restart the satellite, edit its files or copy anything to it from this skill. Deploys are a
  separate, deliberate step.
- `kws_ready` compares only the latest lines in the log. After a restart that failed to load the
  library, the latest `unavailable` line is the newer one and the check fails, as it should.
- A muted Dot (`muted=true` in its Hello) is connected and ready but ignores the wake word. Read the
  `muted` field in the bridge's `Satellite Hello received` line before asking a person to speak.
- Never run any of this against the Echo Show. Its readiness is visible only in the bridge log's
  Hello lines.
