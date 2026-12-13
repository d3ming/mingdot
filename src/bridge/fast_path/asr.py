"""Local Whisper child. Protocol stdout only. PCM and text stay in memory."""
import base64
import contextlib
import json
import os
from pathlib import Path
import sys

import mlx_whisper
import numpy as np

model = Path(sys.argv[1])
if not (model / "weights.safetensors").is_file():
    raise SystemExit("local model required")
# A dedicated copy of real stdout keeps dependency chatter out of framing.
protocol = os.fdopen(os.dup(sys.stdout.fileno()), "w", buffering=1)
os.dup2(sys.stderr.fileno(), sys.stdout.fileno())


def decode(samples):
    with contextlib.redirect_stdout(sys.stderr):
        return mlx_whisper.transcribe(
            samples, path_or_hf_repo=str(model), language="en", temperature=0,
            condition_on_previous_text=False, verbose=None,
        )


decode(np.zeros(16000, dtype=np.float32))
print(json.dumps({"ready": True}), file=protocol)
for line in sys.stdin:
    request = json.loads(line)
    pcm = base64.b64decode(request["pcm"], validate=True)
    if not 0 < len(pcm) <= 128000 or len(pcm) % 2:
        raise ValueError("invalid PCM size")
    result = decode(np.frombuffer(pcm, dtype="<i2").astype(np.float32) / 32768)
    segments = result["segments"]
    print(json.dumps(
        {"text": result["text"],
         "logprob": min((s["avg_logprob"] for s in segments), default=None),
         "no_speech": max((s["no_speech_prob"] for s in segments), default=None)},
        allow_nan=False,
    ), file=protocol)
