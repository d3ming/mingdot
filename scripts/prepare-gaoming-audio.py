#!/usr/bin/env python3
"""Render the versioned Gaoming API confirmation cache on a Mac, offline."""
import argparse
import os
from pathlib import Path
import subprocess
import tempfile
import wave

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("runtime_dir", type=Path)
parser.add_argument("--voice", default="Samantha")
parser.add_argument("--test-fixtures", action="store_true")
args = parser.parse_args()
os.umask(0o077)
args.runtime_dir.mkdir(parents=True, exist_ok=True)
dest = args.runtime_dir / "pcm-v2"
if dest.exists():
    parser.error("pcm-v2 already exists; move it aside while the bridge is disabled first")

phrases = {
    "kitchen": "Kitchen light", "island": "Island light", "office": "Office light",
    "daisy": "Daisy light", "baby": "Baby light", "garage": "Garage light",
    "group": "Kitchen lights", "volume": "Volume", "brightness": "brightness",
    "on": "on.", "off": "off.", "mixed": "are in different states.",
    "percent": "percent.", "failure": "I couldn't confirm that.",
    "partial": "I could only confirm part of that.",
    "bedroom_volume": "Bedroom volume",
    "bedroom_playing": "The bedroom speaker is playing.",
    "bedroom_paused": "The bedroom speaker is paused.",
    "bedroom_idle": "The bedroom speaker is idle.",
    "bedroom_off": "The bedroom speaker is off.",
    "bedroom_buffering": "The bedroom speaker is buffering.",
    "bedroom_on": "The bedroom speaker is on.",
    "bedroom_muted": "The bedroom speaker is muted.",
    "bedroom_unmuted": "The bedroom speaker is unmuted.",
    "bedroom_announcement_unavailable": "Bedroom announcements are unavailable.",
}
phrases.update({str(n): str(n) for n in range(101)})
with tempfile.TemporaryDirectory(dir=args.runtime_dir) as work:
    work = Path(work)
    cache = work / "pcm-v2"
    cache.mkdir()
    source, converted = work / "speech.aiff", work / "speech.wav"
    def render(text, rate=None):
        say = ["/usr/bin/say", "-v", args.voice]
        if rate is not None:
            say += ["-r", str(rate)]
        subprocess.run([*say, "-o", source, text], check=True, timeout=12)
        subprocess.run(["/usr/bin/afconvert", "-f", "WAVE", "-d", "LEI16@16000",
                        "-c", "1", source, converted], check=True, timeout=6)
        with wave.open(str(converted), "rb") as wav:
            assert (wav.getnchannels(), wav.getsampwidth(), wav.getframerate()) == (1, 2, 16000)
            pcm = wav.readframes(wav.getnframes())
        source.unlink()
        converted.unlink()
        return pcm

    for name, text in phrases.items():
        pcm = render(text)
        # Tighten fragment boundaries without removing voiced samples.
        samples = memoryview(pcm).cast("h")
        voiced = [i for i, sample in enumerate(samples) if abs(sample) > 60]
        if not voiced:
            raise RuntimeError(f"empty speech clip: {name}")
        start = max(0, voiced[0] - 320)
        end = min(len(samples), voiced[-1] + 480)
        (cache / f"{name}.pcm").write_bytes(pcm[2 * start:2 * end])
    if args.test_fixtures:
        fixtures = (
            ("Turn off the office light", 210), ("What is the volume", 210),
            ("Tell me about mountains", 210), ("Is the office light on", 210),
            ("Set volume to twenty-one percent.", 190),
            ("What is the bedroom speaker volume", 190),
            ("Pause the bedroom speaker", 190),
        )
        for i, (text, rate) in enumerate(fixtures):
            pcm = render(text, rate)
            samples = memoryview(pcm).cast("h")
            end = max(i for i, value in enumerate(samples) if abs(value) > 350) + 80
            with (args.runtime_dir / f"sample-{i}.pcm").open("xb") as file:
                file.write(pcm[:2 * end])
    cache.rename(dest)
print(f"Prepared {len(phrases)} Gaoming API confirmation fragments.")
