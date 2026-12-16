---
name: verify-mingdot
description: Prove Mingdot voice-bridge behavior on the live system. Drives the production bridge (launchd org.mingdot.bridge on this Mac) through its satellite WebSocket as the synthetic client mingdot-e2e, reads the bridge log for admission and stop timings, and checks the Echo Dot read-only over SSH. Use after deploying a bridge or satellite change, when a call feels slow or wrong, or when asked to verify, measure or prove a voice turn, a Meta hang-up, a trigger stop or Dot readiness.
---

# Verify Mingdot on the live system

Mingdot is a voice bridge. Satellites (an Echo Dot and an Echo Show) connect over WebSocket
(protocol in `src/protocol.rs`: hello/welcome, trigger start/stop, state, binary 20 ms 16 kHz
PCM uplink and downlink). The bridge opens a realtime voice call to Meta ("Muse") and relays audio
both ways. This repo verifies in production: the owner's rule is deploy to production and test
there, and live test calls need no approval.

Surfaces, in order of use:

1. The bridge's satellite WebSocket. Helpers connect as device_id `mingdot-e2e`, speak with macOS
   `say`, and read states and reply audio. This is the primary path.
2. The bridge log `.local/bridge.log` (timings, stop reasons, connected satellites).
3. The Echo Dot's own log, read-only over SSH.

Hard limits:

- **Never SSH to the Echo Show and never read its framebuffer.** It belongs to another operator.
  Observe the Show only through the bridge log. Do not run `tools/verify-show.py`'s `main()`.
- **The Dot is read-only.** Run only what `scripts/dot_check.py` runs. Never restart it or change
  files on it.
- **Nothing private goes into git.** Helpers read the bridge address, token and ssh host at run time
  from the primary checkout's gitignored `.local/config.local.toml` and `.local/.env`. Evidence goes
  to `.local/verify/<timestamp>/`, also gitignored. Never paste log lines, IPs, hostnames, device ids
  or tokens into tracked files, commits or PR text.
- Each live call takes 10-25 s and uses the shared Meta pairing. Keep to a handful of calls per run,
  and leave at least 3 s between calls.

All helpers live in `scripts/` next to this file. Below, `S` is that folder, for example:

```sh
S="$(git rev-parse --show-toplevel)/.claude/skills/verify-mingdot/scripts"
```

The helpers find `.local/` through `git rev-parse --git-common-dir`, so they work from any linked
worktree. Set `MINGDOT_ROOT=/path/to/primary/checkout` to override.

## Launch

For this live-first repo, launch means: confirm the live bridge is up and runs the build you expect.
You do not start a bridge.

- The bridge is launchd job `org.mingdot.bridge`, running `.local/dotdot bridge --config
  .local/config.local.toml --dotenv .local/.env` with working directory `.local/`. It logs to
  `.local/bridge.log` (stdout) and `.local/bridge.err`.
- Ready means `python3 -I "$S/doctor.py"` prints `doctor: OK`. The log line
  `dotdot bridge listening for satellite WebSocket connections addr=...` marks a start, and the
  helpers take the drive URL from it. A start is usable only after `Muse warm transport ready` and
  the satellites' `Satellite Hello received` lines follow it.
- Deploys stage the build as `dotdot.next`, run `strip -x`, then move it to `.local/dotdot`, so the
  ad-hoc code signature carries the id `dotdot.next`. `doctor.py` repeats that on each worktree's
  `target/release/dotdot` and names the checkout, branch and HEAD whose build matches the live sha256.
- Shipping a change (build, stage, `launchctl kickstart -k gui/$(id -u)/org.mingdot.bridge`, keep
  the previous binary as `.local/dotdot.prev-<sha8>`) is a deploy step, not part of this skill. After
  a deploy, run doctor with `--expect-commit <sha>`.
- Teardown: none. The live bridge stays up. Never stop or unload the launchd job as part of verifying.

**Isolated second bridge: refused.** It is possible in principle to start a second bridge on another
port with a copied config. But it would share the bridge's Meta pairing
(`[backends.muse_gadget_call].state_dir`, the same identity, conversation thread and SDK token), open
a second warm transport against the same account, and also run its own markets and Selene API
integrations. Two bridges calling Meta with one pairing can disturb the live Dot and Show, and that
cannot be checked without risking them. So do not double-drive. Verify against the live bridge, one
call at a time, after doctor reports `busy ... idle`. (This reasoning has not been tested by running
a second bridge.)

## Doctor

Read-only. Run it first, and again whenever anything looks off:

```sh
python3 -I "$S/doctor.py" [--run "$RUN"] [--expect-commit <sha>] [--checkout <dir>] [--satellites 2]
```

It prints one PASS/WARN/FAIL row per check, then `doctor: OK|FAIL url=ws://...:8765/ws`, and exits 0
when nothing FAILs. With `--run` it also writes `doctor.json`.

| check | passes when |
| --- | --- |
| launchd | `launchctl print gui/<uid>/org.mingdot.bridge` shows `state = running` and a pid |
| port | that pid owns the LISTEN socket on `[bridge].port` (`lsof -a -p <pid> -iTCP:<port>`) |
| build | live `.local/dotdot` sha256 equals a worktree's `target/release/dotdot` staged as `dotdot.next` and run through `strip -x`. WARN if none match, or if the matching checkout is dirty or its binary is older than HEAD. FAIL when `--expect-commit` is given and HEAD differs. |
| satellites | since the latest bridge start, at least N device_ids other than `mingdot-e2e` sent Hello and have not since disconnected or been replaced. The Dot's id is read from `[satellite].device_id` and shown as `dot:`, the Show as `other:`. |
| warm | `Muse warm transport ready` since start, later than any `warm transport build failed` |
| markets | a `Desk ... poll` line from the markets module since start, when `[markets].enabled` |
| busy | the latest `Voice call started` has a later `Voice call stopped`. WARN means a call is live: wait, and do not drive. |

The Dot side has its own read-only check:

```sh
python3 -I "$S/dot_check.py" [--run "$RUN"]
```

It runs `ps` and `sudo -n grep` on `/tmp/dotdot-satellite.log` through `[deploy].ssh_host`. It
passes when a `dotdot satellite run` process exists, the latest `Connected to bridge` is newer than
the latest `Bridge connection lost`, and the latest `wake-word detector ready` is newer than the
latest `Wake-word engine unavailable`. It writes `dot.json` with addresses redacted.

## Drive

Create one evidence folder per verification run, then drive one mode per call:

```sh
RUN=$(python3 -I "$S/mingdot_env.py" new-run <label>)   # prints .local/verify/<UTC stamp>-<label>
uv run -q --with websockets --with pillow python -I "$S/drive.py" question --run "$RUN"
uv run -q --with websockets --with pillow python -I "$S/drive.py" goodbye  --run "$RUN" [--phrase "..."]
uv run -q --with websockets --with pillow python -I "$S/drive.py" stop     --run "$RUN" [--stop-after-ms 1000]
```

`pillow` is needed only because `drive.py` imports this checkout's `tools/verify-show.py` for
`speech_frames`, `send_audio` and `collect_reply`. Run uv from inside the repo so its project
settings apply. Each run prints one JSON summary line and exits 0 (PASS), 1 (FAIL, with `problems`)
or 2 (BUSY: another satellite owned the turn and nothing was driven).

| mode | user journey | pass condition |
| --- | --- | --- |
| `question` | wake, ask "Please tell me one short fun fact about the moon.", hear the reply, walk away | a `call is live` line for this turn, and at least 20 loud reply frames |
| `goodbye` | say a farewell, Meta hangs up, the last words still play | socket idle reason `remote_stop` or `remote_end`, at least 20 loud frames before idle |
| `stop` | interrupt a long answer with the button or wake word | idle within 3 s of the stop, and bridge reason `trigger_stop:*` |

Timings are in milliseconds, measured on this Mac:

- `trigger_to_listening_ms`: trigger sent to `state: listening`. About 0, because the bridge says
  listening at the trigger and buffers speech while Meta admits the call.
- `speech_end_to_first_audio_ms`: last speech frame sent to the first reply frame with RMS of 300 or
  more.
- `trigger_to_first_audio_ms`: trigger to that first loud frame.
- From the bridge log: `call_is_live.admission_ms`, `.path` (`warm` or cold),
  `call_started.preroll_frames` and `.preroll_dropped`, `call_stopped_reason`, and Muse frame totals.

The Dot journey (wake word on the device itself) needs a person in the room. The helpers only check
that the Dot is ready (`dot_check.py`). See `features/dot-satellite.md`.

Feature recipes, preconditions and gotchas are in `features/README.md`. Read the matching file
before driving.

## Evidence

Each run folder `.local/verify/<UTC stamp>-<label>/` holds:

- `doctor.json`: every doctor check, the live sha256, and the matched checkout, branch and HEAD.
- `dot.json`: the Dot's process age and the latest connect and wake-word lines (addresses redacted).
- `<mode>-<HHMMSS>.json`: the phrase, every state the bridge sent with its ms offset, downlink and
  loud frame counts, timings, bridge fields and the verdict.
- `<mode>-<HHMMSS>.bridge.log`: the ANSI-stripped bridge log for that call's window, so each number
  can be checked against its source line.

Proof standards:

- Drive the real user path: a WebSocket satellite sending trigger, speech audio and stop. Do not use
  internal setters or test-only endpoints. `cargo test` is not live proof.
- Capture the action and the result: the states timeline on the socket and the bridge's own lines
  for the same call (`call is live`, `Voice call started`, `Voice call stopped reason=...`).
- Check the side effect, not only the socket: the bridge log must show the call opening and closing
  with the expected reason, and `cleanup.py` must show the client gone.
- No mocks. The Meta call is real. One `mingdot-e2e` call proves the bridge and Meta, not the Dot's
  or Show's microphone, wake-word worker or speaker. Say so when you report.
- Report raw numbers and the run folder path, not adjectives. Quote median and range over several
  runs only when you ran several.

## Cleanup

```sh
python3 -I "$S/cleanup.py" --run "$RUN"
```

- It sends SIGTERM (then SIGKILL) only to `drive.py` processes this run recorded in
  `drive-*.pid`. It never kills by name.
- It confirms every `mingdot-e2e` client since the run began has disconnected and that calls
  started equals calls stopped, so the bridge is free for the Dot and the Show.
- It removes pid files only. It lists the evidence it kept, and exits 1 if the folder is empty.
- The live bridge, the Dot and the Show are never touched. The rendered speech lives in a temporary
  folder that `say` and `afconvert` use and that is deleted automatically.
- If a driver is stuck, closing its socket ends the call (`reason=satellite_disconnected`). After
  cleanup, `doctor.py` should show `busy ... idle`.

## Helpers

| script | runs with | purpose |
| --- | --- | --- |
| `scripts/mingdot_env.py new-run [label]` / `url` | `python3 -I` | make an evidence folder / print the drive URL |
| `scripts/doctor.py` | `python3 -I` | read-only bridge health and build identity |
| `scripts/dot_check.py` | `python3 -I` | read-only Dot readiness over SSH |
| `scripts/drive.py MODE --run DIR` | `uv run -q --with websockets --with pillow python -I` | one live turn: `question`, `goodbye`, `stop` |
| `scripts/cleanup.py --run DIR` | `python3 -I` | stop this run's drivers, confirm the bridge is free, keep the evidence |

Each script's `--help` repeats its contract. All but `drive.py` use only the standard library.
