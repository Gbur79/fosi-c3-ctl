#!/usr/bin/env python3
"""Read-only HID GET_FEATURE probe for Fosi Audio C3 (flock-safe, blocks OTA 167/168).

Usage:
  hid-probe.py [--device /dev/hidrawN] snapshot <out.json>
  hid-probe.py diff <before.json> <after.json>
  hid-probe.py [--device /dev/hidrawN] get <cmd> [hex_bytes...]
"""
import argparse
import errno
import fcntl
import glob
import json
import os
import re
import stat
import sys
import tempfile
import time

VIDS = ("152A", "152B")
BLOCKED_CMDS = frozenset({167, 168})  # NO-OTA-COLLISION-001 (OTA START/DATA)
HIDIOCGFEATURE_64 = (3 << 30) | (64 << 16) | (ord("H") << 8) | 0x07
DEFAULT_GET_CMDS = (139, 145, 148, 151, 152, 156, 158, 159, 161, 165, 166, 178, 180, 182, 184, 190, 194, 196)
EXTRA_GET_CMDS = (142, 186, 188, 199, 201)
READ_ONLY_CMDS = frozenset(DEFAULT_GET_CMDS) | frozenset(EXTRA_GET_CMDS)
MAX_PAYLOAD_LEN = 61
LOCK_TIMEOUT_SECS = 5.0
HIDRAW_NAME_RE = re.compile(r"hidraw[0-9]+")
HIDRAW_PATH_RE = re.compile(r"/dev/hidraw[0-9]+")
_O_CLOEXEC = getattr(os, "O_CLOEXEC", 0)


def find_hidraw():
    for node in sorted(glob.glob("/sys/class/hidraw/hidraw*")):
        name = os.path.basename(node)
        if not HIDRAW_NAME_RE.fullmatch(name):
            continue
        try:
            with open(node + "/device/uevent", encoding="utf-8", errors="replace") as f:
                uev = f.read()
        except OSError:
            continue
        for line in uev.splitlines():
            if line.startswith("HID_ID="):
                parts = line.split("=", 1)[1].split(":")
                if len(parts) == 3 and parts[1][-4:].upper() in VIDS:
                    return "/dev/" + name
    return None


def resolve_runtime_dir():
    raw = os.environ.get("XDG_RUNTIME_DIR")
    if raw:
        if not os.path.isabs(raw):
            raise ValueError(f"XDG_RUNTIME_DIR must be absolute: {raw}")
        return raw.rstrip("/") or "/"
    return f"/run/user/{os.getuid()}"


def validate_cmd_and_payload(cmd, payload):
    if cmd in BLOCKED_CMDS:
        raise ValueError(f"blocked cmd {cmd} (NO-OTA-COLLISION-001)")
    if cmd not in READ_ONLY_CMDS:
        raise ValueError(f"refusing non-allowlisted cmd {cmd} (read-only allowlist)")
    if len(payload) > MAX_PAYLOAD_LEN:
        raise ValueError(f"payload length {len(payload)} exceeds {MAX_PAYLOAD_LEN} bytes")


def query_get_feature(fd, cmd, payload=b""):
    validate_cmd_and_payload(cmd, payload)
    frame = bytearray(64)
    frame[0], frame[1], frame[2] = 0x01, 0x77, cmd
    frame[3 : 3 + len(payload)] = payload
    written = os.write(fd, bytes(frame))
    if written != 64:
        raise OSError(errno.EIO, f"short HID write: {written}/64 bytes")
    time.sleep(0.015)
    for _ in range(8):
        buf = bytearray(64)
        buf[0] = 0x01
        try:
            fcntl.ioctl(fd, HIDIOCGFEATURE_64, buf, True)
        except OSError as exc:
            if exc.errno in (errno.EINTR, errno.EAGAIN):
                time.sleep(0.015)
                continue
            raise
        if buf[0] == 0x01 and buf[1] == 0x77 and buf[2] == cmd:
            return bytes(buf[3:])
        time.sleep(0.015)
    return None


def acquire_lock(lfd, timeout_secs=LOCK_TIMEOUT_SECS):
    deadline = time.monotonic() + timeout_secs
    while True:
        try:
            fcntl.flock(lfd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            return
        except BlockingIOError:
            if time.monotonic() >= deadline:
                raise TimeoutError(f"fosi-c3.lock busy after {timeout_secs:.1f}s")
            time.sleep(0.05)


def with_device(dev, fn):
    path = dev or find_hidraw()
    if not path:
        raise RuntimeError("no Fosi Audio C3 hidraw device found")
    if not HIDRAW_PATH_RE.fullmatch(path):
        raise ValueError(f"refusing invalid hidraw path: {path}")
    runtime = resolve_runtime_dir()
    uid = os.getuid()
    dfd = os.open(runtime, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | _O_CLOEXEC)
    try:
        rst = os.fstat(dfd)
        if rst.st_uid != uid or (rst.st_mode & 0o077) != 0:
            raise PermissionError(f"unsafe runtime dir (require uid={uid}, mode 0700): {runtime}")
        lfd = os.open("fosi-c3.lock", os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW | _O_CLOEXEC, 0o600, dir_fd=dfd)
        try:
            lst = os.fstat(lfd)
            if not stat.S_ISREG(lst.st_mode) or lst.st_uid != uid:
                raise PermissionError("unsafe fosi-c3.lock (must be regular file owned by current user)")
            acquire_lock(lfd)
            try:
                fd = os.open(path, os.O_RDWR | os.O_NONBLOCK | os.O_NOFOLLOW | _O_CLOEXEC)
                try:
                    dst = os.fstat(fd)
                    if not stat.S_ISCHR(dst.st_mode):
                        raise OSError(errno.EINVAL, f"refusing non-character device: {path}")
                    return fn(fd)
                finally:
                    os.close(fd)
            finally:
                fcntl.flock(lfd, fcntl.LOCK_UN)
        finally:
            os.close(lfd)
    finally:
        os.close(dfd)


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


def write_json_atomic_safe(out_path, data):
    try:
        st = os.lstat(out_path)
    except FileNotFoundError:
        st = None
    if st is not None and not stat.S_ISREG(st.st_mode):
        raise OSError(errno.EINVAL, f"refusing symlink or non-regular output path: {out_path}")
    abs_out = os.path.abspath(out_path)
    parent = os.path.dirname(abs_out)
    fd, tmp_path = tempfile.mkstemp(prefix=".fosi-probe.", suffix=".tmp", dir=parent)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            os.fchmod(f.fileno(), 0o600)
            json.dump(data, f, indent=2, sort_keys=True)
            f.flush()
            os.fsync(f.fileno())
        os.replace(tmp_path, abs_out)
    except BaseException:
        try:
            os.unlink(tmp_path)
        except OSError:
            pass
        raise


def load_json_dict(path):
    with open(path, encoding="utf-8") as f:
        obj = json.load(f)
    if not isinstance(obj, dict):
        raise ValueError(f"expected JSON object in {path}")
    return obj


def parse_hex_payload(items):
    vals = []
    for raw in items:
        val = int(raw, 16)
        if not 0 <= val <= 0xFF:
            raise ValueError(f"payload byte out of range (00..ff): {raw}")
        vals.append(val)
    if len(vals) > MAX_PAYLOAD_LEN:
        raise ValueError(f"payload length {len(vals)} exceeds {MAX_PAYLOAD_LEN} bytes")
    return bytes(vals)


def main(argv=None):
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
    args = p.parse_args(argv)

    try:
        if args.action == "diff":
            a = load_json_dict(args.before)
            b = load_json_dict(args.after)
            for k in sorted(set(a) | set(b)):
                if a.get(k) != b.get(k):
                    print(f"{k}:\n  - {a.get(k)}\n  + {b.get(k)}")
            return
        if args.action == "get":
            payload = parse_hex_payload(args.payload)
            validate_cmd_and_payload(args.cmd, payload)
            r = with_device(args.device, lambda fd: query_get_feature(fd, args.cmd, payload))
            print(r.hex(" ") if r is not None else "TIMEOUT")
            return
        snap = with_device(args.device, take_snapshot)
        write_json_atomic_safe(args.out, snap)
        print(f"wrote {len(snap)} entries to {args.out}")
    except (OSError, ValueError, RuntimeError, TimeoutError, json.JSONDecodeError) as exc:
        sys.exit(f"fosi-c3 hid-probe: {exc}")


if __name__ == "__main__":
    main()
