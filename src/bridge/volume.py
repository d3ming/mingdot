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


def set_volume(requested):
    if not 0 <= requested <= 100:
        raise ValueError("volume must be 0–100 percent")
    # Match biscuit-audio's 30-step scale and published whole percentages.
    expected = round(round(requested * 30 / 100) * 100 / 30)
    before, revision = read_volume()
    if before == expected:
        return before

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


signal.alarm(2)
try:
    print(set_volume(int(sys.argv[1])) if len(sys.argv) > 1 else read_volume()[0])
except (OSError, ValueError) as err:
    sys.exit(str(err))
