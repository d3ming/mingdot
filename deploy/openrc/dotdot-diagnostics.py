#!/usr/bin/python3
"""Persist numeric hardware and audio diagnostics without retaining speech."""
import argparse
import datetime
import json
import os
from pathlib import Path
import re
import signal
import stat
import subprocess
import time

LIMIT = 2 * 1024 * 1024
TAIL = 16 * 1024
INTERVAL = 15
COUNTERS = ("frames", "input_clips", "ref_clips", "limited", "limiter")
KERNEL_PATTERNS = {
    "power": r"brown.?out|under.?voltage|power.{0,16}(?:fail|fault|loss)",
    "watchdog_reset": r"watchdog.{0,40}(?:reset|bite|lockup)",
    "thermal": r"thermal.{0,40}(?:critical|trip|shutdown|overheat)",
    "storage": r"(?:ext4-fs|mmcblk).{0,40}(?:recover|error|timeout)|I/O error",
    "oom": r"out of memory|oom.kill",
    "panic": r"kernel panic",
}
XRUN = re.compile(r"xrun|underrun|overrun|speaker (?:playback )?write failed", re.I)


def read(path):
    try:
        return Path(path).read_text().strip()
    except OSError:
        return ""


def integer(path):
    try:
        return int(read(path))
    except ValueError:
        return None


def tail(path):
    try:
        with Path(path).open("rb") as src:
            src.seek(max(0, os.fstat(src.fileno()).st_size - TAIL))
            return src.read(TAIL).decode(errors="replace")
    except OSError:
        return ""


def audio_counters():
    call_log = Path("/var/log/biscuit-mic-call.log")
    counters = {}
    for line in reversed(tail(call_log).splitlines()):
        if line.startswith("call-dsp:"):
            for key in COUNTERS:
                match = re.search(rf"\b{key}=([0-9]+)\b", line)
                if match:
                    counters[key] = int(match[1])
            break
    if counters:
        try:
            counters["source_age_s"] = max(0, round(time.time() - call_log.stat().st_mtime))
        except OSError:
            pass
    return {
        "call_dsp": counters,
        "xrun_markers_in_recent_log_tail": {
            "dsp": len(XRUN.findall(tail("/var/log/biscuit-dsp.log"))),
            "pipewire": len(XRUN.findall(tail("/var/log/biscuit-pipewire.log"))),
            "satellite": len(XRUN.findall(tail("/tmp/dotdot-satellite.log"))),
        },
        "volume_pct": integer("/run/biscuit-audio/volume"),
    }


def sample():
    thermal = {}
    for zone in Path("/sys/class/thermal").glob("thermal_zone*"):
        name = read(zone / "type")
        temp = integer(zone / "temp")
        if name and temp is not None:
            thermal[name[:40]] = temp
    power = []
    for supply in Path("/sys/class/power_supply").glob("*"):
        fields = {
            key: integer(supply / key)
            for key in ("online", "voltage_now", "current_now")
        }
        if any(value is not None for value in fields.values()):
            power.append(fields)
    return {"thermal_millic": thermal, "power": power, "audio": audio_counters()}


def kernel_counts():
    try:
        result = subprocess.run(
            ["/bin/dmesg"], capture_output=True, text=True, errors="replace", timeout=2,
        )
    except (OSError, subprocess.TimeoutExpired):
        return None
    if result.returncode:
        return None
    return {key: len(re.findall(pattern, result.stdout, re.I))
            for key, pattern in KERNEL_PATTERNS.items()}


def boot_reason():
    for item in read("/proc/cmdline").split():
        key, separator, reason = item.partition("=")
        if separator and key in ("androidboot.bootreason", "bootreason", "reset_reason"):
            if re.fullmatch(r"[a-zA-Z0-9_.:,/-]{1,48}", reason):
                return reason
    return None


class Journal:
    def __init__(self, directory):
        directory.mkdir(mode=0o700, parents=False, exist_ok=True)
        info = directory.lstat()
        if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.geteuid() or info.st_mode & 0o077:
            raise ValueError("diagnostics directory must be owned and owner-only")
        self.directory = directory
        self.current = directory / "events.jsonl"
        self.previous = directory / "events.previous.jsonl"

    def last(self):
        for path in (self.current, self.previous):
            for line in reversed(tail(path).splitlines()):
                try:
                    row = json.loads(line)
                except ValueError:
                    continue
                if isinstance(row, dict) and isinstance(row.get("boot_id"), str):
                    return row
        return {}

    def write(self, event):
        try:
            full = self.current.stat().st_size >= LIMIT
        except FileNotFoundError:
            full = False
        if full:
            self.current.replace(self.previous)
        data = (json.dumps(event, separators=(",", ":"), allow_nan=False) + "\n").encode()
        fd = os.open(self.current, os.O_CREAT | os.O_APPEND | os.O_RDWR | os.O_NOFOLLOW, 0o600)
        with os.fdopen(fd, "ab") as out:
            os.fchmod(fd, 0o600)
            size = os.fstat(fd).st_size
            if size and os.pread(fd, 1, size - 1) != b"\n":
                # A power loss can tear the last record. Isolate it so the
                # following boot record remains independently readable.
                out.write(b"\n")
            out.write(data)
            out.flush()
            os.fsync(fd)
        if full or event["event"] == "boot":
            fd = os.open(self.directory, os.O_DIRECTORY)
            try:
                os.fsync(fd)
            finally:
                os.close(fd)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--directory", type=Path, default=Path("/var/log/dotdot-diagnostics"))
    args = parser.parse_args()
    journal = Journal(args.directory)
    boot_id = read("/proc/sys/kernel/random/boot_id")
    last = journal.last()
    stopped = False

    def stop(_signal, _frame):
        nonlocal stopped
        stopped = True

    def record(kind, **fields):
        journal.write({
            "event": kind, "utc": datetime.datetime.now(datetime.timezone.utc).isoformat(),
            "boot_id": boot_id, "uptime_s": round(time.clock_gettime(time.CLOCK_BOOTTIME), 1),
            **fields,
        })

    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGINT, stop)
    if last.get("boot_id") != boot_id:
        record("boot", boot_reason=boot_reason(), previous_boot_id=last.get("boot_id"),
               previous_event=last.get("event"), previous_utc=last.get("utc"),
               recovered_crash_records=sum(1 for _ in Path("/sys/fs/pstore").glob("*")),
               kernel=kernel_counts(), **sample())
    else:
        record("logger_start")
    tick = 0
    while not stopped:
        fields = sample()
        if tick % 4 == 0:
            fields["kernel"] = kernel_counts()
        record("sample", **fields)
        tick += 1
        for _ in range(INTERVAL):
            if stopped:
                break
            time.sleep(1)
    record("stop")


if __name__ == "__main__":
    main()
