#!/usr/bin/env python3
"""Passive HID observer for Fosi C3 (read-only: O_RDONLY, no writes, no ioctls).

Logs device->host input reports with timestamps, USB re-enumerations (VID:PID),
and survives disconnects. It cannot see host->device commands (hidraw does not
expose other clients' writes). Intentionally does NOT lock fosi-c3.lock so it
can observe alongside fosi-c3-tray/fosi-c3-gui without starving LOCK_EX clients;
it takes a non-blocking flock on the logfile only to prevent interleaved logs.
Usage: hid-capture.py <logfile> [max_minutes]
"""
import argparse
import fcntl
import glob
import math
import os
import re
import select
import signal
import stat
import sys
import time

VIDS = ("152A", "152B")
BLOCKED_CMDS = frozenset({167, 168})  # NO-OTA-COLLISION-001 (OTA START/DATA)
HIDRAW_NAME_RE = re.compile(r"hidraw[0-9]+")
_O_CLOEXEC = getattr(os, "O_CLOEXEC", 0)
_STOP = False


def _handle_stop(_signum, _frame):
    global _STOP
    _STOP = True


def find():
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
                    return "/dev/" + name, parts[1][-4:] + ":" + parts[2][-4:]
    return None, None


def format_report(data, count):
    """Format a raw input report and flag OTA command IDs (167/168) if observed."""
    hex_body = data[1:].rstrip(b"\0").hex(" ") or "00"
    tag = ""
    if len(data) >= 3 and data[0] == 0x01 and data[1] == 0x77 and data[2] in BLOCKED_CMDS:
        tag = f" [BLOCKED_OTA_CMD:{data[2]}]"
    return f"RPT id=0x{data[0]:02x} n={count}{tag} {hex_body}"


def open_log_safe(path):
    flags = os.O_WRONLY | os.O_CREAT | os.O_APPEND | os.O_NONBLOCK | os.O_NOFOLLOW | _O_CLOEXEC
    fd = os.open(path, flags, 0o600)
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            raise OSError(f"refusing non-regular logfile: {path}")
        if st.st_uid != os.getuid():
            raise OSError(f"refusing logfile not owned by current user: {path}")
        os.fchmod(fd, 0o600)
        cur_flags = fcntl.fcntl(fd, fcntl.F_GETFL)
        fcntl.fcntl(fd, fcntl.F_SETFL, cur_flags & ~os.O_NONBLOCK)
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        return os.fdopen(fd, "a", buffering=1, encoding="utf-8")
    except BaseException:
        os.close(fd)
        raise


def open_hidraw_readonly(dev):
    flags = os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW | _O_CLOEXEC
    fd = os.open(dev, flags)
    try:
        st = os.fstat(fd)
        if not stat.S_ISCHR(st.st_mode):
            raise OSError(f"refusing non-character device: {dev}")
        return fd
    except BaseException:
        os.close(fd)
        raise


def parse_args(argv=None):
    p = argparse.ArgumentParser(description="Passive read-only HID observer for Fosi Audio C3")
    p.add_argument("logfile")
    p.add_argument("max_minutes", nargs="?", type=float, default=60.0)
    args = p.parse_args(argv)
    if not math.isfinite(args.max_minutes) or args.max_minutes <= 0:
        p.error("max_minutes must be a finite positive number")
    return args


def main(argv=None):
    args = parse_args(argv)
    signal.signal(signal.SIGTERM, _handle_stop)
    try:
        log = open_log_safe(args.logfile)
    except OSError as exc:
        sys.exit(f"hid-capture: cannot open logfile {args.logfile}: {exc}")

    with log:
        limit = time.monotonic() + 60.0 * args.max_minutes
        t0 = time.monotonic()

        def w(msg):
            log.write(f"+{time.monotonic() - t0:9.3f}s {time.strftime('%H:%M:%S')} {msg}\n")

        w("CAPTURE_START")
        last_id = None
        counts = {}
        try:
            while not _STOP and time.monotonic() < limit:
                dev, ident = find()
                if not dev:
                    if last_id is not None:
                        w("DEVICE_GONE")
                        last_id = None
                    time.sleep(0.25)
                    continue
                if ident != last_id:
                    w(f"DEVICE {dev} {ident}")
                    last_id = ident
                try:
                    fd = open_hidraw_readonly(dev)
                except OSError as exc:
                    w(f"OPEN_ERR {dev}: {exc}")
                    time.sleep(0.5)
                    continue
                try:
                    while not _STOP and time.monotonic() < limit:
                        r, _, _ = select.select([fd], [], [], 1.0)
                        if not r:
                            continue
                        try:
                            d = os.read(fd, 128)
                        except BlockingIOError:
                            continue
                        if not d:
                            break
                        key = d[:3].hex()
                        counts[key] = counts.get(key, 0) + 1
                        if counts[key] <= 5 or counts[key] % 50 == 0:
                            w(format_report(d, counts[key]))
                except OSError as exc:
                    w(f"READ_ERR {exc}")
                finally:
                    os.close(fd)
                time.sleep(0.2)
        except KeyboardInterrupt:
            pass
        finally:
            w("CAPTURE_END counts=" + repr(counts))


if __name__ == "__main__":
    main()
