#!/usr/bin/env python3
"""Read-only health check of the live Mingdot bridge on this Mac. Standard library only.

Usage:
  python3 -I doctor.py [--run DIR] [--expect-commit SHA] [--checkout DIR] [--satellites N]

Checks (each PASS/FAIL/WARN):
  launchd      org.mingdot.bridge is running and has a pid
  port         that pid owns the LISTEN socket on [bridge].port
  build        sha256 of .local/dotdot equals a local build reproduced the way deploys
               make it (copy target/release/dotdot to dotdot.next, strip -x); names the
               checkout, branch and HEAD whose build matches
  satellites   latest Hello per device_id since the bridge started, and whether that
               client is still connected; needs N connected satellites other than
               mingdot-e2e (default 2: the Dot and the Show)
  warm         Muse warm transport ready since start, and no later build failure
  markets      a markets poll line since start (only when [markets].enabled)
  busy         no call is active right now (a live call means do not drive)

Writes doctor.json to --run DIR when given. Exit 0 when nothing FAILs.
Never restarts, signals or writes to the bridge.
"""

import argparse
import hashlib
import importlib.util
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

spec = importlib.util.spec_from_file_location("me", Path(__file__).with_name("mingdot_env.py"))
me = importlib.util.module_from_spec(spec)
spec.loader.exec_module(me)

results = []


def check(name, status, detail):
    results.append({"check": name, "status": status, "detail": detail})


def sha256(path):
    with open(path, "rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def launchd():
    out = subprocess.run(["launchctl", "print", f"gui/{os.getuid()}/{me.LABEL}"],
                         capture_output=True, text=True)
    if out.returncode != 0:
        check("launchd", "FAIL", f"{me.LABEL} not loaded")
        return None
    state = re.search(r"^\tstate = (\S+)", out.stdout, re.M)
    pid = re.search(r"^\tpid = (\d+)", out.stdout, re.M)
    program = re.search(r"^\tprogram = (.+)$", out.stdout, re.M)
    state = state.group(1) if state else "?"
    ok = state == "running" and pid
    check("launchd", "PASS" if ok else "FAIL",
          f"state={state} pid={pid.group(1) if pid else None} program={program.group(1) if program else None}")
    return int(pid.group(1)) if pid else None


def port(pid, cfg):
    want = cfg["bridge"]["port"]
    out = subprocess.run(["lsof", "-nP", "-a", "-p", str(pid), f"-iTCP:{want}", "-sTCP:LISTEN"],
                         capture_output=True, text=True).stdout
    owned = str(pid) in out
    check("port", "PASS" if owned else "FAIL", f"port {want} LISTEN owned by pid {pid}: {owned}")


def deployed_like(binary, work):
    staged = Path(work) / "dotdot.next"  # Same name the deploy used, so the ad-hoc signature id matches.
    shutil.copyfile(binary, staged)
    subprocess.run(["strip", "-x", str(staged)], check=True, capture_output=True)
    return sha256(staged)


def git(checkout, *args):
    return subprocess.run(["git", "-C", str(checkout), *args], capture_output=True, text=True).stdout.strip()


def build(expect_commit, checkout):
    live = me.local() / "dotdot"
    live_sha = sha256(live)
    if checkout:
        candidates = [Path(checkout)]
    else:
        listing = git(me.root(), "worktree", "list", "--porcelain")
        candidates = [Path(l.split(" ", 1)[1]) for l in listing.splitlines() if l.startswith("worktree ")]
    match = None
    with tempfile.TemporaryDirectory() as work:
        for c in candidates:
            b = c / "target/release/dotdot"
            if b.is_file() and deployed_like(b, work) == live_sha:
                match = c
                break
    if not match:
        check("build", "FAIL" if expect_commit else "WARN",
              f"live sha256={live_sha[:16]} matches no target/release/dotdot in {len(candidates)} checkout(s)")
        return {"live_sha256": live_sha, "checkout": None}
    head = git(match, "rev-parse", "HEAD")
    branch = git(match, "branch", "--show-current")
    dirty = bool(git(match, "status", "--porcelain", "--untracked-files=no"))
    built = (match / "target/release/dotdot").stat().st_mtime
    committed = int(git(match, "log", "-1", "--format=%ct") or 0)
    notes = []
    if dirty:
        notes.append("checkout has uncommitted tracked changes")
    if built < committed:
        notes.append("binary is older than HEAD commit")
    status = "PASS"
    if expect_commit and not head.startswith(expect_commit):
        status = "FAIL"
        notes.append(f"expected {expect_commit}")
    elif notes:
        status = "WARN"
    check("build", status, f"live sha256={live_sha[:16]} = build in {match.name} branch={branch} "
          f"HEAD={head[:7]}" + (f" ({'; '.join(notes)})" if notes else ""))
    return {"live_sha256": live_sha, "checkout": str(match), "branch": branch, "head": head, "dirty": dirty}


def satellites(lines, want, cfg):
    start = me.last_start(lines)
    since = lines[start:]
    hello, gone = {}, set()
    for ts, _, _, msg in since:
        f = me.fields(msg)
        if "Satellite Hello received" in msg:
            hello[f.get("device_id")] = (ts, f.get("client_id"))
        elif "Satellite disconnected" in msg or "Active satellite disconnected" in msg:
            gone.add(f.get("client_id"))
        elif "Replaced previous active satellite session" in msg:
            gone.add(f.get("previous_client_id"))
    dot_id = cfg.get("satellite", {}).get("device_id")
    rows, connected = [], 0
    for dev, (ts, cid) in sorted(hello.items(), key=lambda x: x[1][0]):
        live = cid not in gone
        role = "e2e" if dev == me.E2E_DEVICE else ("dot" if dev == dot_id else "other")
        if live and dev != me.E2E_DEVICE:
            connected += 1
        rows.append(f"{role}:{dev} hello={ts:%H:%M:%SZ} client={cid} {'connected' if live else 'gone'}")
    check("satellites", "PASS" if connected >= want else "FAIL",
          f"{connected}/{want} connected since bridge start {since[0][0]:%Y-%m-%dT%H:%M:%SZ}: " + "; ".join(rows))


def warm(lines):
    since = lines[me.last_start(lines):]
    ready = [ts for ts, _, _, m in since if "warm transport ready" in m]
    failed = [ts for ts, _, _, m in since if "warm transport build failed" in m]
    ok = ready and (not failed or ready[-1] > failed[-1])
    detail = f"ready={len(ready)} last={ready[-1]:%H:%M:%SZ}" if ready else "no 'warm transport ready' since start"
    if failed:
        detail += f"; build failures={len(failed)} last={failed[-1]:%H:%M:%SZ}"
    check("warm", "PASS" if ok else "FAIL", detail)


def markets(lines, cfg):
    if not cfg.get("markets", {}).get("enabled"):
        check("markets", "PASS", "markets disabled in config; not expected")
        return
    since = lines[me.last_start(lines):]
    polls = [(ts, me.fields(m).get("phase")) for ts, _, t, m in since if "markets" in t and " poll" in m]
    check("markets", "PASS" if polls else "FAIL",
          f"polls={len(polls)} last={polls[-1][0]:%H:%M:%SZ} phase={polls[-1][1]}" if polls else "no poll since start")


def busy(lines):
    since = lines[me.last_start(lines):]
    started = [ts for ts, _, _, m in since if "Voice call started" in m]
    stopped = [ts for ts, _, _, m in since if "Voice call stopped" in m]
    active = started and (not stopped or started[-1] > stopped[-1])
    check("busy", "WARN" if active else "PASS",
          "a call is active now; wait for 'Voice call stopped' before driving" if active
          else f"idle (calls since start={len(started)})")


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--run")
    ap.add_argument("--expect-commit")
    ap.add_argument("--checkout")
    ap.add_argument("--satellites", type=int, default=2)
    a = ap.parse_args()
    cfg = me.config()
    pid = launchd()
    if pid:
        port(pid, cfg)
    info = build(a.expect_commit, a.checkout)
    lines = me.log_lines()
    satellites(lines, a.satellites, cfg)
    warm(lines)
    markets(lines, cfg)
    busy(lines)
    for r in results:
        print(f"{r['status']:4}  {r['check']:10}  {r['detail']}")
    verdict = "FAIL" if any(r["status"] == "FAIL" for r in results) else "OK"
    print(f"doctor: {verdict}  url={me.bridge_url(lines)}")
    if a.run:
        me.write_json(Path(a.run) / "doctor.json",
                      {"at": me.utcnow(), "pid": pid, "build": info, "checks": results, "verdict": verdict})
    sys.exit(0 if verdict == "OK" else 1)


if __name__ == "__main__":
    main()
