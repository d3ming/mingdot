#!/usr/bin/env python3
"""Clean up after a verify-mingdot run without touching the live bridge or the evidence.

Usage:
  python3 -I cleanup.py --run DIR

1. Stops only drivers this run started: each DIR/drive-*.pid whose process is still alive and
   whose command line contains drive.py gets SIGTERM, then SIGKILL after 3 s. Never kills by name.
2. Confirms every mingdot-e2e client in the bridge log since the run began has disconnected and
   no call is still active, so the bridge is free for the Dot and the Show.
3. Removes scratch only (stale pid files). The run's JSON and log files stay; it lists them.

Exit 0 when the bridge is free and the evidence directory is intact.
"""

import argparse
import datetime as dt
import importlib.util
import os
import signal
import subprocess
import sys
import time
from pathlib import Path

spec = importlib.util.spec_from_file_location("me", Path(__file__).with_name("mingdot_env.py"))
me = importlib.util.module_from_spec(spec)
spec.loader.exec_module(me)


def alive(pid):
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--run", required=True)
    run = Path(ap.parse_args().run)
    ok = True
    for pidfile in sorted(run.glob("drive-*.pid")):
        pid = int(pidfile.read_text().strip() or 0)
        cmd = subprocess.run(["ps", "-o", "command=", "-p", str(pid)], capture_output=True, text=True).stdout
        if pid and alive(pid) and "drive.py" in cmd:
            os.kill(pid, signal.SIGTERM)
            time.sleep(3)
            if alive(pid):
                os.kill(pid, signal.SIGKILL)
            print(f"stopped driver pid {pid}")
        pidfile.unlink()

    stamp = run.name.split("-")[0]
    since = dt.datetime.strptime(stamp, "%Y%m%dT%H%M%SZ").replace(tzinfo=dt.timezone.utc)
    time.sleep(1)
    lines = me.log_lines(since=since)
    ours, gone, started, stopped = set(), set(), 0, 0
    for _, _, _, msg in lines:
        f = me.fields(msg)
        if "Satellite Hello received" in msg and f.get("device_id") == me.E2E_DEVICE:
            ours.add(f.get("client_id"))
        elif "Satellite disconnected" in msg or "Active satellite disconnected" in msg:
            gone.add(f.get("client_id"))
        elif "Voice call started" in msg:
            started += 1
        elif "Voice call stopped" in msg:
            stopped += 1
    lingering = ours - gone
    if lingering:
        ok = False
        print(f"FAIL  mingdot-e2e clients still connected: {sorted(lingering)}")
    else:
        print(f"PASS  mingdot-e2e clients this run: {len(ours)}, all disconnected")
    if started > stopped:
        ok = False
        print(f"FAIL  calls started={started} stopped={stopped}: a call is still active (ours, or the Dot's or Show's; recheck with doctor.py)")
    else:
        print(f"PASS  calls started={started} stopped={stopped}")
    evidence = sorted(p.name for p in run.iterdir())
    if not evidence:
        ok = False
    print(f"{'PASS' if evidence else 'FAIL'}  evidence kept in {run}: {', '.join(evidence) or 'EMPTY'}")
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
