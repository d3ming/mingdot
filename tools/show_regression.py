"""One verifier entry point for candidate replay, the native VM and the room rig."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import time

from show_wake import percentile, replay, speech_replay

REPO = Path(__file__).resolve().parents[1]
# Engineering thresholds. Changing one invalidates previous hardware receipts.
POLICY = {
    "wake_percent": 95,
    "trigger_ms": 1000,
    "first_audio_ms": 10000,
    "quiet_ms": 2000,
    "drain_ms": 150,
    "negative_minutes": 60,
    "interrupt_same_call": True,
}
FILES = ("bridge_binary", "show_binary", "keywords")


def gate(ok, **values):
    return {"status": "pass" if ok else "fail", **values}


def blocked(reason):
    return {"status": "blocked", "reason": reason}


def private_json(path):
    if (
        path.is_symlink()
        or not path.is_file()
        or path.stat().st_uid != os.getuid()
        or path.stat().st_mode & 0o077
        or path.stat().st_size > 65536
    ):
        raise PermissionError("operator file must be private")
    return json.loads(path.read_text())


def paths(path):
    cfg = {k: Path(v).expanduser() for k, v in private_json(path).items()}
    for item in [path, *cfg.values()]:
        resolved = item.resolve()
        if not item.is_absolute() or resolved.is_relative_to(REPO):
            raise ValueError("use absolute private paths outside the checkout")
    return cfg


def digest(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def fingerprints(cfg):
    hashes = {f: digest(cfg[f]) for f in FILES}
    for name in ("kws", "encoder.onnx", "decoder.onnx", "joiner.onnx", "tokens.txt"):
        hashes[name] = digest(cfg["bundle"] / name)
    return hashes


def native_metrics(output):
    passed = set(re.findall(r"^--- PASS: (Test\w+) ", output, re.M))
    drain = re.findall(r"SHOW_DRAIN_US=(\d+)", output)
    us = int(drain[0]) if len(drain) == 1 else None
    ok = "SHOW MOCK PASS" in output and "--- FAIL:" not in output and "FAILED " not in output
    return {
        "native_vm": gate(
            ok and "TestBridgeV1OptsInAndKeepsContextBeforePCM" in passed, tests=len(passed)
        ),
        "barge_in": gate(
            ok
            and {
                "TestNearVoiceDrainsJustTheReplyAndKeepsTheMic",
                "TestVoicedOnsetSurvivesBargeAndClearsAfterUse",
                "TestSpeechWindowRejectsNoiseAndStaleVotes",
                "TestOnsetBoundedAndPrivacyWins",
                "TestInterruptClearsUnconfirmedSpeech",
                "TestWeakHighHarmonicDoesNotHideSpeechFundamental",
                "TestPostAECSilenceEchoAndDoubleTalkRemainEvidenceOnly",
                "TestCancellerNearOverEchoStreakAndHold",
            }.issubset(passed)
            and us is not None
            and us < POLICY["drain_ms"] * 1000,
            confirmed_to_queue_empty_us=us,
        ),
        "interrupt_end": gate(
            ok
            and {
                "TestLocalInterruptFencesAudioBeforeResult",
                "TestInterruptKeepsCallAndAcceptsNextUtterance",
            }.issubset(passed)
        ),
        "native_volume_readback": gate(
            ok and "TestNativeVolumeRejectsStaleAndVerifiesMutePreservingReadback" in passed
        ),
    }


def native(cfg, tmp):
    if "vm_runner" in cfg:
        log = tmp / "vm.log"
        subprocess.run(
            ["sh", cfg["vm_runner"], cfg["show"], log],
            check=True,
            timeout=240,
            capture_output=True,
            env=dict(os.environ, GOPROXY="off"),
        )
        return native_metrics(log.read_text(errors="replace"))
    # A native Linux bench can run the same test binaries directly.
    cmd = [
        "go",
        "test",
        "-count=1",
        "-v",
        "./internal/feature/mingdot",
        "./internal/hardware/mic",
        "./internal/hardware/speaker",
    ]
    result = subprocess.run(
        cmd,
        cwd=cfg["show"] / "echod",
        timeout=240,
        capture_output=True,
        env=dict(os.environ, GOPROXY="off"),
        check=True,
    )
    return native_metrics(result.stdout.decode(errors="replace") + "\nSHOW MOCK PASS")


def bridge_metrics(output, batch_count):
    passed = set(re.findall(r"^test [^ ]+::(\w+) \.\.\. ok$", output, re.M))
    data = re.findall(r"SHOW_LOOP=(\[.*\])", output)
    timings = json.loads(data[0]) if len(data) == 1 else []
    listen = [row[0] / 1000 for row in timings]
    audio = [row[1] / 1000 for row in timings]
    delays = re.findall(r"fixture resumed_to_speaking_ms=(\d+)", output)
    quiet = int(delays[0]) if len(delays) == 1 else None
    complete = (
        batch_count > 0
        and len(timings) == batch_count
        and "show_pcm_regression" in passed
        and all(0 <= start <= audio_at for start, audio_at in timings)
    )
    return {
        "admission_teardown": gate(complete, calls=len(timings), hits=batch_count),
        "trigger_to_listening": gate(
            complete and max(listen) < POLICY["trigger_ms"],
            p95_ms=percentile(listen),
            max_ms=max(listen, default=None),
        ),
        "first_audio": gate(
            complete and max(audio) < POLICY["first_audio_ms"],
            p95_ms=percentile(audio),
            max_ms=max(audio, default=None),
        ),
        "reply_delay": gate(
            quiet is not None
            and quiet > POLICY["quiet_ms"]
            and "show_pause_holds_speaking_and_pcm_discards_old_answer_and_keeps_uplink" in passed,
            simulated_resumption_to_speaking_ms=quiet,
        ),
        "identity_correlation": gate(
            "this_device_volume_uses_the_enrolled_show_and_correlates_native_reply" in passed
        ),
        "ha_read_dry_write": gate("show_ha_read_and_dry_run_write" in passed, physical_writes=0),
        "bridge_interrupt": gate(
            "show_interrupt_mid_reply_accepts_next_turn_on_same_call" in passed
        ),
        "dot_compatibility": gate(
            {
                "absent_and_disabled_gaoming_match_legacy_wire_bytes_without_asr",
                "two_satellites_share_muse_without_sharing_audio_or_controls",
            }.issubset(passed)
        ),
    }


def bridge(tmp, batch):
    env = dict(os.environ)
    env.pop("DOTDOT_TEST_SHOW_PCM", None)
    if batch:
        path = tmp / "turns.pcm"
        path.write_bytes(batch)
        env["DOTDOT_TEST_SHOW_PCM"] = str(path)
    # Use a single test thread so one count/latency line belongs to one test.
    result = subprocess.run(
        [
            "cargo",
            "test",
            "--locked",
            "--offline",
            "--lib",
            "--",
            "--nocapture",
            "--test-threads=1",
        ],
        cwd=REPO,
        env=env,
        check=True,
        timeout=360,
        capture_output=True,
    )
    # Test runner places an inline print immediately before its trailing 'ok'.
    text = result.stdout.decode(errors="replace")
    text = re.sub(
        r"^(test [^ ]+ \.\.\. )((?:SHOW_LOOP|fixture resumed)[^\n]*)\nok$",
        r"\2\n\1ok",
        text,
        flags=re.M,
    )
    return bridge_metrics(text, len(batch) // 12801)


def silent(cfg, render, long_run):
    gates = {}
    batch = None
    with tempfile.TemporaryDirectory() as folder:
        tmp = Path(folder)
        try:
            measured, batch = replay(cfg, render, tmp, long_run)
            for name, row in measured.items():
                gates[name] = gate(row.pop("pass"), **row)
        except Exception as exc:
            gates["wake"] = blocked("PCM/model/encoder unavailable (" + type(exc).__name__ + ")")
            gates["false_wake"] = blocked("no replay")
        try:
            result = speech_replay(cfg, render, tmp)
            gates["speech_noise"] = gate(result.pop("pass"), **result)
        except Exception as exc:
            gates["speech_noise"] = blocked("overlap fixtures unavailable (" + type(exc).__name__ + ")")
        for name, fn in (
            ("bridge", lambda: bridge(tmp, batch or b"")),
            ("native", lambda: native(cfg, tmp)),
        ):
            try:
                gates.update(fn())
            except Exception as exc:
                gates[name] = blocked(
                    name + " suite unavailable or failed (" + type(exc).__name__ + ")"
                )
    return gates


def run(render, ssh_args, log_path):
    parser = argparse.ArgumentParser(description=__doc__)
    choice = parser.add_mutually_exclusive_group(required=True)
    for mode in ("regression", "promotion", "acoustic"):
        choice.add_argument("--" + mode, action="store_true")
    parser.add_argument("--config", required=True, type=Path)
    parser.allow_abbrev = False
    parser.add_argument(
        "--nightly", action="store_true", help="at least one hour of negative audio"
    )
    args = parser.parse_args()
    if args.nightly and args.acoustic:
        parser.error("nightly checks are always silent")
    os.umask(0o077)
    mode = "acoustic" if args.acoustic else "promotion" if args.promotion else "regression"
    result = {
        "schema_version": 3,
        "mode": mode,
        "limits": POLICY,
        "time": int(time.time()),
        "live_controls": "held",
        "live_identity_volume": "blocked_pending_enrollment_and_authenticated_tool",
        "live_ha": "not_exercised",
        "promotion_authorized": False,
    }
    try:
        cfg = paths(args.config)
        hashes = fingerprints(cfg)
        result["candidate"] = hashes
        if args.acoustic:
            from show_room import acoustic

            gates = acoustic(cfg, hashes, render, ssh_args, log_path)
        else:
            result["scope"] = (
                "host_detector_actual_go_encoder_loopback_bridge_mock_backend_linux_native_tests"
            )
            gates = silent(cfg, render, args.nightly or args.promotion)
            if args.promotion:
                from show_room import hardware_gates

                gates.update(hardware_gates(cfg, hashes))
        if fingerprints(cfg) != hashes:
            gates["artifacts"] = blocked("candidate changed during test")
    except (Exception, KeyboardInterrupt) as exc:
        gates = {"setup": blocked("verification stopped (" + type(exc).__name__ + ")")}
    result["gates"] = gates
    ok = bool(gates) and all(g["status"] == "pass" for g in gates.values())
    result["pass"] = ok
    print(json.dumps(result, sort_keys=True, allow_nan=False))
    return 0 if ok else 1
