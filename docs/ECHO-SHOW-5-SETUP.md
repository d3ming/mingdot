# Echo Show 5 (2nd Gen, 2021 / `cronos`) Setup Guide

Step-by-step guide to unlock an **Echo Show 5 (2nd gen, model `C76N8S`, board `cronos`)** and install **TECHO5** as a local Home Assistant voice satellite and touchscreen dashboard.

> **Read before starting:** Unlocking uses a bootloader exploit (`amonet-cronos`) that wipes the device and can permanently brick it if power is interrupted mid-write. Keep the Show on its **12V mains power adapter** the entire time, use a **data-capable micro-USB cable** (not charge-only), and never flash `lk`, `preloader`, `tee`, or `tz` manually.

---

## Prerequisites

- **Hardware:** Echo Show 5 (2nd gen, bottom label **`C76N8S`**), 12V power adapter, and a **data-capable micro-USB cable** connected to your computer.
- **Tools on macOS / Linux:** `adb`, `fastboot` (`brew install android-platform-tools` on macOS), `python3`, `git`.
- **Downloads:**
  1. **`amonet-cronos-v2.0.2.zip`** (v2.0.1+ required) from Rortiz2's [XDA Cronos unlock thread](https://xdaforums.com/t/unlock-root-twrp-unbrick-amazon-echo-show-5-2nd-gen-2021-cronos.4772596/).
  2. **LineageOS 18.1 Cronos `v0.4` (2026-09-04 build — exact version required for Wi-Fi/BT drivers):**
     [`lineage-18.1-20260904-UNOFFICIAL-cronos.zip`](https://github.com/amazon-oss/releases/releases/tag/lineage-18.1-cronos-v0.4)  
     Expected SHA-256: `4c355998061a454792128d4b730932b47ed05a3d2a6d2628599218f44cc84678`
  3. **TECHO5 installer:** `git clone https://github.com/HuskerMinion/techo5`

---

## Step 1 — Enter Fastboot & Verify Eligibility (Read-Only, Offline)

Keep the Show **off Wi-Fi** so it cannot pull a newer patched OTA before you check it.

1. With the Show on 12V mains power and micro-USB plugged into your computer, **hold all three top buttons simultaneously (`Volume Down` + `Volume Up` + `Mute`)** until **`=> FASTBOOT mode...`** appears in small text at the bottom-left, then let go.
   - *Gotcha:* Holding only `Volume Down + Mute` triggers a factory reset instead of Fastboot. Use **all three** buttons.
2. Verify the board and bootloader build:

```sh
fastboot devices
fastboot getvar all
```

Check these fields before proceeding:
- `product: CRONOS` — **stop if different.**
- `lk_build_desc:` — must be **earlier than 2026** (e.g. `44072a3-20240709_162755`). Builds from 2026 onwards patch the exploit.
- `unlock_status: false` — stock locked (if already `true`, skip to Step 3).

---

## Step 2 — Unlock with `amonet-cronos` (Boots into TWRP)

Extract `amonet-cronos-v2.0.2.zip` and `cd` into its `amonet/` directory.

- **On Linux:** run `./fastbrick.sh` and type `YES`.
- **On macOS (Apple Silicon or Intel):** the zip bundles Linux `fastboot`, so use your installed `fastboot` with `-S 1G` (the payload is 28 bytes over the reported max download size):

```sh
while true; do
  perl -e 'alarm 10; exec @ARGV' fastboot -S 1G flash brick bin/fastbrick.img
  rc=$?
  [ "$rc" -eq 142 ] && echo "Exploit triggered — DO NOT UNPLUG!" && break
  sleep 2
done
```

- **What to expect:** Attempt 1 usually prints `FAILED (remote: 'the command you input is restricted on locked hw')` — that primes the exploit. Attempt 2 hangs until the 10s timeout (`rc=142`) and takes over.
- **Do not unplug power.** Wait 1–3 minutes until the Show reboots on its own into **TWRP** (`adb devices` shows `<serial> recovery`).

---

## Step 3 — Take an Off-Device Backup

Before flashing, save `boot`, `recovery`, and the partition table to a private local folder (keep out of Git):

```sh
mkdir -p .local/cronos-backup
adb shell "ls -la /dev/block/platform/*/by-name/" > .local/cronos-backup/partitions.txt
adb shell "dd if=/dev/block/platform/mtk-msdc.0/11230000.MSDC0/by-name/boot 2>/dev/null" > .local/cronos-backup/boot.img
adb shell "dd if=/dev/block/platform/mtk-msdc.0/11230000.MSDC0/by-name/recovery 2>/dev/null" > .local/cronos-backup/recovery.img
shasum -a 256 .local/cronos-backup/*.img > .local/cronos-backup/SHA256SUMS
```

---

## Step 4 — Install TECHO5 Straight from TWRP

With the Show still in TWRP over USB (no need to swipe or boot LineageOS first):

```sh
cd techo5
python3 tools/install-show.py \
  --name "Echo Show 5" \
  --lineage-zip /path/to/lineage-18.1-20260904-UNOFFICIAL-cronos.zip \
  --backups /path/to/.local/techo5-backups \
  --ssh-key ~/.ssh/id_ed25519.pub \
  --any-unlock \
  --force
```

The installer automatically:
1. Backs up 13 small partitions to `--backups`.
2. Installs LineageOS 18.1 `v0.4` only for its verified Wi-Fi/BT drivers.
3. Flashes TECHO5's boot image + rootfs into slot A, installs your SSH public key, and waits for the first healthy boot (~40s).
4. Auto-commits slot A after 5 healthy minutes.

---

## Step 5 — Connect Wi-Fi & Pair with Home Assistant

1. **Wi-Fi:** On the Echo Show touchscreen, swipe down → **Settings → Connections → Wi-Fi** and join your network.
2. **Brightness (optional):** TECHO5's ambient light sensor dims the screen automatically. To keep it bright, swipe down → **Settings → Display**, turn **Auto-brightness** off, and drag the slider up.
3. **Home Assistant (ESPHome):**
   - Open Home Assistant as an Administrator → **Settings → Devices & services → Add integration → ESPHome**.
   - Enter the Show's IP (or `echo-show-5.local`) and port **`6053`**.
   - During the initial adoption window, Home Assistant provisions encryption automatically (no key paste needed). If the window has expired, paste the key saved in `<backups>/<serial>/home-assistant.key`.
4. **SSH access:** `ssh root@echo-show-5.local` (uses the `--ssh-key` you passed in Step 4).

---

## Recovery & Button Remapping (Post-Unlock)

After `amonet-cronos v2.0+`, the top buttons select boot modes on power-on:
- **Volume Down only:** Hacked Fastboot
- **Volume Up only:** TWRP Recovery
- **Mute + Volume Down (with USB connected):** Preloader USBDL mode
