#!/usr/bin/env python3
"""Read-only HID GET_FEATURE probe for Fosi Audio C3 (flock-safe, blocks OTA 167/168).

Usage:
  hid-probe.py [--device /dev/hidrawN] snapshot <out.json>
  hid-probe.py diff <before.json> <after.json>
  hid-probe.py [--device /dev/hidrawN] get <cmd> [hex_bytes...]
"""
import argparse
import fcntl
import glob
import json
import os
import sys
import time

VIDS = ("152A", "152B")
BLOCKED_CMDS = {167, 168}  # NO-OTA-COLLISION-001 (OTA START/DATA)
HIDIOCGFEATURE_64 = (3 << 30) | (64 << 16) | (ord("H") << 8) | 0x07
DEFAULT_GET_CMDS = (139, 145, 148, 151, 152, 156, 158, 159, 161, 165, 166, 178, 180, 182, 184, 190, 194, 196)


def find_hidraw():
    for node in sorted(glob.glob("/sys/class/hidraw/hidraw*")):
        try:
            with open(node + "/device/uevent", encoding="utf-8") as f:
                uev = f.read()
        except OSError:
            continue
        for line in uev.splitlines():
            if line.startswith("HID_ID="):
                parts = line.split("=", 1)[1].split(":")
                if len(parts) == 3 and parts[1][-4:].upper() in VIDS:
                    return "/dev/" + os.path.basename(node)
    return None


def query_get_feature(fd, cmd, payload=b""):
    if cmd in BLOCKED_CMDS:
        raise ValueError(f"blocked cmd {cmd} (NO-OTA-COLLISION-001)")
    frame = bytearray(64)
    frame[0], frame[1], frame[2] = 0x01, 0x77, cmd
    frame[3 : 3 + len(payload)] = payload
    os.write(fd, bytes(frame))
    time.sleep(0.015)
    for _ in range(8):
        buf = bytearray(64)
        buf[0] = 0x01
        fcntl.ioctl(fd, HIDIOCGFEATURE_64, buf, True)
        if buf[0] == 0x01 and buf[1] == 0x77 and buf[2] == cmd:
            return bytes(buf[3:])
        time.sleep(0.015)
    return None


def with_device(dev, fn):
    path = dev or find_hidraw()
    if not path:
        sys.exit("fosi-c3 hid-probe: no Fosi Audio C3 hidraw device found")
    runtime = os.environ.get("XDG_RUNTIME_DIR") or f"/run/user/{os.getuid()}"
    lock_path = os.path.join(runtime, "fosi-c3.lock")
    lfd = os.open(lock_path, os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
    try:
        fcntl.flock(lfd, fcntl.LOCK_EX)
        fd = os.open(path, os.O_RDWR | os.O_NONBLOCK)
        try:
            return fn(fd)
        finally:
            os.close(fd)
    finally:
        fcntl.flock(lfd, fcntl.LOCK_UN)
        os.close(lfd)


def take_snapshot(fd):
    snap = {}
    for cmd in DEFAULT_GET_CMDS:
        r = query_get_feature(fd, cmd)
        if r is not None:
            snap[f"cmd_{cmd}"] = r.hex(" ")
    for slot in range(20):
        r = query_get_feature(fd, 201, bytes([slot]))
        if r is not None:
            snap[f"game_cfg_{slot}"] = r.hex(" ")
        pg = query_get_feature(fd, 199, bytes([slot]))
        if pg is not None:
            snap[f"fps_pg_{slot}"] = pg[:5].hex(" ")
    return snap


def main():
    p = argparse.ArgumentParser(description="Read-only Fosi Audio C3 GET_FEATURE probe")
    p.add_argument("--device", default=None)
    sub = p.add_subparsers(dest="action", required=True)
    s_snap = sub.add_parser("snapshot")
    s_snap.add_argument("out")
    s_diff = sub.add_parser("diff")
    s_diff.add_argument("before")
    s_diff.add_argument("after")
    s_get = sub.add_parser("get")
    s_get.add_argument("cmd", type=int)
    s_get.add_argument("payload", nargs="*")
    args = p.parse_args()

    if args.action == "diff":
        with open(args.before, encoding="utf-8") as f:
            a = json.load(f)
        with open(args.after, encoding="utf-8") as f:
            b = json.load(f)
        for k in sorted(set(a) | set(b)):
            if a.get(k) != b.get(k):
                print(f"{k}:\n  - {a.get(k)}\n  + {b.get(k)}")
        return
    if args.action == "get":
        if args.cmd not in DEFAULT_GET_CMDS and args.cmd not in (142, 186, 188, 199, 201):
            sys.exit(f"refusing non-allowlisted cmd {args.cmd} (read-only allowlist)")
        payload = bytes(int(x, 16) for x in args.payload)
        r = with_device(args.device, lambda fd: query_get_feature(fd, args.cmd, payload))
        print(r.hex(" ") if r is not None else "TIMEOUT")
        return
    snap = with_device(args.device, take_snapshot)
    with open(args.out, "w", encoding="utf-8") as f:
        json.dump(snap, f, indent=2, sort_keys=True)
    print(f"wrote {len(snap)} entries to {args.out}")


if __name__ == "__main__":
    main()
