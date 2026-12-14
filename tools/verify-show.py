#!/usr/bin/env python3
"""Verify the live Show and bridge from a Mac with key-based root SSH.

Run with uv run --with websockets --with pillow tools/verify-show.py --help.
The voice turn uses a separate WebSocket client and synthetic speech. Device
health and the displayed framebuffer are checked directly on the Show.

connect_ms is the WebSocket handshake time. listening_ms is measured from the
wake trigger. first_reply_ms is measured from the start of the PCM upload to
the first downlink frame with RMS of at least 300. down_loud counts frames at
that same level. free_ram_mb reports the Show's MemFree in MiB.
"""

import argparse
import asyncio
import io
import ipaddress
import json
import math
import os
from pathlib import Path
import shlex
import struct
import subprocess
import tempfile
from time import monotonic
from urllib.parse import urlsplit
import wave

from PIL import Image
from websockets.asyncio.client import connect
from websockets.exceptions import InvalidStatus, WebSocketException

REPO = Path(__file__).resolve().parents[1]
SCREENSHOT = Path.home() / ".local/share/agent-work/mingdot/show-hil/screen-live.png"
FRAME_SECONDS = 0.020
FRAME_SAMPLES = struct.Struct("<320h")
UPLINK_HEADER = struct.Struct(">BI")
LOUD_RMS = 300
MIN_LOUD_FRAMES = 20
MIN_MAX_RMS = 3000


def read_token():
    for line in (REPO / ".local/.env").read_text().splitlines():
        name, sep, value = line.strip().removeprefix("export ").partition("=")
        if sep and name.strip() == "DOTDOT_TOKEN":
            try:
                words = shlex.split(value, comments=True)
            except ValueError:
                break
            if len(words) == 1 and words[0] and words[0].isascii() and words[0].isprintable():
                return words[0]
            break
    raise ValueError("Set a nonempty DOTDOT_TOKEN in .local/.env")


def speech_frames():
    with tempfile.TemporaryDirectory() as work:
        source, converted = Path(work) / "speech.aiff", Path(work) / "speech.wav"
        subprocess.run(
            ["/usr/bin/say", "-v", "Samantha", "-o", source,
             "Please tell me one short fun fact about the moon."],
            check=True, timeout=15,
        )
        subprocess.run(
            ["/usr/bin/afconvert", "-f", "WAVE", "-d", "LEI16@16000", "-c", "1",
             source, converted],
            check=True, timeout=10,
        )
        with wave.open(str(converted), "rb") as audio:
            if (audio.getframerate(), audio.getnchannels(), audio.getsampwidth()) != (16000, 1, 2):
                raise ValueError("Expected mono 16 kHz signed 16-bit PCM")
            pcm = audio.readframes(audio.getnframes())
    if not pcm:
        raise ValueError("macOS say produced no audio")
    size = FRAME_SAMPLES.size
    pcm += bytes(-len(pcm) % size)
    frames = [
        FRAME_SAMPLES.pack(*(round(sample / 8) for sample in samples))
        for samples in FRAME_SAMPLES.iter_unpack(pcm)
    ]
    return frames + [bytes(size)] * 50  # One second of silence for endpoint detection.


async def send_audio(ws, frames):
    started = monotonic()
    for seq, frame in enumerate(frames):
        await asyncio.sleep(max(0, started + seq * FRAME_SECONDS - monotonic()))
        await ws.send(UPLINK_HEADER.pack(1, seq) + frame)


def control(message):
    event = json.loads(message)
    if event.get("type") == "error" or event.get("state") == "error":
        raise ValueError("Bridge reported a voice session error")
    return event


async def voice_turn(url, token, metrics):
    frames = speech_frames()
    connect_started = monotonic()
    async with connect(url, additional_headers={"Authorization": f"Bearer {token}"},
                       open_timeout=8, close_timeout=3, proxy=None) as ws:
        metrics["connect_ms"] = round((monotonic() - connect_started) * 1000)
        await ws.send(json.dumps({
            "type": "hello", "device_id": "echo-show-5-e2e",
            "protocol_version": 1, "muted": False,
        }))
        welcome = control(await asyncio.wait_for(ws.recv(), 5))
        if (welcome.get("type"), welcome.get("protocol_version")) != ("welcome", 1):
            raise ValueError("Expected a protocol v1 welcome")
        trigger_at = monotonic()
        await ws.send(json.dumps({
            "type": "trigger", "action": "start", "source": "wake_word", "keyword": "hello_meta",
        }))
        async with asyncio.timeout(25):
            while True:
                message = await ws.recv()
                if not isinstance(message, str):
                    continue
                state = control(message).get("state")
                if state == "listening":
                    metrics["listening_ms"] = round((monotonic() - trigger_at) * 1000)
                    break
                if state == "idle":
                    raise ValueError("Bridge returned to idle before listening")
        audio_started = monotonic()
        async with asyncio.TaskGroup() as tasks:
            tasks.create_task(send_audio(ws, frames))
            await collect_reply(ws, audio_started, metrics)


async def collect_reply(ws, audio_started, metrics):
    deadline = audio_started + 35
    last_loud = None
    while True:
        # Bound both an absent reply and a reply that never finishes.
        quiet_deadline = last_loud + 1.5 if last_loud is not None else deadline
        try:
            message = await asyncio.wait_for(ws.recv(), min(deadline, quiet_deadline) - monotonic())
        except TimeoutError:
            if quiet_deadline < deadline:
                return
            raise ValueError("Timed out waiting for a complete audio reply") from None
        if isinstance(message, str):
            if control(message).get("state") == "idle":
                return
            continue
        if len(message) != UPLINK_HEADER.size + FRAME_SAMPLES.size or message[0] != 2:
            raise ValueError("Expected a 16 kHz downlink PCM frame")
        samples = FRAME_SAMPLES.unpack_from(message, UPLINK_HEADER.size)
        rms = math.sqrt(sum(sample * sample for sample in samples) / len(samples))
        metrics["down_frames"] += 1
        metrics["max_rms"] = max(metrics["max_rms"], rms)
        if rms >= LOUD_RMS:
            last_loud = monotonic()
            metrics["down_loud"] += 1
            if metrics["first_reply_ms"] is None:
                metrics["first_reply_ms"] = round((last_loud - audio_started) * 1000)


def ssh(host, command):
    return subprocess.run(
        ["ssh", "-T", "-o", "BatchMode=yes", "-o", "ConnectTimeout=5",
         "-o", "ServerAliveInterval=5", "-o", "ServerAliveCountMax=2", f"root@{host}", command],
        check=True, capture_output=True, timeout=15,
    ).stdout


def show_health(show, bridge_ip, bridge_port):
    # /proc/net/tcp represents IPv4 addresses as little-endian hex on the Show.
    peer = f"{bridge_ip.packed[::-1].hex().upper()}:{bridge_port:04X}"
    output = ssh(show, rf"""
set -e
pid=$(pidof -s techo5)
kill -0 "$pid"
printf 'techo5_pid=%s\n' "$pid"
inodes=$(awk '$3 == "{peer}" && $4 == "01" {{print $10}}' "/proc/$pid/net/tcp")
socket=false
for fd in /proc/"$pid"/fd/*; do
    target=$(readlink "$fd") || continue
    for inode in $inodes; do
        if [ "$target" = "socket:[$inode]" ]; then socket=true; break 2; fi
    done
done
printf 'bridge_socket=%s\n' "$socket"
awk '
    /mingdot: reconnecting/ {{ connected="false"; gate="unknown" }}
    /mingdot: Muse bridge connected/ {{ connected="true"; gate="unknown" }}
    /mingdot: mic gate blocked=false/ {{ gate="false" }}
    /mingdot: mic gate blocked=true/ {{ gate="true" }}
    END {{ printf "bridge_logged=%s\nmic_gate_blocked=%s\n",
        connected == "" ? "unknown" : connected, gate == "" ? "unknown" : gate }}
' /data/techo5-linux/techo5.log
awk '/^MemFree:/ {{print "free_kib=" $2}}' /proc/meminfo
""").decode()
    fields = dict(line.split("=", 1) for line in output.splitlines())
    return {
        "techo5_pid": int(fields["techo5_pid"]),
        "bridge_connected": fields["bridge_socket"] == fields["bridge_logged"] == "true",
        "mic_gate_blocked": {"true": True, "false": False}.get(fields["mic_gate_blocked"]),
        "free_ram_mb": round(int(fields["free_kib"]) / 1024, 1),
    }


def capture_screen(show, destination):
    png = ssh(show, """
set -e
tmp=$(mktemp)
trap 'rm -f "$tmp"' EXIT
/usr/local/bin/fbprobe -dump "$tmp" >&2
cat "$tmp"
""")
    with Image.open(io.BytesIO(png)) as image:
        if image.format != "PNG":
            raise ValueError("Framebuffer dump is not a PNG")
        image.verify()
    destination.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(dir=destination.parent, delete_on_close=False) as output:
        output.write(png)
        output.close()
        os.replace(output.name, destination)


def error_summary(error):
    if isinstance(error, BaseExceptionGroup):
        return "; ".join(error_summary(item) for item in error.exceptions)
    if isinstance(error, InvalidStatus):
        return f"WebSocket handshake returned HTTP {error.response.status_code}"
    if isinstance(error, ValueError) and not isinstance(error, json.JSONDecodeError):
        return str(error)
    if isinstance(error, subprocess.CalledProcessError):
        return f"{error.cmd[0]} exited {error.returncode}"
    return type(error).__name__


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bridge", required=True, help="Bridge WebSocket URL (ws://IPv4:port/ws)")
    parser.add_argument("--show", required=True, type=ipaddress.IPv4Address, help="Show IPv4 address")
    parser.add_argument("--screenshot", type=Path, default=SCREENSHOT)
    args = parser.parse_args()
    try:
        url = urlsplit(args.bridge)
        bridge_ip = ipaddress.IPv4Address(url.hostname)
        if (url.scheme not in {"ws", "wss"} or not url.port or url.path != "/ws"
                or url.username is not None or url.query or url.fragment):
            raise ValueError
    except ValueError:
        parser.error("--bridge must be a ws://IPv4:port/ws or wss://IPv4:port/ws URL")

    result = {
        "voice": dict(connect_ms=None, listening_ms=None, first_reply_ms=None,
                      down_frames=0, down_loud=0, max_rms=0),
        "show": None,
        "screenshot": None,
        "errors": [],
    }
    for name, check in (
        ("show", lambda: show_health(args.show, bridge_ip, url.port)),
        ("screenshot", lambda: capture_screen(args.show, args.screenshot)),
        ("voice", lambda: asyncio.run(voice_turn(args.bridge, read_token(), result["voice"]))),
    ):
        try:
            value = check()
            if name == "show":
                result[name] = value
                if not value["bridge_connected"] or value["mic_gate_blocked"] is not False:
                    result["errors"].append("show: bridge connection or open mic gate not verified")
            elif name == "screenshot":
                result[name] = str(args.screenshot)
        except (OSError, ValueError, KeyError, WebSocketException,
                subprocess.SubprocessError, ExceptionGroup) as error:
            result["errors"].append(f"{name}: {error_summary(error)}")

    voice = result["voice"]
    if voice["down_loud"] < MIN_LOUD_FRAMES or voice["max_rms"] < MIN_MAX_RMS:
        result["errors"].append(f"voice: need down_loud >= {MIN_LOUD_FRAMES} and max_rms >= {MIN_MAX_RMS}")
    voice["max_rms"] = round(voice["max_rms"], 2)
    print(json.dumps(result, indent=2))
    return int(bool(result["errors"]))


if __name__ == "__main__":
    raise SystemExit(main())
