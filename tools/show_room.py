"""Single supervised acoustic trial. No mic recording, off-device transcript or remote controls."""

from collections import Counter
from datetime import datetime
import ipaddress
import json
import math
import os
from pathlib import Path
import re
import select
import subprocess
import tempfile
import time
import wave
from zoneinfo import ZoneInfo

from show_regression import POLICY, blocked, digest, gate, private_json
from show_wake import ALIASES, VOICES

PACIFIC = ZoneInfo("America/Los_Angeles")
PROMPTS = {
    "wake": (),
    "endpoint": ("What is seven plus", "five?"),
    "barge": ("Count slowly from one to ten.", "Stop counting. What is two plus two?"),
    "interrupt": ("Count slowly from one to ten.", "What is seven plus five?"),
    "negative": (),
}


class Stop(Exception):
    """Public reason codes only."""


def permit(plan, state, hashes, now):
    if (
        plan.get("owner_approved") is not True
        or plan.get("lead_released") is not True
        or plan.get("target") != "show"
        or plan.get("candidate") != hashes
        or not re.fullmatch(r"[a-zA-Z0-9_-]{8,64}", plan["trial"])
        or not plan["operator"]
        or not plan["speaker_uid"].strip()
        or plan["voice"] not in VOICES
        or plan["alias"] not in ALIASES
        or plan["scenario"] not in PROMPTS
    ):
        raise Stop("missing or mismatched release")
    if not (
        plan["start"] <= now < plan["end"] <= plan["start"] + 900
        and 10 <= datetime.fromtimestamp(now, PACIFIC).hour < 18
    ):
        raise Stop("outside release or quiet hours")
    if not (
        0 < plan["gain"] <= plan["calibrated_cap"] <= 0.12
        and 0 < plan["distance_m"] <= 10
        and 0 < plan["measured_dba"] <= 60
        and 0 <= plan["ambient_dba"] < 60
        and 0 < plan["show_step"] <= 12
        and 0 < plan["system_volume"] <= 50
    ):
        raise Stop("missing calibration or level over cap")
    if (
        state.get("trial") != plan["trial"]
        or not 0 <= now - state["at"] <= 1
        or state.get("abort") is not False
        or state.get("other_call") is not False
        or any(
            state.get(k) is not True
            for k in (
                "household_clear",
                "operator_present",
                "speaker_ready",
                "local_stop_ready",
                "quiet_hours_clear",
            )
        )
        or any(state.get(k) != plan[k] for k in ("speaker_uid", "system_volume", "show_step"))
        or state.get("bridge_hash") != hashes["bridge_binary"]
    ):
        raise Stop("household interlock absent, stale or unsafe")


def check_window(cfg, original, hashes):
    if private_json(cfg["window"]) != original:
        raise Stop("release changed")
    state = private_json(cfg["interlock"])
    permit(original, state, hashes, time.time())
    return state


def stop_child(proc):
    if proc.poll() is None:
        proc.kill()
    proc.wait(timeout=3)


class BridgeEvents:
    """Read a local append-only log from the current EOF. Keep no raw records."""

    def __init__(self, path, alias):
        self.path, self.alias = path, alias
        st = path.stat()
        self.identity = (st.st_dev, st.st_ino)
        self.position = st.st_size
        self.started = self.admitted = self.stopped = False
        self.interrupted = self.resumed = False

    def poll(self, armed):
        st = self.path.stat()
        if (
            st.st_dev,
            st.st_ino,
        ) != self.identity or not self.position <= st.st_size <= self.position + 131072:
            raise Stop("bridge log changed or fell behind")
        with self.path.open("rb") as log:
            log.seek(self.position)
            for line in log.read(131072).splitlines(keepends=True):
                if not line.endswith(b"\n"):
                    break
                self.position += len(line)
                self.event(re.sub(r"\x1b\[[\d;]*m", "", line.decode(errors="replace")), armed)

    def event(self, line, armed):
        if "Failed to start call" in line or re.search(r"(HTTP |status=)502\b", line):
            raise Stop("lost provider admission")
        if "realtime voice call is live" in line:
            if not armed or self.admitted or "reply_pause=true" not in line:
                raise Stop("foreign or incompatible provider call")
            self.admitted = True
        if "Voice call started" in line:
            if (
                not armed
                or not self.admitted
                or self.started
                or not re.search(r'\bsource="?wakeword\b', line)
                or not re.search(r'\bkeyword="?' + self.alias + r"\b", line)
            ):
                raise Stop("unexpected bridge call")
            self.started = True
        if "reason=reply_interrupted" in line or "Reply interrupted; closing call" in line:
            raise Stop("Interrupt ended the call")
        if "Reply interrupted; microphone still active" in line:
            if not self.started or self.interrupted or self.stopped:
                raise Stop("unexpected interrupt")
            self.interrupted = True
        if "Interrupted call accepted next speech" in line:
            if not self.interrupted or self.resumed or self.stopped:
                raise Stop("missing interrupt or duplicate next turn")
            self.resumed = True
        if "Voice call stopped" in line:
            if self.interrupted and (not self.resumed or "trigger_stop:wakeword" not in line):
                raise Stop("explicit End Call missing after follow-up")
            if not self.started or self.stopped:
                raise Stop("unexpected bridge stop")
            self.stopped = True


class Monitor:
    """Read only fresh Show events. The operator interlock also watches room and bridge."""

    def __init__(self, cfg, plan, hashes, args, show_log):
        self.cfg, self.plan, self.hashes = cfg, plan, hashes
        self.bridge = BridgeEvents(cfg["bridge_log"], plan["alias"])
        self.phase = "idle"
        self.wake = None
        self.listen = None
        self.speak = None
        self.action = None
        self.turn = self.next_epoch = None
        self.local_only = self.listening_again = self.next_playback = False
        self.barges = None
        self.timing = None
        self.ended = False
        self.buf = b""
        self.started = time.monotonic()
        self.arm_at = None
        host = ipaddress.IPv4Address(plan["show"])
        if not host.is_private or host.is_loopback or host.is_unspecified:
            raise Stop("local Show required")
        cmd = (
            'set -e; pid=$(pidof -s techo5); test -n "$pid"; '
            "cd /data/techo5-linux/mingdot/kws; "
            "sha256sum /proc/$pid/exe keywords.txt kws encoder.onnx decoder.onnx joiner.onnx tokens.txt; "
            f"cat /proc/uptime; exec tail -n 0 -f {show_log}"
        )
        self.check()
        self.proc = subprocess.Popen(
            args(host, cmd), stdout=subprocess.PIPE, bufsize=0, stderr=subprocess.DEVNULL
        )
        try:
            for name in (
                "show_binary",
                "keywords",
                "kws",
                "encoder.onnx",
                "decoder.onnx",
                "joiner.onnx",
                "tokens.txt",
            ):
                if self.line().split()[0] != hashes[name]:
                    raise Stop("wrong active Show or worker files")
            self.offset = time.monotonic() - float(self.line().split()[0])
        except BaseException:
            stop_child(self.proc)
            raise

    def line(self):
        if not select.select([self.proc.stdout], [], [], 5)[0]:
            raise Stop("missing Show readback")
        return self.proc.stdout.readline(512).decode("ascii", errors="replace")

    def check(self):
        if time.monotonic() - self.started > 90:
            raise Stop("trial timeout")
        state = check_window(self.cfg, self.plan, self.hashes)
        if (
            self.wake is not None
            and self.phase not in ("teardown", "wake")
            and state.get("test_owned") is not True
        ):
            raise Stop("operator withdrew ownership")
        if self.wake is None and state.get("idle") is not True:
            raise Stop("real wake or call")
        return state

    def event(self, at, text):
        if any(
            s in text
            for s in (
                "tap accepted",
                "reconnecting",
                "pairing required",
                "mic gate blocked=true",
                "bridge rejected",
                "state=error",
                "worker exited",
            )
        ):
            raise Stop("unexpected call or lost readiness")
        if text.startswith("wake accepted"):
            if (
                self.phase != "wake"
                or self.wake is not None
                or self.plan["scenario"] == "negative"
                or self.arm_at is None
                or at < self.arm_at
                or text.split("phrase=")[-1].strip() != self.plan["alias"]
            ):
                raise Stop("unexpected wake")
            self.wake = at
        elif "bridge state state=" in text:
            value = text.split("state=")[1].split()[0]
            if self.wake is None:
                raise Stop("foreign call")
            if self.plan.get("scenario") == "interrupt" and self.action == 1:
                if value in ("idle", "connecting", "error"):
                    raise Stop("lost original call after interrupt")
                if value == "listening" and self.local_only:
                    self.listening_again = True
                if value == "speaking" and self.listening_again and not self.next_epoch:
                    raise Stop("old reply returned before new speech")
            if value == "listening" and self.listen is None:
                self.listen = at
            if value == "speaking" and self.speak is None:
                if self.phase not in ("answer", "overlap"):
                    raise Stop("unexpected early reply")
                self.speak = at
        elif text.startswith("local playback fenced"):
            action = int(re.search(r"action=(\d+)", text)[1])
            generation = int(re.search(r"generation=(\d+)", text)[1])
            if action == 1:
                if (
                    self.plan["scenario"] != "interrupt"
                    or self.speak is None
                    or self.action is not None
                    or at < self.speak
                ):
                    raise Stop("unexpected interrupt tap")
                self.turn = generation
            elif self.plan["scenario"] == "interrupt" and (
                self.turn != generation or not self.next_playback
            ):
                raise Stop("End Call before same-call reply")
            self.action = action
        elif text.startswith("reply interrupt result"):
            if self.action != 1 or self.local_only or "status=local_only" not in text:
                raise Stop("Interrupt did not preserve the call")
            self.local_only = True
        elif (
            text.startswith(("next speech accepted", "post-interrupt playback"))
            and self.plan["scenario"] == "interrupt"
        ):
            generation = int(re.search(r"generation=(\d+)", text)[1])
            epoch = int(re.search(r"epoch=(\d+)", text)[1])
            if (
                self.phase != "followup"
                or generation != self.turn
                or not self.listening_again
                or self.action != 1
            ):
                raise Stop("unrelated or premature second turn")
            if text.startswith("next speech accepted"):
                if self.next_epoch is not None:
                    raise Stop("unexpected extra speech")
                self.next_epoch = epoch
            elif epoch == self.next_epoch:
                self.next_playback = True
            else:
                raise Stop("next reply on wrong epoch")
        elif text.startswith("turn ended"):
            self.ended = True
            match = re.search(r"local_barges=(\d+)", text)
            self.barges = int(match[1]) if match else None
        elif text.startswith("turn timing "):
            self.timing = {k: int(v) for k, v in re.findall(r"(\w+)=(-?\d+)", text)}

    def tick(self):
        state = self.check()
        self.bridge.poll(self.arm_at is not None and self.plan["scenario"] != "negative")
        if self.bridge.stopped and self.phase != "teardown":
            raise Stop("call ended during stimulus")
        if self.proc.poll() is not None:
            raise Stop("lost Show monitor")
        if select.select([self.proc.stdout], [], [], 0)[0]:
            data = os.read(self.proc.stdout.fileno(), 65536)
            if not data or len(self.buf) + len(data) > 131072:
                raise Stop("unhealthy Show stream")
            self.buf += data
            while b"\n" in self.buf:
                line, self.buf = self.buf.split(b"\n", 1)
                m = re.match(rb"^\S \[\s*([\d.]+)\] mingdot: (.*)", line)
                if m:
                    self.event(float(m[1]) + self.offset, m[2].decode(errors="replace"))
        if self.ended and self.phase != "teardown":
            raise Stop("call ended unexpectedly")
        return state

    def wait(self, seconds, condition=None):
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            state = self.tick()
            if condition and condition(state):
                return
            time.sleep(0.025)
        if condition:
            raise Stop("expected event missing")

    def play(self, filename):
        # The helper binds one UID and reads a watchdog byte for each
        # 150 ms lease. It changes neither the default device nor its volume.
        trial = self.plan
        self.tick()
        proc = subprocess.Popen(
            [self.cfg["player"], filename],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
        )
        try:
            proc.stdin.write((trial["speaker_uid"] + "\n" + str(trial["gain"]) + "\n").encode())
            proc.stdin.flush()
            if (
                not select.select([proc.stdout], [], [], 3)[0]
                or proc.stdout.readline() != b"READY\n"
            ):
                raise Stop("speaker unavailable")
            self.tick()
            if self.phase == "wake":
                self.arm_at = time.monotonic()
            end = time.monotonic() + 10
            while proc.poll() is None:
                state = self.tick()
                if self.phase == "wake" and self.wake is not None:
                    return
                if self.phase != "wake" and state.get("test_owned") is not True:
                    raise Stop("unconfirmed call")
                if time.monotonic() > end:
                    raise Stop("speaker timeout")
                try:
                    proc.stdin.write(b"\x01")
                    proc.stdin.flush()
                except BrokenPipeError:
                    break
                time.sleep(0.025)
            if proc.wait(timeout=1) != 0:
                raise Stop("speaker stopped")
        finally:
            stop_child(proc)


def trial(cfg, plan, hashes, clips, args, show_log):
    monitor = Monitor(cfg, plan, hashes, args, show_log)
    scenario = plan["scenario"]
    try:
        monitor.wait(2)
        monitor.phase = "wake"
        monitor.play(clips[0])
        if scenario == "negative":
            monitor.wait(5)
            return {"status": "pass"}
        monitor.wait(
            8,
            lambda s: (
                monitor.listen is not None
                and s.get("test_owned") is True
                and monitor.bridge.started
            ),
        )
        if monitor.listen < monitor.wake:
            raise Stop("invalid admission")
        monitor.phase = "question"
        if scenario != "wake":
            monitor.play(clips[1])
        if scenario == "endpoint":
            monitor.wait(1.5)
            monitor.play(clips[2])
            question_end = time.monotonic()
        if scenario != "wake":
            monitor.phase = "answer"
            monitor.wait(12, lambda s: monitor.speak is not None)
        if scenario == "interrupt":
            monitor.wait(
                12,
                lambda s: (
                    monitor.listening_again
                    and monitor.bridge.interrupted
                    and s.get("test_owned") is True
                ),
            )
            monitor.phase = "followup"
            monitor.play(clips[2])
            monitor.wait(12, lambda s: monitor.next_playback and monitor.bridge.resumed)
        if scenario == "barge":
            monitor.phase = "overlap"
            monitor.play(clips[2])
        monitor.phase = "teardown"
        monitor.wait(
            30,
            lambda s: (
                monitor.ended
                and monitor.timing is not None
                and monitor.bridge.stopped
                and s.get("idle") is True
            ),
        )
        state = monitor.tick()
        t = monitor.timing
        listen = t["listening_ms"]
        audio = t["first_audible_play_ms"]
        expected_action = 2
        ok = (
            monitor.action == expected_action
            and 0 <= listen < POLICY["trigger_ms"]
            and t["ended_ms"] >= listen
            and monitor.barges == (1 if scenario == "barge" else 0)
        )
        if scenario != "wake":
            ok &= listen <= audio < POLICY["first_audio_ms"] and audio <= t["ended_ms"]
        row = {
            "trigger_to_listening_ms": listen,
            "first_audio_ms": audio,
            "action": monitor.action,
            "barges": monitor.barges,
            "clean_end": True,
        }
        if scenario == "endpoint":
            # Use the earlier of the UI and player events, reduced by
            # the operator's measured clock uncertainty.
            skew = state["clock_uncertainty_ms"]
            if type(skew) not in (int, float) or not 0 <= skew <= 100:
                raise Stop("clock not calibrated")
            first = min(monitor.speak, monitor.offset + (t["wake_ms"] + audio) / 1000)
            row["quiet_lower_bound_ms"] = math.floor((first - question_end) * 1000 - skew)
            ok &= row["quiet_lower_bound_ms"] > POLICY["quiet_ms"]
        if scenario == "interrupt":
            row["same_call_next_turn"] = bool(
                monitor.local_only
                and monitor.listening_again
                and monitor.next_playback
                and monitor.bridge.resumed
                and state.get("next_answer_correct") is True
            )
            ok &= row["same_call_next_turn"]
        if scenario in ("barge", "interrupt"):
            # Never substitute the local button flush time for audible drain.
            delay = state.get("measured_drain_ms")
            if type(delay) not in (int, float) or not 0 <= delay < 10000:
                raise Stop("no independent drain measurement")
            row["measured_drain_ms"] = delay
            ok &= delay < POLICY["drain_ms"]
        return gate(ok, **row)
    finally:
        stop_child(monitor.proc)


def acoustic(cfg, hashes, render, args, show_log):
    if not cfg.get("window") or not cfg["window"].is_file():
        return {"room": blocked("no approved operator window")}
    plan = private_json(cfg["window"])
    try:
        check_window(cfg, plan, hashes)
        if digest(cfg["player"]) != plan["player_hash"]:
            raise Stop("unapproved player")
        if "\n" in plan["speaker_uid"] or "\r" in plan["speaker_uid"]:
            raise Stop("invalid output")
    except Stop as e:
        return {"room": blocked(str(e))}
    proof = cfg["proof"]
    proof.mkdir(mode=0o700, parents=True, exist_ok=True)
    if proof.is_symlink() or proof.stat().st_uid != os.getuid() or proof.stat().st_mode & 0o077:
        return {"room": blocked("invalid receipt directory")}
    # Consume this trial before synthesis or playback. A retry needs a fresh release.
    path = proof / (plan["trial"] + ".json")
    row = dict(
        candidate=hashes,
        policy=POLICY,
        trial=plan["trial"],
        at=time.time(),
        alias=plan["alias"],
        scenario=plan["scenario"],
        distance_m=plan["distance_m"],
        measured_dba=plan["measured_dba"],
        ambient_dba=plan["ambient_dba"],
    )
    with path.open("x") as f:
        try:
            with tempfile.TemporaryDirectory() as folder:
                first = (
                    "The weather is getting better."
                    if plan["scenario"] == "negative"
                    else plan["alias"].replace("_", " ")
                )
                clips = []
                for i, text in enumerate((first, *PROMPTS[plan["scenario"]])):
                    filename = Path(folder) / f"{i}.wav"
                    pcm = render(text, plan["voice"], 165)
                    with wave.open(str(filename), "wb") as wav:
                        wav.setparams((1, 2, 16000, 0, "NONE", ""))
                        wav.writeframes(pcm)
                    clips.append(filename)
                row.update(trial(cfg, plan, hashes, clips, args, show_log))
        except Stop as e:
            row.update(status="fail", reason=str(e))
        except (Exception, KeyboardInterrupt):
            row.update(status="fail", reason="aborted or lost evidence")
        json.dump(row, f, allow_nan=False)
    return {"room": row}


def valid_measurement(row):
    if row.get("status") != "pass":
        return False
    mode = row["scenario"]
    if mode == "negative":
        return True
    if (
        not row.get("clean_end")
        or row.get("action") != 2
        or not 0 <= row["trigger_to_listening_ms"] < POLICY["trigger_ms"]
        or row["barges"] != int(mode == "barge")
    ):
        return False
    if (
        mode != "wake"
        and not row["trigger_to_listening_ms"] <= row["first_audio_ms"] < POLICY["first_audio_ms"]
    ):
        return False
    if mode == "interrupt" and row.get("same_call_next_turn") is not True:
        return False
    if mode in ("barge", "interrupt"):
        return 0 <= row["measured_drain_ms"] < POLICY["drain_ms"]
    if mode == "endpoint":
        return row["quiet_lower_bound_ms"] > POLICY["quiet_ms"]
    return mode == "wake"


def hardware_gates(cfg, hashes):
    proof = cfg.get("proof")
    if (
        proof is None
        or not proof.is_dir()
        or proof.is_symlink()
        or proof.stat().st_mode & 0o077
        or proof.stat().st_uid != os.getuid()
    ):
        return {"room": blocked("no acoustic receipts")}
    rows = []
    for path in proof.glob("*.json"):
        item = private_json(path)
        if item.get("candidate") == hashes and 0 <= time.time() - item["at"] < 86400:
            if (
                item.get("policy") != POLICY
                or item.get("trial") != path.stem
                or item.get("scenario") not in PROMPTS
                or item.get("alias") not in ALIASES
            ):
                return {"room": blocked("invalid or obsolete receipt")}
            rows.append(item)
    if not rows:
        return {"room": blocked("no current matching receipts")}
    counts = Counter(x["scenario"] for x in rows if valid_measurement(x))
    gates = {
        "room_" + s: gate(
            counts[s] > 0 and all(valid_measurement(x) for x in rows if x["scenario"] == s),
            passed=counts[s],
        )
        for s in PROMPTS
        if s != "wake"
    }
    for alias in ALIASES:
        tries = [x for x in rows if x["alias"] == alias and x["scenario"] == "wake"]
        hits = sum(valid_measurement(x) for x in tries)
        conditions = {}
        for x in tries:
            key = (x["distance_m"], x["measured_dba"], x["ambient_dba"])
            group = conditions.setdefault(
                key,
                {
                    "distance_m": key[0],
                    "measured_dba": key[1],
                    "ambient_dba": key[2],
                    "trials": 0,
                    "hits": 0,
                },
            )
            group["trials"] += 1
            group["hits"] += int(valid_measurement(x))
        gates["room_" + alias] = gate(
            len(tries) >= 20 and hits * 100 >= POLICY["wake_percent"] * len(tries),
            hits=hits,
            trials=len(tries),
            by_condition=list(conditions.values()),
        )
    return gates
