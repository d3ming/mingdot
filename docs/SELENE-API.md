# Selene API

Selene API recognizes a small set of spoken controls before Mingdot opens a Muse
call. It is off by default. The satellite and its hardware mute keep their
existing controls. The bridge needs a pinned Muse thread because unrecognized
utterances still use that thread and its server admission check.

## Provision on the bridge

On an Apple Silicon Mac, put the private runtime under
`~/.local/share/mingdot/fast-path` and keep the directory owner-only. The runtime
directory, `enabled` arm file, and `pcm-v1` cache retain their original
names so the provisioned Python environment, model, and audio stay usable.

Mingdot accepts the old `[fast_path]` config section as an alias. Use
`[selene_api]` for new configs. A config with both sections is rejected,
even if they agree. The HA executor audit caller remains `mingdot-bridge`.

```sh
umask 077
runtime="$HOME/.local/share/mingdot/fast-path"
mkdir -p "$runtime"
uv venv --python 3.13 "$runtime/venv"
uv pip install --python "$runtime/venv/bin/python" \
  'mlx-whisper==0.4.3' 'mlx==0.32.5' 'numpy==2.5.5'
python3 scripts/prepare-selene-api-audio.py "$runtime"
```

Place `config.json` and `weights.safetensors` from an approved local
`mlx-community/whisper-large-v3-turbo` snapshot in `$runtime/model`. The worker
takes an explicit local directory and runs offline. To rebuild, stage the same
pinned model revision and dependencies locally. Recreate the PCM cache from the
script while the bridge is disabled. Move the old `pcm-v1` directory aside before
generating a replacement. The cache holds 16 kHz mono signed 16-bit PCM and is
loaded at startup. Bump the cache directory version when the clip contract changes.

Use the existing, known-host OpenSSH destination for the approved Zeph
executor. The bridge keeps a single executor stream and a volume-only stream
over existing SSH. The volume stream uses the same native Nura state, protected
FIFO and acknowledgement as the `dotdot volume` CLI. It requires the existing
Dot deployment login and non-interactive sudo. There are no additional
listeners or credentials to provision.

## Arm a coordinated trial

Set the following values in the ignored bridge config. Use real absolute paths
and your existing SSH alias. Keep the arming file absent during provisioning.

```toml
[selene_api]
enabled = true
runtime_dir = "/absolute/path/to/runtime"
python = "/absolute/path/to/runtime/venv/bin/python"
model_dir = "/absolute/path/to/runtime/model"
ha_ssh_host = "configured-ha-ssh-alias"
```

At Dot Idle, restart only the existing bridge and confirm the same Dot
reauthenticates. Wait for `Selene API offline ASR warmed` in the bridge log. An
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
`[selene_api].enabled = false`, and restart the bridge at Dot Idle.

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
  back if the recognizer cannot establish confidence. The grammar does not
  expose mute, toggle, locks, heating, media, or scenes.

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
python3 scripts/prepare-selene-api-audio.py --test-fixtures "$scratch"
SELENE_API_TEST_RUNTIME="$scratch" \
SELENE_API_TEST_PYTHON="$runtime/venv/bin/python" \
SELENE_API_TEST_MODEL="$runtime/model" \
cargo test synthetic_pcm_bridge_with_real_warm_asr -- --ignored --nocapture
```

The timed endpoint starts at the last PCM frame classified as speech. Timed
confirmation ends when the first PCM frame is queued. Fallback ends when the
bridge starts transferring buffered PCM to the mock Muse. These measurements
exclude physical capture and playback and real Muse admission latency.
