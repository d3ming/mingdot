import json
import os
import signal
import stat
import sys
import time


AUDIO_DIR = "/run/biscuit-audio"
OPEN_FLAGS = os.O_NONBLOCK | os.O_NOFOLLOW


def read_volume():
    with os.fdopen(os.open(AUDIO_DIR + "/volume", os.O_RDONLY | OPEN_FLAGS), "rb") as state:
        info = os.fstat(state.fileno())
        if not stat.S_ISREG(info.st_mode):
            raise ValueError("native volume state is not a regular file")
        percent = int(state.read(8))
        if not 0 <= percent <= 100:
            raise ValueError("native volume state is outside 0–100")
        return percent, (info.st_ino, info.st_ctime_ns)


def set_volume(requested, before=None):
    if not 0 <= requested <= 100:
        raise ValueError("volume must be 0–100 percent")
    # Match biscuit-audio's 30-step scale and published whole percentages.
    expected = round(round(requested * 30 / 100) * 100 / 30)
    current, revision = read_volume() if before is None else before
    if current == expected:
        return current

    fd = os.open(AUDIO_DIR + "/control", os.O_WRONLY | OPEN_FLAGS)
    try:
        if not stat.S_ISFIFO(os.fstat(fd).st_mode):
            raise ValueError("native audio control is not a FIFO")
        os.write(fd, f"volume {requested}\n".encode("ascii"))
    finally:
        os.close(fd)

    deadline = time.monotonic() + 0.75
    while time.monotonic() < deadline:
        actual, new_revision = read_volume()
        if new_revision != revision and actual == expected:
            return actual
        time.sleep(0.01)
    raise TimeoutError("native volume did not confirm the requested step; read before retrying")


def step_volume(delta):
    if delta not in (-1, 1):
        raise ValueError("volume adjustment must be one step")
    before = read_volume()
    step = round(before[0] * 30 / 100)
    next_step = max(0, min(30, step + delta))
    return set_volume(round(next_step * 100 / 30), before)


def stream():
    for line in sys.stdin:
        signal.alarm(2)
        try:
            request = json.loads(line)
            action = request["action"]
            value = request.get("value")
            if action == "read":
                actual = read_volume()[0]
            elif action == "set" and type(value) is int:
                actual = set_volume(value)
            elif action == "step" and type(value) is int:
                actual = step_volume(value)
            else:
                raise ValueError("unsupported volume command")
            print(json.dumps({"percent": actual}), flush=True)
        except (OSError, ValueError, KeyError, TypeError):
            print('{"error":true}', flush=True)
        finally:
            signal.alarm(0)


if len(sys.argv) > 1 and sys.argv[1] == "stream":
    stream()
else:
    signal.alarm(2)
    try:
        if len(sys.argv) > 1 and sys.argv[1] == "step":
            print(step_volume(int(sys.argv[2])))
        else:
            print(set_volume(int(sys.argv[1])) if len(sys.argv) > 1 else read_volume()[0])
    except (OSError, ValueError) as err:
        sys.exit(str(err))
