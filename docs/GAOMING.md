# Gaoming API

Gaoming API recognizes a small set of spoken controls before Mingdot opens a Muse
call. It is off by default. The satellite and its hardware mute keep their
existing controls. The bridge needs a pinned Muse thread because unrecognized
utterances still use that thread and its server admission check.

## Provision on the bridge

For a new installation on an Apple Silicon Mac, put the private runtime under
`~/.local/share/mingdot/gaoming` and keep the directory owner-only. The Bedroom
controls use `pcm-v2`. The previous `pcm-v1` bundle can stay in place for
rollback.

Use `[gaoming]` for new configs. Existing `[selene_api]` and `[fast_path]`
sections still work. Supply exactly one spelling. Keep the existing
`runtime_dir` and its `enabled` marker when upgrading so the model, audio
cache, and disarm state carry forward. New installations can use the directory
shown below. Existing `SELENE_API_TEST_*` fixture variables remain aliases for
`GAOMING_TEST_*`. The canonical variables take precedence.

```sh
umask 077
runtime="$HOME/.local/share/mingdot/gaoming"
mkdir -p "$runtime"
uv venv --python 3.13 "$runtime/venv"
uv pip install --python "$runtime/venv/bin/python" \
  'mlx-whisper==0.4.3' 'mlx==0.32.5' 'numpy==2.5.5'
python3 scripts/prepare-gaoming-audio.py "$runtime"
```

Place `config.json` and `weights.safetensors` from an approved local
`mlx-community/whisper-large-v3-turbo` snapshot in `$runtime/model`. The worker
takes an explicit local directory and runs offline. To rebuild, stage the same
pinned model revision and dependencies locally. Recreate the PCM cache from the
script while the bridge is disabled. Move an existing `pcm-v2` bundle aside
before rebuilding that version. The cache holds 16 kHz mono signed 16-bit PCM and is
loaded at startup. Bump the cache directory version when the clip contract changes.

Mingdot is a Gaoming API client. Gaoming Home owns the canonical contract and
household vocabulary. The bridge's deterministic Rust grammar adapts that
vocabulary locally, without a runtime dependency or network request to resolve
an intent. The executor host owns grants, policy enforcement and Home Assistant
credentials. Set the permitted OpenSSH destination in your private bridge
configuration and verify its host key before use. The bridge uses the
existing executor stream and the separate Dot volume stream over SSH.
The executor request envelope and `mingdot-bridge` audit caller stay the same.
The volume stream uses the same native Nura state, protected FIFO and
acknowledgement as the `dotdot volume` CLI. It requires the existing
Dot deployment login and non-interactive sudo. There are no additional
listeners or credentials to provision.

## Arm a coordinated trial

Set the following values in the ignored bridge config. Use real absolute paths
and your existing SSH alias. Keep the arming file absent during provisioning.

```toml
[gaoming]
enabled = true
runtime_dir = "/absolute/path/to/runtime"
python = "/absolute/path/to/runtime/venv/bin/python"
model_dir = "/absolute/path/to/runtime/model"
ha_ssh_host = "configured-ha-ssh-alias"
```

At Dot Idle, restart only the existing bridge and confirm the same Dot
reauthenticates. Wait for `Gaoming API offline ASR warmed` in the bridge log. An
unavailable recognizer follows the normal pinned Muse route. The bridge
restarts failed workers with a three-second retry pause. Normal traffic uses
Muse until the operator creates the private `enabled` file.

```sh
touch "$runtime/enabled"  # only during the approved spoken trial
rm -f "$runtime/enabled" # disarm immediately without a restart
```

The arming file is checked during capture and again immediately before issuing a
write. Disarming takes effect for new work and cannot undo requests already
dispatched. To turn the feature fully off, disarm first, restore
`[gaoming].enabled = false`, and restart the bridge at Dot Idle.

Start the spoken trial with read-only phrases such as “What is the volume?”
and “Is the office light on?” Check the spoken response and bridge timing
receipt. Then verify an explicitly approved reversible light or volume test
and restore its baseline. Use an unrecognized phrase to check that it reaches
the pinned Muse side chat. Hardware mute and the Action button should still
stop preflight. If an issued write cannot be verified, the bridge reads state
once and speaks a short failure or partial result. It does not replay that
utterance to Muse or send the write again.

## Supported phrases

- Turn or switch Kitchen, Island, Office, Daisy, Baby or Garage Light on or
  off. Both word orders work. “Kitchen lights” addresses Kitchen and Island
  together. The same targets support explicit on/off and state questions.
- Set a light's brightness to an integer percentage from 0 to 100. Garage
  brightness goes to the normal fallback because Garage Light is a switch.
- Ask for the volume, set a numeric percentage, or say “volume up” or
  “volume down” for one of Nura's 30 hardware steps. Short phrases can fall
  back if the recognizer cannot establish confidence. Dot hardware mic mute
  remains under the physical control.

### Bedroom Home X

The only speaker alias group is “bedroom speaker,” “upstairs speaker,” “Google
Home upstairs,” and “Bedroom Home X.” These names all target the same mapped
Home Assistant device. Bedroom Light and Living Room Speaker are outside this
grant. Baby Light keeps its existing light commands. See the
[executor contract](#bedroom-executor-contract) for the wire format.

- Pause, resume, play, or stop the speaker. “Play the bedroom speaker” resumes
  the existing media session. Named tracks and music requests use the existing
  fallback.
- Set speaker volume to an integer percentage from 0 to 100, adjust it one
  step up or down, or ask for the current volume.
- Mute or unmute the Bedroom speaker output. These commands address Home X.
- Ask “what's playing upstairs?” or “is the bedroom speaker playing?” Gaoming API
  speaks verified playback state. The executor may return a media title or app,
  but the bridge keeps it private and cannot voice arbitrary titles from its
  finite audio cache.
- Say “announce upstairs” followed by one short message, or put “upstairs”
  after the message. The message must contain 1–200 characters. Ambiguous,
  compound, shell-shaped, or overlong input uses the normal fallback.
  Announcement text only goes in the Bedroom executor's TTS parameter. An
  accepted receipt stays silent on the Dot and does not establish delivery.

### Bedroom executor contract

The mapped Home Assistant executor enforces the Bedroom contract over its
existing newline-delimited JSON stream. A request uses the existing `request_id`, `target`, `action`,
`requested_by`, optional `params`, and explicit write envelope. The requester
is `mingdot-bridge`. Bedroom requires a correlated response with numeric
`api_version: 1`. The human-readable top-level `before` and `after` summaries
are ignored. The verified snapshots are in the single entity row, with the
same status as the top-level receipt.

`set_volume` sends `params.volume_pct`, `set_mute` sends `params.muted`, and
`announce` sends `params.text`. Other actions are `read_state`,
`volume_up`, `volume_down`, `media_pause`, `media_play`, and `media_stop`.
A step needs an in-range before and after percentage with the expected
direction. Missing volume or mute is reported as unavailable. For a write
noop, the bridge reads once before speaking the verified state. An unverified
write also gets one read, and the bridge reports only the state it can confirm.
It never retries the write or reissues it to Muse. An announcement receipt
must be `accepted` with no contradictory entity status, and
`failed` with `code: announce_unavailable` is voiced as unavailable.
Timing logs retain the action category, outcome, timings and announcement
character count. Titles, app names and announcement text stay out of the logs.

## Endpoint and verification

The existing locally armed Connecting state opens the Dot microphone. The bridge
captures a bounded first turn off the WebSocket reader. After 440 ms of quiet or
at the capture deadline, the bridge decides whether to use offline final ASR or
fall back. ASR capture stops at 3.2 seconds. The bridge retains up to 256 KB of
original PCM while the pending turn resolves. If that replay cap is exceeded,
the pending turn ends without dispatch. The bridge defers to Muse when it detects
speech already queued after the first endpoint, a recognizer queue gap, low
write confidence, or an unmatched transcript. An utterance with a long pause
can form two speech turns. Time a natural compound utterance during the trial
before enabling this as a standing feature.

The bridge only speaks success from verified after-state. Home Assistant
idempotent or mixed-status replies trigger a single explicit state read
before confirmation. Brightness is compared within one percentage point.
Repeated writes within one second are rate-limited. The bridge holds Speaking
while it queues the paced confirmation PCM and gives the Dot time to play its
tail before Idle. No synchronous speech synthesis is on the command path.
`timings.jsonl` holds only categories, outcomes, and stage timings. It rotates
to `timings.previous.jsonl` at 256 KiB. No audio or transcript is kept there.

## Synthetic verification

Generate fixtures in a scratch directory. Use the private interpreter and model
from provisioning. The test uses a loopback simulated satellite and mock
executor, volume, and Muse peers, with the real offline recognizer and bridge
routing. It sends no production speech or requests.

```sh
scratch="$(mktemp -d)"
python3 scripts/prepare-gaoming-audio.py --test-fixtures "$scratch"
GAOMING_TEST_RUNTIME="$scratch" \
GAOMING_TEST_PYTHON="$runtime/venv/bin/python" \
GAOMING_TEST_MODEL="$runtime/model" \
cargo test synthetic_pcm_bridge_with_real_warm_asr -- --ignored --nocapture
```

The timed endpoint starts at the last PCM frame classified as speech. Timed
confirmation ends when the first PCM frame is queued. Fallback ends when the
bridge starts transferring buffered PCM to the mock Muse. These measurements
exclude physical capture and playback and real Muse admission latency.
