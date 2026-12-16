# Mingdot verification map

This folder is the maintained source for verifying Mingdot's user-facing voice behavior on the live
system. Read this index before driving, then use the matching feature file as the recipe.

## Baseline preconditions

- The live bridge runs as launchd job `org.mingdot.bridge`, and `python3 -I "$S/doctor.py"` prints
  `doctor: OK` with `busy ... idle`. `$S` is `.claude/skills/verify-mingdot/scripts`.
- `.local/config.local.toml` and `.local/.env` exist in the primary checkout. `DOTDOT_E2E_TOKEN` or
  the `[bridge].auth_token_env` token is set.
- macOS `say` and `afconvert` work (helpers render speech to a file, never to the speaker).
- `uv` is on `PATH`.
- One evidence folder per run: `RUN=$(python3 -I "$S/mingdot_env.py" new-run <label>)`.
- Never drive while another satellite's call is live. Never SSH to the Echo Show.

## Driving conventions

- One live call at a time, at least 3 s apart, a handful per run.
- Drive through `drive.py` modes. It connects as `mingdot-e2e` and sends the protocol's own messages:
  `hello`, `trigger` with `start`/`stop`, `source: wake_word`, `keyword: hello_meta`, and binary
  uplink frames.
- Treat commands as literal. Change only `--phrase`, `--stop-after-ms` and `--run`.
- Exit code 2 (BUSY) means nothing was driven. Wait for doctor to show idle, then retry once.

## Proof and skip reporting

- Report the summary JSON numbers and the run folder path.
- Each proof includes the socket states timeline and the bridge's own lines for the same call
  (`<mode>-<HHMMSS>.bridge.log`).
- A synthetic call proves the bridge and Meta only. Do not report it as proof of the Dot's or the
  Show's microphone, wake word or speaker.
- Report a journey you could not run (no person at the Dot, bridge busy) with the command you tried
  and the unmet precondition. Do not count it as verified through another path.

## Feature entry contract

Each feature file starts with an H1 title and one paragraph describing the user-visible behavior,
then exactly four H2 sections in this order: `Sub-features`, `How to get to it (user POV)`,
`Driving it with drive.py` (or the named helper), and `Gotchas`.

## Features

- [Question turn](./question-turn.md): wake, ask, hear the reply. Timing from trigger and from speech
  end to first reply audio, with admission and pre-roll from the bridge log.
- [Meta hang-up](./meta-hangup.md): the user says goodbye, Meta ends the call, and the last reply
  still plays before idle.
- [Stop mid-reply](./stop-mid-reply.md): a trigger stop during a reply ends the call at once.
- [Dot satellite readiness](./dot-satellite.md): the Echo Dot is connected and its wake-word
  detector is loaded, checked read-only.
