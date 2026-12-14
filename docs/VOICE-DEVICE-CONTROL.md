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

Muse's `input_audio_buffer.speech_started` clears only the pending Muse
backend queue. `hatch.voice.switch_input_hold` can independently block
forwarding. No supported remote reply-cancel or resume operation has been
verified on this route. Use explicit Stop and a new call for continuation.
The bridge adds no new Muse fields and keeps exact side-chat admission.
Leave the existing device audio gate in place pending measured Show overlap,
including echo-only rejection, true double-talk and local playback drain.
Counters record transport frame totals, hold events and cancellations
without recording media or transcripts.

## This-device volume

The in-process `DeviceControl` adapter requires an admitted local call ID
to bind its origin. It supports reads, an absolute 0–100 percentage, and
one native step up/down. Connection, call and request IDs are checked before
dispatch. The adapter allows one in-flight operation and rejects duplicate
caller request IDs. It exposes no listener or Muse tool ingress. An external
caller needs a separate authenticated call binding before it can use this
adapter. An unenrolled or disconnected device has no verified origin.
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
