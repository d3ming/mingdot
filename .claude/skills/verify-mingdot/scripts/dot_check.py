#!/usr/bin/env python3
"""Read-only check of the Echo Dot satellite over SSH. Standard library only.

Usage:
  python3 -I dot_check.py [--run DIR]

SSH host comes from [deploy].ssh_host in .local/config.local.toml. Runs only `ps` and
`sudo -n grep` on /tmp/dotdot-satellite.log. Never restarts the satellite or writes on the Dot.
Never point this at the Echo Show: the Show belongs to another operator.

PASS needs: a `dotdot satellite run` process; its latest "Connected to bridge" newer than its
latest "Bridge connection lost"; and its latest "wake-word detector ready" newer than its latest
"Wake-word engine unavailable". Writes dot.json (with host/IP fields redacted) to --run DIR.
"""

import argparse
import importlib.util
import json
import re
import subprocess
import sys
from pathlib import Path

spec = importlib.util.spec_from_file_location("me", Path(__file__).with_name("mingdot_env.py"))
me = importlib.util.module_from_spec(spec)
spec.loader.exec_module(me)

PATTERNS = {
    "connected": "Connected to bridge",
    "lost": "Bridge connection lost",
    "kws_ready": "wake-word detector ready",
    "kws_unavailable": "Wake-word engine unavailable",
    "wake": "Wake word triggered",
}
REMOTE = (
    "ps -o pid,etime,args | grep '[d]otdot satellite run'; echo ---; "
    "sudo -n grep -E '" + "|".join(PATTERNS.values()) + "' /tmp/dotdot-satellite.log | tail -n 200; "
    "echo ---; date -u +%Y-%m-%dT%H:%M:%SZ"
)
REDACT = re.compile(r"(url|peer_addr|addr)=\S+|\b\d{1,3}(\.\d{1,3}){3}\b")


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--run")
    a = ap.parse_args()
    host = me.config()["deploy"]["ssh_host"]
    out = subprocess.run(["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=6", host, REMOTE],
                         capture_output=True, text=True, timeout=30)
    if out.returncode != 0 and "---" not in out.stdout:
        print(f"FAIL  ssh to [deploy].ssh_host failed: exit {out.returncode}")
        sys.exit(1)
    proc, logs, now = (out.stdout.split("---\n") + ["", "", ""])[:3]
    latest = {}
    for line in logs.splitlines():
        p = me.parse(line)
        if not p:
            continue
        for key, pat in PATTERNS.items():
            if pat in p[3]:
                latest[key] = (p[0], REDACT.sub(lambda m: (m.group(1) or "ip") + "=<redacted>", p[3])[:160])

    def newer(a_key, b_key):
        return a_key in latest and (b_key not in latest or latest[a_key][0] > latest[b_key][0])

    checks = {
        "process": bool(proc.strip()),
        "connected": newer("connected", "lost"),
        "kws_ready": newer("kws_ready", "kws_unavailable"),
    }
    etime = proc.split()[1] if proc.strip() else None
    for k, ok in checks.items():
        when = latest.get({"process": "", "connected": "connected", "kws_ready": "kws_ready"}[k])
        print(f"{'PASS' if ok else 'FAIL':4}  {k:10}  " +
              (f"etime={etime}" if k == "process" else (f"{when[0]:%Y-%m-%dT%H:%M:%SZ}" if when else "never")))
    if "wake" in latest:
        print(f"info  last wake  {latest['wake'][0]:%Y-%m-%dT%H:%M:%SZ}")
    verdict = "OK" if all(checks.values()) else "FAIL"
    print(f"dot: {verdict}  (dot clock {now.strip()})")
    if a.run:
        me.write_json(Path(a.run) / "dot.json", {
            "at": me.utcnow(), "dot_clock": now.strip(), "process_etime": etime, "checks": checks,
            "latest": {k: {"ts": v[0], "line": v[1]} for k, v in latest.items()}, "verdict": verdict})
    sys.exit(0 if verdict == "OK" else 1)


if __name__ == "__main__":
    main()
