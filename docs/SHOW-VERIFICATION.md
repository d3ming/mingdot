# Agent-run Show verification

Start with the silent check. It needs no display, microphone, live bearer,
Show login, network service, speaker or household action. Keep the private
configuration, test audio, operator permits and receipts outside the checkout.
Use Python 3.11 or later, Go, the repo Rust toolchain and a local cache of
the pinned model and dependencies. The bridge and Show sources must match
the builds under evaluation. Record build revisions alongside artifact hashes.

```sh
uv run --offline --no-project --with sherpa-onnx==2.0.4 --with numpy==2.5.5 \
  --with pillow==13.0.0 --with websockets==17.4 \
  python tools/verify-show.py --regression --config "$PRIVATE_CONFIG"
```

The verifier prints one JSON object. A passing run returns 0. A failure or
missing prerequisite returns 1. An invalid command returns 2. The older
synthetic WebSocket and passive Show modes remain separate live checks.
They need explicit live authorization. Never use them for unattended CI.

| Command flag | Evidence |
| --- | --- |
| `--regression` | Four acoustic simulations, short negative replay, local bridge and native tests |
| `--regression --nightly` | Same, with at least one hour of negative PCM |
| `--promotion` | Repeats the long run and requires fresh physical receipts for the same hashes |
| `--acoustic` | One separately released, supervised speaker trial |

The deployment operator runs `--promotion` for every candidate before
promotion. Only a current exit 0 for those artifacts is eligible for review.
There is no automatic installation. The verifier cannot authorize a live
window. The public CI runs the Rust loopback tests and the Python gate tests.
Run the complete replay on the private bench, where the model and Linux VM
are available.

## Private setup

The mode 0600 JSON file maps each key to an absolute path.

| Key | Contents |
| --- | --- |
| `show` | Native Show source tree containing echod |
| `bundle` | Worker, tokens and encoder, decoder, joiner models |
| `keywords` | Candidate keyword file |
| `bridge_binary`, `show_binary` | Exact proposed executables |
| `cache` | Private mode 0700 directory for generated fixtures |
| `vm_runner` | On a Mac, a trusted local shell runner taking the Show tree and serial log path. Omit on native Linux |
| `window`, `interlock`, `proof` | Private release file, operator heartbeat and room receipt directory |
| `player`, `bridge_log` | Calibrated local Mac helper and local bridge log |
| `recordings` | Optional, only with explicit voice-sample consent |

Warm the synthetic cache once on a Mac. The verifier renders speech to
files with the local system voices. A Linux runner can reuse that cache.
The model processes 20 ms PCM in a continuous stream per profile. The
input encoder is compiled from the candidate Show's wake.go or, for a baseline
using raw PCM, the original encodePCM in mingdot.go. Use the
native tests to check worker byte mappings and the client handshake.
The host model is a proxy for the ARM worker.

Score each alias separately. At least 19 of 20 conversational trials must
produce exactly the expected hit. Quiet, delayed reflections and seeded
noise are stress cases. Simulation gain does not measure physical distance.
Negative speech represents television, conversation, everyday household
phrases and confusable words, all synthetic. The hour includes between-clip
quiet and repeated transformed phrases. Any false wake fails the run. A
zero count on this set cannot establish a household false-wake rate.

Each correct synthetic hit contributes a worker label and 400 ms of generated
question PCM to the real bridge over loopback. A test backend echoes each
frame. The verifier checks the call context, admission, Listening, first
audio, matching PCM and Idle. Timing begins at the trigger and excludes model
recognition. These are local transport timings. A separate encrypted fixture
answers twice during a pause and verifies that only the second reply plays,
after more than 2,000 ms. The Linux tests include microphone echo checks,
speaker drain, Interrupt, End Call and native volume readback. Home Assistant
read and dry-run write use an in-memory state and the real intent parser and
receipt validation. Device correlation and volume use fixtures. Live
enrollment and authenticated tool delivery are separate release decisions.

## Physical bench

Build `tools/showtest/play.swift` locally with swiftc. Use a calibrated Mac
output UID. Never substitute an arbitrary default or remote Home speaker.
The controller currently supports the Show. Dot compatibility runs on
loopback. A real Dot needs its own approved observer and window.

Only an operator with explicit release from the owner and deployment lead
may provision the following inputs. Missing inputs keep playback off.

- A private window file names a unique `trial`, `operator`, `target` of
  `show`, private `show` address, `candidate` hash map from the verifier,
  `player_hash`, `speaker_uid`, `voice`, `scenario`, `alias`, and the actual
  `owner_approved` and `lead_released` decisions.
- Use `start` and `end` in Unix seconds, no more than 15 minutes apart.
  The bench limits testing to 10 am through 6 pm Pacific within the approved
  interval. A stricter household quiet rule always wins.
- Provide `gain`, `calibrated_cap`, `measured_dba`, `ambient_dba`,
  `distance_m`, `system_volume` and fixed `show_step`. The additional
  ceilings of 0.12 player gain, 60 measured dBA, system volume 50 and Show
  step 12 are conservative bench limits. The operator must verify the actual
  level at the listening position before release.
- A trusted on-site observer atomically refreshes the private interlock
  faster than once per second. It supplies the same trial, speaker UID,
  system volume, Show step, running `bridge_hash` and current `at` timestamp.
  It reports `household_clear`, `quiet_hours_clear`, `operator_present`,
  `speaker_ready`, `local_stop_ready`, `abort`, `other_call`, `idle` and
  `test_owned`. Never substitute constant flags. Require positive ownership
  before any follow-up audio. A stale interlock or lost monitor stops playback.
- The observer supplies measured `clock_uncertainty_ms` for the endpoint
  trial and independent `measured_drain_ms` for barge-in and Interrupt. A local buffer
  drain cannot substitute for acoustic evidence. This observer and calibration
  are site prerequisites. Without them the affected trials cannot pass.

Run one trial per release. The controller reads fresh Show and bridge
events, checks the installed hashes and uses generated audio only. The
operator must be able to silence the test output and end the call locally
throughout. Stop on any unexpected wake, call, playback, missed mute,
household interruption, speaker change or lost admission. Terminating the
local stimulus does not end an already admitted remote call.

| Scenario | Observation |
| --- | --- |
| wake | Approved alias, admission and local End Call |
| negative | A household phrase with no accepted wake |
| endpoint | A short math question split by 1.5 s, then over 2 s before reply |
| barge | Generated interruption over counting, exactly one local barge and measured drain below 150 ms |
| interrupt | Operator presses Interrupt mid-count. A generated follow-up must receive a new answer on the original call, then the operator presses End Call |

The Interrupt trial requires one admitted call, a local drain, a matching
`local_only` response, Listening, a provider-confirmed speech boundary and
a fresh playback event on the same Show turn. The operator measures
acoustic drain below 150 ms and sets `next_answer_correct` in the final
interlock only after hearing the correct answer to the generated question. Reject a
closure, second trigger, another call or a mismatched reply. End Call
must be a separate action after the follow-up. Do not save transcripts.

Require at least 20 wake trials per alias, 95% success, one clean pass
for each additional scenario and no failures in those scenarios. Receipts
expire after 24 hours. Review distance, calibrated level and background by
condition. The operator performs physical controls. The owner is reserved
for final acceptance.

## Optional voice calibration

Begin with synthetic data. If room performance still requires speaker
adaptation, obtain explicit agreement on the precise phrases, retention and
deletion first. Record only isolated phrases, no household conversation.
Use an owner-only directory and mode 0600 mono signed PCM16 WAV files at
16 kHz, each at most five seconds. A private consent.json must contain
`explicit_owner_consent`, purpose `local_wake_replay`, a Unix expiry within
seven days and an exact `files` list of hey_meta- or hello_meta-prefixed WAV
names. The verifier has no recording feature. It reads only those files
locally, excludes them from backend input and reports aggregate counts.
Expiry prevents replay. The operator deletes samples at the agreed deadline.
