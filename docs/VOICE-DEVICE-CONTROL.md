# Call-bound device controls

An authenticated satellite socket owns each voice call. The bridge assigns a
call ID and ties it to that socket's connection generation. Hello names the
device for routing and compatibility. An enrolled identity also requires a
separate bearer assigned to that device in private bridge configuration.
The shared voice bearer alone grants no device control. The default
configuration has no enrollments. Gaoming Home owns the household vocabulary
and executor policy.

## Reply interruption

Opt in on Hello with `features: ["reply_interrupt_v1"]`. The bridge sends
`reply_context` with numeric `call_id` and `reply_epoch` before scoped PCM.
Zero is a valid call ID. A client drains its own reply audio on interruption,
then sends `reply_interrupt` with those values and a numeric `request_id`.
`reply_interrupt_result` echoes all three fields. Legacy clients keep their
existing message and PCM order.

No backend can yet mark where a new reply begins, so the owner's interrupt
ends the call. The bridge drops queued and later reply PCM and later uplink,
answers `call_closed`, stops the backend call, then sends
`{"type":"state","state":"idle","reason":"reply_interrupted"}`. The result
always precedes that Idle; a client starts a new call with a fresh trigger.
This applies while the call is still connecting too, so the backend never
hears a user whose client has already fenced playback. The native client
must cancel its own playback before sending the interrupt, because audio
already delivered over the socket cannot be withdrawn. Later interrupts for
that call, a foreign socket and a stale call get `superseded`. The bridge no
longer sends `local_only`. If the bridge can't queue the context, it
withholds scoped PCM and volume requests. Explicit Trigger Stop still ends
the call. Natural backend termination also quiesces its producer and drains
the backend event queue before another device can start.

### Speech during playback

A Show can opt into a delay before playback by declaring
`reply_pause_2s_v1`, `uplink_leveled_v1` and `show_audible_gate_v1` in Hello.
This is a playback preference with no control privileges. Other clients
keep their existing timing.

The Show keeps echo suppression on while playing an answer. Sustained
post-cancellation sound must coincide with the canceller's fresh near-voice
decision to drain the Show's own player and reopen the microphone. This
keeps the call alive. The manual Interrupt button still ends the call.

The Muse bridge waits for more than two seconds of both elapsed time and
quiet microphone samples before releasing Speaking and reply audio. It
estimates speech from the leveled signal relative to a moving room floor.
A gap over 100 ms in delivery restarts the wait. An early reply fills the
existing five-second queue. Overflow during the wait discards the answer.
Resumed speech discards pending audio. Without a provider speech-start
event, a 400 ms output gap is the local estimate of a reply boundary.
Loud rooms can extend the wait and soft speech can escape detection.

Muse continues to receive microphone audio and can start computing, take
an action or end a call during the wait. This route has no verified setting
for provider endpoint silence or remote reply cancellation.
`input_audio_buffer.speech_started` clears pending audio and restarts
the wait. `hatch.voice.switch_input_hold` can block microphone forwarding.
`speaking_hold_ms` controls the Speaking indicator after output and
`silence_timeout_sec` ends an idle call. Neither controls turn detection.

## This-device volume

The in-process `DeviceControl` adapter requires an admitted local call ID
to bind its origin. It supports reads, an absolute 0–100 percentage, and
one native step up/down. Connection, call and request IDs are checked before
dispatch. The adapter allows one in-flight operation and rejects duplicate
caller request IDs. For a pinned Muse thread, the bridge keeps the
call ID only after the provider confirms the requested thread, exact call
and a nonempty session. An authenticated in-process tool handler can use
`DeviceControl::origin_for_muse_call` to look up the enrolled owner of that
active call. An ID by itself grants no authority. Shared-bearer clients,
ended calls and an unconfirmed or stale ID yield no origin.

The bridge exposes no new listener or Muse tool ingress. A client still
needs authenticated tool delivery with the provider's exact call ID.
Named cross-device targeting is outside this contract.

The enrolled Show opts in with both `reply_interrupt_v1` and
`device_volume_v1`. The bridge sends `device_volume_request` with the call
ID, request ID, `action` and optional `value`, and correlates only a
`device_volume_result` from that socket. Native snapshots contain `step`,
`steps` (the maximum index, 30 on the Show), and `output_muted`. Set uses
nearest native step. Both changed and unchanged writes require native
readback, a stable scale and preserved output mute. A write with missing or
inconsistent readback remains uncertain even after one diagnostic state read.
A diagnostic read never leads to a write retry.

An enrolled Dot uses the private, fixed deployment destination and the
existing warm Nura volume stream. Nura quantization and readback remain
authoritative, and its volume adapter has no separate output-mute readback.
Neither adapter changes hardware mic privacy. When local device enrollments
are configured, legacy Gaoming preflight cannot route a volume command to the
old single-Dot target without an admitted call.

Origin metadata directs clients to terse speech until barge-in is verified.
Sending details to an associated chat or screen requires support from that
client. Muse's current route has no verified per-call style or detail handoff.

## Enrollment and audio handling

Device class comes only from enrollment, never from the `device_id` a client
sends. Enroll each local device under `[bridge.local_devices]`, keyed by the
`device_id` it sends in Hello, with its own bearer stored in `.local/.env`
under the named variable:

```toml
[bridge.local_devices.echo-show-5]
auth_token_env = "DOTDOT_SHOW_TOKEN"
label = "Kitchen Show"
kind = "echo_show"

[bridge.local_devices.mingdot-e2e]
auth_token_env = "DOTDOT_E2E_TOKEN"
label = "Synthetic verifier"
kind = "test_client"
```

The device sends its own bearer in place of the shared one. `test_client`
is for synthetic verifiers such as `tools/verify-show.py`. It gets no device
controls; a volume request for it returns `unsupported`.

Two Hello features move audio work from the bridge to the Show:

| Feature | The Show declares that it | The bridge then |
| --- | --- | --- |
| `uplink_leveled_v1` | levels its own uplink | applies no uplink gain |
| `show_audible_gate_v1` | owns the audible and echo gate | forwards every downlink frame |

For an enrolled `echo_show` that does not declare these features, the bridge
keeps the legacy behavior. It multiplies uplink by 8 (+18 dB) and drops
downlink frames with RMS below 15. Every other client gets neither, including
a Dot, a test client and any unenrolled client, whatever its `device_id`.
The `Satellite Hello received` log line records `device_class`,
`uplink_gain` and `drop_silent_downlink` for each connection.

### Rollout

A Show build that declares neither feature and connects with the shared
bearer loses the x8 uplink gain on this bridge, so Muse hears it 18 dB quieter.
Deploy the bridge in one of two orders:

1. Enroll the Show in the same change. Add its bearer to `.local/.env`, add
   the `echo_show` entry above to the bridge config, and set the same bearer
   in the Show's `config.json`. Then deploy the bridge. The legacy Show keeps
   x8 and the silent-frame drop.
2. Deploy the bridge together with a Show build that declares both features.
   That build levels its own uplink by the same x8, so the end level is
   unchanged. Enrollment is still needed for device volume.
