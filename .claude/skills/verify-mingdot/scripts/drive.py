#!/usr/bin/env python3
"""Drive one live voice turn through the bridge's satellite WebSocket as device_id mingdot-e2e.

Run (from anywhere; -I keeps the interpreter isolated):
  uv run -q --with websockets --with pillow python -I <skill>/scripts/drive.py MODE --run DIR [--phrase TEXT] [--stop-after-ms N]

MODE
  question   trigger -> listening, speak a question, wait for the full reply (1.5 s quiet), hang up.
             Metrics: trigger_to_listening_ms, speech_end_to_first_audio_ms, trigger_to_first_audio_ms.
  goodbye    speak a farewell and keep the socket open until the bridge sends idle (Meta hung up).
             Metrics: idle reason, downlink/loud frames, last loud frame vs idle (the goodbye drain).
  stop       ask for a long answer, send trigger stop N ms after the first loud reply frame.
             Metrics: stop_to_idle_ms, idle reason, frames and loud frames after the stop.

Speech is rendered with macOS `say` and sent as 20 ms 16 kHz PCM, reusing tools/verify-show.py
(speech_frames, send_audio, collect_reply). Its main() is never called: it SSHes to the Show.
After the turn the helper waits for the bridge's log lines and records admission_ms, path,
preroll_frames, preroll_dropped, the stop reason and Muse frame totals.

Writes DIR/<mode>-<HHMMSS>.json and DIR/<mode>-<HHMMSS>.bridge.log. Exit 0 on PASS, 1 on FAIL,
2 when the bridge was busy (another satellite owns the turn; nothing was driven).
"""

import argparse
import asyncio
import datetime as dt
import importlib.util
import json
import os
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


me = load("me", HERE / "mingdot_env.py")
vs = load("vs", HERE.parents[3] / "tools/verify-show.py")  # This checkout's tools/.
from websockets.asyncio.client import connect  # noqa: E402

PHRASES = {
    "question": vs.QUESTION,
    "goodbye": "Thank you, that is all for now. Goodbye!",
    "stop": "Please tell me a long story about the moon, at least eight sentences.",
}


class Busy(Exception):
    pass


class Recorder:
    """Wraps the socket so every received message is timestamped, then forwards it."""

    def __init__(self, ws, t0):
        self.ws, self.t0 = ws, t0
        self.states, self.down, self.loud = [], [], []

    def t(self):
        return round((time.monotonic() - self.t0) * 1000)

    async def recv(self):
        m = await self.ws.recv()
        if isinstance(m, str):
            e = json.loads(m)
            if e.get("type") in ("state", "error", "reply_context", "earcon"):
                self.states.append({"ms": self.t(), **e})
        elif len(m) == vs.UPLINK_HEADER.size + vs.FRAME_SAMPLES.size and m[0] == 2:
            now = self.t()
            self.down.append(now)
            if vs.rms(vs.FRAME_SAMPLES.unpack_from(m, vs.UPLINK_HEADER.size)) >= vs.LOUD_RMS:
                self.loud.append(now)
        return m

    async def send(self, m):
        await self.ws.send(m)


async def until_listening(rec):
    async with asyncio.timeout(25):
        while True:
            m = await rec.recv()
            if isinstance(m, str):
                e = json.loads(m)
                if e.get("state") == "listening":
                    return
                if e.get("state") == "idle":
                    raise Busy(e.get("reason"))
                if e.get("type") == "error" or e.get("state") == "error":
                    raise ValueError(f"bridge error before listening: {e}")


async def until_idle(rec, seconds):
    try:
        async with asyncio.timeout(seconds):
            while True:
                m = await rec.recv()
                if isinstance(m, str) and json.loads(m).get("state") == "idle":
                    return json.loads(m).get("reason")
    except TimeoutError:
        return None


async def turn(mode, url, token, phrase, stop_after_ms):
    vs.QUESTION = phrase
    frames, last_speech = vs.speech_frames()
    r = {"mode": mode, "phrase": phrase, "speech_ms": round((last_speech + 1) * vs.FRAME_SECONDS * 1000)}
    async with connect(url, additional_headers={"Authorization": f"Bearer {token}"},
                       open_timeout=8, close_timeout=3, proxy=None) as ws:
        t0 = time.monotonic()
        rec = Recorder(ws, t0)
        await ws.send(json.dumps({"type": "hello", "device_id": me.E2E_DEVICE,
                                  "protocol_version": 1, "muted": False}))
        welcome = json.loads(await asyncio.wait_for(ws.recv(), 5))
        if welcome.get("type") != "welcome":
            raise ValueError(f"expected welcome, got {welcome.get('type')}")
        r["welcome_session_state"] = welcome.get("session_state")
        trigger_at = rec.t()
        await ws.send(json.dumps({"type": "trigger", "action": "start",
                                  "source": "wake_word", "keyword": "hello_meta"}))
        await until_listening(rec)
        r["trigger_to_listening_ms"] = rec.t() - trigger_at
        marks = {"audio_started": time.monotonic(), "speech_end": None, "first_audio": None}

        if mode == "question":
            metrics = {"down_frames": 0, "down_loud": 0, "max_rms": 0}
            async with asyncio.TaskGroup() as tasks:
                tasks.create_task(vs.send_audio(rec, frames, last_speech, marks))
                await vs.collect_reply(rec, marks, metrics, lambda: None)
            r["max_rms"] = round(metrics["max_rms"])
            r["speech_end_to_first_audio_ms"] = vs.ms(marks["speech_end"], marks["first_audio"])
            r["trigger_to_first_audio_ms"] = (vs.ms(t0, marks["first_audio"]) - trigger_at
                                              if marks["first_audio"] else None)
            r["socket_idle_reason"] = None
        else:
            sender = asyncio.create_task(vs.send_audio(rec, frames, last_speech, marks))
            if mode == "goodbye":
                r["socket_idle_reason"] = await until_idle(rec, 45)
            else:  # stop
                async with asyncio.timeout(30):
                    while not rec.loud:
                        await rec.recv()
                end = time.monotonic() + stop_after_ms / 1000
                while time.monotonic() < end:
                    try:
                        await asyncio.wait_for(rec.recv(), end - time.monotonic())
                    except TimeoutError:
                        break
                stop_at = rec.t()
                await ws.send(json.dumps({"type": "trigger", "action": "stop",
                                          "source": "wake_word", "keyword": "hello_meta"}))
                r["socket_idle_reason"] = await until_idle(rec, 10)
                idle = [s["ms"] for s in rec.states if s.get("state") == "idle"]
                r["stop_sent_ms"] = stop_at
                r["stop_to_idle_ms"] = idle[-1] - stop_at if idle else None
                r["frames_after_stop"] = sum(1 for x in rec.down if x > stop_at)
                r["loud_after_stop_300ms"] = sum(1 for x in rec.loud if x > stop_at + 300)
            sender.cancel()
            first = rec.loud[0] if rec.loud else None
            se = vs.ms(t0, marks["speech_end"]) if marks["speech_end"] else None
            r["trigger_to_first_audio_ms"] = first - trigger_at if first is not None else None
            r["speech_end_to_first_audio_ms"] = first - se if first is not None and se else None
        r["downlink_frames"] = len(rec.down)
        r["loud_frames"] = len(rec.loud)
        r["first_loud_ms"] = rec.loud[0] if rec.loud else None
        r["last_loud_ms"] = rec.loud[-1] if rec.loud else None
        r["last_downlink_ms"] = rec.down[-1] if rec.down else None
        idle = [s["ms"] for s in rec.states if s.get("state") == "idle"]
        r["idle_ms"] = idle[-1] if idle else None
        r["states"] = rec.states
    return r


def bridge_fields(since, until):
    lines = me.log_lines(since=since, until=until)
    out = {"hello_client_id": None, "call_is_live": None, "call_started": None,
           "call_stopped_reason": None, "frame_totals": None}
    seen_hello = False
    for ts, _, _, msg in lines:
        f = me.fields(msg)
        if "Satellite Hello received" in msg and f.get("device_id") == me.E2E_DEVICE:
            out["hello_client_id"], seen_hello = f.get("client_id"), True
        elif not seen_hello:
            continue
        elif "call is live" in msg and not out["call_is_live"]:
            out["call_is_live"] = {k: f.get(k) for k in
                                   ("path", "admission_ms", "backend_start_ms", "admission_http_ms", "warm_age_ms")}
        elif "Voice call started" in msg and not out["call_started"]:
            out["call_started"] = {k: f.get(k) for k in ("source", "keyword", "preroll_frames", "preroll_dropped")}
        elif "Voice call stopped" in msg and not out["call_stopped_reason"]:
            out["call_stopped_reason"] = f.get("reason")
        elif "Muse voice frame totals" in msg and not out["frame_totals"]:
            out["frame_totals"] = {k: v for k, v in f.items()}
    return out, lines


def verdict(r):
    b = r["bridge"]
    problems = []
    if b["call_is_live"] is None:
        problems.append("no 'call is live' line for this turn")
    if r["mode"] == "question":
        if r["trigger_to_first_audio_ms"] is None:
            problems.append("no audible reply")
        elif r["loud_frames"] < vs.MIN_LOUD_FRAMES:
            problems.append(f"reply too short: {r['loud_frames']} loud frames")
    elif r["mode"] == "goodbye":
        if r["socket_idle_reason"] not in ("remote_stop", "remote_end"):
            problems.append(f"Meta did not hang up: idle reason {r['socket_idle_reason']}")
        if r["loud_frames"] < vs.MIN_LOUD_FRAMES:
            problems.append(f"goodbye reply not drained: {r['loud_frames']} loud frames")
    elif r["mode"] == "stop":
        if r.get("stop_to_idle_ms") is None or r["stop_to_idle_ms"] > 3000:
            problems.append(f"no idle within 3 s of stop: {r.get('stop_to_idle_ms')}")
        if r.get("loud_after_stop_300ms"):
            problems.append(f"{r['loud_after_stop_300ms']} loud frames arrived more than 300 ms after the stop")
        if not str(b["call_stopped_reason"]).startswith("trigger_stop"):
            problems.append(f"bridge stop reason {b['call_stopped_reason']}")
    return problems


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("mode", choices=PHRASES)
    ap.add_argument("--run", required=True, help="evidence dir from: python3 -I mingdot_env.py new-run")
    ap.add_argument("--phrase")
    ap.add_argument("--stop-after-ms", type=int, default=1000)
    ap.add_argument("--url", help="default: from the bridge log's 'listening for satellite' line")
    a = ap.parse_args()
    run = Path(a.run)
    stamp = dt.datetime.now(dt.timezone.utc).strftime("%H%M%S")
    pidfile = run / f"drive-{a.mode}-{stamp}.pid"
    pidfile.write_text(str(os.getpid()))
    token, auth = me.token()
    url = a.url or me.bridge_url()
    started = me.utcnow() - dt.timedelta(seconds=1)
    try:
        r = asyncio.run(turn(a.mode, url, token, a.phrase or PHRASES[a.mode], a.stop_after_ms))
        code = 0
    except Busy as busy:
        r, code = {"mode": a.mode, "busy": str(busy)}, 2
    except Exception as err:  # Record the failure as evidence, then exit 1.
        r, code = {"mode": a.mode, "error": f"{type(err).__name__}: {err}"}, 1
    time.sleep(2.5)  # Stop reason and frame totals are logged after the socket closes.
    r["auth"] = auth
    r["started_utc"] = started
    r["bridge"], lines = bridge_fields(started, me.utcnow())
    if code == 0:
        r["problems"] = verdict(r)
        code = 1 if r["problems"] else 0
    r["verdict"] = {0: "PASS", 1: "FAIL", 2: "BUSY"}[code]
    me.write_json(run / f"{a.mode}-{stamp}.json", r)
    (run / f"{a.mode}-{stamp}.bridge.log").write_text(
        "".join(f"{ts:%Y-%m-%dT%H:%M:%S.%fZ} {lvl} {tgt} {msg}\n" for ts, lvl, tgt, msg in lines))
    pidfile.unlink(missing_ok=True)
    keys = ("verdict", "trigger_to_listening_ms", "speech_end_to_first_audio_ms", "trigger_to_first_audio_ms",
            "stop_to_idle_ms", "frames_after_stop", "loud_after_stop_300ms", "socket_idle_reason",
            "downlink_frames", "loud_frames", "last_loud_ms", "idle_ms", "problems", "busy", "error")
    summary = {k: r[k] for k in keys if k in r}
    summary["bridge"] = {k: r["bridge"][k] for k in ("call_is_live", "call_started", "call_stopped_reason")}
    print(json.dumps(summary, default=str))
    sys.exit(code)


if __name__ == "__main__":
    main()
