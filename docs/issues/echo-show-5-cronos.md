# Echo Show 5 (2nd gen) as a Selene satellite

**Status.** Proposed for private investigation. The unit has not been connected
to a test network, unlocked, or flashed as part of this issue. Any change to
its boot state requires a separate decision.

## Objective

Use the spare 2021 Echo Show 5 as a Selene voice satellite and Home Assistant
dashboard. It should sound clearer than the current Dot, have a responsive
touchscreen, recognize an agreed wake phrase, and send allowlisted controls
through the existing Selene API authority. Target a warm p95 under one second
from end of speech to audible confirmation for matched commands.

## Device and context

The owner's bottom-label check on December 13 identified **C76N8S**. Amazon
lists this model for the second-generation Show 5 and specifies a 12 V, 1.25 A
adapter. The LineageOS build manifests identify it as the MT8163-based **cronos**.
Its installed firmware build, unlock eligibility and actual peripherals remain
unverified. [Amazon device specifications](https://digprjsurvey.amazon.co.uk/csad/help/node/GLGF4Y4CJ8WLURVF)
[LineageOS build manifests](https://github.com/amazon-oss/local_manifests/blob/lineage-18.1/README.md)

The existing second-generation Dot (RS03QR, biscuit) is a separate device. Its
09:32 boot and later 09:43 boot were verified. The reported 09:38 interruption
did not show a new boot. The cause of the earlier unexplained reset remains
unknown. After a power-source swap, the Dot's persistent journal passed a
controlled reboot, and generated playback showed no digital clipping through
67%. Its physical speaker distortion at high volume remains unmeasured. Use the
Dot as a working comparison during the Show investigation. [Dot diagnostics and recovery](../DOT-STABILITY.md)

## Options

| Option | Expected benefit | Gate before choosing |
| --- | --- | --- |
| **LineageOS 18.1 and a small dashboard/satellite app** | A familiar Android development surface and browser/dashboard integration. | Show that the app can use the microphone and speaker through the normal Android stack, report truthful mute state, and recover after idle. TECHO5's Cronos bench notes describe contention when a separate daemon takes the same PCM devices as Android's audio HAL. |
| **TECHO5 on the supported Cronos base** | Best starting candidate if this unit qualifies. Its local Linux runtime already supplies a touch UI, wake word, voice satellite and Home Assistant integration. | Maintainers specify the 2026-09-04 LineageOS 18.1 Cronos **v0.4** base for this route. They report audio regressions on earlier builds and leave newer builds outside that installation recipe. Confirm the exact release, a private pairing path and the ability to disable unnecessary network services. |
| **EchoLocal on compatible Fire OS** | A local Home Assistant satellite and display while preserving the Fire OS base. | Upstream lists Cronos with Fire OS 6.x. Verify that this particular offline build and its installation prerequisites qualify, then check the display and mute behavior. A supported model listing does not establish unit eligibility. |

[TECHO5 supported bases and setup](https://github.com/HuskerMinion/techo5/blob/main/docs/getting-started.md)
[TECHO5 Cronos hardware notes](https://github.com/HuskerMinion/techo5/blob/main/docs/hardware.md)
[EchoLocal supported devices](https://github.com/ygelfand/echolocal#devices)

## Investigation and stop points

1. Keep the Show off Wi-Fi and the internet until its exact firmware build is
   known. Use the stock UI or already-available read-only USB identification.
   Record only the model, OS build and recovery-state categories. If the stock
   UI requires networking to reveal the build, stop and agree on an offline
   way forward.
2. If read-only bootloader identification is available, confirm that the reported
   product is **CRONOS** before choosing artifacts. Confirm the model on the
   device as well. Treat a missing or different product as a stop.
3. Review whether the reported build has a documented Cronos unlock and
   recovery route. Public TECHO5 documentation identifies the USB-only
   amonet-cronos route and a minimum v2.0.1 tool version. It also warns that
   a unit's shipped firmware can be too new. Record compatibility and recovery
   evidence for a go/no-go decision. This issue authorizes no unlock attempt.
   [TECHO5 Cronos compatibility guidance](https://github.com/HuskerMinion/techo5/blob/main/docs/getting-started.md#echo-show-5-and-show-8)
4. Before any later approved install, pin exact Cronos artifacts and verify
   their provenance and checksums. Establish a recovery host, compatible power,
   and an owner-only off-device backup with verified checksums. Once recovery
   access has been separately authorized and established, confirm the TWRP
   backup and recovery plan before replacing the OS. Preserve boot, recovery
   and device-specific data according to a reviewed partition inventory.
5. Protect **lk, preloader, tee and tz** from all writes. Verify that the chosen
   path respects this boundary before running anything. Do not count on BootROM
   recovery for a damaged boot chain. A failed unlock can brick the unit.
   Demonstrate an approved restore route before relying on it. Restoring stock
   firmware remains unverified until a recovery test proves it.

## Security and integration

- Keep the device and any setup or management services private. Require
  per-device authentication and a revocable caller grant. Dashboard access
  should use a restricted account. The device should hold no general-purpose
  Home Assistant token.
- Use the existing Selene API and its executor grants for permitted commands.
  Correlate requests and verified replies, confirm results from verified state,
  and keep uncertain writes terminal. Keep the request audit identity distinct
  from the authentication decision. [Selene API contract](../SELENE-API.md)
- Keep the physical mute latch authoritative and test that the recognition and
  streaming paths honor it. No continuous upstream mic stream at Idle. Keep
  logs owner-only and free of speech content, credentials, or private device
  identifiers. Leave the camera and unused network services disabled.
  TECHO5 documents a default unauthenticated multi-room playback surface, so
  verify it is off or isolated before attaching a private test network.
  [TECHO5 network trust notes](https://github.com/HuskerMinion/techo5/blob/main/docs/getting-started.md)

## Acceptance and definition of done

- Document the offline build check, selected option, reproducible artifact
  checks and private rollback receipt. Establish reliable startup, reconnect
  and dashboard recovery over one controlled reboot and a 24-hour soak.
- A/B generated non-speech audio and short prompted speech against the Dot at a
  comparable comfortable level. Record render clipping, underruns, audible
  distortion, mic gain and intelligibility. Include near and far positions,
  quiet and ordinary room noise, and playback during speech. Verify that mute
  cuts upload and unmuting restores capture. Keep recordings private if any
  are needed for the comparison.
- Prove wake, missed/false activations, endpointing and fallback with both
  natural spoken commands and compound negatives. Measure at least 20 warm
  matched trials and report p50/p95/max from end of speech to audible
  confirmation. Treat the under-one-second target as a promotion gate for
  the matched path. Report real Muse fallback separately.
- Show the dashboard remains usable and executes one explicitly authorized,
  reversible Selene API action with verified after-state. Confirm refusal of
  an out-of-scope action, successful revocation and no speech or control
  traffic while muted or Idle.
- Record Cronos-specific limitations on the tested build. Bench notes report
  a mute-button power keycode on LineageOS despite a distinct hardware
  privacy state, and a permissive SELinux configuration on the documented
  build. Treat mic quietness, camera availability and deep-sleep behavior as
  checks to reproduce. Camera support is outside the first milestone.
  [Cronos hardware and privacy notes](https://github.com/HuskerMinion/techo5/blob/main/docs/hardware.md)

## Open decisions for Dong

- Is the first milestone a reliable local satellite plus a basic dashboard, or
  does it need Muse side-chat fallback on day one?
- Which restricted dashboard views and Selene API actions should this room
  receive?
- Is an isolated validation network acceptable if the selected base cannot
  enforce the desired service restrictions on the normal LAN?
- After the offline build and recovery evidence is available, does Dong
  authorize conversion of this spare unit and accept the documented limits on
  returning to stock?
