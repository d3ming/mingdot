# Meta Muse Setup Guide (`muse-gadget-call`)

`dotdot` talks directly to Meta's official **Muse Gadget API** in pure Rust (`Noise_XX_25519_AESGCM_SHA256` over WebSocket + `/voice/realtime`) — **no Chrome/Chromium, no PipeWire virtual audio routing, and no Python daemon running at runtime**.

> **Do I need to build or host a Muse VM?**
> **No.** Leave `vm_id = ""` in `config.local.toml` and `dotdot` will discover the Muse instances available to your account.

You only use Meta's `musegadget` CLI **once** (for ~30 seconds over Bluetooth LE) to pair your Linux bridge host with the Muse mobile app and save `identity.json` + `pairing.json`. After that, `dotdot` handles token refresh, Noise encryption, and live full-duplex voice calls natively.

---

## Prerequisites

- A **Meta Muse** account with the **Muse mobile app** installed on iOS or Android.
- A Linux bridge host with Bluetooth LE (`bluez` / `bluetoothd`) and Python 3.10+ (only needed for the one-time pairing step).

---

## Step 1: Enable Community Devices & Create an SDK Token

1. In the **Muse mobile app**, go to:
   **Settings → Devices → Developer mode → Allow community devices** (toggle **On**).
2. Open [https://gadgets.muse.ai/settings/sdk-tokens](https://gadgets.muse.ai/settings/sdk-tokens) in your browser and generate a free SDK token (starts with `mgst_...`).

---

## Step 2: Configure Linux BlueZ for Muse BLE Pairing (Important)

Meta's official Linux SDK requires two BlueZ settings on Linux hosts before pairing:

1. **`ExchangeMTU = 256`** in `/etc/bluetooth/main.conf` — Android's Muse app fails GATT writes if BlueZ negotiates MTU > 512.
2. **`--noplugin=battery`** on `bluetoothd` — BlueZ's battery plugin queries the connecting phone's battery level, which causes iPhones to request Bluetooth bonding. Because Muse gadgets never bond, iOS drops the connection right after you tap *Confirm* unless the battery plugin is disabled.

On a systemd host, check the existing daemon command first. Restarting Bluetooth briefly disconnects paired peripherals.

```sh
systemctl cat bluetooth.service
sudoedit /etc/bluetooth/main.conf
```

Set `ExchangeMTU = 256` under `[GATT]`, adding the section or key if missing. Run `sudo systemctl edit bluetooth.service` and use the following drop-in. Copy your system's actual `ExecStart` path and existing arguments onto the last line and append `--noplugin=battery`. If you already have a disabled plugin list, add `battery` to it.

```ini
[Service]
ExecStart=
ExecStart=/usr/lib/bluetooth/bluetoothd --noplugin=battery
```

Save the override, run `sudo systemctl restart bluetooth`, and check `systemctl is-active bluetooth` for `active`.

---

## Step 3: One-Time Bluetooth LE Pairing

Use Bash and Git for these commands. Install Meta's `musegadget` CLI in a temporary venv and pair into `~/.config/dotdot/musegadget`.

```bash
# Install system Python D-Bus / GLib bindings if not already installed:
#   Arch:          sudo pacman -S python-dbus python-gobject python-cryptography
#   Debian/Ubuntu: sudo apt install python3-venv python3-dbus python3-gi python3-cryptography

mkdir -p ~/.config/dotdot/musegadget
chmod 700 ~/.config/dotdot/musegadget

# Enter the SDK token at the Bash prompt so it stays out of shell history.
read -rsp 'Muse SDK token: ' muse_token
printf '\n'
printf '%s\n' "$muse_token" > ~/.config/dotdot/musegadget/sdk_token
unset muse_token
chmod 600 ~/.config/dotdot/musegadget/sdk_token

# Create a throwaway venv with system-site-packages (for dbus/gi)
pair_dir="$(mktemp -d)"
python3 -m venv --system-site-packages "$pair_dir"
"$pair_dir/bin/pip" install --quiet \
  "git+https://github.com/facebookincubator/muse-gadget-sdk@main#subdirectory=linux"

# Open a 10-minute BLE pairing window
MUSEGADGET_STATE_DIR="$HOME/.config/dotdot/musegadget" \
  "$pair_dir/bin/musegadget" pair --timeout 600
```

You will see:

```text
Setup open for 10 minutes. In the Muse app, add a device
and choose MuseGadgetXXXXXX.
```

In the **Muse mobile app**:
1. Tap **Add device** and select **`MuseGadgetXXXXXX`**.
2. Confirm the community device prompt.
3. Pick your current network shown in the list (no Wi-Fi password is needed — your Linux host is already online).

When the terminal prints **`Paired.`**, you can remove the temporary environment in `$pair_dir`. Verify the saved files:

```sh
ls -la ~/.config/dotdot/musegadget
# Should contain: identity.json, pairing.json, sdk_token
```

> **Already paired using Meta's `install.sh`?** If you already have credentials in `/var/lib/musegadget`, either copy `identity.json`, `pairing.json`, and `sdk_token` into `~/.config/dotdot/musegadget` (owned by your user, mode `0600`) or set `backends.muse_gadget_call.state_dir` accordingly.

---

## Step 4: Configure `dotdot` & Deploy

### Option A: Fresh setup (interactive or scripted)

```sh
# Interactive — choose `muse` (Muse only) or `dot, muse` (both with custom wake words!)
dotdot init

# Or non-interactive with both ChatGPT Dot and Meta Muse:
dotdot init --non-interactive --assistants dot,muse
```

You can also set custom wake words right during `dotdot init`:

```sh
dotdot init --non-interactive --assistants dot,muse \
  --wake-word dot="hey dot" \
  --wake-word muse="hey muse"
```

### Option B: Add Muse to an existing `config.local.toml`

Add (or update) these blocks in your `config.local.toml`:

```toml
[bridge]
# Action button default ("chatgpt-dot-call" or "muse-gadget-call")
backend = "chatgpt-dot-call"

[bridge.routes]
hey_dot = "chatgpt-dot-call"
hey_muse = "muse-gadget-call"

[backends.muse_gadget_call]
state_dir = "~/.config/dotdot/musegadget"
vm_id = ""
thread_id = ""
app_id = "hatch-web"
sdk_token_env = "MUSEGADGET_SDK_TOKEN"
half_duplex = false
speaking_rms_threshold = 220.0
speaking_hold_ms = 450
warm_transport = true

[satellite]
enable_wake_word = true
wake_word_phrase = "hey dot, hey muse"
```

To pin voice calls to a specific conversation, set `thread_id` in your private
config. The bridge requires Muse's readiness event to return that exact thread
for this call before it opens the audio path. Missing or different thread
admission fails the call. An empty setting uses Muse's default routing.

### Standby and discovery

After a satellite says Hello, the bridge can keep one handshaken Noise connection
ready for its single Muse call slot. No voice stream or audio is sent until a trigger.
A wake checks that the spare still answers before opening the call. A failed check
falls back to a fresh connection. Once admission starts, the bridge never repeats
that request automatically. When the call ends the bridge prepares another spare.
The last satellite disconnect closes it. Set `warm_transport = false` to connect
only on demand.

VM discovery is shared across calls for up to 30 minutes. A spare is replaced
every 10 minutes and is built only on a discovery at most 19 minutes old, so it
never outlives the discovery it was built on. Changes to pairing or VM
selection, connection failures and rejected admissions invalidate cached results.
When a wake cannot use a spare, the bridge logs `Muse wake connecting cold` with
the reason. The `call is live` line splits admission with `admission_http_ms`,
the time until Muse accepts the voice stream. The rest of `admission_ms` is
Muse preparing the session.
A refresh rejected with HTTP 401 is remembered in memory so repeated wakes do
not retry the same credentials. Re-pair the device to restore access. The bridge
checks the local files again on the next wake.

### Verify, Restart & Deploy

Run the following commands from the directory containing `config.local.toml` and `.env`. If you enabled wake words, complete the [sherpa-onnx setup](WAKEWORD.md) first. For a new installation with ChatGPT Dot enabled, run `dotdot login` once before starting the bridge.

```sh
dotdot doctor
# Look for: muse-gadget  OK  /home/<user>/.config/dotdot/musegadget (paired node_id=gadget-xxxxxx)

systemctl --user restart dotdot-bridge   # or run `dotdot bridge`
dotdot deploy                            # pushes updated wake words to your Echo Dot
```

Say **"Hey Muse"** to your Echo Dot — the ring spins blue while completing the Noise XX handshake (~1s), turns solid cyan when live, and pulses blue while Muse speaks.

### Silence timeout and audio

`backends.muse_gadget_call.silence_timeout_sec` defaults to 20 seconds. Either side's
speech extends the timeout. Queued Muse speech can finish playing, and silent
audio and keepalives leave the deadline alone. Set the option to 0 to disable it.
The bridge's existing idle and maximum-duration limits still apply.

The Nura microphone runs at 16 kHz, which the bridge converts to Muse's
24 kHz input. A current satellite accepts Muse's native 24 kHz output and
lets PipeWire convert it to the speaker's rate. Older satellites still receive
16 kHz. During a locally started call, the satellite keeps Nura's speaker codec
open so conversation pauses preserve the echo-canceller reference.

---

## Troubleshooting

| Symptom | Cause & Fix |
| :--- | :--- |
| iPhone connects, reaches *Confirm*, then disconnects after ~1s | BlueZ battery plugin is still enabled. Complete **Step 2** (`--noplugin=battery`), restart `bluetooth`, wait 2s, and re-run `musegadget pair`. |
| Android app hangs or fails during pairing | BlueZ negotiated ATT MTU 517. Ensure `ExchangeMTU = 256` is active under `[GATT]` in `/etc/bluetooth/main.conf` and restart `bluetooth`. |
| `musegadget pair` exits with `org.bluez.Error.Busy` | Bluetooth adapter was still initializing right after `systemctl restart bluetooth`. Wait 2 seconds and run `musegadget pair` again. |
| `dotdot doctor` reports `Muse Gadget not paired` | Check `backends.muse_gadget_call.state_dir` points to the directory containing `identity.json` and `pairing.json`. |
| Muse triggers on its own voice | Echo Dot's `call.sock` provides hardware AEC so `half_duplex = false` allows barge-in. If your room echoes heavily, set `half_duplex = true` under `[backends.muse_gadget_call]`. |

### Token rotation and recovery

Keep the configured state directory owner-only and its credential files private.
The production bridge is the sole refresh client for its active pairing. Stop
other consumers before handing over ownership. A filesystem copy is a snapshot
of rotating credentials, including after a successful handover. Do not run an
SDK service or a test call against a copy of the same active pairing.

`dotdot doctor` checks the local pairing files offline. It cannot validate
the tokens and never refreshes them. The production bridge uses the pairing's
stored SDK node ID for refresh. If discovery returns 401, it takes the SDK
owner lock in the canonical store, checks for a newer pair, and only rotates
if needed. It syncs a private staged file and atomically installs the new
pair before using it. A 401 from refresh leaves the original pairing file
in place and reports that pairing is required.

A transport failure during refresh, an interrupted refresh, or a failed
write after rotation can leave an owner-only `pairing.pending` marker. The
bridge avoids another automatic rotation while that marker remains. Keep it
private and coordinate recovery with the pairing owner. A process can die
after the server rotates a token and before the local file becomes durable.
The lock serializes cooperating processes on one store. It cannot make the
server operation atomic or coordinate refreshes from a separately copied
store. If recovery needs a new pairing, use the Muse app with a fresh
owner-only state directory and preserve the existing store until verification.
