#!/usr/bin/env python3
"""Passive HID observer for Fosi C3 (read-only: O_RDONLY, no writes, no flock).

Logs device->host input reports with timestamps, USB re-enumerations (VID:PID,
bcdDevice) and survives disconnects. It cannot see host->device commands
(hidraw does not expose other clients' writes).
Usage: hid-capture.py <logfile> [max_minutes]
"""
import glob, os, select, sys, time

VIDS = ("152A", "152B")


def find():
    for node in sorted(glob.glob("/sys/class/hidraw/hidraw*")):
        try:
            with open(node + "/device/uevent") as f:
                uev = f.read()
        except OSError:
            continue
        for line in uev.splitlines():
            if line.startswith("HID_ID="):
                parts = line.split("=", 1)[1].split(":")
                if len(parts) == 3 and parts[1][-4:].upper() in VIDS:
                    return "/dev/" + os.path.basename(node), parts[1][-4:] + ":" + parts[2][-4:]
    return None, None


def main():
    with open(sys.argv[1], "a", buffering=1) as log:
        limit = time.monotonic() + 60 * float(sys.argv[2] if len(sys.argv) > 2 else 60)
        t0 = time.monotonic()

        def w(msg):
            log.write(f"+{time.monotonic() - t0:9.3f}s {time.strftime('%H:%M:%S')} {msg}\n")

        w("CAPTURE_START")
        last_id = None
        counts = {}
        while time.monotonic() < limit:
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
                fd = os.open(dev, os.O_RDONLY | os.O_NONBLOCK)
            except OSError as e:
                w(f"OPEN_ERR {dev}: {e}")
                time.sleep(0.5)
                continue
            try:
                while time.monotonic() < limit:
                    r, _, _ = select.select([fd], [], [], 1.0)
                    if not r:
                        continue
                    try:
                        d = os.read(fd, 128)
                    except BlockingIOError:
                        continue
                    if not d:
                        continue
                    key = d[:3].hex()
                    counts[key] = counts.get(key, 0) + 1
                    if counts[key] <= 5 or counts[key] % 50 == 0:
                        w(f"RPT id=0x{d[0]:02x} n={counts[key]} {d[1:].rstrip(b'\0').hex(' ') or '00'}")
            except OSError as e:
                w(f"READ_ERR {e}")
            finally:
                os.close(fd)
            time.sleep(0.2)
        w("CAPTURE_END counts=" + repr(counts))


if __name__ == "__main__":
    main()
