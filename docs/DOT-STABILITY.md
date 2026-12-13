# Echo Dot stability and recovery

This procedure is for the second-generation Nura/postmarketOS Dot. Check that
the satellite is Idle before a planned reboot or audible test.

## Retained diagnostics

The opt-in OpenRC service writes owner-only JSON lines to
/var/log/dotdot-diagnostics/events.jsonl and keeps one rotated file. It flushes
each 15-second sample to disk, records the boot identity and bootloader reason,
and records a stop marker on graceful shutdown. The next boot points to the
last durable event from the previous boot. A missing stop marker narrows the
investigation. Power loss, a reset, and a hang can all leave that pattern.

The journal keeps thermal readings, available power supply telemetry, native
volume, numeric call DSP counters, recent log underrun-marker counts and
periodic kernel warning counts. An empty power list means the hardware exposed
no voltage, current or online telemetry. The two files rotate at 2 MiB each.
They contain no transcripts, recordings or raw log lines, and the service has
no listener. Audio metrics can be stale while the codec is idle. Check the
source age and frame counter.

Use the existing authenticated SSH deployment account to stage
deploy/openrc/dotdot-diagnostics.py at /var/lib/dotdot/dotdot-diagnostics.py
and deploy/openrc/dotdot-diagnostics.initd at /etc/init.d/dotdot-diagnostics.
Install the script as root with mode 0700 and the init file as root with mode
0755. The existing Nura logger continues to own its socket.

~~~sh
rc-update add dotdot-diagnostics default
rc-service dotdot-diagnostics start
~~~

Verify boot and sample records, then use an approved Idle reboot to verify two
boot IDs and a previous stop marker. To roll back, run
rc-service dotdot-diagnostics stop and rc-update del dotdot-diagnostics default.
Retain the journal for inspection.

## Low-risk tuning order

1. Establish uptime on the replacement power source and check the journal
   after any interruption. Transients can occur between samples.
2. Start the speaker at the previously tested 23% level. Compare the same
   generated sample at moderate steps before choosing a cap. Stay below the
   DSP boost tiers until there is a clean listening result. A clean digital
   reference still leaves the physical speaker and amp to be checked.
3. Keep the codec mixer at unity and the existing 16 kHz capture, 24 kHz Muse
   return and 48 kHz hardware render while those paths pass controlled checks.
   Change only the stage that shows a measured or audible defect.
4. Give Avahi a unique private label if its original name collides. Verify the
   new name resolves to the authenticated satellite, use the existing trusted
   SSH host key for the new label, and update only the private deployment
   destination. Keep the prior Avahi and bridge configs for rollback.
5. Run the strict satellite preflight, verify bridge reauthentication and keep
   the existing Gaoming API arming policy. Use the synthetic harness to check
   endpointing before changing the live recognizer or silence window.

## Larger work, in order

| Option | Expected gain and test | Risk and rollback | Effort |
| --- | --- | --- | --- |
| Compare local playback, Muse playback and line out with the same moderately leveled sample | Separates speaker distortion, DSP effects and network gaps. Record output peak, harmonics, underruns and listening result. | Low risk with a quiet start and an approved level ceiling. Restore the saved level and leave mixer and rates intact. | Under an hour with a listener and line-out equipment. |
| Tune existing gain, EQ or limiter if the comparison implicates DSP | Could improve clarity or headroom. Change one setting at a time, comparing at matched loudness. | Can worsen audio or remove protection. Preserve the factory curve and limiter and back up the native settings. | One to two hours. |
| Tune wake and endpointing against single and compound speech | Could cut delay. Measure false wakes, truncation, fallback and p95 first queued confirmation. | A shorter silence window can mistake a compound command's first clause for a complete write. Keep prior settings until a spoken regression corpus passes. | Half a day. |
| Compare a known-good Nura kernel/image on a spare or recovery-backed media | Can isolate a software regression if local playback or unexplained resets persist on known-good power. | Boot failure or bricking risk. Keep the current image and recovery path, prove rollback on a spare, and get approval before replacing the running image. | Half a day or longer. |
| Replace the speaker/Dot or consider a firmware rewrite | Replacement isolates hardware if moderate local playback remains distorted or the unit resets with known-good power and image. A rewrite needs a reproducible software defect and measured benefit. | Opening or flashing the current unit risks permanent damage. Prefer a spare and retain this unit intact. | Replacement under an hour once available. A rewrite needs its own estimate. |
