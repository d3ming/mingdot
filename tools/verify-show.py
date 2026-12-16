#!/usr/bin/env python3
"""Verify the live Show and bridge from a Mac with key-based root SSH.

Run with uv run --with websockets --with pillow tools/verify-show.py --help.

Use --regression for silent KWS, loopback and native checks. --promotion
adds long negatives and requires fresh hardware proof. --acoustic requires a
separate operator release, a private plan and a live household interlock.
See docs/SHOW-VERIFICATION.md. Existing live modes follow.

synthetic (default): a separate WebSocket client sends macOS speech to the bridge. It measures
the bridge and Muse, not the Show's mic, wake-word worker or speaker. The Show is never in the
call, so its screenshot shows whatever the Show displays at the time (normally the idle clock).
It connects as device_id "mingdot-e2e" with DOTDOT_E2E_TOKEN from .local/.env (the bearer of a
test_client enrollment) when set, else the shared DOTDOT_TOKEN; measures.auth records which.

show (--show-turn): a call owned by the Show itself. The verifier waits up to two minutes for a
person at the Show to say "Hello Meta" and a question; it never plays audio itself. Timings come
from the Show's own log timestamps (uptime, 10 ms resolution). The framebuffer is captured as soon
as the Show logs Speaking.

Metrics (milliseconds, null when not observable in the mode that ran):
  trigger_to_listening_ms       wake trigger -> bridge reports listening. The bridge now says
                                listening at the trigger and buffers speech while Meta admits
                                the call, so this is the visible reaction, not admission; read
                                admission_ms from the bridge log line "call is live".
  speech_end_to_first_audio_ms  end of the question -> first audible reply
  trigger_to_first_audio_ms     wake trigger -> first audible reply
  first_reply_ms                (synthetic, legacy) start of upload -> first audible reply
"""

import argparse
import asyncio
import io
import ipaddress
import json
import math
import os
from pathlib import Path
import re
import shlex
import struct
import subprocess
import sys
import tempfile
import threading
from time import monotonic
from urllib.parse import urlsplit
import wave

from PIL import Image
from websockets.asyncio.client import connect
from websockets.exceptions import InvalidStatus, WebSocketException

REPO = Path(__file__).resolve().parents[1]
SCREENSHOT = Path.home() / ".local/share/agent-work/mingdot/show-hil/screen-live.png"
SHOW_LOG = "/data/techo5-linux/techo5.log"
FRAME_SECONDS = 0.020
FRAME_SAMPLES = struct.Struct("<320h")
UPLINK_HEADER = struct.Struct(">BI")
LOUD_RMS = 300
SPEECH_RMS = 300  # Fixture frames at or above this count as speech.
MIN_LOUD_FRAMES = 20
MIN_MAX_RMS = 3000
QUESTION = "Please tell me one short fun fact about the moon."
SCHEMA_VERSION = 2

MEASURES = {
    "synthetic": {
        "path": "synthetic bridge client",
        "client": "separate WebSocket client (not the Show)",
        "speech_source": "macOS say, uploaded as PCM after listening",
        "first_audio": f"first downlink frame with RMS >= {LOUD_RMS} at the client",
        "speech_end": "send time of the last fixture frame with speech",
        "excludes": ["Show mic", "Show wake-word detection", "Show uplink gate",
                     "Show speaker queue and playout", "acoustic path"],
        "screenshot": "Show framebuffer during the reply; the Show is not in this call",
    },
    "show": {
        "path": "Show-owned call",
        "client": "the Show's own mingdot client",
        "speech_source": "a person at the Show",
        "trigger": "Show log 'wake accepted' (after on-device wake-word detection)",
        "first_audio": "Show log 'bridge state state=speaking', or first_audible_play from the "
                       "Show's 'turn timing' line when the build emits it",
        "speech_end": "not observable: no end-of-speech signal on the Show yet",
        "excludes": ["speech_end_to_first_audio_ms (null in this mode)",
                     "wake-word detection offset after the phrase ends",
                     "speaker playout after the Show enqueues audio"],
        "screenshot": "Show framebuffer captured when the Show logs Speaking",
    },
}

# Required output shape. Checked before printing; a mismatch is reported as an error.
SCHEMA = {
    "schema_version": int,
    "mode": str,
    "measures": dict,
    "voice": {
        "connect_ms": (int, type(None)),
        "trigger_to_listening_ms": (int, type(None)),
        "speech_end_to_first_audio_ms": (int, type(None)),
        "trigger_to_first_audio_ms": (int, type(None)),
        "first_reply_ms": (int, type(None)),
        "speech_ms": (int, type(None)),
        "down_frames": int,
        "down_loud": int,
        "max_rms": (int, float),
    },
    "show": (dict, type(None)),
    "screenshot": {
        "path": (str, type(None)),
        "show_phase": (str, type(None)),
        "show_owned_call": bool,
        "captured_after_first_audio_ms": (int, type(None)),
    },
    "show_timing": (dict, type(None)),
    "errors": list,
}


def schema_errors(value, schema, where="result"):
    if isinstance(schema, dict):
        if not isinstance(value, dict):
            return [f"{where}: expected object"]
        errors = [f"{where}.{key}: missing" for key in schema if key not in value]
        errors += [f"{where}.{key}: unexpected" for key in value if key not in schema]
        for key, sub in schema.items():
            if key in value:
                errors += schema_errors(value[key], sub, f"{where}.{key}")
        return errors
    types = schema if isinstance(schema, tuple) else (schema,)
    # bool is an int subclass; never accept it where a number is required.
    if isinstance(value, bool) and bool not in types:
        return [f"{where}: expected {'/'.join(t.__name__ for t in types)}"]
    return [] if isinstance(value, types) else [
        f"{where}: expected {'/'.join(t.__name__ for t in types)}"]


def read_env_token(lines, wanted):
    for line in lines:
        name, sep, value = line.strip().removeprefix("export ").partition("=")
        if sep and name.strip() == wanted:
            try:
                words = shlex.split(value, comments=True)
            except ValueError:
                break
            if len(words) == 1 and words[0] and words[0].isascii() and words[0].isprintable():
                return words[0]
            break
    return None


def read_token():
    """Return (bearer, auth): the enrolled test-client bearer if set, else the shared one."""
    lines = (REPO / ".local/.env").read_text().splitlines()
    for name, auth in (("DOTDOT_E2E_TOKEN", "enrolled"), ("DOTDOT_TOKEN", "shared")):
        if token := read_env_token(lines, name):
            return token, auth
    raise ValueError("Set a nonempty DOTDOT_E2E_TOKEN or DOTDOT_TOKEN in .local/.env")


def rms(samples):
    return math.sqrt(sum(sample * sample for sample in samples) / len(samples))


def render_speech(text, voice="Samantha", rate=None):
    """Render generated test speech to a file, never the default speaker."""
    with tempfile.TemporaryDirectory() as work:
        source, converted = Path(work) / "speech.aiff", Path(work) / "speech.wav"
        subprocess.run(["/usr/bin/say", "-v", voice, "-o", source,
                        *(["-r", str(rate)] if rate else []), text],
                       check=True, timeout=15, stderr=subprocess.DEVNULL)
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
    return pcm


def speech_frames():
    """Return (frames, index of the last frame containing speech)."""
    pcm = render_speech(QUESTION)
    size = FRAME_SAMPLES.size
    pcm += bytes(-len(pcm) % size)
    source_frames = list(FRAME_SAMPLES.iter_unpack(pcm))
    spoken = [i for i, samples in enumerate(source_frames) if rms(samples) >= SPEECH_RMS]
    if not spoken:
        raise ValueError("macOS say produced no frame above the speech threshold")
    # Sent at its natural level. The bridge applies its legacy x8 Show gain only to an
    # enrolled echo_show; this client is unenrolled or enrolled as a test_client.
    frames = [FRAME_SAMPLES.pack(*samples) for samples in source_frames]
    return frames + [bytes(size)] * 50, spoken[-1]  # One second of silence for endpointing.


async def send_audio(ws, frames, last_speech, marks):
    started = monotonic()
    for seq, frame in enumerate(frames):
        await asyncio.sleep(max(0, started + seq * FRAME_SECONDS - monotonic()))
        await ws.send(UPLINK_HEADER.pack(1, seq) + frame)
        if seq == last_speech:
            marks["speech_end"] = monotonic() + FRAME_SECONDS


def control(message):
    event = json.loads(message)
    if event.get("type") == "error" or event.get("state") == "error":
        raise ValueError("Bridge reported a voice session error")
    return event


def ms(start, end):
    return None if start is None or end is None else round((end - start) * 1000)


async def synthetic_turn(url, token, metrics, on_first_audio):
    frames, last_speech = speech_frames()
    metrics["speech_ms"] = round((last_speech + 1) * FRAME_SECONDS * 1000)
    connect_started = monotonic()
    async with connect(url, additional_headers={"Authorization": f"Bearer {token}"},
                       open_timeout=8, close_timeout=3, proxy=None) as ws:
        metrics["connect_ms"] = ms(connect_started, monotonic())
        await ws.send(json.dumps({
            "type": "hello", "device_id": "mingdot-e2e",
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
                    metrics["trigger_to_listening_ms"] = ms(trigger_at, monotonic())
                    break
                if state == "idle":
                    raise ValueError("Bridge returned to idle before listening")
        marks = {"audio_started": monotonic(), "speech_end": None, "first_audio": None}
        async with asyncio.TaskGroup() as tasks:
            tasks.create_task(send_audio(ws, frames, last_speech, marks))
            await collect_reply(ws, marks, metrics, on_first_audio)
        metrics["first_reply_ms"] = ms(marks["audio_started"], marks["first_audio"])
        metrics["speech_end_to_first_audio_ms"] = ms(marks["speech_end"], marks["first_audio"])
        metrics["trigger_to_first_audio_ms"] = ms(trigger_at, marks["first_audio"])


async def collect_reply(ws, marks, metrics, on_first_audio):
    deadline = marks["audio_started"] + 35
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
        level = rms(FRAME_SAMPLES.unpack_from(message, UPLINK_HEADER.size))
        metrics["down_frames"] += 1
        metrics["max_rms"] = max(metrics["max_rms"], level)
        if level >= LOUD_RMS:
            last_loud = monotonic()
            metrics["down_loud"] += 1
            if marks["first_audio"] is None:
                marks["first_audio"] = last_loud
                on_first_audio()


def ssh_args(host, command):
    return ["ssh", "-T", "-o", "BatchMode=yes", "-o", "ConnectTimeout=5",
            "-o", "ServerAliveInterval=5", "-o", "ServerAliveCountMax=2", f"root@{host}", command]


def ssh(host, command):
    return subprocess.run(ssh_args(host, command), check=True, capture_output=True,
                          timeout=15).stdout


def show_health(show, bridge_ip, bridge_port):
    # /proc/net/tcp represents IPv4 addresses as little-endian hex on the Show.
    peer = f"{bridge_ip.packed[::-1].hex().upper()}:{bridge_port:04X}"
    output = ssh(show, rf"""
set -e
pid=$(pidof -s techo5)
kill -0 "$pid"
printf 'techo5_pid=%s\n' "$pid"
printf 'exe_sha256=%s\n' "$(sha256sum /proc/$pid/exe | cut -d' ' -f1)"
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
' {SHOW_LOG}
awk '/^MemFree:/ {{print "free_kib=" $2}}' /proc/meminfo
receipt=$(cat /data/techo5-linux/mingdot/boot-receipt 2>/dev/null || true)
printf 'boot_receipt=%s\n' "$receipt"
""").decode()
    fields = dict(line.split("=", 1) for line in output.splitlines())
    return {
        "techo5_pid": int(fields["techo5_pid"]),
        "exe_sha256": fields["exe_sha256"],
        "bridge_connected": fields["bridge_socket"] == fields["bridge_logged"] == "true",
        "mic_gate_blocked": {"true": True, "false": False}.get(fields["mic_gate_blocked"]),
        "free_ram_mb": round(int(fields["free_kib"]) / 1024, 1),
        "boot_receipt": fields.get("boot_receipt") or None,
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


class ScreenGrab:
    """Capture the framebuffer once, in a thread, so the voice turn keeps reading."""

    def __init__(self, show, destination):
        self.show, self.destination = show, destination
        self.thread, self.error, self.started = None, None, None

    def start(self):
        if self.thread is None:
            self.started = monotonic()
            self.thread = threading.Thread(target=self._run, daemon=True)
            self.thread.start()

    def _run(self):
        try:
            capture_screen(self.show, self.destination)
        except Exception as error:  # Reported by join(), not lost in the thread.
            self.error = error

    def join(self):
        if self.thread is None:
            raise ValueError("no reply audio arrived, so no screenshot was taken")
        self.thread.join(30)
        if self.thread.is_alive():
            raise ValueError("framebuffer capture timed out")
        if self.error is not None:
            raise self.error


LOG_LINE = re.compile(r"^\S \[(\d+\.\d+)\] mingdot: (.*)$")


async def show_turn(show, metrics, grab, timing):
    """Await a Show-owned call started by a person and time it from the Show's log."""
    # First line is the Show's uptime, so Show log timestamps can be placed on the Mac clock.
    proc = await asyncio.create_subprocess_exec(
        *ssh_args(show, f"cat /proc/uptime; exec tail -n 0 -f {SHOW_LOG}"),
        stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.DEVNULL)
    try:
        first = await asyncio.wait_for(proc.stdout.readline(), 10)
        offset = monotonic() - float(first.split()[0])  # Mac monotonic minus Show uptime.

        async def expect(pattern, timeout, fail=()):
            async with asyncio.timeout(timeout):
                while True:
                    line = (await proc.stdout.readline()).decode(errors="replace").rstrip()
                    if not line:
                        raise ValueError("Show log stream ended")
                    match = LOG_LINE.match(line)
                    if not match:
                        continue
                    stamp, text = float(match[1]), match[2]
                    for bad in fail:
                        if bad in text:
                            raise ValueError(f"Show logged '{bad}'")
                    if re.search(pattern, text):
                        return stamp, text

        print("Say 'Hello Meta' and a question at the Show (waiting 2 minutes).", file=sys.stderr)
        try:
            wake_at, _ = await expect(r"^wake accepted", 120)
        except TimeoutError:
            raise ValueError("Show did not accept a wake phrase") from None
        fails = ("pairing required", "reconnecting", "state=idle")
        listen_at, _ = await expect(r"bridge state state=listening", 15, fails)
        metrics["trigger_to_listening_ms"] = round((listen_at - wake_at) * 1000)
        speak_at, _ = await expect(r"bridge state state=speaking", 30, ("turn ended",))
        grab.start()
        _, ended = await expect(r"^turn ended", 60)
        try:
            _, timing_line = await expect(r"^turn timing ", 2)
            timing.update(parse_fields(timing_line))
        except TimeoutError:
            pass  # Builds before the A0 Show timing line do not emit it.
        first_audio = speak_at
        if timing.get("first_audible_play_ms", -1) >= 0 and "wake_ms" in timing:
            first_audio = (timing["wake_ms"] + timing["first_audible_play_ms"]) / 1000
        metrics["trigger_to_first_audio_ms"] = round((first_audio - wake_at) * 1000)
        fields = parse_fields(ended)
        metrics["down_frames"] = int(fields.get("downlink_frames", 0))
        if fields.get("downlink_signal") != "true":
            raise ValueError("Show turn ended without a non-silent reply")
        return round((grab.started - offset - speak_at) * 1000)
    finally:
        proc.kill()
        await proc.wait()


def parse_fields(text):
    fields = {}
    for key, value in re.findall(r"(\w+)=(\"[^\"]*\"|\S+)", text):
        try:
            fields[key] = int(value)
        except ValueError:
            fields[key] = value.strip('"')
    return fields


def error_summary(error):
    if isinstance(error, BaseExceptionGroup):
        return "; ".join(error_summary(item) for item in error.exceptions)
    if isinstance(error, InvalidStatus):
        return f"WebSocket handshake returned HTTP {error.response.status_code}"
    if isinstance(error, TimeoutError):
        return "timed out"
    if isinstance(error, ValueError) and not isinstance(error, json.JSONDecodeError):
        return str(error)
    if isinstance(error, subprocess.CalledProcessError):
        return f"{error.cmd[0]} exited {error.returncode}"
    return type(error).__name__


def main():
    if any(flag in sys.argv[1:] for flag in ("--regression", "--promotion", "--acoustic")):
        from show_regression import run
        return run(render_speech, ssh_args, SHOW_LOG)
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.allow_abbrev = False
    parser.add_argument("--bridge", required=True, help="Bridge WebSocket URL (ws://IPv4:port/ws)")
    parser.add_argument("--show", required=True, type=ipaddress.IPv4Address, help="Show IPv4 address")
    parser.add_argument("--show-turn", action="store_true",
                        help="time a call a person starts at the Show instead of the synthetic client")
    parser.add_argument("--screenshot", type=Path, default=SCREENSHOT)
    args = parser.parse_args()
    args.mode = "show" if args.show_turn else "synthetic"
    try:
        url = urlsplit(args.bridge)
        bridge_ip = ipaddress.IPv4Address(url.hostname)
        if (url.scheme not in {"ws", "wss"} or not url.port or url.path != "/ws"
                or url.username is not None or url.query or url.fragment):
            raise ValueError
    except ValueError:
        parser.error("--bridge must be a ws://IPv4:port/ws or wss://IPv4:port/ws URL")

    voice = dict(connect_ms=None, trigger_to_listening_ms=None,
                 speech_end_to_first_audio_ms=None, trigger_to_first_audio_ms=None,
                 first_reply_ms=None, speech_ms=None, down_frames=0, down_loud=0, max_rms=0)
    result = {
        "schema_version": SCHEMA_VERSION,
        "mode": args.mode,
        "measures": dict(MEASURES[args.mode]),
        "voice": voice,
        "show": None,
        "screenshot": {"path": None, "show_phase": None,
                       "show_owned_call": args.mode == "show",
                       "captured_after_first_audio_ms": None},
        "show_timing": None,
        "errors": [],
    }
    grab = ScreenGrab(args.show, args.screenshot)
    timing = {}

    def turn():
        if args.mode == "show":
            lag = asyncio.run(show_turn(args.show, voice, grab, timing))
            result["screenshot"]["captured_after_first_audio_ms"] = lag
            result["screenshot"]["show_phase"] = "speaking"
        else:
            token, result["measures"]["auth"] = read_token()
            asyncio.run(synthetic_turn(args.bridge, token, voice, grab.start))
            result["screenshot"]["captured_after_first_audio_ms"] = 0
            result["screenshot"]["show_phase"] = "not_in_call"

    for name, check in (
        ("show", lambda: show_health(args.show, bridge_ip, url.port)),
        ("voice", turn),
        ("screenshot", grab.join),
    ):
        try:
            value = check()
            if name == "show":
                result["show"] = value
                if not value["bridge_connected"] or value["mic_gate_blocked"] is not False:
                    result["errors"].append("show: bridge connection or open mic gate not verified")
            elif name == "screenshot":
                result["screenshot"]["path"] = str(args.screenshot)
        except (OSError, ValueError, KeyError, TimeoutError, WebSocketException,
                subprocess.SubprocessError, ExceptionGroup) as error:
            result["errors"].append(f"{name}: {error_summary(error)}")
            if name == "screenshot":
                result["screenshot"]["show_phase"] = None
                result["screenshot"]["captured_after_first_audio_ms"] = None

    result["show_timing"] = timing or None
    if args.mode == "synthetic" and (voice["down_loud"] < MIN_LOUD_FRAMES
                                     or voice["max_rms"] < MIN_MAX_RMS):
        result["errors"].append(
            f"voice: need down_loud >= {MIN_LOUD_FRAMES} and max_rms >= {MIN_MAX_RMS}")
    if args.mode == "synthetic":
        for key in ("trigger_to_listening_ms", "speech_end_to_first_audio_ms",
                    "trigger_to_first_audio_ms"):
            if voice[key] is None and not result["errors"]:
                result["errors"].append(f"voice: {key} was not measured")
    voice["max_rms"] = round(voice["max_rms"], 2)
    result["errors"] += [f"schema: {problem}" for problem in schema_errors(result, SCHEMA)]
    print(json.dumps(result, indent=2))
    return int(bool(result["errors"]))


if __name__ == "__main__":
    raise SystemExit(main())
