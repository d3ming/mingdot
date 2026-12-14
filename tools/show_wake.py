"""Silent PCM replay for verify-show. Audio stays in memory or a private cache."""

from collections import Counter
import hashlib
import math
import os
from pathlib import Path
import random
import subprocess
import tempfile
import wave

ALIASES = {"hey_meta": 3, "hello_meta": 2}
VOICES = ("Samantha", "Daniel", "Karen", "Fred")
NEGATIVES = {
    "television": (
        "Coming up after the break, your local forecast.",
        "Tonight the home team faces the league leaders.",
    ),
    "conversation": ("Is dinner ready yet?", "Can you put that over there?"),
    "household": (
        "Can you read me another story?",
        "Time to brush your teeth.",
        "Where is my little red sweater?",
        "I'll get the dishes.",
    ),
    "similar": (
        "Hey matter",
        "Hello, better",
        "Hey metal",
        "Hey Stella",
        "Hey Matt",
        "I met a friend today",
        "Hello Megan",
        "Hey Siri",
    ),
}
PROFILES = ("conversation", "quiet", "room", "noise")


def corpus(render, cache):
    """The cache contains only generated fixtures. User samples have a separate path."""
    cache.mkdir(mode=0o700, parents=True, exist_ok=True)
    if cache.is_symlink() or cache.stat().st_mode & 0o077 or cache.stat().st_uid != os.getuid():
        raise ValueError("private synthetic cache required")

    def audio(voice, rate, text):
        key = hashlib.sha256(f"v1/{voice}/{rate}/{text}".encode()).hexdigest()
        path = cache / (key + ".pcm")
        if not path.exists():
            data = render(text, voice, rate)
            with tempfile.NamedTemporaryFile(dir=cache, delete=False) as f:
                f.write(data)
            os.replace(f.name, path)
        if path.is_symlink() or not 640 <= path.stat().st_size <= 640000:
            raise ValueError("invalid fixture")
        return path.read_bytes()

    yield "question", "Samantha", audio("Samantha", 160, "What is seven plus five?")
    for voice in VOICES:
        for alias in ALIASES:
            prefix = alias.replace("_", " ")
            for rate, suffix in (
                (150, ""),
                (184, ""),
                (166, ", what time is it?"),
                (193, ", tell me about the moon."),
                (177, ", are you there?"),
            ):
                yield alias, voice, audio(voice, rate, prefix + suffix)
        for category, phrases in NEGATIVES.items():
            for i, text in enumerate(phrases):
                yield category, voice, audio(voice, 145 + 17 * (i % 4), text)


def consented_samples(directory, now):
    """Accept only explicitly authorized, local 16 kHz mono WAVs. Never echo paths."""
    import json

    if directory is None:
        return

    def private(p):
        if p.is_symlink() or p.stat().st_uid != os.getuid() or p.stat().st_mode & 0o077:
            raise ValueError("private recording required")

    private(directory)
    permit = directory / "consent.json"
    private(permit)
    consent = json.loads(permit.read_text())
    if (
        consent.get("explicit_owner_consent") is not True
        or consent.get("purpose") != "local_wake_replay"
        or not now < consent["expires"] <= now + 7 * 86400
    ):
        raise PermissionError("no current sample consent")
    for alias in ALIASES:
        for p in sorted(directory.glob(alias + "-*.wav")):
            private(p)
            if p.name not in consent["files"] or not p.is_file():
                continue
            with wave.open(str(p), "rb") as f:
                if (f.getnchannels(), f.getframerate(), f.getsampwidth()) != (
                    1,
                    16000,
                    2,
                ) or not 320 <= f.getnframes() <= 80000:
                    raise ValueError("bad WAV format")
                yield alias, "private", f.readframes(f.getnframes())


def transform(raw, profile, rng):
    import numpy as np

    x = np.frombuffer(raw, dtype="<i2").astype(np.float64)
    if profile == "quiet":
        x *= 0.04
    elif profile == "room":
        # Fixed direct path and three early reflections, a stress case only.
        x *= 0.18
        dry = x.copy()
        for delay, gain in ((272, 0.45), (688, -0.28), (1280, 0.16)):
            x[delay:] += gain * dry[:-delay]
    elif profile == "noise":
        x *= 0.125
    elif profile != "conversation":
        raise ValueError("unknown profile")
    x = np.pad(x, (320 * 30, 320 * 60 + (-len(x)) % 320))
    if profile == "noise":
        x += rng.normal(0, 90, len(x))
    return np.clip(x, -32768, 32767).astype("<i2").reshape(-1, 320)


def encoder_source(folder):
    """Select the actual idle microphone path, including the unmodified baseline."""
    client = (folder / "mingdot.go").read_text()
    wake = folder / "wake.go"
    if wake.is_file() and client.count("wake.encode(frame[1:], f.Samples, f.At)") == 1:
        code = wake.read_text()
        if code.count("package mingdot") == 1:
            return code.replace("package mingdot", "package main", 1)
    if not wake.exists() and client.count("encodePCM(frame[1:], f.Samples)") == 1:
        start = client.index("func encodePCM(dst []byte, samples []int16) {")
        end = client.index("\n}", start) + 2
        return """package main
import ("encoding/binary"; "time")
type wakeInput struct{}
func (*wakeInput) encode(dst []byte, samples []int16, _ time.Time) bool {
    encodePCM(dst, samples)
    return false
}
""" + client[start:end]
    raise ValueError("unsupported wake encoder")


def build_encoder(show, tmp):
    # Compile the candidate's actual portable input path. No daemon, mic
    # device, installed worker or network connection is used for replay.
    code = encoder_source(show / "echod/internal/feature/mingdot")
    (tmp / "wake.go").write_text(code)
    driver = Path(__file__).parent / "showtest" / "feed.go"
    (tmp / "feed.go").write_bytes(driver.read_bytes())
    subprocess.run(
        ["go", "build", "-o", "feed", "wake.go", "feed.go"],
        cwd=tmp,
        env=dict(os.environ, GOPROXY="off", GOTOOLCHAIN="local"),
        check=True,
        capture_output=True,
        timeout=90,
    )
    return tmp / "feed"


def score(counts):
    hits, total = counts
    return {"hits": hits, "trials": total, "pass": total >= 20 and hits * 100 >= 95 * total}


def percentile(values, fraction=0.95):
    return sorted(values)[math.ceil(len(values) * fraction) - 1] if values else None


def classify(detector, encoder, rows, mode, rng):
    """Retain detector state between clips, including the intervening quiet."""
    import numpy as np

    stream = detector.create_stream()
    # Keep a single Go process per batch, so the real floor, gain and reset
    # transitions cross utterance boundaries. Bound each batch on long runs.
    for at in range(0, len(rows), 96):
        clips = [
            (label, voice, transform(raw, mode, rng)) for label, voice, raw in rows[at : at + 96]
        ]
        raw = np.vstack([frames for _, _, frames in clips])
        out = subprocess.run(
            [encoder], input=raw.tobytes(), capture_output=True, timeout=30, check=True
        ).stdout
        if len(out) != 641 * len(raw):
            raise ValueError("missing microphone frames")
        frames = np.frombuffer(out, dtype=np.uint8).reshape(-1, 641)
        samples = frames[:, 1:].copy().view("<i2").astype(np.float32) / 32768.0
        index = 0
        for label, voice, clip in clips:
            hits = []
            for i in range(len(clip)):
                if frames[index, 0]:
                    detector.reset_stream(stream)
                stream.accept_waveform(16000, samples[index])
                index += 1
                while detector.is_ready(stream):
                    detector.decode_stream(stream)
                    word = detector.get_result(stream)
                    if word:
                        hits.append((word, i))
                        detector.reset_stream(stream)
                        break
            yield label, voice, clip, hits


def replay(cfg, render, tmp, long_run):
    import numpy as np
    import sherpa_onnx as sh
    import time

    model = cfg["bundle"]
    detector = sh.KeywordSpotter(
        tokens=str(model / "tokens.txt"),
        keywords_file=str(cfg["keywords"]),
        **{k: str(model / (k + ".onnx")) for k in ("encoder", "decoder", "joiner")},
        num_threads=1,
        max_active_paths=4,
        keywords_score=2.5,
        keywords_threshold=0.18,
        num_trailing_blanks=1,
    )
    encoder = build_encoder(cfg["show"], tmp)
    data = list(corpus(render, cfg["cache"]))
    _, _, question_bytes = data.pop(0)
    recordings = list(consented_samples(cfg.get("recordings"), time.time()))
    positives = [item for item in data if item[0] in ALIASES]
    negatives = [item for item in data if item[0] not in ALIASES]
    # Never pass recordings to a backend. Bridge input is a generated
    # post-wake question, even when the wake clip ends at the keyword.
    question = transform(question_bytes, "conversation", None).astype(np.int32)
    payload = np.clip(question * 8, -32768, 32767).astype("<i2")
    peak = int(np.argmax(np.mean(payload.astype(float) ** 2, axis=1)))
    mic = payload[peak : peak + 20].tobytes()
    assert len(mic) == 20 * 640
    batch = bytearray()
    metrics = {}
    rng = np.random.default_rng(814)
    shuffle = random.Random(814)
    for mode in PROFILES:
        shuffle.shuffle(positives)
        counts = {label: [0, 0] for label in ALIASES}
        by_voice = {v: [0, 0] for v in VOICES}
        for label, voice, clip, hits in classify(detector, encoder, positives, mode, rng):
            correct = len(hits) == 1 and hits[0][0] == label
            for pair in (counts[label], by_voice[voice]):
                pair[0] += int(correct)
                pair[1] += 1
            if correct:
                batch.append(ALIASES[label])
                batch.extend(mic)
        metrics[mode] = {k: score(v) for k, v in counts.items()}
        metrics[mode]["voice_counts"] = by_voice
    if recordings:
        metrics["consented_local"] = {k: [0, 0] for k in ALIASES}
        for label, _, _, hits in classify(detector, encoder, recordings, "conversation", rng):
            metrics["consented_local"][label][0] += int([h[0] for h in hits] == [label])
            metrics["consented_local"][label][1] += 1
    errors = Counter()
    false_aliases = Counter()
    samples = Counter()
    seconds = 0.0
    cycles = 0
    while cycles < len(PROFILES) or (long_run and seconds < 3600):
        shuffle.shuffle(negatives)
        for label, _, clip, hits in classify(
            detector, encoder, negatives, PROFILES[cycles % 4], rng
        ):
            samples[label] += 1
            errors[label] += len(hits)
            false_aliases.update(h if h in ALIASES else "other" for h, _ in hits)
            seconds += len(clip) * 0.02
        cycles += 1
    false = sum(errors.values())
    gates = {
        "wake": {
            "pass": all(metrics["conversation"][a]["pass"] for a in ALIASES),
            "profiles": metrics,
        },
        "false_wake": {
            "pass": false == 0 and (not long_run or seconds >= 3600),
            "events": false,
            "false_alias_counts": dict(false_aliases),
            "audio_seconds": round(seconds, 2),
            "events_per_hour": round(false * 3600 / seconds, 3),
            "trials": dict(samples),
            "by_category": dict(errors),
            "one_hour": seconds >= 3600,
        },
    }
    return gates, batch


def speech_replay(cfg, render, tmp):
    """Stress the post-AEC gate even when a disturbance has won the near-end check."""
    import numpy as np

    source = cfg["show"] / "echod/internal/feature/mingdot/speech.go"
    code = source.read_text().replace("package mingdot", "package main", 1)
    (tmp / "window.go").write_text(code)
    (tmp / "driver.go").write_bytes((Path(__file__).parent / "showtest/speech.go").read_bytes())
    subprocess.run(
        ["go", "build", "-o", "speech", "window.go", "driver.go"],
        cwd=tmp, check=True, capture_output=True, timeout=90,
        env=dict(os.environ, GOPROXY="off", GOTOOLCHAIN="local"),
    )
    rng = np.random.default_rng(1249)
    batch = bytearray()
    cases = []

    def append(label, samples, near=True):
        samples = np.clip(samples, -32768, 32767).astype("<i2")
        frames = samples[: len(samples) // 320 * 320].reshape(-1, 320)
        powers = np.mean(frames.astype(float) ** 2, axis=1)
        first = int(np.argmax(powers >= 100**2))
        for i, frame in enumerate(frames):
            batch.append(int(near) + 2 * int(i == 0))
            batch.extend(frame.tobytes())
        cases.append((label, len(frames), first))

    for voice in VOICES:
        for rate, text in ((150, "stop"), (185, "hold on a second"), (163, "instead name five colors"),
                           (172, "pause, just say blue"), (196, "wait"), (154, "please stop counting")):
            x = np.frombuffer(render(text, voice, rate), dtype="<i2").astype(float)
            x *= 5000 / max(1, np.max(np.abs(x)))
            append("speech", x)
            append("noisy_speech", x * 0.5 + rng.normal(0, 80, len(x)))
            append("echo", x, near=False)
            append("transient", x[np.argmax(np.abs(x)) :][:640])
    t = np.arange(16000) / 16000
    for index in range(24):
        x = rng.normal(0, 250 + 100 * index, len(t))
        append("rustle", x)
        append("impact", x * np.exp(-t * 40))
        append("tone", 3300 * np.sin(2 * math.pi * (60 + index * 41) * t))
        append("high_pitch", 2600 * np.sin(2 * math.pi * (430 + index * 8) * t)
               + 750 * np.sin(4 * math.pi * (430 + index * 8) * t))
    result = subprocess.run([tmp / "speech"], input=batch, capture_output=True,
                            check=True, timeout=30).stdout
    assert len(result) * 641 == len(batch)
    hits, totals = Counter(), Counter()
    delays = []
    for label, size, first in cases:
        clip, result = result[:size], result[size:]
        totals[label] += 1
        hit = clip.find(b"\x01")
        hits[label] += int(hit >= 0)
        if hit >= 0 and label in ("speech", "noisy_speech"):
            delays.append((hit - first + 1) * 20)
    ok = all(n * 100 >= 95 * totals[k] if k in ("speech", "noisy_speech") else n == 0
             for k, n in hits.items())
    # The active Show's 16-frame onset ring can preserve at most 320 ms.
    # A late hit on a second word can otherwise pass despite losing the first.
    return {
        "pass": ok and bool(delays) and max(delays) <= 320,
        "hits": dict(hits),
        "trials": dict(totals),
        "decision_max_ms": max(delays, default=None),
        "decision_p95_ms": percentile(delays) if delays else None,
    }
