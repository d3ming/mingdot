#!/usr/bin/env python3
"""Shared helpers for the verify-mingdot skill. Standard library only.

Everything private (bridge address, token, ssh host) is read at runtime from the
primary checkout's gitignored .local/ directory. Nothing here hardcodes it.

CLI:
  python3 -I mingdot_env.py new-run [label]   create .local/verify/<UTC timestamp>[-label]/ and print it
  python3 -I mingdot_env.py url               print the bridge's satellite WebSocket URL
"""

import datetime as dt
import json
import os
import re
import subprocess
import sys
import tomllib
from pathlib import Path

LABEL = "org.mingdot.bridge"
E2E_DEVICE = "mingdot-e2e"
ANSI = re.compile(r"\x1b\[[0-9;]*m")
STAMP = re.compile(r"^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d+)Z\s+(\w+)\s+(\S+?):?\s+(.*)$")


def root():
    """Primary checkout (owner of .local/), even when run from a linked worktree."""
    if os.environ.get("MINGDOT_ROOT"):
        return Path(os.environ["MINGDOT_ROOT"]).resolve()
    here = Path(__file__).resolve().parent
    common = subprocess.run(
        ["git", "-C", str(here), "rev-parse", "--path-format=absolute", "--git-common-dir"],
        check=True, capture_output=True, text=True,
    ).stdout.strip()
    return Path(common).parent


def local():
    return root() / ".local"


def config():
    with open(local() / "config.local.toml", "rb") as f:
        return tomllib.load(f)


def env_file():
    values = {}
    for line in (local() / ".env").read_text().splitlines():
        name, sep, value = line.strip().removeprefix("export ").partition("=")
        if sep and not name.startswith("#"):
            values[name.strip()] = value.strip().strip("'\"")
    return values


def token():
    """(bearer, kind): enrolled test-client bearer when set, else the shared bridge token."""
    values = env_file()
    if values.get("DOTDOT_E2E_TOKEN"):
        return values["DOTDOT_E2E_TOKEN"], "enrolled"
    name = config().get("bridge", {}).get("auth_token_env", "DOTDOT_TOKEN")
    if values.get(name):
        return values[name], "shared"
    raise SystemExit(f"no DOTDOT_E2E_TOKEN or {name} in .local/.env")


def bridge_log():
    return local() / "bridge.log"


def parse(line):
    """(utc datetime, level, target, message) or None for a line without a timestamp."""
    m = STAMP.match(ANSI.sub("", line.rstrip("\n")))
    if not m:
        return None
    ts = dt.datetime.fromisoformat(m.group(1)[:26]).replace(tzinfo=dt.timezone.utc)
    return ts, m.group(2), m.group(3), m.group(4)


def fields(message):
    """key=value pairs from a tracing message; quoted values are unquoted."""
    out = {}
    for k, v in re.findall(r'(\w+)=("(?:[^"\\]|\\.)*"|\[[^\]]*\]|\{[^}]*\}|\S+)', message):
        out[k] = v[1:-1] if v.startswith('"') else v
    return out


def log_lines(since=None, until=None, tail_bytes=8_000_000):
    """Parsed bridge log lines (newest file tail only), optionally within [since, until]."""
    path = bridge_log()
    with open(path, "rb") as f:
        f.seek(max(0, path.stat().st_size - tail_bytes))
        raw = f.read().decode("utf-8", "replace").splitlines()
    out = []
    for line in raw:
        p = parse(line)
        if not p:
            continue
        if since and p[0] < since:
            continue
        if until and p[0] > until:
            continue
        out.append(p)
    return out


def last_start(lines):
    """Index of the latest bridge start line, or 0."""
    for i in range(len(lines) - 1, -1, -1):
        if "listening for satellite WebSocket connections" in lines[i][3]:
            return i
    return 0


def bridge_url(lines=None):
    lines = lines if lines is not None else log_lines()
    i = last_start(lines)
    if not lines or "listening for satellite" not in lines[i][3]:
        raise SystemExit("no 'listening for satellite WebSocket connections' line in .local/bridge.log")
    addr = fields(lines[i][3])["addr"]
    host, _, port = addr.rpartition(":")
    if host in ("0.0.0.0", "[::]", "::"):
        host = "127.0.0.1"
    return f"ws://{host}:{port}/ws"


def utcnow():
    return dt.datetime.now(dt.timezone.utc)


def new_run(label=""):
    stamp = utcnow().strftime("%Y%m%dT%H%M%SZ")
    path = local() / "verify" / (stamp + (f"-{label}" if label else ""))
    path.mkdir(parents=True, exist_ok=False)
    return path


def write_json(path, value):
    Path(path).write_text(json.dumps(value, indent=2, default=str) + "\n")


if __name__ == "__main__":
    cmd = sys.argv[1] if len(sys.argv) > 1 else ""
    if cmd == "new-run":
        print(new_run(sys.argv[2] if len(sys.argv) > 2 else ""))
    elif cmd == "url":
        print(bridge_url())
    else:
        raise SystemExit(__doc__)
